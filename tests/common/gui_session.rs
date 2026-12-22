//! Observe the test account through the guest's own launchd. Queries never
//! kickstart a job or create a GUI domain.
#[path = "launchctl.rs"]
mod launchctl;

use std::io::{Read, Seek};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use wsm::ipc::Client;

const DOMAIN: &str = "gui/501";
// The bootstrap session in wsm::ipc::AuditInfo::default is not a user login.
const BOOTSTRAP_ASID: u32 = 100_001;
// All five 26C62 LaunchAgents with KeepAlive=true and an explicit
// LimitLoadToSessionType of Aqua alone. LoginWindow has a different
// UserEventAgent label even though it runs the same executable.
const AQUA: &[&str] = &[
    "com.apple.UserEventAgent-Aqua",
    "com.apple.diagnostics_agent",
    "com.apple.TextInputMenuAgent",
    "com.apple.sharingd",
    "com.apple.ScriptMenuApp",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Absent,
    Pending,
    Running {
        label: &'static str,
        pid: u32,
        asid: u32,
    },
}

/// Wait for the same Aqua process to survive at least five seconds before
/// sending the logout shortcut. A gap or a replacement starts a new interval.
#[derive(Debug, Default)]
pub struct Stable {
    first: Option<(u32, u32, Duration)>,
    ready: bool,
}

impl Stable {
    pub fn observe(&mut self, state: State, elapsed: Duration) {
        let State::Running { pid, asid, .. } = state else {
            *self = Self::default();
            return;
        };
        if let Some((old_pid, old_asid, start)) = self.first
            && (pid, asid) == (old_pid, old_asid)
            && elapsed >= start
        {
            self.ready = elapsed - start >= Duration::from_secs(5);
        } else {
            self.first = Some((pid, asid, elapsed));
            self.ready = false;
        }
    }

    pub fn ready(&self) -> bool {
        self.ready
    }
}

/// Use one deadline across the domain and all matching job queries. Count
/// Absent as logout only after observing Running in this same session.
pub fn probe(
    worker: &impl Fn() -> Command,
    ipc: &mut Client,
    timeout: Duration,
) -> Result<State, String> {
    let deadline = Instant::now() + timeout;
    query_session(ipc, |target| print(worker, target, deadline))
}

enum Response {
    Missing,
    Transition,
    Printed(String),
}

fn query_session(
    ipc: &mut Client,
    mut query: impl FnMut(&str) -> Result<Response, String>,
) -> Result<State, String> {
    let domain = match query(DOMAIN)? {
        Response::Missing => return Ok(State::Absent),
        Response::Transition => return Ok(State::Pending),
        Response::Printed(text) => text,
    };
    let services = launchctl::services(&domain);
    for &label in AQUA {
        let Some(&Some(pid)) = services.get(label) else {
            continue;
        };
        if !ipc.process_alive(pid) {
            continue;
        }
        let target = format!("{DOMAIN}/{label}");
        // A domain that vanished between the two queries is an inconsistent
        // sample. Only a new, direct domain query can establish absence.
        let Response::Printed(detail) = query(&target)? else {
            return Ok(State::Pending);
        };
        if running(&detail, pid)
            && let Ok(token) = ipc.process_audit_token(pid)
            && let Some(asid) = login_asid(token, pid)
            && ipc.process_alive(pid)
        {
            eprintln!("Aqua {label} pid={pid} uid=501 asid={asid}");
            return Ok(State::Running { label, pid, asid });
        }
    }
    Ok(State::Pending)
}

fn login_asid(token: [u32; 8], pid: u32) -> Option<u32> {
    let [auid, euid, _, _, _, task, asid, _] = token;
    (auid == 501 && euid == 501 && task == pid && !matches!(asid, 0 | BOOTSTRAP_ASID | u32::MAX))
        .then_some(asid)
}

fn running(detail: &str, pid: u32) -> bool {
    let expected = format!("\tpid = {pid}");
    detail.lines().any(|line| line == "\tstate = running")
        && detail.lines().any(|line| line == expected)
}

fn missing_domain(code: Option<i32>, stderr: &str) -> bool {
    code == Some(112)
        && stderr
            .lines()
            .any(|s| s.trim() == "Could not find domain for user gui: 501")
}

fn missing_service(target: &str, code: Option<i32>, stderr: &str) -> bool {
    let Some(label) = target.strip_prefix("gui/501/") else {
        return false;
    };
    let expected = format!("Could not find service \"{label}\" in domain for user gui: 501");
    code == Some(113) && stderr.lines().any(|line| line.trim() == expected)
}

fn transient_domain(code: Option<i32>, stderr: &str) -> bool {
    code == Some(125)
        && stderr.trim() == "Could not print domain: 125: Domain does not support specified action"
}

fn print(
    worker: &impl Fn() -> Command,
    target: &str,
    deadline: Instant,
) -> Result<Response, String> {
    let query = || -> std::io::Result<_> {
        if Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        // A GUI service table can exceed pipe capacity before the child exits.
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let mut child = worker()
            .args([
                "/usr/bin/env",
                "XBS_DISABLE_LIBINFO=YES",
                "/bin/launchctl",
                "print",
                target,
            ])
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .spawn()?;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                other => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(other
                        .err()
                        .unwrap_or_else(|| std::io::ErrorKind::TimedOut.into()));
                }
            }
        };
        let mut text = String::new();
        if status.success() {
            stdout.rewind()?;
            stdout.take(4 << 20).read_to_string(&mut text)?;
        } else {
            stderr.rewind()?;
            stderr.take(8192).read_to_string(&mut text)?;
        }
        Ok((status, text))
    };
    let (status, text) = match query() {
        Ok(pair) => pair,
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            eprintln!("launchctl print {target} timed out during session transition");
            return Ok(Response::Transition);
        }
        Err(err) => return Err(format!("launchctl print {target}: {err}")),
    };
    if missing_domain(status.code(), &text) || missing_service(target, status.code(), &text) {
        return Ok(Response::Missing);
    }
    if transient_domain(status.code(), &text) {
        return Ok(Response::Transition);
    }
    if !status.success() {
        return Err(format!(
            "launchctl print {target} returned {status}: {text}"
        ));
    }
    if !text.starts_with(&format!("{target} = {{"))
        || text.trim_end().lines().next_back() != Some("}")
    {
        return Err(format!("unexpected launchctl print response for {target}"));
    }
    Ok(Response::Printed(text))
}

#[test]
fn login_evidence_needs_the_running_pid_of_a_registered_aqua_job() {
    let rows = launchctl::services(
        "gui/501 = {\n services = {\n  123 - com.apple.UserEventAgent-LoginWindow\n }\n\
         endpoints = {\n  123 - com.apple.UserEventAgent-Aqua\n }\n}",
    );
    assert!(!AQUA.iter().any(|&label| rows.contains_key(label)));
    let detail = "\tstate = running\n\tpid = 123\n\t\tpid = 456";
    assert!(running(detail, 123));
    assert!(!running(detail, 456));
    assert!(!running("\tstate = waiting\n\tpid = 123", 123));
}

#[test]
fn only_the_expected_launchctl_diagnostic_means_no_gui_domain() {
    let missing = "Bad request.\nCould not find domain for user gui: 501\n";
    assert!(missing_domain(Some(112), missing));
    assert!(!missing_domain(None, missing));
    assert!(!missing_domain(Some(112), "Bad request."));
    assert!(!missing_domain(
        Some(112),
        "Could not find domain for user gui: 5010"
    ));
}

#[test]
fn domain_lost_during_detail_lookup_needs_a_fresh_probe() {
    let mut ipc = Client::default();
    let pid = ipc.pid();
    let mut replies = [
        (
            DOMAIN,
            Response::Printed(format!(
                "gui/501 = {{\n services = {{\n  {pid} - com.apple.sharingd\n }}\n}}"
            )),
        ),
        ("gui/501/com.apple.sharingd", Response::Missing),
        (DOMAIN, Response::Missing),
    ]
    .into_iter();
    let mut query = |target: &str| {
        let (expected, reply) = replies.next().unwrap();
        assert_eq!(target, expected);
        Ok(reply)
    };
    assert_eq!(query_session(&mut ipc, &mut query), Ok(State::Pending));
    assert_eq!(query_session(&mut ipc, query), Ok(State::Absent));
    assert!(replies.next().is_none());
}

#[test]
fn domain_transition_never_establishes_logout() {
    let msg = "Could not print domain: 125: Domain does not support specified action\n";
    assert!(transient_domain(Some(125), msg));
    assert!(!transient_domain(Some(112), msg));
    assert!(!transient_domain(Some(125), "other failure"));
    assert!(!missing_domain(Some(125), msg));
    assert_eq!(
        query_session(&mut Client::default(), |_| Ok(Response::Transition)),
        Ok(State::Pending)
    );
}

#[test]
fn service_disappearance_is_specific_to_the_requested_job() {
    let msg = "Could not find service \"com.apple.sharingd\" in domain for user gui: 501";
    assert!(missing_service(
        "gui/501/com.apple.sharingd",
        Some(113),
        msg
    ));
    assert!(!missing_service(DOMAIN, Some(113), msg));
    assert!(!missing_domain(Some(113), msg));
    assert!(!missing_service("gui/501/com.apple.sharingd", Some(1), msg));
    assert!(!missing_service(
        "gui/501/com.apple.ScriptMenuApp",
        Some(113),
        msg
    ));
}

#[test]
fn audit_identity_needs_the_logged_in_user_and_a_real_session() {
    let token = [501, 501, 20, 501, 20, 123, 100_003, 1];
    assert_eq!(login_asid(token, 123), Some(100_003));
    for (index, invalid) in [
        (0, 0),
        (1, 502),
        (5, 124),
        (6, 0),
        (6, BOOTSTRAP_ASID),
        (6, u32::MAX),
    ] {
        let mut changed = token;
        changed[index] = invalid;
        assert_eq!(login_asid(changed, 123), None);
    }
}

#[test]
fn logout_waits_for_five_seconds_of_the_same_pid_and_session() {
    let mut stable = Stable::default();
    let sample = |pid, asid| State::Running {
        label: AQUA[0],
        pid,
        asid,
    };
    let secs = Duration::from_secs;
    let first = sample(123, 100_003);
    stable.observe(first, secs(12));
    assert!(!stable.ready());
    stable.observe(first, Duration::from_millis(16_999));
    assert!(!stable.ready());
    stable.observe(first, secs(17));
    assert!(stable.ready());
    for (at, next) in [(22, sample(124, 100_003)), (32, sample(124, 100_004))] {
        stable.observe(next, secs(at));
        assert!(!stable.ready());
        stable.observe(next, secs(at + 5));
        assert!(stable.ready());
    }
}

#[test]
fn interrupted_observations_restart_the_logout_wait() {
    let running = State::Running {
        label: AQUA[0],
        pid: 123,
        asid: 100_003,
    };
    let secs = Duration::from_secs;
    for gap in [State::Pending, State::Absent] {
        let mut stable = Stable::default();
        stable.observe(running, secs(0));
        stable.observe(running, secs(5));
        assert!(stable.ready());
        stable.observe(gap, secs(6));
        assert!(!stable.ready());
        stable.observe(running, secs(20));
        assert!(!stable.ready());
        stable.observe(running, secs(25));
        assert!(stable.ready());
    }
}
