//! Headless LaunchServices probe. No GUI kickstarts or GPU plug-in.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::io::{BufRead, BufReader, Read, Seek};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use wsm::{ipc::Client, session::Session};

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/lsregister";
const MAPDB: &str = "com.apple.lsd.mapdb";

fn has_database_records(dump: &str) -> bool {
    // An empty fallback store can report "Database is seeded." and exit 0.
    // Require populated tables, a cache path and at least one bundle record.
    let field = |key: &str| {
        dump.lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(name, value)| (name.trim() == key).then(|| value.trim()))
    };
    let populated = |key| {
        field(key)
            .and_then(|line| line.split_once(" units"))
            .and_then(|(prefix, _)| prefix.split_whitespace().last())
            .and_then(|s| s.parse::<usize>().ok())
            .is_some_and(|count| count > 0)
    };
    populated("Bundle")
        && populated("Type")
        && field("Path").is_some_and(|p| p.starts_with('/') && p.ends_with(".csstore"))
        && field("bundle id").is_some_and(|s| !s.is_empty())
}

#[test]
fn database_output_excludes_usage_and_empty_results() {
    let valid = "Path: /var/folders/test.csstore\nBundle: 128 (128 bytes) 2 units\nType: 4096 (4 KB) 30 units\nbundle id: com.apple.system-library";
    assert!(has_database_records(valid));
    assert!(!has_database_records(&valid.replace("30 units", "0 units")));
    assert!(!has_database_records(
        &valid.replace("/var/folders/test.csstore", "NOT FOUND!")
    ));
    assert!(!has_database_records(
        "Usage: lsregister -dump [table]\nbundle id:   "
    ));
    assert!(!has_database_records("Failed to open database: error"));
}

#[test]
#[ignore = "boots a disposable headless session using local firmware"]
fn launchservices_database_dump() {
    let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
    let data = tempfile::tempdir().unwrap();
    for dir in [
        "private/var/log",
        "private/var/run",
        "private/var/tmp",
        "private/tmp",
        "Library/Preferences",
        "private/var/root/Library/Caches",
        "private/var/root/Library/Preferences",
    ] {
        std::fs::create_dir_all(data.path().join(dir)).unwrap();
    }
    assert!(
        std::env::var_os("WSM_REIMS_DLL").is_none(),
        "unset WSM_REIMS_DLL for headless probe"
    );
    let session = Session::start_phase5(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let worker = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wsm"));
        session
            .configure(&mut cmd)
            .env("WSM_DATA_DIR", data.path())
            .env_remove("WSM_GRAPHICS_PROBE")
            .env("WSM_LAUNCHSERVICES_PROBE", "1")
            .env_remove("WSM_REIMS_DLL")
            .args(["run", "--runtime"])
            .arg(&runtime)
            .stdin(Stdio::null());
        cmd
    };
    let mut init = worker()
        .args(["--trace-exec", "/sbin/launchd"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let trace = init.stderr.take().unwrap();
    thread::spawn(move || {
        for bytes in BufReader::new(trace).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&bytes);
            if line.contains("[wsm] exec pid=")
                || line.contains("error:")
                || line.contains("guest abort")
                || line.contains("com.apple.lsd")
                || std::env::var_os("WSM_TRACE_IMAGE").is_some()
            {
                eprintln!("{line}");
            }
            if let Some((_, exec)) = line.split_once("[wsm] exec pid=")
                && let Some((pid, path)) = exec.split_once(" path=")
                && let Ok(pid) = pid.parse::<u32>()
            {
                let _ = tx.send((pid, path.trim().to_owned()));
            }
        }
    });
    let mut lsd = None;
    let mut observe = |(pid, path): (u32, String)| {
        assert!(
            !["/WindowServer", "/loginwindow", "/logind"]
                .iter()
                .any(|name| path.ends_with(name)),
            "unexpected GUI job {path}"
        );
        if path == "/usr/libexec/lsd" {
            // A respawn can finish building the database after a worker fault.
            // Require the original daemon to survive the entire cold start.
            assert_eq!(*lsd.get_or_insert(pid), pid, "lsd restarted during setup");
        }
        path == "/usr/libexec/configd"
    };
    let deadline = Instant::now() + Duration::from_secs(300);
    while !observe(
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("waiting for configd"),
    ) {}
    let mut query = |args: &[&str], timeout: u64| {
        let mut output = tempfile::tempfile().unwrap();
        let mut child = worker()
            .args([
                "/usr/bin/env",
                "XBS_DISABLE_LIBINFO=YES",
                "OS_ACTIVITY_MODE=disable",
            ])
            .args(args)
            .stdout(output.try_clone().unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(timeout);
        let status = loop {
            assert!(init.try_wait().unwrap().is_none(), "launchd exited");
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            thread::sleep(Duration::from_millis(50));
        };
        output.rewind().unwrap();
        let mut bytes = Vec::new();
        output.take(1 << 20).read_to_end(&mut bytes).unwrap();
        eprintln!(
            "{} status {status:?}, {} stdout bytes sampled",
            args[0],
            bytes.len()
        );
        (status, String::from_utf8_lossy(&bytes).into_owned())
    };
    let print = ["/bin/launchctl", "print", "system/com.apple.lsd"];
    let log_endpoint = |phase: &str, detail: &str| {
        let mut lines = detail.lines().map(str::trim);
        assert!(
            lines.any(|line| line == format!("\"{MAPDB}\" = {{")),
            "missing {MAPDB} {phase}"
        );
        let info: Vec<_> = lines.take_while(|s| *s != "}").collect();
        eprintln!("{phase} {MAPDB} {info:?}");
    };
    let (status, before) = query(&print, 45);
    assert!(
        status.is_some_and(|s| s.success()),
        "lsd registration lookup failed"
    );
    log_endpoint("before", &before);
    let (status, dump) = query(&[LSREGISTER, "-dump"], 600);
    eprintln!(
        "lsregister -dump prefix\n{}",
        dump.chars().take(5200).collect::<String>()
    );
    let (check, after) = query(&print, 45);
    for event in rx.try_iter() {
        observe(event);
    }
    assert!(
        check.is_some_and(|s| s.success()),
        "lsd follow-up lookup failed"
    );
    log_endpoint("after", &after);
    // Endpoint state is diagnostic. It cannot identify individual XPC calls.
    assert!(
        status.is_some_and(|s| s.success()),
        "lsregister failed or timed out"
    );
    assert!(
        has_database_records(&dump),
        "no recognizable LaunchServices database records"
    );
    let pid = lsd.expect("lsd did not exec");
    assert!(
        after
            .lines()
            .any(|line| line.trim() == format!("pid = {pid}"))
    );
    let mut observer = Client::connect(session.connect().unwrap()).unwrap();
    assert!(observer.process_alive(pid) && observer.process_alive(1));
}
