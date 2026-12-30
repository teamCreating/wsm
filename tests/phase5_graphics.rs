//! Check sustained desktop content from the firmware's own graphics jobs.
//! Inspect the WSM window for actual login controls during this test.
//! WSM_REQUIRE_STABLE_CONTENT=0 opts into the shorter first-frame smoke test.
//! To check motion, set WSM_REQUIRE_CURSOR_MOVEMENT=1 and move the mouse
//! inside the guest window.
//! WSM_TEST_LOGIN=1 exercises the full login/logout cycle. Set
//! WSM_CAPTURE_FRAMES_DIR to retain evidence for visual inspection.
//! WSM_TEST_STARTUP=1 requires a stable login frame within 60 seconds.
//! WSM_STARTUP_INITIALIZE=1 prepares or finishes a persistent WSM_STARTUP_DATA_DIR.
//! This setup boot waits for lsd to commit the system account's database.
//! WSM_TEST_AQUA=1 checks Finder, the menus, and logout with a single boot deadline.
//! Add WSM_TEST_DEMAND=1 to check a tiered Mach service before submitting the password.
//! Add WSM_TEST_LATENCY=1 to measure menu and Calculator clicks on this desktop.
//! Alternatively set WSM_APPKIT_PROBE to the Actions-built arm64 probe executable.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use wsm::surface::{CursorPresentation, Presentation};
use wsm::{ipc::Client, session::Session};
#[path = "common/appkit.rs"]
mod appkit;
#[path = "common/cursor.rs"]
mod cursor;
#[path = "common/directory.rs"]
mod directory;
#[path = "common/gui_session.rs"]
mod gui_session;
#[path = "common/latency.rs"]
mod latency;
#[path = "common/win_input.rs"]
mod win_input;

const WINDOW_SERVER: &str =
    "/System/Library/PrivateFrameworks/SkyLight.framework/Resources/WindowServer";
const RESOLVED_SERVER: &str =
    "/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer";
const LOGIN: &str = "/System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow";
const LOGIND: &str = "/System/Library/CoreServices/logind";
const SECURITY: &str = "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent";
const STARTUP_LIMIT: Duration = Duration::from_secs(60);
const AQUA_LIMIT: Duration = Duration::from_secs(780);
// On the 1080p display the 1x and 2x password fields overlap at row 970.
const RETURNED_FIELD_Y: f64 = 0.899;

fn canonical_job(path: String) -> String {
    if path == RESOLVED_SERVER {
        WINDOW_SERVER.to_string()
    } else {
        path
    }
}

#[derive(Debug, Default)]
enum Stage<'a> {
    #[default]
    Login,
    Submitted {
        agent: u32,
    },
    LoggingOut {
        logout: gui_session::Logout<'a>,
        agent: u32,
    },
    Returning {
        logout: gui_session::Logout<'a>,
        agent: u32,
    },
}

impl Stage<'_> {
    fn after_logout_request(&self) -> bool {
        matches!(self, Self::LoggingOut { .. } | Self::Returning { .. })
    }
}

#[derive(Default, Debug)]
struct Content {
    // Count solid or cursor-sized frames, including those between polls.
    interruptions: u64,
    start: Option<Duration>,
    frames: u64,
    last_serial: u64,
}

impl Content {
    // The presenter retains its last frame and cumulative counts across
    // session and producer changes. Start counting with the *next* swap.
    fn restart(&mut self, frame: &Presentation) {
        self.last_serial = frame.serial;
        self.interruptions = frame.serial - frame.widespread_count;
        self.frames = 0;
        self.start = None;
    }

    fn observe(&mut self, frame: &Presentation, elapsed: Duration) {
        assert!(frame.nonuniform_count <= frame.serial);
        assert!(frame.widespread_count <= frame.nonuniform_count);
        assert!(!frame.widespread || frame.nonuniform);
        let interruptions = frame.serial - frame.widespread_count;
        assert!(frame.serial >= self.last_serial && interruptions >= self.interruptions);
        assert!(interruptions - self.interruptions <= frame.serial - self.last_serial);
        if frame.serial == self.last_serial {
            return;
        }
        if !frame.widespread || interruptions != self.interruptions {
            self.start = None;
            self.frames = 0;
        }
        if frame.widespread {
            if self.start.is_none() {
                self.start = Some(elapsed);
                self.frames = 1;
            } else {
                self.frames += frame.serial - self.last_serial;
            }
        }
        self.last_serial = frame.serial;
        self.interruptions = interruptions;
    }

    fn stable(&self, elapsed: Duration) -> bool {
        self.frames >= 3
            && self
                .start
                .is_some_and(|t| elapsed - t >= Duration::from_secs(5))
    }

    fn controls_ready(&self, elapsed: Duration) -> bool {
        // SecurityAgent's wallpaper appears before its password controls.
        self.stable(elapsed)
            && self
                .start
                .is_some_and(|start| elapsed - start >= Duration::from_secs(34))
    }
}

#[test]
fn previous_session_cannot_supply_frames_for_the_next_stage() {
    assert_eq!(canonical_job(RESOLVED_SERVER.into()), WINDOW_SERVER);
    let mut content = Content::default();
    let secs = Duration::from_secs;
    let last = desktop(20, 15, true);
    content.observe(&desktop(10, 5, true), secs(1));
    content.observe(&last, secs(7));
    assert!(content.stable(secs(7)));
    content.restart(&last);
    content.observe(&last, secs(8));
    content.observe(&desktop(22, 17, true), secs(42));
    assert!(!content.stable(secs(42)));
    content.observe(&desktop(24, 19, true), secs(47));
    assert!(content.stable(secs(47)));
    assert!(!content.controls_ready(secs(47)));
}

#[derive(Default, Debug)]
struct Cursor {
    serial: u64,
    anchor: Option<[i32; 4]>,
    moved: bool,
}

impl Cursor {
    fn observe(&mut self, cursor: CursorPresentation, frame: &Presentation) {
        assert_eq!(
            cursor.producer_pid, frame.producer_pid,
            "unexpected cursor producer"
        );
        assert!(cursor.serial >= self.serial);
        if cursor.serial == self.serial {
            return;
        }
        self.serial = cursor.serial;
        let visible = cursor.destination.filter(|&[x, y, w, h]| {
            cursor.surface != 0
                && w > 0
                && h > 0
                && x < frame.width as i32
                && y < frame.height as i32
                && x.saturating_add(w) > 0
                && y.saturating_add(h) > 0
        });
        if let (Some([ax, ay, aw, ah]), Some([x, y, w, h])) = (self.anchor, visible)
            && (aw, ah) == (w, h)
        {
            if !self.moved && (x.abs_diff(ax) >= 32 || y.abs_diff(ay) >= 32) {
                eprintln!("WindowServer cursor moved from ({ax},{ay}) to ({x},{y}) at {cursor:?}");
                self.moved = true;
            }
        } else {
            // Hiding, an unknown position or changing cursor size is not motion.
            self.anchor = visible;
        }
    }
}

fn desktop(serial: u64, nonuniform_count: u64, nonuniform: bool) -> Presentation {
    Presentation {
        serial,
        producer_pid: 130,
        image: WINDOW_SERVER.into(),
        surface: 4,
        width: 1920,
        height: 1080,
        nonuniform,
        nonuniform_count,
        widespread: nonuniform,
        widespread_count: nonuniform_count,
    }
}

#[test]
fn stable_content_excludes_single_frames_and_unobserved_solid_swaps() {
    let mut content = Content::default();
    let seconds = Duration::from_secs;
    let flash = desktop(74, 1, true);
    content.observe(&flash, seconds(0));
    content.observe(&flash, seconds(10));
    assert!(!content.stable(seconds(10)));
    content.observe(&desktop(75, 1, false), seconds(11));
    content.observe(&desktop(76, 2, true), seconds(12));
    content.observe(&desktop(78, 4, true), seconds(14));
    assert!(!content.stable(seconds(14)));
    // One solid and one nonuniform frame arrived between samples.
    content.observe(&desktop(80, 5, true), seconds(18));
    assert!(!content.stable(seconds(18)));
    content.observe(&desktop(82, 7, true), seconds(23));
    assert!(content.stable(seconds(23)));
    content.observe(&desktop(83, 7, false), seconds(24));
    assert!(!content.stable(seconds(24)));
}

#[test]
fn cursor_only_frames_interrupt_stable_content_even_between_polls() {
    let mut content = Content::default();
    let seconds = Duration::from_secs;
    let frame = |serial, widespread_count, widespread| Presentation {
        widespread,
        widespread_count,
        ..desktop(serial, serial, true)
    };
    content.observe(&frame(1, 0, false), seconds(0));
    content.observe(&frame(9, 0, false), seconds(5));
    assert!(!content.stable(seconds(5)));
    content.observe(&frame(10, 1, true), seconds(6));
    content.observe(&frame(12, 3, true), seconds(11));
    assert!(content.stable(seconds(11)));
    // Frame 13 was cursor-only, although every frame was nonuniform.
    content.observe(&frame(14, 4, true), seconds(12));
    assert!(!content.stable(seconds(12)));
    content.observe(&frame(16, 6, true), seconds(17));
    assert!(content.stable(seconds(17)));
    content.observe(&frame(17, 6, false), seconds(18));
    assert!(!content.stable(seconds(18)));
}

#[test]
fn cursor_motion_needs_two_distinct_visible_destinations() {
    let mut cursor = Cursor::default();
    let frame = desktop(1, 0, false);
    let layer = |serial, surface, destination| CursorPresentation {
        serial,
        surface,
        destination,
        producer_pid: frame.producer_pid,
    };
    for sample in [
        layer(1, 6, Some([100, 40, 128, 128])),
        layer(2, 0, Some([0, 0, 128, 128])),
        layer(3, 7, Some([200, 40, 128, 128])),
        layer(4, 7, None),
        layer(5, 7, Some([1920, 500, 128, 128])),
        layer(6, 7, Some([0, 0, 128, 128])),
        layer(7, 8, Some([100, 80, 64, 64])),
        layer(8, 9, Some([131, 80, 64, 64])),
    ] {
        cursor.observe(sample, &frame);
        assert!(!cursor.moved);
    }
    cursor.observe(layer(9, 9, Some([132, 80, 64, 64])), &frame);
    assert!(cursor.moved);
}

#[test]
#[should_panic(expected = "unexpected cursor producer")]
fn foreign_cursor_layer_is_rejected() {
    Cursor::default().observe(
        CursorPresentation {
            serial: 1,
            producer_pid: 131,
            surface: 7,
            destination: Some([10, 20, 128, 128]),
        },
        &desktop(1, 0, false),
    );
}

#[test]
#[ignore = "needs local firmware, WSM_REIMS_DLL and an interactive Windows desktop"]
fn window_server_desktop() {
    let boot_start = Instant::now();
    let started_at = std::time::SystemTime::now();
    assert!(std::env::var_os("WSM_REIMS_DLL").is_some());
    let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
    let login = std::env::var("WSM_TEST_LOGIN").as_deref() == Ok("1");
    let startup = std::env::var("WSM_TEST_STARTUP").as_deref() == Ok("1");
    if startup {
        let unix_micros = started_at
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros();
        eprintln!("startup: measurement start unix_us={unix_micros}");
    }
    let aqua = std::env::var("WSM_TEST_AQUA").as_deref() == Ok("1");
    assert!(
        aqua || std::env::var("WSM_TEST_DEMAND").as_deref() != Ok("1"),
        "WSM_TEST_DEMAND requires WSM_TEST_AQUA=1"
    );
    let probe = appkit::executable();
    assert!(
        !latency::enabled() || probe.is_none(),
        "select one latency test"
    );
    let latency = latency::enabled() || probe.is_some();
    assert!(!latency || aqua);
    assert!(usize::from(login) + usize::from(startup) + usize::from(aqua) <= 1);
    let observe_prompt = startup || aqua;
    let restored_data = std::env::var_os("WSM_STARTUP_DATA_DIR").map(|dir| {
        assert!(!dir.is_empty(), "WSM_STARTUP_DATA_DIR must not be empty");
        PathBuf::from(dir)
    });
    assert!(restored_data.is_none() || startup);
    let initialize_startup = std::env::var("WSM_STARTUP_INITIALIZE").as_deref() == Ok("1");
    assert!(!initialize_startup || restored_data.is_some());
    let temp_data = restored_data
        .is_none()
        .then(|| tempfile::tempdir().unwrap());
    let data = restored_data
        .as_deref()
        .or_else(|| temp_data.as_ref().map(|d| d.path()))
        .unwrap();
    let password = temp_data
        .as_ref()
        .map(|dir| directory::local_user(dir, &runtime));
    let capture = std::env::var_os("WSM_CAPTURE_FRAMES_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from);
    let scratch =
        ((login || observe_prompt) && capture.is_none()).then(|| tempfile::tempdir().unwrap());
    let capture = capture
        .as_deref()
        .or_else(|| scratch.as_ref().map(|d| d.path()));
    // Model an installed system with an existing local account. Only the
    // isolated fixture has finished Setup Assistant.
    let setup_done = data.join("private/var/db/.AppleSetupDone");
    if initialize_startup && !setup_done.exists() {
        directory::local_user_at(data, &runtime);
        std::fs::create_dir_all(setup_done.parent().unwrap()).unwrap();
        std::fs::File::create_new(&setup_done).unwrap();
    } else if temp_data.is_some() {
        std::fs::File::create_new(setup_done).unwrap();
    } else {
        assert!(
            setup_done.is_file(),
            "expected the Data volume from a graphical boot"
        );
    }
    for dir in [
        "private/var/log",
        "private/var/run",
        "private/var/tmp",
        "private/tmp",
        "Library/Preferences",
        "private/var/root/Library/Caches",
        "Users/wsmtest/Library/Application Support",
        "Users/wsmtest/Library/Autosave Information",
        "Users/wsmtest/Library/Caches",
        "Users/wsmtest/Library/Containers",
        "Users/wsmtest/Library/Group Containers",
        "Users/wsmtest/Library/Preferences",
        "Users/wsmtest/Library/Saved Application State",
    ] {
        std::fs::create_dir_all(data.join(dir)).unwrap();
    }
    if (aqua || login) && temp_data.is_some() {
        if latency {
            std::fs::create_dir_all(data.join("Users/wsmtest/Library/Keychains")).unwrap();
        }
        if let Some(path) = probe {
            appkit::install(data, &path);
        } else if latency {
            std::fs::write(data.join("Library/Preferences/org.wsm.calculator.plist"), r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>Label</key><string>org.wsm.calculator</string>
<key>ProgramArguments</key><array><string>/System/Applications/Calculator.app/Contents/MacOS/Calculator</string></array>
<key>RunAtLoad</key><true/>
<key>ProcessType</key><string>Interactive</string>
</dict></plist>"#).unwrap();
        }
        if std::env::var("WSM_AQUA_FIRST_LOGIN").as_deref() != Ok("1") {
            seed_configured_aqua_account(data, Path::new(&runtime));
        }
        if aqua {
            restore_aqua_launchservices_cache(data);
        }
    }
    let daemon = env!("CARGO_BIN_EXE_wsm-sessiond");
    let start_session = || {
        match capture {
            Some(dir) => Session::start_phase5_with_capture(daemon, dir),
            None => Session::start_phase5(daemon),
        }
        .unwrap()
    };
    let configure_worker = |session: &Session| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wsm"));
        session
            .configure(&mut cmd)
            .env("WSM_DATA_DIR", data)
            .env_remove("WSM_LAUNCHSERVICES_PROBE")
            .args(["run", "--runtime"])
            .arg(&runtime)
            .stdin(Stdio::null());
        cmd
    };
    let session = start_session();
    let startup_frames = startup.then(|| StartupFrames::new(capture.unwrap(), session.id()));
    let worker = || configure_worker(&session);
    let mut init = worker()
        .args((!observe_prompt).then_some("--trace-exec"))
        .arg("/sbin/launchd")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let trace = init.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let (domain_tx, domain_events) = mpsc::channel();
    thread::spawn(move || {
        for (line, bytes) in BufReader::new(trace)
            .split(b'\n')
            .map_while(Result::ok)
            .enumerate()
        {
            let text = String::from_utf8_lossy(&bytes);
            eprintln!("{text}");
            if let Some(event) = gui_session::DomainEvent::parse(&text) {
                let _ = domain_tx.send(event);
            }
            // launchd claims PID 1 before an observer attaches.
            if observe_prompt && line == 0 {
                let _ = tx.send(None);
            }
            if let Some((_, msg)) = text.split_once("[wsm] exec pid=")
                && let Some((pid, path)) = msg.split_once(" path=")
                && let Ok(pid) = pid.parse::<u32>()
            {
                let _ = tx.send(Some((pid, path.trim().to_string())));
            }
        }
    });
    if observe_prompt {
        // Diagnostics can observe slow boots without changing the startup limit.
        let observation_limit = std::env::var("WSM_STARTUP_OBSERVE_SECONDS")
            .ok()
            .filter(|_| startup)
            .map(|limit| {
                Duration::from_secs(limit.parse().expect("invalid startup observation limit"))
            })
            .unwrap_or(if initialize_startup {
                Duration::from_secs(600)
            } else if aqua {
                Duration::from_secs(270)
            } else {
                STARTUP_LIMIT
            })
            .max(STARTUP_LIMIT);
        rx.recv_timeout(observation_limit.saturating_sub(boot_start.elapsed()))
            .expect("launchd produced no startup output before the deadline");
        let elapsed = login_frame(
            &session,
            &worker,
            &mut init,
            boot_start,
            observation_limit,
            startup_frames,
        );
        if aqua {
            aqua_desktop(
                &session,
                &worker,
                &mut init,
                capture.unwrap(),
                password.as_deref().unwrap(),
                boot_start
                    + if latency {
                        Duration::from_secs(2400)
                    } else {
                        AQUA_LIMIT
                    },
                &domain_events,
            );
        } else if initialize_startup {
            wait_for_launchservices_store(
                data,
                Path::new(&runtime),
                &mut init,
                boot_start + observation_limit,
            );
            eprintln!(
                "startup: initialized persistent Data volume in {:?} (login frame at {elapsed:?})",
                boot_start.elapsed()
            );
        } else {
            assert!(
                elapsed < STARTUP_LIMIT,
                "login frame appeared after {elapsed:?}"
            );
        }
        return;
    }
    // The first boot can spend several minutes enumerating the physical
    // display and building Vulkan pipelines before the first SwapBegin.
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut jobs = std::collections::HashMap::new();
    let mut observer = None;
    // logind requests a dedicated console instance of the multi-instance
    // loginwindow job. Kickstarting its base label creates a second session.
    for image in [LOGIND, WINDOW_SERVER, LOGIN] {
        if image == WINDOW_SERVER {
            let mut ctl = kickstart_window_server(&worker);
            loop {
                if let Some(status) = ctl.try_wait().unwrap() {
                    assert!(status.success(), "kickstart WindowServer returned {status}");
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "kickstart WindowServer timed out"
                );
                thread::sleep(Duration::from_millis(50));
            }
        }
        while !jobs.contains_key(image) {
            let (pid, path) = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| panic!("waiting for {image}: {e}"))
                .unwrap();
            jobs.insert(canonical_job(path), pid);
        }
        let ipc =
            observer.get_or_insert_with(|| Client::connect(session.connect().unwrap()).unwrap());
        assert!(
            ipc.process_alive(jobs[image]),
            "{image} exited during startup"
        );
    }
    let mut ipc = observer.unwrap();
    let mut presented = None;
    let mut saw_content = false;
    let mut saw_widespread = false;
    let mut content = Content::default();
    let mut cursor = Cursor::default();
    let mut measure = login || std::env::var("WSM_MEASURE_CURSOR").as_deref() == Ok("1");
    let mut stage = Stage::Login;
    let mut next_probe = Duration::ZERO;
    let mut next_desktop_check = Duration::ZERO;
    let mut stable = gui_session::Stable::default();
    let mut stable_finder = gui_session::Stable::default();
    let mut domain = gui_session::State::Pending;
    let require_stable = std::env::var("WSM_REQUIRE_STABLE_CONTENT").as_deref() != Ok("0");
    let require_movement = std::env::var("WSM_REQUIRE_CURSOR_MOVEMENT").as_deref() == Ok("1");
    let observe = std::env::var("WSM_OBSERVE_SECONDS")
        .map(|s| {
            s.parse::<u64>()
                .expect("WSM_OBSERVE_SECONDS must be an integer")
        })
        .unwrap_or(if login {
            1800
        } else if require_stable {
            600
        } else {
            10
        })
        .max(10);
    loop {
        assert!(init.try_wait().unwrap().is_none(), "launchd exited");
        let mut replaced = false;
        for (pid, path) in rx.try_iter().flatten() {
            let path = canonical_job(path);
            if matches!(path.as_str(), WINDOW_SERVER | LOGIN | SECURITY) {
                eprintln!("login: {path} pid={pid} in {stage:?}");
                if stage.after_logout_request() {
                    replaced = true;
                    cursor.anchor = None;
                }
            }
            jobs.insert(path, pid);
        }
        assert!(ipc.process_alive(jobs[LOGIND]), "logind exited");
        if !stage.after_logout_request() {
            for path in [WINDOW_SERVER, LOGIN] {
                assert!(
                    ipc.process_alive(jobs[path]),
                    "{path} PID {} exited",
                    jobs[path]
                );
            }
        }
        thread::sleep(Duration::from_millis(100));
        let Some(frame) = ipc.last_presentation().unwrap() else {
            assert!(Instant::now() < deadline, "no WindowServer frame presented");
            continue;
        };
        assert!(matches!(
            frame.image.as_str(),
            WINDOW_SERVER | RESOLVED_SERVER
        ));
        assert!(frame.width > 0 && frame.height > 0);
        if frame.nonuniform_count > 0 && !saw_content {
            eprintln!("WindowServer nonuniform content detected by frame {frame:?}");
            saw_content = true;
        }
        if frame.widespread_count > 0 && !saw_widespread {
            eprintln!("WindowServer widespread content detected by frame {frame:?}");
            saw_widespread = true;
        }
        let start = *presented.get_or_insert_with(|| {
            eprintln!("WindowServer frame {frame:?}");
            Instant::now()
        });
        let elapsed = start.elapsed();
        if login && elapsed >= Duration::from_secs(observe) {
            panic!(
                "login: timed out after {elapsed:?} in {stage:?}, gui/501 {domain:?}, {frame:?} {content:?}"
            );
        }
        let probe = |ipc: &mut Client| {
            let result = gui_session::probe(&worker, ipc, Duration::from_secs(45)).unwrap();
            eprintln!("login: gui/501 {result:?} at {:?}", start.elapsed());
            result
        };
        // The bootstrap domain can disappear while the old producer is
        // still shutting down. Keep observing it across process restarts.
        if let Stage::LoggingOut {
            ref mut logout,
            agent,
        } = stage
        {
            if elapsed >= next_probe {
                let gone = logout
                    .probe(&worker, &mut ipc, Duration::from_secs(45))
                    .unwrap();
                next_probe = start.elapsed() + Duration::from_secs(10);
                if gone {
                    domain = gui_session::State::Absent;
                    stage = Stage::Returning {
                        logout: *logout,
                        agent,
                    };
                    content.restart(&ipc.last_presentation().unwrap().unwrap());
                    eprintln!("login: original Aqua process exited and domain absent");
                }
            }
            continue;
        }
        if stage.after_logout_request()
            && (replaced
                || frame.producer_pid != jobs[WINDOW_SERVER]
                || !ipc.process_alive(frame.producer_pid)
                || !ipc.process_alive(jobs[LOGIN]))
        {
            // last_presentation survives the old WindowServer's exit.
            content.restart(&frame);
            continue;
        }
        assert_eq!(frame.producer_pid, jobs[WINDOW_SERVER]);
        content.observe(&frame, elapsed);
        if let Some(layer) = ipc.last_cursor_presentation().unwrap()
            && (!stage.after_logout_request() || layer.producer_pid == frame.producer_pid)
        {
            cursor.observe(layer, &frame);
        }
        if measure
            && content.stable(elapsed)
            && let Some(window) = win_input::Window::find(session.id())
        {
            cursor::measure(&window, &mut ipc, &frame);
            cursor.moved = true;
            measure = false;
        }
        if !login {
            if elapsed < Duration::from_secs(observe) {
                continue;
            }
            eprintln!("WindowServer after {elapsed:?} last frame {frame:?} {content:?} {cursor:?}");
            assert!(
                !require_stable || content.stable(elapsed),
                "expected consecutive widespread desktop frames for at least five seconds"
            );
            assert!(!measure, "cursor timing was requested but never ran");
            if std::env::var_os("WSM_REQUIRE_CONTENT").is_some() {
                assert!(
                    saw_content,
                    "only solid-color desktop frames were presented"
                );
            }
            break;
        }

        let dir = capture.unwrap();
        match stage {
            Stage::Login
                if !measure && content.controls_ready(elapsed)
                // All automatic capture milestones must precede typing.
                && frame.widespread_count >= 64 =>
            {
                let Some(&agent) = jobs.get(SECURITY) else {
                    continue;
                };
                if !ipc.process_alive(agent) {
                    continue;
                }
                let Some(window) = win_input::Window::find(session.id()) else {
                    continue;
                };
                snapshot(&mut ipc, dir, session.id(), "login")
                    .expect("no desktop capture for login");
                focus_field(&window, 0.89);
                window.type_ascii(password.as_deref().unwrap());
                thread::sleep(Duration::from_secs(5));
                window.tap(0x1c);
                eprintln!("login: submitted test account at {:?}", start.elapsed());
                next_probe = start.elapsed() + Duration::from_secs(25);
                stage = Stage::Submitted { agent };
            }
            Stage::Submitted { agent } if elapsed >= next_probe => {
                let result = probe(&mut ipc);
                if result != domain || ipc.process_alive(agent) || ipc.process_alive(jobs[SECURITY])
                {
                    content.restart(&ipc.last_presentation().unwrap().unwrap());
                }
                domain = result;
                stable.observe(domain, start.elapsed());
                let finder = ipc
                    .processes()
                    .unwrap()
                    .into_iter()
                    .find(|p| p.user[1] == 501 && p.comm.starts_with(b"Finder\0"));
                let finder = finder_state(&mut ipc, finder.map(|p| p.pid));
                stable_finder.observe(finder, start.elapsed());
                next_probe = start.elapsed() + Duration::from_secs(8);
                if let gui_session::State::Running { pid, asid, .. } = domain
                    && let gui_session::State::Running {
                        pid: finder,
                        asid: finder_asid,
                        ..
                    } = finder
                    && finder_asid == asid
                    && stable_finder.ready()
                    && stable.ready()
                    && content.stable(elapsed)
                    && elapsed >= next_desktop_check
                    && let Some(window) = win_input::Window::find(session.id())
                {
                    let Some(desktop) = snapshot(&mut ipc, dir, session.id(), "Aqua") else {
                        next_desktop_check = start.elapsed() + Duration::from_secs(45);
                        eprintln!(
                            "login: Aqua desktop idle (no new frame in 30s), continuing to wait for menu bar"
                        );
                        continue;
                    };
                    next_desktop_check = start.elapsed() + Duration::from_secs(45);
                    if !desktop.menu_visible {
                        eprintln!("login: waiting for the foreground application's menu bar");
                        continue;
                    }
                    if !desktop_menus(
                        &window,
                        &mut ipc,
                        dir,
                        session.id(),
                        desktop,
                        start + Duration::from_secs(observe),
                    ) {
                        continue;
                    }
                    let current = ipc.last_presentation().unwrap().unwrap();
                    content.observe(&current, start.elapsed());
                    if !content.stable(start.elapsed())
                        || !ipc.process_alive(pid)
                        || !ipc.process_alive(finder)
                    {
                        continue;
                    }
                    eprintln!(
                        "login: Finder PID {finder} in Aqua session {asid} passed both menu checks"
                    );
                    let logout = gui_session::Logout::begin(asid, pid, finder, &domain_events);
                    window.logout();
                    eprintln!("login: requested logout at {:?}", start.elapsed());
                    domain = gui_session::State::Pending;
                    stage = Stage::LoggingOut { logout, agent };
                    next_probe = start.elapsed() + Duration::from_secs(5);
                }
            }
            Stage::Returning {
                ref mut logout,
                agent,
            } if content.controls_ready(elapsed) => {
                let Some(&new_agent) = jobs.get(SECURITY) else {
                    continue;
                };
                if new_agent == agent || !ipc.process_alive(new_agent) {
                    continue;
                }
                let Some(window) = win_input::Window::find(session.id()) else {
                    continue;
                };
                focus_field(&window, RETURNED_FIELD_Y);
                let empty = snapshot(&mut ipc, dir, session.id(), "returned login")
                    .expect("no desktop capture for returned login");
                window.type_ascii("x");
                thread::sleep(Duration::from_secs(5));
                let filled = snapshot(&mut ipc, dir, session.id(), "test character")
                    .expect("no desktop capture for test character");
                window.tap(0x0e);
                thread::sleep(Duration::from_secs(5));
                let cleared = snapshot(&mut ipc, dir, session.id(), "after backspace")
                    .expect("no desktop capture for after backspace");
                assert!(
                    empty.returned_field_responded(&filled, &cleared),
                    "no reversible input response in returned login field"
                );
                assert!(
                    logout
                        .probe(&worker, &mut ipc, Duration::from_secs(45))
                        .unwrap(),
                    "could not reconfirm logout after input: {logout:?}"
                );
                assert!(
                    ipc.process_alive(new_agent)
                        && ipc.process_alive(jobs[LOGIN])
                        && ipc.process_alive(frame.producer_pid)
                );
                let current = ipc.last_presentation().unwrap().unwrap();
                assert_eq!(current.producer_pid, frame.producer_pid);
                content.observe(&current, start.elapsed());
                assert!(
                    content.stable(start.elapsed()),
                    "login page interrupted during input"
                );
                eprintln!(
                    "login: returned login page accepted and cleared input at {:?}",
                    start.elapsed()
                );
                break;
            }
            _ => {}
        }
    }
    assert!(
        !require_movement || cursor.moved,
        "no visible WindowServer cursor displacement of at least 32 pixels on either axis"
    );
}

fn kickstart_window_server(worker: &impl Fn() -> Command) -> std::process::Child {
    worker()
        .args([
            "/usr/bin/env",
            "XBS_DISABLE_LIBINFO=YES",
            "/bin/launchctl",
            "kickstart",
            "system/com.apple.WindowServer",
        ])
        .spawn()
        .unwrap()
}

#[derive(Debug)]
struct StartupFrames<'a> {
    dir: &'a Path,
    session: u32,
    owner: Option<(u32, u32)>,
    confirmed: bool,
    next_capture: Duration,
}

impl<'a> StartupFrames<'a> {
    fn new(dir: &'a Path, session: u32) -> Self {
        // Check before launchd starts. A daemon PID can be reused, and the
        // presenter deliberately refuses to overwrite an old capture.
        let prefix = format!("wsm-{session}-frame-");
        for entry in std::fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().starts_with(&prefix),
                "stale startup frame {name:?} in {}",
                dir.display()
            );
        }
        Self {
            dir,
            session,
            owner: None,
            confirmed: false,
            next_capture: Duration::ZERO,
        }
    }

    fn check(
        &mut self,
        ipc: &mut Client,
        agent: Option<u32>,
        content: &mut Content,
        current: &Presentation,
        start: Instant,
    ) -> bool {
        let owner = agent.map(|pid| (pid, current.producer_pid));
        if self.owner != owner {
            // The latest swap may predate the process observation. Only a
            // subsequent swap can qualify, including after a process restart.
            self.owner = owner;
            self.confirmed = false;
            content.restart(current);
        }
        if owner.is_none() || current.serial == content.last_serial {
            return self.confirmed;
        }
        let mut after = content.last_serial;
        if current.serial - current.widespread_count != content.interruptions {
            // A solid or cursor-only swap broke the previous stable interval.
            self.confirmed = false;
            after = current.serial - 1;
        }
        if !current.widespread || self.confirmed {
            return self.confirmed;
        }
        if let Some(path) = self.account_after(after, current) {
            eprintln!(
                "startup: account visible at {:?} in {}",
                start.elapsed(),
                path.display()
            );
            self.confirmed = true;
        } else if start.elapsed() >= self.next_capture {
            // Automatic milestones may all fall on the Apple progress bar.
            // Arm at most one additional capture per two seconds of swaps.
            ipc.capture_next_frame().unwrap();
            self.next_capture = start.elapsed() + Duration::from_secs(2);
        }
        self.confirmed
    }

    fn account_after(&self, after: u64, current: &Presentation) -> Option<PathBuf> {
        // sessiond publishes each serial only after finishing its WebP.
        for serial in after + 1..=current.serial {
            let path = self
                .dir
                .join(format!("wsm-{}-frame-{serial:06}.webp", self.session));
            let file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => panic!("open {}: {e}", path.display()),
            };
            let pixels = desktop_rgba(file, current);
            if account_visible(&pixels, current.width as usize, current.height as usize) {
                return Some(path);
            }
        }
        None
    }
}

// The fixture's white account label occupies rows 861–882 at 1080p, or
// 933–954 before the password field opens. Look for several high-contrast
// strokes on both sides of center in consecutive rows. A single progress
// bar has only one leading edge, and the clock is outside this region.
fn account_visible(pixels: &[u8], width: usize, height: usize) -> bool {
    let mut consecutive = 0;
    for row in pixels
        .chunks_exact(width * 4)
        .take(height * 92 / 100)
        .skip(height * 77 / 100)
    {
        let mut strokes = [0; 2];
        for x in (width * 45 / 100).max(2)..width * 55 / 100 {
            let i = 4 * x;
            if row[i..i + 3].iter().all(|&c| c >= 224)
                && row[i - 4..i - 1].iter().any(|&c| c < 224)
                && row[i - 8..i - 5].iter().all(|&c| c < 192)
            {
                strokes[usize::from(x >= width / 2)] += 1;
            }
        }
        if strokes[0] >= 3 && strokes[1] >= 3 && strokes[0] + strokes[1] >= 8 {
            consecutive += 1;
            if consecutive >= 6 {
                return true;
            }
        } else {
            consecutive = 0;
        }
    }
    false
}

#[test]
fn startup_requires_the_lower_account_label_with_or_without_the_password_field() {
    let (w, h) = (1920, 1080);
    let mut wallpaper = vec![0; w * h * 4];
    for (y, row) in wallpaper.chunks_exact_mut(w * 4).enumerate() {
        row.fill((y / 8) as u8);
    }
    assert!(!account_visible(&wallpaper, w, h));
    for row in wallpaper.chunks_exact_mut(w * 4).skip(100).take(120) {
        for x in (890..1030).step_by(12) {
            row[x * 4..(x + 5) * 4].fill(255);
        }
    }
    // Clock above, progress bar below, even at the label's height.
    for row in wallpaper.chunks_exact_mut(w * 4).skip(865).take(10) {
        row[840 * 4..1080 * 4].fill(255);
    }
    assert!(!account_visible(&wallpaper, w, h));
    for y in [861, 933] {
        let mut image = wallpaper.clone();
        for row in image.chunks_exact_mut(w * 4).skip(y).take(22) {
            row.fill(80);
            for x in (890..1030).step_by(12) {
                row[x * 4..(x + 5) * 4].fill(255);
            }
        }
        assert!(account_visible(&image, w, h));
    }
}

#[test]
fn startup_uses_only_new_completed_frames_for_this_agent_and_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut frames = StartupFrames::new(dir.path(), 42);
    let (w, h) = (480, 270);
    let mut image = vec![0; w * h * 4];
    for row in image.chunks_exact_mut(w * 4).skip(215).take(10) {
        for x in (220..260).step_by(5) {
            row[x * 4..(x + 2) * 4].fill(255);
        }
    }
    let mut encoded = Vec::new();
    image_webp::WebPEncoder::new(&mut encoded)
        .encode(&image, w as u32, h as u32, image_webp::ColorType::Rgba8)
        .unwrap();
    for (session, serial) in [(42, 10), (99, 11), (42, 13)] {
        let file = format!("wsm-{session}-frame-{serial:06}.webp");
        std::fs::write(dir.path().join(file), &encoded).unwrap();
    }
    let mut ipc = Client::default();
    let mut content = Content::default();
    let start = Instant::now();
    let mut observe = |agent, serial| {
        let current = Presentation {
            width: w as u32,
            height: h as u32,
            ..desktop(serial, serial, true)
        };
        let ready = frames.check(&mut ipc, Some(agent), &mut content, &current, start);
        content.observe(&current, start.elapsed());
        ready
    };
    assert!(!observe(100, 10)); // Already present when the agent appeared.
    assert!(!observe(100, 11)); // A different daemon's capture.
    assert!(!observe(100, 12)); // No matching completed WebP yet.
    assert!(observe(100, 14)); // Includes the intervening swap at 13.
    assert!(!observe(101, 14)); // A new agent cannot reuse that evidence.
}

fn login_frame(
    session: &Session,
    worker: &impl Fn() -> Command,
    init: &mut std::process::Child,
    start: Instant,
    observation_limit: Duration,
    mut startup_frames: Option<StartupFrames<'_>>,
) -> Duration {
    let deadline = start + observation_limit;
    let mut ipc = Client::connect(session.connect().unwrap()).unwrap();
    let mut kickstart = None;
    let mut first_frame = false;
    let mut security_agent = None;
    let mut content = Content::default();
    let mut frame = None;
    while Instant::now() < deadline {
        assert!(init.try_wait().unwrap().is_none(), "launchd exited");
        let processes = ipc.processes().unwrap();
        let process = |name: &[u8]| {
            processes
                .iter()
                .find(|p| {
                    p.comm.starts_with(name) && p.comm.get(name.len()).is_none_or(|&b| b == 0)
                })
                .map(|p| p.pid)
        };
        let agent = process(b"SecurityAgent");
        if kickstart.is_none() && process(b"logind").is_some() {
            kickstart = Some(kickstart_window_server(worker));
        }
        if let Some(child) = &mut kickstart
            && let Some(status) = child.try_wait().unwrap()
        {
            assert!(status.success(), "kickstart WindowServer returned {status}");
        }
        if agent.is_some() && security_agent.is_none() {
            security_agent = Some(start.elapsed());
            eprintln!("startup: SecurityAgent running at {:?}", start.elapsed());
            if let Some(previous) = &frame {
                // Only accept login content presented after SecurityAgent
                // entered service; the earlier wallpaper is not the login UI.
                content.restart(previous);
            }
        }
        frame = ipc.last_presentation().unwrap();
        if let Some(current) = &frame {
            assert!(matches!(
                current.image.as_str(),
                WINDOW_SERVER | RESOLVED_SERVER
            ));
            if !first_frame {
                eprintln!(
                    "startup: first WindowServer presentation at {:?}",
                    start.elapsed()
                );
                first_frame = true;
            }
            let account_ready = startup_frames
                .as_mut()
                .is_none_or(|frames| frames.check(&mut ipc, agent, &mut content, current, start));
            content.observe(current, start.elapsed());
            if account_ready
                && content.stable(start.elapsed())
                && agent.is_some()
                && process(b"loginwindow").is_some()
                && processes.iter().any(|p| p.pid == current.producer_pid)
            {
                let elapsed = start.elapsed();
                eprintln!("startup: stable login frame at {elapsed:?}");
                return elapsed;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "login prompt still unready after {observation_limit:?} (SecurityAgent {security_agent:?}; {frame:?}; {content:?}; {startup_frames:?})"
    );
}

fn encode_system_version(version: &str) -> i64 {
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    i64::from((major << 24) | (minor << 16) | (patch << 8))
}

fn encode_build_version(build: &str) -> i64 {
    let bytes = build.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let train: u32 = build[..i].parse().unwrap_or(0);
    let letter = bytes
        .get(i)
        .filter(|b| b.is_ascii_uppercase())
        .map(|&b| u32::from(b - b'A'))
        .unwrap_or(0);
    if bytes.get(i).is_some_and(u8::is_ascii_uppercase) {
        i += 1;
    }
    let seq_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let seq: u32 = build[seq_start..i].parse().unwrap_or(0);
    let sub = bytes
        .get(i)
        .filter(|b| b.is_ascii_lowercase())
        .map(|&b| u32::from(b - b'a' + 1))
        .unwrap_or(0);
    i64::from((train << 21) | (letter << 16) | (seq << 5) | sub)
}

fn system_version(runtime: &Path) -> plist::Dictionary {
    plist::Value::from_file(runtime.join("rootfs/System/Library/CoreServices/SystemVersion.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap()
}

fn seed_configured_aqua_account(data: &Path, runtime: &Path) {
    let version = system_version(runtime);
    let product = version["ProductVersion"].as_string().unwrap();
    let build = version["ProductBuildVersion"].as_string().unwrap();
    let home = data.join("Users/wsmtest");
    let prefs = home.join("Library/Preferences");
    // loginwindow compares ~/Library/Preferences/loginwindow.plist's build
    // stamp before deciding whether to run UserAccountUpdater / MiniBuddy.
    // Stamp the current firmware version so an already-configured local
    // account skips first-login OOBE and enters Aqua directly.
    let mut loginwindow = plist::Dictionary::new();
    loginwindow.insert("SystemVersionStampAsString".into(), product.into());
    loginwindow.insert("BuildVersionStampAsString".into(), build.into());
    loginwindow.insert(
        "SystemVersionStampAsNumber".into(),
        encode_system_version(product).into(),
    );
    loginwindow.insert(
        "BuildVersionStampAsNumber".into(),
        encode_build_version(build).into(),
    );
    plist::Value::Dictionary(loginwindow)
        .to_writer_binary(std::fs::File::create_new(prefs.join("loginwindow.plist")).unwrap())
        .unwrap();
    // MiniLauncherPlugin checks ~/.skipbuddy as a cookie file if UAU ever runs.
    std::fs::File::create_new(home.join(".skipbuddy")).unwrap();
    // .AppleSetupDone describes the installation. MiniBuddy also tracks
    // which setup screens this account has seen, and at which OS version.
    let mut setup = plist::Dictionary::new();
    for key in [
        "DidSeeAccessibility",
        "DidSeeActivationLock",
        "DidSeeAppearanceSetup",
        "DidSeeApplePaySetup",
        "DidSeeAppStore",
        "DidSeeAutoUpdatePrompt",
        "DidSeeCloudSetup",
        "DidSeeLockdownMode",
        "DidSeePrivacy",
        "DidSeeScreenTime",
        "DidSeeSiriSetup",
        "DidSeeSyncSetup",
        "DidSeeSyncSetup2",
        "DidSeeTermsOfAddress",
        "DidSeeTouchIDSetup",
        "DidSeeiCloudLoginForStorageServices",
    ] {
        setup.insert(key.into(), true.into());
    }
    for key in [
        "LastSeenAgeRangeSelectionProductVersion",
        "LastSeenCloudProductVersion",
        "LastSeenDiagnosticsProductVersion",
        "LastSeenGlassTintUpsellProductVersion",
        "LastSeeniCloudStorageServicesProductVersion",
        "LastSeenIntelligenceProductVersion",
        "LastSeenSiriProductVersion",
        "LastSeenStorageServicesProductVersion",
        "LastSeenSyncProductVersion",
        "PreviousSystemVersion",
        "InitialSetupProductVersion",
    ] {
        setup.insert(key.into(), product.into());
    }
    for key in [
        "LastSeenBuddyBuildVersion",
        "PreviousBuildVersion",
        "InitialSetupBuildVersion",
        "PreviousOSBuild",
    ] {
        setup.insert(key.into(), build.into());
    }
    setup.insert("InitialAccountOnMac".into(), true.into());
    setup.insert("SkipBuddy".into(), true.into());
    setup.insert(
        "InitialAccountSetupDate".into(),
        plist::Date::from(std::time::SystemTime::now()).into(),
    );
    setup.insert("SkipFirstLoginOptimization".into(), true.into());
    plist::Value::Dictionary(setup)
        .to_writer_binary(
            std::fs::File::create_new(prefs.join("com.apple.SetupAssistant.plist")).unwrap(),
        )
        .unwrap();
}

fn committed_launchservices_store(vault: &Path, build: &str) -> std::io::Result<Option<PathBuf>> {
    // The SystemDataOnly snapshot precedes application registration. lsd
    // replaces the main file atomically, using "(...~)" names while writing.
    let stamp = format!("\0{build}\0");
    for entry in std::fs::read_dir(vault)? {
        let entry = entry?;
        let name = entry.file_name();
        let schema = name
            .to_str()
            .and_then(|name| name.strip_prefix("com.apple.LaunchServices-"))
            .and_then(|name| name.strip_suffix("-v2.csstore"));
        if schema.and_then(|s| s.parse::<u32>().ok()).is_none() || !entry.file_type()?.is_file() {
            continue;
        }
        // Even the final name can hold an unseeded database after a short
        // first boot. Check for the firmware build carried by a seeded store.
        let bytes = std::fs::read(entry.path())?;
        if bytes.starts_with(b"bdsl") && bytes.windows(stamp.len()).any(|s| s == stamp.as_bytes()) {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

fn wait_for_launchservices_store(
    data: &Path,
    runtime: &Path,
    init: &mut std::process::Child,
    deadline: Instant,
) {
    use sha2::{Digest, Sha256};

    // Match GuestVfs::vault_host for the root lsd, even on a Data volume
    // with other users' LaunchServices stores.
    let root =
        "/private/var/folders/zz/zyxvpxvq6csfxvn_n0000000000000/0/com.apple.LaunchServices.dv";
    let vault = data
        .join(".wsm-vaults")
        .join(format!("{:x}", Sha256::digest(root)));
    let version = system_version(runtime);
    let build = version["ProductBuildVersion"].as_string().unwrap();
    eprintln!("startup: waiting for lsd to commit the {build} LaunchServices database");
    while Instant::now() < deadline {
        assert!(init.try_wait().unwrap().is_none(), "launchd exited");
        match committed_launchservices_store(&vault, build) {
            Ok(Some(path)) => {
                eprintln!(
                    "startup: found committed LaunchServices store {}",
                    path.display()
                );
                return;
            }
            Ok(None) => {}
            // The vault or main file can appear or be replaced between polls.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("checking {}: {error}", vault.display()),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_secs(2)));
    }
    panic!(
        "lsd did not commit a LaunchServices database for {build} in {}",
        vault.display()
    );
}

#[test]
fn startup_needs_a_committed_main_store_for_the_current_build() {
    let vault = tempfile::tempdir().unwrap();
    let store = "com.apple.LaunchServices-35651616-v2.csstore";
    let main = vault.path().join(store);
    let seeded = b"bdsl\0example\x0026C62\0";
    let check = || committed_launchservices_store(vault.path(), "26C62").unwrap();
    std::fs::write(vault.path().join(format!("SystemDataOnly-{store}")), seeded).unwrap();
    let pending = "com.apple.LaunchServices-35651616-v2(abcd~).csstore";
    std::fs::write(vault.path().join(pending), seeded).unwrap();
    assert_eq!(check(), None);
    for stale in [
        b"bdsl\0\0".as_slice(),
        b"bdsl\x0026C620\0",
        b"bdsl\x0026C61\0",
    ] {
        std::fs::write(&main, stale).unwrap();
        assert_eq!(check(), None);
    }
    std::fs::write(&main, seeded).unwrap();
    assert_eq!(check(), Some(main));
}

fn restore_aqua_launchservices_cache(data: &Path) {
    let Some(source) = std::env::var_os("WSM_AQUA_VAULT_CACHE").filter(|p| !p.is_empty()) else {
        return;
    };
    // Directory data streams hold the vault class and flags. Copy only
    // committed stores into the disposable fixture and let lsd validate them.
    let result = Command::new("robocopy.exe")
        .arg(source)
        .arg(data.join(".wsm-vaults"))
        .args([
            "com.apple.LaunchServices-*-v2.csstore",
            "SystemDataOnly-com.apple.LaunchServices-*-v2.csstore",
            "/S",
            "/DCOPY:DAT",
            "/XJ",
            "/R:0",
            "/W:0",
            "/NFL",
            "/NDL",
            "/NP",
        ])
        .output()
        .expect("copy the LaunchServices checkpoint");
    assert!(
        matches!(result.status.code(), Some(1..=7)),
        "could not restore LaunchServices stores: {}",
        String::from_utf8_lossy(&result.stdout)
    );
    eprintln!("login: restored LaunchServices stores to the test Data volume");
}

fn finder_state(ipc: &mut Client, pid: Option<u32>) -> gui_session::State {
    if let Some(pid) = pid
        && let Ok(token) = ipc.process_audit_token(pid)
        && token[0] == 501
        && token[1] == 501
        && token[5] == pid
        && !matches!(token[6], 0 | 100_001 | u32::MAX)
    {
        gui_session::State::Running {
            label: "com.apple.Finder",
            pid,
            asid: token[6],
        }
    } else {
        gui_session::State::Pending
    }
}

fn aqua_desktop(
    session: &Session,
    worker: &impl Fn() -> Command,
    init: &mut std::process::Child,
    capture: &Path,
    password: &str,
    deadline: Instant,
    domain_events: &mpsc::Receiver<gui_session::DomainEvent>,
) {
    let mut ipc = Client::connect(session.connect().unwrap()).unwrap();
    // Finish automatic frame captures before sending the test password.
    while !ipc
        .last_presentation()
        .unwrap()
        .is_some_and(|f| f.widespread_count >= 64)
    {
        assert!(
            Instant::now() < deadline,
            "Aqua login frames did not settle"
        );
        thread::sleep(Duration::from_millis(100));
    }
    let window = win_input::Window::find(session.id()).expect("login window disappeared");
    let process_named = |ipc: &mut Client, name: &[u8]| {
        ipc.processes()
            .unwrap()
            .into_iter()
            .find(|p| p.comm.starts_with(name) && p.comm.get(name.len()) == Some(&0))
            .map(|p| p.pid)
    };
    let login_agent = process_named(&mut ipc, b"SecurityAgent").expect("login agent disappeared");
    if std::env::var("WSM_TEST_DEMAND").as_deref() == Ok("1") {
        gui_session::check_demand(worker, &mut ipc, deadline);
    }
    window.type_ascii(password);
    window.tap(0x1c);
    let submitted = Instant::now();
    eprintln!("diag-enter {}",std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros());
    eprintln!("login: submitted test account for Aqua smoke test");
    let mut stable = gui_session::Stable::default();
    let mut last_state = gui_session::State::Pending;
    let mut domain = gui_session::State::Pending;
    let mut next_status = Instant::now();
    while Instant::now() < deadline {
        assert!(init.try_wait().unwrap().is_none(), "launchd exited");
        let processes = ipc.processes().unwrap();
        let finder = processes
            .iter()
            .find(|p| p.user[1] == 501 && p.comm.starts_with(b"Finder\0"));
        if finder.is_some() || Instant::now() >= next_status {
            // Once launchctl has verified the Aqua job, use its audit token
            // each poll. Avoid booting two more workers for every screenshot.
            if !gui_session::still_running(domain, &mut ipc) {
                domain = gui_session::probe(
                    worker,
                    &mut ipc,
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(15)),
                )
                .unwrap();
            }
            if Instant::now() >= next_status {
                let visible: Vec<_> = processes
                    .iter()
                    .filter(|p| p.user[1] == 501)
                    .map(|p| {
                        String::from_utf8_lossy(&p.comm)
                            .trim_end_matches('\0')
                            .to_owned()
                    })
                    .filter(|name| {
                        matches!(
                            name.as_str(),
                            "Finder"
                                | "Dock"
                                | "ControlCenter"
                                | "SystemUIServer"
                                | "WindowManager"
                                | "Setup Assistant"
                                | "MenuBarAgent"
                                | "SecurityAgent"
                                | "loginwindow"
                                | "WindowServer"
                        )
                    })
                    .collect();
                eprintln!(
                    "login: post-authentication {domain:?} processes={visible:?} at {:?}",
                    submitted.elapsed()
                );
                next_status = Instant::now() + Duration::from_secs(30);
            }
        }
        last_state = finder_state(&mut ipc, finder.map(|p| p.pid));
        stable.observe(last_state, submitted.elapsed());
        if let gui_session::State::Running { pid, asid, .. } = last_state
            && let gui_session::State::Running {
                pid: aqua,
                asid: aqua_asid,
                ..
            } = domain
            && asid == aqua_asid
            && stable.ready()
            && let Some(desktop) = snapshot_until(
                &mut ipc,
                capture,
                session.id(),
                "Aqua menu bar",
                deadline.min(Instant::now() + Duration::from_secs(10)),
            )
            && desktop_menus(&window, &mut ipc, capture, session.id(), desktop, deadline)
            && ipc.process_alive(pid)
            && ipc.process_alive(aqua)
        {
            if appkit::executable().is_some() {
                eprintln!(
                    "login: Finder PID {pid} ready {:?} after submission",
                    submitted.elapsed()
                );
                if std::env::var_os("WSM_DIAG_STOP").is_some() { return; }
                appkit::measure(
                    &window,
                    &mut ipc,
                    worker,
                    capture,
                    session.id(),
                    asid,
                    deadline,
                );
                return;
            }
            eprintln!(
                "login: Finder PID {pid} and interactive menu ready {:?} after submission",
                submitted.elapsed()
            );
            if latency::enabled() {
                latency::calculator(
                    &window,
                    &mut ipc,
                    worker,
                    capture,
                    session.id(),
                    asid,
                    deadline,
                );
                return;
            }
            let mut logout = gui_session::Logout::begin(asid, aqua, pid, domain_events);
            let mut logged_out = |ipc: &mut Client| {
                logout
                    .probe(worker, ipc, remaining_probe_time(deadline))
                    .unwrap()
            };
            window.logout();
            eprintln!("login: requested logout through the Aqua shortcut");
            while Instant::now() < deadline {
                assert!(
                    init.try_wait().unwrap().is_none(),
                    "launchd exited during logout"
                );
                if !ipc.process_alive(pid)
                    && !ipc.process_alive(login_agent)
                    && let Some(agent) = process_named(&mut ipc, b"SecurityAgent")
                    && agent != login_agent
                    && logged_out(&mut ipc)
                    && returned_login_responds(&window, &mut ipc, capture, session.id(), deadline)
                    && ipc.process_alive(agent)
                    && logged_out(&mut ipc)
                {
                    eprintln!(
                        "login: Aqua domain gone and returned login accepted and cleared input"
                    );
                    return;
                }
                thread::sleep(Duration::from_millis(500));
            }
            panic!("Aqua logout did not return to an interactive login before the deadline");
        }
        thread::sleep(Duration::from_secs(2));
    }
    if let Some(pid) = process_named(&mut ipc, b"Setup Assistant") {
        eprintln!("login: Setup Assistant PID {pid} still present at the deadline");
    }
    panic!(
        "Aqua menu and Finder unready {:?} after submission (Finder: {last_state:?})",
        submitted.elapsed()
    );
}

fn remaining_probe_time(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(5))
}

fn returned_login_responds(
    window: &win_input::Window,
    ipc: &mut Client,
    capture: &Path,
    session: u32,
    deadline: Instant,
) -> bool {
    let cutoff = |seconds| deadline.min(Instant::now() + Duration::from_secs(seconds));
    window.click(0.49, RETURNED_FIELD_Y);
    thread::sleep(Duration::from_millis(400));
    let Some(empty) = snapshot_until(ipc, capture, session, "returned login", cutoff(10)) else {
        return false;
    };
    window.type_ascii("xxx");
    let typed_until = cutoff(10);
    let mut typed = None;
    while Instant::now() < typed_until {
        let Some(sample) =
            snapshot_until(ipc, capture, session, "returned login typed", typed_until)
        else {
            break;
        };
        if changed_field_pixels(&empty.field, &sample.field) > empty.field.len() / 160
            || changed_field_pixels(&empty.compact_field, &sample.compact_field)
                > empty.compact_field.len() / 160
        {
            typed = Some(sample);
            break;
        }
        thread::sleep(Duration::from_millis(500));
    }
    for _ in 0..3 {
        window.tap(0x0e);
    }
    thread::sleep(Duration::from_secs(1));
    typed.is_some_and(|typed| {
        snapshot_until(ipc, capture, session, "returned login cleared", cutoff(10))
            .is_some_and(|cleared| empty.returned_field_responded(&typed, &cleared))
    })
}

fn desktop_menus(
    window: &win_input::Window,
    ipc: &mut Client,
    capture: &Path,
    session: u32,
    mut desktop: Snapshot,
    deadline: Instant,
) -> bool {
    // An idle desktop need not present another frame until the next click.
    // Each verified close is already the baseline for the following menu.
    let measure = latency::enabled();
    let probe = appkit::executable().is_some();
    if measure || probe {
        if let Some(y) = desktop.keychain_cancel {
            // The disposable account has no login keychain yet. Only click
            // Cancel on the recognized sheet, never the default reset action.
            eprintln!("latency: cancelling missing keychain prompt");
            window.click(965. / 1919., y as f64 / 1079.);
            thread::sleep(Duration::from_secs(4));
            return false;
        }
        if !desktop.wallpaper {
            return false;
        }
    }
    if desktop.menu_visible && desktop.dropdown_visible {
        // A previous cold launch may have completed after the open timeout.
        window.tap(0x01);
        return false;
    }
    if probe {
        return desktop.menu_visible;
    }
    let started = Instant::now();
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..=if measure { latency::SAMPLES } else { 0 } {
        for (i, menu) in [("Apple", 0.014), ("Finder", 0.038)]
            .into_iter()
            .enumerate()
        {
            if !desktop.menu_visible || Instant::now() >= deadline {
                return false;
            }
            let Some((closed, elapsed)) = menu_interactive(
                window,
                ipc,
                capture,
                session,
                menu,
                &desktop,
                deadline,
                round > 0,
            ) else {
                assert!(
                    !measure || round == 0,
                    "menu measurement failed in round {round}"
                );
                return false;
            };
            if round > 0 {
                samples[i].push(elapsed.unwrap());
            }
            desktop = closed;
        }
        if measure && round == 0 {
            eprintln!(
                "latency: both menu warm-ups including dismissal {:?}",
                started.elapsed()
            );
        }
    }
    if measure {
        for (name, series) in ["Apple", "Finder"].into_iter().zip(samples) {
            latency::report(name, series);
        }
    }
    true
}

fn menu_interactive(
    window: &win_input::Window,
    ipc: &mut Client,
    capture: &Path,
    session: u32,
    (menu, x): (&str, f64),
    before: &Snapshot,
    deadline: Instant,
    measure: bool,
) -> Option<(Snapshot, Option<Duration>)> {
    let cutoff = |seconds| deadline.min(Instant::now() + Duration::from_secs(seconds));
    let open_deadline = cutoff(if latency::enabled() { 90 } else { 20 });
    let elapsed = if measure {
        // Same area and threshold as the independent screenshot check below.
        let threshold = before.menu_area.len() as u32 / 80 + 1;
        Some(latency::click(
            window,
            ipc,
            (x, 0.013),
            [0, 38, 384, 322],
            threshold,
            open_deadline,
        ))
    } else {
        window.click(x, 0.013);
        None
    };
    let mut opened = None;
    let stage = format!("waiting for {menu} menu to open");
    while Instant::now() < open_deadline {
        thread::sleep(Duration::from_millis(400));
        let Some(frame) = snapshot_until(ipc, capture, session, &stage, open_deadline) else {
            break;
        };
        let changed = changed_field_pixels(&before.menu_area, &frame.menu_area);
        if changed > before.menu_area.len() / 80 && frame.dropdown_visible {
            eprintln!("login: {menu} menu opened ({changed} changed pixels)");
            opened = Some(changed);
            break;
        }
    }
    let dismiss = || {
        if latency::enabled() {
            // A transient dialog can own keyboard focus. Click on empty
            // desktop outside both menus to dismiss without choosing an item.
            window.click(0.32, 0.12);
        } else {
            window.tap(0x01);
        }
    };
    dismiss();
    let close_deadline = cutoff(if latency::enabled() { 90 } else { 15 });
    let Some(changed) = opened else {
        eprintln!("login: {menu} menu did not open before the deadline");
        return None;
    };
    // A menu can be painted before it accepts input. Retry dismissal only
    // while fresh frames still show the popup, within the original deadline.
    let mut retry_at = cutoff(if latency::enabled() { 20 } else { 4 });
    let mut remaining = changed;
    let stage = format!("waiting for {menu} menu to close");
    while Instant::now() < close_deadline {
        thread::sleep(Duration::from_millis(400));
        let Some(closed) = snapshot_until(ipc, capture, session, &stage, close_deadline) else {
            break;
        };
        remaining = changed_field_pixels(&before.menu_area, &closed.menu_area);
        if closed.menu_visible && !closed.dropdown_visible && remaining < changed / 8 {
            eprintln!("login: {menu} menu closed ({remaining} changed pixels)");
            return Some((closed, elapsed));
        }
        if !measure
            && closed.menu_visible
            && !closed.dropdown_visible
            && remaining > before.menu_area.len() / 5
        {
            // The login wallpaper appeared during warm-up. Start over with
            // a fresh baseline instead of dismissing an already closed menu.
            eprintln!("login: desktop background changed during {menu} warm-up");
            return None;
        }
        if remaining >= changed / 2 && Instant::now() >= retry_at && Instant::now() < close_deadline
        {
            eprintln!(
                "login: {menu} menu still visible ({remaining} changed pixels), retrying dismissal"
            );
            dismiss();
            retry_at = cutoff(if latency::enabled() { 20 } else { 4 });
        }
    }
    eprintln!("login: {menu} menu did not close ({remaining} changed pixels)");
    None
}

fn focus_field(window: &win_input::Window, y: f64) {
    window.move_to(0.49, y);
    thread::sleep(Duration::from_secs(5));
    window.click(0.49, y);
    thread::sleep(Duration::from_secs(8));
}

struct Snapshot {
    field: Vec<u8>,
    compact_field: Vec<u8>,
    menu_visible: bool,
    dropdown_visible: bool,
    wallpaper: bool,
    keychain_cancel: Option<usize>,
    menu_area: Vec<u8>,
}

impl Snapshot {
    fn from_rgba(image: &[u8], w: usize, h: usize) -> Self {
        // After logout SecurityAgent can draw at 1x instead of 2x on the
        // same display. Sample the placeholder at both scales (per mille).
        let stride = w * 4;
        let field = |left, top, right, bottom| {
            image
                .chunks_exact(stride)
                .take(h * bottom / 1000)
                .skip(h * top / 1000)
                .flat_map(|row| {
                    row[w * left / 1000 * 4..w * right / 1000 * 4]
                        .iter()
                        .copied()
                })
                .collect()
        };
        let menu_area: Vec<u8> = image
            .chunks_exact(stride)
            .take(h / 3)
            .skip(h / 28)
            .flat_map(|row| row[..w / 5 * 4].iter().copied())
            .collect();
        // Several lines of high-contrast text below the menu bar. A wallpaper
        // replacing the black background can also change the whole region.
        let dropdown_visible = menu_area
            .chunks_exact(w / 5 * 4)
            .take(h / 6)
            .filter(|row| {
                row.chunks_exact(4)
                    .zip(row[4..].chunks_exact(4))
                    .filter(|(a, b)| a[1].abs_diff(b[1]) >= 64)
                    .nth(11)
                    .is_some()
            })
            .nth(9)
            .is_some();
        let pixel = |x: usize, y: usize| &image[(y * w + x) * 4..][..3];
        // On the test account the missing-keychain sheet wraps long item
        // names to another line. Its default button turns gray when the
        // sheet loses focus. Require the gold padlock and both button edges.
        let keychain_cancel = if (w, h) == (1920, 1080)
            && [(755, 270), (775, 252), (1150, 252), (1010, 330)]
                .into_iter()
                .all(|(x, y)| pixel(x, y) == [255; 3])
            && matches!(pixel(777, 319), [230..=245, 145..=165, 35..=55])
        {
            [367, 378].into_iter().find(|&y| {
                let button = pixel(1029, y);
                (button == [0, 122, 255] || button == [236; 3])
                    && [y - 9, y + 8]
                        .into_iter()
                        .all(|v| pixel(935, v) == [236; 3] && pixel(1029, v) == button)
                    && [y - 14, y + 14]
                        .into_iter()
                        .all(|v| pixel(935, v) == [255; 3] && pixel(1029, v) == [255; 3])
            })
        } else {
            None
        };
        Self {
            wallpaper: pixel(w / 4, h / 8).iter().any(|&v| v > 32),
            keychain_cancel,
            field: field(430, 860, 570, 900),
            compact_field: field(465, 900, 535, 920),
            menu_visible: menu_visible(image, w, h),
            dropdown_visible,
            menu_area,
        }
    }

    fn returned_field_responded(&self, typed: &Self, cleared: &Self) -> bool {
        // Require a reversible change within one layout across all three frames.
        field_responded(&self.field, &typed.field, &cleared.field)
            || field_responded(
                &self.compact_field,
                &typed.compact_field,
                &cleared.compact_field,
            )
    }
}

// On the test display the foreground application's menus occupy the top
// left. Require horizontal text edges across multiple labels. The gradient
// that appears during login, the wallpaper and the clock are insufficient.
fn menu_visible(pixels: &[u8], width: usize, height: usize) -> bool {
    let mut bands = [0usize; 5];
    for row in pixels.chunks_exact(width * 4).take(height / 40) {
        for (i, count) in bands.iter_mut().enumerate() {
            let left = width * i / 20;
            let right = width * (i + 1) / 20;
            *count += (left + 1..right)
                .filter(|&x| {
                    let g = 4 * x + 1;
                    row[g].abs_diff(row[g - 4]) >= 64
                })
                .count();
        }
    }
    bands.iter().filter(|&&n| n >= 40).count() >= 3
}

#[test]
fn keychain_sheet_tracks_wrapping_and_inactive_buttons() {
    for (y, button) in [(367, [0, 122, 255]), (378, [236; 3])] {
        let mut pixels = vec![255; 1920 * 1080 * 4];
        for v in y - 12..y + 12 {
            for (x, color) in [(935, [236; 3]), (1029, button)] {
                let offset = (v * 1920 + x) * 4;
                pixels[offset..offset + 3].copy_from_slice(&color);
            }
        }
        assert_eq!(
            Snapshot::from_rgba(&pixels, 1920, 1080).keychain_cancel,
            None
        );
        let lock = (319 * 1920 + 777) * 4;
        pixels[lock..lock + 3].copy_from_slice(&[237, 155, 47]);
        assert_eq!(
            Snapshot::from_rgba(&pixels, 1920, 1080).keychain_cancel,
            Some(y)
        );
    }
}

#[test]
fn wallpaper_change_cannot_stand_in_for_a_dropdown() {
    let mut pixels = vec![0; 1920 * 1080 * 4];
    let black = Snapshot::from_rgba(&pixels, 1920, 1080);
    pixels.fill(185);
    let wall = Snapshot::from_rgba(&pixels, 1920, 1080);
    assert!(changed_field_pixels(&black.menu_area, &wall.menu_area) > black.menu_area.len() / 80);
    assert!(!wall.dropdown_visible);
    for y in 45..66 {
        for x in (40..180).step_by(5) {
            pixels[(y * 1920 + x) * 4 + 1] = 0;
        }
    }
    assert!(Snapshot::from_rgba(&pixels, 1920, 1080).dropdown_visible);
}

#[test]
fn desktop_needs_application_menus_beyond_a_gradient_or_clock() {
    let (width, height) = (1920, 1080);
    let mut pixels = vec![0u8; 4 * width * height];
    for (y, row) in pixels.chunks_exact_mut(width * 4).take(80).enumerate() {
        row.fill(160 - 2 * y as u8);
        row[4 * 1810..].fill(255);
    }
    assert!(!menu_visible(&pixels, width, height));
    for row in pixels.chunks_exact_mut(width * 4).take(22).skip(6) {
        for x in (20..330).step_by(6) {
            row[4 * x..4 * x + 8].fill(255);
        }
    }
    assert!(menu_visible(&pixels, width, height));
}

// Request exactly one completed desktop frame. The display writes its
// lossless WebP image before publishing the corresponding serial.
// Returns `None` if WindowServer emits no new frame within 30 seconds (e.g. a
// static desktop); `capture_next_frame` remains armed for the next frame.
fn snapshot(ipc: &mut Client, dir: &Path, session: u32, stage: &str) -> Option<Snapshot> {
    snapshot_until(
        ipc,
        dir,
        session,
        stage,
        Instant::now() + Duration::from_secs(30),
    )
}

fn desktop_rgba(file: std::fs::File, current: &Presentation) -> Vec<u8> {
    let mut decoder = image_webp::WebPDecoder::new(BufReader::new(file)).unwrap();
    assert_eq!(decoder.dimensions(), (current.width, current.height));
    assert!(decoder.has_alpha(), "desktop capture must use RGBA");
    let mut image = vec![0; 4 * current.width as usize * current.height as usize];
    decoder.read_image(&mut image).unwrap();
    image
}

fn snapshot_until(
    ipc: &mut Client,
    dir: &Path,
    session: u32,
    stage: &str,
    deadline: Instant,
) -> Option<Snapshot> {
    let (image, current) = capture_until(ipc, dir, session, stage, deadline)?;
    Some(Snapshot::from_rgba(
        &image,
        current.width as usize,
        current.height as usize,
    ))
}

fn capture_until(
    ipc: &mut Client,
    dir: &Path,
    session: u32,
    stage: &str,
    deadline: Instant,
) -> Option<(Vec<u8>, Presentation)> {
    let previous = ipc.last_presentation().unwrap().unwrap();
    let mut serial = previous.serial;
    ipc.capture_next_frame().unwrap();
    loop {
        let current = ipc.last_presentation().unwrap().unwrap();
        assert_eq!(previous.producer_pid, current.producer_pid);
        while serial < current.serial {
            serial += 1;
            let path = dir.join(format!("wsm-{session}-frame-{serial:06}.webp"));
            if !path.exists() {
                continue;
            }
            eprintln!("login: {stage} captured at {}", path.display());
            let image = desktop_rgba(std::fs::File::open(path).unwrap(), &current);
            return Some((image, current));
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

// A blinking caret alone changes fewer pixels than removing the placeholder.
// Ignore alpha and slight changes in the translucent background.
fn field_responded(empty: &[u8], typed: &[u8], cleared: &[u8]) -> bool {
    if empty.len() != typed.len() || empty.len() != cleared.len() {
        return false;
    }
    let restored = empty
        .chunks_exact(4)
        .zip(typed.chunks_exact(4))
        .zip(cleared.chunks_exact(4))
        .filter(|((a, b), c)| {
            (0..3).any(|i| a[i].abs_diff(b[i]) > 32) && (0..3).all(|i| a[i].abs_diff(c[i]) < 12)
        })
        .count();
    eprintln!("login: restored password field pixels {restored}");
    restored > empty.len() / 4 / 40
}

fn changed_field_pixels(empty: &[u8], typed: &[u8]) -> usize {
    empty
        .chunks_exact(4)
        .zip(typed.chunks_exact(4))
        .filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 32))
        .count()
}

#[test]
fn returned_password_field_requires_reversible_input_at_either_scale() {
    let mut image = vec![128; 1920 * 1080 * 4];
    let empty = Snapshot::from_rgba(&image, 1920, 1080);
    for y in [947, 981] {
        let mut sample = |width: usize| {
            image.fill(128);
            for row in y - 7..y + 7 {
                let start = (row * 1920 + 896) * 4;
                image[start..start + width * 4].fill(240);
            }
            Snapshot::from_rgba(&image, 1920, 1080)
        };
        assert!(!empty.returned_field_responded(&sample(2), &empty));
        let typed = sample(40);
        assert!(!empty.returned_field_responded(&typed, &typed));
        assert!(empty.returned_field_responded(&typed, &empty));
    }
}

#[test]
fn input_response_requires_restoration_of_more_than_a_caret() {
    let empty = vec![128; 4000];
    let mut typed = empty.clone();
    typed[..80].fill(255);
    assert!(!field_responded(&empty, &typed, &empty));
    typed[..400].fill(255);
    assert!(!field_responded(&empty, &typed, &typed));
    assert!(field_responded(&empty, &typed, &empty));
}
