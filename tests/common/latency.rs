//! Host input to the first visibly changed DXGI frame. No WebP encoding,
//! decoding or test poll interval is included in the measured duration.
use super::{Client, Duration, Instant, thread, win_input};
use std::path::Path;
use std::process::Command;
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;

pub const SAMPLES: usize = 6;

pub fn enabled() -> bool {
    std::env::var("WSM_TEST_LATENCY").as_deref() == Ok("1")
}

pub fn click(
    window: &win_input::Window,
    ipc: &mut Client,
    (x, y): (f64, f64),
    rect: [u32; 4],
    threshold: u32,
    deadline: Instant,
) -> Duration {
    let frame = ipc.last_presentation().unwrap().unwrap();
    assert_eq!((frame.width, frame.height), (1920, 1080));
    window.move_to(x, y);
    thread::sleep(Duration::from_millis(150));
    ipc.watch_frame(rect, threshold).unwrap();
    click_armed(window, ipc, (x, y), rect, deadline)
}

pub fn click_armed(
    window: &win_input::Window,
    ipc: &mut Client,
    (x, y): (f64, f64),
    rect: [u32; 4],
    deadline: Instant,
) -> Duration {
    let start = window.click_at(x, y);
    loop {
        if let Some(end) = ipc.frame_change().unwrap() {
            assert!(end > start, "region changed before the click");
            let mut hz = 0;
            unsafe { QueryPerformanceFrequency(&mut hz) };
            let elapsed = Duration::from_secs_f64((end - start) as f64 / hz as f64);
            eprintln!("latency: click ({x:.4},{y:.4}) {elapsed:?}");
            return elapsed;
        }
        assert!(Instant::now() < deadline, "no response at {rect:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn report(name: &str, mut samples: Vec<Duration>) {
    assert_eq!(samples.len(), SAMPLES);
    samples.sort_unstable();
    let median = (samples[(SAMPLES - 1) / 2] + samples[SAMPLES / 2]) / 2;
    eprintln!(
        "latency: {name} n={SAMPLES} median={median:?} max={:?} samples={samples:?}",
        samples.last().unwrap()
    );
    let within = samples.partition_point(|&elapsed| elapsed <= Duration::from_millis(500));
    eprintln!("latency: {name} <=500ms {within}/{SAMPLES}");
    let under = samples.partition_point(|&elapsed| elapsed < Duration::from_secs(1));
    eprintln!("latency: {name} <1000ms {under}/{SAMPLES}");
}

const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Keypad {
    // Centre of the division key, followed by the pitch of the button grid.
    x: usize,
    y: usize,
    pitch: usize,
}

impl Keypad {
    fn locate(rgba: &[u8]) -> Option<Self> {
        // The operator column is gray before activation and orange after it.
        // Locate the five discs even when the glyphs cut holes in them.
        assert_eq!(rgba.len(), WIDTH * HEIGHT * 4);
        let mut mask: Vec<_> = rgba
            .chunks_exact(4)
            .map(|p| p[..3] == [79; 3] || p[0] >= 225 && (100..=190).contains(&p[1]) && p[2] < 85)
            .collect();
        let mut buttons = Vec::new();
        let mut stack = Vec::new();
        for start in 0..mask.len() {
            if !std::mem::take(&mut mask[start]) {
                continue;
            }
            let (mut x0, mut y0) = (start % WIDTH, start / WIDTH);
            let (mut x1, mut y1) = (x0, y0);
            stack.push(start);
            let mut count = 0;
            while let Some(i) = stack.pop() {
                let (x, y) = (i % WIDTH, i / WIDTH);
                count += 1;
                x0 = x0.min(x);
                x1 = x1.max(x);
                y0 = y0.min(y);
                y1 = y1.max(y);
                if x == 0 || y == 0 || x + 1 == WIDTH || y + 1 == HEIGHT {
                    continue;
                }
                for j in [i - 1, i + 1, i - WIDTH, i + WIDTH] {
                    if std::mem::take(&mut mask[j]) {
                        stack.push(j);
                    }
                }
            }
            let size = x1 - x0 + 1;
            if (32..=100).contains(&size)
                && size.abs_diff(y1 - y0 + 1) <= 5
                && count > size * size / 2
            {
                buttons.push(((x0 + x1) / 2, (y0 + y1) / 2, size));
            }
        }
        for &(x, y, size) in &buttons {
            let column: Vec<_> = buttons
                .iter()
                .filter(|&&(u, v, d)| x.abs_diff(u) <= 3 && y <= v && size.abs_diff(d) <= 4)
                .take(5)
                .collect();
            if column.len() != 5 {
                continue;
            }
            let pitch = (column[4].1 - y + 2) / 4;
            if (size..=size + 24).contains(&pitch)
                && x >= pitch * 4
                && y >= pitch * 2
                && x + pitch / 2 < WIDTH
                && y + 4 * pitch < HEIGHT
                && column
                    .iter()
                    .enumerate()
                    .all(|(i, p)| p.1.abs_diff(y + i * pitch) <= 3)
            {
                return Some(Self { x, y, pitch });
            }
        }
        None
    }

    fn digit(self, n: usize) -> (f64, f64) {
        assert!((1..=9).contains(&n));
        let x = self.x - (3 - (n - 1) % 3) * self.pitch;
        let y = self.y + (3 - (n - 1) / 3) * self.pitch;
        (
            x as f64 / (WIDTH - 1) as f64,
            y as f64 / (HEIGHT - 1) as f64,
        )
    }

    fn display(self) -> [u32; 4] {
        let Self { x, y, pitch: p } = self;
        [
            (x - p * 13 / 4) as u32,
            (y - p * 4 / 3) as u32,
            (p * 11 / 3) as u32,
            (p * 4 / 5) as u32,
        ]
    }

    fn digits_visible(self, rgba: &[u8]) -> usize {
        let [x, y, w, h] = self.display().map(|n| n as usize);
        // Count bright glyphs, excluding narrow thousands separators.
        let mut run = 0;
        let mut digits = 0;
        for col in x..x + w {
            if (y..y + h).any(|row| rgba[(row * WIDTH + col) * 4 + 1] > 140) {
                run += 1;
                if run == 7 {
                    digits += 1;
                }
            } else {
                run = 0;
            }
        }
        digits
    }
}

pub fn calculator(
    window: &win_input::Window,
    ipc: &mut Client,
    worker: &impl Fn() -> Command,
    capture: &Path,
    session: u32,
    asid: u32,
    deadline: Instant,
) {
    let mut ctl = worker()
        .args([
            "/usr/bin/env",
            "XBS_DISABLE_LIBINFO=YES",
            "/bin/launchctl",
            "bootstrap",
            "gui/501",
            "/Library/Preferences/org.wsm.calculator.plist",
        ])
        .spawn()
        .unwrap();
    let mut previous = None;
    let (pid, keypad) = loop {
        assert!(
            Instant::now() < deadline,
            "Calculator window did not appear"
        );
        if let Some(status) = ctl.try_wait().unwrap() {
            assert!(status.success(), "Calculator bootstrap failed {status}");
        }
        thread::sleep(Duration::from_secs(2));
        let Some(pid) = ipc
            .processes()
            .unwrap()
            .iter()
            .find(|p| p.user[1] == 501 && p.comm.starts_with(b"Calculator\0"))
            .map(|p| p.pid)
        else {
            continue;
        };
        let Some((rgba, _)) = super::capture_until(ipc, capture, session, "Calculator", deadline)
        else {
            panic!("no desktop frame for Calculator");
        };
        let current = Keypad::locate(&rgba)
            .filter(|keys| keys.digits_visible(&rgba) == 1)
            .map(|keys| (pid, keys));
        if let Some(pair) = current
            && previous == current
        {
            break pair;
        }
        previous = current;
    };
    assert_eq!(ipc.process_audit_token(pid).unwrap()[6], asid);
    eprintln!("latency: Calculator pid={pid} {keypad:?}");
    let mut times = Vec::new();
    for n in 1..=SAMPLES + 1 {
        let cutoff = deadline.min(Instant::now() + Duration::from_secs(90));
        let elapsed = click(window, ipc, keypad.digit(n), keypad.display(), 60, cutoff);
        thread::sleep(Duration::from_millis(900));
        let (rgba, _) = super::capture_until(ipc, capture, session, "digit", cutoff).unwrap();
        let keys = Keypad::locate(&rgba).expect("Calculator keypad disappeared");
        assert!(
            keys.x.abs_diff(keypad.x) <= 2 && keys.y.abs_diff(keypad.y) <= 2,
            "Calculator moved"
        );
        assert_eq!(keys.digits_visible(&rgba), n, "unexpected digit count");
        assert!(ipc.process_alive(pid));
        if n > 1 {
            times.push(elapsed);
        }
    }
    report("Calculator", times);
}

#[test]
fn locate_inactive_and_active_keypads_and_ignore_digit_separators() {
    let mut image = vec![0; WIDTH * HEIGHT * 4];
    let paint = |image: &mut [u8], x: usize, y: usize, rgb: [u8; 3]| {
        let start = (y * WIDTH + x) * 4;
        image[start..start + 3].copy_from_slice(&rgb);
    };
    for color in [[79; 3], [254, 149, 5]] {
        for y in (650usize..=866).step_by(54) {
            for row in y - 23..=y + 23 {
                for col in 683usize..=729 {
                    if col.abs_diff(706).pow(2) + row.abs_diff(y).pow(2) <= 23 * 23 {
                        paint(&mut image, col, row, color);
                    }
                }
            }
        }
        let pad = Keypad::locate(&image).unwrap();
        assert_eq!(
            pad,
            Keypad {
                x: 706,
                y: 650,
                pitch: 54
            }
        );
        assert_eq!(pad.digit(1), (544. / 1919., 812. / 1079.));
        assert_eq!(pad.digit(7), (544. / 1919., 704. / 1079.));
        for x in (660..669).chain(673..678).chain(684..700) {
            paint(&mut image, x, 603, [221; 3]);
        }
        assert_eq!(pad.digits_visible(&image), 2);
    }
}
