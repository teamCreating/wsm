//! Verify the real launchctl XPC client against the same running PID 1.
#![cfg(all(windows, target_arch = "x86_64"))]

#[path = "common/launchctl.rs"]
mod launchctl;

use std::io::{BufRead, BufReader, Read, Seek};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use wsm::ipc::Client;
use wsm::session::Session;

#[test]
fn service_table_excludes_other_sections() {
    let services = launchctl::services(
        "system = {\n services = {\n  123 - com.apple.notifyd\n  - 0 waiting\n  0 - idle\n }\n 11 - ignored\n}",
    );
    assert_eq!(services.len(), 3);
    assert_eq!(services["com.apple.notifyd"], Some(123));
    assert_eq!(services["waiting"], None);
    assert_eq!(services["idle"], None);
}

#[test]
#[ignore = "boots local wsm-fwprep output (WSM_RUNTIME_DIR or runtime-out)"]
fn print_system_and_notifyd() {
    let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
    let data = tempfile::tempdir().unwrap();
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let worker = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wsm"));
        session
            .configure(&mut cmd)
            .env("WSM_DATA_DIR", data.path())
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
    let trace = init.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(trace).split(b'\n').map_while(Result::ok) {
            let text = String::from_utf8_lossy(&line);
            if let Some((_, msg)) = text.split_once("[wsm] exec pid=")
                && let Some((pid, path)) = msg.split_once(" path=")
                && path.trim() == "/usr/sbin/notifyd"
                && let Ok(pid) = pid.parse::<u32>()
            {
                let _ = tx.send(pid);
            }
        }
    });
    let notifyd = rx
        .recv_timeout(Duration::from_secs(300))
        .expect("notifyd did not exec");
    let mut print = |target: &str| {
        let mut file = tempfile::tempfile().unwrap();
        // Apple Libinfo's build-environment mode limits account lookup to
        // local files. Only the client opts in; launchd still services both
        // real XPC print requests, independently of directory authentication.
        let mut child = worker()
            .args([
                "/usr/bin/env",
                "XBS_DISABLE_LIBINFO=YES",
                "/bin/launchctl",
                "print",
                target,
            ])
            .stdout(file.try_clone().unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(init.try_wait().unwrap().is_none(), "launchd exited");
            if let Some(status) = child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "launchctl print {target} returned {status}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "launchctl print {target} timed out"
            );
            thread::sleep(Duration::from_millis(25));
        }
        file.rewind().unwrap();
        let mut output = String::new();
        file.take(4 << 20).read_to_string(&mut output).unwrap();
        output
    };
    let system = print("system");
    let detail = print("system/com.apple.notifyd");
    assert!(system.starts_with("system = {"));
    let services = launchctl::services(&system);
    assert_eq!(services["com.apple.notifyd"], Some(notifyd));
    assert!(launchctl::endpoints(&system).contains_key("com.apple.system.notification_center"));
    assert!(detail.starts_with("system/com.apple.notifyd = {"));
    assert!(detail.lines().any(|line| line == "\tstate = running"));
    let expected = format!("\tpid = {notifyd}");
    assert!(detail.lines().any(|line| line == expected));
    let mut observer = Client::connect(session.connect().unwrap()).unwrap();
    assert!(observer.process_alive(1));
    for (label, pid) in &services {
        if let Some(pid) = pid {
            assert!(observer.process_alive(*pid), "{label} PID {pid} exited");
        }
    }
    eprintln!("launchctl print system {services:?}, com.apple.notifyd running as PID {notifyd}");
}
