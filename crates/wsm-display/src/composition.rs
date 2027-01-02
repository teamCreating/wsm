//! A direct-queue swap chain owned by the renderer. XAML owns the panel and
//! must bind the borrowed chain on its dispatcher before returning success.
use super::{CLOSED, Job, Request, Window, cursor_bitmap, gpu};
use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use windows::Win32::System::Performance::QueryPerformanceCounter;

pub trait Panel: Send + Sync {
    /// Borrowed IDXGISwapChain3. The receiver retains its own reference. A
    /// null chain requests synchronous release before a device rebuild.
    fn bind(&self, chain: *mut c_void, width: u32, height: u32) -> bool;
    /// Borrowed HCURSOR, or null to hide the pointer.
    fn cursor(&self, image: *mut c_void);
}

#[derive(Clone)]
struct Frame {
    serial: u64,
    width: u32,
    height: u32,
    pixels: Arc<Vec<u8>>,
}

pub struct Composition {
    panel: Box<dyn Panel>,
    failed: AtomicBool,
    latest: Mutex<Option<Frame>>,
}

impl Composition {
    pub fn new(panel: impl Panel + 'static) -> Self {
        Self {
            panel: Box::new(panel),
            failed: AtomicBool::new(false),
            latest: Mutex::new(None),
        }
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub fn fail(&self) {
        self.failed.store(true, Ordering::Release);
    }

    pub fn clear(&self) {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Publish a reference to the already rendered pixels. There is no second
    /// full-frame copy, and scaling never holds the presentation lock.
    pub fn publish(&self, serial: u64, width: u32, height: u32, pixels: Arc<Vec<u8>>) {
        if !(1..=16384).contains(&width)
            || !(1..=16384).contains(&height)
            || pixels.len() != width as usize * height as usize * 4
        {
            self.fail();
            return;
        }
        *self.latest.lock().unwrap() = Some(Frame {
            serial,
            width,
            height,
            pixels,
        });
    }

    pub fn preview(&self, dst: &mut [u8], width: u32, height: u32, previous: u64) -> u64 {
        let Some(frame) = self.latest.lock().unwrap().clone() else {
            return 0;
        };
        if frame.serial == previous
            || self.failed()
            || !(1..=1920).contains(&width)
            || !(1..=1080).contains(&height)
            || dst.len() != (width * height * 4) as usize
        {
            return 0;
        }
        let scale = (width as f64 / frame.width as f64).min(height as f64 / frame.height as f64);
        let w = ((frame.width as f64 * scale).round() as u32).clamp(1, width);
        let h = ((frame.height as f64 * scale).round() as u32).clamp(1, height);
        let left = (width - w) / 2;
        let top = (height - h) / 2;
        for pixel in dst.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[0, 0, 0, 255]);
        }
        // Match the panel's bilinear sampling at pixel centers. Clamp the
        // source texels before filtering so the black margins never bleed in.
        fn sample(i: u32, src: u32, dst: u32) -> (usize, usize, f32) {
            let p = ((i as f32 + 0.5) * src as f32 / dst as f32 - 0.5).max(0.);
            let first = p as u32;
            (first as usize, (first + 1).min(src - 1) as usize, p.fract())
        }
        let columns: Vec<_> = (0..w).map(|x| sample(x, frame.width, w)).collect();
        let stride = frame.width as usize * 4;
        for y in 0..h {
            let (y0, y1, fy) = sample(y, frame.height, h);
            let start = ((top + y) * width + left) as usize * 4;
            for (x, &(x0, x1, fx)) in columns.iter().enumerate() {
                for c in 0..3 {
                    let row = |j: usize| {
                        let offset = j * stride + c;
                        frame.pixels[offset + x0 * 4] as f32 * (1. - fx)
                            + frame.pixels[offset + x1 * 4] as f32 * fx
                    };
                    dst[start + x * 4 + c] = (row(y0) * (1. - fy) + row(y1) * fy).round() as u8;
                }
            }
        }
        frame.serial
    }

    fn render(
        &self,
        width: u32,
        height: u32,
        requests: mpsc::Receiver<Request>,
        ready: mpsc::Sender<Result<(), String>>,
    ) -> windows::core::Result<()> {
        let create = || gpu::Presenter::composition(&*self.panel, width, height);
        // D3D12CreateDevice can return the removed singleton until *both*
        // the panel's chain and our last device reference are released.
        let recover = |old: gpu::Presenter| {
            if !self.panel.bind(std::ptr::null_mut(), 0, 0) {
                return Err(windows::Win32::Foundation::E_FAIL.into());
            }
            drop(old);
            create()
        };
        let mut renderer = match create() {
            Ok(renderer) => renderer,
            Err(e) => {
                let _ = ready.send(Err(e.to_string()));
                return Err(e);
            }
        };
        let _ = ready.send(Ok(()));
        let stride = width as usize * 4;
        loop {
            let (job, reply) = match requests.recv_timeout(Duration::from_secs(1)) {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // A static desktop may not submit another frame after an
                    // adapter reset. Replay only this chain's successful size.
                    if renderer.device_removed() {
                        renderer = recover(renderer)?;
                        let last = self.latest.lock().unwrap().clone();
                        if let Some(frame) = last.filter(|f| (f.width, f.height) == (width, height))
                        {
                            renderer.present(&frame.pixels, stride, None)?;
                        }
                    }
                    continue;
                }
            };
            let result = match job {
                Job::Frame(pixels) => {
                    if let Err(e) = renderer.present(&pixels, stride, None) {
                        if !renderer.device_removed() {
                            return Err(e);
                        }
                        renderer = recover(renderer)?;
                        renderer.present(&pixels, stride, None)?;
                    }
                    let mut now = 0;
                    unsafe { QueryPerformanceCounter(&mut now)? };
                    (pixels, now as u64)
                }
                Job::Cursor(w, h, hotspot, pixels) => {
                    let image = (w != 0)
                        .then(|| cursor_bitmap(w, h, hotspot, &pixels))
                        .transpose()?;
                    self.panel
                        .cursor(image.as_ref().map_or(std::ptr::null_mut(), |c| c.0.0));
                    (pixels, 0)
                }
            };
            if reply.send(Ok(result)).is_err() {
                break;
            }
        }
        Ok(())
    }
}

impl Window {
    pub fn composition(width: u32, height: u32, target: Arc<Composition>) -> Result<Self, String> {
        if !(1..=16384).contains(&width) || !(1..=16384).contains(&height) {
            return Err(format!("invalid composition size {width}x{height}"));
        }
        let (tx, rx) = mpsc::channel();
        let (ready, handle) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("wsm-composition".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    target.render(width, height, rx, ready)
                }));
                if !matches!(result, Ok(Ok(()))) {
                    target.fail();
                }
            })
            .map_err(|e| e.to_string())?;
        if let Err(error) = handle.recv().unwrap_or_else(|_| Err(CLOSED.into())) {
            let _ = worker.join();
            return Err(error);
        }
        Ok(Self {
            hwnd: 0,
            size: width as usize * height as usize * 4,
            tx: Some(tx),
            worker: Some(worker),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::{
        Win32::Graphics::Dxgi::{Common::DXGI_FORMAT_B8G8R8A8_UNORM, *},
        core::Interface,
    };

    struct Sink {
        accept: bool,
        changes: mpsc::Sender<bool>,
    }

    impl Panel for Sink {
        fn bind(&self, chain: *mut c_void, width: u32, height: u32) -> bool {
            if chain.is_null() {
                return (width, height) == (0, 0);
            }
            let chain = unsafe { IDXGISwapChain3::from_raw_borrowed(&chain) }.unwrap();
            let desc = unsafe { chain.GetDesc1() }.unwrap();
            assert_eq!([desc.Width, desc.Height], [width, height]);
            assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
            assert_eq!(desc.BufferCount, 2);
            assert_eq!(desc.SwapEffect, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL);
            assert_eq!(desc.Scaling, DXGI_SCALING_STRETCH);
            self.accept
        }

        fn cursor(&self, image: *mut c_void) {
            self.changes.send(!image.is_null()).unwrap();
        }
    }

    fn sink(accept: bool) -> (Arc<Composition>, mpsc::Receiver<bool>) {
        let (changes, rx) = mpsc::channel();
        (Arc::new(Composition::new(Sink { accept, changes })), rx)
    }

    #[test]
    fn previews_are_per_session_opaque_letterboxed_and_only_on_change() {
        let (a, _) = sink(true);
        let (b, _) = sink(true);
        let mut pixels = [7; 64];
        assert_eq!(a.preview(&mut pixels, 4, 4, 0), 0);
        assert_eq!(pixels, [7; 64]);
        let source = Arc::new(vec![1, 2, 3, 4, 5, 6, 7, 8]);
        a.publish(13, 2, 1, source.clone());
        b.publish(13, 1, 2, Arc::new(vec![9; 8]));
        assert_eq!(a.preview(&mut pixels, 4, 4, 0), 13);
        assert_eq!(pixels[..16], [0, 0, 0, 255].repeat(4));
        assert_eq!(pixels[16..24], [1, 2, 3, 255, 2, 3, 4, 255]);
        assert_eq!(pixels[40..48], [4, 5, 6, 255, 5, 6, 7, 255]);
        assert_eq!(pixels[48..], [0, 0, 0, 255].repeat(4));
        assert_eq!(b.preview(&mut pixels, 4, 4, 0), 13);
        b.clear();
        assert_eq!(b.preview(&mut pixels, 4, 4, 0), 0);
        b.publish(13, 1, 2, Arc::new(vec![9; 8]));
        let last = pixels;
        assert_eq!(a.preview(&mut pixels, 4, 4, 13), 0);
        assert_eq!(last, pixels);
        assert_eq!(pixels[..4], [0, 0, 0, 255]);
        assert_eq!(pixels[4..12], [9, 9, 9, 255].repeat(2));
        a.publish(14, 2, 1, Arc::new(vec![0; 8]));
        assert_eq!(Arc::strong_count(&source), 1);
        assert_eq!(a.preview(&mut pixels, 4, 4, 13), 14);
        a.fail();
        assert_eq!(a.preview(&mut pixels, 4, 4, 0), 0);
        assert_eq!(b.preview(&mut pixels, 4, 4, 0), 13);
    }

    #[test]
    fn preview_bilinear_filter_combines_all_four_neighbors() {
        let (view, _) = sink(true);
        let pixels = vec![0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
        view.publish(1, 2, 2, Arc::new(pixels));
        let mut half = [0; 4];
        assert_eq!(view.preview(&mut half, 1, 1, 0), 1);
        assert_eq!(half, [128, 128, 128, 255]);
        let mut enlarged = [0; 36];
        assert_eq!(view.preview(&mut enlarged, 3, 3, 0), 1);
        assert_eq!(enlarged[0..4], [0, 0, 255, 255]);
        assert_eq!(enlarged[16..20], half);
        assert_eq!(enlarged[32..36], [255; 4]);
    }

    #[test]
    fn composition_checks_binding_and_releases_without_an_hwnd() {
        let (rejected, _) = sink(false);
        assert!(Window::composition(97, 83, rejected.clone()).is_err());
        assert!(rejected.failed());
        let (accepted, rx) = sink(true);
        assert!(Window::composition(0, 83, accepted.clone()).is_err());
        let mut window = Window::composition(97, 83, accepted.clone()).unwrap();
        assert_eq!(window.hwnd, 0);
        window
            .cursor_with_hotspot(3, 2, [1, 1], &[255; 24])
            .unwrap();
        window.cursor(0, 0, &[]).unwrap();
        assert!(rx.recv().unwrap());
        assert!(!rx.recv().unwrap());
        let pixels = vec![0x35; 97 * 83 * 4];
        let ptr = pixels.as_ptr();
        let (returned, timestamp) = window.present_owned(pixels).unwrap();
        assert_eq!(ptr, returned.as_ptr());
        assert_ne!(timestamp, 0);
        drop(window);
        assert!(!accepted.failed());
    }

    #[test]
    fn failed_cursor_callback_disconnects_the_renderer_and_fails_only_its_panel() {
        let (failed, rx) = sink(true);
        let (other, _) = sink(true);
        let mut window = Window::composition(64, 64, failed.clone()).unwrap();
        // The test sink's intentionally disconnected receiver panics on send.
        drop(rx);
        assert!(window.cursor(0, 0, &[]).is_err());
        drop(window);
        assert!(failed.failed());
        assert!(!other.failed());
    }

    #[test]
    fn composition_readback_excludes_row_padding_and_preserves_corners() {
        let (accepted, _) = sink(true);
        let (w, h) = (137, 85);
        let mut renderer = gpu::Presenter::composition(&*accepted.panel, w, h).unwrap();
        let pitch = (w * 4 + 12) as usize;
        let mut image = vec![0xcc; pitch * h as usize];
        let mut expected = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let offset = y as usize * pitch + x as usize * 4;
                let color = [x as u8, y as u8, ((x ^ y) % 8 == 0) as u8 * 255, 255];
                image[offset..offset + 4].copy_from_slice(&color);
                expected.extend_from_slice(&color);
            }
        }
        assert_eq!(renderer.present_and_read(&image, pitch).unwrap(), expected);
    }
}
