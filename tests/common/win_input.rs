//! Target the test session's DXGI window without changing focus, moving
//! the system pointer, or injecting input into the desktop's active app.
use std::ptr::{null, null_mut};
use std::{thread, time::Duration};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    UI::{
        Input::KeyboardAndMouse::{MAPVK_VSC_TO_VK_EX, MapVirtualKeyW},
        WindowsAndMessaging::*,
    },
};
use windows_sys::core::w;

pub struct Window {
    hwnd: HWND,
    pid: u32,
    tid: u32,
}

impl Window {
    /// Pass Session::id() while the test owns the daemon's process handle.
    pub fn find(pid: u32) -> Option<Self> {
        let mut hwnd = null_mut();
        loop {
            // SAFETY: Search top-level windows by a terminated class name.
            // The handles are borrowed and may become invalid at any time.
            hwnd = unsafe { FindWindowExW(null_mut(), hwnd, w!("WSM.DXGI"), null()) };
            if hwnd.is_null() {
                return None;
            }
            let mut owner = 0;
            let tid = unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
            if tid != 0 && owner == pid {
                let window = Self { hwnd, pid, tid };
                if window.client_rect().is_some() {
                    return Some(window);
                }
            }
        }
    }

    fn client_rect(&self) -> Option<RECT> {
        let mut rect = RECT::default();
        // A minimized window may still pass IsWindowVisible.
        unsafe {
            (IsWindowVisible(self.hwnd) != 0
                && IsIconic(self.hwnd) == 0
                && GetClientRect(self.hwnd, &mut rect) != 0
                && rect.right > 0
                && rect.bottom > 0)
                .then_some(rect)
        }
    }

    fn post(&self, msg: u32, w: usize, l: isize) {
        // Recheck the owner on every event. If the display vanishes,
        // fail without searching for a new target mid-sequence.
        let mut owner = 0;
        let tid = unsafe { GetWindowThreadProcessId(self.hwnd, &mut owner) };
        assert!(tid == self.tid && owner == self.pid, "lost WSM window");
        assert!(
            unsafe { PostMessageW(self.hwnd, msg, w, l) } != 0,
            "WSM window rejected input"
        );
    }

    // Normalized client coordinates from the top left to the bottom right.
    fn point(&self, x: f64, y: f64) -> isize {
        let rect = self.client_rect().expect("WSM client area unavailable");
        let pixel = |v: f64, size: i32| {
            assert!((0.0..=1.0).contains(&v) && size <= 32768);
            (v * f64::from(size - 1)).round() as isize
        };
        pixel(x, rect.right) | (pixel(y, rect.bottom) << 16)
    }

    pub fn move_to(&self, x: f64, y: f64) {
        self.post(WM_MOUSEMOVE, 0, self.point(x, y));
    }

    pub fn click(&self, x: f64, y: f64) {
        self.move_to(x, y);
        thread::sleep(Duration::from_millis(100));
        self.click_at(x, y);
    }

    /// Return the host counter just before the down message. A present
    /// during the button hold can already complete the measurement.
    pub fn click_at(&self, x: f64, y: f64) -> u64 {
        let point = self.point(x, y);
        let mut start = 0;
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut start) };
        self.post(WM_LBUTTONDOWN, 1, point);
        thread::sleep(Duration::from_millis(75));
        self.post(WM_LBUTTONUP, 0, point);
        start as u64
    }

    /// PC set 1 make code, including the E0 prefix for extended keys.
    pub fn key(&self, scan: u16, down: bool) {
        assert!(matches!(scan >> 8, 0 | 0xe0));
        let vk = unsafe { MapVirtualKeyW(scan.into(), MAPVK_VSC_TO_VK_EX) };
        assert!(vk != 0, "unmapped scan code");
        // Repeat count, scan code, E0 flag, previous state and transition.
        let mut bits = 1 | (isize::from(scan as u8) << 16);
        if scan > 0xff {
            bits |= 1 << 24;
        }
        if !down {
            bits |= 3 << 30;
        }
        self.post(if down { WM_KEYDOWN } else { WM_KEYUP }, vk as usize, bits);
        thread::sleep(Duration::from_millis(200));
    }

    pub fn tap(&self, scan: u16) {
        self.key(scan, true);
        self.key(scan, false);
    }

    /// Option-Shift-Command-Q requests logout without the confirmation dialog.
    pub fn logout(&self) {
        let modifiers = [0x38, 0x2a, 0xe05b];
        for scan in modifiers {
            self.key(scan, true);
        }
        self.tap(0x10);
        for scan in modifiers.into_iter().rev() {
            self.key(scan, false);
        }
    }

    /// Use the US guest layout independently of the host keyboard layout.
    /// Keep the fixture's plaintext and individual keys out of diagnostics.
    pub fn type_ascii(&self, text: &str) {
        assert!(
            text.bytes().all(|byte| us_key(byte).is_some()),
            "unsupported fixture character"
        );
        for byte in text.bytes() {
            let (scan, shift) = us_key(byte).unwrap();
            if shift {
                self.key(0x2a, true);
            }
            self.tap(scan);
            if shift {
                self.key(0x2a, false);
            }
        }
    }
}

fn us_key(byte: u8) -> Option<(u16, bool)> {
    if byte == b'!' {
        return Some((0x02, true));
    }
    for (base, row) in [
        (0x02, "1234567890"),
        (0x10, "qwertyuiop"),
        (0x1e, "asdfghjkl"),
        (0x2c, "zxcvbnm"),
    ] {
        if let Some(index) = row.find(byte.to_ascii_lowercase() as char) {
            return Some((base + index as u16, byte.is_ascii_uppercase()));
        }
    }
    None
}

#[test]
fn us_fixture_scan_codes() {
    assert_eq!(us_key(b'A'), Some((0x1e, true)));
    assert_eq!(us_key(b'q'), Some((0x10, false)));
    assert_eq!(us_key(b'!'), Some((0x02, true)));
    assert_eq!(us_key(b'0'), Some((0x0b, false)));
    assert_eq!(us_key(0), None);
}
