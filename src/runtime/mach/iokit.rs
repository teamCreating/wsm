//! Darwin IOKit MIG (XNU osfmk/device/device.defs, LP64).
use super::*;
mod codec;
mod methods;
mod registry;
mod rgfx;
mod surface_ops;
use codec::Reader;

const BAD: u32 = 0xe00002c2;
const UNSUPPORTED: u32 = 0xe00002c7;
const NOT_FOUND: u32 = 0xe00002c0;
const NODES: &[&str] = &[
    "Root",
    "IOHIDPointing",
    "IOHIDKeyboard",
    "IOSurfaceRoot",
    "IOMobileFramebufferShim",
    "IOHIDSystem",
    "IOPlatformExpertDevice",
    "RgfxAccelerator",
    "arm-io",
    "disp0",
    "chosen",
    "IOPMrootDomain",
    "IOTimeSyncDaemonService",
    "IOTimeSyncClockManager",
    "IOTimeSyncgPTPManager",
    "IOTimeSyncLocalClock",
    "AppleDiskImagesController",
    "AppleDiskImageDevice",
    "IOMedia",
    "AppleAPFSContainerScheme",
    "AppleAPFSMedia",
    "AppleAPFSContainer",
    "AppleAPFSVolume",
    "IOResources",
    "AppleKeyStore",
    "IOEthernetController",
    "IOEthernetInterface",
    "AppleAPFSVolume",
    "IOBlockStorageDevice",
    "AppleAPFSContainer",
];
const POWER_ROOT: usize = 11;
const TIME_SYNC: usize = 12;
const CLOCK_MANAGER: usize = 13;
const GPTP_MANAGER: usize = 14;
const LOCAL_CLOCK: usize = 15;
const POWER_PATH: &str = "IOPower:/IOPowerConnection/IOPMrootDomain";
const DISK_IMAGES: usize = 16;
const DISK_DEVICE: usize = 17;
const DISK_MEDIA: usize = 18;
const APFS_SCHEME: usize = 19;
const APFS_MEDIA: usize = 20;
const APFS_CONTAINER: usize = 21;
const APFS_VOLUME: usize = 22;
const IO_RESOURCES: usize = 23;
const KEY_STORE: usize = 24;
const KEY_STORE_PATH: &str = "IOService:/IOResources/AppleKeyStore";
const ETHERNET: usize = 25;
const EN0: usize = 26;
const EN0_PATH: &str = "IOService:/IOEthernetController/IOEthernetInterface";
const DATA_VOLUME: usize = 27;
const DATA_DEVICE: usize = 28;
const DATA_CONTAINER: usize = 29;
const CONTAINER_PATH: &str = "IOService:/IOBlockStorageDevice/AppleAPFSContainer";
const DATA_PATH: &str = "IOService:/IOBlockStorageDevice/AppleAPFSContainer/AppleAPFSVolume";

// Like the platform UUID, this identifies the installation across guest
// processes and boots. It is public metadata and never a login credential.
fn data_volume_uuid(data: &std::path::Path) -> [u8; 16] {
    DarwinProcess::installation_uuid(b"WSM Data volume UUID\0", data)
}

const SERVICES: [usize; 20] = [
    1,
    2,
    3,
    4,
    5,
    6,
    7,
    POWER_ROOT,
    TIME_SYNC,
    CLOCK_MANAGER,
    GPTP_MANAGER,
    LOCAL_CLOCK,
    DISK_IMAGES,
    IO_RESOURCES,
    KEY_STORE,
    ETHERNET,
    EN0,
    DATA_DEVICE,
    DATA_CONTAINER,
    DATA_VOLUME,
];

fn nested_path(node: usize) -> Option<&'static str> {
    match node {
        KEY_STORE => Some(KEY_STORE_PATH),
        EN0 => Some(EN0_PATH),
        DATA_CONTAINER => Some(CONTAINER_PATH),
        DATA_VOLUME => Some(DATA_PATH),
        _ => None,
    }
}

#[derive(Clone)]
enum Object {
    Main,
    Entry(usize),
    Iterator(Vec<usize>, usize),
    Matching(Vec<usize>, usize, Vec<crate::ipc::disk::Match>),
    Connection(usize, u32),
    // Static services do not detach. Keep registrations until the caller
    // drops the notification right, without issuing synthetic events.
    Interest(Interest),
}

#[derive(Clone)]
struct Interest {
    service: usize,
    wake_port: u32,
    kind: String,
    reference: Vec<u64>,
}

impl Interest {
    fn parse(service: usize, b: &[u8]) -> Result<Self, u32> {
        // One MACH_MSG_TYPE_MAKE_SEND wake port, then NDR and a packed
        // io_name_t followed by up to eight io_user_reference_t values.
        if service == 0 || b.len() < 48 || word(b, 24) != 1 || b[38] != 20 || b[39] != 0 {
            return Err(BAD);
        }
        let mut args = Reader(&b[48..]);
        let kind = args.string()?;
        let count = args.u32()?;
        if kind.is_empty()
            || kind.len() >= 128
            || kind.contains('\0')
            || count > 8
            || args.0.len() != count as usize * 8
        {
            return Err(BAD);
        }
        Ok(Self {
            service,
            wake_port: word(b, 28),
            kind: kind.to_owned(),
            reference: (0..count).map(|_| args.u64()).collect::<Result<_, _>>()?,
        })
    }
}

pub(in crate::runtime) struct IoKit {
    pub(in crate::runtime) enabled: bool,
    surfaces: BTreeMap<u32, Local>,
    accelerator: rgfx::Accelerator,
    queues: BTreeMap<u32, (u64, u64)>,
    disk_queues: BTreeMap<(u32, u32), (u32, Option<u64>)>,
    next_swap: u32,
    panel_on: bool,
    pending_swaps: BTreeMap<u32, methods::PendingSwap>,
    completed_swaps: BTreeMap<u32, std::collections::VecDeque<u32>>,

    objects: BTreeMap<u32, Object>,
    clock_clients: BTreeMap<u32, std::collections::BTreeSet<u32>>,
}

impl Default for IoKit {
    fn default() -> Self {
        Self {
            enabled: crate::system_services_enabled(),
            surfaces: Default::default(),
            accelerator: Default::default(),
            queues: Default::default(),
            disk_queues: Default::default(),
            next_swap: 0,
            panel_on: true,
            pending_swaps: Default::default(),
            completed_swaps: Default::default(),
            objects: Default::default(),
            clock_clients: Default::default(),
        }
    }
}
struct Local {
    base: u64,
    state: u64,
    refs: u32,
    size: u64,
}

impl IoKit {
    pub(in crate::runtime) fn gpu_wait_pending(&mut self, connection: u32, last: u64) -> bool {
        self.accelerator.wait_pending(connection, last)
    }

    pub(super) fn contains(&self, port: u32) -> bool {
        self.objects.contains_key(&port)
    }
}
fn cstring(s: &str) -> Reply {
    let mut bytes = Vec::from(0u32.to_le_bytes());
    bytes.extend_from_slice(&(s.len() as u32 + 1).to_le_bytes());
    bytes.extend_from_slice(s.as_bytes());
    bytes.resize((bytes.len() + 1).next_multiple_of(4), 0);
    Reply::Data(bytes)
}
fn string_arg(b: &[u8]) -> Result<&str, u32> {
    if b.len() < 40 || word(b, 32) != 0 {
        return Err(BAD);
    }
    let len = word(b, 36) as usize;
    let data = b
        .get(40..40 + len)
        .and_then(|s| s.strip_suffix(&[0]))
        .ok_or(BAD)?;
    std::str::from_utf8(data).map_err(|_| BAD)
}

impl DarwinProcess {
    pub(in crate::runtime) fn reset_iokit(&mut self) {
        let mut previous = std::mem::take(&mut self.iokit);
        previous.accelerator.release_writers(&mut self.ipc);
        for (id, local) in previous.surfaces {
            for _ in 0..local.refs {
                let _ = self.ipc.release_surface(id);
            }
        }
        for name in previous.objects.keys() {
            self.ipc.deallocate(*name);
        }
    }

    fn io_object(&mut self, obj: Object) -> Result<u32, u32> {
        // A second lookup of a live registry entry grants another user
        // reference to the same name. IOObjectIsEqualTo compares port names.
        if let Object::Entry(index) = &obj {
            for (&port, entry) in &self.iokit.objects {
                if matches!(entry, Object::Entry(other) if other == index)
                    && self.ipc.modify(port, 0, 1) == 0
                {
                    return Ok(port);
                }
            }
        }
        if self.iokit.objects.len() >= 64 {
            // A registry walk can create hundreds of temporary objects.
            // Check the caller's rights in bounded snapshots, without an
            // individual session round trip for every previously seen name.
            use crate::ipc::{MAX_POLL, Poll, Readiness};
            let names: Vec<_> = self.iokit.objects.keys().copied().collect();
            for batch in names.chunks(MAX_POLL) {
                let rights = self
                    .ipc
                    .poll(batch.iter().copied().map(Poll::SendRight).collect());
                for (&name, right) in batch.iter().zip(rights) {
                    if right == Readiness::SendRight(false) {
                        self.iokit.objects.remove(&name);
                    }
                }
            }
        }
        if self.iokit.objects.len() >= 4096 {
            return Err(6);
        }
        let name = self.ipc.io_port()?;
        if self.trace_syscalls
            && let Object::Interest(interest) = &obj
        {
            eprintln!(
                "[wsm] IOInterest port={name:x} service={} wake_port={:x} kind={} refs={:x?}",
                NODES[interest.service], interest.wake_port, interest.kind, interest.reference
            );
        }
        self.iokit.objects.insert(name, obj);
        Ok(name)
    }
    pub(super) fn io_main(&mut self) -> Result<Reply, u32> {
        Ok(Reply::Port(self.io_object(Object::Main)?, 17))
    }
    pub(super) fn io_call(&mut self, b: &[u8], id: u32) -> Result<Reply, u32> {
        use Object::*;
        use Reply::{Address, Code, Port, Value};
        let name = word(b, 8);
        if self.trace_syscalls {
            eprintln!("[wsm] iokit pid={} id={id} port={name:x}", self.ipc.pid())
        }
        let nodes = |recursive: bool| {
            SERVICES
                .into_iter()
                .filter(|&i| registry::available(i) && (recursive || nested_path(i).is_none()))
                .collect()
        };
        let mut args = Reader(b.get(32..).unwrap_or_default());
        let obj = self.iokit.objects.get_mut(&name).ok_or(BAD)?;
        match (id, obj) {
            (2877, Main) => Ok(Address(0x13480000)),
            (2844 | 2882, Entry(i)) if *i != 0 => {
                let data = if id == 2844 {
                    args.string()?.as_bytes()
                } else {
                    args.blob()?
                };
                let query = codec::dictionary(data)?;
                let mode = self.ipc.display_mode()?;
                let container = std::cell::LazyCell::new(|| self.ipc.disk_container());
                let result = registry::accepts_with_container(
                    *i,
                    &query,
                    &|| container.clone(),
                    mode,
                    &self.vfs.data_dir,
                );
                Ok(Value(result as u32))
            }
            (2869, Entry(i)) => {
                let interest = self::Interest::parse(*i, b)?;
                if self.ipc.refs(interest.wake_port, 1)? == 0 {
                    return Err(BAD);
                }
                Ok(Port(self.io_object(Interest(interest))?, 17))
            }
            (2800, Interest(_)) => Ok(cstring("IOServiceUserNotification")),
            (2830, Interest(_)) => Ok(Value(self.ipc.refs(name, 0)?)),
            (2873 | 2804 | 2880 | 2881 | 2883 | 2884 | 2849 | 2868, Main) => {
                let notification = if matches!(id, 2883 | 2884 | 2849 | 2868) {
                    args = Reader(b.get(48..).ok_or(BAD)?);
                    Some(args.string()?)
                } else {
                    None
                };
                let query = if matches!(id, 2873 | 2804 | 2849 | 2868) {
                    args.string()?.as_bytes()
                } else {
                    args.blob()?
                };
                let query = codec::dictionary(query)?;
                let mode = self.ipc.display_mode()?;
                let mut items = match notification {
                    None
                    | Some(
                        "IOServiceFirstPublish"
                        | "IOServicePublish"
                        | "IOServiceFirstMatch"
                        | "IOServiceMatched",
                    ) => registry::matching_services(&query, mode, &self.vfs.data_dir),
                    // A termination iterator must not report all live devices as removed.
                    Some("IOServiceTerminate") => Vec::new(),
                    Some(_) => return Err(BAD),
                };
                let mut pending = Vec::new();
                if notification != Some("IOServiceTerminate") {
                    let mut current = None;
                    let candidates = {
                        let container = std::cell::LazyCell::new(|| self.ipc.disk_container());
                        (DISK_DEVICE..=APFS_VOLUME)
                            .filter(|&idx| {
                                registry::accepts_with_container(
                                    idx,
                                    &query,
                                    &|| container.clone(),
                                    mode,
                                    &self.vfs.data_dir,
                                )
                            })
                            .collect::<Vec<_>>()
                    };
                    for idx in candidates {
                        let stage = (idx - DISK_IMAGES) as u32;
                        if *current.get_or_insert_with(|| self.ipc.disk_stage()) >= stage {
                            items.push(idx);
                        } else if let Some(kind) = notification {
                            let mut refs = Reader(args.0);
                            let count = refs.u32()?;
                            if count > 8 || word(b, 24) != 1 || b[38] != 20 || b[39] != 0 {
                                return Err(BAD);
                            }
                            let wide = matches!(id, 2884 | 2868);
                            let reference = (0..count)
                                .map(|_| {
                                    if wide {
                                        refs.u64()
                                    } else {
                                        refs.u32().map(u64::from)
                                    }
                                })
                                .collect::<Result<_, _>>()?;
                            pending.push(crate::ipc::disk::Match {
                                stage,
                                wake: word(b, 28),
                                publish: kind.ends_with("Publish"),
                                reference,
                            });
                        }
                    }
                }
                if self.trace_exec {
                    eprintln!(
                        "[wsm] IOServiceMatch pid={} class={:?} entries={items:?} notification={notification:?}",
                        self.ipc.pid(),
                        query.get("IOProviderClass")
                    )
                }
                if matches!(id, 2873 | 2880) {
                    let port = match items.first() {
                        Some(i) => self.io_object(Entry(*i))?,
                        None => 0,
                    };
                    Ok(Port(port, 17))
                } else if !pending.is_empty() {
                    pending.reverse();
                    Ok(Port(self.io_object(Matching(items, 0, pending))?, 17))
                } else {
                    Ok(Port(self.io_object(Iterator(items, 0))?, 17))
                }
            }
            (2811 | 2878 | 2888 | 2805 | 2879 | 2889 | 2855, Entry(i)) => {
                let key = match id {
                    2811 | 2878 | 2888 => None,
                    2805 => Some(args.string()?),
                    _ => {
                        args.string()?;
                        let key = args.string()?;
                        args.u32()?;
                        Some(key)
                    }
                };
                if self.trace_exec && *i == 4 {
                    eprintln!("[wsm] framebuffer property {key:?}");
                }
                let container = if matches!(*i, DISK_MEDIA..=APFS_VOLUME) {
                    self.ipc.disk_container()
                } else {
                    None
                };
                let data = registry::entry_properties(
                    *i,
                    key,
                    !matches!(id, 2811 | 2805 | 2855),
                    container.as_ref(),
                    self.ipc.display_mode()?,
                    &self.vfs.data_dir,
                )?;
                let size = data.len() as u64;
                let buffered = matches!(id, 2888 | 2889);
                if buffered {
                    let (addr, len) = (args.u64()?, args.u64()?);
                    if addr != 0 && len >= size {
                        if !self.vm.guest_write_bytes(addr, &data) {
                            return Err(BAD);
                        }
                        return Ok(Reply::Properties(0, 0, Some(size)));
                    }
                }
                let addr = self.vm.map_anon(0, size, 3, false).map_err(|_| BAD)?;
                if !self.vm.guest_write_bytes(addr, &data) {
                    self.vm.unmap(addr, size);
                    return Err(BAD);
                }
                Ok(Reply::Properties(addr, size as u32, buffered.then_some(0)))
            }
            (2827, Main) => Ok(Port(self.io_object(Entry(0))?, 17)),
            (2809, Main) => {
                let path = string_arg(b)?;
                if self.trace_exec {
                    eprintln!("[wsm] registry path {path}");
                }
                if let Some(path) = path.strip_prefix("IODeviceTree:") {
                    let idx = match path.trim_end_matches('/') {
                        "" => 0,
                        "/arm-io" => 8,
                        "/arm-io/disp0" => 9,
                        "/chosen" => 10,
                        _ => return Err(NOT_FOUND),
                    };
                    return Ok(Port(self.io_object(Entry(idx))?, 17));
                }
                if path.starts_with("IOPower:") {
                    let idx = match path.trim_end_matches('/') {
                        "IOPower:" => 0,
                        POWER_PATH => POWER_ROOT,
                        _ => return Err(NOT_FOUND),
                    };
                    return Ok(Port(self.io_object(Entry(idx))?, 17));
                }
                for node in DISK_DEVICE..=APFS_VOLUME {
                    if path == disk_path(node)
                        && self.ipc.disk_stage() >= (node - DISK_IMAGES) as u32
                    {
                        return Ok(Port(self.io_object(Entry(node))?, 17));
                    }
                }
                let class = path.rsplit(['/', ':']).next().unwrap_or_default();
                let idx = if class.is_empty() {
                    0
                } else {
                    SERVICES
                        .into_iter()
                        .find(|&i| registry::conforms(i, class) && nested_path(i).is_none_or(|s| path == s))
                        .ok_or(NOT_FOUND)?
                };
                Ok(Port(self.io_object(Entry(idx))?, 17))
            }
            (2806, Main) => {
                let items = match string_arg(b)? {
                    "IODeviceTree" => vec![8, 9, 10],
                    "IOPower" => vec![POWER_ROOT],
                    _ => nodes(true),
                };
                Ok(Port(self.io_object(Iterator(items, 0))?, 17))
            }
            (2802, Matching(items, i, pending)) => {
                if *i == items.len()
                    && let Some(reg) = pending.last()
                {
                    let ready = self.ipc.arm_disk_match(name, reg)?;
                    if ready {
                        items.push(DISK_IMAGES + reg.stage as usize);
                        pending.pop();
                    }
                }
                let Some(&idx) = items.get(*i) else {
                    return Ok(Port(0, 17));
                };
                *i += 1;
                Ok(Port(self.io_object(Entry(idx))?, 17))
            }
            (2802, Iterator(items, i)) => {
                let Some(&idx) = items.get(*i) else {
                    return Ok(Port(0, 17));
                };
                *i += 1;
                Ok(Port(self.io_object(Entry(idx))?, 17))
            }
            (2803, Iterator(_, i) | Matching(_, i, _)) => {
                *i = 0;
                Ok(Code(0))
            }
            (2834, Iterator(..) | Matching(..)) => Ok(Value(1)),
            (2800, Matching(..)) => Ok(cstring("IOServiceUserNotification")),
            (2830, Matching(..)) => Ok(Value(self.ipc.refs(name, 0)?)),
            (2813 | 2814 | 2833, Entry(idx)) => {
                let plane = args.string()?;
                let options = if id == 2833 { args.u32()? } else { 0 };
                let id = if options & 2 != 0 { 2814 } else { id };
                let items = if plane == "IOPower" {
                    match (id, *idx) {
                        (2814, POWER_ROOT) => vec![0],
                        (2813 | 2833, 0) => vec![POWER_ROOT],
                        _ => vec![],
                    }
                } else if plane == "IODeviceTree" {
                    match (id, *idx) {
                        (2814, 8 | 10) => vec![0],
                        (2814, 9) => vec![8],
                        (2813 | 2833, 0) => vec![8, 10],
                        (2813 | 2833, 8) => vec![9],
                        _ => vec![],
                    }
                } else if plane == "IOService" && matches!(*idx, DISK_IMAGES..=APFS_VOLUME) {
                    let stage = self.ipc.disk_stage();
                    registry::disk_relatives(*idx, stage, id == 2814, options & 1 != 0)
                } else {
                    match (id, *idx) {
                        (_, 8..=10) => vec![],
                        (2814, KEY_STORE) if options & 1 != 0 => vec![IO_RESOURCES, 0],
                        (2814, KEY_STORE) => vec![IO_RESOURCES],
                        (2813 | 2833, IO_RESOURCES) => vec![KEY_STORE],
                        (2814, EN0) if options & 1 != 0 => vec![ETHERNET, 0],
                        (2814, EN0) => vec![ETHERNET],
                        (2813 | 2833, ETHERNET) => vec![EN0],
                        (2814, DATA_VOLUME) if options & 1 != 0 => vec![DATA_CONTAINER, DATA_DEVICE, 0],
                        (2814, DATA_VOLUME) => vec![DATA_CONTAINER],
                        (2814, DATA_CONTAINER) if options & 1 != 0 => vec![DATA_DEVICE, 0],
                        (2814, DATA_CONTAINER) => vec![DATA_DEVICE],
                        (2833, DATA_DEVICE) if options & 1 != 0 => vec![DATA_CONTAINER, DATA_VOLUME],
                        (2813 | 2833, DATA_DEVICE) => vec![DATA_CONTAINER],
                        (2813 | 2833, DATA_CONTAINER) => vec![DATA_VOLUME],
                        (2814, 1..) => vec![0],
                        (2813 | 2833, 0) => nodes(options & 1 != 0),
                        _ => vec![],
                    }
                };
                Ok(Port(self.io_object(Iterator(items, 0))?, 17))
            }
            (2810 | 2843, Entry(APFS_VOLUME)) => {
                let volume = self
                    .ipc
                    .disk_container()
                    .and_then(|c| c.volume)
                    .ok_or(NOT_FOUND)?;
                Ok(cstring(&volume.name))
            }
            (2810 | 2843, Entry(DATA_VOLUME)) => Ok(cstring("Data")),
            (2800 | 2810 | 2843, Entry(i)) => {
                Ok(cstring(if id == 2800 && matches!(*i, 0 | 8..=10) {
                    "IORegistryEntry"
                } else {
                    registry::node_name(*i)
                }))
            }
            (2801, Entry(i)) => {
                let class = string_arg(b)?;
                Ok(Value((registry::conforms(*i, class)) as u32))
            }
            (2829, Entry(i)) => Ok(Value(match string_arg(b)? {
                "IOService" => *i == 0 || registry::conforms(*i, "IOService"),
                "IOPower" => matches!(*i, 0 | POWER_ROOT),
                "IODeviceTree" => matches!(*i, 0 | 8..=10),
                _ => false,
            } as u32)),
            (2830, Entry(_)) => Ok(Value(self.ipc.refs(name, 0)?)),
            (2831, Entry(_)) => Ok(Value(0)),
            (2856, Entry(_)) => {
                let mut state = vec![0; 20];
                state[0] = 6; // kIOServiceRegistered | kIOServiceMatched
                Ok(Reply::Data(state))
            }
            (2832 | 2890, Entry(_)) => Ok(Code(0)),
            (2871, Entry(i)) => Ok(Address(0x1_0000_0000 + *i as u64)),
            (2826, Entry(8)) => Ok(cstring("IODeviceTree:/arm-io")),
            (2826, Entry(9)) => Ok(cstring("IODeviceTree:/arm-io/disp0")),
            (2826, Entry(10)) => Ok(cstring("IODeviceTree:/chosen")),
            (2826, Entry(POWER_ROOT)) if string_arg(b)? == "IOPower" => Ok(cstring(POWER_PATH)),
            (2826, Entry(i)) if nested_path(*i).is_some() => {
                if string_arg(b)? != "IOService" { return Err(NOT_FOUND); }
                Ok(cstring(nested_path(*i).unwrap()))
            }
            (2826, Entry(i)) if matches!(*i, DISK_DEVICE..=APFS_VOLUME) => {
                if string_arg(b)? != "IOService" {
                    return Err(NOT_FOUND);
                }
                Ok(cstring(disk_path(*i)))
            }
            (2826, Entry(i)) => Ok(cstring(&format!("IOService:/{}", NODES[*i]))),
            (2862, Entry(i))
                if b.len() >= 80
                    && word(b, 24) == 2
                    && word(b, 28) == MACH_PORT_TASK_SELF
                    && b[39] == 0
                    && b[51] == 1
                    && word(b, 52) == 0 =>
            {
                let i = *i;
                if self.trace_exec {
                    eprintln!(
                        "[wsm] io_service_open pid={} class={} type={}",
                        self.ipc.pid(),
                        NODES[i],
                        word(b, 64)
                    )
                }
                if !matches!(i, 1..=5 | 7)
                    && !(matches!(i, POWER_ROOT | DISK_IMAGES | DISK_DEVICE | APFS_CONTAINER | DATA_CONTAINER | KEY_STORE)
                        && word(b, 64) == 0)
                    && !(i == TIME_SYNC && word(b, 64) == 42)
                {
                    return Err(UNSUPPORTED);
                }
                Ok(Reply::Open(self.io_object(Connection(i, word(b, 64)))?))
            }
            // io_connect_method_var_output, no scalar or in-band output.
            (2872, Connection(APFS_CONTAINER, 0)) => {
                if args.u32()? != 8
                    || args.u32()? != 0
                    || !args.blob()?.is_empty()
                    || args.u64()? != 0
                    || args.u64()? != 0
                    || args.u32()? != 0
                    || args.u32()? != 0
                {
                    return Err(UNSUPPORTED);
                }
                let info = self.ipc.apfs_space().ok_or(NOT_FOUND)?;
                let used = info.used;
                let volume = if info.has_volume {
                    "<key>disk4s1</key><dict><key>used</key><integer size=\"64\">0</integer><key>reserve</key><integer size=\"64\">0</integer><key>quota</key><integer size=\"64\">0</integer></dict>"
                } else {
                    ""
                };
                // APFSExtendedSpaceInfo uses IOCFUnserialize on this buffer.
                let xml = format!(
                    "<dict><key>disk4</key><dict>\
                     <key>size</key><integer size=\"64\">{}</integer>\
                     <key>used</key><integer size=\"64\">{used}</integer>\
                     <key>reserve</key><integer size=\"64\">0</integer>\
                     <key>Max volume count</key><integer size=\"32\">{}</integer>\
                     </dict>{volume}</dict>\0",
                    crate::ipc::disk::CAPACITY,
                    info.max_volumes
                );
                let len = xml.len() as u64;
                let addr = self.vm.map_anon(0, len, 3, false).map_err(|_| BAD)?;
                if !self.vm.guest_write_bytes(addr, xml.as_bytes()) {
                    self.vm.unmap(addr, len);
                    return Err(BAD);
                }
                Ok(Reply::Properties(addr, len as u32, Some(0)))
            }
            (2865, Connection(node, kind)) => {
                let (node, kind) = (*node, *kind);
                let result = self.io_method(name, node, kind, args);
                if self.trace_exec
                    && node == 4
                    && let Err(code) = &result
                {
                    eprintln!("[wsm] framebuffer method failed {code:#x}");
                }
                result
            }
            (2818 | 2867, Connection(DISK_DEVICE, 0))
                if b.len() >= 56 && word(b, 24) == 1 && b[38] == 20 && b[39] == 0 =>
            {
                let (wake, index) = (word(b, 28), word(b, 48));
                if index > 2 || self.ipc.refs(wake, 1)? == 0 {
                    return Err(BAD);
                }
                self.iokit.disk_queues.entry((name, index)).or_default().0 = wake;
                Ok(Code(0))
            }
            (2863, Connection(DISK_DEVICE, 0))
                if b.len() >= 72 && word(b, 28) == MACH_PORT_TASK_SELF =>
            {
                let index = word(b, 48);
                let (_, mapping) = self.iokit.disk_queues.get_mut(&(name, index)).ok_or(BAD)?;
                let size = 0x4000u64;
                let addr = if let Some(addr) = *mapping {
                    addr
                } else {
                    let addr = self.vm.map_anon(0, size, 3, false).map_err(|_| BAD)?;
                    self.vm.write_u32(addr, size as u32 - 12);
                    *mapping = Some(addr);
                    addr
                };
                Ok(Reply::Data(
                    [addr.to_le_bytes(), size.to_le_bytes()].concat(),
                ))
            }
            (2863, Connection(i, _))
                if matches!(*i, 1 | 2 | 5)
                    && b.len() >= 72
                    && word(b, 28) == MACH_PORT_TASK_SELF =>
            {
                let (addr, len) = if let Some(&v) = self.iokit.queues.get(&name) {
                    v
                } else {
                    let view = if *i == 5 {
                        self.ipc.hid_globals(name, None)?
                    } else {
                        self.ipc.hid_map(name, *i == 2)?
                    };
                    let len = view.len() as u64;
                    let addr = self.vm.import_shared(view).map_err(|_| BAD)?;
                    self.iokit.queues.insert(name, (addr, len));
                    (addr, len)
                };
                Ok(Reply::Data(
                    [addr.to_le_bytes(), len.to_le_bytes()].concat(),
                ))
            }
            (2818 | 2867, Connection(i, _))
                if matches!(*i, 1 | 2) && b.len() >= 52 && word(b, 24) == 1 && b[39] == 0 =>
            {
                self.ipc.hid_notify(name, word(b, 28), *i == 2)?;
                Ok(Code(0))
            }
            (2818 | 2867, Connection(5, 0))
                if b.len() >= 52 && word(b, 24) == 1 && b[38] == 20 && b[39] == 0 =>
            {
                // Modern IOHIDUserClient validates kIOHIDEventNotification
                // and releases the make-send right. Only the per-device
                // queues wake consumers, so each event is delivered once.
                if word(b, 48) != 0 {
                    return Err(UNSUPPORTED);
                }
                let wake = word(b, 28);
                if wake != 0 && self.ipc.refs(wake, 1)? == 0 {
                    return Err(BAD);
                }
                Ok(Code(0))
            }
            (2864 | 2816, Connection(node, _)) => {
                if *node == DISK_DEVICE {
                    if id == 2864 && b.len() < 60 {
                        return Err(BAD);
                    }
                    self.iokit
                        .disk_queues
                        .retain(|&(port, index), (_, mapping)| {
                            if port != name || (id == 2864 && word(b, 48) != index) {
                                return true;
                            }
                            if let Some(addr) = mapping.take() {
                                self.vm.unmap(addr, 0x4000);
                            }
                            id != 2816
                        });
                }
                if let Some((addr, len)) = self.iokit.queues.remove(&name) {
                    self.vm.unmap(addr, len);
                }
                if id == 2816 {
                    self.iokit.clock_clients.remove(&name);
                    self.iokit
                        .accelerator
                        .close(&mut self.vm, &mut self.ipc, name);
                    self.iokit.pending_swaps.remove(&name);
                    self.iokit.completed_swaps.remove(&name);
                    self.iokit.objects.remove(&name);
                    self.ipc.deallocate(name);
                }
                Ok(Code(0))
            }
            (2817, Connection(i, _)) => {
                let i = *i;
                Ok(Port(self.io_object(Entry(i))?, 17))
            }
            _ => Err(UNSUPPORTED),
        }
    }
}

fn disk_path(node: usize) -> &'static str {
    match node {
        DISK_DEVICE => "IOService:/AppleDiskImagesController/AppleDiskImageDevice@3",
        DISK_MEDIA => "IOService:/AppleDiskImagesController/AppleDiskImageDevice@3/IOMedia",
        APFS_SCHEME => {
            "IOService:/AppleDiskImagesController/AppleDiskImageDevice@3/IOMedia/AppleAPFSContainerScheme"
        }
        APFS_MEDIA => {
            "IOService:/AppleDiskImagesController/AppleDiskImageDevice@3/IOMedia/AppleAPFSContainerScheme/AppleAPFSMedia"
        }
        APFS_CONTAINER => {
            "IOService:/AppleDiskImagesController/AppleDiskImageDevice@3/IOMedia/AppleAPFSContainerScheme/AppleAPFSMedia/AppleAPFSContainer"
        }
        APFS_VOLUME => {
            "IOService:/AppleDiskImagesController/AppleDiskImageDevice@3/IOMedia/AppleAPFSContainerScheme/AppleAPFSMedia/AppleAPFSContainer/AppleAPFSVolume"
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interest_notification_packed_references() {
        let mut msg = vec![0u8; 52];
        msg[24] = 1;
        msg[28..32].copy_from_slice(&0x1234u32.to_le_bytes());
        msg[38] = 20;
        let kind = b"IOGeneralInterest\0";
        msg.extend((kind.len() as u32).to_le_bytes());
        msg.extend(kind);
        msg.resize(msg.len().next_multiple_of(4), 0);
        let count = msg.len();
        msg.extend(2u32.to_le_bytes());
        msg.extend(u64::MAX.to_le_bytes());
        msg.extend(0x100000001u64.to_le_bytes());
        let reg = Interest::parse(7, &msg).unwrap();
        assert_eq!(reg.service, 7);
        assert_eq!(reg.kind, "IOGeneralInterest");
        assert_eq!(reg.wake_port, 0x1234);
        assert_eq!(reg.reference, [u64::MAX, 0x100000001]);
        for end in 0..msg.len() {
            assert!(Interest::parse(7, &msg[..end]).is_err());
        }
        msg[38] = 17;
        assert!(Interest::parse(7, &msg).is_err());
        msg[38] = 20;
        msg[count] = 9;
        msg.resize(count + 4 + 9 * 8, 0);
        assert!(Interest::parse(7, &msg).is_err());
    }
}
