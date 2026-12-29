//! Calibrate on the two AppKit button titles, then watch the presented
//! pixels directly. No guest clock, screenshots or encoding in timed samples.
use super::{Client, Duration, Instant, capture_until, latency, thread, win_input};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SAMPLES: usize = 100;
const RECT: [u32; 4] = [884, 513, 152, 54];
const PLIST: &str = "Library/Preferences/org.wsm.probe.plist";
const BUNDLE: &str = "Users/wsmtest/Applications/WSMProbe.app/Contents";

pub fn executable() -> Option<PathBuf> {
    std::env::var_os("WSM_APPKIT_PROBE").map(PathBuf::from)
}

pub fn install(data: &Path, path: &Path) {
    let bytes = fs::read(path).expect("WSM_APPKIT_PROBE must point to the extracted probe");
    let image = wsm::loader::parse_macho64(&bytes).expect("expected arm64 Mach-O");
    assert_eq!(image.filetype, 2, "expected an executable");
    eprintln!("probe: selected Mach-O CPU subtype {:#x}", image.cpusubtype);
    let bundle = data.join(BUNDLE);
    fs::create_dir_all(bundle.join("MacOS")).unwrap();
    fs::write(bundle.join("MacOS/probe"), bytes).unwrap();
    // Data files default to 0644. Set only the guest's executable mode.
    fs::write(bundle.join("MacOS/probe:wsm.mode"), 0o755u16.to_le_bytes()).unwrap();
    fs::write(
        bundle.join("Info.plist"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>org.wsm.probe</string>
<key>CFBundleName</key><string>WSM Latency Probe</string>
<key>CFBundleExecutable</key><string>probe</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>"#,
    )
    .unwrap();
    fs::write(
        data.join(PLIST),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>org.wsm.probe</string>
<key>ProgramArguments</key><array><string>/{BUNDLE}/MacOS/probe</string></array>
<key>RunAtLoad</key><true/>
<key>ProcessType</key><string>Interactive</string>
</dict></plist>"#
        ),
    )
    .unwrap();
}

fn title(rgba: &[u8]) -> Vec<u8> {
    let [x, y, w, h] = RECT.map(|n| n as usize);
    assert_eq!(rgba.len(), 1920 * 1080 * 4);
    rgba.chunks_exact(1920 * 4)
        .skip(y)
        .take(h)
        .flat_map(|row| row[4 * x..4 * (x + w)].chunks_exact(4))
        .flat_map(|p| [p[2], p[1], p[0], p[3]])
        .collect()
}

// With Aqua appearance the dark title is narrower for "true" than "false".
// Reject blank frames, full-area highlights, sheets and off-center text.
fn ink_width(bgra: &[u8]) -> Option<usize> {
    let w = RECT[2] as usize;
    let (mut left, mut right, mut ink) = (w, 0, 0);
    for (i, p) in bgra.chunks_exact(4).enumerate() {
        if p[..3].iter().all(|&v| v < 128) {
            left = left.min(i % w);
            right = right.max(i % w);
            ink += 1;
        }
    }
    if ink < 150 || left == 0 || right + 1 == w || (left + right + 1).abs_diff(w) > 8 {
        return None;
    }
    Some(right + 1 - left)
}

fn differences(a: &[u8], b: &[u8]) -> u32 {
    a.chunks_exact(4)
        .zip(b.chunks_exact(4))
        .filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 32))
        .count() as u32
}

pub fn measure(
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
            &format!("/{PLIST}"),
        ])
        .spawn()
        .unwrap();
    let cutoff = |secs| deadline.min(Instant::now() + Duration::from_secs(secs));
    let start_limit = cutoff(240);
    let mut previous: Option<(u32, Vec<u8>)> = None;
    let (pid, off, width) = loop {
        assert!(Instant::now() < start_limit, "probe did not show false");
        if let Some(status) = ctl.try_wait().unwrap() {
            assert!(status.success(), "probe bootstrap failed {status}");
        }
        thread::sleep(Duration::from_secs(1));
        let Some(pid) = ipc
            .processes()
            .unwrap()
            .iter()
            .find(|p| p.user[1] == 501 && p.comm.starts_with(b"probe\0"))
            .map(|p| p.pid)
        else {
            assert!(previous.is_none(), "probe exited before displaying false");
            continue;
        };
        let (image, _) = capture_until(ipc, capture, session, "probe", start_limit).unwrap();
        let off = title(&image);
        let width = ink_width(&off);
        eprintln!("probe: pid={pid} initial title width={width:?}");
        if let Some(width @ (56..=77 | 112..=150)) = width
            && let Some((last_pid, last)) = &previous
            && *last_pid == pid
            && *last == off
        {
            break (pid, off, width);
        }
        previous = Some((pid, off));
    };
    assert_eq!(ipc.process_audit_token(pid).unwrap()[6], asid);
    // Keep the pointer well inside the button but outside the watched glyphs.
    let point = (1042. / 1919., 540. / 1079.);
    window.click(point.0, point.1);
    let warmup = cutoff(90);
    let mut retry = Some(cutoff(12));
    let on = loop {
        assert!(ipc.process_alive(pid), "probe exited during warm-up");
        thread::sleep(Duration::from_millis(400));
        let (image, _) = capture_until(ipc, capture, session, "true", warmup).unwrap();
        let on = title(&image);
        eprintln!("probe: warm-up title width={:?}", ink_width(&on));
        if let Some(w) = ink_width(&on)
            && (width * 7 / 10..=width * 94 / 100).contains(&w)
        {
            eprintln!("probe: true width={w}, false width={width}");
            break on;
        }
        assert!(Instant::now() < warmup, "probe did not toggle to true");
        // An inactive application can consume the first click for activation.
        // Only retry an unchanged "false" during calibration, never a sample.
        if retry.is_some_and(|when| Instant::now() >= when) && on == off {
            eprintln!("probe: retrying activation click");
            window.click(point.0, point.1);
            retry = None;
        }
    };
    let changed = differences(&off, &on);
    assert!(changed >= 200, "indistinguishable titles");
    let mut click = |target: &[u8]| {
        assert!(
            Instant::now() < deadline,
            "probe reached the session deadline"
        );
        assert!(ipc.process_alive(pid), "probe exited");
        thread::sleep(Duration::from_millis(150));
        ipc.watch_frame_match(RECT, target.to_vec(), changed / 10)
            .unwrap();
        latency::click_armed(window, ipc, point, RECT, cutoff(90))
    };
    eprintln!("probe: warm-up true -> false {:?}", click(&off));
    let mut samples = [Duration::ZERO; SAMPLES];
    for (i, sample) in samples.iter_mut().enumerate() {
        let n = i + 1;
        let state = n % 2 == 1;
        let elapsed = click(if state { &on } else { &off });
        eprintln!(
            "probe: sample={n} state={state} ms={:.4}",
            elapsed.as_secs_f64() * 1000.
        );
        *sample = elapsed;
    }
    assert!(ipc.process_alive(pid));
    let [p50, p95, p99, max] = summary_ms(samples);
    eprintln!("probe: n={SAMPLES} p50={p50:.3}ms p95={p95:.3}ms p99={p99:.3}ms max={max:.3}ms");
}

fn summary_ms(mut samples: [Duration; SAMPLES]) -> [f64; 4] {
    samples.sort_unstable();
    [50, 95, 99, 100].map(|p| samples[(p * SAMPLES).div_ceil(100) - 1].as_secs_f64() * 1000.)
}

#[test]
fn percentiles_use_nearest_rank_and_keep_the_slowest_click() {
    let samples = std::array::from_fn(|i| Duration::from_millis((100 - i) as u64));
    assert_eq!(summary_ms(samples), [50., 95., 99., 100.]);
}

#[test]
fn title_crop_maps_rgba_to_bgra_and_rejects_uniform_or_shifted_images() {
    let [x, y, w, h] = RECT.map(|n| n as usize);
    let mut desktop = vec![255; 1920 * 1080 * 4];
    assert_eq!(ink_width(&title(&desktop)), None);
    assert_eq!(ink_width(&vec![0; w * h * 4]), None);
    for row in y + 18..y + 34 {
        for col in x + 44..x + 108 {
            let start = (row * 1920 + col) * 4;
            desktop[start..start + 4].copy_from_slice(&[10, 20, 30, 255]);
        }
    }
    let mut off = title(&desktop);
    let start = (18 * w + 44) * 4;
    assert_eq!(off[start..start + 4], [30, 20, 10, 255]);
    assert_eq!(ink_width(&off), Some(64));
    off.rotate_right(40);
    assert_eq!(ink_width(&off), None);
}
