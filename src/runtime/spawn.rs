//! Darwin LP64 posix_spawn / execve. Stage file actions before replacing the image.
use super::*;
use crate::ipc::{PortActions, SpawnTicket};
use files::FdSnapshot;
use serde::{Deserialize, Serialize};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::process::{Command, Stdio};
use std::time::Duration;

const SETEXEC: u16 = 0x40;
const CLOEXEC_DEFAULT: u16 = 0x4000;
const ACTION_SIZE: u64 = 1040;
const ECHILD: i32 = 10;
const E2BIG: i32 = 7;
const ENOEXEC: i32 = 8;

pub(super) enum Child {
    Worker(std::process::Child),
    Fork(std::thread::JoinHandle<i32>),
    Exited(i32),
}

impl Child {
    pub(super) fn try_wait(&mut self) -> io::Result<Option<i32>> {
        match self {
            Self::Worker(worker) => Ok(worker.try_wait()?.map(|s| s.code().unwrap_or(1))),
            Self::Exited(code) => Ok(Some(*code)),
            Self::Fork(thread) if !thread.is_finished() => Ok(None),
            Self::Fork(_) => {
                let Self::Fork(thread) = std::mem::replace(self, Self::Exited(1)) else {
                    unreachable!()
                };
                let code = thread.join().unwrap_or(1);
                *self = Self::Exited(code);
                Ok(Some(code))
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Start {
    boot_priority: bool,
    firmware: Option<crate::vfs::InheritedIndex>,
    zero_table: Option<usize>,
    nice: i32,
    umask: u32,
    io_policy: BTreeMap<u32, u32>,
    credentials: crate::ipc::Credentials,
    supplementary_groups: Vec<u32>,
    ticket: SpawnTicket,
    cwd: String,
    program: String,
    argv: Vec<String>,
    env: Vec<String>,
    descriptors: BTreeMap<i32, (FdSnapshot, Option<usize>)>,
    sandboxed: bool,
    trace: bool,
    trace_exec: bool,
}

/// argv/envp travel through a private pipe, never through the host environment.
/// The first four bytes on stdout acknowledge loading before any guest code runs.
pub fn run_child() -> Result<i32, String> {
    let runtime = std::env::args_os().nth(2).ok_or("missing runtime")?;
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(8 << 20)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.is_empty() {
        // The parent closed an unused standby worker before submitting a job.
        return Ok(0);
    }
    let start: Start = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    drop(bytes);
    if start.boot_priority {
        graphics_priority(start.argv.get(1).map(String::as_str).unwrap_or_default());
    }
    let mut child = DarwinProcess::from_argv(
        // SAFETY: the private spawn pipe supplies a fresh read-only
        // DuplicateHandle of the parent's untouched zero section.
        unsafe { VmSpace::for_worker(start.zero_table) },
        GuestVfs::open_worker(runtime.as_ref(), start.firmware)?,
        &start.cwd,
        &start.program,
        &start.argv,
        &start.env,
        false,
        start.trace,
    )?;
    child.boot_priority = start.boot_priority;
    child.trace_exec = start.trace_exec;
    child.sandboxed = start.sandboxed;
    child.nice = start.nice;
    child.umask = start.umask;
    child.io_policy = start.io_policy;
    child.credentials = start.credentials;
    child.supplementary_groups = start.supplementary_groups;
    child
        .ipc
        .credentials(start.credentials)
        .map_err(|_| "inherit credentials")?;
    child.ppid = child
        .ipc
        .inherit_ports(start.ticket)
        .map_err(|_| "missing session spawn handoff".to_owned())?;
    child.credentials.audit = child
        .ipc
        .audit(crate::ipc::AuditRequest::Current)
        .map_err(|_| "inherit audit session")?;
    child
        .ipc
        .set_image(&child.loaded.canonical_exe_path, child.ppid, child.pgid);
    child.fds.clear();
    for (fd, (snapshot, raw)) in start.descriptors {
        // Parent created a distinct, owned duplicate in this process per file.
        let file = raw.map(|h| unsafe { File::from_raw_handle(h as _) });
        let entry = child
            .import_handle(snapshot, file)
            .map_err(|e| format!("inherit fd {fd}: errno {e}"))?;
        child.fds.insert(fd, entry);
    }
    let mut out = io::stdout().lock();
    out.write_all(&child.ipc.pid().to_le_bytes())
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())?;
    drop(out);
    let result = child.run();
    if child.loaded.canonical_exe_path == crate::ipc::SETUP_SPRINGBOARD {
        let code = result.as_ref().copied().unwrap_or(-1);
        if code != 0 {
            eprintln!("[wsm] SetupAssistantSpringboard exited with status {code}");
        }
        child.ipc.setup_exit(code);
    }
    if child.trace_exec {
        eprintln!(
            "[wsm] exit pid={} path={} status={:?}",
            child.ipc.pid(),
            child.loaded.canonical_exe_path,
            result.as_ref().ok()
        );
    }
    result
}

// A full Aqua boot faults in hundreds of daemons' startup code. Make those
// pages cheaper for Windows to reclaim than the active desktop's working
// set. This is a per-thread hint. Reapply it after exec in either direction.
fn graphics_memory_priority(interactive: bool) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, MEMORY_PRIORITY_BELOW_NORMAL, MEMORY_PRIORITY_INFORMATION,
        MEMORY_PRIORITY_NORMAL, SetThreadInformation, ThreadMemoryPriority,
    };
    let info = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: if interactive {
            MEMORY_PRIORITY_NORMAL
        } else {
            MEMORY_PRIORITY_BELOW_NORMAL
        },
    };
    // SAFETY: the call reads only this fixed-size record, synchronously.
    unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadMemoryPriority,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        );
    }
}

// Process-local worker thread only. Once login starts, use the actual
// executable image rather than the proxy's initial service label.
fn graphics_priority(label: &str) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        THREAD_PRIORITY_BELOW_NORMAL,
    };
    let priority = if matches!(
        label,
        "com.apple.launchd"
            | "com.apple.WindowServer"
            | "com.apple.hidd"
            | "com.apple.runningboardd"
            | "com.apple.opendirectoryd"
            | "com.apple.cfprefsd.xpc.daemon"
            | "com.apple.notifyd"
            | "com.apple.authd"
            | "com.apple.lsd"
            | "com.apple.coreservices.launchservicesd"
            | "com.apple.coreservices.appleevents"
            | "com.apple.securityd"
            | "com.apple.distnoted.xpc.daemon"
            | "com.apple.coremedia.videodecoder"
            | "com.apple.CoreAuthentication.daemon"
            | "com.apple.storagekitd"
    ) || label.starts_with("com.apple.security.agent.login.")
        || label.starts_with("com.apple.loginwindow.")
    {
        THREAD_PRIORITY_ABOVE_NORMAL
    } else {
        THREAD_PRIORITY_BELOW_NORMAL
    };
    graphics_memory_priority(priority == THREAD_PRIORITY_ABOVE_NORMAL);
    unsafe {
        SetThreadPriority(GetCurrentThread(), priority);
    }
}

impl DarwinProcess {
    pub(super) fn desktop_priority(&self) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };
        if crate::session::worker_cache().is_none() {
            return;
        }
        let path = self.loaded.canonical_exe_path.as_str();
        // WindowServer consults LaunchServices and RunningBoard synchronously
        // during input routing. Keep these providers and the system GUI apps
        // responsive while many other services translate their startup code.
        let interactive = crate::session::desktop_service(path)
            || path.starts_with("/System/Applications/") && path.contains(".app/Contents/MacOS/");
        let priority = if interactive && self.vfs.data_overlay_host_path(path).is_none() {
            THREAD_PRIORITY_ABOVE_NORMAL
        } else {
            THREAD_PRIORITY_NORMAL
        };
        graphics_memory_priority(priority == THREAD_PRIORITY_ABOVE_NORMAL);
        // SAFETY: the pseudo handle refers to this worker's emulation thread.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
    }

    fn spawn_string(&self, ptr: u64, max: usize) -> Result<String, i32> {
        ptr.checked_add(max as u64).ok_or(EFAULT)?;
        let value = self.vm.read_cstring(ptr, max).ok_or(EFAULT)?;
        if value.len() >= max {
            return Err(E2BIG);
        }
        Ok(value)
    }

    fn spawn_vector(&self, mut ptr: u64, remaining: &mut usize) -> Result<Vec<String>, i32> {
        let mut strings = vec![];
        while ptr != 0 {
            let addr = self.vm.read_u64(ptr).ok_or(EFAULT)?;
            if addr == 0 {
                break;
            }
            let value = self.spawn_string(addr, *remaining)?;
            *remaining = remaining.checked_sub(value.len() + 9).ok_or(E2BIG)?;
            strings.push(value);
            ptr = ptr.checked_add(8).ok_or(EFAULT)?;
        }
        Ok(strings)
    }

    fn port_actions(&self, desc: u64) -> Result<PortActions, i32> {
        let mut actions = PortActions::default();
        if desc == 0 {
            return Ok(actions);
        }
        desc.checked_add(48).ok_or(EFAULT)?;
        let size = self.vm.read_u64(desc + 32).ok_or(EFAULT)?;
        if size == 0 {
            return Ok(actions);
        }
        if size < 8 {
            return Err(EINVAL);
        }
        let base = self.vm.read_u64(desc + 40).ok_or(EFAULT)?;
        base.checked_add(size).ok_or(EFAULT)?;
        let count = self.vm.read_u32(base + 4).ok_or(EFAULT)? as u64;
        if count > 10240 || 8 + count * 24 > size {
            return Err(EINVAL);
        }
        let mut registered = 0;
        for i in 0..count {
            let at = base + 8 + i * 24;
            let kind = self.vm.read_u32(at).ok_or(EFAULT)?;
            let name = self.vm.read_u32(at + 8).ok_or(EFAULT)?;
            let which = self.vm.read_u32(at + 20).ok_or(EFAULT)?;
            if self.trace_syscalls {
                eprintln!("[wsm] spawn port kind={kind} which={which} name={name:#x}");
            }
            match kind {
                0 => actions.special.push((which, name)),
                // XNU fills the three slots in occurrence order. Any
                // remaining slots are cleared when the array is replaced.
                4 if registered < 3 => {
                    actions.registered.get_or_insert([0; 3])[registered] = name;
                    registered += 1;
                }
                2 => actions.audit.push(name), // PSPA_AU_SESSION
                // Copyin only. Exceptions, importance donation
                // and pointer-authentication policies aren't implemented yet.
                1 | 3 | 5 => actions.validate.push(name),
                _ => return Err(EINVAL),
            }
        }
        Ok(actions)
    }

    fn spawn_requests_sandbox(&self, desc: u64) -> bool {
        if desc == 0 {
            return false;
        }
        let (Some(size), Some(ptr)) = (self.vm.read_u64(desc + 48), self.vm.read_u64(desc + 56))
        else {
            return false;
        };
        if size < 8 || ptr == 0 {
            return false;
        }
        let Some(count) = self.vm.read_u32(ptr + 4).map(u64::from) else {
            return false;
        };
        // struct _ps_mac_policy_extension { char policyname[128]; uint64_t datalen; uint64_t datap; }
        let stride = 0x90u64;
        if count == 0 || count > 64 || 8 + count * stride > size {
            return false;
        }
        (0..count)
            .any(|i| self.vm.read_cstring(ptr + 8 + i * stride, 128).as_deref() == Some("Sandbox"))
    }

    fn file_actions(
        &mut self,
        desc: u64,
        cwd: &mut String,
        fds: &mut BTreeMap<i32, FdEntry>,
    ) -> Result<u16, i32> {
        if desc == 0 {
            return Ok(0);
        }
        desc.checked_add(32).ok_or(EFAULT)?;
        let read = |offset| self.vm.read_u64(desc + offset).ok_or(EFAULT);
        let attr_size = read(0)?;
        let attr = read(8)?;
        let size = read(16)?;
        let actions = read(24)?;
        let flags = if attr_size == 0 {
            0
        } else {
            if attr_size < 2 {
                return Err(EINVAL);
            }
            let mut b = [0; 2];
            if !self.vm.read_bytes(attr, &mut b) {
                return Err(EFAULT);
            }
            u16::from_le_bytes(b)
        };
        if flags & CLOEXEC_DEFAULT != 0 {
            for entry in fds.values_mut() {
                entry.cloexec = true;
            }
        }
        if size == 0 {
            return Ok(flags);
        }
        actions.checked_add(size).ok_or(EFAULT)?;
        if size < 8 {
            return Err(EINVAL);
        }
        let count = self.vm.read_u32(actions + 4).ok_or(EFAULT)? as u64;
        if count > 10240 || count * ACTION_SIZE + 8 > size {
            return Err(EINVAL);
        }
        for i in 0..count {
            let a = actions + 8 + i * ACTION_SIZE;
            let word = |offset| self.vm.read_u32(a + offset).ok_or(EFAULT);
            let kind = word(0)?;
            let fd = word(4)? as i32;
            if !matches!(kind, 4 | 5) && !(0..10240).contains(&fd) {
                return Err(EBADF);
            }
            match kind {
                0 => {
                    let path = self.spawn_string(a + 14, 1024)?;
                    let file = self.open_fd_with_mode(cwd, &path, word(8)?, word(12)? & 0xffff)?;
                    fds.insert(fd, file);
                }
                1 => {
                    fds.remove(&fd).ok_or(EBADF)?;
                }
                2 | 4 => {
                    let new = word(8)? as i32;
                    if !(0..10240).contains(&new) {
                        return Err(EBADF);
                    }
                    let file = if kind == 2 {
                        fds.get(&fd).ok_or(EBADF)?.duplicate()?
                    } else {
                        self.fileport_fd(fd as u32)?
                    };
                    fds.insert(new, file);
                }
                3 => fds.get_mut(&fd).ok_or(EBADF)?.cloexec = false,
                5 => {
                    let st = self.vfs.stat(cwd, &self.spawn_string(a + 8, 1024)?, true)?;
                    if st.mode & S_IFMT != S_IFDIR {
                        return Err(ENOTDIR);
                    }
                    *cwd = st.canonical_path;
                }
                6 => {
                    let FdKind::Dir { guest_path, .. } = &fds.get(&fd).ok_or(EBADF)?.kind else {
                        return Err(ENOTDIR);
                    };
                    *cwd = guest_path.clone();
                }
                _ => return Err(EINVAL),
            }
        }
        Ok(flags)
    }

    pub(super) fn sys_spawn(&mut self, num: u32, args: [u64; 5]) {
        match self.spawn_image(num, args) {
            Ok(()) if !self.exec_pending => self.set_bsd_ok(0),
            Ok(()) => (),
            Err(errno) => {
                if self.trace_syscalls {
                    eprintln!("[wsm] spawn failed errno={errno}");
                }
                self.set_bsd_err(errno)
            }
        }
    }

    fn spawn_image(&mut self, num: u32, a: [u64; 5]) -> Result<(), i32> {
        let [pidp, path, desc, args, env] = if num == 59 {
            [0, a[0], 0, a[1], a[2]]
        } else {
            a
        };
        let program = self.spawn_string(path, 1024)?;

        let mut budget = 262144;
        let argv = self.spawn_vector(args, &mut budget)?;
        let mut env = self.spawn_vector(env, &mut budget)?;
        // The early console jobs can start before OpenDirectory is ready.
        // Do not override a supplied HOME or use the pre-login agent's
        // private home for the per-user SecurityAgent.
        if self.iokit.enabled && !env.iter().any(|e| e.starts_with("HOME=")) {
            let uid = match self.credentials.user[1] {
                0 | 88 if program.ends_with("/Resources/WindowServer") => Some(88),
                92 if program.ends_with("/SecurityAgent.bundle/Contents/MacOS/SecurityAgent") => {
                    Some(92)
                }
                282 if program == "/usr/libexec/trustd" => Some(282),
                _ => None,
            };
            if let Some(uid) = uid
                && let Ok(Some(home)) = boot::prepare_user(&self.vfs, uid)
            {
                env.push(format!("HOME={home}"));
            }
        }
        let mut cwd = self.cwd.clone();
        let mut fds = BTreeMap::new();
        for (&fd, entry) in &self.fds {
            let mut copy = entry.duplicate()?;
            copy.cloexec = entry.cloexec;
            fds.insert(fd, copy);
        }
        let ports = self.port_actions(desc)?;
        let flags = self.file_actions(desc, &mut cwd, &mut fds)?;
        let sandboxed = self.sandboxed || self.spawn_requests_sandbox(desc);
        fds.retain(|_, entry| !entry.cloexec && !matches!(entry.kind, FdKind::Kqueue(_)));
        let stat = self.vfs.stat(&cwd, &program, true)?;
        if crate::vfs::vault_root(&cwd).is_some()
            || crate::vfs::vault_root(&stat.canonical_path).is_some()
            || fds.values().any(FdEntry::protects_storage)
        {
            return Err(EACCES);
        }
        if stat.mode & S_IFMT != crate::vfs::S_IFREG {
            return Err(EACCES);
        }
        if self.trace_syscalls {
            eprintln!("[wsm] spawn {program:?} flags={flags:#x}");
        }
        if num == 59 || flags & SETEXEC != 0 {
            let mut vm = self.vm.for_exec();
            let mut vfs = self.vfs.for_exec();
            // Reserve inherited identities before the loader allocates new ones.
            for entry in fds.values() {
                if let FdKind::File { stat, .. } | FdKind::Dir { stat, .. } = &entry.kind {
                    vfs.inherit_data_inode(&self.vfs, stat);
                }
            }
            let loaded =
                load_guest_process(&mut vm, &mut vfs, &self.clock, &cwd, &program, &argv, &env)
                    .map_err(|_| ENOEXEC)?;
            let join = !ports.audit.is_empty();
            self.ipc.stage_ports(None, ports).map_err(|_| EINVAL)?;
            if join {
                self.credentials.audit = self.ipc.audit(crate::ipc::AuditRequest::Current)?;
            }
            self.reset_threads();
            self.events = Default::default();
            self.ctx = ThreadContext {
                pc: loaded.entry_pc,
                sp: loaded.initial_sp,
                ..Default::default()
            };
            self.reset_iokit();
            vfs.storage_classes = signature::storage_classes(&mut vfs, &loaded);
            vfs.configure_login_wallpaper(&loaded.canonical_exe_path, || self.ipc.display_mode().ok());
            self.vfs = vfs;
            self.vm.replace_for_exec(vm);
            self.loaded = loaded;
            self.cwd = cwd;
            self.sandboxed = sandboxed;
            for old in std::mem::replace(&mut self.fds, fds).values() {
                self.release_watch(old);
            }
            self.ipc
                .set_image(&self.loaded.canonical_exe_path, self.ppid, self.pgid);
            self.exec_pending = true;
            if self.trace_exec {
                let line = format!("[wsm] exec pid={} path={program}\n", self.ipc.pid());
                let _ = io::stderr().write_all(line.as_bytes());
            }
            return Ok(());
        }
        let descriptors = fds
            .iter()
            .map(|(&fd, e)| Ok((fd, (e.snapshot()?, None))))
            .collect::<Result<_, i32>>()?;
        let mut ticket = [0; 16];
        getrandom::fill(&mut ticket).map_err(|_| 35)?;
        self.ipc
            .stage_ports(Some(ticket), ports)
            .map_err(|_| EINVAL)?;
        let start = Start {
            boot_priority: self.boot_priority
                && self.ipc.pid() == 1
                && program == "/usr/libexec/xpcproxy",
            firmware: None,
            zero_table: None,
            nice: self.nice,
            umask: self.umask,
            io_policy: self.io_policy.clone(),
            credentials: self.credentials,
            supplementary_groups: self.supplementary_groups.clone(),
            ticket,
            cwd,
            program,
            argv,
            env,
            descriptors,
            sandboxed,
            trace: self.trace_syscalls,
            trace_exec: self.trace_exec,
        };
        let result = self.launch_child(start, pidp, &fds);
        if result.is_err() {
            self.ipc.cancel_ports();
        }
        result
    }

    fn worker_command(&mut self) -> Result<Command, i32> {
        let mut exe = std::env::current_exe().map_err(|_| ENOENT)?;
        if exe
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "deps")
        {
            exe = exe.parent().unwrap().parent().unwrap().join("wsm.exe");
        }
        let mut cmd = Command::new(exe);
        self.ipc.configure_child(&mut cmd).map_err(|_| 35)?;
        if std::env::var_os("WSM_WINDOWLESS_WORKERS").is_some() {
            crate::session::hide_console(&mut cmd);
        }
        // Keep the opt-in image-scoped VM tracer available in worker
        // processes. The guest environment is deliberately serialized in
        // `Start`, so host-only diagnostics need explicit propagation here.
        if let Ok(image) = std::env::var("WSM_TRACE_IMAGE") {
            cmd.env("WSM_TRACE_IMAGE", image);
        }
        if let Some(profile) = std::env::var_os("WSM_BOOT_DIAGNOSTICS_DIR") {
            cmd.env("WSM_BOOT_DIAGNOSTICS_DIR", profile);
        }
        cmd.arg("--spawn-worker")
            .arg(&self.vfs.runtime_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        Ok(cmd)
    }

    // Overlap Windows process creation with the preceding launchd job. The
    // next worker blocks on its private stdin, without a guest task, PID,
    // ports, credentials or descriptors until launchd submits the spawn.
    // Keep the producer alive after login too. Aqua continues to launch
    // services while WindowServer is waiting for bootstrap lookups.
    pub(super) fn prepare_workers(&mut self) {
        if crate::session::worker_cache().is_none() || std::env::var_os("WSM_REIMS_DLL").is_none() {
            return;
        }
        graphics_priority("com.apple.launchd");
        self.boot_priority = true;
        let Ok(mut cmd) = self.worker_command() else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if std::thread::Builder::new()
            .name("wsm-standby".into())
            .spawn(move || {
                while let Ok(child) = cmd.spawn() {
                    if tx.send(child).is_err() {
                        break;
                    }
                }
            })
            .is_ok()
        {
            self.standby = Some(rx);
        }
    }

    fn launch_child(
        &mut self,
        mut start: Start,
        pidp: u64,
        fds: &BTreeMap<i32, FdEntry>,
    ) -> Result<(), i32> {
        if self.children.len() >= 2048 {
            return Err(35);
        }
        let mut child = match self.standby.as_ref().and_then(|rx| rx.recv().ok()) {
            Some(child) => child,
            None => self.worker_command()?.spawn().map_err(|_| 35)?,
        };
        let mut out = child.stdout.take().unwrap();
        let mut bytes = [0; 4];
        start.zero_table = self.vm.duplicate_zero_table(child.as_raw_handle());
        // Share the file position even across rename/unlink. A partial transfer
        // is unwound by terminating the child before it starts guest code.
        let inherited = start.descriptors.iter_mut().all(|(fd, (_, raw))| {
            use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let (FdKind::File { file, .. } | FdKind::Pipe(file)) = &fds[fd].kind else {
                return true;
            };
            let mut handle = std::ptr::null_mut();
            let ok = unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    file.as_raw_handle(),
                    child.as_raw_handle(),
                    &mut handle,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            *raw = Some(handle as usize);
            ok != 0
        });
        if !inherited
            || self
                .vfs
                .duplicate_index(child.as_raw_handle())
                .map(|index| start.firmware = index)
                .is_err()
            || serde_json::to_vec(&start)
                .map_err(io::Error::other)
                .and_then(|bytes| child.stdin.take().unwrap().write_all(&bytes))
                .is_err()
            || out.read_exact(&mut bytes).is_err()
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ENOEXEC);
        }
        let pid = u32::from_le_bytes(bytes);
        if std::env::var_os("WSM_BOOT_DIAGNOSTICS_DIR").is_some() {
            eprintln!("boot-child\t{pid}\t{}\t{}", child.id(), start.program);
        }
        if pidp != 0 && !self.vm.write_u32(pidp, pid) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EFAULT);
        }
        if self.trace_exec {
            let line = format!("[wsm] spawn pid={pid} path={}\n", start.program);
            let _ = io::stderr().write_all(line.as_bytes());
        }
        std::thread::spawn(move || {
            let _ = io::copy(&mut out, &mut io::stdout());
        });
        self.children.insert(pid, Child::Worker(child));
        Ok(())
    }

    pub(super) fn sys_fork(&mut self) {
        match self.fork_worker() {
            Ok((pid, child)) => {
                self.children.insert(pid, Child::Fork(child));
                self.set_bsd_ok(pid as u64);
                self.ctx.x[1] = 0;
            }
            Err(e) => {
                if self.trace_exec {
                    eprintln!("[wsm] fork failed errno={e}");
                }
                self.set_bsd_err(e);
            }
        }
    }

    // fork resumes only the calling guest thread. Each task has its own
    // Mach namespace and CPU. In particular, the child can exec while the
    // parent continues to drain the child's output pipe.
    fn fork_worker(&mut self) -> Result<(u32, std::thread::JoinHandle<i32>), i32> {
        if self.children.len() >= 2048 {
            return Err(35);
        }
        let mut descriptors = Vec::new();
        for (&fd, entry) in &self.fds {
            // Darwin kqueues aren't inherited across fork.
            if matches!(entry.kind, FdKind::Kqueue(_)) {
                continue;
            }
            let file = match &entry.kind {
                FdKind::File { file, .. } | FdKind::Pipe(file) => {
                    Some(file.try_clone().map_err(files::errno)?)
                }
                _ => None,
            };
            descriptors.push((fd, entry.snapshot()?, file, entry.cloexec));
        }
        let image = self.vm.fork_image()?;
        let mut vfs = self.vfs.for_exec();
        vfs.storage_classes.clone_from(&self.vfs.storage_classes);
        let (clock, ctx, loaded, cwd) = (
            self.clock.clone(),
            self.ctx.clone(),
            self.loaded.clone(),
            self.cwd.clone(),
        );
        let (credentials, groups) = (self.credentials, self.supplementary_groups.clone());
        let (nice, umask, pgid, sid) = (self.nice, self.umask, self.pgid, self.sid);
        let (login, policy, limits) = (
            self.login.clone(),
            self.io_policy.clone(),
            self.rlimit_control.clone(),
        );
        let (sandboxed, trace, trace_exec) = (self.sandboxed, self.trace_syscalls, self.trace_exec);
        let mut ipc = self.ipc.fork_client().map_err(|_| 35)?;
        let pid = ipc.pid();
        let mut ticket = [0; 16];
        getrandom::fill(&mut ticket).map_err(|_| 35)?;
        ipc.credentials(credentials).map_err(|_| EINVAL)?;
        self.ipc
            .stage_ports(Some(ticket), PortActions::default())
            .map_err(|_| EINVAL)?;
        let ppid = ipc.inherit_ports(ticket).map_err(|_| {
            self.ipc.cancel_ports();
            EINVAL
        })?;
        ipc.set_image(&loaded.canonical_exe_path, ppid, pgid);
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let worker = std::thread::Builder::new()
            .name(format!("guest-fork-{pid}"))
            .spawn(move || {
                let mut child = Self::from_image(
                    image(),
                    vfs,
                    clock,
                    ctx,
                    loaded,
                    cwd,
                    ipc,
                    BTreeMap::new(),
                    true,
                    trace,
                );
                child.credentials = credentials;
                child.supplementary_groups = groups;
                child.trace_exec = trace_exec;
                child.ppid = ppid;
                child.pgid = pgid;
                child.sid = sid;
                child.umask = umask;
                child.nice = nice;
                child.login = login;
                child.io_policy = policy;
                child.rlimit_control = limits;
                child.sandboxed = sandboxed;
                for (fd, snapshot, file, cloexec) in descriptors {
                    match child.import_handle(snapshot, file) {
                        Ok(mut entry) => {
                            entry.cloexec = cloexec;
                            child.fds.insert(fd, entry);
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            return 1;
                        }
                    }
                }
                child.set_bsd_ok(ppid as u64);
                child.ctx.x[1] = 1;
                if tx.send(Ok(())).is_err() {
                    return 1;
                }
                let status = child.run();
                if trace_exec {
                    eprintln!(
                        "[wsm] fork exit pid={pid} path={} status={status:?}",
                        child.loaded.canonical_exe_path
                    );
                }
                status.unwrap_or(1)
            })
            .map_err(|_| 35)?;
        rx.recv().map_err(|_| 35)??;
        if trace_exec {
            eprintln!("[wsm] fork pid={pid} ppid={ppid}");
        }
        Ok((pid, worker))
    }

    pub(super) fn sys_wait4(&mut self, requested: i32, status: u64, options: u32, usage: u64) {
        loop {
            let mut found = false;
            for (&pid, child) in &mut self.children {
                if requested > 0 && requested as u32 != pid {
                    continue;
                }
                found = true;
                match child.try_wait() {
                    Ok(Some(result)) => {
                        let code = self
                            .ipc
                            .exit_status(pid)
                            .unwrap_or_else(|| (result as u32 & 255) << 8);
                        if status != 0 && !self.vm.write_u32(status, code)
                            || usage != 0 && !self.vm.guest_write_bytes(usage, &[0; 144])
                        {
                            return self.set_bsd_err(EFAULT);
                        }
                        self.children.remove(&pid);
                        return self.set_bsd_ok(pid as u64);
                    }
                    Ok(None) => (),
                    Err(_) => return self.set_bsd_err(ECHILD),
                }
            }
            if !found {
                return self.set_bsd_err(ECHILD);
            }
            if options & 1 != 0 {
                return self.set_bsd_ok(0);
            }
            if self.ipc.pending_termination().is_some() {
                return self.set_bsd_err(4); // EINTR
            }
            if self.has_pending_threads() {
                return self.yield_wait();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
