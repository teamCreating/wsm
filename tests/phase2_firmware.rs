//! Opt-in end-to-end checks against a locally prepared Apple runtime.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn run(runtime: &Path, args: &[&str]) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wsm"))
        .args(["run", "--runtime"])
        .arg(runtime)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("launch wsm");
    // Drain the pipe while waiting. Inherit stderr so guest failures are visible.
    let mut stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut output = String::new();
        stdout.read_to_string(&mut output).unwrap();
        output
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{args:?} timed out after 30s");
        }
        thread::sleep(Duration::from_millis(20));
    };
    let output = reader.join().unwrap();
    assert!(
        status.success(),
        "{args:?} returned {status}, stdout={output:?}"
    );
    output
}

#[test]
#[ignore = "requires a local IPSW runtime with Cryptex1,AppOS"]
fn safari_bundle_and_frameworks_resolve_through_cryptex_links() {
    let dir = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
    let paths = [
        "/System/Cryptexes/App/System/Applications/Safari.app/Contents/MacOS/Safari",
        "/Applications/Safari.app/Contents/Info.plist",
        "/Applications/Safari.app/Contents/Resources/AppIconUpdated.icns",
        "/System/Library/PrivateFrameworks/Safari.framework/Resources/Info.plist",
        "/System/Library/Frameworks/WebKit.framework/Resources/Info.plist",
    ];
    let mut args = vec!["/bin/ls", "-1L"];
    args.extend(paths);
    let output = run(Path::new(&dir), &args);
    for path in paths {
        assert!(output.lines().any(|line| line == path), "{path}: {output}");
    }
}

#[test]
#[ignore = "requires local wsm-fwprep output (WSM_RUNTIME_DIR or runtime-out)"]
fn official_arm64e_cli() {
    let dir = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
    let runtime = Path::new(&dir);
    assert!(
        runtime.join("manifest.json").is_file(),
        "missing prepared runtime at {runtime:?}"
    );
    assert_eq!(run(runtime, &["/bin/echo", "hello"]), "hello\n");
    assert_eq!(
        run(runtime, &["--cwd", "/System/Library", "/bin/pwd", "-P"]),
        "/System/Library\n"
    );

    let mut expected: Vec<_> = runtime
        .join("rootfs/bin")
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with('.'))
        .collect();
    assert!(!expected.is_empty());
    let output = run(runtime, &["/bin/ls", "/bin"]);
    let mut actual: Vec<_> = output.lines().collect();
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, expected);
}
