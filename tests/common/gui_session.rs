//! Observe the test account through the guest's own launchd. Queries never
//! kickstart a job or create a GUI domain.
#[path = "launchctl.rs"]
mod launchctl;

use std::io::{Read, Seek};
use std::process::Command;
use std::sync::mpsc::Receiver;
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
    Unsupported,
    Transition,
    Printed(String),
}

/// Only domain-level launchd notices, never individual service removals.
#[derive(Debug, PartialEq)]
pub enum DomainEvent {
    Bootstrap,
    Cleaning(u32),
    Removed,
}

impl DomainEvent {
    pub fn parse(line: &str) -> Option<Self> {
        let (_, notice) = line
            .strip_prefix("com.apple.xpc.launchd|")?
            .split_once(" (")?;
        let notice = notice.trim_end();
        if notice == "user/501) <Notice>: removing child: gui/501" {
            return Some(Self::Removed);
        }
        let (asid, action) = notice
            .strip_prefix("gui/501 [")?
            .split_once("]) <Notice>: ")?;
        let asid = asid.parse().ok()?;
        match action {
            "cleaning up" => Some(Self::Cleaning(asid)),
            "entering bootstrap mode" | "exiting bootstrap mode" => Some(Self::Bootstrap),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Removal {
    Waiting,
    Cleaning,
    Removed,
    Replaced,
}

/// Scope evidence to the login that actually received the logout shortcut.
#[derive(Clone, Copy, Debug)]
pub struct Logout<'a> {
    events: &'a Receiver<DomainEvent>,
    asid: u32,
    aqua: u32,
    finder: u32,
    removal: Removal,
}

impl<'a> Logout<'a> {
    pub fn begin(asid: u32, aqua: u32, finder: u32, events: &'a Receiver<DomainEvent>) -> Self {
        // Discard bootstrap and any teardown from before this request.
        events.try_iter().for_each(drop);
        Self {
            events,
            asid,
            aqua,
            finder,
            removal: Removal::Waiting,
        }
    }

    pub fn probe(
        &mut self,
        worker: &impl Fn() -> Command,
        ipc: &mut Client,
        timeout: Duration,
    ) -> Result<bool, String> {
        let response = print(worker, DOMAIN, Instant::now() + timeout)?;
        let result = match &response {
            Response::Missing => "missing (112)",
            Response::Unsupported => "unsupported (125)",
            Response::Transition => "timed out",
            Response::Printed(_) => "present",
        };
        let gone = self.confirm(response, |pid| ipc.process_alive(pid));
        eprintln!("login: {DOMAIN} {result}, {self:?}, logout confirmed={gone}");
        Ok(gone)
    }

    fn confirm(&mut self, response: Response, mut alive: impl FnMut(u32) -> bool) -> bool {
        if self.removal == Removal::Removed && matches!(response, Response::Printed(_)) {
            // A fresh successful print supersedes evidence of an earlier removal.
            self.removal = Removal::Replaced;
        }
        for event in self.events.try_iter() {
            self.removal = match (self.removal, event) {
                (Removal::Replaced, _) | (_, DomainEvent::Bootstrap) => Removal::Replaced,
                (_, DomainEvent::Cleaning(asid)) if asid != self.asid => Removal::Replaced,
                (_, DomainEvent::Cleaning(_)) => Removal::Cleaning,
                (Removal::Cleaning, DomainEvent::Removed) => Removal::Removed,
                (state, DomainEvent::Removed) => state,
            };
        }
        // On 26C62 a surviving user/501 without its GUI child can make
        // launchctl return 125 indefinitely. Never create user/501 by
        // querying it, or infer removal from 125 (or a timeout) alone.
        let gone = match response {
            Response::Missing => self.removal != Removal::Replaced,
            Response::Unsupported => self.removal == Removal::Removed,
            Response::Transition | Response::Printed(_) => false,
        };
        gone && !alive(self.aqua) && !alive(self.finder)
    }
}

fn query_session(
    ipc: &mut Client,
    mut query: impl FnMut(&str) -> Result<Response, String>,
) -> Result<State, String> {
    let domain = match query(DOMAIN)? {
        Response::Missing => return Ok(State::Absent),
        Response::Transition | Response::Unsupported => return Ok(State::Pending),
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

pub fn still_running(state: State, ipc: &mut Client) -> bool {
    matches!(state, State::Running { pid, asid, .. }
        if ipc.process_audit_token(pid).ok().and_then(|token| login_asid(token, pid)) == Some(asid))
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

fn unsupported_domain(code: Option<i32>, stderr: &str) -> bool {
    code == Some(125)
        && stderr.trim() == "Could not print domain: 125: Domain does not support specified action"
}

fn query(
    worker: &impl Fn() -> Command,
    args: &[&str],
    deadline: Instant,
) -> std::io::Result<(std::process::ExitStatus, String)> {
    if Instant::now() >= deadline {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    // A GUI service table can exceed pipe capacity before the child exits.
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut child = worker()
        .args(["/usr/bin/env", "XBS_DISABLE_LIBINFO=YES"])
        .args(args)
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
}

/// Exercise a previously filtered service with a real firmware client. Run
/// before login so the client, not an Aqua application, is the first user.
pub fn check_demand(worker: &impl Fn() -> Command, ipc: &mut Client, deadline: Instant) {
    const REGISTRAR: &str = "com.apple.audio.AudioComponentRegistrar";
    let deadline = deadline.min(Instant::now() + Duration::from_secs(180));
    let system = || {
        let Response::Printed(text) = print(worker, "system", deadline).unwrap() else {
            panic!("missing system domain");
        };
        let services = launchctl::services(&text);
        let endpoints = launchctl::endpoints(&text);
        assert!(!services.contains_key("com.apple.watchdogd"));
        assert!(!services.contains_key("com.apple.syslogd"));
        for name in [
            "com.apple.watchdogd.optin.registration",
            "com.apple.unblock",
            "com.apple.system.logger",
        ] {
            assert!(!endpoints.contains_key(name), "unexpected endpoint {name}");
        }
        (services[REGISTRAR], endpoints[REGISTRAR])
    };
    assert_eq!(system(), (None, false), "requires a dormant {REGISTRAR}");
    let (status, output) = query(
        worker,
        &["OS_ACTIVITY_MODE=disable", "/usr/bin/auvaltool", "-a"],
        deadline,
    )
    .unwrap();
    assert!(status.success(), "auvaltool returned {status}: {output}");
    assert!(
        output.lines().any(|line| {
            line.split_whitespace().take(3).eq(["aufx", "dely", "appl"]) && line.contains("AUDelay")
        }),
        "missing built-in Audio Unit in auvaltool output"
    );
    let (pid, active) = system();
    let pid = pid.expect("audio registrar did not start");
    assert!(active && ipc.process_alive(pid));
    eprintln!("demand: {REGISTRAR} dormant -> active PID {pid}, auvaltool listed AUDelay");
}

fn print(
    worker: &impl Fn() -> Command,
    target: &str,
    deadline: Instant,
) -> Result<Response, String> {
    let result = query(worker, &["/bin/launchctl", "print", target], deadline);
    let (status, text) = match result {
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
    if unsupported_domain(status.code(), &text) {
        return Ok(Response::Unsupported);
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
    assert!(unsupported_domain(Some(125), msg));
    assert!(!unsupported_domain(Some(112), msg));
    assert!(!unsupported_domain(Some(125), "other failure"));
    assert!(!missing_domain(Some(125), msg));
    assert_eq!(
        query_session(&mut Client::default(), |_| Ok(Response::Transition)),
        Ok(State::Pending)
    );
    assert_eq!(
        query_session(&mut Client::default(), |_| Ok(Response::Unsupported)),
        Ok(State::Pending)
    );
}

#[test]
fn logout_needs_both_original_processes_to_exit_even_on_112() {
    let (_tx, events) = std::sync::mpsc::channel();
    let mut logout = Logout::begin(100_003, 168, 183, &events);
    for pid in [168, 183] {
        assert!(!logout.confirm(Response::Missing, |p| p == pid));
    }
    assert!(logout.confirm(Response::Missing, |_| false));
}

#[test]
fn user_domain_surviving_logout_needs_ordered_removal_of_the_same_gui_session() {
    let (tx, events) = std::sync::mpsc::channel();
    let notice = |s: &str| {
        let line = format!("com.apple.xpc.launchd|2026-12-26 04:07:01.141767 {s}\r");
        tx.send(DomainEvent::parse(&line).unwrap()).unwrap();
    };
    let cleaning = "(gui/501 [100003]) <Notice>: cleaning up";
    let removed = "(user/501) <Notice>: removing child: gui/501";
    notice(cleaning);
    notice(removed);
    let mut logout = Logout::begin(100_003, 168, 183, &events);
    assert!(!logout.confirm(Response::Unsupported, |_| false));
    notice(removed);
    notice(cleaning);
    assert!(!logout.confirm(Response::Unsupported, |_| false));
    notice(removed);
    assert!(!logout.confirm(Response::Transition, |_| false));
    for pid in [168, 183] {
        assert!(!logout.confirm(Response::Unsupported, |p| p == pid));
    }
    assert!(logout.confirm(Response::Unsupported, |_| false));
    // Recheck after typing and clearing the returned password field.
    assert!(logout.confirm(Response::Unsupported, |_| false));
    notice("(gui/501 [100004]) <Notice>: entering bootstrap mode");
    assert!(!logout.confirm(Response::Unsupported, |_| false));
}

#[test]
fn another_session_or_a_printable_domain_invalidates_logout_evidence() {
    let (tx, events) = std::sync::mpsc::channel();
    let mut logout = Logout::begin(100_003, 168, 183, &events);
    tx.send(DomainEvent::Cleaning(100_004)).unwrap();
    tx.send(DomainEvent::Removed).unwrap();
    assert!(!logout.confirm(Response::Unsupported, |_| false));

    let mut logout = Logout::begin(100_003, 168, 183, &events);
    tx.send(DomainEvent::Cleaning(100_003)).unwrap();
    tx.send(DomainEvent::Removed).unwrap();
    assert!(logout.confirm(Response::Unsupported, |_| false));
    assert!(!logout.confirm(Response::Printed("gui/501 = {\n}".into()), |_| false));
    assert!(!logout.confirm(Response::Unsupported, |_| false));
}

#[test]
fn unrelated_notices_cannot_establish_gui_removal() {
    for line in [
        "(gui/501 [100003]) <Notice>: cleaning up",
        "com.apple.xpc.launchd|time (gui/501/com.apple.Finder [183]) <Notice>: cleaning up",
        "com.apple.xpc.launchd|time (gui/502 [100003]) <Notice>: cleaning up",
        "com.apple.xpc.launchd|time (user/501) <Notice>: removing child: gui/5010",
        "com.apple.xpc.launchd|time (user/502) <Notice>: removing child: gui/501",
    ] {
        assert_eq!(DomainEvent::parse(line), None);
    }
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
