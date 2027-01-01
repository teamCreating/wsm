//! Flip-model D3D12 presentation to a Win32 window or a WinUI SwapChainPanel.
#![cfg(all(windows, target_arch = "x86_64"))]
mod composition;
mod gpu;
mod input;

pub use composition::{Composition, Panel};
pub use input::{Input, InputState};
use std::{
    cell::{Cell, RefCell},
    sync::OnceLock,
};
use std::{sync::mpsc, thread};
use windows::Win32::Graphics::Gdi::*;
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::WM_MOUSELEAVE,
            Input::KeyboardAndMouse::{
                GetCapture, GetDoubleClickTime, ReleaseCapture, SetCapture, TME_LEAVE,
                TRACKMOUSEEVENT, TrackMouseEvent,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{Error, w},
};

pub fn double_click_time() -> std::time::Duration {
    std::time::Duration::from_millis(u64::from(unsafe { GetDoubleClickTime() }))
}

pub fn double_click_space() -> [u32; 2] {
    [SM_CXDOUBLECLK, SM_CYDOUBLECLK].map(|metric| unsafe { GetSystemMetrics(metric) }.max(0) as u32)
}

#[derive(Default)]
struct State {
    closed: Cell<bool>,
    input: RefCell<InputState>,
    cursor: Cell<Option<HCURSOR>>,
    tracking: Cell<bool>,
}

fn select_cursor(image: Option<HCURSOR>) {
    unsafe {
        // Remote desktop clients can retransmit the image on every SetCursor.
        if GetCursor() != image.unwrap_or_default() {
            SetCursor(image);
        }
    }
}

unsafe extern "system" fn handler(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        // Native owns the box. Only this window's thread dispatches messages
        // and the pointer is cleared before releasing the box.
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const State;
        if let Some(state) = ptr.as_ref() {
            if matches!(msg, WM_EXITSIZEMOVE | WM_EXITMENULOOP) {
                // Modal Win32 loops can dispatch our wake-up themselves.
                // Resume queued work when the outer pump gains control.
                let _ = PostMessageW(Some(hwnd), RUN_JOB, WPARAM(0), LPARAM(0));
            } else if msg == WM_SETCURSOR && l.0 as u16 == HTCLIENT as u16 {
                // Arm on a real client hit, not on posted input from a test or
                // remote controller whose local pointer may be elsewhere.
                if !state.tracking.get() {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        ..Default::default()
                    };
                    state.tracking.set(TrackMouseEvent(&mut track).is_ok());
                }
                select_cursor(state.cursor.get());
                return LRESULT(1);
            } else if msg == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                state.closed.set(true);
            } else if matches!(
                msg,
                WM_MOUSEFIRST
                    ..=WM_MOUSELAST
                        | WM_KEYDOWN
                        | WM_KEYUP
                        | WM_SYSKEYDOWN
                        | WM_SYSKEYUP
                        | WM_KILLFOCUS
                        | WM_MOUSELEAVE
                        | WM_CANCELMODE
                        | WM_CAPTURECHANGED
                        | WM_CLOSE
            ) {
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);
                let (was_held, held, left) = {
                    let mut input = state.input.borrow_mut();
                    let was_held = input.buttons != 0;
                    let left = input.message(msg, w.0, l.0, rect.right, rect.bottom);
                    (was_held, input.buttons != 0, left)
                };
                // SetCapture/ReleaseCapture can synchronously reenter handler.
                if !was_held && held {
                    let _ = SetCapture(hwnd);
                } else if was_held && !held && GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
                if left {
                    state.tracking.set(false);
                    // A captured move can precede WM_MOUSELEAVE. Restore the
                    // host immediately, without replacing a resize cursor.
                    if GetCursor() == state.cursor.get().unwrap_or_default() {
                        select_cursor(LoadCursorW(None, IDC_ARROW).ok());
                    }
                }
                if msg == WM_CLOSE {
                    state.closed.set(true);
                    return LRESULT(0);
                }
            }
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}

struct Native {
    hwnd: HWND,
    state: Box<State>,
}

// Preserve the OS-selected origin where possible. Only the client area scales,
// since the caption and resize borders have a fixed size at the window's DPI.
fn initial_bounds(
    work: RECT,
    [x, y]: [i32; 2],
    [frame_w, frame_h]: [i32; 2],
    [width, height]: [u32; 2],
) -> [i32; 4] {
    let work_w = work.right - work.left;
    let work_h = work.bottom - work.top;
    let scale = (f64::from(work_w - frame_w) / f64::from(width))
        .min(f64::from(work_h - frame_h) / f64::from(height))
        .min(1.0);
    let scaled = |size| (f64::from(size) * scale).round().max(1.0) as i32;
    let w = (frame_w + scaled(width)).min(work_w);
    let h = (frame_h + scaled(height)).min(work_h);
    [
        x.clamp(work.left, work.right - w),
        y.clamp(work.top, work.bottom - h),
        w,
        h,
    ]
}

impl Native {
    fn new(width: u32, height: u32) -> windows::core::Result<Self> {
        static CLASS: OnceLock<windows::core::Result<()>> = OnceLock::new();
        let name = w!("WSM.DXGI");
        unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            CLASS
                .get_or_init(|| {
                    let class = WNDCLASSW {
                        lpfnWndProc: Some(handler),
                        hInstance: instance,
                        hCursor: LoadCursorW(None, IDC_ARROW)?,
                        lpszClassName: name,
                        ..Default::default()
                    };
                    if RegisterClassW(&class) == 0 {
                        return Err(Error::from_thread());
                    }
                    Ok(())
                })
                .clone()?;
            let mut rect = RECT {
                right: width as i32,
                bottom: height as i32,
                ..Default::default()
            };
            AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                name,
                w!("WSM — macOS"),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                rect.right - rect.left,
                rect.bottom - rect.top,
                None,
                None,
                Some(instance),
                None,
            )?;
            let state = Box::<State>::default();
            state.cursor.set(Some(LoadCursorW(None, IDC_ARROW)?));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, std::ptr::from_ref(&*state) as isize);
            Ok(Self { hwnd, state })
        }
    }

    fn show(&self, width: u32, height: u32) -> windows::core::Result<()> {
        // Measure the hidden window on its own thread, after CW_USEDEFAULT
        // selected a monitor. Keep the swap chain at the guest resolution.
        unsafe {
            let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(monitor, &mut info).ok()?;
            let mut outer = RECT::default();
            let mut client = RECT::default();
            GetWindowRect(self.hwnd, &mut outer)?;
            GetClientRect(self.hwnd, &mut client)?;
            let [x, y, w, h] = initial_bounds(
                info.rcWork,
                [outer.left, outer.top],
                [
                    outer.right - outer.left - client.right,
                    outer.bottom - outer.top - client.bottom,
                ],
                [width, height],
            );
            SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            )
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        unsafe {
            if GetWindowLongPtrW(self.hwnd, GWLP_USERDATA)
                == std::ptr::from_ref(&*self.state) as isize
            {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// The Win32 cursor stays separate from the DXGI back buffers. The system
/// owns the initial shared arrow. Only destroy cursors created for a guest.
struct OwnedCursor(HCURSOR);
impl Drop for OwnedCursor {
    fn drop(&mut self) {
        unsafe {
            if GetCursor() == self.0 {
                select_cursor(LoadCursorW(None, IDC_ARROW).ok());
            }
            let _ = DestroyCursor(self.0);
        }
    }
}

fn cursor_bitmap(
    width: u32,
    height: u32,
    [hot_x, hot_y]: [u32; 2],
    pixels: &[u8],
) -> windows::core::Result<OwnedCursor> {
    let width = width as i32;
    let height = height as i32;
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down BGRA
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut data = std::ptr::null_mut();
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut data, None, 0)?;
        // The caller has checked the BGRA size and width is DWORD aligned.
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), data.cast::<u8>(), pixels.len());
        let mask = CreateBitmap(width, height, 1, 1, None);
        let result = if mask.is_invalid() {
            Err(Error::from_thread())
        } else {
            let icon = CreateIconIndirect(&ICONINFO {
                xHotspot: hot_x,
                yHotspot: hot_y,
                hbmColor: color,
                hbmMask: mask,
                ..Default::default()
            });
            let _ = DeleteObject(mask.into());
            icon.map(|icon| OwnedCursor(HCURSOR(icon.0)))
        };
        let _ = DeleteObject(color.into());
        result
    }
}

enum Job {
    Frame(Vec<u8>),
    Cursor(u32, u32, [u32; 2], Vec<u8>),
}
type Reply = mpsc::Sender<Result<(Vec<u8>, u64), String>>;
type Request = (Job, Reply);
const RUN_JOB: u32 = WM_APP + 1;
const CLOSED: &str = "WSM display window closed";

/// All window and D3D resources are owned by the event thread. The proxy
/// waits for the queue fence on every frame, including the first one.
pub struct Window {
    hwnd: isize,
    size: usize,
    tx: Option<mpsc::Sender<Request>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Window {
    pub fn open(
        width: u32,
        height: u32,
        input: impl Fn(Input) + Send + 'static,
    ) -> Result<Self, String> {
        Self::start(width, height, input, true)
    }

    fn start(
        width: u32,
        height: u32,
        input: impl Fn(Input) + Send + 'static,
        visible: bool,
    ) -> Result<Self, String> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return Err(format!("invalid WSM window size {width}x{height}"));
        }
        let (tx, rx) = mpsc::channel::<Request>();
        let (ready, handle) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("wsm-display".into())
            .spawn(move || {
                let mut cursor = None;
                let native = match Native::new(width, height) {
                    Ok(win) => win,
                    Err(e) => {
                        let _ = ready.send(Err(format!("creating WSM window: {e}")));
                        return;
                    }
                };
                let mut presenter = match gpu::Presenter::new(native.hwnd, width, height) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = ready.send(Err(format!("initializing D3D12/DXGI: {e}")));
                        return;
                    }
                };
                if visible && let Err(e) = native.show(width, height) {
                    let _ = ready.send(Err(format!("showing WSM window: {e}")));
                    return;
                }
                if ready.send(Ok(native.hwnd.0 as isize)).is_err() {
                    return;
                }
                while !native.state.closed.get() {
                    let mut msg = MSG::default();
                    if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
                        break;
                    }
                    if msg.hwnd == native.hwnd && msg.message == RUN_JOB {
                        if let Ok((job, reply)) = rx.try_recv() {
                            let result = match job {
                                Job::Frame(bytes) => {
                                    presenter.present(&bytes, width as usize * 4, None).map(|()| {
                                        // Sample on the presenting thread, before waking the caller.
                                        let mut now = 0;
                                        let _ = unsafe {
                                            windows::Win32::System::Performance::QueryPerformanceCounter(&mut now)
                                        };
                                        (bytes, now as u64)
                                    })
                                }
                                Job::Cursor(w, h, hotspot, bytes) => {
                                    let next = if w == 0 {
                                        Ok(None)
                                    } else {
                                        cursor_bitmap(w, h, hotspot, &bytes).map(Some)
                                    };
                                    next.map(|next| {
                                        let image = next.as_ref().map(|c| c.0);
                                        native.state.cursor.set(image);
                                        unsafe {
                                            let mut p = POINT::default();
                                            let mut r = RECT::default();
                                            if GetCursorPos(&mut p).is_ok()
                                                && WindowFromPoint(p) == native.hwnd
                                                && ScreenToClient(native.hwnd, &mut p).as_bool()
                                                && GetClientRect(native.hwnd, &mut r).is_ok()
                                                && (0..r.right).contains(&p.x)
                                                && (0..r.bottom).contains(&p.y)
                                            {
                                                select_cursor(image);
                                            }
                                        }
                                        cursor = next;
                                        (bytes, 0)
                                    })
                                }
                            };
                            let stop = result.is_err();
                            let _ = reply.send(result.map_err(|e| e.to_string()));
                            if stop {
                                break;
                            }
                        }
                    } else {
                        unsafe {
                            let _ = DispatchMessageW(&msg);
                        }
                    }
                    let events = std::mem::take(&mut native.state.input.borrow_mut().events);
                    for event in events {
                        input(event);
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let hwnd = handle.recv().map_err(|_| CLOSED)??;
        Ok(Self {
            hwnd,
            size: width as usize * height as usize * 4,
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    fn request(&mut self, job: Job) -> Result<(Vec<u8>, u64), String> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .ok_or(CLOSED)?
            .send((job, tx))
            .map_err(|_| CLOSED)?;
        if self.hwnd != 0 {
            unsafe {
                PostMessageW(Some(HWND(self.hwnd as _)), RUN_JOB, WPARAM(0), LPARAM(0))
                    .map_err(|e| e.to_string())?;
            }
        }
        rx.recv().map_err(|_| CLOSED)?
    }

    /// Whether the window thread has exited.
    pub fn is_closed(&self) -> bool {
        self.worker
            .as_ref()
            .is_none_or(thread::JoinHandle::is_finished)
    }

    /// BGRA8, row-major, no row padding.
    pub fn present(&mut self, bgra: &[u8]) -> Result<(), String> {
        if bgra.len() != self.size {
            return Err("incorrect BGRA8 frame length".into());
        }
        self.request(Job::Frame(bgra.to_vec())).map(drop)
    }

    /// Lend a packed frame to the window thread without copying it. Return
    /// the original allocation and the host QPC at DXGI Present completion.
    pub fn present_owned(&mut self, bgra: Vec<u8>) -> Result<(Vec<u8>, u64), String> {
        if bgra.len() != self.size {
            return Err("incorrect BGRA8 frame length".into());
        }
        self.request(Job::Frame(bgra))
    }

    /// Top-left hotspot. Passing an empty 0x0 image hides the cursor.
    pub fn cursor(&mut self, width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
        self.cursor_with_hotspot(width, height, [0, 0], bgra)
    }

    /// The hotspot is relative to the image, in pixels. Windows owns the pointer position.
    pub fn cursor_with_hotspot(
        &mut self,
        width: u32,
        height: u32,
        hotspot: [u32; 2],
        bgra: &[u8],
    ) -> Result<(), String> {
        if (width == 0) != (height == 0)
            || width > 256
            || height > 256
            || hotspot[0] >= width.max(1)
            || hotspot[1] >= height.max(1)
            || bgra.len() != (width * height * 4) as usize
        {
            return Err("invalid BGRA8 cursor".into());
        }
        self.request(Job::Cursor(width, height, hotspot, bgra.to_vec()))
            .map(drop)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // Composition has no HWND. Disconnect its queue before joining.
            self.tx.take();
            if self.hwnd != 0 && !worker.is_finished() {
                unsafe {
                    let _ =
                        PostMessageW(Some(HWND(self.hwnd as _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            // A callback can release the last reference to the kernel
            // owning this window. The worker must not join itself.
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_window_fits_above_taskbar_with_caption_and_borders() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(
            initial_bounds(work, [160, 90], [16, 39], [1920, 1080]),
            [124, 0, 1796, 1040]
        );
        assert_eq!(
            initial_bounds(work, [80, 50], [16, 39], [1280, 720]),
            [80, 50, 1296, 759]
        );
    }

    #[test]
    fn initial_window_respects_secondary_monitor_and_scaled_borders() {
        let work = RECT {
            left: -1280,
            top: -200,
            right: 0,
            bottom: 824,
        };
        assert_eq!(
            initial_bounds(work, [-1300, 100], [24, 58], [1920, 1080]),
            [-1280, 59, 1280, 765]
        );
        assert_eq!(
            initial_bounds(work, [-100, -240], [24, 58], [800, 600]),
            [-824, -200, 824, 658]
        );
    }

    #[test]
    fn d3d12_readback() {
        let (w, h) = (131, 51);
        let native = Native::new(w, h).unwrap();
        let mut presenter = gpu::Presenter::new(native.hwnd, w, h).unwrap();
        for i in 0..3 {
            let expected: Vec<_> = (0..w * h * 4).map(|n| (n * 53 + i) as u8).collect();
            let actual = presenter
                .present_and_read(&expected, w as usize * 4)
                .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    #[ignore = "requires WSM_REIMS_DLL and a Vulkan GPU"]
    fn reims_to_dxgi() {
        let (w, h) = (321, 241);
        let mut gpu = wsm_vgpu::Reims::from_env().unwrap().expect("WSM_REIMS_DLL");
        let native = Native::new(w, h).unwrap();
        let mut presenter = gpu::Presenter::new(native.hwnd, w, h).unwrap();
        let mut rendered = vec![0; (w * h * 4) as usize];
        for i in 0..3 {
            let src: Vec<_> = (0..w * h * 4).map(|n| (n * 53 + i) as u8).collect();
            gpu.blit(w, h, w * 4, &src, &mut rendered).unwrap();
            let result = presenter
                .present_and_read(&rendered, w as usize * 4)
                .unwrap();
            assert_eq!(result, src);
        }
    }

    #[test]
    fn native_cursor_keeps_the_image_hotspot() {
        let cursor = cursor_bitmap(23, 31, [4, 5], &[255; 23 * 31 * 4]).unwrap();
        let mut info = ICONINFO::default();
        unsafe {
            GetIconInfo(HICON(cursor.0.0), &mut info).unwrap();
            let _ = DeleteObject(info.hbmColor.into());
            let _ = DeleteObject(info.hbmMask.into());
        }
        assert!(!info.fIcon.as_bool());
        assert_eq!([info.xHotspot, info.yHotspot], [4, 5]);
    }

    #[test]
    fn native_capture_ends_at_client_boundary_even_without_button_up() {
        let native = Native::new(320, 240).unwrap();
        let hwnd = native.hwnd;
        let mut rect = RECT::default();
        unsafe { GetClientRect(hwnd, &mut rect) }.unwrap();
        let bottom = (rect.bottom as isize) << 16;
        let send = |msg, w, l| unsafe {
            SendMessageW(hwnd, msg, Some(WPARAM(w)), Some(LPARAM(l)));
        };
        for (msg, w, l) in [
            (WM_MOUSEMOVE, 1, bottom),
            (WM_MOUSELEAVE, 0, 0),
            (WM_CANCELMODE, 0, 0),
            (WM_MOUSEMOVE, 0, 0),
        ] {
            send(WM_LBUTTONDOWN, 1, bottom - (1 << 16));
            assert_eq!(unsafe { GetCapture() }, hwnd);
            send(msg, w, l);
            assert_ne!(unsafe { GetCapture() }, hwnd);
            assert_eq!(native.state.input.borrow().buttons, 0);
        }
    }

    #[test]
    fn hidden_window_events_and_cursor() {
        use std::time::Duration;
        let (tx, rx) = mpsc::channel();
        let mut window = Window::start(
            320,
            240,
            move |event| {
                let _ = tx.send(event);
            },
            false,
        )
        .unwrap();
        assert!(window.present(&[]).is_err());
        assert!(window.present_owned(Vec::new()).is_err());
        let pixels = vec![0xab; 320 * 240 * 4];
        let ptr = pixels.as_ptr();
        let (returned, presented) = window.present_owned(pixels).unwrap();
        assert!(presented > 0);
        assert_eq!(ptr, returned.as_ptr());
        assert!(returned.iter().all(|&byte| byte == 0xab));
        assert!(window.cursor(0, 1, &[]).is_err());
        assert!(window.cursor(256, 256, &[0]).is_err());
        assert!(window.cursor_with_hotspot(1, 2, [0, 2], &[255; 8]).is_err());
        assert!(window.cursor_with_hotspot(0, 0, [1, 0], &[]).is_err());
        window.cursor(24, 24, &[255; 24 * 24 * 4]).unwrap();
        window.present(&[0xab; 320 * 240 * 4]).unwrap();
        window.cursor(0, 0, &[]).unwrap();
        for (msg, w, l) in [
            (WM_KEYDOWN, 65, 0x1e << 16),
            (WM_KEYUP, 65, 0x1e << 16),
            (WM_MOUSEWHEEL, 120 << 16, 0),
            (WM_LBUTTONDOWN, 1, 0),
            (WM_LBUTTONUP, 0, 0),
            (WM_CLOSE, 0, 0),
        ] {
            unsafe {
                PostMessageW(Some(HWND(window.hwnd as _)), msg, WPARAM(w), LPARAM(l)).unwrap();
            }
        }
        let next = || rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            next(),
            Input::Key {
                usage: 4,
                down: true
            }
        );
        assert_eq!(
            next(),
            Input::Key {
                usage: 4,
                down: false
            }
        );
        assert_eq!(next(), Input::Scroll { x: 0., y: 1. });
        assert_eq!(
            next(),
            Input::Pointer {
                x: 0.,
                y: 0.,
                buttons: 1
            }
        );
        assert_eq!(
            next(),
            Input::Pointer {
                x: 0.,
                y: 0.,
                buttons: 0
            }
        );
        assert!(window.present(&[0; 320 * 240 * 4]).is_err());
    }
}
