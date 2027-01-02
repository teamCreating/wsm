//! Opt-in firmware checks. Each boot uses a disposable Data volume.
#![cfg(all(windows, target_arch = "x86_64"))]

#[path = "common/directory.rs"]
mod directory;
#[path = "common/launchctl.rs"]
mod launchctl;
mod support;

use launchctl::endpoints;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use wsm::session::Session;

#[test]
fn guest_initgroups_preserves_effective_gid_and_checks_access() {
    use support::{Fixture, trap};
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let buf = p.ctx.sp - 128;
    assert_eq!(trap(&mut p, 79, &[0, 0]), 1);
    assert!(p.vm.write_u32(buf, 88));
    assert!(p.vm.write_u32(buf + 4, 20));
    assert_eq!(trap(&mut p, 243, &[2, buf, 88]), 0);
    assert_eq!(trap(&mut p, 43, &[]), 88);
    assert_eq!(trap(&mut p, 47, &[]), 0);
    assert_eq!(trap(&mut p, 80, &[17, buf]), 22);
    assert_eq!(trap(&mut p, 80, &[1, 0]), 14);
    assert_eq!(trap(&mut p, 79, &[1, buf]), 22);
    assert_eq!(trap(&mut p, 79, &[2, buf + 32]), 2);
    assert_eq!(p.vm.read_u32(buf + 32), Some(88));
    assert_eq!(p.vm.read_u32(buf + 36), Some(20));
    assert_eq!(trap(&mut p, 23, &[88]), 0);
    assert_eq!(trap(&mut p, 80, &[0, 0]), 1);
    assert_eq!(trap(&mut p, 243, &[1, buf, 88]), 1);
}

#[test]
fn kernel_event_subscription_round_trip() {
    use support::{Fixture, trap};
    let fixture = Fixture::new();
    let mut proc = fixture.spawn("/").unwrap();
    let fd = trap(&mut proc, 97, &[32, 3, 1]) as u64;
    let arg = proc.ctx.sp - 128;
    assert!(proc.vm.write_u64(arg, 0x100000001));
    assert!(proc.vm.write_u32(arg + 8, 0));
    assert_eq!(trap(&mut proc, 54, &[fd, 0x800c6502, arg]), 0);
    assert_eq!(trap(&mut proc, 54, &[fd, 0x400c6503, arg + 16]), 0);
    assert_eq!(proc.vm.read_u64(arg + 16), Some(0x100000001));
    assert_eq!(proc.vm.read_u32(arg + 24), Some(0));
    assert_eq!(trap(&mut proc, 54, &[fd, 0x8004667e, arg]), 0);
    assert_eq!(trap(&mut proc, 92, &[fd, 3]), 6);
    assert!(proc.vm.write_u32(arg, 0x40000));
    assert_eq!(trap(&mut proc, 105, &[fd, 0xffff, 0x1002, arg, 4]), 0);
    assert!(proc.vm.write_u32(arg + 4, 4));
    assert_eq!(
        trap(&mut proc, 118, &[fd, 0xffff, 0x1002, arg + 8, arg + 4]),
        0
    );
    assert_eq!(proc.vm.read_u32(arg + 8), Some(0x40000));
    assert_eq!(trap(&mut proc, 3, &[fd, arg, 8]), 35);
    assert_eq!(trap(&mut proc, 6, &[fd]), 0);
    assert_eq!(trap(&mut proc, 54, &[fd, 0x400c6503, arg]), 9);
}

#[test]
fn select_observes_kernel_event_timeouts_and_validates_sets() {
    use support::{Fixture, trap};
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let fd = trap(&mut p, 97, &[32, 3, 1]);
    assert!((3..32).contains(&fd));
    let input = p.ctx.sp - 128;
    let tv = input + 16;
    assert!(p.vm.write_u64(tv, 0));
    assert!(p.vm.write_u32(tv + 8, 0));
    assert!(p.vm.write_u32(input + 4, 0xfeed));
    assert!(p.vm.write_u32(input, 1 << fd));
    assert_eq!(trap(&mut p, 93, &[32, input, 0, 0, tv]), 0);
    assert_eq!(p.vm.read_u32(input), Some(0));
    assert_eq!(p.vm.read_u32(input + 4), Some(0xfeed));
    assert!(p.vm.write_u32(input, 1 << fd));
    assert!(p.vm.write_u32(tv + 8, 10_000));
    let start = Instant::now();
    assert_eq!(trap(&mut p, 407, &[32, input, 0, 0, tv]), 0);
    assert!(start.elapsed() >= Duration::from_millis(10));
    assert_eq!(p.vm.read_u32(input), Some(0));
    assert!(p.vm.write_u32(input, (1 << fd) | 1));
    assert_eq!(trap(&mut p, 93, &[32, input, 0, 0, 0]), 1);
    assert_eq!(p.vm.read_u32(input), Some(1));
    assert!(p.vm.write_u32(tv + 8, 1_000_000));
    assert_eq!(trap(&mut p, 93, &[0, 0, 0, 0, tv]), 22);
    assert_eq!(trap(&mut p, 93, &[u32::MAX as u64, 0, 0, 0, 0]), 22);
    assert_eq!(trap(&mut p, 93, &[32, 1, 0, 0, 0]), 14);
    assert!(p.vm.write_u32(input, 1 << 31));
    assert_eq!(trap(&mut p, 93, &[32, input, 0, 0, 0]), 9);
}

#[test]
fn unlocked_file_reports_no_conflicting_lock() {
    use support::{Fixture, trap};
    let fixture = Fixture::new();
    let mut proc = fixture.spawn("/").unwrap();
    let arg = proc.ctx.sp - 128;
    assert!(proc.vm.guest_write_bytes(arg, b"/bin/testprog\0"));
    let fd = trap(&mut proc, 5, &[arg, 0, 0]) as u64;
    assert!(proc.vm.guest_write_bytes(arg, &[0; 24]));
    assert_eq!(trap(&mut proc, 92, &[fd, 7, arg]), 22);
    for op in [7, 66, 92] {
        assert!(proc.vm.write_u32(arg + 20, 3));
        assert_eq!(trap(&mut proc, 92, &[fd, op, arg]), 0);
        assert_eq!(proc.vm.read_u32(arg + 20), Some(2));
    }
    assert_eq!(trap(&mut proc, 92, &[fd, 7, 0]), 14);
}

#[test]
fn virtual_platform_and_system_volume_have_separate_stable_uuids() {
    use support::{Fixture, trap};
    let fixture = Fixture::new();
    let read_ids = || {
        let mut proc = fixture.spawn("/").unwrap();
        let ptr = proc.ctx.sp - 160;
        assert!(proc.vm.guest_write_bytes(ptr, &[0; 16]));
        assert_eq!(trap(&mut proc, 142, &[ptr + 16, ptr]), 0);
        let mut host = [0; 16];
        assert!(proc.vm.read_bytes(ptr + 16, &mut host));
        assert_eq!(host[8] >> 6, 2);
        assert_eq!(trap(&mut proc, 142, &[0, ptr]), 14);
        assert_eq!(trap(&mut proc, 142, &[ptr + 16, 0]), 14);

        let name = b"kern.bootuuid\0";
        assert!(proc.vm.guest_write_bytes(ptr, name));
        let query = |out| [ptr, name.len() as u64, out, ptr + 48, 0, 0];
        assert_eq!(trap(&mut proc, 274, &query(0)), 0);
        assert_eq!(proc.vm.read_u64(ptr + 48), Some(37));
        assert_eq!(trap(&mut proc, 274, &query(ptr + 64)), 0);
        let volume = proc.vm.read_cstring(ptr + 64, 37).unwrap();
        assert_eq!(volume.len(), 36);
        assert_ne!(volume, wsm_fwprep::cache::dsc::format_uuid(&host));
        (host, volume)
    };
    assert_eq!(read_ids(), read_ids());
}

#[test]
fn boot_session_uuid_is_shared_by_clients_and_changes_on_restart() {
    use support::{Fixture, trap};
    let fixture = Fixture::new();
    let mut proc = fixture.spawn("/").unwrap();
    let mut read = |session: &Session| {
        proc.ipc = wsm::ipc::Client::connect(session.connect().unwrap()).unwrap();
        let name = b"kern.bootsessionuuid\0";
        let ptr = proc.ctx.sp - 128;
        assert!(proc.vm.guest_write_bytes(ptr, name));
        assert!(proc.vm.write_u64(ptr + 32, 64));
        let args = [ptr, name.len() as u64, ptr + 64, ptr + 32, 0, 0];
        assert_eq!(trap(&mut proc, 274, &args), 0);
        assert_eq!(proc.vm.read_u64(ptr + 32), Some(37));
        let uuid = proc.vm.read_cstring(ptr + 64, 37).unwrap();
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.as_bytes()[14], b'4');
        uuid
    };
    let start = || Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let session = start();
    let first = read(&session);
    assert_eq!(first, read(&session));
    drop(session);
    assert_ne!(first, read(&start()));
}

#[test]
fn high_guest_access_does_not_alias_the_inline_page_table() {
    use wsm::vm::{GUEST_PAGE_SIZE, PAGE_TABLE_ADDR_BITS, PROT_EXEC, PROT_READ, PROT_WRITE};
    let fixture = support::Fixture::new();
    let mut proc = fixture.spawn("/").unwrap();
    let low = 0x6_0000_0000;
    let high = low + (1u64 << PAGE_TABLE_ADDR_BITS);
    let rw = PROT_READ | PROT_WRITE;
    for addr in [low, high] {
        proc.vm
            .map_anon_fixed(addr, GUEST_PAGE_SIZE, rw, rw)
            .unwrap();
    }
    assert!(proc.vm.write_u64(low, 5));
    assert!(proc.vm.write_u64(high, 17));
    let code = [
        0xf9400020u32, // ldr x0,[x1]
        0xf9000022,    // str x2,[x1]
        0xd2800030,    // mov x16,#1
        0xd4001001,    // svc #0x80
    ];
    let pc = proc
        .vm
        .map_anon(0, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC, false)
        .unwrap();
    let bytes = code
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    assert!(proc.vm.write_bytes_force(pc, &bytes));
    proc.ctx.pc = pc;
    proc.ctx.x[1] = high;
    proc.ctx.x[2] = 23;
    assert_eq!(proc.run().unwrap(), 17);
    assert_eq!(proc.vm.read_u64(high), Some(23));
    assert_eq!(proc.vm.read_u64(low), Some(5));
}

#[test]
fn guest_priority_and_io_policy_round_trip() {
    use support::{Fixture, trap};
    let fixture = Fixture::new();
    let mut proc = fixture.spawn("/").unwrap();
    assert_eq!(trap(&mut proc, 96, &[0, 0, 10]), 0);
    assert_eq!(trap(&mut proc, 100, &[0, 0]), 10);
    let arg = proc.ctx.sp - 128;
    for (scope, kind, policy) in [(0, 0, 3), (2, 0, 4), (0, 9, 1)] {
        assert!(proc.vm.write_u32(arg, scope));
        assert!(proc.vm.write_u32(arg + 4, kind));
        assert!(proc.vm.write_u32(arg + 8, policy));
        assert_eq!(trap(&mut proc, 322, &[2, arg]), 0);
        assert!(proc.vm.write_u32(arg + 8, 0));
        assert_eq!(trap(&mut proc, 322, &[1, arg]), 0);
        assert_eq!(proc.vm.read_u32(arg + 8), Some(policy));
    }
    assert_eq!(trap(&mut proc, 322, &[1, 0]), 14);
}

struct Guest {
    init: Child,
    session: Session,
    runtime: PathBuf,
    data: tempfile::TempDir,
}

enum Services {
    Core,
    LaunchServices,
    Full,
}

impl Guest {
    fn boot(full: bool) -> Self {
        Self::boot_with_data(
            if full { Services::Full } else { Services::Core },
            tempfile::tempdir().unwrap(),
            if full {
                "/usr/sbin/notifyd"
            } else {
                "/usr/libexec/configd"
            },
        )
    }

    fn boot_with_data(services: Services, data: tempfile::TempDir, ready: &'static str) -> Self {
        let runtime = PathBuf::from(
            std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into()),
        );
        // Keep the service inventory independent of the graphics boot profile.
        for dir in [
            "private/var/log",
            "private/var/run",
            "private/var/tmp",
            "private/tmp",
            "Library/Preferences",
        ] {
            std::fs::create_dir_all(data.path().join(dir)).unwrap();
        }
        let daemon = env!("CARGO_BIN_EXE_wsm-sessiond");
        let session = match services {
            Services::Core => Session::start(daemon),
            Services::LaunchServices | Services::Full => Session::start_phase5(daemon),
        }
        .unwrap();
        let mut worker = Command::new(env!("CARGO_BIN_EXE_wsm"));
        worker.env_remove("WSM_LAUNCHSERVICES_PROBE");
        if matches!(services, Services::LaunchServices) {
            worker.env("WSM_LAUNCHSERVICES_PROBE", "1");
        }
        let mut init = session
            .configure(&mut worker)
            .env("WSM_DATA_DIR", data.path())
            .env_remove("WSM_REIMS_DLL")
            .args(["run", "--runtime"])
            .arg(&runtime)
            .args(["--trace-exec", "/sbin/launchd"])
            .stdout(Stdio::null())
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let trace = init.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for bytes in BufReader::new(trace).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&bytes);
                if line.contains("[wsm] exec pid=")
                    || line.contains("error:")
                    || line.contains("guest abort")
                {
                    eprintln!("{line}");
                }
                if line.contains("[wsm] exec pid=") && line.trim_end().ends_with(ready) {
                    let _ = tx.send(());
                }
            }
        });
        rx.recv_timeout(Duration::from_secs(300))
            .expect("required daemon did not exec");
        Self {
            init,
            session,
            runtime,
            data,
        }
    }

    fn command(&self, args: &[&str], script: &str) -> String {
        self.run_client(args, script, 0)
    }

    fn run_client(&self, args: &[&str], script: &str, expected: i32) -> String {
        let mut output = tempfile::tempfile().unwrap();
        // The identity client must query the directory via Libinfo. Other
        // clients use files only for incidental UID lookups.
        let env: &[&str] = if args[0] == "/usr/bin/id" {
            &[]
        } else {
            &[
                "/usr/bin/env",
                "XBS_DISABLE_LIBINFO=YES",
                "OS_ACTIVITY_MODE=disable",
            ]
        };
        let mut child = self
            .session
            .configure(&mut Command::new(env!("CARGO_BIN_EXE_wsm")))
            .env("WSM_DATA_DIR", self.data.path())
            .args(["run", "--runtime"])
            .arg(&self.runtime)
            .args(env)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(output.try_clone().unwrap())
            .stderr(if args[0] == "/usr/bin/dscl" {
                Stdio::null()
            } else {
                Stdio::inherit()
            })
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                // The arguments can contain a disposable test password.
                assert_eq!(
                    status.code(),
                    Some(expected),
                    "{} returned {status}",
                    args[0]
                );
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{} timed out", args[0]);
            }
            thread::sleep(Duration::from_millis(25));
        }
        output.rewind().unwrap();
        let mut result = String::new();
        output.take(8 << 20).read_to_string(&mut result).unwrap();
        result
    }
}

#[test]
#[ignore = "boots local Apple firmware with a disposable directory record"]
fn directory_password_creation() {
    let data = tempfile::tempdir().unwrap();
    // Enable the virtual disk services without booting a graphical session.
    let mut guest = Guest::boot_with_data(
        Services::LaunchServices,
        data,
        "/usr/libexec/opendirectoryd",
    );
    let dscl = "/usr/bin/dscl";
    let record = "/Users/wsmnew";
    for (key, value) in [
        ("UniqueID", "501"),
        ("PrimaryGroupID", "20"),
        ("NFSHomeDirectory", "/Users/wsmnew"),
        ("UserShell", "/bin/zsh"),
    ] {
        guest.command(&[dscl, ".", "-create", record, key, value], "");
    }
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).unwrap();
    let password = format!("Tmp!{:032x}", u128::from_le_bytes(bytes));
    guest.command(&[dscl, ".", "-passwd", record, &password], "");
    let path = guest
        .data
        .path()
        .join("private/var/db/dslocal/nodes/Default/users/wsmnew.plist");
    let user = plist::Value::from_file(path).unwrap();
    assert!(
        user.as_dictionary()
            .and_then(|d| d.get("ShadowHashData"))
            .and_then(plist::Value::as_array)
            .and_then(|values| values.first())
            .and_then(plist::Value::as_data)
            .is_some_and(|data| !data.is_empty())
    );
    let auth =
        |pass: &str, code| guest.run_client(&[dscl, ".", "-authonly", "wsmnew", pass], "", code);
    assert!(auth(&password, 0).trim().is_empty());
    assert!(auth(&format!("{password}x"), 10).contains("(-14090, eDSAuthFailed)"));
    assert!(guest.init.try_wait().unwrap().is_none());
}

#[test]
#[ignore = "boots local Apple firmware with a disposable directory record"]
fn directory_authentication() {
    let data = tempfile::tempdir().unwrap();
    let runtime = std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into());
    let password = directory::local_user(&data, &runtime);
    let mut guest = Guest::boot_with_data(Services::Core, data, "/usr/libexec/opendirectoryd");
    let dscl = "/usr/bin/dscl";
    let user = guest.command(&["/usr/bin/id", "wsmtest"], "");
    assert!(
        user.starts_with("uid=501(wsmtest) gid=20(staff) "),
        "{user}"
    );
    let groups = guest.command(&["/usr/bin/id", "-G", "wsmtest"], "");
    assert!(groups.split_whitespace().any(|gid| gid == "20"), "{groups}");
    assert!(!groups.split_whitespace().any(|gid| gid == "0"), "{groups}");
    eprintln!("Local/Default {user}");
    let auth =
        |pass: &str, code| guest.run_client(&[dscl, ".", "-authonly", "wsmtest", pass], "", code);
    assert!(auth(&password, 0).trim().is_empty());
    let rejected = auth(&format!("{password}x"), 10);
    assert!(rejected.contains("(-14090, eDSAuthFailed)"));
    assert!(guest.init.try_wait().unwrap().is_none());
}

#[test]
#[ignore = "boots local Apple firmware in an isolated core session"]
fn network_configuration() {
    let mut guest = Guest::boot(false);
    let scutil = |script: &str| {
        let reply = guest.command(&["/usr/sbin/scutil"], script);
        eprintln!("{reply}");
        reply
    };
    // No socket bridge is required. Install the test loopback interface
    // and documentation-only DNS address in this session's dynamic store.
    let setup = scutil(
        "open
d.init
d.add Interfaces * lo0
add State:/Network/Interface
d.init
d.add Addresses * 127.0.0.1
d.add SubnetMasks * 255.0.0.0
add State:/Network/Interface/lo0/IPv4
d.init
d.add ServerAddresses * 192.0.2.53
add State:/Network/Global/DNS
quit
",
    );
    assert!(setup.trim().is_empty(), "{setup}");
    let observed = scutil(
        "open
show State:/Network/Interface
show State:/Network/Interface/lo0/IPv4
show State:/Network/Global/DNS
n.add State:/Network/Global/DNS
d.init
d.add ServerAddresses * 192.0.2.54
set State:/Network/Global/DNS
n.changes
quit
",
    );
    for field in [
        "Interfaces : <array>",
        "0 : lo0",
        "Addresses : <array>",
        "0 : 127.0.0.1",
        "0 : 255.0.0.0",
        "ServerAddresses : <array>",
        "0 : 192.0.2.53",
    ] {
        assert!(
            observed.lines().any(|s| s.trim().starts_with(field)),
            "missing {field}"
        );
    }
    assert!(
        observed
            .lines()
            .any(|s| s.ends_with("changedKey [0] = State:/Network/Global/DNS"))
    );
    let readback = scutil(
        "open
show State:/Network/Global/DNS
remove State:/Network/Global/DNS
remove State:/Network/Interface/lo0/IPv4
remove State:/Network/Interface
quit
",
    );
    assert!(readback.lines().any(|s| s.trim() == "0 : 192.0.2.54"));
    assert!(!readback.contains("192.0.2.53"));
    assert!(guest.init.try_wait().unwrap().is_none());
}

fn exclusion(job: &plist::Dictionary) -> Option<String> {
    if job.get("Disabled").and_then(plist::Value::as_boolean) == Some(true) {
        return Some("Disabled=true".into());
    }
    for (name, value) in job {
        let conditional = match name.as_str() {
            "LimitLoadToDeveloperMode" => value.as_boolean() == Some(true),
            "_LimitLoadToVariant" => value.as_string() == Some("IsDarwinOS"),
            "_LimitLoadToBootMode" => value.as_array().is_some_and(|modes| {
                !modes.is_empty()
                    && modes.iter().all(|mode| {
                        matches!(
                            mode.as_string(),
                            Some("recoveryos" | "diagnostics" | "post-upgrade")
                        )
                    })
            }),
            "LimitLoadToHardware" => value.as_dictionary().is_some_and(|hw| {
                hw.get("optional.x86_64")
                    .and_then(plist::Value::as_unsigned_integer)
                    == Some(1)
                    || hw
                        .get("use_kernelmanagerd")
                        .and_then(plist::Value::as_array)
                        .is_some_and(|v| {
                            !v.is_empty() && v.iter().all(|n| n.as_unsigned_integer() == Some(1))
                        })
                    || hw
                        .get("osenvironment")
                        .and_then(plist::Value::as_array)
                        .is_some_and(|v| {
                            !v.is_empty() && v.iter().all(|n| n.as_string() == Some("kcgen"))
                        })
            }),
            "Disabled" => value.as_dictionary().is_some_and(|condition| {
                condition.get("#Then").and_then(plist::Value::as_boolean) == Some(true)
                    && condition
                        .get("#IfFeatureFlagDisabled")
                        .and_then(plist::Value::as_string)
                        == Some("Spotlight/ReadOnlyIndexDaemon")
            }),
            _ => false,
        };
        if conditional {
            return Some(format!("{name}={value:?}"));
        }
    }
    None
}

fn check_counts(output: &str, registered: usize, active: usize) {
    let count = |field: &str| {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix(field)?.parse::<usize>().ok())
    };
    assert_eq!(count("service count = "), Some(registered));
    assert_eq!(count("active service count = "), Some(active));
}

#[test]
fn inventory_distinguishes_registered_dormant_and_active_endpoints() {
    let text = "system = {
        service count = 2
        active service count = 1
        services = {
            198 - example
            0 1 stopped
        }
        endpoints = {
            0 M D waiting
            0x3803 M D allocated
            0xab03 M A live
        }
        unrelated = {
            0x1203 M A extra
        }
    }";
    let rows = launchctl::service_rows(text);
    check_counts(
        text,
        rows.len(),
        rows.values().filter(|(pid, _)| pid.is_some()).count(),
    );
    assert_eq!(rows["stopped"], (None, "1"));
    assert_eq!(
        endpoints(text),
        BTreeMap::from([("waiting", false), ("allocated", false), ("live", true)])
    );
}

#[test]
fn inventory_rejects_ambiguous_hardware_exclusions() {
    use plist::{Dictionary, Value};
    let mut job = Dictionary::new();
    for (modes, expected) in [(vec![], false), (vec![0, 1], false), (vec![1], true)] {
        let mut hw = Dictionary::new();
        hw.insert(
            "use_kernelmanagerd".into(),
            Value::Array(modes.into_iter().map(Value::from).collect()),
        );
        job.insert("LimitLoadToHardware".into(), Value::Dictionary(hw));
        assert_eq!(exclusion(&job).is_some(), expected);
    }
}

#[test]
#[ignore = "boots the complete firmware service set, requires substantial RAM and swap"]
fn full_service_inventory() {
    let mut guest = Guest::boot(true);
    let key = "org.wsm.phase5";
    let nonce = (1 + getrandom::u32().unwrap() % 1_000_000_000).to_string();
    let reply = guest.command(
        &[
            "/usr/bin/notifyutil",
            "-1",
            key,
            "-s",
            key,
            &nonce,
            "-g",
            key,
            "-p",
            key,
        ],
        "",
    );
    assert!(
        reply.lines().any(|line| line == key)
            && reply.lines().any(|line| line == format!("{key} {nonce}")),
        "missing notification or state readback: {reply}"
    );
    let system = guest.command(&["/bin/launchctl", "print", "system"], "");
    let actual = launchctl::service_rows(&system);
    let mach = endpoints(&system);
    let mut declared = BTreeSet::new();
    let mut never_started = BTreeSet::new();
    let source = plist::Value::from_file(
        guest
            .runtime
            .join("rootfs/System/Library/xpc/launchd.plist"),
    )
    .unwrap();
    let jobs = source.as_dictionary().unwrap()["LaunchDaemons"]
        .as_dictionary()
        .unwrap();
    let mut observer = wsm::ipc::Client::connect(guest.session.connect().unwrap()).unwrap();
    let mut expected = BTreeSet::new();
    let mut missing = BTreeSet::new();
    let mut stopped = BTreeSet::new();
    let mut exited = BTreeSet::new();
    let mut running = BTreeSet::new();
    let mut inactive_status = std::collections::BTreeMap::new();
    // The combined registry also contains LaunchAgents, plus multiple
    // hardware variants of some labels. Account for each daemon definition.
    for (path, value) in jobs {
        if !path.contains("/LaunchDaemons/") {
            continue;
        }
        let job = value.as_dictionary().unwrap();
        let label = job["Label"].as_string().unwrap();
        expected.insert(label);
        // This is the macOS domain. Do not credit a DarwinOS-only variant
        // with the registration of its sibling sharing the same label.
        if job
            .get("_LimitLoadToVariant")
            .and_then(plist::Value::as_array)
            .is_some_and(|v| !v.is_empty() && v.iter().all(|x| x.as_string() == Some("IsDarwinOS")))
        {
            eprintln!("{path} {label} excluded by _LimitLoadToVariant=IsDarwinOS");
            continue;
        }
        if actual.contains_key(label) {
            assert_ne!(
                job.get("Disabled").and_then(plist::Value::as_boolean),
                Some(true),
                "registered disabled {label}"
            );
            if let Some(names) = job
                .get("MachServices")
                .and_then(plist::Value::as_dictionary)
            {
                for (name, options) in names {
                    if options.as_boolean() == Some(true) || options.as_dictionary().is_some() {
                        declared.insert(name.as_str());
                        let active = mach
                            .get(name.as_str())
                            .unwrap_or_else(|| panic!("missing endpoint {name} from {label}"));
                        eprintln!("{label} Mach {name} active={active}");
                    } else {
                        eprintln!("{label} skipped Mach declaration {name} = {options:?}");
                    }
                }
            }
        }
        if label == "com.apple.notifyd" {
            assert_ne!(
                job.get("RunAtLoad").and_then(plist::Value::as_boolean),
                Some(true)
            );
            assert_ne!(
                job.get("KeepAlive").and_then(plist::Value::as_boolean),
                Some(true)
            );
            assert_eq!(
                job.get("PublishesEvents").and_then(plist::Value::as_string),
                Some("com.apple.notifyd.matching")
            );
        }
        match actual.get(label) {
            Some((Some(pid), status)) => {
                eprintln!("{path} {label} PID {pid}, last status {status}");
                running.insert(label);
                if !observer.process_alive(*pid) {
                    exited.insert((label, *pid));
                }
            }
            Some((None, status)) => {
                let triggers = [
                    "RunAtLoad",
                    "KeepAlive",
                    "MachServices",
                    "LaunchEvents",
                    "Sockets",
                    "StartInterval",
                    "StartCalendarInterval",
                    "WatchPaths",
                    "QueueDirectories",
                ]
                .into_iter()
                .filter(|key| job.get(*key).is_some_and(|v| v.as_boolean() != Some(false)))
                .collect::<Vec<_>>();
                eprintln!(
                    "{path} {label} registered, inactive, last status {status}, triggers {triggers:?}"
                );
                inactive_status.insert(label, *status);
                if *status == "-"
                    && job.get("RunAtLoad").and_then(plist::Value::as_boolean) == Some(true)
                {
                    never_started.insert(label);
                }
                if job.get("KeepAlive").and_then(plist::Value::as_boolean) == Some(true) {
                    stopped.insert(label);
                }
            }
            None => {
                if let Some(condition) = exclusion(job) {
                    eprintln!("{path} {label} not registered, {condition}");
                } else {
                    missing.insert(label);
                }
            }
        }
    }
    let mut counts = std::collections::BTreeMap::new();
    for status in inactive_status.values() {
        *counts.entry(*status).or_insert(0usize) += 1;
    }
    eprintln!("inactive labels by last exit status {counts:?}");
    check_counts(&system, actual.len(), running.len());
    let extras: Vec<_> = mach
        .keys()
        .filter(|name| !declared.contains(**name))
        .collect();
    eprintln!(
        "{} declared endpoints, {} active, extra names {extras:?}",
        declared.len(),
        mach.values().filter(|&&v| v).count()
    );
    assert_eq!(
        mach.get("com.apple.system.notification_center"),
        Some(&true)
    );
    assert!(
        never_started.is_empty(),
        "RunAtLoad without PID or exit status {never_started:?}"
    );
    eprintln!(
        "{} labels, {} registered, {} running, {} disabled or conditional",
        expected.len(),
        actual.len(),
        running.len(),
        expected.len().saturating_sub(actual.len())
    );
    assert!(
        missing.is_empty(),
        "unexplained missing labels: {missing:?}"
    );
    assert!(stopped.is_empty(), "inactive KeepAlive jobs: {stopped:?}");
    // One-shot jobs can finish while the remaining PIDs are being checked.
    // Require launchd to agree on the transition in a second snapshot.
    if !exited.is_empty() {
        let after = guest.command(&["/bin/launchctl", "print", "system"], "");
        let refreshed = launchctl::services(&after);
        for (label, pid) in exited {
            let new_pid = refreshed[label];
            assert_ne!(new_pid, Some(pid), "stale PID {pid} for {label}");
            if let Some(p) = new_pid {
                assert!(
                    observer.process_alive(p),
                    "replacement PID {p} for {label} exited"
                );
            } else {
                assert!(
                    !jobs
                        .values()
                        .filter_map(plist::Value::as_dictionary)
                        .any(|job| {
                            job["Label"].as_string() == Some(label)
                                && job.get("KeepAlive").and_then(plist::Value::as_boolean)
                                    == Some(true)
                        }),
                    "KeepAlive service {label} exited"
                );
            }
            eprintln!("{label} PID {pid} finished, updated PID {new_pid:?}");
        }
    }
    assert!(actual.keys().all(|label| expected.contains(label)));
    for label in [
        "com.apple.configd",
        "com.apple.notifyd",
        "com.apple.opendirectoryd",
    ] {
        assert!(running.contains(label), "missing {label}");
    }
    for label in ["com.apple.WindowServer", "com.apple.loginwindow"] {
        assert!(actual.contains_key(label), "unregistered {label}");
    }
    let notifyd = actual["com.apple.notifyd"].0.unwrap();
    let detail = guest.command(&["/bin/launchctl", "print", "system/com.apple.notifyd"], "");
    for field in [
        "state = running".to_owned(),
        format!("pid = {notifyd}"),
        "program = /usr/sbin/notifyd".to_owned(),
    ] {
        assert!(
            detail.lines().any(|s| s.trim() == field),
            "notifyd missing {field}"
        );
    }
    let reason = detail
        .lines()
        .find_map(|s| s.trim().strip_prefix("immediate reason = "))
        .unwrap_or("not reported");
    eprintln!(
        "notifyd PID {notifyd}, immediate reason {reason}, notification and state readback passed"
    );
    assert!(observer.process_alive(notifyd));
    assert!(observer.process_alive(1) && guest.init.try_wait().unwrap().is_none());
}

/// A fresh full boot is important. An already active preferences daemon
/// cannot demonstrate the inactive-to-running transition on a client request.
#[test]
#[ignore = "boots the complete firmware service set to exercise an idle Mach endpoint"]
fn full_service_preferences_demand() {
    const LABEL: &str = "com.apple.cfprefsd.xpc.daemon";
    const ENDPOINT: &str = "com.apple.cfprefsd.daemon";
    const DEFAULTS: &str = "/usr/bin/defaults";
    let mut guest = Guest::boot(true);
    let before = guest.command(&["/bin/launchctl", "print", "system"], "");
    assert_eq!(
        launchctl::services(&before).get(LABEL),
        Some(&None),
        "requires idle {LABEL}"
    );
    assert_eq!(endpoints(&before).get(ENDPOINT), Some(&false));
    let value = getrandom::u32().unwrap().to_string();
    let domain = format!("org.wsm.phase5.preferences.{value}");
    // A second client must observe a value written in this disposable session.
    eprintln!("Writing test preference");
    guest.command(
        &[DEFAULTS, "write", &domain, "probe", "-string", &value],
        "",
    );
    eprintln!("Reading test preference");
    let observed = guest.command(&[DEFAULTS, "read", &domain, "probe"], "");
    assert_eq!(observed.trim(), value);
    // A successful reply alone could come from the daemon's cache. Check
    // that it also committed the new domain on this session's Data volume.
    let path = guest
        .data
        .path()
        .join("private/var/root/Library/Preferences")
        .join(format!("{domain}.plist"));
    let prefs = plist::Value::from_file(&path).unwrap();
    assert_eq!(
        prefs.as_dictionary().unwrap()["probe"].as_string(),
        Some(value.as_str())
    );
    let after = guest.command(&["/bin/launchctl", "print", "system"], "");
    let pid = launchctl::services(&after)[LABEL].expect("preferences daemon did not start");
    assert_eq!(endpoints(&after).get(ENDPOINT), Some(&true));
    let mut observer = wsm::ipc::Client::connect(guest.session.connect().unwrap()).unwrap();
    assert!(observer.process_alive(pid));
    guest.command(&[DEFAULTS, "delete", &domain, "probe"], "");
    eprintln!("{LABEL} dormant -> PID {pid}, {ENDPOINT} active, preferences readback passed");
    assert!(observer.process_alive(1) && guest.init.try_wait().unwrap().is_none());
}
