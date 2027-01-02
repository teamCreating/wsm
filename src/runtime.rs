//! macOS Darwin worker. CPU and private mappings stay local, Mach objects live in the session.

mod boot;
mod boot_diagnostics;
mod disk;
mod mach;
mod mktimer;
mod pipe;
mod signature;
mod spawn;
pub use spawn::run_child;
mod events;
pub(crate) mod files;
mod fsevents;
mod kernel_event;
pub(crate) mod net;
mod threads;
use crate::ipc::Client;

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};

use crate::commpage::{
    COMM_PAGE_APPROX_TIME_OFF, COMM_PAGE_CPU_QUIESCENT_COUNTER_OFF, COMMPAGE_RW_BASE, HostClock,
    MACH_TIMEBASE_DENOM, MACH_TIMEBASE_NUMER,
};
use crate::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
use crate::loader::{LoadedImage, load_guest_process};
use crate::vfs::{GuestDirEntry, GuestStat, GuestVfs, S_IFDIR, S_IFMT};
use crate::vm::{
    GUEST_PAGE_SIZE, MappedFile, PROT_EXEC, PROT_READ, PROT_WRITE, VmSpace, align_down_16k,
};

pub const GUEST_PID: u32 = 100;
pub const GUEST_PPID: u32 = 1;

pub const MACH_PORT_NULL: u32 = 0;
pub const MACH_PORT_TASK_SELF: u32 = 0x103;
pub const MACH_PORT_THREAD_SELF: u32 = 0x203;
pub const MACH_PORT_HOST_SELF: u32 = 0x303;
pub const MACH_PORT_CLOCK_REALTIME: u32 = 0x403;
pub const MACH_PORT_CLOCK_CALENDAR: u32 = 0x503;

const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_TYPE_MOVE_SEND: u8 = 17;
const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
const MACH64_MSG_VECTOR: u64 = 0x0000_0001_0000_0000;

const VM_FLAGS_ANYWHERE: u32 = 1;
const VM_FLAGS_OVERWRITE: u32 = 0x4000;
const VM_PROT_ALL: u32 = PROT_READ | PROT_WRITE | PROT_EXEC;
const KERN_INVALID_ADDRESS: i32 = 1;
const KERN_PROTECTION_FAILURE: i32 = 2;
const KERN_NO_SPACE: i32 = 3;
const KERN_INVALID_ARGUMENT: i32 = 4;
const MACH_SEND_INVALID_DATA: i32 = 0x1000_0002;
const MACH_SEND_MSG_TOO_SMALL: i32 = 0x1000_0008;
const MACH_RCV_TOO_LARGE: i32 = 0x1000_4004;
const MACH_RCV_INVALID_DATA: i32 = 0x1000_4008;
const MIG_BAD_ID: i32 = -303;
const DARWIN_AT_FDCWD: i32 = -2;
const MAP_FIXED: u32 = 0x0010;
const MAP_ANON: u32 = 0x1000;
const MADV_ZERO: u32 = 11;

const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EBADF: i32 = 9;
const ENOMEM: i32 = 12;
const EACCES: i32 = 13;
const EFAULT: i32 = 14;
const EEXIST: i32 = 17;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const EINVAL: i32 = 22;
const ENOTTY: i32 = 25;
const EROFS: i32 = 30;
const ERANGE: i32 = 34;
const ENOTSUP: i32 = 45;
const ENOSYS: i32 = 78;
const ENOATTR: i32 = 93;
const SIGKILL: u32 = 9;
const SIGTERM: u32 = 15;

#[derive(Debug)]
enum FdKind {
    Stdin,
    Stdout,
    Stderr,
    Console(GuestStat),
    DevNull,
    DevZero,
    DevRandom,
    Disk(GuestStat, u64),
    Pipe(File),
    Shm {
        file: File,
        stat: GuestStat,
    },
    File {
        file: File,
        guest_path: String,
        stat: GuestStat,
        read_view: std::cell::OnceCell<Option<std::sync::Arc<MappedFile>>>,
    },
    Dir {
        guest_path: String,
        stat: GuestStat,
        entries: std::sync::Arc<Vec<GuestDirEntry>>,
        offset: usize,
    },
    Kqueue(events::Queue),
    KernelEvent(kernel_event::Socket),
    Necp(net::Necp),
    Socket(net::Socket),
    FsEvents(GuestStat, Option<u32>),
}

#[derive(Debug)]
struct FdEntry {
    kind: FdKind,
    flags: u32,
    cloexec: bool,
}

/// One macOS ARM64 task in the current WSM session.
pub struct DarwinProcess {
    pub vm: VmSpace,
    pub vfs: GuestVfs,
    pub clock: HostClock,
    pub ctx: ThreadContext,
    pub loaded: LoadedImage,
    pub cwd: String,
    pub stdout_buf: Vec<u8>,
    pub stderr_buf: Vec<u8>,
    pub capture_stdio: bool,
    pub trace_syscalls: bool,
    pub trace_exec: bool,
    fds: BTreeMap<i32, FdEntry>,
    events: events::Queues,
    threads: threads::Threads,
    pub ipc: Client,
    static_trust: std::cell::OnceCell<Option<Vec<u8>>>,
    iokit: mach::IoKit,
    credentials: crate::ipc::Credentials,
    supplementary_groups: Vec<u32>,
    coalitions: BTreeMap<u64, (u32, bool, i64)>,
    next_coalition: u64,
    rlimit_control: BTreeMap<u32, u32>,
    // Per-process Darwin scheduling hints, independent of host scheduling.
    nice: i32,
    io_policy: BTreeMap<u32, u32>,
    login: String,
    umask: u32,
    sid: u32,
    pgid: u32,
    ppid: u32,
    children: BTreeMap<u32, spawn::Child>,
    standby: Option<std::sync::mpsc::Receiver<std::process::Child>>,
    boot_priority: bool,
    exec_pending: bool,
    sandboxed: bool,
    rng_state: u64,
    exit_code: Option<i32>,
}

impl DarwinProcess {
    // The virtual platform and system volume have independent identities.
    // Derive them from the installed paths, never the Windows host ID or
    // the per-boot random session UUID. No worker has to create a state file.
    fn installation_uuid(domain: &[u8], root: &std::path::Path) -> [u8; 16] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(domain);
        hash.update(root.as_os_str().as_encoded_bytes());
        let mut id: [u8; 16] = hash.finalize()[..16].try_into().unwrap();
        id[6] = (id[6] & 15) | 0x80;
        id[8] = (id[8] & 63) | 0x80;
        id
    }

    /// Emit narrowly scoped VM diagnostics when a target image is selected.
    /// `WSM_TRACE_IMAGE=Finder` is intentionally independent from the broad
    /// syscall tracer so mmap lifetime events can be inspected without
    /// producing a multi-megabyte syscall log for every process.
    fn trace_vm_event(&self, op: &str, addr: u64, len: u64, result: Option<Result<u64, i32>>) {
        let Ok(target) = std::env::var("WSM_TRACE_IMAGE") else {
            return;
        };
        let image = self.loaded.canonical_exe_path.rsplit('/').next().unwrap_or("");
        if target != image && target != self.loaded.canonical_exe_path {
            return;
        }
        match result {
            Some(Ok(value)) => eprintln!(
                "[wsm] vm pid={} image={} op={op} addr={addr:#x} len={len:#x} -> {value:#x}",
                self.ipc.pid(), image
            ),
            Some(Err(error)) => eprintln!(
                "[wsm] vm pid={} image={} op={op} addr={addr:#x} len={len:#x} -> error={error:#x}",
                self.ipc.pid(), image
            ),
            None => eprintln!(
                "[wsm] vm pid={} image={} op={op} addr={addr:#x} len={len:#x}",
                self.ipc.pid(), image
            ),
        }
    }

    pub fn spawn(
        runtime_dir: &std::path::Path,
        cwd: &str,
        guest_prog: &str,
        args: &[String],
        envp: &[String],
        capture_stdio: bool,
        trace_syscalls: bool,
    ) -> Result<Self, String> {
        let mut argv = Vec::with_capacity(1 + args.len());
        argv.push(guest_prog.to_string());
        argv.extend_from_slice(args);
        Self::from_argv(
            VmSpace::new(),
            GuestVfs::open(runtime_dir)?,
            cwd,
            guest_prog,
            &argv,
            envp,
            capture_stdio,
            trace_syscalls,
        )
    }

    fn from_argv(
        mut vm: VmSpace,
        mut vfs: GuestVfs,
        cwd: &str,
        guest_prog: &str,
        argv: &[String],
        envp: &[String],
        capture_stdio: bool,
        trace_syscalls: bool,
    ) -> Result<Self, String> {
        let stat = vfs
            .stat("/", cwd, true)
            .map_err(|errno| format!("invalid guest cwd {cwd:?} (errno {errno})"))?;
        if stat.mode & S_IFMT != S_IFDIR {
            return Err(format!(
                "guest cwd {cwd:?} is not a directory (errno {ENOTDIR})"
            ));
        }
        let canonical_cwd = stat.canonical_path;
        // Time stamps in HID events and absolute deadlines in Mach messages
        // must refer to one boot epoch even when workers start minutes apart.
        let mut ipc = Client::from_env()?;
        let clock = ipc.clock()?;
        let loaded = load_guest_process(
            &mut vm,
            &mut vfs,
            &clock,
            &canonical_cwd,
            guest_prog,
            argv,
            envp,
        )?;
        vfs.storage_classes = signature::storage_classes(&mut vfs, &loaded);
        vfs.configure_login_wallpaper(&loaded.canonical_exe_path, || ipc.display_mode().ok());
        let mut ctx = ThreadContext::default();
        ctx.pc = loaded.entry_pc;
        ctx.sp = loaded.initial_sp;

        let mut fds = BTreeMap::new();
        fds.insert(
            0,
            FdEntry {
                kind: FdKind::Stdin,
                flags: 0,
                cloexec: false,
            },
        );
        fds.insert(
            1,
            FdEntry {
                kind: FdKind::Stdout,
                flags: 1,
                cloexec: false,
            },
        );
        fds.insert(
            2,
            FdEntry {
                kind: FdKind::Stderr,
                flags: 1,
                cloexec: false,
            },
        );

        if loaded.canonical_exe_path == "/sbin/launchd" && ipc.pid() == 100 {
            ipc.claim_init().map_err(|_| "session already started")?;
            boot::prepare_data(&vfs).map_err(|e| format!("prepare Data: {e}"))?;
        }
        ipc.set_image(
            &loaded.canonical_exe_path,
            if ipc.pid() == 1 { 0 } else { GUEST_PPID },
            ipc.pid(),
        );
        Ok(Self::from_image(
            vm,
            vfs,
            clock,
            ctx,
            loaded,
            canonical_cwd,
            ipc,
            fds,
            capture_stdio,
            trace_syscalls,
        ))
    }

    fn from_image(
        vm: VmSpace,
        vfs: GuestVfs,
        clock: HostClock,
        ctx: ThreadContext,
        loaded: LoadedImage,
        canonical_cwd: String,
        ipc: Client,
        fds: BTreeMap<i32, FdEntry>,
        capture_stdio: bool,
        trace_syscalls: bool,
    ) -> Self {
        Self {
            vm,
            vfs,
            clock,
            ctx,
            loaded,
            cwd: canonical_cwd,
            stdout_buf: Vec::new(),
            stderr_buf: Vec::new(),
            capture_stdio,
            trace_syscalls,
            trace_exec: trace_syscalls,
            fds,
            events: Default::default(),
            threads: Default::default(),
            iokit: Default::default(),
            credentials: Default::default(),
            supplementary_groups: Vec::new(),
            static_trust: Default::default(),
            ipc,
            coalitions: Default::default(),
            next_coalition: 2,
            rlimit_control: Default::default(),
            nice: 0,
            io_policy: Default::default(),
            login: "root".into(),
            umask: 0o022,
            sid: 0,
            pgid: 0,
            ppid: GUEST_PPID,
            children: Default::default(),
            standby: None,
            boot_priority: false,
            exec_pending: false,
            sandboxed: false,
            rng_state: 0x8812_3456_789A_BCDE,
            exit_code: None,
        }
    }

    /// Execute the loaded macOS binary on `x86sim/dynarmic` until it exits or faults.
    pub fn run(&mut self) -> Result<i32, String> {
        if self.ipc.pid() == 1 && self.loaded.canonical_exe_path == "/sbin/launchd" {
            crate::session::precompile(&self.vm);
            self.prepare_workers();
        } else if !self.boot_priority {
            self.desktop_priority();
        }
        self.vfs.effective_uid = self.credentials.user[1];
        let mut diagnostics = boot_diagnostics::Sampler::start(self);
        let mut setup_pending = crate::ipc::setup_image(&self.loaded.canonical_exe_path);
        let mut idle = crate::session::IdleWindow::new();
        let mut cpu = if self.loaded.canonical_exe_path == "/usr/libexec/xpcproxy" {
            DynarmicCpu::new_for_proxy(&mut self.vm, &self.clock)?
        } else {
            DynarmicCpu::new(&mut self.vm, &self.clock, 0)?
        };
        loop {
            if let Some(sig) = self.ipc.pending_termination() {
                let code = 128 + sig as i32;
                self.exit_code = Some(code);
                return Ok(code);
            }
            if self.gpu_wait_pending() {
                boot_diagnostics::measure(&mut diagnostics, "sched", || {
                    self.schedule_threads(&mut cpu);
                });
                continue;
            }
            let step = boot_diagnostics::measure(&mut diagnostics, "jit", || {
                cpu.run_slice(&mut self.vm, &self.clock, &mut self.ctx)
            });
            if let Some(sampler) = diagnostics.as_mut() {
                sampler.sample(self, &step);
            }
            match step {
                StepExit::Svc(imm) => {
                    // SetImage precedes descriptor import and CPU creation.
                    // Wait for the image's first real syscall before reporting it.
                    if setup_pending {
                        self.ipc.setup_started();
                        setup_pending = false;
                    }
                    self.begin_syscall();
                    self.update_commpage_on_svc();
                    let num = self.ctx.x[16] as i32;
                    let exit = if let Some(sampler) = diagnostics.as_mut() {
                        let detail = match num {
                            -47 if self.ctx.x[1] & 1 != 0 => self.ctx.x[4] >> 32,
                            -47 => 0,
                            197 => self.ctx.x[4],
                            3 => self.ctx.x[0],
                            _ => 0,
                        };
                        sampler.syscall(num, detail, || self.handle_svc(&mut cpu, imm))?
                    } else {
                        self.handle_svc(&mut cpu, imm)?
                    };
                    if let Some(code) = exit {
                        self.exit_code = Some(code);
                        return Ok(code);
                    }
                    if std::mem::take(&mut self.exec_pending) {
                        setup_pending = crate::ipc::setup_image(&self.loaded.canonical_exe_path);
                        if !self.boot_priority {
                            self.desktop_priority();
                        }
                        diagnostics = boot_diagnostics::Sampler::start(self);
                        if !cpu.reuse_after_exec(&mut self.vm)? {
                            cpu = DynarmicCpu::new(&mut self.vm, &self.clock, 0)?;
                        }
                        continue;
                    }
                    if !self.can_continue_io(num) {
                        let before = std::time::Instant::now();
                        boot_diagnostics::measure(&mut diagnostics, "sched", || {
                            self.schedule_threads(&mut cpu);
                        });
                        if idle.trim(before) {
                            cpu = DynarmicCpu::new(&mut self.vm, &self.clock, 0)?;
                        }
                    }
                }
                StepExit::Halted { reason: 0 } => {
                    boot_diagnostics::measure(&mut diagnostics, "sched", || {
                        self.schedule_threads(&mut cpu);
                    });
                }
                StepExit::MemFault { pc, fault } => {
                    let word = self.vm.read_u32(pc).unwrap_or(0);
                    let mut regs = String::new();
                    for r in 0..31 {
                        regs.push_str(&format!(" x{r}={:#x}", self.ctx.x[r]));
                    }
                    regs.push_str(&format!(
                        " sp={:#x} tpidrro={:#x}",
                        self.ctx.sp, self.ctx.tpidrro_el0
                    ));
                    let mut dump = String::new();
                    if fault.addr >= crate::vm::GUEST_VA_MIN {
                        let region_at = self.vm.region_at_or_after(fault.addr);
                        let query = self.vm.query_region(fault.addr);
                        dump.push_str(&format!(
                            "\n  region_at={:?} query={:?}",
                            region_at, query,
                        ));
                    }
                    for &(label, base) in &[
                        ("x0", self.ctx.x[0] & !7),
                        ("x21", self.ctx.x[21] & !7),
                        ("x19", self.ctx.x[19] & !7),
                    ] {
                        if base >= 0x1_0000_0000 {
                            dump.push_str(&format!("\n  mem[{label}={base:#x}]:"));
                            for off in (0..64u64).step_by(8) {
                                if let Some(v) = self.vm.read_u64(base + off) {
                                    dump.push_str(&format!(" +{off:#x}={v:#x}"));
                                }
                            }
                        }
                    }
                    let bt = self.guest_backtrace();
                    return Err(format!(
                        "guest memory fault at pc={pc:#x} (insn={word:#010x}) addr={:#x} write={} exec={}\n  regs:{regs}{dump}\n  backtrace:{bt}",
                        fault.addr, fault.is_write, fault.is_exec
                    ));
                }
                StepExit::UndefinedInsn { pc, code } => {
                    let word = self.vm.read_u32(pc).unwrap_or(0);
                    // Dynarmic reports the faulting PC but may already have
                    // advanced the live PC. Emulation retires exactly one
                    // instruction, starting at the reported address.
                    self.ctx.pc = pc;
                    let mut regs = String::new();
                    for r in 0..8 {
                        regs.push_str(&format!(" x{r}={:#x}", self.ctx.x[r]));
                    }
                    regs.push_str(&format!(
                        " fp={:#x} lr={:#x} sp={:#x} tpidrro={:#x}",
                        self.ctx.x[29], self.ctx.x[30], self.ctx.sp, self.ctx.tpidrro_el0
                    ));
                    let bt = self.guest_backtrace();
                    // Check if x7 / stack holds a crash message
                    let x7_str = self
                        .vm
                        .read_cstring(self.ctx.x[7], 256)
                        .filter(|s| s.bytes().all(|b| (0x20..=0x7e).contains(&b) || b == b'\n'));
                    let extra = match x7_str {
                        Some(s) if !s.is_empty() => format!("\n  x7_str: {s:?}"),
                        _ => String::new(),
                    };
                    return Err(format!(
                        "guest exception code={code} at pc={pc:#x} insn={word:#010x}\n  regs:{regs}{extra}\n  backtrace:{bt}"
                    ));
                }
                StepExit::Halted { reason } => {
                    return Err(format!(
                        "unexpected halt reason={reason:#x} at pc={:#x}",
                        self.ctx.pc
                    ));
                }
            }
        }
    }

    fn guest_backtrace(&self) -> String {
        let mut bt = String::new();
        let mut fp = self.ctx.x[29];
        for depth in 0..16 {
            if !(crate::vm::GUEST_VA_MIN..crate::vm::GUEST_VA_MAX).contains(&fp) || fp & 7 != 0 {
                break;
            }
            let (Some(next_fp), Some(lr)) = (self.vm.read_u64(fp), self.vm.read_u64(fp + 8)) else {
                break;
            };
            bt.push_str(&format!("\n    #{depth}: lr={lr:#x} (fp={fp:#x})"));
            if next_fp <= fp || next_fp - fp > 0x10_0000 {
                break;
            }
            fp = next_fp;
        }
        bt
    }

    fn update_commpage_on_svc(&mut self) {
        let (now_ticks, quiescent) = self.clock.tick_quiescent();
        if self.boot_priority && now_ticks >= 90 * crate::commpage::APPLE_TIMEBASE_HZ {
            self.boot_priority = false;
            self.desktop_priority();
        }
        self.vm.write_bytes_force(
            COMMPAGE_RW_BASE + COMM_PAGE_APPROX_TIME_OFF as u64,
            &now_ticks.to_le_bytes(),
        );
        self.vm.write_bytes_force(
            COMMPAGE_RW_BASE + COMM_PAGE_CPU_QUIESCENT_COUNTER_OFF as u64,
            &quiescent.to_le_bytes(),
        );
    }

    fn alloc_fd(&mut self, entry: FdEntry) -> i32 {
        let mut fd = 0;
        while self.fds.contains_key(&fd) {
            fd += 1;
        }
        self.fds.insert(fd, entry);
        fd
    }

    fn next_rand_u64(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    fn set_bsd_ok(&mut self, val: u64) {
        self.ctx.x[0] = val;
        self.ctx.nzcv &= !(1u32 << 29); // clear C flag
    }

    fn set_bsd_err(&mut self, errno: i32) {
        if self.trace_syscalls {
            eprintln!("[wsm] BSD errno={errno}");
        }
        self.ctx.x[0] = errno as u64;
        self.ctx.nzcv |= 1u32 << 29; // set C flag
    }

    fn handle_svc(&mut self, cpu: &mut DynarmicCpu, imm: u16) -> Result<Option<i32>, String> {
        // Phase 1 backward-compatible rewritten TLS SVCs
        if (0x4000..=0x401F).contains(&imm) {
            let rt = (imm - 0x4000) as usize;
            if rt < 31 {
                self.ctx.x[rt] = self.ctx.tpidrro_el0;
            }
            return Ok(None);
        }
        if (0x4020..=0x403F).contains(&imm) {
            let rt = (imm - 0x4020) as usize;
            if rt < 31 {
                self.ctx.x[rt] = self.ctx.tpidr_el0;
            }
            return Ok(None);
        }
        if (0x4040..=0x405F).contains(&imm) {
            let rt = (imm - 0x4040) as usize;
            let v = if rt < 31 { self.ctx.x[rt] } else { 0 };
            self.ctx.tpidr_el0 = v;
            cpu.set_tpidr_el0(v);
            return Ok(None);
        }

        if imm != 0x80 {
            return Err(format!(
                "unsupported SVC immediate {imm:#x} at pc={:#x}",
                self.ctx.pc
            ));
        }

        let x16 = self.ctx.x[16];
        let w16 = x16 as i32;
        // Machine-dependent fast trap (`x16 == 0x8000_0000`):
        //   x3 == 0: sys_icache_invalidate(addr, len)
        //   x3 == 1: sys_dcache_flush(addr, len)
        //   x3 == 2 / 3: thread_fast_set_cthread_self / thread_set_tsd_base(x0) -> TPIDRRO_EL0 = x0
        if x16 == 0x8000_0000 {
            let op = self.ctx.x[3];
            if self.trace_syscalls {
                eprintln!(
                    "[wsm] machdep op={op} (x0={:#x}, x1={:#x}, x2={:#x})",
                    self.ctx.x[0], self.ctx.x[1], self.ctx.x[2]
                );
            }
            match op {
                0 => {
                    let addr = self.ctx.x[0];
                    let len = self.ctx.x[1];
                    if len > 0 {
                        cpu.invalidate_cache_range(addr, len);
                    }
                    self.ctx.x[0] = 0;
                }
                1 => {
                    self.ctx.x[0] = 0;
                }
                2 | 3 => {
                    let val = self.ctx.x[0];
                    self.ctx.tpidrro_el0 = val;
                    cpu.set_tpidrro_el0(val);
                    self.ctx.x[0] = 0;
                }
                _ => {
                    let val = self.ctx.x[0];
                    self.ctx.tpidrro_el0 = val;
                    cpu.set_tpidrro_el0(val);
                    self.ctx.x[0] = 0;
                }
            }
            return Ok(None);
        }

        // Fast timebase traps: w16 == -3 (mach_absolute_time), w16 == -4 (mach_continuous_time)
        if w16 == -3 || w16 == -4 {
            self.ctx.x[0] = self.clock.now_ticks_24mhz();
            return Ok(None);
        }

        if w16 < 0 {
            self.handle_mach_trap(w16)?;
            return Ok(None);
        }

        self.handle_bsd_syscall(w16 as u32)
    }

    /// The fixed-address mapper replaces pages, so check Mach's overwrite policy
    /// before calling it. Both the kernel traps and MIG must use the same rules.
    fn mach_vm_map(
        &mut self,
        addr: u64,
        size: u64,
        mask: u64,
        flags: u32,
        prot: u32,
        max_prot: u32,
    ) -> Result<u64, i32> {
        if prot & !max_prot != 0 || max_prot & !VM_PROT_ALL != 0 {
            return Err(KERN_INVALID_ARGUMENT);
        }
        if size == 0 {
            return Ok(0);
        }
        if flags & VM_FLAGS_ANYWHERE != 0 {
            let is_heap = flags >> 24 != 0;
            let result = self
                .vm
                .map_anon_aligned(addr, size, mask, prot, max_prot, is_heap)
                .map_err(|_| KERN_NO_SPACE);
            self.trace_vm_event("mach_vm_map-anon", addr, size, Some(result));
            return result;
        }
        let base = align_down_16k(addr);
        if base & mask != 0
            || (flags & VM_FLAGS_OVERWRITE == 0 && !self.vm.is_range_free(base, size))
        {
            return Err(KERN_NO_SPACE);
        }
        let result = self.vm
            .map_anon_fixed(base, size, prot, max_prot)
            .map_err(|_| KERN_NO_SPACE);
        self.trace_vm_event("mach_vm_map-fixed", base, size, Some(result));
        result
    }

    fn handle_mach_trap(&mut self, trap: i32) -> Result<(), String> {
        if self.trace_syscalls {
            eprintln!(
                "[wsm] mach trap {trap} (x0={:#x}, x1={:#x}, x2={:#x}, x3={:#x})",
                self.ctx.x[0], self.ctx.x[1], self.ctx.x[2], self.ctx.x[3]
            );
        }
        if matches!(trap, -15..=-10 | -44)
            && (self.ctx.x[0] as u32 != MACH_PORT_TASK_SELF
                || self.ipc.refs(MACH_PORT_TASK_SELF, 0).unwrap_or(0) == 0)
        {
            self.ctx.x[0] = KERN_INVALID_ARGUMENT as u64;
            return Ok(());
        }
        match trap {
            // _exclaves_ctl_trap must not report a successful RPC without
            // a reply. WSM does not expose Apple Secure Exclaves.
            -88 => self.ctx.x[0] = 46, // KERN_NOT_SUPPORTED
            -100 => {
                let pc = self.ctx.pc;
                let result = self.io_trap().unwrap_or_else(|e| e);
                if self.ctx.pc == pc {
                    self.ctx.x[0] = result.into();
                }
            }
            // _kernelrpc_mach_vm_allocate_trap(target, addr_inout_ptr, size, flags)
            // _kernelrpc_mach_vm_map_trap(target, addr_inout, size, mask, flags, cur_prot)
            -10 | -15 => {
                let addr_ptr = self.ctx.x[1];
                let size = self.ctx.x[2];
                let (mask, flags, prot) = if trap == -10 {
                    (0, self.ctx.x[3] as u32, PROT_READ | PROT_WRITE)
                } else {
                    (self.ctx.x[3], self.ctx.x[4] as u32, self.ctx.x[5] as u32)
                };
                let mut buf = [0; 8];
                if !self.vm.guest_read_bytes(addr_ptr, &mut buf) {
                    self.ctx.x[0] = KERN_INVALID_ADDRESS as u64;
                    return Ok(());
                }
                let req = u64::from_le_bytes(buf);
                self.ctx.x[0] = match self.mach_vm_map(req, size, mask, flags, prot, VM_PROT_ALL) {
                    Ok(addr) if self.vm.write_u64(addr_ptr, addr) => 0,
                    Ok(_) => KERN_INVALID_ADDRESS as u64,
                    Err(kr) => kr as u64,
                };
            }
            // _kernelrpc_mach_vm_purgable_control_trap
            -11 => {
                self.ctx.x[0] = 0;
            }
            // _kernelrpc_mach_vm_deallocate_trap(target, addr, size)
            -12 => {
                let addr = self.ctx.x[1];
                let size = self.ctx.x[2];
                self.trace_vm_event("mach_vm_deallocate", addr, size, None);
                self.vm.unmap(addr, size);
                self.ctx.x[0] = 0;
            }
            // task_dyld_process_info_notify_get_trap
            -13 => {
                self.ctx.x[0] = 0;
            }
            // _kernelrpc_mach_vm_protect_trap(target, addr, size, set_maximum, new_prot)
            -14 => {
                let addr = self.ctx.x[1];
                let size = self.ctx.x[2];
                let set_maximum = self.ctx.x[3] as u32 != 0;
                let new_prot = self.ctx.x[4] as u32;
                self.ctx.x[0] = self
                    .vm
                    .protect_with_maximum(addr, size, new_prot, set_maximum)
                    .err()
                    .unwrap_or(0) as u64;
            }
            -25..=-18 | -16 | -42..=-40 | -77 | -76 | -70 => {
                self.ctx.x[0] = self.port_trap(trap).unwrap_or_else(|kr| kr) as u64;
            }
            // mach_reply_port / thread_get_special_reply_port
            -26 | -50 => self.ctx.x[0] = self.ipc.allocate(1).unwrap_or(0) as u64,
            -27 => self.ctx.x[0] = self.thread_self_port() as u64,
            -29..=-28 => {
                let name = match trap {
                    -28 => MACH_PORT_TASK_SELF,
                    _ => MACH_PORT_HOST_SELF,
                };
                self.ctx.x[0] = self.ipc.self_port(name).unwrap_or(0) as u64;
            }
            -31 | -32 | -47 => {
                let pc = self.ctx.pc;
                let result = self.message_trap(trap);
                if self.ctx.pc == pc {
                    self.finish_mach_wait();
                    self.ctx.x[0] = result as u64;
                }
            }
            -39..=-33 => self.thread_semaphore(trap),
            // mach_generate_activity_id(target, count, activity_id_out_ptr)
            -43 => {
                let out_ptr = self.ctx.x[2];
                let id = self.next_rand_u64() & 0x7FFF_FFFF_FFFF_FFFF;
                self.vm.write_u64(out_ptr, id);
                self.ctx.x[0] = 0;
            }
            // task_name_for_pid / pid_for_task
            -44 | -46 => {
                let (out, value) = if trap == -44 {
                    (self.ctx.x[2], self.ipc.task_name(self.ctx.x[1] as u32))
                } else {
                    (self.ctx.x[1], self.ipc.task_pid(self.ctx.x[0] as u32))
                };
                self.ctx.x[0] = match value {
                    Ok(v) if self.vm.write_u32(out, v) => 0,
                    Ok(v) => {
                        if trap == -44 {
                            self.ipc.deallocate(v);
                        }
                        KERN_INVALID_ADDRESS as u64
                    }
                    Err(_) => KERN_INVALID_ARGUMENT as u64,
                };
            }
            // mach_timebase_info_trap(info_ptr)
            -89 => {
                let info_ptr = self.ctx.x[0];
                self.vm.write_u32(info_ptr, MACH_TIMEBASE_NUMER);
                self.vm.write_u32(info_ptr + 4, MACH_TIMEBASE_DENOM);
                self.ctx.x[0] = 0;
            }
            -95..=-91 => self.ctx.x[0] = self.mk_timer(trap) as u64,
            // mach_wait_until_trap
            -90 => {
                self.ctx.x[0] = 0;
            }
            _ => {
                if self.trace_syscalls {
                    eprintln!("[wsm] unhandled mach trap {trap}, returning KERN_SUCCESS");
                }
                self.ctx.x[0] = 0;
            }
        }
        Ok(())
    }

    fn handle_bsd_syscall(&mut self, raw_num: u32) -> Result<Option<i32>, String> {
        let (num, a0, a1, a2, a3, a4, a5) = if raw_num == 0 {
            (
                self.ctx.x[0] as u32,
                self.ctx.x[1],
                self.ctx.x[2],
                self.ctx.x[3],
                self.ctx.x[4],
                self.ctx.x[5],
                self.ctx.x[6],
            )
        } else {
            (
                raw_num,
                self.ctx.x[0],
                self.ctx.x[1],
                self.ctx.x[2],
                self.ctx.x[3],
                self.ctx.x[4],
                self.ctx.x[5],
            )
        };

        if self.trace_syscalls {
            eprintln!("[wsm] BSD #{num} ({a0:#x}, {a1:#x}, {a2:#x}, {a3:#x}, {a4:#x}, {a5:#x})");
        }

        match num {
            35 => self.sys_vault_flags(a0 as i32, a1 as u32),
            284 => self.sys_access_extended(a0, a1 as usize, a2),
            59 | 244 => self.sys_spawn(num, [a0, a1, a2, a3, a4]),
            7 | 400 => self.sys_wait4(a0 as i32, a1, a2 as u32, a3),
            // gethostuuid(uuid_t, const struct timespec *). The platform
            // identity is available immediately, even for a zero timeout.
            142 => {
                let uuid = Self::installation_uuid(b"WSM platform UUID\0", &self.vfs.data_dir);
                if !self.vm.read_bytes(a1, &mut [0; 16])
                    || !self.vm.guest_write_bytes(a0, &uuid)
                {
                    self.set_bsd_err(EFAULT);
                } else {
                    self.set_bsd_ok(0);
                }
            }
            // exit(status)
            1 => return Ok(Some(a0 as i32)),
            2 => self.sys_fork(),
            167 | 159 => match self.ram_mount_call(num, a0, a1, a2, a3) {
                Ok(()) => self.set_bsd_ok(0),
                Err(err) => self.set_bsd_err(err),
            },
            // read(fd, buf, count) / read_nocancel
            3 | 4 | 120 | 121 | 396 | 397 | 411 | 412 if self.socket(a0 as i32).is_some() => {
                self.network_syscall(num, [a0, a1, a2, a3, 0, 0])
            }
            3 | 396 => self.sys_read(a0 as i32, a1, a2 as usize),
            // write(fd, buf, count) / write_nocancel
            4 | 397 => self.sys_write(a0 as i32, a1, a2 as usize),
            // open(path, flags, mode) / open_nocancel
            5 | 398 => self.sys_openat(DARWIN_AT_FDCWD, a0, a1 as u32, a2 as u32),
            // open_dprotected_np(path, flags, class, dpflags, mode).
            // The Data volume can inherit the default class, but cannot
            // promise an explicit encryption class or raw/ciphertext access.
            216 if a2 as i32 == -1 && a3 as u32 == 0 => {
                self.sys_openat(DARWIN_AT_FDCWD, a0, a1 as u32, a4 as u32)
            }
            // chmod, chown, fchown, fchmodat and fchownat.
            15 | 16 | 123 | 467 | 468 => match self.change_file_metadata(num, [a0, a1, a2, a3, a4])
            {
                Ok(()) => self.set_bsd_ok(0),
                Err(e) => self.set_bsd_err(e),
            },
            // close(fd) / close_nocancel
            6 | 399 | 442 => {
                if let Some(old) = self.fds.remove(&(a0 as i32)) {
                    self.release_watch(&old);
                    self.forget_fd(a0 as i32);
                    self.set_bsd_ok(0);
                } else {
                    self.set_bsd_err(EBADF);
                }
            }
            // chdir(path)
            12 => {
                if let Some(p) = self.vm.read_cstring(a0, 4096) {
                    match self.vfs.stat(&self.cwd, &p, true) {
                        Ok(st) if (st.mode & S_IFMT) == S_IFDIR => {
                            self.cwd = st.canonical_path;
                            self.set_bsd_ok(0);
                        }
                        Ok(_) => self.set_bsd_err(ENOTDIR),
                        Err(e) => self.set_bsd_err(e),
                    }
                } else {
                    self.set_bsd_err(EFAULT);
                }
            }
            // fchdir(fd)
            13 => {
                let target = match self.fds.get(&(a0 as i32)) {
                    Some(FdEntry {
                        kind: FdKind::Dir { guest_path, .. },
                        ..
                    }) => Ok(guest_path.clone()),
                    Some(_) => Err(ENOTDIR),
                    None => Err(EBADF),
                };
                match target {
                    Ok(p) => {
                        self.cwd = p;
                        self.set_bsd_ok(0);
                    }
                    Err(e) => self.set_bsd_err(e),
                }
            }
            // getpid
            20 => self.set_bsd_ok(self.ipc.pid() as u64),
            // PT_DENY_ATTACH acts on the calling guest. PT_ATTACH and
            // PT_ATTACHEXC cannot grant access to a guest or host debugger.
            26 if matches!(a0, 31 | 10 | 14) => {
                let result = if a0 == 31 {
                    self.ipc.deny_attach()
                } else {
                    self.ipc.debug_attach(a1 as u32)
                };
                match result {
                    Ok(v) => self.set_bsd_ok(v.into()),
                    Err(errno) => self.set_bsd_err(errno as i32),
                }
            }
            // PRIO_PROCESS. Do not change the priority of Windows workers.
            96 | 100 if a0 == 0 && (a1 == 0 || a1 == self.ipc.pid() as u64) => {
                if num == 100 {
                    self.set_bsd_ok(self.nice as u64);
                } else {
                    let nice = (a2 as i32).clamp(-20, 20);
                    if nice < self.nice && self.credentials.user[1] != 0 {
                        self.set_bsd_err(EACCES);
                    } else {
                        self.nice = nice;
                        self.set_bsd_ok(0);
                    }
                }
            }
            322 => self.sys_io_policy(a0, a1),
            // getuid / geteuid / getgid / getegid
            24 => self.set_bsd_ok(self.credentials.user[0].into()),
            25 => self.set_bsd_ok(self.credentials.user[1].into()),
            43 => self.set_bsd_ok(self.credentials.group[1].into()),
            47 => self.set_bsd_ok(self.credentials.group[0].into()),
            79 | 80 | 243 => self.sys_groups(num, a0 as u32, a1),
            23 | 181..=183 => {
                let mut next = self.credentials;
                match next.change(num as u32, a0 as u32) {
                    Err(e) => self.set_bsd_err(e),
                    Ok(()) if self.ipc.credentials(next).is_ok() => {
                        if self.iokit.enabled
                            && next.user[1] != self.credentials.user[1]
                            && let Err(err) = boot::prepare_user(&self.vfs, next.user[1])
                            && self.trace_exec
                        {
                            eprintln!(
                                "[wsm] preparing directories for uid {}: {err}",
                                next.user[1]
                            );
                        }
                        self.vfs.effective_uid = next.user[1];
                        self.credentials = next;
                        self.set_bsd_ok(0)
                    }
                    Ok(()) => self.set_bsd_err(EPERM),
                }
            }
            // access(path, amode)
            33 => self.sys_accessat(DARWIN_AT_FDCWD, a0, a1 as u32, 0),
            // kill(pid, signum, posix). Only individual guest PIDs and
            // termination with the default disposition are supported.
            37 => {
                let (pid, signal) = (a0 as i32, a1 as u32);
                if signal >= 32 {
                    self.set_bsd_err(EINVAL);
                } else if pid <= 0 || !matches!(signal, 0 | SIGKILL | SIGTERM) {
                    self.set_bsd_err(ENOTSUP);
                } else if signal == 0 && pid as u32 == self.ipc.pid() {
                    self.set_bsd_ok(0);
                } else {
                    match self.ipc.terminate_process(pid as u32, signal) {
                        Ok(()) if signal != 0 && pid as u32 == self.ipc.pid() => {
                            return Ok(Some(128 + signal as i32));
                        }
                        Ok(()) => self.set_bsd_ok(0),
                        Err(errno) => self.set_bsd_err(errno),
                    }
                }
            }
            147 if self.pgid == self.ipc.pid() => self.set_bsd_err(EPERM),
            147 => {
                self.sid = self.ipc.pid();
                self.pgid = self.sid;
                self.set_bsd_ok(self.sid as u64);
            }
            81 => self.set_bsd_ok(self.pgid as u64),
            151 if a0 == 0 || a0 as u32 == self.ipc.pid() => self.set_bsd_ok(self.pgid as u64),
            310 if a0 == 0 || a0 as u32 == self.ipc.pid() => self.set_bsd_ok(self.sid as u64),
            49 => {
                let mut buf = self.login.as_bytes().to_vec();
                buf.push(0);
                buf.truncate(a1 as usize);
                if self.vm.guest_write_bytes(a0, &buf) {
                    self.set_bsd_ok(0)
                } else {
                    self.set_bsd_err(EFAULT)
                }
            }
            50 => match self.vm.read_cstring(a0, 32) {
                Some(s) if s.len() < 32 => {
                    self.login = s;
                    self.set_bsd_ok(0)
                }
                Some(_) => self.set_bsd_err(EINVAL),
                None => self.set_bsd_err(EFAULT),
            },
            60 => {
                let old = std::mem::replace(&mut self.umask, a0 as u32 & 0o777);
                self.set_bsd_ok(old as u64);
            }
            89 => self.set_bsd_ok(10240),
            351 | 353 | 354 | 357 | 358 => match self.sys_audit(num, a0, a1, a2) {
                Ok(()) => self.set_bsd_ok(0),
                Err(errno) => self.set_bsd_err(errno),
            },
            // getppid
            39 => self.set_bsd_ok(if self.ipc.pid() == 1 {
                0
            } else {
                self.ppid as u64
            }),
            // dup / dup2
            41 => self.sys_dup(a0 as i32, None),
            42 => self.sys_pipe(0),
            148 => self.sys_pipe(a1 as u32),
            90 => self.sys_dup(a0 as i32, Some(a1 as i32)),
            // sigaction / sigprocmask / sigaltstack / __disable_threadsignal
            46 | 48 | 53 | 331 => self.set_bsd_ok(0),
            54 if self.is_disk(a0 as i32) => self.disk_ioctl(a0 as i32, a1 as u32, a2),
            // ioctl, socket, getsockopt, setsockopt
            54 if matches!(
                self.fds.get(&(a0 as i32)).map(|e| &e.kind),
                Some(FdKind::FsEvents(..))
            ) =>
            {
                self.fs_ioctl(a0 as i32, a1 as u32, a2)
            }
            97 if a0 as u32 == 32 => self.kernel_event_syscall(num, [a0, a1, a2, a3, a4]),
            501 | 502 => self.necp_syscall(num, [a0, a1, a2, a3, a4, a5]),
            54 | 105 | 118 if self.socket(a0 as i32).is_none() => self.kernel_event_syscall(num, [a0, a1, a2, a3, a4]),
            27..=32 | 54 | 97 | 98 | 104..=106 | 118 | 133..=135 | 230 | 401..=404 | 409 | 413 | 417 | 447 => {
                self.network_syscall(num, [a0, a1, a2, a3, a4, a5])
            }
            // readlink(path, buf, bufsize)
            58 => self.sys_readlinkat(DARWIN_AT_FDCWD, a0, a1, a2 as usize),
            // munmap(addr, len)
            73 => {
                if a1 == 0
                    || a0
                        .checked_add(a1)
                        .is_none_or(|end| end > crate::vm::GUEST_VA_MAX)
                {
                    self.set_bsd_err(EINVAL);
                } else {
                    // VmSpace queues the exact page-aligned invalidation on unmap.
                    self.trace_vm_event("munmap", a0, a1, None);
                    self.vm.unmap(a0, a1);
                    self.set_bsd_ok(0);
                }
            }
            // mprotect(addr, len, prot)
            74 => match self.vm.protect_with_maximum(a0, a1, a2 as u32, false) {
                Ok(()) => self.set_bsd_ok(0),
                Err(KERN_INVALID_ADDRESS) => self.set_bsd_err(ENOMEM),
                Err(KERN_PROTECTION_FAILURE) => self.set_bsd_err(EACCES),
                Err(_) => self.set_bsd_err(EINVAL),
            },
            // A successful MADV_ZERO is a guarantee relied on by calloc.
            75 => match a2 as u32 {
                MADV_ZERO => match self.vm.zero_pages(a0, a1) {
                    Ok(()) => self.set_bsd_ok(0),
                    Err(KERN_INVALID_ADDRESS) => self.set_bsd_err(EINVAL),
                    Err(KERN_PROTECTION_FAILURE) => self.set_bsd_err(EPERM),
                    Err(_) => self.set_bsd_err(ENOTSUP),
                },
                0..=9 => self.set_bsd_ok(0),     // advisory hints
                10 => self.set_bsd_err(ENOTSUP), // MADV_PAGEOUT is debug-only
                _ => self.set_bsd_err(EINVAL),
            },
            // fcntl / fcntl_nocancel
            92 | 406 => self.sys_fcntl(a0 as i32, a1 as u32, a2),
            // gettimeofday(tp, tzp, mach_absolute_time)
            116 => {
                let (sec, usec) = self.clock.wall_time_sec_usec();
                if a0 != 0 {
                    let mut tv = [0u8; 16];
                    tv[0..8].copy_from_slice(&sec.to_le_bytes());
                    tv[8..12].copy_from_slice(&usec.to_le_bytes());
                    self.vm.guest_write_bytes(a0, &tv);
                }
                if a1 != 0 {
                    let tz = [0u8; 8];
                    self.vm.guest_write_bytes(a1, &tz);
                }
                if a2 != 0 && !self.vm.write_u64(a2, self.clock.now_ticks_24mhz()) {
                    self.set_bsd_err(EFAULT);
                    return Ok(None);
                }
                self.set_bsd_ok(0);
            }
            // readv / writev and their nocancel variants
            120 | 411 => self.sys_iov(a0 as i32, a1, a2 as usize, false),
            121 | 412 => self.sys_iov(a0 as i32, a1, a2 as usize, true),
            // pread / pread_nocancel
            153 | 414 => self.sys_pread(a0 as i32, a1, a2 as usize, a3 as i64),
            // csops / csops_audittoken
            169 | 170 if matches!(a1, 0 | 5 | 6 | 10 | 11 | 14 | 17 | 18) => {
                match self.copy_signature_info(a0 as u32, a1 as u32, a2, a3 as usize) {
                    Ok(()) => self.set_bsd_ok(0),
                    Err(e) => self.set_bsd_err(e),
                }
            }
            169 | 170 if matches!(a1, 7 | 16) => {
                match self.copy_entitlements(a0 as u32, a1 == 16, a2, a3 as usize) {
                    Ok(()) => self.set_bsd_ok(0),
                    Err(e) => self.set_bsd_err(e),
                }
            }
            169 | 170 => self.set_bsd_ok(0),
            446 if a0 as u32 == self.ipc.pid() => {
                if let Some(value) = self.vm.read_u32(a2) {
                    self.rlimit_control.insert(a1 as u32, value);
                    self.set_bsd_ok(0);
                } else {
                    self.set_bsd_err(EFAULT)
                }
            }
            // getrlimit / setrlimit
            194 => {
                let resource = a0 as u32;
                let rlp = a1;
                if rlp != 0 {
                    let (cur, max): (u64, u64) = match resource {
                        3 => (8 * 1024 * 1024, 64 * 1024 * 1024), // RLIMIT_STACK
                        8 => (10240, 10240),                      // RLIMIT_NOFILE
                        _ => (0x7FFF_FFFF_FFFF_FFFF, 0x7FFF_FFFF_FFFF_FFFF),
                    };
                    self.vm.write_u64(rlp, cur);
                    self.vm.write_u64(rlp + 8, max);
                }
                self.set_bsd_ok(0);
            }
            195 => self.set_bsd_ok(0),
            // mmap(addr, len, prot, flags, fd, offset)
            197 => self.sys_mmap(a0, a1, a2 as u32, a3 as u32, a4 as i32, a5),
            // lseek(fd, offset, whence)
            199 => self.sys_lseek(a0 as i32, a1 as i64, a2 as i32),
            // sysctl / sysctlbyname
            202 => self.sys_sysctl(a0, a1 as usize, a2, a3, a4, a5 as usize),
            274 => self.sys_sysctlbyname(a0, a1 as usize, a2, a3, a4, a5 as usize),
            // fsgetpath_ext (217) / fsgetpath (427)
            217 | 427 => {
                let options = if num == 217 { a4 as u32 } else { 0 };
                self.sys_fsgetpath(a0, a1 as usize, a2, a3, options);
            }
            124 => self.sys_fchmod(a0 as i32, a1 as u32),
            // getattrlist / setattrlist / fgetattrlist / getattrlistbulk / getattrlistat
            220 | 221 => self.sys_attributes(num, [DARWIN_AT_FDCWD as u64, a0, a1, a2, a3, a4]),
            228 | 461 => self.sys_attributes(num, [a0, 0, a1, a2, a3, a4]),
            476 => self.sys_attributes(num, [a0, a1, a2, a3, a4, a5]),
            // unlink, fsync, rename, mkdir, rmdir, pwrite, truncate and their variants
            10 | 57 | 474 | 95 | 128 | 136 | 137 | 154 | 200 | 201 | 292 | 408 | 415 | 465
            | 472 | 475 => self.sys_file_io(num, [a0, a1, a2, a3], 0),
            488 => self.sys_file_io(num, [a0, a1, a2, a3], a4 as u32),
            // getxattr / listxattr
            // fsctl: APFS root device status (read-only system volume).
            242 if a1 as u32 == 0x40084a6a => {
                if self.trace_syscalls {
                    eprintln!("[wsm] fsctl {:?}", self.vm.read_cstring(a0, 1024));
                }
                if self.vm.write_u64(a2, 0) {
                    self.set_bsd_ok(0)
                } else {
                    self.set_bsd_err(EFAULT)
                }
            }
            // coalition_create / request_terminate / reap
            458 if self.ipc.pid() != 1 => self.set_bsd_err(EPERM),
            458 if a0 == 1 => {
                let id = self.next_coalition;
                if self.vm.guest_write_bytes(a1, &id.to_le_bytes()) {
                    self.coalitions.insert(id, (a2 as u32, false, -1));
                    self.next_coalition += 1;
                    self.set_bsd_ok(0)
                } else {
                    self.set_bsd_err(EFAULT)
                }
            }
            458 => match self.vm.read_u64(a1) {
                None => self.set_bsd_err(EFAULT),
                Some(id) if !self.coalitions.contains_key(&id) => self.set_bsd_err(3),
                Some(id) if a0 == 2 => {
                    self.coalitions.get_mut(&id).unwrap().1 = true;
                    self.set_bsd_ok(0)
                }
                Some(id) if a0 == 3 && self.coalitions[&id].1 => {
                    self.coalitions.remove(&id);
                    self.set_bsd_ok(0)
                }
                _ => self.set_bsd_err(EINVAL),
            },
            532 if a0 == 1 => {
                match (
                    self.vm.read_u64(a1),
                    self.vm.read_u64(a2),
                    self.vm.read_u64(a3),
                ) {
                    (Some(id), Some(limit), Some(size)) if size == 8 => {
                        if let Some(group) = self.coalitions.get_mut(&id) {
                            group.2 = limit as i64;
                            self.set_bsd_ok(0)
                        } else {
                            self.set_bsd_err(3)
                        }
                    }
                    (Some(_), Some(_), Some(_)) => self.set_bsd_err(EINVAL),
                    _ => self.set_bsd_err(EFAULT),
                }
            }
            552 => {
                if let Some(event) = self.vm.read_cstring(a2, 1024) {
                    if self.trace_syscalls {
                        eprintln!("[wsm] system event {event:?}");
                    }
                    self.set_bsd_ok(0)
                } else {
                    self.set_bsd_err(EFAULT)
                }
            }
            234 | 235 => self.set_bsd_err(ENOATTR),
            240 | 241 => self.sys_listxattr(num == 241, a0, a3 as u32),
            // removexattr: no guest extended attributes exist on the overlay.
            // Never interpret a guest attribute name as an NTFS stream name.
            238 => {
                let result = self
                    .at_path(DARWIN_AT_FDCWD, a0)
                    .and_then(|(cwd, path)| self.vfs.stat(&cwd, &path, a2 & 1 == 0));
                match result {
                    Err(errno) => self.set_bsd_err(errno),
                    Ok(st)
                        if !matches!(
                            st.dev,
                            crate::vfs::GUEST_DEV_DATA | crate::vfs::GUEST_DEV_RAM
                        ) =>
                    {
                        self.set_bsd_err(EROFS)
                    }
                    Ok(_) if self.vm.read_cstring(a1, 128).is_none() => self.set_bsd_err(EFAULT),
                    Ok(_) => self.set_bsd_err(ENOATTR),
                }
            }
            266 | 267 => self.sys_shm(num, a0, a1 as u32, a2 as u16),
            // shared_region_check_np(start_address_ptr)
            294 => {
                if let Some(base) = self.loaded.shared_cache_base {
                    if a0 != 0 {
                        self.vm.write_u64(a0, base);
                    }
                    self.set_bsd_ok(0);
                } else {
                    self.set_bsd_err(EINVAL);
                }
            }
            // issetugid
            327 => self.set_bsd_ok(0),
            // proc_info(callnum, pid, flavor, arg, buffer, buffersize)
            336 => self.sys_proc_info(a0 as u32, a1 as i32, a2 as u32, a3, a4, a5 as usize),
            // stat64 / lstat64 / stat64_extended
            338 | 341 => self.sys_stat_path(DARWIN_AT_FDCWD, a0, a1, true, false),
            340 => self.sys_stat_path(DARWIN_AT_FDCWD, a0, a1, false, false),
            // fstat64
            339 => self.sys_fstat(a0 as i32, a1, false),
            // getdirentries64(fd, buf, bufsize, basep)
            344 => self.sys_getdirentries64(a0 as i32, a1, a2 as usize, a3),
            // statfs64 / fstatfs64
            345 | 346 => self.sys_statfs64(num == 346, a0, a1),
            347 => self.sys_getfsstat64(a0, a1 as i32, a2 as u32),
            // kqueue / guarded_kqueue_np
            362 | 443 => {
                let fd = self.alloc_fd(FdEntry {
                    kind: FdKind::Kqueue(Default::default()),
                    flags: 0,
                    cloexec: true,
                });
                self.set_bsd_ok(fd as u64);
            }
            363 | 369 | 374 | 375 => self.sys_kevent(num, raw_num == 0),
            301..=308 | 312 => self.sys_psynch(num, raw_num == 0),
            // Thread lifecycle, workqueue, thread_selfid, bsdthread_ctl and ulocks
            93
            | 111
            | 328
            | 329
            | 334
            | 360
            | 361
            | 293
            | 366..=368
            | 372
            | 407
            | 410
            | 423
            | 478
            | 499
            | 515
            | 516
            | 544 => {
                return Ok(self.thread_syscall(num, [a0, a1, a2, a3, a4, a5]));
            }
            530 => self.sys_workloop_ctl(a0, a2, a3),
            // __mac_syscall(policy, call, arg)
            381 => {
                let policy = self.vm.read_cstring(a0, 128).unwrap_or_default();
                let call = a1 as i32;
                if policy == "Sandbox" && call == 0 {
                    self.sandboxed = true;
                    self.set_bsd_ok(0);
                } else if policy == "Sandbox" && call == 2 {
                    self.sandbox_check(a2);
                } else if policy == "Sandbox" && call == 5 {
                    // SYSCALL_EXTENSION_ISSUE: write a non-empty token to args.out_token (+0x20).
                    let ok = self.vm.read_u64(a2.wrapping_add(0x20)).is_some_and(|out| {
                        out != 0 && self.vm.guest_write_bytes(out, b"wsm-ext\0")
                    });
                    if ok {
                        self.set_bsd_ok(0);
                    } else {
                        self.set_bsd_err(EFAULT);
                    }
                } else if policy == "Sandbox" && call == 6 {
                    // SYSCALL_EXTENSION_CONSUME: write a positive handle to *args.out_handle (+0x10).
                    if let Some(out) = self.vm.read_u64(a2.wrapping_add(0x10))
                        && out != 0
                        && !self.vm.write_u64(out, 1)
                    {
                        self.set_bsd_err(EFAULT);
                    } else {
                        self.set_bsd_ok(0);
                    }
                } else if policy == "Sandbox" && call == 0x105 {
                    self.sys_storage_class(a2);
                } else if policy == "AMFI" && call == 90 {
                    // AMFI_SYSCALL_GET_PROCESS_FLAGS -> permissive flags
                    if a2 != 0 {
                        self.vm.write_u64(a2, 0x3FF);
                    }
                    self.set_bsd_ok(0);
                } else {
                    self.set_bsd_ok(0);
                }
            }
            430 | 431 => self.sys_fileport(num, a0 as u32, a1),
            // audit_session_self / audit_session_port
            428 | 432 => {
                let asid = if num == 428 { u32::MAX } else { a0 as u32 };
                match self.ipc.audit_port(asid) {
                    Ok(port) if num == 428 => self.set_bsd_ok(port.into()),
                    Ok(port) if self.vm.guest_write_bytes(a1, &port.to_le_bytes()) => {
                        self.set_bsd_ok(0)
                    }
                    Ok(port) => {
                        self.ipc.deallocate(port);
                        self.set_bsd_err(EFAULT);
                    }
                    Err(errno) => self.set_bsd_err(errno),
                }
            }
            429 => match self.ipc.audit(crate::ipc::AuditRequest::Join(a0 as u32)) {
                Ok(info) => {
                    self.credentials.audit = info;
                    self.set_bsd_ok(info.asid.into());
                }
                Err(errno) => self.set_bsd_err(errno),
            },
            // memorystatus_available_memory
            440 => self.set_bsd_ok(4u64 * 1024 * 1024 * 1024),
            // guarded_open_np(path, guard, guardflags, flags, mode)
            441 => self.sys_openat(DARWIN_AT_FDCWD, a0, a3 as u32, a4 as u32),
            // guarded_write_np / guarded_pwrite_np / guarded_writev_np.
            // As with guarded_open_np, guard IDs aren't enforced yet.
            485 => self.sys_write(a0 as i32, a2, a3 as usize),
            486 => self.sys_file_io(154, [a0, a2, a3, a4], 0),
            487 => self.sys_iov(a0 as i32, a2, a3 as usize, true),
            // change_fdguard_np
            444 => self.set_bsd_ok(0),
            // openat(fd, path, flags, mode) / openat_nocancel (464)
            463 | 464 => self.sys_openat(a0 as i32, a1, a2 as u32, a3 as u32),
            // faccessat(fd, path, amode, flag)
            466 => self.sys_accessat(a0 as i32, a1, a2 as u32, a3 as u32),
            // fstatat (469) / fstatat64 (470)
            469 | 470 => {
                let follow = (a3 & 0x20) == 0; // AT_SYMLINK_NOFOLLOW = 0x20
                let real_dev = a3 & 0x200 != 0; // AT_REALDEV
                if a3 & 0x400 != 0 {
                    self.sys_fstat(a0 as i32, a2, real_dev); // AT_FDONLY
                } else {
                    self.sys_stat_path(a0 as i32, a1, a2, follow, real_dev);
                }
            }
            // readlinkat(fd, path, buf, bufsize)
            473 => self.sys_readlinkat(a0 as i32, a1, a2, a3 as usize),
            // __gettid / pthread_getugid_np: ESRCH when no per-thread identity is set.
            286 => self.set_bsd_err(3),
            // __persona: ESRCH when no kernel persona is assigned to the process.
            494 => self.set_bsd_err(3),
            // csrctl
            483 => self.set_bsd_err(EPERM),
            // getentropy(buf, buflen)
            500 => {
                let len = a1 as usize;
                if len > 256 {
                    self.set_bsd_err(EINVAL);
                } else {
                    let mut buf = vec![0u8; len];
                    for chunk in buf.chunks_mut(8) {
                        let r = self.next_rand_u64().to_le_bytes();
                        chunk.copy_from_slice(&r[..chunk.len()]);
                    }
                    self.vm.guest_write_bytes(a0, &buf);
                    self.set_bsd_ok(0);
                }
            }
            // terminate_with_payload(pid, reason_namespace, reason_code, payload, payload_size, reason_string, reason_flags)
            520 => {
                let target_pid = a0 as i32;
                let (ns, code, message) = (a1, a2, a5);
                if target_pid <= 0 {
                    self.set_bsd_err(EINVAL);
                } else {
                    let reason = self
                        .vm
                        .read_cstring(message, 512)
                        .unwrap_or_else(|| "<no reason>".into());
                    if self.trace_syscalls || self.trace_exec {
                        eprintln!(
                            "[wsm] guest terminate_with_payload(pid={target_pid}, ns={ns:#x}, code={code:#x}): {reason}"
                        );
                    }
                    match self.ipc.terminate_process(target_pid as u32, SIGKILL) {
                        Ok(()) if target_pid as u32 == self.ipc.pid() => {
                            return Ok(Some(128 + SIGKILL as i32));
                        }
                        Ok(()) => self.set_bsd_ok(0),
                        Err(errno) => self.set_bsd_err(errno),
                    }
                }
            }
            // abort_with_payload(reason_namespace, reason_code, payload, payload_size, reason_string, reason_flags)
            521 => {
                let (ns, code, message) = (a0, a1, a4);
                if self.trace_syscalls {
                    let mut fp = self.ctx.x[29];
                    for _ in 0..20 {
                        let Some(lr) = self.vm.read_u64(fp.wrapping_add(8)) else {
                            break;
                        };
                        eprintln!("[wsm] frame {lr:#x}");
                        fp = self.vm.read_u64(fp).unwrap_or(0);
                    }
                }
                let reason = self
                    .vm
                    .read_cstring(message, 512)
                    .unwrap_or_else(|| "<no reason>".into());
                eprintln!("[wsm] guest abort_with_payload(ns={ns:#x}, code={code:#x}): {reason}");
                return Ok(Some(134));
            }
            // os_fault_with_payload (529)
            529 => {
                let reason = self.vm.read_cstring(a4, 256).unwrap_or_default();
                if self.trace_syscalls {
                    eprintln!("[wsm] os_fault_with_payload: {reason}");
                }
                self.set_bsd_ok(0);
            }
            // objc_bp_assist_cfg_np
            535 | 551 => self.set_bsd_ok(0),
            _ => {
                if self.trace_syscalls {
                    eprintln!("[wsm] unhandled BSD syscall #{num}, returning ENOTSUP");
                }
                self.set_bsd_err(ENOTSUP);
            }
        }
        Ok(None)
    }

    fn sys_audit(&mut self, num: u32, a0: u64, a1: u64, a2: u64) -> Result<(), i32> {
        use crate::ipc::{AuditInfo, AuditRequest as Op};
        const OLDGETCOND: u32 = 20;
        const GETCOND: u32 = 37;
        const GETPINFO_ADDR: u32 = 28;
        const GETSINFO_ADDR: u32 = 32;
        const GETSFLAGS: u32 = 39;
        const SETSFLAGS: u32 = 40;
        let (cmd, ptr, size) = match num {
            351 => (a0 as u32, a1, a2 as u32 as usize),
            353 | 354 => (0, a0, 4),
            _ => (0, a0, (a1 as u32 as usize).min(48)),
        };
        if num == 351 && matches!(cmd, GETCOND | OLDGETCOND) {
            // Audit sessions exist independently of the BSM trail. WSM
            // has no audit log writer, so XNU reports AUC_NOAUDIT.
            const AUC_NOAUDIT: u64 = 2;
            if !(1..=56).contains(&size) {
                return Err(EINVAL);
            }
            if self.credentials.user[1] != 0 {
                return Err(EPERM);
            }
            if !matches!(size, 4 | 8) {
                return Err(EINVAL);
            }
            // auditon maps failure of its GET copyout to ENOSYS.
            return self
                .vm
                .guest_write_bytes(ptr, &AUC_NOAUDIT.to_le_bytes()[..size])
                .then_some(())
                .ok_or(ENOSYS);
        }
        let mut data = [0u8; 56];
        if num == 351
            && !matches!(
                (cmd, size),
                (GETPINFO_ADDR, 56) | (GETSINFO_ADDR, 48) | (GETSFLAGS | SETSFLAGS, 8)
            )
        {
            return Err(EINVAL);
        }
        if matches!(num, 351 | 354 | 358) && !self.vm.guest_read_bytes(ptr, &mut data[..size]) {
            return Err(EFAULT);
        }
        let word = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let request = match (num, cmd) {
            (351, GETPINFO_ADDR) => Op::Process(word(0)),
            (351, GETSINFO_ADDR) => Op::Session(word(36)),
            (351, SETSFLAGS) => Op::SetFlags(u64::from_le_bytes(data[..8].try_into().unwrap())),
            (354, _) => Op::SetId(word(0)),
            (358, _) => Op::Set(AuditInfo {
                auid: word(0),
                mask: [word(4), word(8)],
                terminal: std::array::from_fn(|i| word(12 + i * 4)),
                asid: word(36),
                flags: u64::from_le_bytes(data[40..48].try_into().unwrap()),
            }),
            _ => Op::Current,
        };
        let info = self.ipc.audit(request)?;
        if !matches!(cmd, GETPINFO_ADDR | GETSINFO_ADDR) {
            self.credentials.audit = info;
        }
        if matches!(num, 354) || cmd == SETSFLAGS || num == 358 && !matches!(word(36), 0 | u32::MAX)
        {
            return Ok(());
        }
        if cmd == GETSFLAGS {
            data[..8].copy_from_slice(&info.flags.to_le_bytes());
        } else {
            // auditpinfo_addr_t adds a pid prefix and four bytes of
            // alignment before ap_flags. auditinfo_addr_t has neither.
            let off = if cmd == GETPINFO_ADDR { 4 } else { 0 };
            let words = [info.auid, info.mask[0], info.mask[1]]
                .into_iter()
                .chain(info.terminal)
                .chain([info.asid]);
            for (dst, value) in data[off..off + 40].chunks_exact_mut(4).zip(words) {
                dst.copy_from_slice(&value.to_le_bytes());
            }
            let flags = if off == 0 { 40 } else { 48 };
            data[flags..flags + 8].copy_from_slice(&info.flags.to_le_bytes());
        }
        self.vm
            .guest_write_bytes(ptr, &data[..size])
            .then_some(())
            .ok_or(EFAULT)
    }

    fn sys_groups(&mut self, num: u32, count: u32, ptr: u64) {
        // Darwin includes the effective gid at index zero. Keep the other
        // entries across setgid, exec and spawn, separately from audit IDs.
        if num == 79 {
            let len = 1 + self.supplementary_groups.len();
            if count == 0 {
                return self.set_bsd_ok(len as u64);
            }
            if (count as i32) < len as i32 {
                return self.set_bsd_err(EINVAL);
            }
            let bytes: Vec<_> = std::iter::once(&self.credentials.group[1])
                .chain(&self.supplementary_groups)
                .flat_map(|gid| gid.to_le_bytes())
                .collect();
            if !self.vm.guest_write_bytes(ptr, &bytes) {
                return self.set_bsd_err(EFAULT);
            }
            return self.set_bsd_ok(len as u64);
        }
        if self.credentials.user[1] != 0 {
            return self.set_bsd_err(EPERM);
        }
        if count > 16 {
            return self.set_bsd_err(EINVAL);
        }
        let mut bytes = [0; 64];
        let data = &mut bytes[..count as usize * 4];
        if count > 0 && !self.vm.guest_read_bytes(ptr, data) {
            return self.set_bsd_err(EFAULT);
        }
        let mut groups = data
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()));
        if let Some(first) = groups.next() {
            let mut next = self.credentials;
            next.group[1] = first;
            if self.ipc.credentials(next).is_err() {
                return self.set_bsd_err(EPERM);
            }
            self.credentials = next;
        }
        self.supplementary_groups = groups.collect();
        self.set_bsd_ok(0);
    }

    // Darwin _iopol_param_t { scope, iotype, policy }. No host permission or
    // disk reservation changes are implied by these guest scheduling hints.
    fn sys_io_policy(&mut self, cmd: u64, param: u64) {
        let mut data = [0; 12];
        if !self.vm.guest_read_bytes(param, &mut data) {
            return self.set_bsd_err(EFAULT);
        }
        let scope = u32::from_le_bytes(data[0..4].try_into().unwrap());
        let kind = u32::from_le_bytes(data[4..8].try_into().unwrap());
        let value = u32::from_le_bytes(data[8..12].try_into().unwrap());
        let max = match (scope, kind) {
            (0 | 2, 0) => 5, // IOPOL_TYPE_DISK, process or Darwin background
            (0, 9) => 1,     // IOPOL_TYPE_VFS_ALLOW_LOW_SPACE_WRITES
            _ => return self.set_bsd_err(ENOTSUP),
        };
        let key = (scope << 16) | kind;
        match cmd {
            1 => {
                let policy = self.io_policy.get(&key).copied().unwrap_or(0);
                if !self.vm.write_u32(param + 8, policy) {
                    return self.set_bsd_err(EFAULT);
                }
            }
            2 if value <= max => {
                self.io_policy.insert(key, value);
            }
            _ => return self.set_bsd_err(EINVAL),
        }
        self.set_bsd_ok(0);
    }

    fn sys_read(&mut self, fd: i32, buf_va: u64, count: usize) {
        if self.is_disk(fd) {
            return self.disk_transfer(fd, buf_va, count, None, false);
        }
        if let Some(FdEntry {
            kind: FdKind::FsEvents(_, watch),
            flags,
            ..
        }) = self.fds.get(&fd)
        {
            return self.read_fs_events(*watch, *flags, buf_va, count);
        }
        let mut tmp = vec![0u8; count.min(16 * 1024 * 1024)];
        let res = match self.fds.get_mut(&fd) {
            None => Err(EBADF),
            Some(entry) if entry.flags & 3 == 1 => Err(EBADF),
            Some(entry) => match &mut entry.kind {
                // Command-line tools such as scutil accept scripts on stdin.
                // Do not consume the host terminal in headless guests.
                FdKind::Stdin if !self.capture_stdio && !io::stdin().is_terminal() => {
                    io::stdin().read(&mut tmp).map_err(files::errno)
                }
                FdKind::DevNull | FdKind::Stdin | FdKind::Console(_) => Ok(0),
                FdKind::KernelEvent(_) => Err(35), // EAGAIN, no events pending
                FdKind::Pipe(file) => match pipe::read(file, &mut tmp) {
                    Err(35) if entry.flags & 4 == 0 => return self.yield_wait(),
                    r => r,
                },
                FdKind::DevZero => Ok(tmp.len()),
                FdKind::DevRandom => {
                    for chunk in tmp.chunks_mut(8) {
                        let r = 0x9E37_79B9_7F4A_7C15u64.to_le_bytes();
                        chunk.copy_from_slice(&r[..chunk.len()]);
                    }
                    Ok(tmp.len())
                }
                FdKind::File { file, .. } => file.read(&mut tmp).map_err(|_| EINVAL),
                FdKind::Dir { .. } => Err(EISDIR),
                _ => Err(EBADF),
            },
        };
        match res {
            Ok(n) => {
                if n > 0 && !self.vm.guest_write_bytes(buf_va, &tmp[..n]) {
                    self.set_bsd_err(EFAULT);
                } else {
                    self.set_bsd_ok(n as u64);
                }
            }
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn sys_pread(&mut self, fd: i32, buf_va: u64, count: usize, offset: i64) {
        if self.is_disk(fd) {
            return self.disk_transfer(fd, buf_va, count, Some(offset as u64), false);
        }
        if offset < 0 {
            self.set_bsd_err(EINVAL);
            return;
        }
        let count = count.min(16 * 1024 * 1024);
        if let Some(FdEntry {
            kind: FdKind::File { file, guest_path, stat, read_view },
            flags,
            ..
        }) = self.fds.get(&fd)
            && flags & 3 == 0
            && !matches!(
                stat.dev,
                crate::vfs::GUEST_DEV_DATA | crate::vfs::GUEST_DEV_RAM
            )
            && stat.size >= GUEST_PAGE_SIZE
            && count != 0
            && let Some(mapping) = read_view.get_or_init(|| {
                MappedFile::from_file(file.try_clone().ok()?, guest_path).ok()
            })
        {
            // A view serves the same bytes as positioned reads on this
            // descriptor without seeking and restoring its shared cursor.
            let offset = (offset as usize).min(mapping.len());
            let n = count.min(mapping.len() - offset);
            if n == 0 || self.vm.guest_write_bytes(buf_va, &mapping.as_slice()[offset..offset + n]) {
                self.set_bsd_ok(n as u64);
            } else {
                self.set_bsd_err(EFAULT);
            }
            return;
        }
        let mut tmp = vec![0u8; count];
        let res = match self.fds.get_mut(&fd) {
            None => Err(EBADF),
            Some(entry) if entry.flags & 3 == 1 => Err(EBADF),
            Some(FdEntry {
                kind: FdKind::File { file, .. },
                ..
            }) => {
                let saved = file.stream_position().unwrap_or(0);
                let r = file
                    .seek(SeekFrom::Start(offset as u64))
                    .and_then(|_| file.read(&mut tmp))
                    .map_err(|_| EINVAL);
                let _ = file.seek(SeekFrom::Start(saved));
                r
            }
            _ => Err(EBADF),
        };
        match res {
            Ok(n) => {
                if n > 0 && !self.vm.guest_write_bytes(buf_va, &tmp[..n]) {
                    self.set_bsd_err(EFAULT);
                } else {
                    self.set_bsd_ok(n as u64);
                }
            }
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn sys_write(&mut self, fd: i32, buf_va: u64, count: usize) {
        if self.is_disk(fd) {
            return self.disk_transfer(fd, buf_va, count, None, true);
        }
        let mut data = vec![0u8; count.min(16 * 1024 * 1024)];
        if !data.is_empty() && !self.vm.guest_read_bytes(buf_va, &mut data) {
            self.set_bsd_err(EFAULT);
            return;
        }
        let capture = self.capture_stdio;
        match self.fds.get_mut(&fd) {
            None => self.set_bsd_err(EBADF),
            Some(entry) if entry.flags & 3 == 0 => self.set_bsd_err(EBADF),
            Some(entry) => match &mut entry.kind {
                FdKind::Stdout => {
                    self.stdout_buf.extend_from_slice(&data);
                    if !capture {
                        let _ = io::stdout().write_all(&data);
                        let _ = io::stdout().flush();
                    }
                    self.set_bsd_ok(data.len() as u64);
                }
                FdKind::Stderr | FdKind::Console(_) => {
                    self.stderr_buf.extend_from_slice(&data);
                    if !capture {
                        let _ = io::stderr().write_all(&data);
                        let _ = io::stderr().flush();
                    }
                    self.set_bsd_ok(data.len() as u64);
                }
                FdKind::DevNull => self.set_bsd_ok(data.len() as u64),
                FdKind::Pipe(file) => match pipe::write(file, &data) {
                    Err(35) if entry.flags & 4 == 0 => self.yield_wait(),
                    Err(e) => self.set_bsd_err(e),
                    Ok(n) => self.set_bsd_ok(n as u64),
                },
                FdKind::File { file, .. } => match if entry.flags & 8 != 0 {
                    file.seek(SeekFrom::End(0)).and_then(|_| file.write(&data))
                } else {
                    file.write(&data)
                } {
                    Ok(n) => self.set_bsd_ok(n as u64),
                    Err(_) => self.set_bsd_err(EPERM),
                },
                _ => self.set_bsd_err(EBADF),
            },
        }
    }

    fn sys_iov(&mut self, fd: i32, iov_va: u64, iovcnt: usize, write: bool) {
        if iovcnt > 1024 {
            return self.set_bsd_err(EINVAL);
        }
        let mut total = 0u64;
        let pc = self.ctx.pc;
        for i in 0..iovcnt {
            let Some(pair) = iov_va.checked_add((i * 16) as u64) else {
                return self.set_bsd_err(EFAULT);
            };
            let (Some(base), Some(len)) = (
                self.vm.read_u64(pair),
                pair.checked_add(8).and_then(|p| self.vm.read_u64(p)),
            ) else {
                if total > 0 {
                    break;
                }
                return self.set_bsd_err(EFAULT);
            };
            if len == 0 {
                continue;
            }
            if write {
                self.sys_write(fd, base, len as usize);
            } else {
                self.sys_read(fd, base, len as usize);
            }
            // A blocked pipe rewinds the SVC. Retry only while nothing has
            // moved. Replaying a completed vector duplicates or loses data.
            if self.ctx.pc != pc {
                if total == 0 {
                    return;
                }
                self.ctx.pc = pc;
                self.begin_syscall();
                break;
            }
            if self.ctx.nzcv & (1 << 29) != 0 {
                if total == 0 {
                    return;
                }
                break;
            }
            total += self.ctx.x[0];
            if self.ctx.x[0] < len {
                break;
            }
        }
        self.set_bsd_ok(total);
    }

    fn sys_lseek(&mut self, fd: i32, offset: i64, whence: i32) {
        let Some(entry) = self.fds.get_mut(&fd) else {
            self.set_bsd_err(EBADF);
            return;
        };
        let pos = match &mut entry.kind {
            FdKind::Disk(_, pos) => {
                let end = u64::from(crate::ipc::disk::CAPACITY);
                let base = match whence {
                    0 => 0,
                    1 => *pos,
                    2 => end,
                    _ => return self.set_bsd_err(EINVAL),
                };
                let Some(next) = base.checked_add_signed(offset).filter(|&p| p <= end) else {
                    return self.set_bsd_err(EINVAL);
                };
                *pos = next;
                Ok(next)
            }
            FdKind::File { file, .. } => {
                let sf = match whence {
                    0 if offset >= 0 => SeekFrom::Start(offset as u64),
                    1 => SeekFrom::Current(offset),
                    2 => SeekFrom::End(offset),
                    _ => {
                        self.set_bsd_err(EINVAL);
                        return;
                    }
                };
                file.seek(sf).map_err(|_| EINVAL)
            }
            FdKind::Dir {
                offset: dir_off, ..
            } => {
                if whence == 0 {
                    *dir_off = offset.max(0) as usize;
                    Ok(*dir_off as u64)
                } else {
                    Ok(*dir_off as u64)
                }
            }
            _ => Err(EBADF),
        };
        match pos {
            Ok(p) => self.set_bsd_ok(p),
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn sys_fcntl(&mut self, fd: i32, cmd: u32, arg: u64) {
        match cmd {
            // F_GETLK / F_OFD_GETLK. The current VFS does not maintain
            // advisory locks. Always return the no-conflict result explicitly
            // so SQLite does not interpret its own request as a conflicting lock.
            7 | 66 | 92 => {
                let Some(entry) = self.fds.get(&fd) else {
                    return self.set_bsd_err(EBADF);
                };
                if !matches!(entry.kind, FdKind::File { .. } | FdKind::Shm { .. }) {
                    return self.set_bsd_err(EBADF);
                }
                let mut flock = [0u8; 24];
                if !self.vm.guest_read_bytes(arg, &mut flock) {
                    return self.set_bsd_err(EFAULT);
                }
                if !matches!(u16::from_le_bytes([flock[20], flock[21]]), 1 | 3)
                    || u16::from_le_bytes([flock[22], flock[23]]) > 2
                {
                    return self.set_bsd_err(EINVAL);
                }
                flock[20..22].copy_from_slice(&2u16.to_le_bytes());
                if !self.vm.guest_write_bytes(arg, &flock) {
                    return self.set_bsd_err(EFAULT);
                }
                self.set_bsd_ok(0);
            }
            // F_DUPFD / F_DUPFD_CLOEXEC
            0 | 67 => {
                let min_fd = arg as i32;
                if !(0..10240).contains(&min_fd) {
                    return self.set_bsd_err(EINVAL);
                }
                let mut target = min_fd;
                while self.fds.contains_key(&target) {
                    target += 1;
                }
                if target >= 10240 {
                    return self.set_bsd_err(24); // EMFILE
                }
                self.sys_dup(fd, Some(target));
                if cmd == 67
                    && let Some(e) = self.fds.get_mut(&target)
                {
                    e.cloexec = true;
                }
            }
            // F_GETFD
            1 => {
                if let Some(e) = self.fds.get(&fd) {
                    self.set_bsd_ok(u64::from(e.cloexec));
                } else {
                    self.set_bsd_err(EBADF);
                }
            }
            // F_SETFD
            2 => {
                if let Some(e) = self.fds.get_mut(&fd) {
                    e.cloexec = (arg & 1) != 0;
                    self.set_bsd_ok(0);
                } else {
                    self.set_bsd_err(EBADF);
                }
            }
            // F_GETFL
            3 => {
                if let Some(e) = self.fds.get(&fd) {
                    let flags = match &e.kind {
                        FdKind::Socket(s) => s.flags(),
                        _ => e.flags,
                    };
                    self.set_bsd_ok(flags as u64);
                } else {
                    self.set_bsd_err(EBADF);
                }
            }
            // F_SETFL
            4 => {
                if let Some(e) = self.fds.get_mut(&fd) {
                    e.flags = (e.flags & !0x4c) | (arg as u32 & 0x4c);
                    if let FdKind::Socket(s) = &e.kind {s.set_flags(e.flags);}
                    self.set_bsd_ok(0);
                } else {
                    self.set_bsd_err(EBADF);
                }
            }
            // F_GETPATH (50) / F_GETPATH_NOFIRMLINK (102)
            50 | 71 | 102 => {
                let path = self.fds.get(&fd).and_then(|e| {
                    let path = e.current_path(&self.vfs)?;
                    if cmd == 102 {
                        Some(crate::vfs::path_without_firmlink(e.stat().ok()?.dev, &path))
                    } else {
                        Some(path)
                    }
                });
                if let Some(p) = path {
                    let mut bytes = p.into_bytes();
                    bytes.push(0);
                    if self.vm.guest_write_bytes(arg, &bytes) {
                        self.set_bsd_ok(0);
                    } else {
                        self.set_bsd_err(EFAULT);
                    }
                } else {
                    self.set_bsd_err(EBADF);
                }
            }
            // F_ADDFILESIGS_RETURN (97) / F_ADDFILESIGS_FOR_DYLD_SIM (83) / F_CHECK_LV (98)
            61 | 83 | 97 | 98 | 105 => {
                // Report entire file signature accepted
                if cmd == 97 && arg != 0 {
                    // fsignatures_t: fs_file_start(8), fs_blob_start(8), fs_blob_size(8)
                    let file_size = self
                        .fds
                        .get(&fd)
                        .and_then(|e| match &e.kind {
                            FdKind::File { stat, .. } => Some(stat.size),
                            _ => None,
                        })
                        .unwrap_or(0);
                    self.vm.write_u64(arg, file_size);
                }
                self.set_bsd_ok(0);
            }
            _ => self.set_bsd_ok(0),
        }
    }

    fn sys_readlinkat(&mut self, dirfd: i32, path_va: u64, buf_va: u64, bufsize: usize) {
        let (base_dir, raw_path) = match self.at_path(dirfd, path_va) {
            Ok(args) => args,
            Err(e) => return self.set_bsd_err(e),
        };
        match self.vfs.stat(&base_dir, &raw_path, false) {
            Ok(st) => {
                if let Some(target) = st.symlink_target {
                    let bytes = target.as_bytes();
                    let n = bytes.len().min(bufsize);
                    if self.vm.guest_write_bytes(buf_va, &bytes[..n]) {
                        self.set_bsd_ok(n as u64);
                    } else {
                        self.set_bsd_err(EFAULT);
                    }
                } else {
                    self.set_bsd_err(EINVAL);
                }
            }
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn sys_stat_path(
        &mut self,
        dirfd: i32,
        path_va: u64,
        stat_va: u64,
        follow: bool,
        real_dev: bool,
    ) {
        let (base_dir, raw_path) = match self.at_path(dirfd, path_va) {
            Ok(args) => args,
            Err(e) => return self.set_bsd_err(e),
        };
        match self.path_metadata(&base_dir, &raw_path, follow) {
            Ok(st) => {
                let buf = encode_stat64(&st, real_dev, self.vfs.directory_mtime(&st));
                if self.vm.guest_write_bytes(stat_va, &buf) {
                    self.set_bsd_ok(0);
                } else {
                    self.set_bsd_err(EFAULT);
                }
            }
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn sys_fstat(&mut self, fd: i32, stat_va: u64, real_dev: bool) {
        let st = match self.fds.get(&fd) {
            None => {
                self.set_bsd_err(EBADF);
                return;
            }
            Some(entry) => match &entry.kind {
                FdKind::File { .. }
                | FdKind::Shm { .. }
                | FdKind::Dir { .. }
                | FdKind::FsEvents(..)
                | FdKind::Disk(..)
                | FdKind::Console(_) => match entry.stat() {
                    Ok(st) => st,
                    Err(e) => return self.set_bsd_err(e),
                },
                _ => GuestStat {
                    canonical_path: "/dev/null".into(),
                    host_path: None,
                    dev: 1,
                    ino: (fd as u64) + 1,
                    mode: if matches!(entry.kind, FdKind::Pipe(_)) {
                        0o010600
                    } else {
                        0o020666
                    },
                    uid: 0,
                    gid: 0,
                    size: 0,
                    birth_time: None,
                    bsd_flags: 0,
                    symlink_target: None,
                },
            },
        };
        let buf = encode_stat64(&st, real_dev, self.vfs.directory_mtime(&st));
        if self.vm.guest_write_bytes(stat_va, &buf) {
            self.set_bsd_ok(0);
        } else {
            self.set_bsd_err(EFAULT);
        }
    }

    fn sys_getdirentries64(&mut self, fd: i32, buf_va: u64, bufsize: usize, basep_va: u64) {
        let Some(FdEntry {
            kind: FdKind::Dir {
                entries, offset, ..
            },
            ..
        }) = self.fds.get_mut(&fd)
        else {
            self.set_bsd_err(EBADF);
            return;
        };

        let mut out = Vec::new();
        while *offset < entries.len() {
            let e = &entries[*offset];
            let name_bytes = e.name.as_bytes();
            // struct dirent (64-bit ino, Darwin):
            //  0: d_ino (u64)
            //  8: d_seekoff (u64)
            // 16: d_reclen (u16)
            // 18: d_namlen (u16)
            // 20: d_type (u8)
            // 21: d_name[namlen + 1], padded to 8-byte alignment
            let raw_len = 21 + name_bytes.len() + 1;
            let reclen = (raw_len + 7) & !7;
            if out.len() + reclen > bufsize {
                if out.is_empty() {
                    self.set_bsd_err(EINVAL);
                    return;
                }
                break;
            }
            let start = out.len();
            out.resize(start + reclen, 0);
            out[start..start + 8].copy_from_slice(&e.ino.to_le_bytes());
            out[start + 8..start + 16].copy_from_slice(&((*offset as u64) + 1).to_le_bytes());
            out[start + 16..start + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
            out[start + 18..start + 20].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out[start + 20] = e.d_type;
            out[start + 21..start + 21 + name_bytes.len()].copy_from_slice(name_bytes);
            *offset += 1;
        }
        let next_pos = *offset as u64;
        if basep_va != 0 {
            self.vm.write_u64(basep_va, next_pos);
        }
        if !out.is_empty() && !self.vm.guest_write_bytes(buf_va, &out) {
            self.set_bsd_err(EFAULT);
            return;
        }
        self.set_bsd_ok(out.len() as u64);
    }

    fn sys_fsgetpath(
        &mut self,
        buf_va: u64,
        bufsize: usize,
        fsid_va: u64,
        objid: u64,
        options: u32,
    ) {
        const NO_FIRMLINK: u32 = 0x80;
        const REAL_FSID: u32 = 0x200;
        if options & !(NO_FIRMLINK | REAL_FSID) != 0 {
            return self.set_bsd_err(EINVAL);
        }
        let mut fsid = [0; 8];
        if !self.vm.guest_read_bytes(fsid_va, &mut fsid) {
            return self.set_bsd_err(EFAULT);
        }
        let dev = u32::from_le_bytes(fsid[..4].try_into().unwrap());
        let path = self
            .vfs
            .path_for_fsid(dev, objid, options & REAL_FSID != 0)
            .map(|(dev, path)| {
                if options & NO_FIRMLINK != 0 {
                    crate::vfs::path_without_firmlink(dev, path)
                } else {
                    path.to_owned()
                }
            });
        match path {
            Some(p) => {
                let mut bytes = p.into_bytes();
                bytes.push(0);
                if bytes.len() > bufsize {
                    self.set_bsd_err(ERANGE);
                    return;
                }
                if self.vm.guest_write_bytes(buf_va, &bytes) {
                    self.set_bsd_ok(bytes.len() as u64);
                } else {
                    self.set_bsd_err(EFAULT);
                }
            }
            None => self.set_bsd_err(ENOENT),
        }
    }

    fn sys_mmap(&mut self, addr: u64, len: u64, prot: u32, flags: u32, fd: i32, offset: u64) {
        if len == 0 {
            self.set_bsd_err(EINVAL);
            return;
        }
        let fixed = (flags & MAP_FIXED) != 0;
        let anon = (flags & MAP_ANON) != 0 || fd < 0;

        if anon {
            let res = if fixed {
                self.vm
                    .map_anon_fixed(addr, len, prot, PROT_READ | PROT_WRITE | PROT_EXEC)
            } else {
                self.vm.map_anon(addr, len, prot, false)
            };
            match res {
                Ok(va) => {
                    self.trace_vm_event("mmap-anon", va, len, Some(Ok(va)));
                    self.set_bsd_ok(va)
                }
                Err(_) => {
                    self.trace_vm_event("mmap-anon", addr, len, Some(Err(ENOMEM)));
                    self.set_bsd_err(ENOMEM)
                }
            }
            return;
        }

        if let Some(FdEntry {
            kind: FdKind::Shm { file, .. },
            flags: access,
            ..
        }) = self.fds.get(&fd)
        {
            if flags & 3 != 1 {
                return self.set_bsd_err(EINVAL);
            }
            let max_prot = if access & 3 == 2 {
                PROT_READ | PROT_WRITE
            } else {
                PROT_READ
            };
            if prot & !max_prot != 0 {
                return self.set_bsd_err(EACCES);
            }
            let Ok(mapping) = crate::shared::SharedMapping::from_file(file) else {
                return self.set_bsd_err(EINVAL);
            };
            let address = if fixed {
                Some(addr)
            } else {
                self.vm.find_free_range(len, addr, false)
            };
            let Some(base) = address else {
                return self.set_bsd_err(ENOMEM);
            };
            return match self
                .vm
                .map_shared_fixed(mapping.into(), base, len, offset, prot, max_prot)
            {
                Ok(va) => {
                    self.trace_vm_event("mmap-shared", va, len, Some(Ok(va)));
                    self.set_bsd_ok(va)
                }
                Err(_) => {
                    self.trace_vm_event("mmap-shared", base, len, Some(Err(EINVAL)));
                    self.set_bsd_err(EINVAL)
                }
            };
        }
        let Some(FdEntry {
            kind: FdKind::File {
                file, guest_path, ..
            },
            flags,
            ..
        }) = self.fds.get(&fd)
        else {
            self.set_bsd_err(EBADF);
            return;
        };
        if flags & 3 == 1 {
            return self.set_bsd_err(EACCES);
        }
        let Ok(file) = file.try_clone() else {
            return self.set_bsd_err(EBADF);
        };
        let Ok(mf) = MappedFile::from_file(file, guest_path) else {
            self.set_bsd_err(EEXIST);
            return;
        };
        let target_va = if fixed {
            addr
        } else {
            match self.vm.find_free_range(len, addr, false) {
                Some(va) => va,
                None => {
                    self.set_bsd_err(ENOMEM);
                    return;
                }
            }
        };
        let cow = (prot & PROT_WRITE) != 0;
        match self.vm.map_file_fixed(
            target_va,
            len,
            mf,
            offset,
            prot,
            PROT_READ | PROT_WRITE | PROT_EXEC,
            cow,
        ) {
            Ok(va) => {
                self.trace_vm_event("mmap-file", va, len, Some(Ok(va)));
                self.set_bsd_ok(va)
            }
            Err(_) => {
                self.trace_vm_event("mmap-file", target_va, len, Some(Err(ENOMEM)));
                self.set_bsd_err(ENOMEM)
            }
        }
    }

    fn sys_sysctl(
        &mut self,
        name_va: u64,
        namelen: usize,
        oldp: u64,
        oldlenp: u64,
        newp: u64,
        newlen: usize,
    ) {
        if namelen == 0 || namelen > 16 {
            self.set_bsd_err(EINVAL);
            return;
        }
        let mut mib = Vec::with_capacity(namelen);
        for i in 0..namelen {
            let Some(v) = self.vm.read_u32(name_va + (i * 4) as u64) else {
                self.set_bsd_err(EFAULT);
                return;
            };
            mib.push(v as i32);
        }

        // sysctl.name2oid = [0, 3]
        if mib.len() >= 2 && mib[0] == 0 && mib[1] == 3 {
            let key = self
                .vm
                .read_cstring(newp, newlen.min(256))
                .unwrap_or_default();
            if self.trace_syscalls {
                eprintln!("[wsm] sysctl name2oid key='{key}'");
            }
            if let Some(oid) = sysctl_name_to_oid(&key) {
                let bytes: Vec<u8> = oid.iter().flat_map(|x| x.to_le_bytes()).collect();
                self.write_sysctl_out(oldp, oldlenp, &bytes);
            } else {
                self.set_bsd_err(ENOENT);
            }
            return;
        }
        if self.trace_syscalls {
            eprintln!("[wsm] sysctl mib={mib:?}");
        }

        self.query_sysctl(&mib, oldp, oldlenp);
    }

    fn query_sysctl(&mut self, mib: &[i32], oldp: u64, oldlenp: u64) {
        let bytes = match mib {
            [4, 17, 0, family, kind @ (3 | 6), index] => {
                Some(net::interfaces(*family, *kind == 6, *index))
            }
            // CTL_KERN (1)
            [1, 1] => Some(b"Darwin\0".to_vec()), // kern.ostype
            [1, 2] => Some(b"26.3.0\0".to_vec()), // kern.osrelease
            [1, 3] => Some(20260301u32.to_le_bytes().to_vec()), // kern.osrev
            [1, 4] => Some(b"Darwin Kernel Version 26.3.0: WSM ARM64\0".to_vec()),
            [1, 8] => Some(262144u32.to_le_bytes().to_vec()), // kern.argmax (262144)
            [1, 10] => Some(b"wsm-mac\0".to_vec()),           // kern.hostname
            // kern.hostid is a 32-bit value, initially zero until set.
            // libbsm uses it for the local console's terminal address.
            [1, 11] => Some(0u32.to_le_bytes().to_vec()),
            [1, 14, 0] | [1, 14, 0, _] => return self.sysctl_processes(oldp, oldlenp),
            [1, 21] => {
                // kern.boottime (struct timeval: 16 bytes)
                let bt_sec = (self.clock.boot_time_usec() / 1_000_000) as i64;
                let mut b = [0u8; 16];
                b[0..8].copy_from_slice(&bt_sec.to_le_bytes());
                Some(b.to_vec())
            }
            [1, 65] => Some(b"26C62\0".to_vec()), // kern.osversion
            [99, 20] => Some((threads::MAX_THREADS as u32).to_le_bytes().to_vec()),
            // CTL_HW (6)
            [6, 1] => Some(b"arm64\0".to_vec()), // hw.machine
            [6, 2] => Some(b"MacBookAir10,1\0".to_vec()), // hw.model
            [6, 3] | [6, 25] => Some(1u32.to_le_bytes().to_vec()), // hw.ncpu / hw.activecpu
            [6, 7] => Some((GUEST_PAGE_SIZE as u32).to_le_bytes().to_vec()), // hw.pagesize
            [6, 24] => Some((8u64 * 1024 * 1024 * 1024).to_le_bytes().to_vec()), // hw.memsize
            [6, 108] => Some(64u32.to_le_bytes().to_vec()), // hw.cachelinesize
            // Synthetic OIDs for named queries
            [1, 38] => Some(b"\0".to_vec()), // kern.bootargs
            [99, 9] => self
                .ipc
                .boot_uuid()
                .map(|uuid| format!("{uuid}\0").into_bytes()),
            [99, 10] => {
                let id = Self::installation_uuid(b"WSM system UUID\0", &self.vfs.rootfs_dir);
                let uuid = wsm_fwprep::cache::dsc::format_uuid(&id);
                Some(format!("{uuid}\0").into_bytes())
            }
            [1, 6] => Some(2048u32.to_le_bytes().to_vec()),
            [1, 7] => Some(10240u32.to_le_bytes().to_vec()),
            [6, 4] => Some(1234u32.to_le_bytes().to_vec()),
            [6, 123] => Some(0x0100000cu32.to_le_bytes().to_vec()),
            [6, 124] => Some(2u32.to_le_bytes().to_vec()),
            [6, 125] => Some(b"J313AP\0".to_vec()),
            // The image and Data overlay are already mounted by the host.
            // Use the diskless boot path: no raw block device is exposed.
            [99, 6] => Some(1u32.to_le_bytes().to_vec()),
            [99, 8] => Some(0u64.to_le_bytes().to_vec()),
            [99, 7] => Some(0u32.to_le_bytes().to_vec()),
            [99, 4] => Some(b"27.3\0".to_vec()),
            [99, 5] => Some(b"macOS\0".to_vec()),
            [99, 3] => Some(0u32.to_le_bytes().to_vec()),
            [99, 1] => Some(0u32.to_le_bytes().to_vec()), // vm.malloc_ranges -> 0 (disabled)
            [99, 2] => Some(0u32.to_le_bytes().to_vec()), // security.mac.amfi.developer_mode_status
            _ => None,
        };

        match bytes {
            Some(b) => self.write_sysctl_out(oldp, oldlenp, &b),
            None => self.set_bsd_err(ENOENT),
        }
    }

    fn sys_sysctlbyname(
        &mut self,
        name_va: u64,
        name_len: usize,
        oldp: u64,
        oldlenp: u64,
        _newp: u64,
        _newlen: usize,
    ) {
        let key = self
            .vm
            .read_cstring(name_va, name_len.max(1).min(256))
            .unwrap_or_default();
        match sysctl_name_to_oid(&key) {
            Some(mib) => self.query_sysctl(&mib, oldp, oldlenp),
            None => self.set_bsd_err(ENOENT),
        }
    }

    fn sysctl_processes(&mut self, oldp: u64, oldlenp: u64) {
        // Darwin LP64 user64_kinfo_proc. A sizing call allows five extra
        // processes (KERN_PROCSLOP) to start before the caller copies out.
        const RECORD: usize = 648;
        let Some(capacity) = self.vm.read_u64(oldlenp) else {
            return self.set_bsd_err(EFAULT);
        };
        let processes = match self.ipc.processes() {
            Ok(snapshot) => snapshot,
            Err(e) => return self.set_bsd_err(e),
        };
        if oldp == 0 {
            let needed = (processes.len() + 5) * RECORD;
            if !self.vm.write_u64(oldlenp, needed as u64) {
                return self.set_bsd_err(EFAULT);
            }
            return self.set_bsd_ok(0);
        }

        // Copy whole records only. All kernel pointers stay zero.
        let count = processes.len().min(capacity as usize / RECORD);
        for (i, process) in processes[..count].iter().enumerate() {
            let mut record = [0u8; RECORD];
            record[36] = 2; // SRUN
            record[243..259].copy_from_slice(&process.comm);
            for (offset, value) in [
                (32, 4), // P_LP64
                (40, process.pid),
                (392, process.user[0]),  // e_pcred.p_ruid
                (396, process.user[2]),  // p_svuid
                (400, process.group[0]), // p_rgid
                (404, process.group[2]), // p_svgid
                (420, process.user[1]),  // e_ucred.cr_uid
                (424, 1),                // cr_ngroups and padding
                (428, process.group[1]), // cr_groups[0]
                (560, process.parent),
                (564, process.pgid),
                (572, u32::MAX), // e_tdev = NODEV
            ] {
                record[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            let Some(out) = oldp.checked_add((i * RECORD) as u64) else {
                return self.set_bsd_err(EFAULT);
            };
            if !self.vm.guest_write_bytes(out, &record) {
                return self.set_bsd_err(EFAULT);
            }
        }
        if !self.vm.write_u64(oldlenp, (count * RECORD) as u64) {
            self.set_bsd_err(EFAULT);
        } else if count < processes.len() {
            self.set_bsd_err(ENOMEM);
        } else {
            self.set_bsd_ok(0);
        }
    }

    fn write_sysctl_out(&mut self, oldp: u64, oldlenp: u64, data: &[u8]) {
        if oldp == 0 {
            if oldlenp != 0 {
                self.vm.write_u64(oldlenp, data.len() as u64);
            }
            self.set_bsd_ok(0);
            return;
        }
        let cap = if oldlenp != 0 {
            self.vm.read_u64(oldlenp).unwrap_or(0) as usize
        } else {
            data.len()
        };
        let to_copy = data.len().min(cap);
        if to_copy > 0 {
            self.vm.guest_write_bytes(oldp, &data[..to_copy]);
        }
        if oldlenp != 0 {
            self.vm.write_u64(oldlenp, data.len() as u64);
        }
        if cap < data.len() {
            self.set_bsd_err(ENOMEM);
        } else {
            self.set_bsd_ok(0);
        }
    }

    fn sys_proc_info(
        &mut self,
        callnum: u32,
        pid: i32,
        flavor: u32,
        _arg: u64,
        buf_va: u64,
        bufsize: usize,
    ) {
        // PROC_INFO_CALL_SET_DYLD_INFO. dyld switches to the shared-cache
        // copy and eventually makes its bootstrap mapping inaccessible.
        if callnum == 15 {
            if pid as u32 != self.ipc.pid() {
                return self.set_bsd_err(EPERM);
            }
            let base = align_down_16k(buf_va);
            let Some(end) = buf_va.checked_add(bufsize as u64).filter(|&v| v <= crate::vm::GUEST_VA_MAX) else {
                return self.set_bsd_err(EFAULT);
            };
            if bufsize == 0 || self.vm.entry_protection(base, crate::vm::align_up_16k(end) - base).unwrap_or(0) & PROT_READ == 0 {
                return self.set_bsd_err(EFAULT);
            }
            self.loaded.dyld_all_image_infos = buf_va;
            self.loaded.dyld_all_image_infos_size = bufsize as u64;
            return self.set_bsd_ok(0);
        }
        if callnum == 7 {
            // PROC_INFO_CALL_TERMINATE returns the signal sent. Without
            // dirty tracking, XNU requests normal termination via SIGTERM.
            if pid <= 0 {
                return self.set_bsd_err(EINVAL);
            }
            if pid as u32 == self.ipc.pid() {
                return self.set_bsd_err(EPERM);
            }
            return match self.ipc.terminate_process(pid as u32, SIGTERM) {
                Ok(()) => self.set_bsd_ok(SIGTERM.into()),
                Err(errno) => self.set_bsd_err(errno),
            };
        }
        if callnum == 2 && flavor == 20 {
            if bufsize < 40 {
                return self.set_bsd_err(ENOMEM);
            }
            if !self.vm.guest_write_bytes(buf_va, &[0; 40]) {
                return self.set_bsd_err(EFAULT);
            }
            return self.set_bsd_ok(40);
        }
        if callnum == 2 && matches!(flavor, 3 | 11 | 13 | 17 | 18) {
            let (path, parent, group) = if pid as u32 == self.ipc.pid() {
                (
                    self.loaded.canonical_exe_path.clone(),
                    if pid == 1 { 0 } else { self.ppid },
                    self.pgid,
                )
            } else if let Some(image) = self.ipc.image(pid as u32) {
                image
            } else {
                return self.set_bsd_err(3);
            };
            let mut info = [0u8; 192];
            for (offset, value) in [
                (0, 0x10),
                (4, 2),
                (12, pid as u32),
                (16, parent),
                (
                    96,
                    if pid as u32 == self.ipc.pid() {
                        self.fds.len() as u32
                    } else {
                        0
                    },
                ),
                (100, group),
            ] {
                info[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            let name = path.rsplit('/').next().unwrap_or("").as_bytes();
            for (offset, limit) in [(48, 15), (64, 31)] {
                let n = name.len().min(limit);
                info[offset..offset + n].copy_from_slice(&name[..n]);
            }
            info[152..160].copy_from_slice(&(pid as u64).to_le_bytes());
            info[160..168].copy_from_slice(&(parent as u64).to_le_bytes());
            info[168..172].copy_from_slice(&1u32.to_le_bytes());
            let mut short = [0u8; 64];
            short[..8].copy_from_slice(&info[12..20]);
            short[8..12].copy_from_slice(&group.to_le_bytes());
            short[12..16].copy_from_slice(&info[4..8]);
            short[16..32].copy_from_slice(&info[48..64]);
            short[32..36].copy_from_slice(&info[..4]);
            let mut path_bytes = path.into_bytes();
            path_bytes.push(0);
            let result = match flavor {
                3 => &info[..136],
                11 => &path_bytes[..],
                13 => &short[..],
                17 => &info[136..],
                _ => &info[..],
            };
            if bufsize < result.len() {
                return self.set_bsd_err(ENOMEM);
            }
            if !self.vm.guest_write_bytes(buf_va, result) {
                return self.set_bsd_err(EFAULT);
            }
            return self.set_bsd_ok(result.len() as u64);
        }
        if callnum == 2 {
            if buf_va != 0 && bufsize > 0 {
                let zeros = vec![0u8; bufsize.min(4096)];
                self.vm.guest_write_bytes(buf_va, &zeros);
            }
            self.set_bsd_ok(0);
        } else {
            self.set_bsd_ok(0);
        }
    }
}

/// Encode Darwin ARM64 `struct stat64` (144 bytes).
pub fn encode_darwin_stat64(st: &GuestStat) -> [u8; 144] {
    encode_stat64(st, false, None)
}

fn encode_stat64(
    st: &GuestStat,
    real_dev: bool,
    modified: Option<std::time::SystemTime>,
) -> [u8; 144] {
    let mut b = [0u8; 144];
    let dev = if real_dev {
        st.dev
    } else {
        st.logical_device()
    };
    b[0..4].copy_from_slice(&dev.to_le_bytes()); // st_dev
    b[4..6].copy_from_slice(&st.mode.to_le_bytes()); // st_mode
    b[6..8].copy_from_slice(&1u16.to_le_bytes()); // st_nlink
    b[8..16].copy_from_slice(&st.ino.to_le_bytes()); // st_ino
    b[16..20].copy_from_slice(&st.uid.to_le_bytes()); // st_uid
    b[20..24].copy_from_slice(&st.gid.to_le_bytes()); // st_gid
    let rdev: u32 = match st.canonical_path.as_str() {
        "/dev/disk1s1" => crate::vfs::GUEST_DEV_DATA,
        "/dev/rdisk1s1" => 0x0e00_0002,
        "/dev/disk3" => 0x0100_0003,
        "/dev/rdisk3" => 0x0e00_0003,
        "/dev/disk4" => 0x0100_0004,
        "/dev/rdisk4" => 0x0e00_0004,
        "/dev/disk4s1" => 0x0100_0005,
        "/dev/rdisk4s1" => 0x0e00_0005,
        _ => 0,
    };
    b[24..28].copy_from_slice(&rdev.to_le_bytes()); // st_rdev
    b[48..64].copy_from_slice(&encode_timespec(modified));
    b[80..96].copy_from_slice(&encode_birth_time(st));
    b[96..104].copy_from_slice(&st.size.to_le_bytes()); // st_size
    let blocks = st.size.div_ceil(512);
    b[104..112].copy_from_slice(&blocks.to_le_bytes()); // st_blocks
    b[112..116].copy_from_slice(&(GUEST_PAGE_SIZE as u32).to_le_bytes()); // st_blksize
    b[116..120].copy_from_slice(&st.bsd_flags.to_le_bytes()); // st_flags
    b
}

fn encode_birth_time(st: &GuestStat) -> [u8; 16] {
    encode_timespec(st.birth_time)
}

fn encode_timespec(time: Option<std::time::SystemTime>) -> [u8; 16] {
    let mut bytes = [0; 16];
    if let Some(time) = time {
        let nanos = match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(delta) => delta.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        let seconds = nanos.div_euclid(1_000_000_000) as i64;
        let remainder = nanos.rem_euclid(1_000_000_000) as i64;
        bytes[..8].copy_from_slice(&seconds.to_le_bytes());
        bytes[8..].copy_from_slice(&remainder.to_le_bytes());
    }
    bytes
}

fn sysctl_name_to_oid(name: &str) -> Option<Vec<i32>> {
    match name {
        "kern.netboot" => Some(vec![99, 6]),
        "security.mac.lockdown_mode_state_public" => Some(vec![99, 8]),
        "hw.mempath" => Some(vec![99, 7]),
        "kern.bootargs" => Some(vec![1, 38]),
        "kern.bootsessionuuid" => Some(vec![99, 9]),
        "kern.bootuuid" => Some(vec![99, 10]),
        "kern.maxproc" => Some(vec![1, 6]),
        "kern.maxfiles" => Some(vec![1, 7]),
        "kern.osproductversion" => Some(vec![99, 4]),
        "hw.osenvironment" => Some(vec![99, 5]),
        "hw.byteorder" => Some(vec![6, 4]),
        "hw.cputype" => Some(vec![6, 123]),
        "hw.cpusubtype" => Some(vec![6, 124]),
        "hw.target" => Some(vec![6, 125]),
        "kern.initproc_spawned" => Some(vec![99, 3]),
        "kern.ostype" => Some(vec![1, 1]),
        "kern.osrelease" => Some(vec![1, 2]),
        "kern.osrev" => Some(vec![1, 3]),
        "kern.version" => Some(vec![1, 4]),
        "kern.argmax" => Some(vec![1, 8]),
        "kern.hostname" => Some(vec![1, 10]),
        "kern.hostid" => Some(vec![1, 11]),
        "kern.proc.all" => Some(vec![1, 14, 0]),
        "kern.boottime" => Some(vec![1, 21]),
        "kern.osversion" => Some(vec![1, 65]),
        "hw.machine" => Some(vec![6, 1]),
        "hw.model" | "hw.product" => Some(vec![6, 2]),
        "hw.ncpu" | "hw.physicalcpu" | "hw.logicalcpu" | "hw.physicalcpu_max"
        | "hw.logicalcpu_max" => Some(vec![6, 3]),
        "hw.pagesize" | "vm.pagesize" => Some(vec![6, 7]),
        "hw.memsize" => Some(vec![6, 24]),
        "hw.activecpu" => Some(vec![6, 25]),
        "kern.wq_max_threads" => Some(vec![99, 20]),
        "hw.cachelinesize" => Some(vec![6, 108]),
        "vm.malloc_ranges" => Some(vec![99, 1]),
        "security.mac.amfi.developer_mode_status" => Some(vec![99, 2]),
        _ => None,
    }
}
