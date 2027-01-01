//! Mach IPC boundary. Only task-local names and descriptors cross the wire.
//! The same kernel serves standalone library users and sessiond workers.
mod display;
pub(crate) use display::DisplayMode;
mod kernel;
pub(crate) mod disk;
mod message;
use crate::runtime::files::FdSnapshot;
use crate::{session::Connection, shared::SharedMapping, vm::VmSpace};
pub(crate) use kernel::Kernel;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

type Kr<T> = Result<T, u32>;
const INVALID_NAME: u32 = 15;
const INVALID_RIGHT: u32 = 17;
const INVALID_VALUE: u32 = 18;
const SEND_INVALID_RIGHT: u32 = 0x1000000a;
const SEND_INVALID_MEMORY: u32 = 0x1000000c;
const RCV_INVALID_DATA: u32 = 0x10004008;
const LIMIT: usize = 64 * 1024;

// Darwin packs Mach structs on 4-byte boundaries even for 64-bit tasks.
pub(crate) fn trailer_size(options: u32) -> u32 {
    match (options >> 24) & 15 {
        0 => 8,
        1 => 12, // sequence number
        2 => 20, // security token
        3 => 52, // audit token
        4 => 60, // port context
        _ => 68, // maximum (MAC policy and labels)
    }
}

pub(crate) const AUDIT_SESSION: u32 = 100001;

pub(crate) const SETUP_SPRINGBOARD: &str =
    "/System/Library/CoreServices/Setup Assistant.app/Contents/SharedSupport/SetupAssistantSpringboard";
pub(crate) const SETUP_ASSISTANT: &str =
    "/System/Library/CoreServices/Setup Assistant.app/Contents/MacOS/Setup Assistant";

pub(crate) fn setup_image(path: &str) -> bool {
    matches!(path, SETUP_SPRINGBOARD | SETUP_ASSISTANT)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct AuditInfo {
    pub auid: u32,
    pub mask: [u32; 2],
    pub terminal: [u32; 6],
    pub asid: u32,
    pub flags: u64,
}

impl Default for AuditInfo {
    fn default() -> Self {
        Self {
            auid: 0,
            mask: [0; 2],
            terminal: [0, 4, 0, 0, 0, 0],
            asid: AUDIT_SESSION,
            flags: 0,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) enum AuditRequest {
    Join(u32),
    Current,
    Session(u32),
    Process(u32),
    SetFlags(u64),
    SetId(u32),
    Set(AuditInfo),
}

#[derive(Default, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Credentials {
    pub user: [u32; 3],
    pub group: [u32; 3],
    // Snapshot credentials accompany Mach messages even after sender exit.
    pub audit: AuditInfo,
}

impl Credentials {
    pub fn change(&mut self, syscall: u32, value: u32) -> Result<(), i32> {
        if value == u32::MAX {
            return Err(22);
        }
        let privileged = self.user[1] == 0;
        let ids = if matches!(syscall, 23 | 183) {
            &mut self.user
        } else {
            &mut self.group
        };
        if !privileged && !ids.contains(&value) {
            return Err(1);
        }
        if privileged && matches!(syscall, 23 | 181) {
            *ids = [value; 3];
        }
        ids[1] = value;
        Ok(())
    }
    pub fn token(self, pid: u32) -> [u32; 8] {
        [
            self.audit.auid,
            self.user[1],
            self.group[1],
            self.user[0],
            self.group[0],
            pid,
            self.audit.asid,
            1,
        ]
    }
}

pub(crate) fn audit_token(pid: u32) -> [u32; 8] {
    Credentials::default().token(pid)
}

pub(crate) fn trailer(options: u32, seqno: u32, pid: u32, context: u64) -> Vec<u8> {
    let size = trailer_size(options);
    let mut bytes = vec![0; size as usize];
    message::put(&mut bytes, 4, size);
    if size >= 12 {
        message::put(&mut bytes, 8, seqno);
    }
    if pid == 0 && size >= 20 {
        // XNU kernel security and audit tokens are {0,1} and all-zero.
        message::put(&mut bytes, 16, 1);
    } else if size >= 52 {
        for (i, value) in audit_token(pid).into_iter().enumerate() {
            message::put(&mut bytes, 20 + 4 * i, value);
        }
    }
    if size >= 60 {
        bytes[52..60].copy_from_slice(&context.to_le_bytes());
    }
    bytes
}

/// The parent transmits a single-use ticket to the child over its private
/// startup pipe. Neither worker is allowed to name a task to copy rights from.
pub(crate) type SpawnTicket = [u8; 16];

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct PortActions {
    pub audit: Vec<u32>,
    pub special: Vec<(u32, u32)>,
    pub registered: Option<[u32; 3]>,
    // Other port actions also require a send right during copyin.
    pub validate: Vec<u32>,
}

// Polling is read-only. A receive, including descriptor copyout and the
// receive trailer, always goes through the normal Mach message path.
pub(crate) const MAX_POLL: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Poll {
    Port(u32),
    Process(u32),
    SendRight(u32),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Readiness {
    Port(Kr<Option<(u32, u32)>>),
    Process(Option<u32>),
    SendRight(bool),
}

/// One guest process as observed under the session kernel's state lock.
#[derive(Serialize, Deserialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub parent: u32,
    pub pgid: u32,
    pub comm: [u8; 16],
    pub user: [u32; 3],
    pub group: [u32; 3],
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    AuditPort(u32),
    Audit(AuditRequest),
    Display(display::Display),
    Present(u32),
    PresentCursor(u32, Option<[i32; 4]>),
    LastCursorPresentation,
    LastPresentation,
    Credentials(Credentials),
    Pid,
    Init,
    Register([u32; 3]),
    Registered(u32),
    Special(u32),
    SetSpecial(u32, u32),
    StagePorts(Option<SpawnTicket>, PortActions),
    InheritPorts(SpawnTicket),
    CancelPorts,
    TaskName(u32),
    TaskPid(u32),
    DenyAttach,
    DebugAttach(u32),
    CreateIdentity,
    IdentityPid(u32),
    ResolveIdentity(u32),
    TaskAudit(u32),
    ProcessGeneration(u32),
    SetImage(String, u32, u32),
    Image(u32),
    Processes,
    Ready(u32),
    Peek(u32),
    Poll(Vec<Poll>),
    SelfPort(u32),
    IoPort,
    Disk(disk::Operation),
    DiskMatch(u32, disk::Match),
    SetupExit(i32),
    HidGlobals(u32, Option<bool>),
    HidSetMouseLocation(u32, i32, i32),
    HidMap(u32, bool),
    HidNotify(u32, u32, bool),
    ThreadPort(u64),
    RetireThread(u64),
    Stats,
    BootUuid,
    Clock,
    Allocate(u32),
    Construct(u32, u32, u64, Option<u32>),
    Destruct(u32, i32),
    TimerCreate,
    TimerDestroy(u32),
    TimerArm(u32, u64, u64),
    TimerCancel(u32),
    Modify(u32, u32, i32),
    Deallocate(u32),
    Destroy(u32),
    Extract(u32, u32),
    Insert(u32, u32, u32),
    Member(u32, u32, i32),
    Type(u32),
    Refs(u32, u32),
    Status(u32),
    IsSemaphore(u32),
    MakeFileport(FdSnapshot, Option<usize>),
    OpenFileport(u32),
    MakeMemoryEntry(String, usize, u32, u64),
    OpenMemoryEntry(u32),
    MapInto(u32, u32, MapRange),
    Mapped(u64, Kr<u64>),
    ShmOpen(String, bool, bool),
    ShmUnlink(String),
    Limit(u32, u32),
    SetContext(u32, u64),
    Guard(u32, u64, bool),
    Unguard(u32, u64),
    GetContext(u32),
    CheckService(u32, u32),
    AssertGuard(u32, u64),
    Notify(u32, u32, u32, bool),
    NotifySendPossible(u32, u32, u32, bool),
    Backup(u32, u32, u32),
    NoSenders(u32, u32, u32, u32),
    Publish(String, u32),
    Lookup(String),
    CreateSemaphore(i32, i32),
    DestroySemaphore(u32),
    Semaphore(i32, [u32; 4]),
    Send(Packet, Option<u32>, bool),
    Receive(u32, u32, Option<u32>, u32),
    Exchange(Packet, bool, ReceivePoll),
    WaitForSources(Vec<WaitSource>, u32, u32),
    FinishReceive(bool),
    HidOpen(u32, bool, bool),
    FsInterest,
    FsWatch(Vec<u8>, u32),
    FsFilter(u32, Vec<u32>),
    FsUnwatch(u32),
    FsRead(u32, u32),
    FsNotify(u32, u32, Vec<u8>),
    EnableDonation(u32),
    CaptureNextFrame,
    TerminationEpoch,
    PendingTermination,
    TerminateProcess(u32, u32),
    ExitStatus(u32),
    WatchFrame([u32; 4], u32),
    FrameChange,
    WatchFrameMatch([u32; 4], Vec<u8>, u32),
    SetupStarted,
}
#[derive(Serialize, Deserialize, Copy, Clone)]
pub(crate) struct ReceivePoll {
    name: u32,
    capacity: u32,
    options: u32,
}

// A launchd workqueue can watch hundreds of jobs. Cover the same batch
// as a readiness scan so the tail does not force a 2 ms polling loop.
pub(crate) const MAX_WAIT_SOURCES: usize = MAX_POLL;
// The kernel wakes these waits on delivery, port death or task termination.
// Avoid forcing every idle daemon through the guest scheduler 20 times/s.
pub(crate) const MAX_SOURCE_WAIT_US: u32 = 250_000;

#[derive(Serialize, Deserialize, Copy, Clone)]
pub(crate) enum WaitSource {
    Receive(u32),
    Send { name: u32, disposition: u8 },
    FsEvents(u32),
    Semaphore(u32),
    // A watched exec generation is optional. Exit-only registrations can
    // sleep across an exec without scheduling another guest kevent scan.
    Process { pid: u32, exec: Option<u32>, exit: bool },
    // EVFILT_MACHPORT observes the queue without entering a receive trap.
    MachPort(u32),
}

#[derive(Serialize, Deserialize, Default)]
pub(crate) struct Packet {
    bytes: Vec<u8>,
    mappings: Vec<String>,
    // Concatenated OOL port names in descriptor order. These need the same
    // namespace translation as inline rights, never a shared byte mapping.
    ports: Vec<u32>,
}

#[derive(Serialize, Deserialize, Copy, Clone)]
pub(crate) struct MapRange {
    pub size: u64,
    pub offset: u64,
    pub prot: u32,
    pub max: u32,
}

#[derive(Serialize, Deserialize, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub tasks: usize,
    pub ports: usize,
    pub messages: usize,
    pub mappings: usize,
    pub waiters: usize,
}
#[derive(Serialize, Deserialize)]
pub(crate) enum Reply {
    Audit(Result<AuditInfo, i32>),
    TaskAudit([u32; 8]),
    Surface(display::View),
    Frame(Option<(display::View, u64, u32)>),
    Serial(u64),
    Value(Kr<u32>),
    Stats(Stats),
    LastPresentation(Option<crate::surface::Presentation>),
    LastCursorPresentation(Option<crate::surface::CursorPresentation>),
    BootUuid(String),
    Clock((u64, u64, u64)),
    TimerDeadline(u64),
    Context(u64),
    Image(String, u32, u32),
    Processes(Vec<ProcessInfo>),
    Status([u32; 10]),
    Peek(Option<(u32, u32)>),
    Readiness(Vec<Readiness>),
    Workq(Vec<(Poll, Readiness)>),
    // Only grants and out-of-line mappings need a copyout acknowledgement.
    Message(Packet, Vec<u8>, bool),
    Exchanged(Box<Reply>),
    File(FdSnapshot, Option<usize>),
    MemoryEntry(String, usize, u32, u64),
    Install(u64, String, usize, MapRange),
    Mapped(Kr<u64>),
    Shm(usize),
    TooLarge(u32, Option<u32>),
    FsInterest(String),
    FsRecords(Vec<u8>),
    DiskData(Vec<u8>),
    DiskContainer(disk::Container),
    DiskSpace(disk::SpaceInfo),
    Extracted(u32, u8),
    TerminationEpoch(String),
    ExitStatus(Option<u32>),
    Mailbox(String),
    DisplayMode(DisplayMode),
}

enum Service {
    Local(Arc<Kernel>, u64),
    Remote(Connection),
}
pub struct Client {
    service: Service,
    pid: u32,
    endpoint: Option<String>,
    fs_interest: Option<SharedMapping>,
    termination_epoch: Option<SharedMapping>,
    last_termination_epoch: u32,
    terminated: Option<u32>,
}
impl Drop for Client {
    fn drop(&mut self) {
        if let Service::Local(k, task) = &self.service {
            k.detach(*task)
        }
    }
}
impl Default for Client {
    fn default() -> Self {
        Self::local(Arc::new(Kernel::default()))
    }
}
impl Client {
    pub(crate) fn wait_for_sources(&mut self, sources: Vec<WaitSource>, micros: u32) -> Option<usize> {
        let end = sources.len();
        self.wait_for_events(sources, micros, end).map(|(i, _)| i)
    }

    // The workqueue suffix is scanned immediately on wake, before running
    // another guest instruction. Direct thread waits only need the index.
    pub(crate) fn wait_for_events(
        &mut self,
        sources: Vec<WaitSource>,
        micros: u32,
        workq: usize,
    ) -> Option<(usize, Vec<(Poll, Readiness)>)> {
        match self.call(Request::WaitForSources(sources, micros, workq as u32)) {
            Reply::Value(Ok(index)) => Some((index.checked_sub(1)? as usize, Vec::new())),
            Reply::Workq(prefix) => Some((workq + prefix.len().checked_sub(1)?, prefix)),
            _ => None,
        }
    }
    pub(crate) fn map_into(&mut self, task: u32, entry: u32, range: MapRange) -> Kr<u64> {
        match self.call(Request::MapInto(task, entry, range)) {
            Reply::Mapped(result) => result,
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }
    pub(crate) fn make_memory_entry(
        &mut self,
        mapping: &SharedMapping,
        prot: u32,
        data_offset: u64,
    ) -> Kr<u32> {
        self.value(Request::MakeMemoryEntry(
            mapping.name().to_owned(),
            mapping.len(),
            prot,
            data_offset,
        ))
    }

    pub(crate) fn open_memory_entry(&mut self, name: u32) -> Kr<(SharedMapping, u32, u64)> {
        match self.call(Request::OpenMemoryEntry(name)) {
            Reply::MemoryEntry(name, len, prot, data_offset) => {
                let mapping = SharedMapping::open(&name, len).map_err(|_| INVALID_RIGHT)?;
                Ok((mapping, prot, data_offset))
            }
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }

    pub(crate) fn make_fileport(
        &mut self,
        info: FdSnapshot,
        file: Option<&std::fs::File>,
    ) -> Kr<u32> {
        use std::os::windows::io::AsRawHandle;
        self.value(Request::MakeFileport(
            info,
            file.map(|f| f.as_raw_handle() as usize),
        ))
    }

    pub(crate) fn open_fileport(&mut self, name: u32) -> Kr<(FdSnapshot, Option<std::fs::File>)> {
        use std::os::windows::io::FromRawHandle;
        match self.call(Request::OpenFileport(name)) {
            // The authenticated server duplicates the handle into this worker
            // before replying. It is now exclusively owned by the File.
            Reply::File(info, raw) => Ok((
                info,
                raw.map(|h| unsafe { std::fs::File::from_raw_handle(h as _) }),
            )),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }

    pub(crate) fn shm_open(
        &mut self,
        name: String,
        create: bool,
        exclusive: bool,
    ) -> Result<std::fs::File, i32> {
        use std::os::windows::io::FromRawHandle;
        match self.call(Request::ShmOpen(name, create, exclusive)) {
            // Owned duplicate created in this worker by the session server.
            Reply::Shm(h) => Ok(unsafe { std::fs::File::from_raw_handle(h as _) }),
            Reply::Value(Err(e)) => Err(e as i32),
            _ => Err(5),
        }
    }

    pub(crate) fn shm_unlink(&mut self, name: String) -> Result<(), i32> {
        self.value(Request::ShmUnlink(name))
            .map(|_| ())
            .map_err(|e| e as i32)
    }

    fn local(k: Arc<Kernel>) -> Self {
        let task = k.attach();
        Self {
            service: Service::Local(k, task),
            pid: task as u32,
            endpoint: None,
            fs_interest: None,
            termination_epoch: None,
            last_termination_epoch: 0,
            terminated: None,
        }
    }
    pub fn from_env() -> Result<Self, String> {
        match Connection::from_env()? {
            Some(c) => Self::connect(c),
            None => Ok(Self::default()),
        }
    }
    pub(crate) fn fork_client(&self) -> Result<Self, String> {
        match &self.service {
            Service::Local(kernel, _) => Ok(Self::local(kernel.clone())),
            Service::Remote(_) => Self::from_env(),
        }
    }
    pub fn connect(mut c: Connection) -> Result<Self, String> {
        let Reply::Value(Ok(pid)) = c.call(Request::Pid)? else {
            return Err("missing session task identity".into());
        };
        Ok(Self {
            service: Service::Remote(c),
            pid,
            endpoint: None,
            fs_interest: None,
            termination_epoch: None,
            last_termination_epoch: 0,
            terminated: None,
        })
    }
    pub(crate) fn configure_child(
        &mut self,
        cmd: &mut std::process::Command,
    ) -> std::io::Result<()> {
        let endpoint = match &self.service {
            Service::Local(k, _) => {
                if self.endpoint.is_none() {
                    self.endpoint = Some(crate::session::listen_with(k)?);
                }
                self.endpoint.as_ref().unwrap()
            }
            Service::Remote(c) => &c.endpoint,
        };
        cmd.env("WSM_SESSION", endpoint);
        Ok(())
    }
    pub fn register_ports(&mut self, ports: [u32; 3]) -> u32 {
        self.code(Request::Register(ports))
    }
    pub fn registered_port(&mut self, index: u32) -> Kr<u32> {
        self.value(Request::Registered(index))
    }
    pub fn claim_init(&mut self) -> Kr<()> {
        self.pid = self.value(Request::Init)?;
        Ok(())
    }
    pub fn bootstrap(&mut self) -> Kr<u32> {
        self.special_port(4)
    }
    pub fn set_bootstrap(&mut self, name: u32) -> Kr<u32> {
        self.set_special_port(4, name)
    }
    pub(crate) fn special_port(&mut self, slot: u32) -> Kr<u32> {
        self.value(Request::Special(slot))
    }
    pub(crate) fn set_special_port(&mut self, slot: u32, name: u32) -> Kr<u32> {
        self.value(Request::SetSpecial(slot, name))
    }
    pub(crate) fn stage_ports(
        &mut self,
        ticket: Option<SpawnTicket>,
        actions: PortActions,
    ) -> Kr<u32> {
        self.value(Request::StagePorts(ticket, actions))
    }
    pub(crate) fn inherit_ports(&mut self, ticket: SpawnTicket) -> Kr<u32> {
        self.value(Request::InheritPorts(ticket))
    }
    pub(crate) fn cancel_ports(&mut self) {
        self.code(Request::CancelPorts);
    }
    pub(crate) fn set_image(&mut self, path: &str, parent: u32, group: u32) {
        self.code(Request::SetImage(path.into(), parent, group));
    }
    pub(crate) fn image(&mut self, pid: u32) -> Option<(String, u32, u32)> {
        match self.call(Request::Image(pid)) {
            Reply::Image(path, parent, group) => Some((path, parent, group)),
            _ => None,
        }
    }
    /// List live guest processes in this session.
    pub fn processes(&mut self) -> Result<Vec<ProcessInfo>, i32> {
        match self.call(Request::Processes) {
            Reply::Processes(processes) => Ok(processes),
            _ => Err(5), // EIO
        }
    }
    pub(crate) fn task_name(&mut self, pid: u32) -> Kr<u32> {
        self.value(Request::TaskName(pid))
    }
    pub(crate) fn task_pid(&mut self, port: u32) -> Kr<u32> {
        self.value(Request::TaskPid(port))
    }
    pub(crate) fn deny_attach(&mut self) -> Kr<u32> {
        self.value(Request::DenyAttach)
    }
    pub(crate) fn debug_attach(&mut self, pid: u32) -> Kr<u32> {
        self.value(Request::DebugAttach(pid))
    }
    pub(crate) fn create_identity(&mut self) -> Kr<u32> {
        self.value(Request::CreateIdentity)
    }
    pub(crate) fn identity_pid(&mut self, port: u32) -> Kr<u32> {
        self.value(Request::IdentityPid(port))
    }
    pub(crate) fn resolve_identity(&mut self, name: u32) -> Kr<u32> {
        self.value(Request::ResolveIdentity(name))
    }
    pub(crate) fn task_audit(&mut self, name: u32) -> Kr<[u32; 8]> {
        match self.call(Request::TaskAudit(name)) {
            Reply::TaskAudit(token) => Ok(token),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(INVALID_VALUE),
        }
    }
    /// Read the guest audit token without retaining a task-name right.
    pub fn process_audit_token(&mut self, pid: u32) -> Kr<[u32; 8]> {
        let name = self.task_name(pid)?;
        let result = self.task_audit(name);
        let _ = self.deallocate(name);
        result
    }
    pub fn process_alive(&mut self, pid: u32) -> bool {
        self.process_generation(pid).is_some()
    }
    pub(crate) fn process_generation(&mut self, pid: u32) -> Option<u32> {
        self.value(Request::ProcessGeneration(pid)).ok()
    }
    pub fn ready_port(&mut self, name: u32) -> Kr<u32> {
        self.value(Request::Ready(name))
    }
    pub(crate) fn poll(&mut self, queries: Vec<Poll>) -> Vec<Readiness> {
        let n = queries.len();
        match self.call(Request::Poll(queries)) {
            Reply::Readiness(results) if results.len() == n => results,
            // A dropped connection is not a port teardown. The caller can
            // use the ordinary one-at-a-time checks if no snapshot arrived.
            _ => Vec::new(),
        }
    }
    /// The receiving member and message size, excluding the receive trailer.
    /// Both describe the same queue head. The message remains available.
    pub fn peek_port(&mut self, name: u32) -> Kr<Option<(u32, u32)>> {
        match self.call(Request::Peek(name)) {
            Reply::Peek(head) => Ok(head),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }
    pub(crate) fn credentials(&mut self, ids: Credentials) -> Kr<()> {
        self.value(Request::Credentials(ids)).map(drop)
    }

    pub(crate) fn audit(&mut self, request: AuditRequest) -> Result<AuditInfo, i32> {
        match self.call(Request::Audit(request)) {
            Reply::Audit(result) => result,
            _ => Err(5),
        }
    }

    pub(crate) fn audit_port(&mut self, asid: u32) -> Result<u32, i32> {
        self.value(Request::AuditPort(asid)).map_err(|e| e as i32)
    }

    pub(crate) fn present(&mut self, id: u32) -> Kr<()> {
        self.value(Request::Present(id)).map(drop)
    }
    pub(crate) fn present_cursor(&mut self, id: u32, destination: Option<[i32; 4]>) -> Kr<()> {
        self.value(Request::PresentCursor(id, destination))
            .map(drop)
    }
    pub fn last_cursor_presentation(&mut self) -> Kr<Option<crate::surface::CursorPresentation>> {
        match self.call(Request::LastCursorPresentation) {
            Reply::LastCursorPresentation(cursor) => Ok(cursor),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn self_port(&mut self, name: u32) -> Kr<u32> {
        self.value(Request::SelfPort(name))
    }
    pub(crate) fn setup_exit(&mut self, status: i32) {
        let _ = self.call(Request::SetupExit(status));
    }
    pub(crate) fn setup_started(&mut self) {
        let _ = self.call(Request::SetupStarted);
    }
    pub(crate) fn io_port(&mut self) -> Kr<u32> {
        self.value(Request::IoPort)
    }
    pub(crate) fn thread_port(&mut self, id: u64) -> Kr<u32> {
        self.value(Request::ThreadPort(id))
    }
    pub(crate) fn retire_thread(&mut self, id: u64) {
        self.code(Request::RetireThread(id));
    }
    pub fn is_semaphore(&mut self, name: u32) -> bool {
        self.value(Request::IsSemaphore(name)) == Ok(1)
    }
    pub(crate) fn port_context(&mut self, name: u32) -> Kr<u64> {
        match self.call(Request::GetContext(name)) {
            Reply::Context(v) => Ok(v),
            Reply::Value(Err(kr)) => Err(kr),
            _ => Err(5),
        }
    }
    pub(crate) fn set_context(&mut self, name: u32, context: u64) -> u32 {
        self.code(Request::SetContext(name, context))
    }
    pub(crate) fn guard_port(&mut self, name: u32, guard: u64, strict: bool) -> u32 {
        self.code(Request::Guard(name, guard, strict))
    }
    pub(crate) fn unguard_port(&mut self, name: u32, guard: u64) -> u32 {
        self.code(Request::Unguard(name, guard))
    }

    pub(crate) fn check_service(&mut self, connection: u32, service: u32) -> Kr<u32> {
        self.value(Request::CheckService(connection, service))
    }
    pub(crate) fn assert_guard(&mut self, name: u32, guard: u64) -> u32 {
        self.code(Request::AssertGuard(name, guard))
    }
    pub(crate) fn enable_donation(&mut self, name: u32) -> u32 {
        self.code(Request::EnableDonation(name))
    }
    pub fn set_qlimit(&mut self, name: u32, limit: u32) -> u32 {
        self.code(Request::Limit(name, limit))
    }
    fn call(&mut self, req: Request) -> Reply {
        match &mut self.service {
            Service::Local(k, task) => k.dispatch(*task, req),
            Service::Remote(c) => c.call(req).unwrap_or(Reply::Value(Err(0x10000003))),
        }
    }
    fn value(&mut self, req: Request) -> Kr<u32> {
        match self.call(req) {
            Reply::Value(v) => v,
            _ => Err(5),
        }
    }
    fn code(&mut self, req: Request) -> u32 {
        self.value(req).unwrap_or_else(|e| e)
    }
    pub(crate) fn clock(&mut self) -> Result<crate::commpage::HostClock, String> {
        match self.call(Request::Clock) {
            Reply::Clock((freq, start, boot)) => {
                Ok(crate::commpage::HostClock::from_epoch(freq, start, boot))
            }
            _ => Err("missing session clock".into()),
        }
    }
    pub(crate) fn boot_uuid(&mut self) -> Option<String> {
        match self.call(Request::BootUuid) {
            Reply::BootUuid(uuid) => Some(uuid),
            _ => None,
        }
    }
    /// Request one additional desktop snapshot in the session's opt-in
    /// capture directory. Multiple requests before the next swap coalesce.
    pub fn capture_next_frame(&mut self) -> Kr<()> {
        self.value(Request::CaptureNextFrame).map(|_| ())
    }
    /// In a capture-enabled session, watch a rectangle [x, y, width, height]
    /// relative to the last presented desktop. Replaces the previous watch.
    pub fn watch_frame(&mut self, rect: [u32; 4], pixels: u32) -> Kr<()> {
        self.value(Request::WatchFrame(rect, pixels)).map(drop)
    }
    /// Watch for a known image in a capture-enabled session. Supply tightly
    /// packed BGRA pixels. Reject an already matching region.
    pub fn watch_frame_match(
        &mut self,
        rect: [u32; 4],
        bgra: Vec<u8>,
        max_different: u32,
    ) -> Kr<()> {
        self.value(Request::WatchFrameMatch(rect, bgra, max_different))
            .map(drop)
    }
    /// Host QPC timestamp of the first present satisfying the armed watch.
    /// A pixel differs when any RGB channel changes by more than 32.
    pub fn frame_change(&mut self) -> Kr<Option<u64>> {
        match self.call(Request::FrameChange) {
            Reply::Serial(qpc) => Ok((qpc != 0).then_some(qpc)),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }
    /// The latest completed desktop submission, excluding cursor-only updates.
    pub fn last_presentation(&mut self) -> Kr<Option<crate::surface::Presentation>> {
        match self.call(Request::LastPresentation) {
            Reply::LastPresentation(frame) => Ok(frame),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }
    pub fn stats(&mut self) -> Kr<Stats> {
        match self.call(Request::Stats) {
            Reply::Stats(s) => Ok(s),
            _ => Err(5),
        }
    }
    pub fn allocate(&mut self, right: u32) -> Kr<u32> {
        self.value(Request::Allocate(right))
    }
    pub(crate) fn construct(
        &mut self,
        flags: u32,
        limit: u32,
        context: u64,
        service: Option<u32>,
    ) -> Kr<u32> {
        self.value(Request::Construct(flags, limit, context, service))
    }
    pub(crate) fn destruct(&mut self, name: u32, delta: i32) -> Kr<u32> {
        self.value(Request::Destruct(name, delta))
    }
    pub(crate) fn timer_create(&mut self) -> u32 {
        self.value(Request::TimerCreate).unwrap_or(0)
    }
    pub(crate) fn timer_destroy(&mut self, name: u32) -> u32 {
        self.code(Request::TimerDestroy(name))
    }
    pub(crate) fn timer_arm(&mut self, name: u32, deadline: u64, now: u64) -> u32 {
        self.code(Request::TimerArm(name, deadline, now))
    }
    pub(crate) fn timer_cancel(&mut self, name: u32) -> Kr<u64> {
        match self.call(Request::TimerCancel(name)) {
            Reply::TimerDeadline(deadline) => Ok(deadline),
            Reply::Value(Err(code)) => Err(code),
            _ => Err(5),
        }
    }
    pub fn modify(&mut self, name: u32, right: u32, delta: i32) -> u32 {
        self.code(Request::Modify(name, right, delta))
    }
    pub fn deallocate(&mut self, name: u32) -> u32 {
        self.code(Request::Deallocate(name))
    }
    pub fn destroy(&mut self, name: u32) -> u32 {
        self.code(Request::Destroy(name))
    }
    pub fn insert(&mut self, name: u32, source: u32, disposition: u32) -> u32 {
        self.code(Request::Insert(name, source, disposition))
    }
    pub fn extract(&mut self, name: u32, disposition: u32) -> Kr<(u32, u8)> {
        match self.call(Request::Extract(name, disposition)) {
            Reply::Extracted(port, kind) => Ok((port, kind)),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }
    pub(crate) fn terminate_process(&mut self, pid: u32, signal: u32) -> Result<(), i32> {
        self.value(Request::TerminateProcess(pid, signal))
            .map(drop)
            .map_err(|e| e as i32)
    }
    pub(crate) fn exit_status(&mut self, pid: u32) -> Option<u32> {
        match self.call(Request::ExitStatus(pid)) {
            Reply::ExitStatus(status) => status,
            _ => None,
        }
    }
    pub(crate) fn pending_termination(&mut self) -> Option<u32> {
        use std::sync::atomic::{AtomicU32, Ordering};
        if self.terminated.is_some() {
            return self.terminated;
        }
        if self.termination_epoch.is_none()
            && let Reply::TerminationEpoch(name) = self.call(Request::TerminationEpoch)
        {
            self.termination_epoch = SharedMapping::open(&name, 4).ok();
        }
        let changed = match &self.termination_epoch {
            Some(mapping) => {
                // SAFETY: a page-aligned, four-byte section used only for atomic access.
                let epoch = unsafe { AtomicU32::from_ptr(mapping.page_ptr(0).cast()) }
                    .load(Ordering::Acquire);
                if epoch == self.last_termination_epoch {
                    false
                } else {
                    self.last_termination_epoch = epoch;
                    true
                }
            }
            None => false,
        };
        if changed
            && let Ok(sig) = self.value(Request::PendingTermination)
            && sig != 0
        {
            self.terminated = Some(sig);
        }
        self.terminated
    }
    pub fn member(&mut self, port: u32, set: u32, trap: i32) -> u32 {
        self.code(Request::Member(port, set, trap))
    }
    pub fn port_type(&mut self, name: u32) -> Kr<u32> {
        self.value(Request::Type(name))
    }
    pub fn refs(&mut self, name: u32, right: u32) -> Kr<u32> {
        self.value(Request::Refs(name, right))
    }
    pub fn status(&mut self, name: u32) -> Kr<[u32; 10]> {
        match self.call(Request::Status(name)) {
            Reply::Status(s) => Ok(s),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }
    pub fn request_dead_name(&mut self, name: u32, notify: u32, disposition: u32) -> Kr<u32> {
        self.notify_dead_name(name, notify, disposition, true)
    }
    pub(crate) fn notify_no_senders(
        &mut self,
        name: u32,
        notify: u32,
        disposition: u32,
        sync: u32,
    ) -> Kr<u32> {
        self.value(Request::NoSenders(name, notify, disposition, sync))
    }
    pub(crate) fn notify_port_destroyed(
        &mut self,
        name: u32,
        notify: u32,
        disposition: u32,
        sync: u32,
    ) -> Kr<u32> {
        if sync != 0 {
            return Err(INVALID_VALUE);
        }
        self.value(Request::Backup(name, notify, disposition))
    }
    pub(crate) fn notify_send_possible(
        &mut self,
        name: u32,
        notify: u32,
        disposition: u32,
        immediate: bool,
    ) -> Kr<u32> {
        self.value(Request::NotifySendPossible(
            name,
            notify,
            disposition,
            immediate,
        ))
    }
    pub(crate) fn notify_dead_name(
        &mut self,
        name: u32,
        notify: u32,
        disposition: u32,
        immediate: bool,
    ) -> Kr<u32> {
        self.value(Request::Notify(name, notify, disposition, immediate))
    }
    /// Initial rendezvous for trusted workers before a guest bootstrap server exists.
    pub fn publish(&mut self, key: &str, port: u32) -> u32 {
        self.code(Request::Publish(key.into(), port))
    }
    pub fn lookup(&mut self, key: &str) -> Kr<u32> {
        self.value(Request::Lookup(key.into()))
    }
    pub fn semaphore_create(&mut self, policy: i32, value: i32) -> Kr<u32> {
        self.value(Request::CreateSemaphore(policy, value))
    }
    pub fn semaphore_destroy(&mut self, name: u32) -> u32 {
        self.code(Request::DestroySemaphore(name))
    }
    pub fn semaphore(&mut self, trap: i32, args: &[u64]) -> u32 {
        self.code(Request::Semaphore(
            trap,
            std::array::from_fn(|i| args.get(i).copied().unwrap_or(0) as u32),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mach_msg(
        &mut self,
        vm: &mut VmSpace,
        send: u64,
        send_size: u32,
        recv: u64,
        recv_size: u32,
        recv_name: u32,
        options: u64,
        timeout_ms: u32,
    ) -> u32 {
        if options & 3 == 0 {
            return 0x10000013;
        }
        let mut first_receive = None;
        if options & 1 != 0 {
            let timeout = (options & 0x10 != 0).then_some(timeout_ms);
            let receive_poll = (options & 0x112 == 0x112 && timeout_ms == 0).then_some(ReceivePoll {
                name: recv_name,
                capacity: recv_size,
                options: options as u32,
            });
            match self.send(vm, send, send_size as usize, timeout, options & 0x80 != 0, receive_poll) {
                Ok(reply) => first_receive = reply,
                Err(e) => return e,
            }
        }
        if options & 2 != 0 {
            let start = std::time::Instant::now();
            loop {
                let timeout = (options & 0x100 != 0).then(|| timeout_ms.saturating_sub(start.elapsed().as_millis().min(u32::MAX as u128) as u32));
                match first_receive.take().unwrap_or_else(|| self.call(Request::Receive(
                    recv_name,
                    recv_size,
                    timeout,
                    options as u32,
                ))) {
                    Reply::Install(ticket, name, len, range) => {
                        // The target worker owns its page tables. Service a pending
                        // VM request without consuming a guest message or repeating
                        // the send half of a combined send/receive.
                        let result = SharedMapping::open(&name, len)
                            .map_err(|_| INVALID_RIGHT)
                            .and_then(|mapping| {
                                let base = vm.find_free_range(range.size, 0, false).ok_or(3u32)?;
                                vm.map_shared_fixed(
                                    mapping.into(),
                                    base,
                                    range.size,
                                    range.offset,
                                    range.prot,
                                    range.max,
                                )
                                .map_err(|_| 4u32)
                            });
                        if self.code(Request::Mapped(ticket, result)) != 0 {
                            if let Ok(base) = result {
                                vm.unmap(base, range.size);
                            }
                            return RCV_INVALID_DATA;
                        }
                    }
                    Reply::Message(packet, trailer, needs_ack) => {
                        let result = message::copy_out(vm, recv, packet, trailer);
                        if !needs_ack {
                            return result.err().unwrap_or(0);
                        }
                        let ack = self.code(Request::FinishReceive(result.is_ok()));
                        return result.err().unwrap_or(ack);
                    }
                    Reply::TooLarge(size, member) => {
                        if recv_size >= 8
                            && !recv
                                .checked_add(4)
                                .is_some_and(|p| vm.guest_write_bytes(p, &size.to_le_bytes()))
                        {
                            return RCV_INVALID_DATA;
                        }
                        if let Some(member) = member
                            && recv_size >= 16
                            && !recv
                                .checked_add(12)
                                .is_some_and(|p| vm.guest_write_bytes(p, &member.to_le_bytes()))
                        {
                            return RCV_INVALID_DATA;
                        }
                        return 0x10004004;
                    }
                    Reply::Value(Err(e)) => return e,
                    _ => return RCV_INVALID_DATA,
                }
            }
        }
        0
    }

    fn send(
        &mut self,
        vm: &mut VmSpace,
        addr: u64,
        size: usize,
        timeout: Option<u32>,
        notify: bool,
        receive_poll: Option<ReceivePoll>,
    ) -> Kr<Option<Reply>> {
        if size < 24 {
            return Err(0x10000008);
        }
        if size > LIMIT {
            return Err(0x1000000e);
        }
        let mut packet = Packet {
            bytes: vec![0; size],
            ..Default::default()
        };
        if !vm.guest_read_bytes(addr, &mut packet.bytes) {
            return Err(0x10000002);
        }
        let mut keep_alive = Vec::new();
        let mut unmap = Vec::new();
        for offset in message::descriptors(&packet.bytes)? {
            let d = &mut packet.bytes[offset..];
            if d[11] == 0 {
                continue;
            }
            let base = u64::from_le_bytes(d[..8].try_into().unwrap());
            let len = u32::from_le_bytes(d[12..16].try_into().unwrap()) as usize;
            if d[11] == 2 {
                let mut bytes = vec![0; len * 4];
                if len != 0 && !vm.guest_read_bytes(base, &mut bytes) {
                    return Err(SEND_INVALID_MEMORY);
                }
                packet
                    .ports
                    .extend(bytes.chunks_exact(4).map(|b| message::word(b, 0)));
                if len != 0 && d[8] != 0 {
                    unmap.push((base, bytes.len() as u64));
                }
            } else if len != 0 {
                // MACH_MSG_VIRTUAL_COPY allows copy-on-write, never a live
                // alias. Snapshot eagerly, even for page-aligned buffers
                // already backed by a shared memory entry.
                let mapping =
                    Arc::new(SharedMapping::create(len).map_err(|_| SEND_INVALID_MEMORY)?);
                vm.export_shared(base, len, mapping.clone(), false)
                    .map_err(|_| SEND_INVALID_MEMORY)?;
                packet.mappings.push(mapping.name().to_owned());
                keep_alive.push(mapping);
                if d[8] != 0 {
                    unmap.push((base, len as u64))
                }
            }
            d[..8].fill(0);
        }
        // Combine the two nonblocking calls when there is no local work
        // between them. A guest deallocate or OOL lease retains the old path.
        if let Some(poll) = receive_poll
            && unmap.is_empty()
            && keep_alive.is_empty()
        {
            return match self.call(Request::Exchange(packet, notify, poll)) {
                Reply::Exchanged(reply) => Ok(Some(*reply)),
                Reply::Value(Err(e)) => Err(e),
                _ => Err(SEND_INVALID_MEMORY),
            };
        }
        self.value(Request::Send(packet, timeout, notify))?;
        for (base, len) in unmap {
            vm.unmap(base, len)
        }
        Ok(None)
    }
}

#[cfg(test)]
mod spawn_tests {
    use super::*;

    #[test]
    fn no_senders_waits_for_the_last_staged_or_inherited_reference() {
        for inherit in [false, true] {
            let kernel = Arc::new(Kernel::default());
            let mut parent = Client::local(kernel.clone());
            let mut child = Client::local(kernel);
            let port = parent.allocate(1).unwrap();
            let notify = parent.allocate(1).unwrap();
            assert_eq!(parent.insert(port, port, 20), 0);
            assert_eq!(parent.notify_no_senders(port, notify, 21, 1), Ok(0));
            assert_eq!(parent.register_ports([port, port, 0]), 0);
            let ticket = [7; 16];
            parent
                .stage_ports(Some(ticket), PortActions::default())
                .unwrap();
            assert_eq!(parent.deallocate(port), 0);
            assert_eq!(parent.register_ports([0; 3]), 0);
            assert_eq!(parent.ready_port(notify), Ok(0));
            if inherit {
                child.inherit_ports(ticket).unwrap();
                assert_eq!(parent.ready_port(notify), Ok(0));
                assert_eq!(child.register_ports([0; 3]), 0);
            } else {
                parent.cancel_ports();
            }
            assert_eq!(parent.ready_port(notify), Ok(notify));
            assert_eq!(parent.status(notify).unwrap()[4], 1);
        }
    }

    #[test]
    fn audit_membership_follows_spawn_and_outlives_parent() {
        let kernel = Arc::new(Kernel::default());
        let mut parent = Client::local(kernel.clone());
        let mut child = Client::local(kernel.clone());
        let mut observer = Client::local(kernel);
        let info = parent
            .audit(AuditRequest::Set(AuditInfo {
                asid: 0,
                auid: 501,
                mask: [12, 34],
                ..Default::default()
            }))
            .unwrap();
        let ticket = [0x52; 16];
        parent
            .stage_ports(Some(ticket), PortActions::default())
            .unwrap();
        child.inherit_ports(ticket).unwrap();
        parent.audit(AuditRequest::SetFlags(0x10)).unwrap();
        drop(parent);
        let current = child.audit(AuditRequest::Current).unwrap();
        assert_eq!(
            (current.asid, current.auid, current.mask, current.flags),
            (info.asid, 501, [12, 34], 0x10)
        );
        let shared = observer.audit(AuditRequest::Session(info.asid)).unwrap();
        assert_eq!((shared.flags, shared.mask), (0x10, [0; 2]));
        drop(child);
        assert!(matches!(
            observer.audit(AuditRequest::Session(info.asid)),
            Err(22)
        ));
    }

    #[test]
    fn staged_rights_are_single_use_and_survive_parent_reregistration() {
        let kernel = Arc::new(Kernel::default());
        let mut init = Client::local(kernel.clone());
        init.claim_init().unwrap();
        let port = init.allocate(1).unwrap();
        assert_eq!(init.insert(port, port, 20), 0);
        assert_eq!(init.register_ports([port, 0, 0]), 0);
        init.set_bootstrap(port).unwrap();
        let mut child = Client::local(kernel.clone());
        let mut other = Client::local(kernel.clone());
        let ticket = [0x12; 16];
        init.stage_ports(Some(ticket), PortActions::default())
            .unwrap();
        init.set_bootstrap(0).unwrap();
        assert_eq!(init.register_ports([0; 3]), 0);
        assert!(other.inherit_ports([0; 16]).is_err());
        assert_eq!(child.inherit_ports(ticket), Ok(1));
        assert!(other.inherit_ports(ticket).is_err());
        assert_eq!(other.registered_port(0), Ok(0));
        let inherited = child.registered_port(0).unwrap();
        assert_ne!(inherited, 0);
        assert_eq!(child.bootstrap(), Ok(inherited));
        assert_eq!(child.refs(inherited, 0), Ok(2));
        assert_eq!(init.destroy(port), 0);
        assert_eq!(child.refs(inherited, 4), Ok(2));
        assert_eq!(child.registered_port(0), Ok(u32::MAX));
        init.stage_ports(Some(ticket), PortActions::default())
            .unwrap();
        init.cancel_ports();
        assert!(other.inherit_ports(ticket).is_err());
    }
}
