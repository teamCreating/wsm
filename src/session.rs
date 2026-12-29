//! Session transport. An authenticated connection owns exactly one Mach
//! namespace. No request carries a caller-selected task ID.
use std::env;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::{Serialize, de::DeserializeOwned};

use crate::ipc::{Kernel, Reply, Request};

mod blocks;
mod mailbox;
use mailbox::Mailbox;
mod job;
pub(crate) use blocks::{IdleWindow, precompile, worker_cache};

const SESSION_ENV: &str = "WSM_SESSION";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
// Only control data and inline messages go over the pipes. Large OOL
// descriptors refer to file mappings, independent of this frame limit.
const MAX_FRAME: usize = 8 * 1024 * 1024;

// A successful copyout only releases temporary resources. The next request
// on this pipe will be dispatched after that cleanup. Failed copyout must
// still wait for the kernel to undo its grants and deliver notifications.
fn one_way(request: &Request) -> bool {
    matches!(request, Request::FinishReceive(true))
}

fn write_frame(
    stream: &mut impl Write,
    frame: &mut Vec<u8>,
    value: &impl Serialize,
) -> io::Result<()> {
    encode(frame, value)?;
    stream.write_all(frame)
}

fn encode(frame: &mut Vec<u8>, value: &impl Serialize) -> io::Result<()> {
    frame.clear();
    frame.resize(4, 0);
    // Both ends of the private pipe run the same build. Compact enum tags
    // and integers keep the frequent port/process scans in one pipe write.
    postcard::to_io(value, &mut *frame).map_err(io::Error::other)?;
    let size = frame.len() - 4;
    if size > MAX_FRAME {
        return Err(io::Error::other("oversized session frame"));
    }
    frame[..4].copy_from_slice(&(size as u32).to_le_bytes());
    Ok(())
}

fn read_frame<T: DeserializeOwned>(stream: &mut impl Read, frame: &mut Vec<u8>) -> io::Result<T> {
    let mut size = [0u8; 4];
    stream.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size > MAX_FRAME {
        return Err(io::Error::other("oversized session frame"));
    }
    frame.resize(size, 0);
    stream.read_exact(frame)?;
    decode(frame)
}

fn decode<T: DeserializeOwned>(frame: &[u8]) -> io::Result<T> {
    let (value, trailing) = postcard::take_from_bytes(frame)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if !trailing.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "trailing session data"));
    }
    Ok(value)
}

struct Transport {
    mailbox: Option<Mailbox>,
    control: TcpStream,
    requests: io::PipeWriter,
    replies: BufReader<io::PipeReader>,
    frame: Vec<u8>,
}

pub struct Connection {
    transport: Option<Transport>,
    pub(crate) endpoint: String,
}

impl Connection {
    pub fn from_env() -> Result<Option<Self>, String> {
        match env::var(SESSION_ENV) {
            Ok(endpoint) => Self::connect(&endpoint).map(Some),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(_) => Err("invalid WSM_SESSION".into()),
        }
    }

    fn connect(endpoint: &str) -> Result<Self, String> {
        let (port, secret) = endpoint.split_once(':').ok_or("invalid WSM_SESSION")?;
        let port = port.parse::<u16>().map_err(|_| "invalid session port")?;
        let token = u128::from_str_radix(secret, 16).map_err(|_| "invalid session token")?;
        let handshake = || -> io::Result<Self> {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
            stream.set_nodelay(true)?;
            stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
            // Keep both server ends alive until the authenticated daemon
            // acknowledges duplicating them from this process.
            let (rx, requests) = io::pipe()?;
            let (replies, tx) = io::pipe()?;
            let mut hello = [0u8; 32];
            hello[..16].copy_from_slice(&token.to_be_bytes());
            hello[16..24].copy_from_slice(&(rx.as_raw_handle() as u64).to_le_bytes());
            hello[24..].copy_from_slice(&(tx.as_raw_handle() as u64).to_le_bytes());
            stream.write_all(&hello)?;
            let mut ack = [0];
            stream.read_exact(&mut ack)?;
            if ack != [1] {
                return Err(io::Error::other("session rejected worker"));
            }
            Ok(Self {
                transport: Some(Transport {
                    mailbox: None,
                    control: stream,
                    requests,
                    replies: BufReader::new(replies),
                    frame: Vec::new(),
                }),
                endpoint: endpoint.into(),
            })
        };
        handshake().map_err(|err| format!("connect to wsm-sessiond: {err}"))
    }

    pub(crate) fn call(&mut self, request: Request) -> Result<Reply, String> {
        let io = self
            .transport
            .as_mut()
            .ok_or("wsm-sessiond: disconnected")?;
        let result = (|| {
            if let Some(mailbox) = &io.mailbox {
                mailbox.send(&mut io.requests, &mut io.frame, &request)?;
                return mailbox.recv(&mut io.replies, &mut io.frame);
            }
            write_frame(&mut io.requests, &mut io.frame, &request)?;
            if one_way(&request) {
                Ok(Reply::Value(Ok(0)))
            } else {
                match read_frame(&mut io.replies, &mut io.frame)? {
                    Reply::Mailbox(name) => {
                        io.mailbox = Some(Mailbox::open(&name)?);
                        Ok(Reply::Value(Ok(0)))
                    }
                    reply => Ok(reply),
                }
            }
        })();
        result.map_err(|err| {
            // Never retry a request that may have moved rights. Both the
            // control monitor and an idle pipe reader need to see EOF now.
            if let Some(io) = self.transport.take() {
                let _ = io.control.shutdown(Shutdown::Both);
            }
            format!("wsm-sessiond: {err}")
        })
    }
}

pub(crate) fn desktop_service(path: &str) -> bool {
    matches!(
        path,
        "/sbin/launchd"
            | "/usr/libexec/lsd"
            | "/usr/libexec/runningboardd"
            | "/System/Library/CoreServices/launchservicesd"
            | "/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer"
            | "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder"
            | "/System/Library/CoreServices/Dock.app/Contents/MacOS/Dock"
    )
}

fn serve_worker(mut reader: TcpStream, token: [u8; 16], kernel: Arc<Kernel>) -> io::Result<()> {
    reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut supplied = [0u8; 16];
    reader.read_exact(&mut supplied)?;
    if supplied != token {
        return Ok(());
    }
    let mut handles = [0u8; 16];
    reader.read_exact(&mut handles)?;
    reader.set_read_timeout(None)?;
    reader.set_nodelay(true)?;
    let control = &reader;
    let (task, rx, mut tx) = kernel.attach_worker(control, handles)?;
    // The worker has only one RPC outstanding. Dispatch directly on the
    // pipe reader, without a socket round trip or a thread handoff per
    // request. Watch the control socket independently so a worker dying in
    // an unbounded Mach wait still detaches its task and wakes the waiter.
    thread::scope(|scope| {
        let dispatch = &kernel;
        let dispatcher = thread::Builder::new().spawn_scoped(scope, move || {
            let mut frame = Vec::new();
            let mut rx = BufReader::new(rx);
            let graphical = env::var_os("WSM_REIMS_DLL").is_some();
            let mut mailbox: Option<Mailbox> = None;
            let fast = graphical && env::var_os("WSM_GRAPHICS_PROBE").as_deref() == Some("1".as_ref());
            while let Ok(request) = match &mailbox {
                Some(m) => m.recv(&mut rx, &mut frame),
                None => read_frame(&mut rx, &mut frame),
            } {
                let mut upgrade = false;
                // The emulation thread blocks on this dedicated pipe for
                // every synchronous request. Match its scheduling priority
                // for desktop services, resetting it on each subsequent exec.
                if graphical && let Request::SetImage(path, ..) = &request {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                        THREAD_PRIORITY_NORMAL,
                    };
                    upgrade = fast && mailbox.is_none() && (path.ends_with("/WindowServer")
                        || path.ends_with("/launchservicesd") || path.contains(".app/Contents/MacOS/"));
                    let priority = if desktop_service(path) {
                        THREAD_PRIORITY_ABOVE_NORMAL
                    } else {
                        THREAD_PRIORITY_NORMAL
                    };
                    // SAFETY: this pseudo handle denotes the current dispatcher.
                    unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                }
                let reply_needed = !one_way(&request);
                let reply = dispatch.dispatch(task, request);
                if let Some(m) = &mailbox {
                    if m.send(&mut tx, &mut frame, &reply).is_err() { break; }
                } else if upgrade && matches!(reply, Reply::Value(Ok(0))) && let Ok(m) = Mailbox::new() {
                    if write_frame(&mut tx, &mut frame, &Reply::Mailbox(m.name())).is_err() { break; }
                    mailbox = Some(m);
                } else if reply_needed && write_frame(&mut tx, &mut frame, &reply).is_err() {
                    break;
                }
            }
            let _ = control.shutdown(Shutdown::Both);
        });
        let mut monitor = control;
        if dispatcher.is_ok() && monitor.write_all(&[1]).is_ok() {
            let _ = monitor.read_exact(&mut [0u8]);
        }
        kernel.detach(task);
    });
    Ok(())
}

/// Keep the listener available to descendants after their parent exits.
/// The accept loop itself must not keep a local session alive.
pub(crate) fn listen_with(kernel: &Arc<Kernel>) -> io::Result<String> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, SOCKET_ERROR, WSAPOLLFD, WSAPoll};

    let kernel = Arc::downgrade(kernel);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let mut token = [0u8; 16];
    getrandom::fill(&mut token).map_err(|err| io::Error::other(err.to_string()))?;
    listener.set_nonblocking(true)?;
    thread::Builder::new().spawn(move || {
        while kernel.strong_count() != 0 {
            match listener.accept() {
                Ok((stream, _)) => {
                    let Some(kernel) = kernel.upgrade() else {
                        break;
                    };
                    if stream.set_nonblocking(false).is_ok() {
                        let _ = thread::Builder::new()
                            .spawn(move || serve_worker(stream, token, kernel));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // Wake on an incoming worker. The timeout only bounds
                    // how long the listener can outlive the last kernel owner.
                    let mut socket = WSAPOLLFD {
                        fd: listener.as_raw_socket() as usize,
                        events: POLLRDNORM,
                        revents: 0,
                    };
                    // SAFETY: The listener owns the socket throughout this
                    // synchronous poll, and the array has exactly one entry.
                    let ready = unsafe { WSAPoll(&mut socket, 1, 10) };
                    if ready == SOCKET_ERROR || (ready > 0 && socket.revents & POLLRDNORM == 0) {
                        // Avoid spinning on a provider that cannot poll listeners.
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    })?;
    Ok(format!("{port}:{:032x}", u128::from_be_bytes(token)))
}

/// Standalone daemon. The private startup pipe supplies the endpoint and its
/// token. The parent keeps stdin open until all workers have finished.
pub fn serve() -> io::Result<()> {
    let kernel = Arc::new(Kernel::default());
    writeln!(io::stdout(), "{}", listen_with(&kernel)?)?;
    io::stdout().flush()?;
    let _ = io::stdin().read(&mut [0])?;
    Ok(())
}

/// Keep `cargo run -- run ...` self-contained when only wsm.exe was built.
/// A worker already launched by a Session simply executes its own guest.
pub fn launch_worker() -> io::Result<Option<i32>> {
    launch_worker_with_profile(false)
}

pub fn launch_worker_with_profile(phase5: bool) -> io::Result<Option<i32>> {
    if env::var_os(SESSION_ENV).is_some() {
        if phase5 && env::var_os("WSM_PHASE5").as_deref() != Some(OsStr::new("1")) {
            return Err(io::Error::other(
                "use Session::start_phase5 for --phase5 workers",
            ));
        }
        job::join_from_env()?;
        return Ok(None);
    }
    let job = job::WorkerJob::new()?;
    let kernel = Arc::new(Kernel::default());
    let mut worker = Command::new(env::current_exe()?);
    let cache = blocks::Cache::new(phase5);
    cache.configure(&mut worker);
    if phase5 {
        worker.env("WSM_PHASE5", "1");
    }
    job.configure(&mut worker);
    let status = worker
        .args(env::args_os().skip(1))
        .env(SESSION_ENV, listen_with(&kernel)?)
        .status()?;
    Ok(Some(status.code().unwrap_or(1)))
}

/// Own a dedicated daemon and launch multiple workers in its namespace.
pub struct Session {
    phase5: bool,
    cache: blocks::Cache,
    daemon: Child,
    endpoint: String,
    job: job::WorkerJob,
}

impl Session {
    pub fn start(program: impl AsRef<OsStr>) -> io::Result<Self> {
        Self::start_profile(program.as_ref(), false, None)
    }

    pub fn start_phase5(program: impl AsRef<OsStr>) -> io::Result<Self> {
        Self::start_profile(program.as_ref(), true, None)
    }

    /// Scope frame capture to this daemon, without changing the environment
    /// of other sessions or the test process.
    pub fn start_phase5_with_capture(program: impl AsRef<OsStr>, dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Self::start_profile(program.as_ref(), true, Some(dir))
    }

    fn start_profile(program: &OsStr, phase5: bool, capture: Option<&Path>) -> io::Result<Self> {
        let job = job::WorkerJob::new()?;
        let mut cmd = Command::new(program);
        if phase5 {
            cmd.env("WSM_PHASE5", "1");
        }
        if let Some(dir) = capture {
            cmd.env("WSM_CAPTURE_FRAMES_DIR", dir);
        }
        let mut daemon = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        let mut startup = BufReader::new(daemon.stdout.take().unwrap());
        let mut session = Self {
            phase5,
            cache: blocks::Cache::new(phase5),
            daemon,
            endpoint: String::new(),
            job,
        };
        if startup.read_line(&mut session.endpoint)? == 0 {
            return Err(io::Error::other("wsm-sessiond exited during startup"));
        }
        session.endpoint.truncate(session.endpoint.trim_end().len());
        Ok(session)
    }

    pub fn configure<'a>(&self, cmd: &'a mut Command) -> &'a mut Command {
        self.cache.configure(cmd);
        if self.phase5 {
            cmd.env("WSM_PHASE5", "1");
        }
        self.job.configure(cmd);
        cmd.env(SESSION_ENV, &self.endpoint)
    }

    pub fn connect(&self) -> Result<Connection, String> {
        Connection::connect(&self.endpoint)
    }

    pub fn id(&self) -> u32 {
        self.daemon.id()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Child::wait closes its stdin first, signalling EOF to serve().
        let _ = self.daemon.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_wait_frames_preserve_fields_and_reject_trailing_bytes() {
        use crate::ipc::WaitSource;
        let request = Request::WaitForSources(
            vec![
                WaitSource::Process {
                    pid: 42,
                    exec: Some(7),
                    exit: true,
                },
                WaitSource::Send {
                    name: 0xffff_0003,
                    disposition: 19,
                },
                WaitSource::FsEvents(5),
            ],
            50_000,
            3,
        );
        let mut bytes = Vec::new();
        let mut scratch = Vec::new();
        write_frame(&mut bytes, &mut scratch, &request).unwrap();
        let Request::WaitForSources(sources, 50_000, 3) =
            read_frame(&mut &bytes[..], &mut scratch).unwrap() else { panic!() };
        assert!(matches!(sources.as_slice(), [
            WaitSource::Process { pid: 42, exec: Some(7), exit: true },
            WaitSource::Send { name: 0xffff_0003, disposition: 19 },
            WaitSource::FsEvents(5),
        ]));
        bytes.push(0);
        let len = (bytes.len() - 4) as u32;
        bytes[..4].copy_from_slice(&len.to_le_bytes());
        assert!(matches!(read_frame::<Request>(&mut &bytes[..], &mut scratch),
            Err(e) if e.kind() == io::ErrorKind::InvalidData));
    }

    #[test]
    fn invalid_token_and_oversized_frame_leave_no_task() {
        let kernel = Arc::new(Kernel::default());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let endpoint = format!("{port}:1");
        for authenticated in [false, true] {
            let worker_kernel = kernel.clone();
            let stream = listener.try_clone().unwrap();
            let worker = thread::spawn(move || {
                let (stream, _) = stream.accept().unwrap();
                serve_worker(stream, 1u128.to_be_bytes(), worker_kernel).unwrap();
            });
            if authenticated {
                let mut client = Connection::connect(&endpoint).unwrap();
                let transport = client.transport.as_mut().unwrap();
                transport
                    .requests
                    .write_all(&u32::MAX.to_le_bytes())
                    .unwrap();
                match transport.control.read(&mut [0]) {
                    Ok(0) => {}
                    Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
                    other => panic!("expected session disconnect, got {other:?}"),
                }
            } else {
                assert!(Connection::connect(&format!("{port}:2")).is_err());
            }
            worker.join().unwrap();
            let observer = kernel.attach();
            let Reply::Stats(stats) = kernel.dispatch(observer, Request::Stats) else {
                panic!("missing session stats")
            };
            assert_eq!(stats.tasks, 1);
            kernel.detach(observer);
        }
    }

    #[test]
    fn local_frame_error_releases_dispatcher_before_connection_drop() {
        let kernel = Arc::new(Kernel::default());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = format!("{}:1", listener.local_addr().unwrap().port());
        let (done, completion) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve_worker(stream, 1u128.to_be_bytes(), kernel).unwrap();
            done.send(()).unwrap();
        });
        let mut client = Connection::connect(&endpoint).unwrap();
        // A one-way cleanup must not leave a reply for the next call.
        for success in [true, true, false, true] {
            assert!(matches!(
                client.call(Request::FinishReceive(success)),
                Ok(Reply::Value(Ok(0)))
            ));
            assert!(matches!(client.call(Request::Stats), Ok(Reply::Stats(_))));
        }
        assert!(matches!(client.call(Request::Pid), Ok(Reply::Value(Ok(_)))));
        // Encoding fails before writing a byte, with the dispatcher still
        // waiting for the next request header.
        assert!(matches!(
            client.call(Request::Lookup("x".repeat(MAX_FRAME))),
            Err(err) if err.contains("oversized session frame")
        ));
        completion.recv_timeout(HANDSHAKE_TIMEOUT).unwrap();
        worker.join().unwrap();
        assert!(client.call(Request::Pid).is_err());
    }
}
