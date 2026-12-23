//! Session transport. An authenticated connection owns exactly one Mach
//! namespace. No request carries a caller-selected task ID.
use std::env;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use serde::{Serialize, de::DeserializeOwned};

use crate::ipc::{Kernel, Reply, Request};

mod job;

const SESSION_ENV: &str = "WSM_SESSION";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
// Only control data and inline messages go over the socket. Large OOL
// descriptors refer to file mappings, independent of this frame limit.
const MAX_FRAME: usize = 8 * 1024 * 1024;

fn write_frame(stream: &mut TcpStream, frame: &mut Vec<u8>, value: &impl Serialize) -> io::Result<()> {
    frame.clear();
    frame.resize(4, 0);
    serde_json::to_writer(&mut *frame, value)?;
    let size = frame.len() - 4;
    if size > MAX_FRAME {
        return Err(io::Error::other("oversized session frame"));
    }
    frame[..4].copy_from_slice(&(size as u32).to_le_bytes());
    stream.write_all(frame)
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
    Ok(serde_json::from_slice(frame)?)
}

pub struct Connection {
    stream: BufReader<TcpStream>,
    pub(crate) endpoint: String,
    frame: Vec<u8>,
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
            stream.write_all(&token.to_be_bytes())?;
            let mut ack = [0];
            stream.read_exact(&mut ack)?;
            if ack != [1] {
                return Err(io::Error::other("session rejected worker"));
            }
            stream.set_read_timeout(None)?;
            Ok(Self {
                stream: BufReader::new(stream),
                endpoint: endpoint.into(),
                frame: Vec::new(),
            })
        };
        handshake().map_err(|err| format!("connect to wsm-sessiond: {err}"))
    }

    pub(crate) fn call(&mut self, request: Request) -> Result<Reply, String> {
        write_frame(self.stream.get_mut(), &mut self.frame, &request)
            .and_then(|_| read_frame(&mut self.stream, &mut self.frame))
            .map_err(|err| {
                // The request may have moved rights. Never retry on another connection.
                let _ = self.stream.get_ref().shutdown(Shutdown::Both);
                format!("wsm-sessiond: {err}")
            })
    }
}

fn serve_worker(mut reader: TcpStream, token: [u8; 16], kernel: Arc<Kernel>) -> io::Result<()> {
    reader.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut supplied = [0u8; 16];
    reader.read_exact(&mut supplied)?;
    if supplied != token {
        return Ok(());
    }
    reader.set_read_timeout(None)?;
    reader.set_nodelay(true)?;
    let mut writer = reader.try_clone()?;
    let (tx, rx) = mpsc::sync_channel::<Request>(1);
    let task = kernel.attach_worker(&reader);
    // Always keep a read in progress, even during an unbounded semaphore wait
    // or Mach receive. Killing a worker then closes the socket, detaches the
    // task and wakes the blocked dispatch. Each worker issues one RPC at a time.
    thread::scope(|scope| {
        let dispatcher = thread::Builder::new().spawn_scoped(scope, || {
            let mut frame = Vec::new();
            for request in rx {
                let reply = kernel.dispatch(task, request);
                if write_frame(&mut writer, &mut frame, &reply).is_err() {
                    break;
                }
            }
            let _ = writer.shutdown(Shutdown::Both);
        });
        if dispatcher.is_ok() && reader.write_all(&[1]).is_ok() {
            let mut reader = BufReader::new(&mut reader);
            let mut frame = Vec::new();
            while let Ok(request) = read_frame(&mut reader, &mut frame) {
                if tx.try_send(request).is_err() {
                    break;
                }
            }
        }
        drop(tx);
        kernel.detach(task);
    });
    Ok(())
}

/// Keep the listener available to descendants after their parent exits.
/// The accept loop itself must not keep a local session alive.
pub(crate) fn listen_with(kernel: &Arc<Kernel>) -> io::Result<String> {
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
                    thread::sleep(Duration::from_millis(10))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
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
                client.stream.get_mut().write_all(&u32::MAX.to_le_bytes()).unwrap();
                client.stream.get_ref().set_read_timeout(Some(HANDSHAKE_TIMEOUT)).unwrap();
                match client.stream.read(&mut [0]) {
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
}
