//! One virtual CPU per task. Run queues hold ARM register files, including TLS.
//! The current register file stays in DarwinProcess::ctx for syscall handlers.
use super::*;
use crate::ipc::{MAX_SOURCE_WAIT_US, Poll, Readiness, WaitSource};
use crate::vm::align_up_16k;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

#[path = "psynch.rs"]
mod psynch;

const EAGAIN: i32 = 35;
const EALREADY: i32 = 37;
const ETIMEDOUT: i32 = 60;
const IDLE_WAIT: Duration = Duration::from_micros(MAX_SOURCE_WAIT_US as u64);
// Host sleeps and GPU completions have no port notification.
const UNMONITORED_WAIT: Duration = Duration::from_millis(50);
const POLL_INTERVAL: Duration = Duration::from_micros(1500);
pub(super) const MAX_THREADS: usize = 128;
const WORKER_STACK: u64 = 512 * 1024;
const CUSTOM: u64 = 0x0100_0000;
const TSD_BASE_SET: u64 = 0x1000_0000;
const SUSPENDED: u64 = 0x2000_0000;
const WQ_REUSE: u64 = 0x20000;
const WQ_NEWSPI: u64 = 0x40000;
const WQ_TSD_BASE_SET: u64 = 0x200000;
const WQ_PRIO_QOS: u64 = 0x4000;
const WQ_OVERCOMMIT: u64 = 0x10000;
const WQ_COOPERATIVE: u64 = 0x1000000;
const WQ_KEVENT: u64 = 0x80000;
const WQ_EVENT_MANAGER: u64 = 0x100000;
const PTHREAD_PRIORITY_EVENT_MANAGER: u32 = 0x0200_0000;
const WQ_WORKLOOP: u64 = 0x400000;

#[derive(Clone, Copy)]
struct Registration {
    start: u64,
    workq: u64,
    size: u64,
    tsd: u64,
    port_offset: Option<u64>,
}

#[derive(Clone, Copy)]
struct WorkInterval {
    id: u64,
    flags: u32,
}

#[derive(Default)]
struct Thread {
    // Zero denotes the main thread internally. Guest thread IDs start at one.
    id: u64,
    port: u32,
    worker: Option<Worker>,
    priority: u32,
    fixed_priority: bool,
    precedence: i32,
    time_constraint: [u32; 4],
    work_interval: Option<WorkInterval>,
    exception_ports: Vec<ExceptionPort>,
    mach_wait: Option<Instant>,
    socket_wait: Option<(Instant, Option<net::Socket>)>,
    pending_signals: u32,
    signal_mask: u32,
    polling: bool,
    poll_after: Option<Instant>,
    wait_source: Option<(WaitSource, Option<Instant>)>,
    gpu_wait: Option<(u32, u64, Instant)>,
    kevent_wait: Option<(events::Queue, Option<Instant>)>,
    suspend_count: u32,
    event_queue: Option<(u64, events::Queue)>,
    started: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ExceptionPort {
    pub mask: u32,
    pub handler: u32,
    pub behavior: u32,
    pub flavor: u32,
}

#[derive(Clone, Copy)]
struct Worker {
    pthread: u64,
    stack_low: u64,
}

struct Waiter {
    kind: WaitKind,
    deadline: Option<Instant>,
    no_errno: bool,
    thread: Thread,
    context: ThreadContext,
}

enum WaitKind {
    Suspended,
    Identity,
    SystemOverride,
    Ulock(u64),
    Mutex(u64, u32),
    Cond(u64, u32),
    RwLock {
        addr: u64,
        ticket: u32,
        writer: bool,
    },
    Signal(u32),
    Select {
        sets: [u64; 3],
        bytes: usize,
    },
    Workloop {
        id: u64,
        ident: u64,
    },
}

#[derive(Default)]
pub(super) struct Threads {
    resolver: bool,
    registration: Option<Registration>,
    workq_open: bool,
    next_workq_scan: Option<Instant>,
    last_id: u64,
    last_work_interval: u32,
    current: Thread,
    ready: VecDeque<(Thread, ThreadContext)>,
    parked: Vec<Thread>,
    waiting: VecDeque<Waiter>,
    poll_delay: Duration,
    io_slice: Option<(Instant, u8)>,
    preposts: Vec<psynch::Prepost>,
    rwlocks: BTreeMap<u64, psynch::RwWaitQueue>,
    // Park or retire the current context before choosing the next one.
    discard: bool,
}

struct PollWait {
    sources: Vec<WaitSource>,
    // The current thread follows the ready queue, at index ready.len().
    indices: Vec<usize>,
    fallback: usize,
    deadline: Instant,
}

impl Threads {
    // When a sibling can run, check blocked Mach threads together instead
    // of restoring every register file just to repeat an empty receive.
    // Preserve queue order and always run expired waits to finish the trap.
    fn runnable_index(&mut self, now: Instant, ipc: &mut Client) -> Option<usize> {
        let mut probes = Vec::new();
        let mut indices = Vec::new();
        let mut fallback = None;
        for (index, (thread, _)) in self.ready.iter().enumerate() {
            if thread.poll_after.is_some_and(|after| after > now) {
                continue;
            }
            match thread.wait_source {
                Some((source, until)) if until.is_none_or(|at| at > now) => {
                    probes.push(source);
                    indices.push(index);
                }
                _ => {
                    fallback = Some(index);
                    break;
                }
            }
        }
        if indices.len() < 2 {
            return indices.first().copied().or(fallback);
        }
        let ready = ipc.wait_for_sources(probes, 0);
        for &index in indices.iter().take(ready.unwrap_or(indices.len())) {
            let thread = &mut self.ready[index].0;
            let until = thread.wait_source.unwrap().1;
            let next = now + POLL_INTERVAL;
            thread.poll_after = Some(until.map_or(next, |at| at.min(next)));
        }
        ready.map(|i| indices[i]).or(fallback)
    }

    fn poll_threads(&self) -> impl Iterator<Item = &Thread> {
        // A parked worker leaves a placeholder, not a runnable register file.
        self.ready
            .iter()
            .map(|(thread, _)| thread)
            .chain((!self.discard).then_some(&self.current))
    }

    fn poll_wait(&mut self, now: Instant) -> PollWait {
        let mut deadline = now + IDLE_WAIT;
        for until in self.waiting.iter().filter_map(|waiter| waiter.deadline) {
            deadline = deadline.min(until);
        }
        let mut sources = Vec::new();
        let mut indices = Vec::new();
        let mut fallback = None;
        let mut gpu_only = true;
        let mut first_timeout = None;
        for (index, thread) in self.poll_threads().enumerate() {
            let Some((source, until)) = thread.wait_source else {
                if thread.kevent_wait.is_none() {
                    fallback.get_or_insert(index);
                    gpu_only &= thread.gpu_wait.is_some();
                    if let Some((_, _, retry)) = thread.gpu_wait {
                        deadline = deadline.min(retry);
                    }
                }
                continue;
            };
            if let Some(until) = until
                && first_timeout.is_none_or(|(at, _)| until < at)
            {
                first_timeout = Some((until, index));
            }
            sources.push(source);
            indices.push(index);
        }
        // Reserve room for every direct thread wait first. A kevent may
        // watch many ports, all of which resume the same guest syscall.
        for (index, thread) in self.poll_threads().enumerate() {
            if let Some((queue, until)) = &thread.kevent_wait {
                let mut due = until.unwrap_or(deadline);
                queue.append_wait_sources(&mut sources, &mut due);
                indices.resize(sources.len(), index);
                if first_timeout.is_none_or(|(at, _)| due < at) {
                    first_timeout = Some((due, index));
                }
            }
        }
        // Every idle GUI process keeps a GPU completion thread. After a
        // burst of short probes, back off only that idle ring, not file or
        // surface lock retries. Mach input can still wake the same wait
        // immediately. Running a guest thread resets the delay above.
        if fallback.is_some() {
            let limit = Duration::from_millis(if gpu_only { 16 } else { 1 });
            self.poll_delay = (self.poll_delay * 2).clamp(Duration::from_micros(125), limit);
            deadline = deadline.min(now + self.poll_delay);
        }
        if let Some((until, index)) = first_timeout
            && until <= deadline
        {
            deadline = until;
            fallback = Some(index);
        }
        PollWait {
            sources,
            indices,
            fallback: fallback.unwrap_or(0),
            deadline,
        }
    }
}

impl DarwinProcess {
    pub(super) fn thread_id(&self) -> u64 {
        self.threads.current.id + 1
    }

    pub(super) fn current_thread_name(&self) -> u32 {
        if self.threads.current.id == 0 {
            MACH_PORT_THREAD_SELF
        } else {
            self.threads.current.port
        }
    }

    pub(super) fn thread_self_port(&mut self) -> u32 {
        let id = self.threads.current.id;
        if id == 0 {
            self.ipc.self_port(MACH_PORT_THREAD_SELF).unwrap_or(0)
        } else {
            self.ipc.thread_port(id).unwrap_or(0)
        }
    }

    pub(super) fn reset_threads(&mut self) {
        let old = std::mem::take(&mut self.threads);
        for thread in std::iter::once(old.current)
            .chain(old.ready.into_iter().map(|item| item.0))
            .chain(old.parked)
            .chain(old.waiting.into_iter().map(|item| item.thread))
        {
            if thread.id != 0 {
                self.ipc.retire_thread(thread.id);
            }
        }
    }

    pub(super) fn schedule_threads(&mut self, cpu: &mut DynarmicCpu) {
        // Finish the trap and copy out its MIG reply before saving the
        // suspended context. A normal wait can complete under a suspend hold.
        let t = &mut self.threads;
        t.io_slice = None;
        if !t.current.polling {
            t.poll_delay = Duration::ZERO;
        }
        if !t.discard && t.current.suspend_count != 0 {
            t.ready.push_back((
                std::mem::take(&mut t.current),
                std::mem::take(&mut self.ctx),
            ));
            t.discard = true;
        }
        while let Some(i) = t
            .ready
            .iter()
            .position(|(thread, _)| thread.suspend_count != 0)
        {
            let (thread, context) = t.ready.remove(i).unwrap();
            t.waiting.push_back(Waiter {
                kind: WaitKind::Suspended,
                deadline: None,
                no_errno: false,
                thread,
                context,
            });
        }
        self.dispatch_workq_event(Vec::new());
        while self.threads.discard
            && self.threads.ready.is_empty()
            && self
                .threads
                .waiting
                .iter()
                .all(|w| w.deadline.is_none_or(|d| d > Instant::now()))
            && self.watch_workq()
        {
            if self.ipc.pending_termination().is_some() {
                return;
            }
            let mut deadline = Instant::now() + IDLE_WAIT;
            for until in self.threads.waiting.iter().filter_map(|w| w.deadline) {
                deadline = deadline.min(until);
            }
            if let Some((_, prefix)) = self.wait_for_events(Vec::new(), deadline) {
                self.threads.next_workq_scan = None;
                self.dispatch_workq_event(prefix);
            } else {
                self.dispatch_workq_event(Vec::new());
            }
        }
        loop {
            if self.threads.waiting.is_empty() || self.ipc.pending_termination().is_some() {
                break;
            }
            let t = &mut self.threads;
            let now = Instant::now();
            let mut earliest = None;
            for _ in 0..t.waiting.len() {
                let mut w = t.waiting.pop_front().unwrap();
                if let Some(until) = w.deadline {
                    if until <= now {
                        if let WaitKind::Select { sets, bytes } = w.kind {
                            // A timeout is a successful select with empty sets.
                            // Don't touch the caller's buffers on EINTR.
                            if bytes == 0 || sets.into_iter().all(|ptr| {
                                ptr == 0 || self.vm.guest_write_bytes(ptr, &[0; 128][..bytes])
                            }) {
                                w.context.x[0] = 0;
                                w.context.nzcv &= !(1 << 29);
                            } else {
                                w.context.x[0] = EFAULT as u64;
                                w.context.nzcv |= 1 << 29;
                            }
                        } else if matches!(w.kind, WaitKind::SystemOverride) {
                            w.context.x[0] = 0;
                            w.context.nzcv &= !(1 << 29);
                        } else if w.no_errno {
                            w.context.x[0] = -i64::from(ETIMEDOUT) as u64;
                        } else {
                            w.context.x[0] = ETIMEDOUT as u64;
                            w.context.nzcv |= 1 << 29;
                        }
                        if w.thread.suspend_count != 0 {
                            w.kind = WaitKind::Suspended;
                            w.deadline = None;
                            t.waiting.push_back(w);
                        } else {
                            t.ready.push_back((w.thread, w.context));
                        }
                        continue;
                    }
                    earliest = Some(until.min(earliest.unwrap_or(until)));
                }
                t.waiting.push_back(w);
            }
            if !t.discard || !t.ready.is_empty() {
                break;
            }
            // A process-private ulock with no runnable threads is blocked.
            // Sleep without burning a host core until its first deadline.
            std::thread::sleep(
                earliest
                    .map_or(Duration::from_millis(50), |d| d - now)
                    .min(Duration::from_millis(50)),
            );
        }
        // Give a recently polled wait time to become ready while runnable
        // siblings work. Block only when none of them can make progress.
        let next = if (self.threads.current.polling
            || (self.threads.discard && !self.threads.ready.is_empty()))
            && self.all_siblings_polling()
        {
            // A workqueue return often leaves only blocked Mach receives.
            // Wait for the right one instead of unconditionally retrying the
            // oldest trap, then immediately parking the CPU a second time.
            self.next_polling_thread()
        } else if self.threads.discard {
            self.threads.ready.pop_front()
        } else {
            let now = Instant::now();
            let t = &mut self.threads;
            t.runnable_index(now, &mut self.ipc)
                .and_then(|i| t.ready.remove(i))
        };
        if let Some((thread, context)) = next {
            let t = &mut self.threads;
            let old = std::mem::replace(&mut t.current, thread);
            let regs = std::mem::replace(&mut self.ctx, context);
            if !t.discard {
                t.ready.push_back((old, regs));
            }
            t.discard = false;
            cpu.clear_exclusive_state();
        }
    }

    fn wait_for_events(
        &mut self,
        mut sources: Vec<WaitSource>,
        mut deadline: Instant,
    ) -> Option<(usize, Vec<(Poll, Readiness)>)> {
        let workq = sources.len();
        if self.threads.workq_open && self.threads.registration.is_some_and(|reg| reg.workq != 0) {
            self.append_workq_ports(&mut sources, &mut deadline);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        if sources.is_empty() {
            std::thread::sleep(remaining.min(UNMONITORED_WAIT));
            return None;
        }
        let micros = remaining.as_nanos().div_ceil(1000) as u32;
        self.ipc.wait_for_events(sources, micros, workq)
    }

    fn next_polling_thread(&mut self) -> Option<(Thread, ThreadContext)> {
        let wait = self.threads.poll_wait(Instant::now());
        if let Some((index, prefix)) = self.wait_for_events(wait.sources, wait.deadline) {
            if let Some(&thread) = wait.indices.get(index) {
                return self.threads.ready.remove(thread);
            }
            // The kernel only peeked at a workqueue port. Let the usual scan
            // deliver the event, even if the last empty scan was recent.
            self.threads.next_workq_scan = None;
            let previous = self.threads.ready.len();
            self.dispatch_workq_event(prefix);
            if self.threads.ready.len() > previous {
                return self.threads.ready.pop_back();
            }
        }
        self.threads.ready.remove(wait.fallback)
    }

    pub(super) fn defer_event_wait(&mut self, queue: &events::Queue, until: Option<Instant>) -> bool {
        if !self.has_pending_threads() {
            return false;
        }
        self.yield_wait();
        self.threads.current.kevent_wait = Some((queue.clone(), until));
        true
    }

    pub(super) fn remember_gpu_wait(&mut self, connection: u32, last: u64) {
        self.threads.current.gpu_wait = Some((connection, last, Instant::now() + UNMONITORED_WAIT));
    }

    // Leave the SVC pending while the same completion counter is current.
    // Still retry the full RPC periodically to recheck rights and arguments.
    pub(super) fn gpu_wait_pending(&mut self) -> bool {
        let thread = &mut self.threads.current;
        if let Some((connection, last, retry)) = thread.gpu_wait {
            let now = Instant::now();
            if now < retry && self.iokit.gpu_wait_pending(connection, last) {
                thread.poll_after = Some((now + POLL_INTERVAL).min(retry));
                return true;
            }
        }
        false
    }

    pub(super) fn yield_wait(&mut self) {
        self.threads.current.polling = true;
        self.threads.current.poll_after = Some(Instant::now() + POLL_INTERVAL);
        self.ctx.pc -= 4;
    }

    pub(super) fn take_socket_wait(&mut self) -> Option<(Instant, Option<net::Socket>)> {
        self.threads.current.socket_wait.take()
    }

    pub(super) fn retry_socket(&mut self, start: Instant, socket: Option<net::Socket>) {
        self.threads.current.socket_wait = Some((start, socket));
        self.yield_wait();
    }

    fn all_siblings_polling(&self) -> bool {
        self.threads.ready.iter().all(|(thread, _)| thread.polling)
    }

    pub(super) fn begin_syscall(&mut self) {
        self.threads.current.polling = false;
        self.threads.current.poll_after = None;
        self.threads.current.wait_source = None;
        self.threads.current.gpu_wait = None;
        self.threads.current.kevent_wait = None;
    }

    pub(super) fn can_continue_io(&mut self, trap: i32) -> bool {
        // Keep the current short time slice across filesystem walks, identity
        // queries and completed messages. A retry or a real wait always
        // returns to the scheduler, even when a sibling has just woken up.
        let short_call = crate::session::worker_cache().is_some()
            && matches!(
                trap,
                -95..=-93 | -89 | -47 | -43 | -38 | -32..=-26 | -4 | -3 | 20 | 24 | 25 | 39 | 43 | 47 | 116
                    | 202 | 274 | 372
            );
        if !short_call
            && !matches!(
                trap,
                3 | 5 | 6 | 153 | 217 | 220 | 228 | 338..=341 | 344..=347 | 396 | 398 | 399 | 414
                    | 427 | 442 | 461 | 466 | 476
            )
        {
            return false;
        }
        let t = &mut self.threads;
        if t.discard || t.current.polling || t.current.suspend_count != 0
            || t.current.mach_wait.is_some() || t.current.gpu_wait.is_some()
        {
            return false;
        }
        let (start, remaining) = t.io_slice.get_or_insert_with(|| (Instant::now(), 16));
        if *remaining == 0 || start.elapsed() >= Duration::from_micros(400) {
            return false;
        }
        *remaining -= 1;
        true
    }

    pub(super) fn has_pending_threads(&self) -> bool {
        !self.threads.ready.is_empty()
            || self.threads.waiting.iter().any(|w| w.deadline.is_some())
            || (self.threads.workq_open && self.has_workq_watch())
    }

    // Preserve a single deadline across syscall retries. A timed wait may
    // become the only thread still running after the first poll.
    pub(super) fn poll_mach_wait(&mut self, timeout: Option<Duration>) -> bool {
        if !self.has_pending_threads() && self.threads.current.mach_wait.is_none() {
            return false;
        }
        let start = self
            .threads
            .current
            .mach_wait
            .get_or_insert_with(Instant::now);
        timeout.is_none_or(|d| start.elapsed() < d)
    }

    pub(super) fn finish_mach_wait(&mut self) {
        self.threads.current.mach_wait = None;
    }

    pub(super) fn mach_wait_pending(&self) -> bool {
        self.threads.current.mach_wait.is_some()
    }

    pub(super) fn retry_on_source(&mut self, source: WaitSource, timeout: Option<Duration>) {
        let until = timeout.and_then(|duration| {
            self.threads
                .current
                .mach_wait
                .unwrap()
                .checked_add(duration)
        });
        self.wait_until(source, until);
    }

    pub(super) fn wait_until(&mut self, source: WaitSource, until: Option<Instant>) {
        self.yield_wait();
        if let Some(at) = until {
            self.threads.current.poll_after = self.threads.current.poll_after.map(|t| t.min(at));
        }
        self.threads.current.wait_source = Some((source, until));
    }

    pub(super) fn thread_semaphore(&mut self, trap: i32) {
        let x = self.ctx.x;
        if trap >= -35 {
            self.ctx.x[0] = self.ipc.semaphore(trap, &x[..4]) as u64;
            return;
        }
        let signal = matches!(trap, -37 | -39);
        let offset = if signal { 2 } else { 1 };
        let timeout =
            (trap <= -38).then(|| Duration::new(x[offset] as u32 as u64, x[offset + 1] as u32));
        if timeout.is_some() && x[offset + 1] as u32 >= 1_000_000_000 {
            self.ctx.x[0] = 18;
            return;
        }
        if !self.has_pending_threads() && self.threads.current.mach_wait.is_none() {
            self.ctx.x[0] = self.ipc.semaphore(trap, &x[..4]) as u64;
            return;
        }
        let poll = self.poll_mach_wait(timeout);
        let result = if signal {
            self.ipc.semaphore(-39, &[x[0], x[1], 0, 0])
        } else {
            self.ipc.semaphore(-38, &[x[0], 0, 0])
        };
        if result == 49 && poll {
            // Signal only on the first attempt of wait_signal.
            if signal {
                self.ctx.x[16] = if trap == -37 { -36i64 } else { -38i64 } as u64;
                self.ctx.x[1] = x[2];
                self.ctx.x[2] = x[3];
            }
            self.retry_on_source(WaitSource::Semaphore(x[0] as u32), timeout);
        } else {
            self.finish_mach_wait();
            self.ctx.x[0] = result as u64;
        }
    }

    pub(super) fn thread_syscall(&mut self, num: u32, args: [u64; 6]) -> Option<i32> {
        let [a, b, c, d, e, _] = args;
        let result = match num {
            93 | 407 => {
                if let Err(errno) = self.select_fds(a as u32, [b, c, d], e) {
                    self.set_bsd_err(errno);
                }
                return None;
            }
            111 | 410 => {
                self.suspend_for_signal(a as u32);
                return None;
            }
            // system_override(timeout_ns, flags). WSM has no Darwin I/O or
            // CPU throttles, but launchd holds the override on a dedicated
            // thread during shutdown. Its other threads must keep running.
            454 => {
                const IO_THROTTLE: u64 = 1;
                const CPU_THROTTLE: u64 = 2;
                const DISABLE: u64 = 1 << 63;
                if self.ipc.pid() != 1 || self.credentials.user[1] != 0 {
                    Err(EPERM)
                } else if b & !(IO_THROTTLE | CPU_THROTTLE | DISABLE) != 0 {
                    Err(EINVAL)
                } else if b & DISABLE != 0 || a == 0 {
                    Ok(0)
                } else {
                    self.park_interruptible(
                        WaitKind::SystemOverride,
                        self.threads.current.signal_mask,
                        Instant::now().checked_add(Duration::from_nanos(a)),
                    );
                    return None;
                }
            }
            // identitysvc: registration is currently local to the resolver.
            // WSM issues no kernel membership requests. Keep its idle workers
            // asleep while userspace continues processing requests over XPC.
            293 => match a {
                0 => {
                    self.threads.resolver = true;
                    Ok(0)
                }
                2 if self.threads.resolver => {
                    let t = &mut self.threads;
                    t.waiting.push_back(Waiter {
                        kind: WaitKind::Identity,
                        deadline: None,
                        no_errno: false,
                        thread: std::mem::take(&mut t.current),
                        context: std::mem::take(&mut self.ctx),
                    });
                    t.discard = true;
                    return None;
                }
                4 if self.threads.resolver => {
                    self.threads.resolver = false;
                    let t = &mut self.threads;
                    for _ in 0..t.waiting.len() {
                        let mut w = t.waiting.pop_front().unwrap();
                        if matches!(w.kind, WaitKind::Identity) {
                            w.context.x[0] = 4;
                            w.context.nzcv |= 1 << 29;
                            t.ready.push_back((w.thread, w.context));
                        } else {
                            t.waiting.push_back(w);
                        }
                    }
                    Ok(0)
                }
                _ => Err(EINVAL),
            },
            328 => self.pthread_kill(a as u32, b as u32),
            329 => self.pthread_sigmask(a as u32, b, c),
            334 | 423 => {
                self.bsd_semwait(args);
                return None;
            }
            360 => self.create_thread(a, b, c, d, e as u32 as u64),
            361 => {
                if a != 0 && b != 0 {
                    self.vm.unmap(a, b);
                }
                if d as u32 != 0 {
                    self.ipc.semaphore(-33, &[d]);
                }
                let id = self.threads.current.id;
                if id != 0 {
                    self.ipc.retire_thread(id);
                }
                if c as u32 != 0 {
                    self.ipc.deallocate(c as u32);
                }
                self.threads.discard = true;
                return (self.threads.ready.is_empty() && self.threads.waiting.is_empty())
                    .then_some(0);
            }
            366 => self.register_threads(a, b, c, d, e),
            367 if self.threads.registration.is_some() => {
                self.threads.workq_open = true;
                Ok(0)
            }
            368 => self.workq_kernreturn(a as u32, b, c as u32, d as u32),
            372 => Ok(self.thread_id()),
            478 => self.bsdthread_ctl(a as u32, b, c, d),
            499 => self.work_interval_ctl(a as u32, b, c, d),
            515 | 516 | 544 => self.ulock(num, a as u32, b, c, d),
            _ => Err(EINVAL),
        };
        match result {
            Ok(value) => self.set_bsd_ok(value),
            Err(errno) if matches!(num, 515 | 516 | 544) && a & 0x0100_0000 != 0 => {
                self.set_bsd_ok(-i64::from(errno) as u64)
            }
            Err(errno) => self.set_bsd_err(errno),
        }
        None
    }

    // Darwin sys/work_interval.h. Non-joinable intervals are bound to the
    // creating thread and disappear with it. AppKit starts a CA client
    // interval on the first animated scroll.
    fn work_interval_ctl(&mut self, op: u32, id: u64, arg: u64, len: u64) -> Result<u64, i32> {
        const DESTROY: u32 = 2;
        const NOTIFY: u32 = 3;
        const CREATE2: u32 = 4;
        const JOIN: u32 = 5;
        const CA_CLIENT: u32 = 0x3000_0000;

        let t = &mut self.threads;
        match op {
            CREATE2 => {
                let mut params = [0; 16]; // uint64_t id, mach_port_t port, uint32_t flags
                if id != 0 || arg == 0 || len < params.len() as u64 {
                    return Err(EINVAL);
                }
                if !self.vm.guest_read_bytes(arg, &mut params) {
                    return Err(EFAULT);
                }
                let flags = u32::from_le_bytes(params[12..].try_into().unwrap());
                // Joinable intervals require a transferable Mach send right.
                if !matches!(flags, 0 | CA_CLIENT) {
                    return Err(ENOTSUP);
                }
                if t.current.work_interval.is_some() {
                    return Err(EALREADY);
                }
                // At most one CA client interval per task, even when the
                // owning thread is asleep or parked in the workqueue.
                if flags == CA_CLIENT
                    && t.ready
                        .iter()
                        .map(|(thread, _)| thread)
                        .chain(&t.parked)
                        .chain(t.waiting.iter().map(|w| &w.thread))
                        .filter_map(|thread| thread.work_interval)
                        .any(|wi| wi.flags == CA_CLIENT)
                {
                    return Err(EALREADY);
                }
                let next = t.last_work_interval.checked_add(1).ok_or(ENOMEM)?;
                let id = (u64::from(self.ipc.pid()) << 32) | u64::from(next);
                params[..8].copy_from_slice(&id.to_le_bytes());
                params[8..12].fill(0); // MACH_PORT_NULL
                if !self.vm.guest_write_bytes(arg, &params) {
                    return Err(EFAULT);
                }
                t.last_work_interval = next;
                t.current.work_interval = Some(WorkInterval { id, flags });
            }
            NOTIFY => {
                // The timing samples are advisory. WSM has no host power
                // regulator, but still checks the full notification and owner.
                let mut notification = [0; 40];
                if id == 0 || arg == 0 || len < notification.len() as u64 {
                    return Err(EINVAL);
                }
                if !self.vm.guest_read_bytes(arg, &mut notification) {
                    return Err(EFAULT);
                }
                if t.current.work_interval.map(|wi| wi.id) != Some(id) {
                    return Err(EINVAL);
                }
            }
            DESTROY => {
                if arg != 0 || t.current.work_interval.map(|wi| wi.id) != Some(id) {
                    return Err(EINVAL);
                }
                t.current.work_interval = None;
            }
            JOIN if arg != 0 => return Err(EINVAL),
            JOIN if id == 0 => t.current.work_interval = None, // leave
            _ => return Err(ENOTSUP),
        }
        Ok(0)
    }

    fn bsd_semwait(&mut self, [wait, signal, timed, relative, secs, nanos]: [u64; 6]) {
        let timeout = if timed as u32 == 0 {
            None
        } else {
            if secs > i64::MAX as u64 || nanos as u32 >= 1_000_000_000 {
                self.set_bsd_err(EINVAL);
                return;
            }
            let mut d = Duration::new(secs, nanos as u32);
            if relative as u32 == 0 {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                d = d.saturating_sub(now);
            }
            Some(d)
        };
        // Signal a companion semaphore only once, even if another thread
        // gets several quanta before the condition semaphore is available.
        let first = !self.mach_wait_pending();
        let result = if first && signal as u32 != 0 {
            self.ipc.semaphore(-39, &[wait, signal, 0, 0])
        } else {
            self.ipc.semaphore(-38, &[wait, 0, 0])
        };
        if result == 49 {
            let start = self
                .threads
                .current
                .mach_wait
                .get_or_insert_with(Instant::now);
            let base = if relative as u32 != 0 {
                *start
            } else {
                // Absolute waits recompute their remaining duration on retry.
                Instant::now()
            };
            let until = timeout.and_then(|d| base.checked_add(d));
            if until.is_none_or(|end| end > Instant::now()) {
                self.wait_until(WaitSource::Semaphore(wait as u32), until);
                return;
            }
        }
        self.finish_mach_wait();
        match result {
            0 => self.set_bsd_ok(0),
            49 => self.set_bsd_err(ETIMEDOUT),
            14 | 37 => self.set_bsd_err(4), // EINTR
            _ => self.set_bsd_err(EINVAL),
        }
    }

    fn pthread_sigmask(&mut self, how: u32, set: u64, old: u64) -> Result<u64, i32> {
        let current = &mut self.threads.current;
        let mask = if set == 0 {
            current.signal_mask
        } else {
            let bits = self.vm.read_u32(set).ok_or(EFAULT)?;
            match how {
                1 => current.signal_mask | bits,
                2 => current.signal_mask & !bits,
                3 => bits,
                _ => return Err(EINVAL),
            }
        };
        if old != 0
            && !self
                .vm
                .guest_write_bytes(old, &current.signal_mask.to_le_bytes())
        {
            return Err(EFAULT);
        }
        current.signal_mask = mask & !((1 << 8) | (1 << 16)); // SIGKILL, SIGSTOP
        Ok(0)
    }

    // Darwin fd_set is an array of 32-bit words. Only copy the words covered
    // by nfds. PF_SYSTEM subscriptions have no input on our fixed topology.
    fn select_fds(&mut self, nfds: u32, sets: [u64; 3], tv: u64) -> Result<(), i32> {
        let start = self.take_socket_wait().map_or_else(Instant::now, |(at,_)| at);
        let mut sockets = false;
        if nfds > 1024 {
            return Err(EINVAL);
        }
        let timeout = if tv == 0 {
            None
        } else {
            let mut buf = [0; 16];
            if !self.vm.guest_read_bytes(tv, &mut buf) {
                return Err(EFAULT);
            }
            let seconds = i64::from_le_bytes(buf[..8].try_into().unwrap());
            let micros = u32::from_le_bytes(buf[8..12].try_into().unwrap());
            if seconds < 0 || micros >= 1_000_000 {
                return Err(EINVAL);
            }
            Some(Duration::new(seconds as u64, micros * 1000))
        };
        let bytes = nfds.div_ceil(32) as usize * 4;
        let mut output = [[0u8; 128]; 3];
        let mut ready = 0;
        for (which, ptr) in sets.into_iter().enumerate() {
            if ptr == 0 || bytes == 0 {
                continue;
            }
            let mut input = [0; 128];
            if !self.vm.guest_read_bytes(ptr, &mut input[..bytes]) {
                return Err(EFAULT);
            }
            for fd in 0..nfds as usize {
                let bit = 1 << (fd % 8);
                if input[fd / 8] & bit == 0 {
                    continue;
                }
                let entry = self.fds.get(&(fd as i32)).ok_or(EBADF)?;
                let available = match entry.kind {
                    FdKind::Socket(ref socket) => {
                        sockets = true;
                        socket.ready() & [1 | 8 | 16, 4 | 8, 2][which] != 0
                    }
                    FdKind::KernelEvent(_) => which == 1,
                    FdKind::Necp(ref fd) => which == 0 && fd.ready(),
                    FdKind::Kqueue(_) | FdKind::FsEvents(..) => return Err(ENOTSUP),
                    _ => which != 2,
                };
                if available {
                    output[which][fd / 8] |= bit;
                    ready += 1;
                }
            }
        }
        if ready == 0 && timeout.is_none_or(|d| start.elapsed() < d) {
            if sockets {
                self.retry_socket(start, None);
                return Ok(());
            }
            let deadline = timeout
                .map(|d| Instant::now().checked_add(d).ok_or(EINVAL))
                .transpose()?;
            self.park_interruptible(
                WaitKind::Select { sets, bytes },
                self.threads.current.signal_mask,
                deadline,
            );
        } else {
            for (ptr, bits) in sets.into_iter().zip(output) {
                if ptr != 0 && bytes != 0 && !self.vm.guest_write_bytes(ptr, &bits[..bytes]) {
                    return Err(EFAULT);
                }
            }
            self.set_bsd_ok(ready);
        }
        Ok(())
    }

    fn suspend_for_signal(&mut self, mask: u32) {
        let mask = mask & !((1 << 8) | (1 << 16));
        self.park_interruptible(WaitKind::Signal(mask), mask, None);
    }

    fn park_interruptible(&mut self, kind: WaitKind, mask: u32, deadline: Option<Instant>) {
        self.set_bsd_err(4); // EINTR unless the timer expires first
        let t = &mut self.threads;
        let pending = t.current.pending_signals & !mask;
        if pending != 0 {
            t.current.pending_signals &= !(1 << pending.trailing_zeros());
            return;
        }
        t.waiting.push_back(Waiter {
            kind,
            deadline,
            no_errno: false,
            thread: std::mem::take(&mut t.current),
            context: std::mem::take(&mut self.ctx),
        });
        t.discard = true;
    }

    fn lookup_thread(&mut self, port: u32) -> Option<&mut Thread> {
        let t = &mut self.threads;
        std::iter::once(&mut t.current)
            .chain(t.ready.iter_mut().map(|(thread, _)| thread))
            .chain(t.parked.iter_mut())
            .chain(t.waiting.iter_mut().map(|w| &mut w.thread))
            .find(|thread| {
                port == if thread.id == 0 {
                    MACH_PORT_THREAD_SELF
                } else {
                    thread.port
                }
            })
    }
    pub(super) fn thread_priority(&mut self, port: u32) -> Option<&mut u32> {
        self.lookup_thread(port).map(|thread| &mut thread.priority)
    }
    pub(super) fn thread_info(&mut self, port: u32, flavor: u32) -> Option<Vec<u32>> {
        let thread = self.lookup_thread(port)?;
        // pthread_getschedparam first queries THREAD_BASIC_INFO, then the
        // scheduling flavor for that policy. pthread QoS bits are not Mach
        // priorities. Use the host_info user default and priority ceiling.
        let policy = if thread.fixed_priority { 2 } else { 1 };
        let priority = 31i32.saturating_add(thread.precedence).clamp(0, 63) as u32;
        let suspended = thread.suspend_count;
        match flavor {
            3 => {
                // The cooperative scheduler has no per-thread CPU accounting.
                let state = if suspended == 0 { 1 } else { 2 };
                Some(vec![0, 0, 0, 0, 0, policy, state, 0, suspended, 0])
            }
            10 if policy == 1 => Some(vec![63, priority, priority, 0, 0]),
            11 if policy == 2 => Some(vec![63, priority, 0, 0, 0]),
            _ => None,
        }
    }
    pub(super) fn thread_exception_ports(&mut self, port: u32) -> Option<&mut Vec<ExceptionPort>> {
        self.lookup_thread(port).map(|thread| &mut thread.exception_ports)
    }
    pub(super) fn thread_fixed_priority(&mut self, port: u32) -> Option<&mut bool> {
        self.lookup_thread(port)
            .map(|thread| &mut thread.fixed_priority)
    }
    pub(super) fn thread_precedence(&mut self, port: u32) -> Option<&mut i32> {
        self.lookup_thread(port)
            .map(|thread| &mut thread.precedence)
    }
    pub(super) fn thread_time_constraint(&mut self, port: u32) -> Option<&mut [u32; 4]> {
        self.lookup_thread(port)
            .map(|thread| &mut thread.time_constraint)
    }
    pub(super) fn hold_thread(&mut self, port: u32, suspend: bool) -> Result<(), u32> {
        let thread = self.lookup_thread(port).ok_or(4u32)?;
        if suspend {
            thread.suspend_count = thread.suspend_count.checked_add(1).ok_or(6u32)?;
        } else {
            thread.suspend_count = thread.suspend_count.checked_sub(1).ok_or(5u32)?;
            let id = thread.id;
            if thread.suspend_count == 0
                && let Some(i) = self
                    .threads
                    .waiting
                    .iter()
                    .position(|w| w.thread.id == id && matches!(w.kind, WaitKind::Suspended))
            {
                let w = self.threads.waiting.remove(i).unwrap();
                self.threads.ready.push_back((w.thread, w.context));
            }
        }
        Ok(())
    }

    fn pthread_kill(&mut self, port: u32, signal: u32) -> Result<u64, i32> {
        if signal > 31 {
            return Err(EINVAL);
        }
        let bit = if signal == 0 { 0 } else { 1 << (signal - 1) };
        let t = &mut self.threads;
        let matches = |thread: &Thread| {
            port == if thread.id == 0 {
                MACH_PORT_THREAD_SELF
            } else {
                thread.port
            }
        };
        if let Some(index) = t.waiting.iter().position(|w| matches(&w.thread)) {
            let interrupt = match t.waiting[index].kind {
                WaitKind::Signal(mask) => bit & !mask != 0,
                WaitKind::Select { .. } | WaitKind::SystemOverride => {
                    bit & !t.waiting[index].thread.signal_mask != 0
                }
                _ => false,
            };
            if interrupt {
                let w = t.waiting.remove(index).unwrap();
                t.ready.push_back((w.thread, w.context));
            } else {
                t.waiting[index].thread.pending_signals |= bit;
            }
            return Ok(0);
        }
        let thread = std::iter::once(&mut t.current)
            .chain(t.ready.iter_mut().map(|(thread, _)| thread))
            .chain(t.parked.iter_mut())
            .find(|thread| matches(thread))
            .ok_or(3)?; // ESRCH
        thread.pending_signals |= bit;
        Ok(0)
    }

    fn register_threads(
        &mut self,
        start: u64,
        workq: u64,
        size: u64,
        data: u64,
        len: u64,
    ) -> Result<u64, i32> {
        if self.threads.registration.is_some() || start == 0 || !(8..=65536).contains(&size) {
            return Err(EINVAL);
        }
        // bsdthread_register accepts code addresses. arm64e libpthread passes
        // C function pointers, signed with IA and discriminator zero.
        let entry = |pointer| {
            let address = if pointer < crate::vm::GUEST_VA_MAX {
                pointer
            } else {
                self.vm
                    .pointer_auth_keys
                    .as_ref()?
                    .authenticate_function_pointer(pointer)?
            };
            self.vm.fetch_code_u32(address).map(|_| address)
        };
        let mut reg = Registration {
            start: entry(start).ok_or(EINVAL)?,
            workq: if workq == 0 {
                0
            } else {
                entry(workq).ok_or(EINVAL)?
            },
            size,
            tsd: 0,
            port_offset: None,
        };
        if len != 0 {
            // _pthread_registration_data is packed. Its leading u64 is the
            // byte count, allowing future clients to append fields.
            if len < 8 || data.checked_add(len).is_none() {
                return Err(EINVAL);
            }
            let mut bytes = [0u8; 56];
            let n = len.min(56) as usize;
            if !self.vm.guest_read_bytes(data, &mut bytes[..n]) {
                return Err(EFAULT);
            }
            if u64::from_le_bytes(bytes[..8].try_into().unwrap()) != len {
                return Err(EINVAL);
            }
            if n >= 28 {
                reg.tsd = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as u64;
                if reg.tsd + 8 > size || reg.tsd & 7 != 0 {
                    return Err(EINVAL);
                }
            }
            if n >= 36 {
                let off = u32::from_le_bytes(bytes[32..36].try_into().unwrap()) as u64;
                if reg.tsd + off + 8 > size {
                    return Err(EINVAL);
                }
                reg.port_offset = (off != 0).then_some(off);
            }
            bytes[..8].copy_from_slice(&(n as u64).to_le_bytes());
            if n >= 24 {
                bytes[16..24].copy_from_slice(&0x800u64.to_le_bytes());
            }
            if !self.vm.guest_write_bytes(data, &bytes[..n]) {
                return Err(EFAULT);
            }
        }
        self.threads.registration = Some(reg);
        // Dispatch, fine priority, ctl/set-self, maintenance/default QoS,
        // cooperative pool, direct kevent and workloop delivery.
        Ok(0x4000_01df)
    }

    fn allocate_stack(&mut self, size: u64, pthread_size: u64) -> Result<Worker, i32> {
        if !(1..=64 * 1024 * 1024).contains(&size) {
            return Err(EINVAL);
        }
        let size = align_up_16k(size);
        let span = GUEST_PAGE_SIZE + size + align_up_16k(pthread_size);
        let base = self
            .vm
            .map_anon(0, span, PROT_READ | PROT_WRITE, false)
            .map_err(|_| ENOMEM)?;
        if self.vm.protect(base, GUEST_PAGE_SIZE, 0).is_err() {
            self.vm.unmap(base, span);
            return Err(ENOMEM);
        }
        let stack_low = base + GUEST_PAGE_SIZE;
        Ok(Worker {
            pthread: stack_low + size,
            stack_low,
        })
    }

    fn new_thread(&mut self) -> Result<Thread, i32> {
        let t = &mut self.threads;
        if t.ready.len() + t.waiting.len() + t.parked.len() + 1 >= MAX_THREADS {
            return Err(EAGAIN);
        }
        t.last_id += 1;
        let port = self.ipc.thread_port(t.last_id).map_err(|_| EAGAIN)?;
        Ok(Thread {
            id: t.last_id,
            port,
            signal_mask: t.current.signal_mask,
            ..Thread::default()
        })
    }

    fn create_thread(
        &mut self,
        func: u64,
        arg: u64,
        stack: u64,
        pthread: u64,
        flags: u64,
    ) -> Result<u64, i32> {
        let reg = self.threads.registration.ok_or(EINVAL)?;
        if flags & SUSPENDED != 0 {
            return Err(ENOTSUP);
        }
        let mut thread = self.new_thread()?;
        let result = (|| {
            let (pthread, sp) = if flags & CUSTOM != 0 {
                if pthread == 0 || pthread.checked_add(reg.size).is_none() || stack == 0 {
                    return Err(EINVAL);
                }
                (pthread, stack)
            } else {
                let mem = self.allocate_stack(stack, reg.size)?;
                (mem.pthread, mem.pthread)
            };
            let mut context = ThreadContext {
                pc: reg.start,
                sp: sp & !15,
                tpidrro_el0: pthread + reg.tsd,
                ..ThreadContext::default()
            };
            if let Some(offset) = reg.port_offset
                && !self.vm.guest_write_bytes(
                    context.tpidrro_el0 + offset,
                    &(thread.port as u64).to_le_bytes(),
                )
            {
                return Err(EFAULT);
            }
            context.x[..6].copy_from_slice(&[
                pthread,
                thread.port as u64,
                func,
                arg,
                stack,
                flags | TSD_BASE_SET,
            ]);
            Ok(context)
        })();
        match result {
            Ok(context) => {
                thread.priority = flags as u32 & 0x00ff_ffff;
                let pthread = context.x[0];
                self.threads.ready.push_back((thread, context));
                Ok(pthread)
            }
            Err(e) => {
                self.ipc.retire_thread(thread.id);
                self.ipc.deallocate(thread.port);
                Err(e)
            }
        }
    }

    pub(super) fn park_workloop(&mut self, id: u64, ident: u64, result: u64) {
        self.set_bsd_ok(result);
        let t = &mut self.threads;
        t.waiting.push_back(Waiter {
            kind: WaitKind::Workloop { id, ident },
            deadline: None,
            no_errno: false,
            thread: std::mem::take(&mut t.current),
            context: std::mem::take(&mut self.ctx),
        });
        t.discard = true;
    }

    pub(super) fn wake_workloop(&mut self, queue: u64, target: Option<u64>) {
        let t = &mut self.threads;
        for _ in 0..t.waiting.len() {
            let mut w = t.waiting.pop_front().unwrap();
            if matches!(w.kind, WaitKind::Workloop { id, ident } if id == queue && target.is_none_or(|v| v == ident))
            {
                if target.is_none() {
                    w.context.x[0] = ENOENT as u64;
                    w.context.nzcv |= 1 << 29;
                }
                t.ready.push_back((w.thread, w.context));
            } else {
                t.waiting.push_back(w);
            }
        }
    }

    fn watch_workq(&self) -> bool {
        self.threads.workq_open
            && self.threads.registration.is_some_and(|r| r.workq != 0)
            && (self.threads.current.event_queue.is_none() || self.threads.current.polling)
            && !self
                .threads
                .ready
                .iter()
                .any(|(t, _)| t.event_queue.is_some() && !t.polling)
            && self.has_workq_watch()
    }

    pub(super) fn workq_busy(&self, queue: &events::Queue) -> bool {
        std::iter::once(&self.threads.current)
            .chain(self.threads.ready.iter().map(|(t, _)| t))
            .chain(self.threads.waiting.iter().map(|w| &w.thread))
            .any(|t| t.event_queue.as_ref().is_some_and(|(_, q)| queue.same(q)))
    }

    fn dispatch_workq_event(&mut self, mut wakeup: Vec<(Poll, Readiness)>) {
        // Readiness queries require transport round trips. An empty scan also
        // applies to sibling threads that are about to retry the same waits.
        // The idle workqueue loop checks again before it can retire the CPU.
        let t = &self.threads;
        if t.next_workq_scan
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            return;
        }
        if !self.watch_workq() {
            return;
        }
        let reg = self.threads.registration.unwrap();
        // Creating a new worker allocates a Mach port and can change the
        // namespace. A parked worker needs no intervening kernel operation.
        if !self.threads.parked.iter().any(|t| t.suspend_count == 0) {
            wakeup.clear();
        }
        let Ok(mut t) = self.worker_thread(reg) else {
            return;
        };
        let worker = t.worker.unwrap();
        // libdispatch writes multiple changes into the same event list on
        // WQOPS_THREAD_WORKLOOP_RETURN. Leave room for the whole array
        // (including the workloop id below it), not only the initial event.
        let event = worker.pthread - 32 * 72;
        let sp = event - 16 - 32768;
        let Some((id, queue, priority)) = self.take_workq_event(event, sp, 32768, wakeup) else {
            self.threads.parked.push(t);
            self.threads.next_workq_scan = Some(Instant::now() + Duration::from_millis(1));
            return;
        };
        self.threads.next_workq_scan = None;
        // libdispatch uses an EVFILT_USER wakeup to drain its manager
        // queue and arm timers. The pthread priority and the workqueue
        // upcall use different bits to designate the manager thread.
        let mut flags = WQ_NEWSPI | WQ_TSD_BASE_SET | WQ_KEVENT;
        if priority & PTHREAD_PRIORITY_EVENT_MANAGER != 0 {
            flags |= WQ_EVENT_MANAGER;
            t.priority = PTHREAD_PRIORITY_EVENT_MANAGER;
        } else {
            flags |= WQ_PRIO_QOS | 4;
            t.priority = 0x800;
        }
        if id != 0 {
            self.vm.write_u64(event - 8, id);
            flags |= WQ_WORKLOOP;
        }
        let mut context = Self::worker_context(reg, &mut t, flags);
        context.x[3] = event;
        context.x[5] = 1;
        context.sp = sp;
        t.event_queue = Some((id, queue));
        self.threads.ready.push_back((t, context));
    }

    fn worker_thread(&mut self, reg: Registration) -> Result<Thread, i32> {
        if let Some(i) = self
            .threads
            .parked
            .iter()
            .rposition(|t| t.suspend_count == 0)
        {
            return Ok(self.threads.parked.swap_remove(i));
        }
        let mut t = self.new_thread()?;
        match self.allocate_stack(WORKER_STACK, reg.size) {
            Ok(worker) => t.worker = Some(worker),
            Err(e) => {
                self.ipc.retire_thread(t.id);
                self.ipc.deallocate(t.port);
                return Err(e);
            }
        }
        Ok(t)
    }

    fn worker_context(reg: Registration, t: &mut Thread, flags: u64) -> ThreadContext {
        let worker = t.worker.unwrap();
        let mut context = ThreadContext {
            pc: reg.workq,
            sp: worker.pthread,
            tpidrro_el0: worker.pthread + reg.tsd,
            ..ThreadContext::default()
        };
        let reuse = if t.started { WQ_REUSE } else { 0 };
        context.x[..6].copy_from_slice(&[
            worker.pthread,
            t.port as u64,
            worker.stack_low,
            0,
            flags | reuse,
            0,
        ]);
        t.started = true;
        t.event_queue = None;
        context
    }

    fn workq_kernreturn(
        &mut self,
        op: u32,
        item: u64,
        count: u32,
        priority: u32,
    ) -> Result<u64, i32> {
        let reg = self.threads.registration.ok_or(EINVAL)?;
        match op {
            0x10 => Ok(0),
            0x400 => {
                if count < 8 || item.checked_add(8).is_none() {
                    return Err(EINVAL);
                }
                let version = self.vm.read_u32(item).ok_or(EFAULT)?;
                let flags = self.vm.read_u32(item + 4).ok_or(EFAULT)?;
                if version == 0 || flags != 0 {
                    return Err(ENOTSUP);
                }
                Ok(0)
            }
            _ if !self.threads.workq_open => Err(EINVAL),
            0x20 | 0x30 => {
                if reg.workq == 0 || count == 0 {
                    return Err(EINVAL);
                }
                if count as usize
                    >= MAX_THREADS - self.threads.ready.len() - self.threads.waiting.len()
                {
                    return Err(EAGAIN);
                }
                let qos = (priority >> 8) & 63;
                let mut flags = WQ_NEWSPI
                    | WQ_TSD_BASE_SET
                    | WQ_PRIO_QOS
                    | u64::from(qos.checked_ilog2().map_or(4, |bit| bit + 1));
                if priority & 0x8000_0000 != 0 {
                    flags |= WQ_OVERCOMMIT;
                }
                if op == 0x30 {
                    flags |= WQ_COOPERATIVE;
                }
                for _ in 0..count {
                    let mut thread = self.worker_thread(reg)?;
                    thread.priority = priority;
                    let context = Self::worker_context(reg, &mut thread, flags);
                    self.threads.ready.push_back((thread, context));
                }
                Ok(0)
            }
            4 | 0x40 | 0x100 if self.threads.current.worker.is_some() => {
                if self.threads.ready.is_empty() && self.threads.waiting.is_empty() {
                    return Err(EINVAL);
                }
                if op != 4 {
                    let (id, queue) = self.threads.current.event_queue.clone().ok_or(EINVAL)?;
                    if (id == 0) != (op == 0x40) {
                        return Err(EINVAL);
                    }
                    self.return_workq_events(id, &queue, item, count)?;
                }
                self.threads.current.event_queue = None;
                self.threads
                    .parked
                    .push(std::mem::take(&mut self.threads.current));
                self.threads.discard = true;
                Ok(0)
            }
            0x80 => Ok(0),
            0x200 if self.threads.current.worker.is_some() => {
                Ok(u64::from(!self.threads.ready.is_empty()))
            }
            _ => Err(EINVAL),
        }
    }

    fn bsdthread_ctl(
        &mut self,
        cmd: u32,
        priority: u64,
        _voucher: u64,
        flags: u64,
    ) -> Result<u64, i32> {
        match cmd {
            0x20 if priority as u32 == self.threads.current.port
                || (self.threads.current.id == 0 && priority as u32 == MACH_PORT_THREAD_SELF) =>
            {
                Ok(self.threads.current.priority as u64)
            }
            0x100 => {
                if flags & 1 != 0 {
                    self.threads.current.priority = priority as u32;
                }
                Ok(0)
            }
            0x800 => Ok(1), // one virtual CPU per task
            _ => Err(ENOTSUP),
        }
    }

    fn ulock(
        &mut self,
        num: u32,
        op: u32,
        addr: u64,
        value: u64,
        timeout: u64,
    ) -> Result<u64, i32> {
        let width = match op & 0xff {
            1..=3 => 4,
            4..=6 => 8,
            _ => return Err(EINVAL),
        };
        if addr == 0 || addr % width != 0 {
            return Err(EINVAL);
        }
        if num == 516 {
            let mut woke = false;
            let t = &mut self.threads;
            for _ in 0..t.waiting.len() {
                let mut w = t.waiting.pop_front().unwrap();
                if matches!(w.kind, WaitKind::Ulock(address) if address == addr)
                    && (!woke || op & 0x100 != 0)
                    && (op & 0x200 == 0 || w.thread.port == value as u32)
                {
                    // os_unfair_lock uses a positive return from ulock_wait
                    // to retain the waiters bit in the newly acquired lock.
                    if op & 0xff == 2 && op & 0x100 == 0 {
                        w.context.x[0] = t
                            .waiting
                            .iter()
                            .filter(|other| matches!(other.kind, WaitKind::Ulock(a) if a == addr))
                            .count() as u64;
                    }
                    t.ready.push_back((w.thread, w.context));
                    woke = true;
                } else {
                    t.waiting.push_back(w);
                }
            }
            return if woke { Ok(0) } else { Err(ENOENT) };
        }
        let mut bytes = [0; 8];
        if !self.vm.guest_read_bytes(addr, &mut bytes[..width as usize]) {
            return Err(EFAULT);
        }
        if u64::from_le_bytes(bytes)
            != (if width == 4 {
                value as u32 as u64
            } else {
                value
            })
        {
            return Ok(0);
        }
        let deadline = if timeout == 0 {
            None
        } else {
            let duration = if num == 515 {
                Duration::from_micros(timeout as u32 as u64)
            } else if op & 0x0200_0000 != 0 {
                let ticks = timeout.saturating_sub(self.clock.now_ticks_24mhz());
                let nanos = u128::from(ticks) * u128::from(MACH_TIMEBASE_NUMER)
                    / u128::from(MACH_TIMEBASE_DENOM);
                Duration::from_nanos(nanos.min(u64::MAX as u128) as u64)
            } else {
                Duration::from_nanos(timeout)
            };
            Instant::now().checked_add(duration)
        };
        self.set_bsd_ok(0);
        let t = &mut self.threads;
        t.waiting.push_back(Waiter {
            kind: WaitKind::Ulock(addr),
            deadline,
            no_errno: op & 0x0100_0000 != 0,
            thread: std::mem::take(&mut t.current),
            context: std::mem::take(&mut self.ctx),
        });
        t.discard = true;
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parked_worker_cannot_force_a_poll_or_be_selected_after_return() {
        let mut threads = Threads::default();
        threads.discard = true;
        threads.ready.push_back((
            Thread {
                polling: true,
                wait_source: Some((WaitSource::Receive(7), None)),
                ..Default::default()
            },
            ThreadContext::default(),
        ));
        let now = Instant::now();
        let wait = threads.poll_wait(now);
        assert_eq!(wait.indices, [0]);
        assert_eq!(wait.fallback, 0);
        assert_eq!(wait.deadline, now + IDLE_WAIT);
    }

    #[test]
    fn idle_gpu_waits_back_off_without_delaying_mach_deadlines_or_other_retries() {
        let now = Instant::now();
        let mut threads = Threads::default();
        threads.current.polling = true;
        threads.current.gpu_wait = Some((42, 0, now + UNMONITORED_WAIT));
        threads.ready.push_back((
            Thread {
                polling: true,
                wait_source: Some((WaitSource::Receive(7), None)),
                ..Thread::default()
            },
            ThreadContext::default(),
        ));
        for _ in 0..10 {
            threads.poll_wait(now);
        }
        let wait = threads.poll_wait(now);
        assert_eq!(wait.deadline, now + Duration::from_millis(16));
        assert_eq!(wait.indices, [0]);
        assert_eq!(wait.fallback, 1);
        let due = now + Duration::from_millis(3);
        threads.ready[0].0.wait_source = Some((WaitSource::Receive(7), Some(due)));
        let wait = threads.poll_wait(now);
        assert_eq!((wait.deadline, wait.fallback), (due, 0));
        threads.current.gpu_wait = None;
        assert_eq!(
            threads.poll_wait(now).deadline,
            now + Duration::from_millis(1)
        );
    }

    #[test]
    fn mixed_polls_share_one_delay_and_retry_the_earliest_timeout() {
        let now = Instant::now();
        let mut threads = Threads::default();
        let polling = |wait_source| Thread {
            polling: true,
            wait_source,
            ..Thread::default()
        };
        threads.ready.push_back((
            polling(Some((WaitSource::Receive(1), None))),
            ThreadContext::default(),
        ));
        threads
            .ready
            .push_back((polling(None), ThreadContext::default()));
        let until = now + Duration::from_micros(200);
        threads.current = polling(Some((WaitSource::Semaphore(2), Some(until))));

        let first = threads.poll_wait(now);
        assert_eq!(first.deadline, now + Duration::from_micros(125));
        assert_eq!(first.fallback, 1);
        assert_eq!(first.indices, [0, 2]);

        // The second backoff would run past the current thread's deadline.
        let second = threads.poll_wait(first.deadline);
        assert_eq!(second.deadline, until);
        assert_eq!(second.fallback, threads.ready.len());
        assert_eq!(threads.poll_wait(until).deadline, until);
    }
}

impl Threads {
    pub(super) fn diagnostic_contexts(&self) -> impl Iterator<Item=(u64,&ThreadContext)> {
        self.ready.iter().map(|(t,c)|(t.id,c)).chain(self.waiting.iter().map(|w|(w.thread.id,&w.context)))
    }
}
