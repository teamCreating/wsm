//! Darwin event queues. Duplicated descriptors share the registration list.
use super::*;
use crate::ipc::{MAX_POLL, MAX_WAIT_SOURCES, Poll, Readiness, WaitSource};
use std::cell::RefCell;
use std::io::Seek;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::System::Threading::{
    CreateWaitableTimerW, INFINITE, SetWaitableTimer, WaitForSingleObject,
};

const READ: i16 = -1;
const WRITE: i16 = -2;
const SOCK: i16 = -13;
const PROC: i16 = -5;
const SIGNAL: i16 = -6;
const SIGCHLD: u64 = 20;
const TIMER: i16 = -7;
const MACHPORT: i16 = -8;
const WORKLOOP_FILTER: i16 = -17;
const THREAD_REQUEST: u32 = 1;
const SYNC_WAIT: u32 = 4;
const SYNC_WAKE: u32 = 8;
const END_OWNERSHIP: u32 = 0x20;
const DISCOVER_OWNER: u32 = 0x80;
const IGNORE_ESTALE: u32 = 0x100;
const MACH_RCV_INVALID_NAME: u32 = 0x1000_4002;
const USER: i16 = -10;
const ADD: u16 = 1;
const DELETE: u16 = 2;
const ENABLE: u16 = 4;
const DISABLE: u16 = 8;
const ONESHOT: u16 = 16;
const CLEAR: u16 = 32;
const RECEIPT: u16 = 64;
const DISPATCH: u16 = 128;
const UDATA_SPECIFIC: u16 = 256;
const VANISHED: u16 = 512;
const ERROR: u16 = 0x4000;
const EOF: u16 = 0x8000;
const NOTE_TRIGGER: u32 = 0x0100_0000;
// EV_DISPATCH2 defers final deletion until libdispatch acknowledges
// delivery with EV_DELETE | EV_ENABLE, even for a terminal process event.
fn remove_after_delivery(flags: u16) -> bool {
    const DISPATCH2: u16 = DISPATCH | UDATA_SPECIFIC;
    flags & ONESHOT != 0 && flags & DISPATCH2 != DISPATCH2
}

const NOTE_EXIT: u32 = 0x8000_0000;
const NOTE_EXEC: u32 = 0x2000_0000;
const IMMEDIATE: u32 = 1;
const ERROR_EVENTS: u32 = 2;
const STACK_DATA: u32 = 8;
const WORKQ: u32 = 0x20;
const WORKLOOP: u32 = 0x400;

#[derive(Clone, Copy, Debug, Default)]
struct Event {
    id: u64,
    filter: i16,
    flags: u16,
    qos: u32,
    udata: u64,
    fflags: u32,
    xflags: u32,
    data: i64,
    ext: [u64; 4],
}

// The 64-bit legacy kevent is packed to four-byte alignment. kevent64_s and
// kevent_qos_s use different offsets even on the same guest.
#[derive(Clone, Copy, PartialEq)]
enum Abi {
    Legacy,
    Wide,
    Qos,
}

impl Abi {
    fn size(self) -> usize {
        match self {
            Self::Legacy => 32,
            Self::Wide => 48,
            Self::Qos => 72,
        }
    }
    fn read(self, vm: &mut VmSpace, addr: u64) -> Result<Event, i32> {
        let mut b = [0; 72];
        if !vm.guest_read_bytes(addr, &mut b[..self.size()]) {
            return Err(EFAULT);
        }
        let word = |i| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        let wide = |i| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let qos = self == Self::Qos;
        let mut ev = Event {
            id: wide(0),
            filter: word(8) as i16,
            flags: (word(8) >> 16) as u16,
            udata: wide(if qos { 16 } else { 24 }),
            fflags: word(if qos { 24 } else { 12 }),
            data: wide(if qos { 32 } else { 16 }) as i64,
            ..Event::default()
        };
        if qos {
            ev.qos = word(12);
            ev.xflags = word(28);
        }
        for (dst, i) in ev
            .ext
            .iter_mut()
            .zip(((if qos { 40 } else { 32 })..self.size()).step_by(8))
        {
            *dst = wide(i);
        }
        Ok(ev)
    }
    fn write(self, vm: &mut VmSpace, addr: u64, e: Event) -> Result<(), i32> {
        let mut b = [0; 72];
        b[..8].copy_from_slice(&e.id.to_le_bytes());
        b[8..10].copy_from_slice(&e.filter.to_le_bytes());
        b[10..12].copy_from_slice(&e.flags.to_le_bytes());
        let ext = if self == Self::Qos {
            b[12..16].copy_from_slice(&e.qos.to_le_bytes());
            b[16..24].copy_from_slice(&e.udata.to_le_bytes());
            b[24..28].copy_from_slice(&e.fflags.to_le_bytes());
            b[28..32].copy_from_slice(&e.xflags.to_le_bytes());
            b[32..40].copy_from_slice(&e.data.to_le_bytes());
            40
        } else {
            b[12..16].copy_from_slice(&e.fflags.to_le_bytes());
            b[16..24].copy_from_slice(&e.data.to_le_bytes());
            b[24..32].copy_from_slice(&e.udata.to_le_bytes());
            32
        };
        for (dst, value) in b[ext..self.size()].chunks_exact_mut(8).zip(e.ext) {
            dst.copy_from_slice(&value.to_le_bytes());
        }
        vm.guest_write_bytes(addr, &b[..self.size()])
            .then_some(())
            .ok_or(EFAULT)
    }
}

#[derive(Debug, Clone)]
struct Timer {
    due: Instant,
    interval: Duration,
}

impl Timer {
    fn new(ev: &mut Event, clock: &HostClock) -> Result<Self, i32> {
        let units = ev.fflags & 0x107;
        let value = ev.data.max(0) as u64;
        let mut delay = match units {
            0 => Duration::from_millis(value),
            1 => Duration::from_secs(value),
            2 => Duration::from_micros(value),
            4 => Duration::from_nanos(value),
            0x100 => Duration::from_nanos((value as u128 * 125 / 3).min(u64::MAX as u128) as u64),
            _ => return Err(EINVAL),
        };
        if ev.fflags & 8 != 0 {
            // NOTE_ABSOLUTE
            ev.flags |= ONESHOT;
            let now = if units == 0x100 {
                Duration::from_nanos((clock.now_ticks_24mhz() as u128 * 125 / 3) as u64)
            } else {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
            };
            delay = delay.saturating_sub(now);
        }
        ev.flags |= CLEAR;
        Ok(Self {
            due: Instant::now().checked_add(delay).ok_or(EINVAL)?,
            interval: delay.max(Duration::from_nanos(1)),
        })
    }

    fn take(&mut self, now: Instant) -> Option<i64> {
        let late = now.checked_duration_since(self.due)?;
        let interval = self.interval.as_nanos();
        let ticks = 1 + late.as_nanos() / interval;
        // Keep the original cadence even if dispatch missed several firings.
        self.due = now - Duration::from_nanos((late.as_nanos() % interval) as u64) + self.interval;
        Some(ticks.min(i64::MAX as u128) as i64)
    }
}

#[derive(Clone, Debug, Default)]
struct Registration {
    vanished: bool,
    exec_generation: u32,
    reported_children: std::collections::BTreeSet<u32>,
    event: Event,
    disabled: bool,
    triggered: bool,
    timer: Option<Timer>,
    last_data: Option<i64>,
}

// Match the enabled Mach/PROC registrations in the exact order in which
// ready() visits them. Each scan gets a fresh snapshot. In particular, never
// reuse the previous scan after sleeping or yielding to another guest thread.
#[derive(Default)]
struct Scan {
    queries: Vec<Poll>,
    offset: usize,
    results: std::vec::IntoIter<Readiness>,
}

impl Scan {
    fn use_wakeup(&mut self, prefix: Vec<(Poll, Readiness)>) {
        // Only reuse the read-only prefix for the very same registration
        // order. Local timers and user events still run in their usual order.
        if !prefix.is_empty()
            && self
                .queries
                .iter()
                .take(prefix.len())
                .eq(prefix.iter().map(|(q, _)| q))
        {
            self.offset = prefix.len();
            self.results = prefix
                .into_iter()
                .map(|(_, r)| r)
                .collect::<Vec<_>>()
                .into_iter();
        }
    }

    fn include<'a>(&mut self, notes: impl Iterator<Item = &'a Registration>) {
        self.queries
            .extend(notes.filter(|n| !n.disabled).filter_map(|n| {
                let id = n.event.id as u32;
                match n.event.filter {
                    MACHPORT => Some(Poll::Port(id)),
                    PROC => Some(Poll::Process(id)),
                    _ => None,
                }
            }));
    }

    // Delay IPC until the first relevant note. A local event may already
    // fill the caller's output buffer, especially on a workloop.
    fn next(&mut self, ipc: &mut Client) -> Option<Readiness> {
        if self.results.len() == 0 && self.offset < self.queries.len() {
            let end = (self.offset + MAX_POLL).min(self.queries.len());
            if end - self.offset == 1 {
                self.offset = end;
                return None;
            }
            let batch = self.queries[self.offset..end].to_vec();
            self.offset = end;
            self.results = ipc.poll(batch).into_iter();
            if self.results.len() == 0 {
                self.queries.clear();
            }
        }
        self.results.next()
    }

    // A receive can change the head seen by other registrations, including
    // overlapping port sets. Discard the stale results, but retain the query
    // suffix so launchd doesn't switch to one RPC per remaining registration.
    fn after_receive(&mut self) {
        self.offset -= self.results.len();
        self.results = Default::default();
    }
}

type Key = (u64, i16, Option<u64>);
#[derive(Default, Debug, Clone)]
pub(super) struct Queue(Rc<RefCell<BTreeMap<Key, Registration>>>);

impl Queue {
    pub(super) fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(super) fn append_wait_sources(&self, sources: &mut Vec<WaitSource>, deadline: &mut Instant) {
        // While every thread is parked, Mach delivery wakes us directly.
        // Respect local timers and keep the short poll for external events
        // and any port which could not fit into the session request.
        let mut needs_poll = false;
        for note in self.0.borrow().values().filter(|n| !n.disabled) {
            match note.event.filter {
                MACHPORT if sources.len() < MAX_WAIT_SOURCES => {
                    sources.push(WaitSource::MachPort(note.event.id as u32));
                }
                PROC if sources.len() < MAX_WAIT_SOURCES => {
                    sources.push(WaitSource::Process {
                        pid: note.event.id as u32,
                        exec: (note.event.fflags & NOTE_EXEC != 0).then_some(note.exec_generation),
                        exit: note.event.fflags & NOTE_EXIT != 0,
                    });
                }
                TIMER => {
                    if let Some(timer) = &note.timer {
                        *deadline = (*deadline).min(timer.due);
                    } else {
                        needs_poll = true;
                    }
                }
                USER | WORKLOOP_FILTER if !note.triggered => {}
                _ => needs_poll = true,
            }
        }
        if needs_poll {
            *deadline = (*deadline).min(Instant::now() + Duration::from_millis(2));
        }
    }
}

fn active_workloop(workloops: &BTreeMap<u64, Queue>, id: u64, queue: &Queue) -> bool {
    workloops.get(&id).is_some_and(|current| current.same(queue))
}

#[derive(Default)]
pub(super) struct Queues {
    workq: Queue,
    workloops: BTreeMap<u64, Queue>,
    // A synchronous owner services the loop instead of a workqueue thread.
    owners: BTreeMap<u64, u32>,
    wait_timer: Option<OwnedHandle>,
    pending: BTreeMap<u64, (Instant, Option<Duration>)>,
}

impl Queues {
    fn wait(&mut self, delay: Duration) -> Result<(), i32> {
        if delay.is_zero() {
            return Ok(());
        }
        // Negative Win32 due times are relative offsets in 100 ns units.
        let due = -(delay.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64);
        // SAFETY: Only a successful CreateWaitableTimerW hands ownership to
        // OwnedHandle. The handle and due time outlive both Win32 calls.
        unsafe {
            if self.wait_timer.is_none() {
                let handle = CreateWaitableTimerW(std::ptr::null(), 0, std::ptr::null());
                if handle.is_null() {
                    return Err(ENOMEM);
                }
                self.wait_timer = Some(OwnedHandle::from_raw_handle(handle));
            }
            let handle = self.wait_timer.as_ref().unwrap().as_raw_handle();
            if SetWaitableTimer(handle, &due, 0, None, std::ptr::null(), 0) == 0
                || WaitForSingleObject(handle, INFINITE) != 0
            {
                return Err(EINVAL);
            }
        }
        Ok(())
    }
}

impl DarwinProcess {
    fn idle_workqs(&self) -> impl Iterator<Item = (u64, &Queue)> {
        std::iter::once((0, &self.events.workq))
            .chain(self.events.workloops.iter().map(|(&id, q)| (id, q)))
            .filter(move |(id, q)| !self.events.owners.contains_key(id) && !self.workq_busy(q))
    }

    pub(super) fn has_workq_watch(&self) -> bool {
        self.idle_workqs().any(|(_, q)| {
            q.0.borrow()
                .values()
                .any(|n| !n.disabled && (n.event.filter != WORKLOOP_FILTER || n.triggered))
        })
    }

    pub(super) fn append_workq_ports(&self, sources: &mut Vec<WaitSource>, deadline: &mut Instant) {
        // Explicit thread waits take priority. A normal workqueue scan still
        // checks all registrations, including any beyond the IPC batch limit.
        for (_, queue) in self.idle_workqs() {
            queue.append_wait_sources(sources, deadline);
        }
    }

    pub(super) fn return_workq_events(
        &mut self,
        id: u64,
        queue: &Queue,
        addr: u64,
        count: u32,
    ) -> Result<(), i32> {
        if count == 0 {
            return Ok(());
        }
        if count > i32::MAX as u32 {
            return Err(EINVAL);
        }
        // workloop_ctl can retire the loop during the upcall. Finish parking
        // that worker without replaying changes onto a new loop with the same id.
        if id != 0 && !active_workloop(&self.events.workloops, id, queue) {
            return Ok(());
        }
        for i in 0..count {
            let at = addr
                .checked_add(i as u64 * Abi::Qos.size() as u64)
                .ok_or(EFAULT)?;
            let change = Abi::Qos.read(&mut self.vm, at)?;
            if self.trace_syscalls {
                eprintln!("[wsm] return workq {change:x?}");
            }
            self.change(queue, change)?;
        }
        Ok(())
    }

    pub(super) fn take_workq_event(
        &mut self,
        buffer: u64,
        data: u64,
        size: u64,
        wakeup: Vec<(Poll, Readiness)>,
    ) -> Option<(u64, Queue, u32)> {
        let queues = self
            .idle_workqs()
            .map(|(id, q)| (id, q.clone()))
            .collect::<Vec<_>>();
        let mut scan = Scan::default();
        for (_, queue) in &queues {
            scan.include(queue.0.borrow().values());
        }
        scan.use_wakeup(wakeup);
        for (id, queue) in queues {
            let mut notes = queue.0.borrow_mut();
            let mut payload = DataBuffer {
                base: data,
                left: size,
                stack: true,
            };
            for (&key, note) in notes.iter_mut() {
                if note.disabled {
                    continue;
                }
                if let Some(ev) = self.ready(note, &mut payload, &mut scan) {
                    Abi::Qos.write(&mut self.vm, buffer, ev).ok()?;
                    if remove_after_delivery(ev.flags) {
                        notes.remove(&key);
                    } else if ev.flags & DISPATCH != 0 {
                        note.disabled = true;
                    }
                    drop(notes);
                    return Some((id, queue, ev.qos));
                }
            }
        }
        None
    }

    pub(super) fn sys_workloop_ctl(&mut self, cmd: u64, addr: u64, len: u64) {
        match self.workloop_ctl(cmd, addr, len) {
            Ok(()) => self.set_bsd_ok(0),
            Err(errno) => self.set_bsd_err(errno),
        }
    }

    fn workloop_ctl(&mut self, cmd: u64, addr: u64, len: u64) -> Result<(), i32> {
        // kqueue_workloop_params is packed and begins with a byte count.
        if !(16..=i32::MAX as u64).contains(&len) {
            return Err(EINVAL);
        }
        let mut params = [0; 36];
        if !self
            .vm
            .guest_read_bytes(addr, &mut params[..len.min(36) as usize])
        {
            return Err(EFAULT);
        }
        let word = |i| u32::from_le_bytes(params[i..i + 4].try_into().unwrap());
        let id = u64::from_le_bytes(params[8..16].try_into().unwrap());
        if word(0) as u64 != len || matches!(id, 0 | u64::MAX) {
            return Err(EINVAL);
        }
        match cmd {
            1 => {
                let flags = word(4);
                if flags & !7 != 0 {
                    // Work intervals and permanently bound threads need kernel
                    // objects beyond the task-local dispatch queues.
                    return Err(ENOTSUP);
                }
                if flags == 0
                    || flags & 1 != 0 && !(1..=63).contains(&word(16))
                    || flags & 2 != 0 && !matches!(word(20), 1 | 2 | 4)
                    || flags & 4 != 0
                        && (!(1..=100).contains(&word(24)) || !(1..=0xff_ffff).contains(&word(28)))
                {
                    return Err(EINVAL);
                }
                let std::collections::btree_map::Entry::Vacant(entry) =
                    self.events.workloops.entry(id)
                else {
                    return Err(EEXIST);
                };
                entry.insert(Queue::default());
                Ok(())
            }
            2 => {
                self.events.workloops.remove(&id).ok_or(ENOENT)?;
                self.events.owners.remove(&id);
                self.wake_workloop(id, None);
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    pub(super) fn sys_kevent(&mut self, num: u32, indirect: bool) {
        let start = usize::from(indirect);
        let args = self.ctx.x[start..start + 8].try_into().unwrap();
        match self.kevent(num, args) {
            Ok(Some(n)) => self.set_bsd_ok(n as u64),
            Ok(None) => {} // retry this SVC when the scheduler resumes us
            Err(errno) => self.set_bsd_err(errno),
        }
    }

    fn kevent(&mut self, num: u32, a: [u64; 8]) -> Result<Option<usize>, i32> {
        let tid = self.thread_id();
        let retry = self.events.pending.remove(&tid);
        let (abi, flags, timeout) = match num {
            363 => (Abi::Legacy, 0, a[5]),
            369 => (Abi::Wide, a[5] as u32, a[6]),
            _ => (Abi::Qos, a[7] as u32, 0),
        };
        let changes = usize::try_from(a[2] as i32).map_err(|_| EINVAL)?;
        let capacity = usize::try_from(a[4] as i32).map_err(|_| EINVAL)?;
        let queue = if num == 375 && flags & WORKLOOP != 0 {
            let exists = self.events.workloops.contains_key(&a[0]);
            if flags & 0x20000 != 0 && !exists {
                return Err(ENOENT);
            }
            if flags & 0x40000 != 0 && exists && retry.is_none() {
                return Err(EEXIST);
            }
            self.events.workloops.entry(a[0]).or_default().clone()
        } else if abi == Abi::Qos && flags & WORKQ != 0 {
            self.events.workq.clone()
        } else {
            match &self.fds.get(&(a[0] as i32)).ok_or(EBADF)?.kind {
                FdKind::Kqueue(q) => q.clone(),
                _ => return Err(EINVAL),
            }
        };
        let timeout = if let Some((_, timeout)) = retry {
            timeout
        } else if flags & IMMEDIATE != 0 {
            Some(Duration::ZERO)
        } else if timeout != 0 {
            let mut buf = [0; 16];
            if !self.vm.guest_read_bytes(timeout, &mut buf) {
                return Err(EFAULT);
            }
            let sec = u64::from_le_bytes(buf[..8].try_into().unwrap());
            let nsec = u64::from_le_bytes(buf[8..].try_into().unwrap());
            if nsec >= 1_000_000_000 || sec > i64::MAX as u64 {
                return Err(EINVAL);
            }
            Some(Duration::new(sec, nsec as u32))
        } else {
            None
        };
        let mut received = 0;
        let at =
            |base: u64, index: usize| base.checked_add((index * abi.size()) as u64).ok_or(EFAULT);
        let mut sync_wait = None;
        // A yielded wait has already applied its changelist, including timers.
        for i in 0..if retry.is_some() { 0 } else { changes } {
            let mut ev = abi.read(&mut self.vm, at(a[1], i)?)?;
            if self.trace_syscalls {
                eprintln!("[wsm] kevent flags={flags:#x} {ev:x?}");
            }
            let wait = ev.filter == WORKLOOP_FILTER && ev.fflags & SYNC_WAIT != 0;
            let result = if wait && sync_wait.is_some() {
                Err(EINVAL)
            } else {
                self.change(&queue, ev)
            };
            if wait && result.is_ok() {
                sync_wait = Some(ev.id);
            }
            if result.is_err() || ev.flags & RECEIPT != 0 {
                if received == capacity {
                    result?;
                    continue;
                }
                ev.flags = ERROR;
                ev.data = result.err().unwrap_or(0) as i64;
                abi.write(&mut self.vm, at(a[3], received)?, ev)?;
                received += 1;
            }
        }
        if let Some(ident) = sync_wait {
            // NOTE_WL_SYNC_WAIT blocks inside the change, even with
            // KEVENT_FLAG_IMMEDIATE. Do not replay the changelist on wake.
            let key = (ident, WORKLOOP_FILTER, None);
            if queue
                .0
                .borrow()
                .get(&key)
                .is_some_and(|note| note.event.fflags & SYNC_WAKE == 0)
            {
                self.park_workloop(a[0], ident, received as u64);
                return Ok(None);
            }
        }
        if received != 0 || capacity == 0 || flags & ERROR_EVENTS != 0 {
            return Ok(Some(received));
        }
        let mut data = DataBuffer::default();
        if abi == Abi::Qos && a[6] != 0 {
            let mut b = [0; 8];
            if !self.vm.guest_read_bytes(a[6], &mut b) {
                return Err(EFAULT);
            }
            data = DataBuffer {
                base: a[5],
                left: u64::from_le_bytes(b),
                stack: flags & STACK_DATA != 0,
            };
        }
        let started = retry.map_or_else(Instant::now, |(start, _)| start);
        loop {
            if self.ipc.pending_termination().is_some() {
                return Err(4); // EINTR
            }
            let mut sleep = Duration::MAX;
            // One pass per call delivers level-triggered notes at most once.
            let mut notes = queue.0.borrow_mut();
            let mut scan = Scan::default();
            scan.include(notes.values());
            let mut remove = vec![];
            for (&key, note) in notes.iter_mut() {
                if note.disabled
                    || (note.event.filter == WORKLOOP_FILTER
                        && self.events.owners.contains_key(&a[0]))
                {
                    continue;
                }
                let mut updated = note.clone();
                if let Some(ev) = self.ready(&mut updated, &mut data, &mut scan) {
                    abi.write(&mut self.vm, at(a[3], received)?, ev)?;
                    *note = updated;
                    if remove_after_delivery(ev.flags) {
                        remove.push(key);
                    } else if ev.flags & DISPATCH != 0 {
                        note.disabled = true;
                    }
                    received += 1;
                    if received == capacity {
                        break;
                    }
                } else {
                    *note = updated;
                    if let Some(t) = &note.timer {
                        sleep = sleep.min(t.due.saturating_duration_since(Instant::now()));
                    } else if !matches!(note.event.filter, USER | MACHPORT | PROC) {
                        // File offsets live outside the session kernel.
                        sleep = sleep.min(Duration::from_millis(5));
                    }
                }
            }
            for key in remove {
                notes.remove(&key);
            }
            drop(notes);
            if received != 0 {
                if abi == Abi::Qos
                    && a[6] != 0
                    && !self.vm.guest_write_bytes(a[6], &data.left.to_le_bytes())
                {
                    return Err(EFAULT);
                }
                return Ok(Some(received));
            }
            if let Some(limit) = timeout {
                let remaining = limit.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Ok(Some(0));
                }
                sleep = sleep.min(remaining);
            }
            if self.defer_event_wait(&queue, timeout.and_then(|d| started.checked_add(d))) {
                self.events.pending.insert(tid, (started, timeout));
                return Ok(None);
            }
            // The last runnable thread can block in the session just like
            // a parked workqueue. Registration rechecks readiness under the
            // kernel lock, closing the race with an intervening send or exit.
            let mut deadline = Instant::now() + sleep.min(Duration::from_millis(50));
            let mut sources = Vec::new();
            queue.append_wait_sources(&mut sources, &mut deadline);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if sources.is_empty() {
                self.events.wait(remaining)?;
            } else if !remaining.is_zero() {
                self.ipc
                    .wait_for_sources(sources, remaining.as_nanos().div_ceil(1000) as u32);
            }
        }
    }

    fn ready(
        &mut self,
        note: &mut Registration,
        data: &mut DataBuffer,
        scan: &mut Scan,
    ) -> Option<Event> {
        let mut ev = note.event;
        if note.vanished {
            ev.flags |= VANISHED | ONESHOT;
            ev.fflags = 0;
            ev.data = 0;
            return Some(ev);
        }
        // EV_VANISHED on input requests notification on teardown. Echoing
        // this flag on readiness makes libdispatch treat a live port as dead.
        ev.flags &= !VANISHED;
        match ev.filter {
            WORKLOOP_FILTER => {
                if !note.triggered {
                    return None;
                }
                // A synchronous drainer may have taken this request after
                // registration. libdispatch debounces the enqueued bit at
                // ext[1]. Leave the note pending until requeued or deleted.
                if ev.ext[1] != 0
                    && ev.ext[2] & ev.ext[3] & 1 != 0
                    && self.vm.read_u64(ev.ext[1])? & 1 == 0
                {
                    return None;
                }
                note.triggered = false;
                ev.fflags = THREAD_REQUEST;
                ev.ext = [0; 4];
            }
            USER => {
                if !note.triggered {
                    return None;
                }
                if ev.flags & CLEAR != 0 {
                    note.triggered = false;
                }
            }
            TIMER => {
                ev.data = note.timer.as_mut()?.take(Instant::now())?;
                ev.fflags = 0;
            }
            SIGNAL if ev.id == SIGCHLD => {
                // A dispatch signal source expects a count, then reaps all
                // children with waitpid(WNOHANG). Keep their wait status.
                note.reported_children
                    .retain(|pid| self.children.contains_key(pid));
                ev.data = 0;
                for (&pid, child) in &mut self.children {
                    if !note.reported_children.contains(&pid)
                        && matches!(child.try_wait(), Ok(Some(_)))
                    {
                        note.reported_children.insert(pid);
                        ev.data += 1;
                    }
                }
                if ev.data == 0 {
                    return None;
                }
                ev.fflags = 0;
            }
            PROC => {
                let generation = match scan.next(&mut self.ipc) {
                    Some(Readiness::Process(generation)) => generation,
                    _ => self.ipc.process_generation(ev.id as u32),
                };
                match generation {
                    Some(generation)
                        if generation != note.exec_generation && ev.fflags & NOTE_EXEC != 0 =>
                    {
                        // Multiple image changes between reads coalesce. Keep
                        // the registration for subsequent exec or exit events.
                        note.exec_generation = generation;
                        ev.fflags = NOTE_EXEC;
                    }
                    None if ev.fflags & NOTE_EXIT != 0 => {
                        ev.fflags = NOTE_EXIT;
                        ev.flags |= EOF | ONESHOT;
                    }
                    _ => return None,
                }
                ev.data = 0;
            }
            SOCK => {
                let socket = self.socket(ev.id as i32)?;
                let (state, error) = socket.connection_events();
                ev.fflags &= state;
                if ev.fflags == 0 || note.last_data == Some(i64::from(ev.fflags)) {
                    return None;
                }
                note.last_data = Some(i64::from(ev.fflags));
                ev.data = i64::from(error);
            }
            READ | WRITE => {
                let entry = self.fds.get_mut(&(ev.id as i32))?;
                let available = match (&mut entry.kind, ev.filter) {
                    (FdKind::Necp(fd), READ) => i64::from(fd.ready()),
                    (FdKind::Socket(socket), filter) => {
                        let (size, eof) = socket.event(filter == WRITE);
                        if eof {ev.flags |= EOF;}
                        size
                    }
                    (FdKind::Pipe(file), READ) if entry.flags & 3 == 0 => {
                        match pipe::available(file) {
                            Some(n) => i64::from(n),
                            None => {
                                ev.flags |= EOF;
                                0
                            }
                        }
                    }
                    (FdKind::Pipe(_), WRITE) if entry.flags & 3 == 1 => 1,
                    (FdKind::File { file, .. }, READ) => {
                        let len = file.metadata().ok()?.len();
                        len.saturating_sub(file.stream_position().ok()?) as i64
                    }
                    (
                        FdKind::Dir {
                            entries, offset, ..
                        },
                        READ,
                    ) => entries.len().saturating_sub(*offset) as i64,
                    (FdKind::DevNull | FdKind::Stdin, READ) => {
                        ev.flags |= EOF;
                        0
                    }
                    (FdKind::DevRandom | FdKind::DevZero, READ) => 1,
                    (
                        FdKind::Stdout | FdKind::Stderr | FdKind::DevNull | FdKind::File { .. },
                        WRITE,
                    ) => 1,
                    _ => return None,
                };
                let threshold = if ev.fflags & 1 != 0 {
                    ev.data.max(1)
                } else {
                    1
                };
                if available < threshold && ev.flags & EOF == 0 {
                    note.last_data = None;
                    return None;
                }
                if ev.flags & CLEAR != 0 && note.last_data == Some(available) {
                    return None;
                }
                note.last_data = Some(available);
                ev.data = available;
                ev.fflags = 0;
            }
            MACHPORT => {
                let head = match scan.next(&mut self.ipc) {
                    Some(Readiness::Port(head)) => head,
                    _ => self.ipc.peek_port(ev.id as u32),
                };
                match head {
                    Ok(None) => return None,
                    // A disconnected session is not a destroyed receive right.
                    Err(MACH_RCV_INVALID_NAME) => {
                        ev.flags |= ONESHOT
                            | if note.event.flags & VANISHED != 0 {
                                VANISHED
                            } else {
                                EOF
                            };
                        ev.fflags = 0;
                        ev.data = 0;
                    }
                    Err(_) => return None,
                    Ok(Some((member, len))) => {
                        if ev.fflags & 2 != 0 {
                            self.receive_event(&mut ev, data, len);
                            scan.after_receive();
                        } else {
                            ev.data = member as i64;
                            ev.fflags = 0;
                        }
                    }
                }
            }
            _ => return None,
        }
        Some(ev)
    }

    fn receive_event(&mut self, ev: &mut Event, data: &mut DataBuffer, len: u32) {
        let inline = ev.ext[1] == 0;
        let (mut addr, available) = if inline {
            (data.base, data.left)
        } else {
            (ev.ext[0], ev.ext[1])
        };
        let used = u64::from(len + crate::ipc::trailer_size(ev.fflags));
        if used > available && ev.fflags & 4 != 0 {
            ev.fflags = MACH_RCV_TOO_LARGE as u32;
            ev.ext[1] = len as u64;
            return;
        }
        if inline && data.stack && used <= available {
            let Some(top) = addr.checked_add(available - used) else {
                ev.fflags = MACH_RCV_INVALID_DATA as u32;
                return;
            };
            addr = top;
        }
        let size = available.min(used) as u32;
        // MACH_RCV_MSG | MACH_RCV_TIMEOUT. A competing receive cannot block
        // the worker after the non-consuming readiness check.
        ev.fflags = self.ipc.mach_msg(
            &mut self.vm,
            0,
            0,
            addr,
            size,
            ev.id as u32,
            (ev.fflags & !1 | 0x102) as u64,
            0,
        );
        ev.data = 0;
        ev.ext[0] = addr;
        ev.ext[1] = 0;
        if ev.fflags == 0 {
            ev.ext[1] = used;
            if inline {
                data.left -= used;
                if !data.stack {
                    data.base += used;
                }
            }
        }
    }

    pub(super) fn forget_fd(&mut self, fd: i32) {
        let forget = |queue: &Queue| {
            queue.0.borrow_mut().retain(|&(id, filter, _), note| {
                if id != fd as u64 || !matches!(filter, READ | WRITE | SOCK) {
                    return true;
                }
                // libdispatch can close the descriptor before submitting its
                // deferred EV_DELETE. Keep EV_DISPATCH2 registrations detached
                // from any reused file number until the acknowledgement.
                const NOTIFY: u16 = VANISHED | DISPATCH | UDATA_SPECIFIC;
                note.vanished = note.event.flags & NOTIFY == NOTIFY;
                note.vanished
            });
        };
        for entry in self.fds.values() {
            if let FdKind::Kqueue(q) = &entry.kind {
                forget(q);
            }
        }
        forget(&self.events.workq);
        self.events.workloops.values().for_each(forget);
    }

    fn change(&mut self, queue: &Queue, mut ev: Event) -> Result<(), i32> {
        let key = (
            ev.id,
            ev.filter,
            (ev.flags & UDATA_SPECIFIC != 0).then_some(ev.udata),
        );
        let mut notes = queue.0.borrow_mut();
        if ev.filter == WORKLOOP_FILTER {
            let id = self
                .events
                .workloops
                .iter()
                .find_map(|(&id, q)| q.same(queue).then_some(id))
                .ok_or(EINVAL)?;
            if ev.fflags & THREAD_REQUEST != 0 && ev.id != id {
                return Err(EINVAL);
            }
            let mut stale = false;
            if ev.ext[1] != 0 {
                let state = self.vm.read_u64(ev.ext[1]).ok_or(EFAULT)?;
                stale = (state ^ ev.ext[3]) & ev.ext[2] != 0;
                if !stale && ev.fflags & DISCOVER_OWNER != 0 {
                    // The low two bits of the Mach thread name hold queue flags.
                    let owner = state as u32 & !3;
                    if owner != 0 {
                        self.events.owners.insert(id, owner);
                    }
                }
            }
            // XNU applies END_OWNERSHIP even on an ignored stale update.
            if ev.fflags & END_OWNERSHIP != 0
                && self.events.owners.get(&id) == Some(&(self.current_thread_name() & !3))
            {
                self.events.owners.remove(&id);
            }
            if stale {
                return if ev.fflags & IGNORE_ESTALE != 0 {
                    Ok(())
                } else {
                    Err(70)
                };
            }
            if ev.fflags & (SYNC_WAIT | SYNC_WAKE) != 0 {
                let previous = notes.get(&key).map_or(0, |n| n.event.fflags);
                if ev.flags & ADD == 0 && !notes.contains_key(&key) {
                    return Err(ENOENT);
                }
                // XNU filt_wlupdate merges command bits on touch. libdispatch
                // may refresh a speculative wake with DISCOVER_OWNER before
                // the waiter runs. The wake stays latched until EV_DELETE.
                if ev.fflags & SYNC_WAKE != 0 || ev.flags & DELETE != 0 {
                    self.wake_workloop(id, Some(ev.id));
                }
                if ev.flags & DELETE != 0 {
                    notes.remove(&key);
                } else {
                    ev.fflags |= previous & (SYNC_WAIT | SYNC_WAKE);
                    notes.insert(
                        key,
                        Registration {
                            event: ev,
                            disabled: true,
                            ..Registration::default()
                        },
                    );
                }
                return Ok(());
            }
        }
        if ev.flags & DELETE != 0 {
            let removed = notes.remove(&key);
            // NOTE_WL_THREAD_REQUEST may already have been consumed by a
            // Mach event on the same workloop. ADD | DELETE completes it.
            if ev.filter == WORKLOOP_FILTER && ev.flags & ADD != 0 {
                return Ok(());
            }
            return removed.map(|_| ()).ok_or(ENOENT);
        }
        if ev.flags & ADD != 0 {
            let mut note = Registration::default();
            match ev.filter {
                SOCK => {
                    let fd = i32::try_from(ev.id).map_err(|_| EBADF)?;
                    self.socket(fd).ok_or(EBADF)?;
                }
                READ | WRITE => {
                    let fd = i32::try_from(ev.id).map_err(|_| EBADF)?;
                    let desc = self.fds.get(&fd).ok_or(EBADF)?;
                    if matches!(desc.kind, FdKind::Kqueue(_)) {
                        return Err(EINVAL);
                    }
                }
                SIGNAL if ev.id == SIGCHLD => {
                    ev.flags |= CLEAR;
                    for (&pid, child) in &mut self.children {
                        if matches!(child.try_wait(), Ok(Some(_))) {
                            note.reported_children.insert(pid);
                        }
                    }
                }
                PROC => {
                    let pid = u32::try_from(ev.id).map_err(|_| 3)?;
                    note.exec_generation = self.ipc.process_generation(pid).ok_or(3)?; // ESRCH
                    ev.flags |= CLEAR;
                }
                MACHPORT => {
                    self.ipc
                        .ready_port(u32::try_from(ev.id).map_err(|_| EINVAL)?)
                        .map_err(|_| ENOENT)?;
                }
                WORKLOOP_FILTER => {
                    note.triggered = ev.fflags & THREAD_REQUEST != 0;
                }
                TIMER => note.timer = Some(Timer::new(&mut ev, &self.clock)?),
                USER => {
                    note.triggered = ev.fflags & NOTE_TRIGGER != 0;
                    ev.fflags &= 0x00ff_ffff;
                }
                _ => return Err(EINVAL),
            }
            note.disabled = ev.flags & DISABLE != 0;
            ev.flags &= !(RECEIPT | ENABLE | DISABLE | ERROR | EOF);
            note.event = ev;
            notes.insert(key, note);
        } else {
            let note = notes.get_mut(&key).ok_or(ENOENT)?;
            if ev.flags & (ENABLE | DISABLE) != 0 {
                note.disabled = ev.flags & DISABLE != 0;
                note.last_data = None;
            }
            if ev.filter == USER {
                let bits = ev.fflags & 0x00ff_ffff;
                match ev.fflags >> 30 {
                    1 => note.event.fflags &= bits,
                    2 => note.event.fflags |= bits,
                    3 => note.event.fflags = bits,
                    _ => {}
                }
                note.triggered |= ev.fflags & NOTE_TRIGGER != 0;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct DataBuffer {
    base: u64,
    left: u64,
    stack: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workq_wait_tracks_enabled_mach_ports_without_consuming_messages() {
        let mut ipc = Client::default();
        let queue = Queue::default();
        let timer = ipc.timer_create();
        let set = ipc.allocate(3).unwrap();
        assert_eq!(ipc.member(timer, set, -22), 0);
        for (id, filter, disabled) in [
            (0, MACHPORT, true),
            (1, USER, false),
            (set, MACHPORT, false),
        ] {
            let event = Event {
                id: id.into(),
                filter,
                ..Event::default()
            };
            queue.0.borrow_mut().insert(
                (event.id, filter, None),
                Registration {
                    event,
                    disabled,
                    ..Registration::default()
                },
            );
        }
        let recv = ipc.allocate(1).unwrap();
        let mut sources = vec![WaitSource::Receive(recv); MAX_WAIT_SOURCES - 1];
        let initial = Instant::now() + Duration::from_millis(50);
        let mut deadline = initial;
        queue.append_wait_sources(&mut sources, &mut deadline);
        assert_eq!(deadline, initial);
        queue.append_wait_sources(&mut sources, &mut deadline);
        assert!(deadline < initial);
        assert_eq!(sources.len(), MAX_WAIT_SOURCES);
        assert!(matches!(sources.last(), Some(WaitSource::MachPort(name)) if *name == set));
        assert_eq!(ipc.timer_arm(timer, 0, 0), 0);
        assert_eq!(
            ipc.wait_for_sources(sources, 4000),
            Some(MAX_WAIT_SOURCES - 1)
        );
        assert_eq!(ipc.ready_port(set), Ok(timer));
    }

    #[test]
    fn workq_wakeup_reuses_only_the_matching_prefix_and_keeps_the_set_head() {
        let mut ipc = Client::default();
        let port = ipc.allocate(1).unwrap();
        let timer = ipc.timer_create();
        let set = ipc.allocate(3).unwrap();
        assert_eq!(ipc.member(timer, set, -22), 0);
        let pid = ipc.pid();
        let sources = vec![
            WaitSource::Receive(port),
            WaitSource::Process {
                pid,
                exec: Some(0),
                exit: true,
            },
            WaitSource::MachPort(port),
            WaitSource::MachPort(set),
            WaitSource::MachPort(port),
        ];
        assert!(ipc.wait_for_events(sources.clone(), 0, 1).is_none());
        assert_eq!(ipc.timer_arm(timer, 0, 0), 0);
        let (index, prefix) = ipc.wait_for_events(sources.clone(), 4000, 1).unwrap();
        assert_eq!(index, 3);
        let mut scan = Scan {
            queries: vec![
                Poll::Process(pid),
                Poll::Port(port),
                Poll::Port(set),
                Poll::Port(port),
            ],
            ..Default::default()
        };
        scan.use_wakeup(prefix);
        assert_eq!(scan.offset, 3);
        assert_eq!(scan.next(&mut ipc), Some(Readiness::Process(Some(0))));
        assert_eq!(scan.next(&mut ipc), Some(Readiness::Port(Ok(None))));
        assert_eq!(
            scan.next(&mut ipc),
            Some(Readiness::Port(Ok(Some((timer, 48)))))
        );
        assert_eq!(ipc.ready_port(set), Ok(timer));
        let (_, prefix) = ipc.wait_for_events(sources, 0, 1).unwrap();
        let mut changed = Scan {
            queries: vec![Poll::Port(set)],
            ..Default::default()
        };
        changed.use_wakeup(prefix);
        assert_eq!(changed.offset, 0);
        assert_eq!(changed.results.len(), 0);
        let (_, direct) = ipc
            .wait_for_events(vec![WaitSource::Receive(set)], 0, 1)
            .unwrap();
        assert!(direct.is_empty());
    }

    #[test]
    fn retired_workloop_return_cannot_target_a_reused_id() {
        let mut workloops = BTreeMap::new();
        let original = Queue::default();
        workloops.insert(91, original.clone());
        assert!(active_workloop(&workloops, 91, &original));

        workloops.remove(&91);
        assert!(!active_workloop(&workloops, 91, &original));

        let replacement = Queue::default();
        workloops.insert(91, replacement.clone());
        assert!(!active_workloop(&workloops, 91, &original));
        assert!(active_workloop(&workloops, 91, &replacement));
    }

    #[test]
    fn receive_refreshes_unread_notes_as_a_batch() {
        let mut ipc = Client::default();
        let port = ipc.allocate(1).unwrap();
        let mut scan = Scan {
            queries: vec![Poll::Port(port), Poll::Port(port), Poll::Process(ipc.pid())],
            ..Default::default()
        };
        assert_eq!(scan.next(&mut ipc), Some(Readiness::Port(Ok(None))));
        assert_eq!(ipc.destroy(port), 0);
        scan.after_receive();
        assert_eq!(
            scan.next(&mut ipc),
            Some(Readiness::Port(Err(MACH_RCV_INVALID_NAME)))
        );
        assert_eq!(scan.results.len(), 1);
        assert_eq!(scan.next(&mut ipc), Some(Readiness::Process(Some(0))));
        assert_eq!(scan.next(&mut ipc), None);
    }

    #[test]
    fn poll_batches_only_enabled_session_notes_and_refreshes_at_the_chunk_boundary() {
        let mut ipc = Client::default();
        let pid = ipc.pid();
        ipc.claim_init().unwrap();
        let port = ipc.allocate(1).unwrap();
        let note = |id: u32, filter, disabled| Registration {
            event: Event {
                id: id.into(),
                filter,
                ..Default::default()
            },
            disabled,
            ..Default::default()
        };
        let mut scan = Scan::default();
        scan.include(
            [
                note(port, MACHPORT, true),
                note(1, PROC, false),
                note(0, USER, false),
                note(pid, PROC, false),
            ]
            .iter(),
        );
        let watches = vec![note(port, MACHPORT, false); MAX_POLL];
        scan.include(watches.iter());
        assert_eq!(scan.next(&mut ipc), Some(Readiness::Process(Some(0))));
        // The original task ID is hidden after adopting PID 1.
        assert_eq!(scan.next(&mut ipc), Some(Readiness::Process(None)));
        assert_eq!(ipc.destroy(port), 0);
        // The remaining results from the first call are a single snapshot.
        for _ in 2..MAX_POLL {
            assert_eq!(scan.next(&mut ipc), Some(Readiness::Port(Ok(None))));
        }
        // The following chunk is polled lazily and observes the lost right.
        for _ in 0..2 {
            assert_eq!(
                scan.next(&mut ipc),
                Some(Readiness::Port(Err(MACH_RCV_INVALID_NAME)))
            );
        }
        assert_eq!(scan.next(&mut ipc), None);
    }
}
