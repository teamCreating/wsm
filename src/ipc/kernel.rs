use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows_sys::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};

type Id = u64;
static TRACING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static MARKS: Mutex<Vec<(i64, &'static str, Id, Id, Id, Id)>> = Mutex::new(Vec::new());
fn mark(kind: &'static str, a: Id, b: Id, c: Id, d: Id) {
    if TRACING.load(std::sync::atomic::Ordering::Relaxed) {
        let mut q = 0;
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut q) };
        let mut v = MARKS.lock().unwrap();
        if v.len() < 50000 { v.push((q, kind, a, b, c, d)); }
    }
}
mod display;
mod disk_match;
mod fileport;
mod fsevents;
mod hid;
mod remote_map;

#[derive(Default)]
pub(crate) struct Kernel {
    state: Mutex<State>,
    presenter: Mutex<display::Presenter>,
    capture_next: std::sync::atomic::AtomicBool,
    setup_started: std::sync::atomic::AtomicBool,
    changed: Condvar,
    _timer_period: TimerPeriod,
}

// All registrations and readiness changes are serialized by State. An
// object can have several observers (and one wait can name it repeatedly).
#[derive(Default)]
struct Watchers(Vec<Arc<Condvar>>);

impl Watchers {
    fn add(&mut self, wake: &Arc<Condvar>) {
        self.0.push(Arc::clone(wake));
    }

    fn remove(&mut self, wake: &Arc<Condvar>) {
        self.0.retain(|w| !Arc::ptr_eq(w, wake));
    }

    fn notify(&self) {
        for wake in &self.0 {
            wake.notify_one();
        }
    }
}

#[derive(Default)]
struct SourceWait {
    ports: Vec<Id>,
    processes: Vec<Id>,
    wake: Arc<Condvar>,
}

impl SourceWait {
    fn unregister(&self, state: &mut State) {
        // Object and task IDs are never reused. A destroyed object has
        // already dropped its list, including this registration.
        for id in &self.ports {
            if let Some(port) = state.ports.get_mut(id) {
                port.watchers.remove(&self.wake);
            }
        }
        for id in &self.processes {
            if let Some(task) = state.tasks.get_mut(id) {
                task.observers.remove(&self.wake);
            }
        }
    }
}

// Windows can round the scheduler's 1–4 ms Condvar timeouts up to a
// 15.6 ms tick. Request millisecond resolution for the kernel's lifetime
// so notifications can still wake waits before their absolute deadline.
struct TimerPeriod(bool);

impl Default for TimerPeriod {
    fn default() -> Self {
        // SAFETY: A successful request is paired with timeEndPeriod in Drop.
        Self(unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR)
    }
}

impl Drop for TimerPeriod {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Release exactly the period requested by this instance.
            unsafe { timeEndPeriod(1) };
        }
    }
}

#[derive(Default)]
struct State {
    disk: disk::RamDisk,
    disk_matches: BTreeMap<Id, (Id, disk::Match)>,
    setup_failures: u32,
    next_asid: u32,
    // A typed session port pins metadata and the first exporter's audit
    // mask while any task, queued message or staged spawn holds a send.
    audit_ports: BTreeMap<Id, AuditInfo>,
    boot_uuid: Option<String>,
    clock: crate::commpage::HostClock,
    io_ports: BTreeSet<Id>,
    hid: hid::Hid,
    fs_events: fsevents::Subscriptions,
    display: display::DisplayState,
    termination_epoch: Option<SharedMapping>,
    exit_status: BTreeMap<u32, u32>,
    timers: BTreeMap<Id, Option<(Instant, u64)>>,
    // A display timer can fire every frame. Visit only due ports while
    // holding the session lock, even with hundreds of sleeping processes.
    deadlines: BTreeSet<(Instant, Id)>,
    fileports: BTreeMap<Id, fileport::Fileport>,
    memory_entries: BTreeMap<Id, (SharedMapping, u32, u64)>,
    shm: BTreeMap<String, std::fs::File>,
    next_task: Id,
    init: Option<Id>,
    next_id: Id,
    tasks: BTreeMap<Id, Task>,
    ports: BTreeMap<Id, Port>,
    no_senders: BTreeMap<Id, (Id, u32)>,
    services: BTreeMap<String, Id>,
}
#[derive(Default)]
struct Task {
    // Local namespace changes, termination and remote mapping requests.
    waiting: Watchers,
    // Reuse the last scheduler registration, never its readiness result.
    // An idle worker typically waits on the same set thousands of times.
    last_wait: Option<SourceWait>,
    // Other tasks waiting for NOTE_EXEC or NOTE_EXIT on this task.
    observers: Watchers,
    deny_attach: bool,
    terminated: Option<u32>,
    remote_map: Option<remote_map::Pending>,
    credentials: Credentials,
    name_port: Id,
    identity_port: Option<Id>,
    image: Option<(String, u32, u32)>,
    exec_generation: u32,
    worker: Option<std::os::windows::io::OwnedHandle>,
    ports: TaskPorts,
    staged: Option<(SpawnTicket, TaskPorts, Option<Id>)>,
    space: Space,
    threads: BTreeMap<u64, Id>,
    // Keep the section alive until the receiver has opened its own view.
    pending: Vec<SharedMapping>,
    // Rights copied out for the current message, in case guest copyout faults.
    grants: Vec<(u32, u32)>,
}
// Stashed send rights refer to kernel objects, never task-local names.
#[derive(Copy, Clone, Default)]
struct TaskPorts {
    special: [Id; 12],
    registered: [Id; 3],
}

impl TaskPorts {
    fn set(&mut self, slot: u32, id: Id) -> Kr<()> {
        match slot {
            9 if self.special[9] != 0 => return Err(8),
            2 | 4 | 9..=11 => self.special[slot as usize] = id,
            _ => return Err(4),
        }
        Ok(())
    }

    fn objects(&self) -> impl Iterator<Item = &Id> {
        self.special.iter().chain(&self.registered)
    }
}

impl Task {
    fn stashed(&self) -> impl Iterator<Item = &Id> {
        self.ports.objects().chain(
            self.staged
                .iter()
                .flat_map(|(_, ports, audit)| ports.objects().chain(audit)),
        )
    }
}

#[derive(Clone, Default)]
struct Space {
    next: u32,
    names: BTreeMap<u32, Right>,
    // One coalesced send/receive name and possibly many send-once
    // names per object. Port death must visit all of them, in name order.
    by_object: BTreeSet<(Id, u32)>,
    // Object IDs increase monotonically. Most sleeping tasks predate the
    // reply port being torn down, so avoid touching their namespace trees.
    newest_object: Id,
    // WindowServer polls the same receive sets thousands of times. Keep
    // members in name order so a poll never visits unrelated send rights.
    members: BTreeMap<(u32, u32), Id>,
    notifications: BTreeMap<u32, Notification>,
    reserved: BTreeMap<u32, Id>,
}
#[derive(Clone)]
enum Right {
    Port {
        object: Id,
        receive: bool,
        sends: u16,
        sets: BTreeSet<u32>,
    },
    Once(Id),
    Set,
    Dead(u16),
}

// Send-possible and dead-name requests share a single send-once right
// per task-local name. Either request turns into DEAD_NAME on port death.
#[derive(Clone, Copy)]
struct Notification {
    target: Id,
    kind: NotificationKind,
}
#[derive(Clone, Copy)]
enum NotificationKind {
    DeadName,
    SendPossible { armed: bool },
}

// Most reply ports never leave a pair of tasks. Track a conservative set of
// namespaces which have ever acquired a name or a stashed right. Task IDs
// are nonzero and never reused. A third holder permanently selects a full
// scan, so history stays bounded even for long-lived service ports.
#[derive(Clone, Copy, Default)]
struct Holders {
    pair: [Id; 2],
    shared: bool,
}

impl Holders {
    fn include(&mut self, t: Id) {
        debug_assert_ne!(t, 0);
        if self.shared || self.pair.contains(&t) {
            return;
        }
        if self.pair[1] != 0 {
            self.shared = true;
        } else if self.pair[0] == 0 {
            self.pair[0] = t;
        } else {
            self.pair[1] = t;
            self.pair.sort_unstable();
        }
    }

    fn candidates(self, tasks: &BTreeMap<Id, Task>) -> impl Iterator<Item = (&Id, &Task)> {
        self.pair
            .into_iter()
            .filter(move |&id| !self.shared && id != 0)
            .filter_map(|id| tasks.get_key_value(&id))
            .chain(self.shared.then(|| tasks.iter()).into_iter().flatten())
    }
}

#[derive(Default)]
struct Port {
    holders: Holders,
    watchers: Watchers,
    // A weak hint for repeated no-senders checks. A task-local name may
    // disappear, lose its last uref, or be reused between two checks.
    last_sender: Option<(Id, u32)>,
    // Send rights held in other ports' queues still pin this object.
    queued_sends: usize,
    // Only tasks that registered a notification can refer to this target.
    // A cancelled registration may leave a harmless extra lookup.
    notification_tasks: BTreeSet<Id>,
    armed_senders: bool,
    // A port-destroyed notification restores the service manager's strict
    // guard. The running service installs its own context in the meantime.
    backup: Option<(Id, Option<u64>)>,
    seqno: u32,
    context: u64,
    guarded: bool,
    strict_guard: bool,
    // The connection's receive right moves to the server. Retain its
    // originating service object across task-local port name translations.
    service: Option<Id>,
    make_send_count: u32,
    limit: Option<u32>,
    importance_donation: bool,
    kernel_owner: Option<Id>,
    semaphore: Option<Semaphore>,
    queue: VecDeque<Message>,
    // A receive right in transit is owned by its destination queue.
    transit: Option<Id>,
}
struct Semaphore {
    count: u32,
    waiters: VecDeque<Id>,
    ready: BTreeSet<Id>,
}
enum TransferSlot {
    Inline(usize),
    Array(usize),
}

struct Message {
    sender_pid: u32,
    credentials: Credentials,
    packet: Packet,
    transfers: Vec<(TransferSlot, Transfer)>,
    mappings: Vec<SharedMapping>,
    sequence: Id,
}
#[derive(Clone, Copy)]
struct Transfer {
    id: Id,
    kind: u8,
}
impl Right {
    fn counts(&self) -> [u32; 5] {
        match self {
            Self::Port { sends, receive, .. } => [(*sends).into(), (*receive).into(), 0, 0, 0],
            Self::Once(_) => [0, 0, 1, 0, 0],
            Self::Set => [0, 0, 0, 1, 0],
            Self::Dead(n) => [0, 0, 0, 0, (*n).into()],
        }
    }
    fn object(&self) -> Option<Id> {
        match self {
            Self::Port { object, .. } | Self::Once(object) => Some(*object),
            _ => None,
        }
    }
    fn receiver(&self) -> Kr<Id> {
        match self {
            Self::Port {
                object,
                receive: true,
                ..
            } => Ok(*object),
            _ => Err(INVALID_RIGHT),
        }
    }
}
fn updated(count: u16, delta: i32) -> Kr<u16> {
    if delta < -(count as i32) || delta > 65535 {
        return Err(INVALID_VALUE);
    }
    if count == 65535 && delta != -65535 {
        return Ok(count);
    }
    Ok((count as i32 + delta).min(65535) as u16)
}
impl Space {
    fn copy_send(&self, name: u32) -> Kr<Id> {
        match name {
            0 => Ok(0),
            u32::MAX => Ok(Id::MAX),
            _ => match self.get(name)? {
                Right::Port {
                    object, sends: 1.., ..
                } => Ok(*object),
                _ => Err(INVALID_RIGHT),
            },
        }
    }

    fn registered(&self, [a, b, c]: [u32; 3]) -> Kr<[Id; 3]> {
        Ok([self.copy_send(a)?, self.copy_send(b)?, self.copy_send(c)?])
    }

    fn get(&self, n: u32) -> Kr<&Right> {
        self.names.get(&n).ok_or(INVALID_NAME)
    }
    fn leave_sets(&mut self, n: u32) {
        if let Some(Right::Port { sets, .. }) = self.names.get_mut(&n) {
            for set in std::mem::take(sets) {
                self.members.remove(&(set, n));
            }
        }
    }
    fn remove(&mut self, n: u32) {
        self.leave_sets(n);
        if let Some(id) = self.names.remove(&n).and_then(|r| r.object()) {
            self.by_object.remove(&(id, n));
        }
        self.notifications.remove(&n);
    }
    fn object_names(&self, id: Id) -> impl Iterator<Item = u32> + '_ {
        self.by_object.range((id, 0)..=(id, u32::MAX)).map(|&(_, n)| n)
    }
    fn first_object_name(&self, id: Id) -> Option<u32> {
        if id > self.newest_object {
            return None;
        }
        self.object_names(id).next()
    }
    fn port_name(&self, id: Id) -> Option<u32> {
        if id > self.newest_object {
            return None;
        }
        self.object_names(id).find(|n| matches!(self.names[n], Right::Port { .. }))
    }
    fn install(&mut self, name: u32, right: Right) {
        if let Some(id) = right.object() {
            self.newest_object = self.newest_object.max(id);
            self.by_object.insert((id, name));
        }
        debug_assert!(!self.names.contains_key(&name));
        self.names.insert(name, right);
    }
    fn add(&mut self, r: Right) -> u32 {
        loop {
            let n = self.next;
            self.next = self.next.wrapping_add(0x100);
            if !self.names.contains_key(&n) {
                self.install(n, r);
                return n;
            }
        }
    }
    // Only for a right already held by this task. New owners enter via
    // State::grant or the cross-task receive/inherit paths.
    fn grant_local(&mut self, t: Transfer) -> u32 {
        if t.kind == 18 {
            return self.add(Right::Once(t.id));
        }
        if let Some(n) = self.port_name(t.id) {
            let Right::Port { receive, sends, .. } = self.names.get_mut(&n).unwrap() else {
                unreachable!();
            };
            if t.kind == 16 {
                *receive = true
            } else {
                *sends = sends.saturating_add(1)
            }
            return n;
        }
        let right = Right::Port {
            object: t.id,
            receive: t.kind == 16,
            sends: (t.kind == 17) as u16,
            sets: Default::default(),
        };
        if let Some((&name, _)) = self.reserved.iter().find(|(_, id)| **id == t.id) {
            self.install(name, right);
            name
        } else {
            self.add(right)
        }
    }
    fn take(&mut self, n: u32, disposition: u32) -> Kr<Transfer> {
        let right = self.names.get_mut(&n).ok_or(INVALID_NAME)?;
        let id = right.object().ok_or(INVALID_RIGHT)?;
        let kind = match (disposition, right) {
            (16, Right::Port { receive, .. }) if *receive => {
                *receive = false;
                self.leave_sets(n);
                16
            }
            (17 | 19, Right::Port { sends, .. }) if *sends > 0 => {
                if disposition == 17 {
                    *sends = updated(*sends, -1)?
                }
                17
            }
            (18, Right::Once(_)) => {
                self.remove(n);
                18
            }
            (20 | 21, Right::Port { receive: true, .. }) => disposition as u8 - 3,
            _ => return Err(INVALID_RIGHT),
        };
        if matches!(
            self.names.get(&n),
            Some(Right::Port {
                receive: false,
                sends: 0,
                ..
            })
        ) {
            self.remove(n)
        }
        Ok(Transfer { id, kind })
    }
    fn take_message(&mut self, n: u32, disposition: u32) -> Kr<Transfer> {
        let Some(Right::Dead(_)) = self.names.get(&n) else {
            return self.take(n, disposition);
        };
        let kind = match disposition {
            17 | 19 => 17,
            18 => 18,
            _ => return Err(INVALID_RIGHT),
        };
        if disposition != 19 {
            let Some(Right::Dead(refs)) = self.names.get_mut(&n) else {
                unreachable!();
            };
            *refs = updated(*refs, -1)?;
            if *refs == 0 {
                self.remove(n);
            }
        }
        Ok(Transfer { id: Id::MAX, kind })
    }
    fn insert(&mut self, n: u32, source: u32, d: u32) -> Kr<u32> {
        if n == 0 || n == u32::MAX {
            return Err(INVALID_NAME);
        }
        // The common MAKE_SEND / COPY_SEND into the same name cannot
        // collide and has no move to roll back if validation fails.
        if n == source && matches!(d, 19 | 20) {
            let transfer = self.take(source, d)?;
            let name = self.grant_local(transfer);
            debug_assert_eq!(name, n);
            return Ok(0);
        }
        let mut space = self.clone();
        let t = space.take(source, d)?;
        if space.reserved.contains_key(&n) && space.reserved[&n] != t.id
            || n != source && space.reserved.contains_key(&source)
        {
            return Err(13);
        }
        if t.kind != 18
            && let Some(other) = space.port_name(t.id)
        {
            if other != n {
                return Err(13);
            }
            if space.grant_local(t) != n {
                return Err(13);
            }
        } else {
            if space.names.contains_key(&n) {
                return Err(13);
            }
            let r = if t.kind == 18 {
                Right::Once(t.id)
            } else {
                Right::Port {
                    object: t.id,
                    receive: t.kind == 16,
                    sends: (t.kind == 17) as u16,
                    sets: Default::default(),
                }
            };
            space.install(n, r);
        }
        *self = space;
        Ok(0)
    }
    fn member(&mut self, n: u32, set: u32, op: i32) -> Kr<u32> {
        if (set != 0 || op != -20) && !matches!(self.get(set)?, Right::Set) {
            return Err(INVALID_RIGHT);
        }
        let Right::Port {
            receive: true,
            sets,
            object,
            ..
        } = self.names.get_mut(&n).ok_or(INVALID_NAME)?
        else {
            return Err(INVALID_RIGHT);
        };
        match op {
            -20 => {
                if set == 0 && sets.is_empty() {
                    return Err(12);
                }
                for old in std::mem::take(sets) {
                    self.members.remove(&(old, n));
                }
                if set != 0 {
                    sets.insert(set);
                    self.members.insert((set, n), *object);
                }
            }
            -22 => {
                if !sets.insert(set) {
                    return Err(11);
                }
                self.members.insert((set, n), *object);
            }
            -23 => {
                if !sets.remove(&set) {
                    return Err(12);
                }
                self.members.remove(&(set, n));
            }
            _ => return Err(4),
        }
        Ok(0)
    }
    fn notify(&mut self, n: u32, notify: u32, d: u32, kind: NotificationKind) -> Kr<u32> {
        if !matches!(self.get(n)?, Right::Port { .. } | Right::Once(_)) {
            return Err(INVALID_RIGHT);
        }
        let old = if notify == 0 {
            self.notifications.remove(&n)
        } else {
            if !matches!(d, 18 | 21) || n == notify && d == 18 {
                return Err(INVALID_RIGHT);
            }
            let t = self.take(notify, d)?;
            self.notifications
                .insert(n, Notification { target: t.id, kind })
        };
        Ok(old.map_or(0, |old| {
            self.grant_local(Transfer {
                id: old.target,
                kind: 18,
            })
        }))
    }
}

impl State {
    fn serial(&mut self) -> Id {
        self.next_id += 1;
        self.next_id
    }
    fn port(&mut self, p: Port) -> Id {
        let id = self.serial();
        self.ports.insert(id, p);
        id
    }
    fn grant(&mut self, task: Id, right: Transfer) -> u32 {
        // Cancelling a no-senders request can return a stale notification
        // target. Preserve the existing local copyout in that case.
        if let Some(port) = self.ports.get_mut(&right.id) {
            port.holders.include(task);
        }
        self.space(task).grant_local(right)
    }
    fn space(&mut self, task: Id) -> &mut Space {
        &mut self.tasks.get_mut(&task).unwrap().space
    }
    fn stats(&self) -> Stats {
        let mut stats = Stats {
            tasks: self.tasks.len(),
            ports: self.ports.len(),
            ..Default::default()
        };
        for p in self.ports.values() {
            stats.messages += p.queue.len();
            stats.mappings += p.queue.iter().map(|m| m.mappings.len()).sum::<usize>();
            if let Some(s) = &p.semaphore {
                stats.waiters += s.waiters.len()
            }
        }
        stats.mappings += self.display.mappings();
        stats.mappings += self.hid.mappings();
        stats.mappings += self.tasks.values().map(|t| t.pending.len()).sum::<usize>();
        stats.mappings += self.memory_entries.len();
        stats
    }
    fn kill(&mut self, ids: impl IntoIterator<Item = Id>) {
        let mut todo: Vec<_> = ids.into_iter().collect();
        let mut released = BTreeSet::new();
        while let Some(id) = todo.pop() {
            if let Some(port) = self.ports.get(&id) {
                // Both destruction and transfer to a backup invalidate a receive.
                port.watchers.notify();
            }
            if let Some((target, guard)) = self.ports.get_mut(&id).and_then(|p| p.backup.take()) {
                // A backup participates in the same cycle check as MOVE_RECEIVE.
                // A dead target or a cycle leaves no reachable receiver.
                let mut next = Some(target);
                while let Some(ancestor) = next {
                    if ancestor == id {
                        break;
                    }
                    next = self.ports.get(&ancestor).and_then(|p| p.transit);
                }
                if next.is_none() && self.ports.contains_key(&target) {
                    let seq = self.serial();
                    let port = self.ports.get_mut(&id).unwrap();
                    port.transit = Some(target);
                    port.context = guard.unwrap_or_default();
                    port.guarded = guard.is_some();
                    port.strict_guard = guard.is_some();
                    self.ports
                        .get_mut(&target)
                        .unwrap()
                        .enqueue(Message::port_destroyed(seq, id));
                    continue;
                }
            }
            self.fileports.remove(&id);
            self.audit_ports.remove(&id);
            self.io_ports.remove(&id);
            self.disk_matches.retain(|&iterator, (wake, _)| iterator != id && *wake != id);
            self.hid.drop_port(id);
            self.display.drop_port(id);
            self.memory_entries.remove(&id);
            if let Some(Some((when, _))) = self.timers.remove(&id) {
                self.deadlines.remove(&(when, id));
            }
            self.no_senders.remove(&id);
            let Some(p) = self.ports.remove(&id) else {
                continue;
            };
            self.services.retain(|_, v| *v != id);
            for msg in p.queue {
                for (_, right) in &msg.transfers {
                    if right.kind == 17 {
                        released.insert(right.id);
                    }
                }
                self.discard_transfers(&msg);
                todo.extend(msg.receivers())
            }
            let mut notices = Vec::new();
            for owner in p.notification_tasks {
                if let Some(task) = self.tasks.get_mut(&owner) {
                    task.space
                        .notifications
                        .retain(|_, request| request.target != id);
                }
            }
            let mut retire = |task: &mut Task| {
                let s = &mut task.space;
                while let Some(n) = s.first_object_name(id) {
                    s.leave_sets(n);
                    s.by_object.remove(&(id, n));
                    let mut refs = match s.names[&n] {
                        Right::Port { sends, .. } => sends,
                        _ => 1,
                    };
                    if let Some(request) = s.notifications.remove(&n) {
                        notices.push((request.target, n));
                        refs = refs.saturating_add(1);
                    }
                    if refs == 0 {
                        s.names.remove(&n);
                    } else {
                        s.names.insert(n, Right::Dead(refs));
                    }
                }
            };
            if p.holders.shared {
                self.tasks.values_mut().for_each(retire);
            } else {
                for owner in p.holders.pair {
                    if owner != 0
                        && let Some(task) = self.tasks.get_mut(&owner)
                    {
                        retire(task);
                    }
                }
            }
            for (target, n) in notices {
                let sequence = self.serial();
                if let Some(dest) = self.ports.get_mut(&target) {
                    dest.enqueue(Message::dead_name(sequence, n));
                }
            }
        }
        // Only sends in discarded messages can lose a reference to a
        // different object. Finish cascading receive deaths before checking
        // those sends, including sends from a queue to its own receiver.
        for id in released {
            if self.ports.contains_key(&id) {
                self.release_sender(id);
            }
        }
    }
    fn modify(&mut self, task: Id, n: u32, right: u32, delta: i32) -> Kr<u32> {
        if matches!(n, 0 | u32::MAX) && matches!(right, 0 | 2) {
            return Ok(0);
        }
        let s = self.space(task);
        let r = s.names.get_mut(&n).ok_or(INVALID_NAME)?;
        if r.counts().get(right as usize).copied().unwrap_or(0) == 0 {
            return Err(INVALID_RIGHT);
        }
        if delta == 0 {
            return Ok(0);
        }
        match (right, r) {
            (0, Right::Port { sends, receive, .. }) => {
                *sends = updated(*sends, delta)?;
                if *sends == 0 && !*receive {
                    s.remove(n)
                }
            }
            (4, Right::Dead(refs)) => {
                *refs = updated(*refs, delta)?;
                if *refs == 0 {
                    s.remove(n)
                }
            }
            (_, _) if delta != -1 => return Err(INVALID_VALUE),
            (1, Right::Port { object, .. }) => {
                let id = *object;
                // Preserve local send rights if the port has a live backup.
                s.take(n, 16)?;
                self.kill([id])
            }
            (3, Right::Set) => {
                s.remove(n);
                while let Some((&key, _)) = s.members.range((n, 0)..=(n, u32::MAX)).next() {
                    s.members.remove(&key);
                    if let Some(Right::Port { sets, .. }) = s.names.get_mut(&key.1) {
                        sets.remove(&n);
                    }
                }
            }
            (2, Right::Once(id)) => {
                let id = *id;
                s.remove(n);
                self.abandoned_reply(id);
            }
            _ => return Err(INVALID_RIGHT),
        }
        Ok(0)
    }
    fn copyout_send(&mut self, t: Id, id: Id) -> Kr<u32> {
        if id == 0 {
            Ok(0)
        } else if !self.ports.contains_key(&id) {
            Ok(u32::MAX)
        } else {
            Ok(self.grant(t, Transfer { id, kind: 17 }))
        }
    }

    fn stage_ports(&mut self, t: Id, ticket: Option<SpawnTicket>, actions: PortActions) -> Kr<u32> {
        let task = self.tasks.get_mut(&t).unwrap();
        let mut ports = task.ports;
        if ticket.is_some() {
            // Only the bootstrap, task-access and host slots are inherited.
            ports.special[10..].fill(0);
        }
        if let Some(names) = actions.registered {
            ports.registered = task.space.registered(names)?;
        }
        for (slot, name) in actions.special {
            ports.set(slot, task.space.copy_send(name)?)?;
        }
        for name in actions.validate {
            task.space.copy_send(name)?;
        }
        // PSPA_AU_SESSION is COPY_SEND. Validate all actions before changing
        // a live task. A staged send pins the target until inheritance.
        let mut audit = None;
        for name in actions.audit {
            let id = task.space.copy_send(name)?;
            if !self.audit_ports.contains_key(&id) {
                return Err(INVALID_RIGHT);
            }
            audit = Some(id);
        }
        if let Some(ticket) = ticket {
            task.staged = Some((ticket, ports, audit));
        } else {
            // SETEXEC commits all overrides together after loading the new image.
            task.ports = ports;
            if let Some(id) = audit {
                let info = self.audit_ports[&id];
                if task.credentials.audit.asid != info.asid {
                    task.credentials.audit = info;
                }
            }
            task.exec_generation = task.exec_generation.wrapping_add(1);
            task.observers.notify();
        }
        Ok(0)
    }

    // The kernel emits at most one outstanding mk_timer_expire_msg_t per
    // timer. Delivery uses the ordinary receive queue, including port sets.
    fn expire_timers(&mut self) {
        if self.deadlines.is_empty() {
            return;
        }
        let now = Instant::now();
        while let Some(&(when, id)) = self.deadlines.first() {
            if when > now {
                break;
            }
            self.deadlines.pop_first();
            *self.timers.get_mut(&id).unwrap() = None;
            let port = self.ports.get_mut(&id).unwrap();
            if port
                .queue
                .iter()
                .any(|msg| msg.sender_pid == 0 && msg.packet.bytes.len() == 48)
            {
                continue;
            }
            let mut bytes = vec![0; 48];
            message::put(&mut bytes, 0, 17 << 8);
            message::put(&mut bytes, 4, 48);
            self.next_id += 1;
            port.enqueue(Message {
                sender_pid: 0,
                credentials: Credentials::default(),
                packet: Packet {
                    bytes,
                    ..Default::default()
                },
                transfers: vec![],
                mappings: vec![],
                sequence: self.next_id,
            });
        }
    }

    fn audit_session(&self, asid: u32) -> Option<AuditInfo> {
        self.audit_ports
            .values()
            .copied()
            .find(|a| a.asid == asid)
            .or_else(|| {
                self.tasks
                    .values()
                    .map(|task| task.credentials.audit)
                    .find(|a| a.asid == asid)
                    .map(|a| AuditInfo { mask: [0; 2], ..a })
            })
    }

    fn audit_port(&mut self, t: Id, asid: u32) -> Kr<u32> {
        let caller = self.tasks[&t].credentials;
        let asid = if asid == u32::MAX {
            caller.audit.asid
        } else {
            asid
        };
        if asid != caller.audit.asid && caller.user[1] != 0 {
            return Err(1);
        }
        let id = if let Some((&id, _)) = self.audit_ports.iter().find(|(_, a)| a.asid == asid) {
            id
        } else {
            let mut info = self.audit_session(asid).ok_or(22u32)?;
            info.mask = caller.audit.mask;
            let id = self.port(Port::default());
            self.audit_ports.insert(id, info);
            id
        };
        self.copyout_send(t, id)
    }

    // Audit sessions live as long as their members or send rights. Hold the kernel state
    // mutex across lookup, policy checks, adoption and token publication.
    fn audit(&mut self, t: Id, request: AuditRequest) -> Result<AuditInfo, i32> {
        let caller = self.tasks[&t].credentials;
        let root = caller.user[1] == 0;
        let visible = |mut info: AuditInfo| {
            if !root {
                info.mask = [u32::MAX; 2];
            }
            Ok(info)
        };
        let mut new = match request {
            AuditRequest::Current => return visible(caller.audit),
            AuditRequest::Session(id) => return visible(self.audit_session(id).ok_or(22)?),
            AuditRequest::Join(name) => {
                // COPY_SEND. Joining never consumes the user's send right,
                // and does not change uid/gid or the session's flags.
                let id = self.tasks[&t].space.copy_send(name).map_err(|_| 22)?;
                let info = *self.audit_ports.get(&id).ok_or(22)?;
                if info.asid == caller.audit.asid {
                    return visible(caller.audit);
                }
                self.tasks.get_mut(&t).unwrap().credentials.audit = info;
                return visible(info);
            }
            AuditRequest::SetFlags(flags) => AuditInfo {
                flags,
                ..caller.audit
            },
            _ if !root => return Err(1),
            AuditRequest::Process(pid) => {
                if !(1..=99999).contains(&pid) {
                    return Err(22);
                }
                let target = if pid == 1 {
                    self.init.ok_or(3)?
                } else {
                    Id::from(pid)
                };
                if pid != 1 && self.init == Some(target) {
                    return Err(3);
                }
                return Ok(self.tasks.get(&target).ok_or(3)?.credentials.audit);
            }
            AuditRequest::SetId(auid) => AuditInfo {
                auid,
                ..caller.audit
            },
            AuditRequest::Set(info) => info,
        };
        if !matches!(new.terminal[1], 4 | 16) {
            return Err(22);
        }
        if matches!(new.asid, 0 | u32::MAX) {
            loop {
                let id = self.next_asid.max(AUDIT_SESSION + 1);
                self.next_asid = id + 1;
                if self.next_asid == u32::MAX {
                    self.next_asid = AUDIT_SESSION + 1;
                }
                if self.audit_session(id).is_none() {
                    new.asid = id;
                    break;
                }
            }
        } else if let Some(old) = self.audit_session(new.asid) {
            // XNU audit_session_update_check. Members may clear their
            // authenticated bit, but may never grant themselves access.
            let writable = if root { 0x0010 | 0x2000 | 0x4000 } else { 0 };
            if old.auid != u32::MAX && old.auid != new.auid
                || old.terminal[..3] != [0, 4, 0] && old.terminal != new.terminal
                || (new.flags & !old.flags) & !writable != 0
                || (old.flags & !new.flags) & !(writable | 0x4000) != 0
            {
                return Err(22);
            }
            for info in self
                .tasks
                .values_mut()
                .map(|task| &mut task.credentials.audit)
                .chain(self.audit_ports.values_mut())
            {
                if info.asid == new.asid {
                    *info = AuditInfo {
                        mask: info.mask,
                        ..new
                    };
                }
            }
        }
        self.tasks.get_mut(&t).unwrap().credentials.audit = new;
        visible(new)
    }

    fn peek(&self, t: Id, name: u32) -> Kr<Option<(u32, u32)>> {
        self.peek_in(&self.tasks[&t], name)
    }
    fn peek_in(&self, task: &Task, name: u32) -> Kr<Option<(u32, u32)>> {
        Ok(self.ready_in(task, name, |_| {})?.map(|(member, id)| {
            let msg = self.ports[&id].queue.front().unwrap();
            (member, msg.packet.bytes.len() as u32)
        }))
    }

    fn poll(&self, task: &Task, query: Poll) -> Readiness {
        match query {
            Poll::Port(name) => Readiness::Port(self.peek_in(task, name)),
            Poll::SendRight(name) => Readiness::SendRight(matches!(
                task.space.get(name),
                Ok(Right::Port { sends: 1.., .. })
            )),
            Poll::Process(pid) => {
                Readiness::Process(self.task_for_pid(pid).map(|task| task.exec_generation))
            }
        }
    }

    fn task_id_for_pid(&self, pid: u32) -> Option<Id> {
        if pid == 1 {
            self.init
        } else {
            Some(pid as Id).filter(|id| Some(*id) != self.init)
        }
    }

    fn task_for_pid(&self, pid: u32) -> Option<&Task> {
        self.tasks.get(&self.task_id_for_pid(pid)?)
    }

    fn bump_termination_epoch(&mut self) {
        use std::sync::atomic::{AtomicU32, Ordering};
        if self.termination_epoch.is_none() {
            self.termination_epoch = SharedMapping::create(4).ok();
        }
        if let Some(mapping) = &self.termination_epoch {
            // SAFETY: a page-aligned, four-byte section used only for atomic access.
            let word = unsafe { AtomicU32::from_ptr(mapping.page_ptr(0).cast()) };
            word.fetch_add(1, Ordering::Release);
        }
    }

    fn terminate_process(&mut self, caller: Id, pid: u32, signal: u32) -> Kr<u32> {
        if pid == 0 {
            return Err(22); // EINVAL
        }
        let target_id = self.task_id_for_pid(pid).ok_or(3u32)?; // ESRCH
        if !self.tasks.contains_key(&target_id) {
            return Err(3); // ESRCH
        }
        // XNU never permits terminating launchd (PID 1).
        if self.init == Some(target_id) {
            return Err(1); // EPERM
        }
        let caller_uid = self.tasks[&caller].credentials.user;
        let target_uid = self.tasks[&target_id].credentials.user;
        let allowed = target_id == caller
            || caller_uid[1] == 0
            || caller_uid[0] == target_uid[0]
            || caller_uid[0] == target_uid[2]
            || caller_uid[1] == target_uid[0]
            || caller_uid[1] == target_uid[2];
        if !allowed {
            return Err(1); // EPERM
        }
        if signal != 0 {
            let target = self.tasks.get_mut(&target_id).unwrap();
            target.terminated = Some(signal);
            target.waiting.notify();
            self.exit_status.insert(pid, signal & 0x7f);
            self.bump_termination_epoch();
        }
        Ok(0)
    }

    fn simple(&mut self, t: Id, req: Request) -> Kr<u32> {
        let s = self.space(t);
        match req {
            Request::Credentials(ids) => {
                let credentials = &mut self.tasks.get_mut(&t).unwrap().credentials;
                credentials.user = ids.user;
                credentials.group = ids.group;
                Ok(0)
            }
            Request::AuditPort(asid) => self.audit_port(t, asid),
            Request::Pid => Ok(if self.init == Some(t) { 1 } else { t as u32 }),
            Request::DenyAttach => {
                // A task cannot already have a debugger here. There is no
                // supported debug transport, and attach never grants rights.
                self.tasks.get_mut(&t).unwrap().deny_attach = true;
                Ok(0)
            }
            Request::DebugAttach(pid) => {
                let target = if pid == 1 {
                    self.init
                } else {
                    Some(pid as Id).filter(|id| Some(*id) != self.init)
                };
                let task = target.and_then(|id| self.tasks.get(&id)).ok_or(3u32)?;
                Err(if task.deny_attach || target == Some(t) {
                    1
                } else {
                    45
                })
            }
            Request::Register(names) => {
                let registered = s.registered(names)?;
                self.tasks.get_mut(&t).unwrap().ports.registered = registered;
                Ok(0)
            }
            Request::Registered(i) => {
                let id = *self.tasks[&t]
                    .ports
                    .registered
                    .get(i as usize)
                    .ok_or(INVALID_VALUE)?;
                self.copyout_send(t, id)
            }
            Request::StagePorts(ticket, actions) => self.stage_ports(t, ticket, actions),
            Request::CancelPorts => {
                self.tasks.get_mut(&t).unwrap().staged = None;
                Ok(0)
            }
            Request::InheritPorts(ticket) => {
                let (&parent, task) = self
                    .tasks
                    .iter_mut()
                    .find(|(_, task)| task.staged.is_some_and(|(key, _, _)| key == ticket))
                    .ok_or(INVALID_VALUE)?;
                let (_, ports, target) = task.staged.unwrap();
                let mut audit = task.credentials.audit;
                if let Some(id) = target {
                    let info = self.audit_ports.get(&id).ok_or(INVALID_RIGHT)?;
                    if info.asid != audit.asid {
                        audit = *info;
                    }
                }
                task.staged = None;
                let child = self.tasks.get_mut(&t).unwrap();
                for &id in ports.objects().filter(|&&id| id != 0) {
                    if let Some(port) = self.ports.get_mut(&id) {
                        port.holders.include(t);
                    }
                }
                child.ports = ports;
                child.credentials.audit = audit;
                // The other staged rights moved into the child. Only the
                // temporary audit reference was consumed by inheritance.
                if let Some(id) = target {
                    self.release_sender(id);
                }
                Ok(if self.init == Some(parent) {
                    1
                } else {
                    parent as u32
                })
            }
            Request::Init => {
                if self.init.is_some() || t != 100 {
                    return Err(8);
                }
                self.init = Some(t);
                Ok(1)
            }
            Request::CreateIdentity => {
                let id = match self.tasks[&t].identity_port {
                    Some(id) => id,
                    None => {
                        let id = self.port(Port {
                            kernel_owner: Some(t),
                            ..Default::default()
                        });
                        self.tasks.get_mut(&t).unwrap().identity_port = Some(id);
                        id
                    }
                };
                self.copyout_send(t, id)
            }
            Request::ResolveIdentity(name)
            | Request::IdentityPid(name)
            | Request::TaskPid(name) => {
                let id = s.copy_send(name)?;
                let owner = self
                    .ports
                    .get(&id)
                    .and_then(|p| p.kernel_owner)
                    .ok_or(4u32)?;
                let target = self.tasks.get(&owner).ok_or(16u32)?;
                let valid = if matches!(req, Request::IdentityPid(_) | Request::ResolveIdentity(_))
                {
                    target.identity_port == Some(id)
                } else {
                    target.name_port == id || target.space.reserved.get(&0x103) == Some(&id)
                };
                if !valid {
                    return Err(4);
                }
                if matches!(req, Request::ResolveIdentity(_)) {
                    let object = *target.space.reserved.get(&0x103).ok_or(4u32)?;
                    return self.copyout_send(t, object);
                }
                Ok(if self.init == Some(owner) {
                    1
                } else {
                    owner as u32
                })
            }
            Request::ProcessGeneration(pid) | Request::TaskName(pid) => {
                let task = self.task_for_pid(pid).ok_or(16u32)?;
                if matches!(req, Request::TaskName(_)) {
                    self.copyout_send(t, task.name_port)
                } else {
                    Ok(task.exec_generation)
                }
            }
            Request::Ready(name) => Ok(self.ready(t, name)?.map_or(0, |(member, _)| member)),
            Request::Special(slot) => {
                let id = *self.tasks[&t]
                    .ports
                    .special
                    .get(slot as usize)
                    .ok_or(INVALID_VALUE)?;
                self.copyout_send(t, id)
            }
            Request::SetSpecial(slot, name) => {
                let id = s.copy_send(name)?;
                self.tasks.get_mut(&t).unwrap().ports.set(slot, id)?;
                Ok(0)
            }
            Request::IoPort => {
                let id = self.port(Port {
                    kernel_owner: Some(t),
                    ..Default::default()
                });
                self.io_ports.insert(id);
                self.copyout_send(t, id)
            }
            Request::SelfPort(name) => {
                let id = *s.reserved.get(&name).ok_or(INVALID_NAME)?;
                Ok(s.grant_local(Transfer { id, kind: 17 }))
            }
            Request::ThreadPort(tid) => {
                let id = match self.tasks[&t].threads.get(&tid) {
                    Some(&id) => id,
                    None => {
                        let id = self.port(Port {
                            kernel_owner: Some(t),
                            ..Default::default()
                        });
                        self.tasks.get_mut(&t).unwrap().threads.insert(tid, id);
                        id
                    }
                };
                Ok(self.grant(t, Transfer { id, kind: 17 }))
            }
            Request::RetireThread(tid) => {
                let id = self
                    .tasks
                    .get_mut(&t)
                    .unwrap()
                    .threads
                    .remove(&tid)
                    .ok_or(INVALID_NAME)?;
                self.kill([id]);
                Ok(0)
            }
            Request::IsSemaphore(n) => Ok(self.sem_id(t, n).is_ok() as u32),
            Request::CheckService(connection, service) => {
                let id = s.get(connection)?.receiver()?;
                let service = s.get(service)?.receiver()?;
                (self.ports[&id].service == Some(service))
                    .then_some(0)
                    .ok_or(20)
            }
            Request::SetContext(n, context) => {
                let id = s.get(n)?.receiver()?;
                let port = self.ports.get_mut(&id).unwrap();
                if port.strict_guard {
                    return Err(4);
                }
                port.context = context;
                Ok(0)
            }
            Request::Guard(n, guard, strict) => {
                let id = s.get(n)?.receiver()?;
                let port = self.ports.get_mut(&id).unwrap();
                if port.context != 0 {
                    return Err(4);
                }
                port.context = guard;
                port.guarded = true;
                port.strict_guard = strict;
                Ok(0)
            }
            Request::Unguard(n, guard) => {
                let id = s.get(n)?.receiver()?;
                let port = self.ports.get_mut(&id).unwrap();
                if !port.guarded || port.context != guard {
                    return Err(4);
                }
                port.context = 0;
                port.guarded = false;
                port.strict_guard = false;
                Ok(0)
            }
            Request::AssertGuard(n, guard) => {
                let id = s.get(n)?.receiver()?;
                let port = &self.ports[&id];
                if !port.strict_guard || guard != port.context {
                    return Err(4);
                }
                Ok(0)
            }
            Request::EnableDonation(n) => {
                if matches!(n, 0 | u32::MAX) {
                    return Err(INVALID_RIGHT);
                }
                let id = s.get(n)?.receiver()?;
                let port = self.ports.get_mut(&id).unwrap();
                if port.kernel_owner.is_some() || self.timers.contains_key(&id) {
                    return Err(4);
                }
                // Like XNU, both receiver flavors mark the underlying port.
                // WSM has no App Nap or host priority donation to schedule.
                port.importance_donation = true;
                Ok(0)
            }
            Request::Limit(n, limit) => {
                if limit > 1024 {
                    return Err(4);
                }
                let id = s.get(n)?.receiver()?;
                self.ports.get_mut(&id).unwrap().limit = Some(limit);
                self.wake_senders(id);
                Ok(0)
            }
            Request::TimerCreate => {
                let id = self.port(Port::default());
                self.timers.insert(id, None);
                Ok(self.grant(t, Transfer { id, kind: 16 }))
            }
            Request::TimerDestroy(name) => {
                let id = s.get(name)?.receiver()?;
                if !self.timers.contains_key(&id) {
                    return Err(4);
                }
                self.simple(t, Request::Destroy(name))
            }
            Request::TimerArm(name, deadline, now) => {
                use crate::commpage::APPLE_TIMEBASE_HZ;
                let id = s.get(name)?.receiver()?;
                let timer = self.timers.get_mut(&id).ok_or(4u32)?;
                let ticks = deadline.saturating_sub(now);
                let delay = Duration::new(
                    ticks / APPLE_TIMEBASE_HZ,
                    ((ticks % APPLE_TIMEBASE_HZ) * 1_000_000_000).div_ceil(APPLE_TIMEBASE_HZ)
                        as u32,
                );
                let when = Instant::now().checked_add(delay).ok_or(4u32)?;
                if let Some((old, _)) = timer.replace((when, deadline)) {
                    self.deadlines.remove(&(old, id));
                }
                self.deadlines.insert((when, id));
                Ok(0)
            }
            // Construct a connection in one trip to the session. Validate
            // all fallible options before publishing the receive name.
            Request::Construct(flags, limit, context, service) => {
                let limit = (flags & 2 != 0).then_some(limit);
                if limit.is_some_and(|n| n > 1024) {
                    return Err(4);
                }
                let service = service
                    .map(|name| match s.get(name)? {
                        Right::Port {
                            object, sends: 1.., ..
                        } => Ok(*object),
                        _ => Err(INVALID_RIGHT),
                    })
                    .transpose()?;
                let make_send = flags & 0x10 != 0;
                let id = self.port(Port {
                    limit,
                    context,
                    guarded: flags & 1 != 0,
                    strict_guard: flags & 0x21 == 0x21,
                    service,
                    make_send_count: u32::from(make_send),
                    ..Default::default()
                });
                let name = self.grant(t, Transfer { id, kind: 16 });
                if make_send {
                    self.grant(t, Transfer { id, kind: 17 });
                }
                Ok(name)
            }
            Request::Allocate(1) => {
                let id = self.port(Port::default());
                Ok(self.grant(t, Transfer { id, kind: 16 }))
            }
            Request::Allocate(3) => Ok(s.add(Right::Set)),
            Request::Allocate(4) => Ok(s.add(Right::Dead(1))),
            Request::Modify(n, r, d) => self.modify(t, n, r, d),
            Request::Destroy(n) => {
                if matches!(s.get(n)?, Right::Once(_)) {
                    return self.modify(t, n, 2, -1);
                }
                if matches!(s.get(n)?, Right::Set) {
                    return self.modify(t, n, 3, -1);
                }
                let id = s.get(n)?.receiver().ok();
                s.remove(n);
                self.kill(id);
                Ok(0)
            }
            Request::Deallocate(n) => {
                if n == 0 || n == u32::MAX {
                    return Ok(0);
                }
                let r = match s.get(n)? {
                    Right::Once(_) => 2,
                    Right::Dead(_) => 4,
                    _ => 0,
                };
                self.modify(t, n, r, -1)
            }
            Request::Insert(n, source, d) => {
                s.insert(n, source, d)?;
                if d == 20 {
                    let id = s.get(source)?.receiver()?;
                    let port = self.ports.get_mut(&id).unwrap();
                    port.make_send_count = port.make_send_count.wrapping_add(1);
                }
                Ok(0)
            }
            Request::Member(n, set, op) => s.member(n, set, op),
            Request::Type(n) => Ok(s
                .get(n)?
                .counts()
                .iter()
                .enumerate()
                .fold(0, |v, (i, &c)| v | (((c > 0) as u32) << (16 + i)))),
            Request::Refs(n, r) => s
                .get(n)?
                .counts()
                .get(r as usize)
                .copied()
                .ok_or(INVALID_RIGHT),
            Request::NoSenders(n, target, d, sync) => {
                let id = s.get(n)?.receiver()?;
                let next = if target == 0 {
                    None
                } else {
                    if !matches!(d, 18 | 21) {
                        return Err(INVALID_RIGHT);
                    }
                    Some((s.take(target, d)?.id, sync))
                };
                let old = match next {
                    Some(request) => self.no_senders.insert(id, request),
                    None => self.no_senders.remove(&id),
                };
                Ok(old.map_or(0, |(old, _)| self.grant(t, Transfer { id: old, kind: 18 })))
            }
            Request::Backup(n, target, d) => {
                let id = s.get(n)?.receiver()?;
                if self.ports[&id].backup.is_some() {
                    return Err(5); // KERN_FAILURE on duplicate registration
                }
                if target != 0 {
                    if !matches!(d, 18 | 21) {
                        return Err(INVALID_RIGHT);
                    }
                    let backup = self.space(t).take(target, d)?;
                    let port = self.ports.get_mut(&id).unwrap();
                    port.backup = Some((backup.id, port.strict_guard.then_some(port.context)));
                }
                Ok(0)
            }
            Request::Notify(n, target, d, immediate)
            | Request::NotifySendPossible(n, target, d, immediate) => {
                let possible = matches!(req, Request::NotifySendPossible(..));
                if target == 0 && !s.notifications.contains_key(&n) {
                    s.get(n)?;
                    return Ok(0);
                }
                if let Right::Dead(count) = *s.get(n)? {
                    if !(immediate || possible) || target == 0 || !matches!(d, 18 | 21) {
                        return Err(INVALID_RIGHT);
                    }
                    let id = s.take(target, d)?.id;
                    s.names.insert(n, Right::Dead(count.saturating_add(1)));
                    let seq = self.serial();
                    self.ports
                        .get_mut(&id)
                        .unwrap()
                        .enqueue(Message::dead_name(seq, n));
                    return Ok(0);
                }
                let kind = if possible {
                    NotificationKind::SendPossible { armed: immediate }
                } else {
                    NotificationKind::DeadName
                };
                let prev = s.notify(n, target, d, kind)?;
                if target != 0 {
                    let target_id = s.notifications[&n].target;
                    self.ports
                        .get_mut(&target_id)
                        .unwrap()
                        .notification_tasks
                        .insert(t);
                }
                if possible && immediate && target != 0 {
                    let right = self.space(t).get(n)?;
                    let id = right.object().ok_or(INVALID_RIGHT)?;
                    let once = matches!(right, Right::Once(_));
                    let port = &self.ports[&id];
                    if once || port.kernel_owner.is_some() || !port.full() {
                        let request = self.space(t).notifications.remove(&n).unwrap();
                        self.send_possible(request.target, n);
                    } else {
                        self.ports.get_mut(&id).unwrap().armed_senders = true;
                    }
                }
                Ok(prev)
            }
            Request::Publish(key, n) => {
                let id = s.get(n)?.receiver()?;
                if self.services.contains_key(&key) {
                    return Err(13);
                }
                self.services.insert(key, id);
                Ok(0)
            }
            Request::Lookup(key) => {
                let id = *self.services.get(&key).ok_or(INVALID_NAME)?;
                Ok(self.grant(t, Transfer { id, kind: 17 }))
            }
            Request::MakeFileport(info, raw) => self.make_fileport(t, info, raw),
            Request::MakeMemoryEntry(name, size, prot, data_offset) => {
                if data_offset >= crate::vm::GUEST_PAGE_SIZE || data_offset >= size as u64 {
                    return Err(INVALID_VALUE);
                }
                let mapping = SharedMapping::open(&name, size).map_err(|_| INVALID_VALUE)?;
                let id = self.port(Port::default());
                self.memory_entries.insert(id, (mapping, prot, data_offset));
                Ok(self.grant(t, Transfer { id, kind: 17 }))
            }
            Request::ShmUnlink(name) => self.shm.remove(&name).map(|_| 0).ok_or(2),
            Request::CreateSemaphore(policy, value) => {
                if value < 0 || !matches!(policy, 0 | 2 | 4 | 6) {
                    return Err(4);
                }
                let id = self.port(Port {
                    kernel_owner: Some(t),
                    semaphore: Some(Semaphore {
                        count: value as u32,
                        waiters: Default::default(),
                        ready: Default::default(),
                    }),
                    ..Default::default()
                });
                Ok(self.grant(t, Transfer { id, kind: 17 }))
            }
            Request::DestroySemaphore(n) => {
                let id = self
                    .sem_id(t, n)
                    .map_err(|e| if e == 20 { 4 } else { SEND_INVALID_RIGHT })?;
                if self.ports[&id].kernel_owner != Some(t) {
                    return Err(4);
                }
                self.space(t).take(n, 17)?;
                self.kill([id]);
                Ok(0)
            }
            Request::FinishReceive(success) => {
                let task = self.tasks.get_mut(&t).unwrap();
                task.pending.clear();
                let grants = std::mem::take(&mut task.grants);
                if !success {
                    for (n, right) in grants.into_iter().rev() {
                        // Port death may have converted a newly granted send right.
                        let right = if matches!(self.space(t).get(n), Ok(Right::Dead(_))) {
                            4
                        } else {
                            right
                        };
                        let _ = self.modify(t, n, right, -1);
                    }
                }
                Ok(0)
            }
            _ => Err(4),
        }
    }
    fn sem_id(&self, t: Id, n: u32) -> Kr<Id> {
        let Right::Port {
            object, sends: 1.., ..
        } = self.tasks[&t].space.get(n)?
        else {
            return Err(INVALID_RIGHT);
        };
        self.ports[object].semaphore.as_ref().ok_or(20u32)?;
        Ok(*object)
    }
    fn sem(&mut self, id: Id) -> Kr<&mut Semaphore> {
        self.ports
            .get_mut(&id)
            .and_then(|p| p.semaphore.as_mut())
            .ok_or(37)
    }
}
impl Kernel {
    pub(crate) fn attach(&self) -> Id {
        self.attach_process(fileport::process(std::process::id()))
    }
    fn attach_process(&self, worker: Option<std::os::windows::io::OwnedHandle>) -> Id {
        let mut state = self.state.lock().unwrap();
        let t = state.next_task + 100;
        state.next_task += 1;
        let mut task = Task {
            // Name rights permit identification without granting task control.
            name_port: state.port(Port {
                kernel_owner: Some(t),
                ..Default::default()
            }),
            worker,
            ..Task::default()
        };
        // Before init is claimed, independent clients can already share
        // the initial session. Attach with its current metadata.
        if let Some(info) = state.audit_session(AUDIT_SESSION) {
            task.credentials.audit = AuditInfo {
                mask: [0; 2],
                ..info
            };
        }
        for name in [0x103, 0x203, 0x303, 0x403, 0x503] {
            let id = state.port(Port {
                kernel_owner: Some(t),
                ..Default::default()
            });
            state.ports.get_mut(&id).unwrap().holders.include(t);
            task.space.reserved.insert(name, id);
            task.space.grant_local(Transfer { id, kind: 17 });
        }
        // A worker attached directly by the session host joins init's
        // bootstrap namespace. spawn subsequently installs the parent's snapshot.
        if let Some(init) = state.init {
            task.credentials.audit = state.tasks[&init].credentials.audit;
            let ports = &state.tasks[&init].ports;
            task.ports.special[4] = ports.special[4];
            if ports.special[4] == 0 {
                // launchd publishes the system bootstrap server through the
                // first registered port and clears its own bootstrap slot.
                task.ports.special[4] = ports.registered[0];
            }
        }
        if let Some(port) = state.ports.get_mut(&task.ports.special[4]) {
            port.holders.include(t);
        }
        task.space.next = 0x1003;
        state.tasks.insert(t, task);
        t
    }
    pub(crate) fn setup_failed_repeatedly(&self) -> bool {
        self.state.lock().unwrap().setup_failures >= 2
    }

    pub(crate) fn setup_started(&self) -> bool {
        self.setup_started.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn configd_pid(&self) -> Option<u32> {
        self.state.lock().unwrap().tasks.iter().find_map(|(&pid, task)| {
            let (image, _, _) = task.image.as_ref()?;
            (image == "/usr/libexec/configd").then_some(pid as u32)
        })
    }

    pub(crate) fn detach(&self, t: Id) {
        let mut state = self.state.lock().unwrap();
        if let Some(task) = state.tasks.remove(&t) {
            if let Some(wait) = &task.last_wait {
                wait.unregister(&mut state);
            }
            task.waiting.notify();
            task.observers.notify();
            let pid = if state.init == Some(t) { 1 } else { t as u32 };
            if let Some(sig) = task.terminated {
                state.exit_status.insert(pid, sig & 0x7f);
            }
            state.display.detach(t);
            state.fs_events.detach(t);
            if state.init == Some(t) {
                state.init = None;
            }
            let mut dead: Vec<_> = task
                .space
                .names
                .values()
                .filter_map(|r| r.receiver().ok())
                .collect();
            for (&id, port) in &mut state.ports {
                if port.kernel_owner == Some(t) {
                    dead.push(id)
                }
                if let Some(sem) = &mut port.semaphore {
                    sem.waiters.retain(|&x| x != t);
                    sem.ready.remove(&t);
                }
            }
            state.kill(dead);
            for right in task.space.names.values() {
                if let Right::Once(id) = right {
                    state.abandoned_reply(*id);
                }
            }
            state.notify_no_senders();
            state.collect_fileports();
            self.changed.notify_all();
        }
    }
    pub(crate) fn dispatch(self: &Arc<Self>, t: Id, req: Request) -> Reply {
        let req = match req {
            Request::Send(packet, timeout, notify) => {
                return Reply::Value(self.send(t, packet, timeout, notify).map(|_| 0));
            }
            Request::Exchange(packet, notify, poll) => {
                // A nonblocking receive can inspect the queue under the
                // send's lock. Preserve the distinction between a failed
                // send and a successful send whose reply is still pending.
                let mut state = match self.send(t, packet, Some(0), notify) {
                    Ok(state) => state,
                    Err(error) => return Reply::Value(Err(error)),
                };
                state.expire_timers();
                let reply = self
                    .receive(state, t, poll.name, poll.capacity, Some(0), poll.options)
                    .unwrap_or_else(|error| Reply::Value(Err(error)));
                return Reply::Exchanged(Box::new(reply));
            }
            req => req,
        };
        let mut state = self.state.lock().unwrap();
        if !state.tasks.contains_key(&t) {
            return Reply::Value(Err(INVALID_NAME));
        }
        state.expire_timers();
        let result = match req {
            Request::MapInto(task, entry, range) => {
                return Reply::Mapped(self.remote_map(state, t, task, entry, range));
            }
            Request::Mapped(ticket, result) => {
                let ack = state
                    .tasks
                    .get_mut(&t)
                    .unwrap()
                    .remote_map
                    .as_mut()
                    .ok_or(INVALID_NAME)
                    .and_then(|pending| pending.complete(ticket, result));
                self.changed.notify_all();
                return Reply::Value(ack);
            }
            Request::TaskAudit(name) => {
                return match state.simple(t, Request::TaskPid(name)) {
                    Ok(pid) => {
                        let target = if pid == 1 {
                            state.init.unwrap()
                        } else {
                            pid as Id
                        };
                        Reply::TaskAudit(state.tasks[&target].credentials.token(pid))
                    }
                    Err(e) => Reply::Value(Err(e)),
                };
            }
            Request::FsInterest
            | Request::FsWatch(..)
            | Request::FsFilter(..)
            | Request::FsUnwatch(..)
            | Request::FsRead(..)
            | Request::FsNotify(..) => {
                // A record wakes only the subscriber's local waiters.
                return state
                    .fs_request(t, req)
                    .unwrap_or_else(|e| Reply::Value(Err(e)));
            }
            // A poll changes no send rights. Sweeping every task and waking
            // every blocked receiver here makes idle workqueues poll each other.
            Request::Poll(queries) => {
                if queries.len() > MAX_POLL {
                    return Reply::Value(Err(INVALID_VALUE));
                }
                let task = &state.tasks[&t];
                return Reply::Readiness(
                    queries.into_iter().map(|q| state.poll(task, q)).collect(),
                );
            }
            Request::Peek(name) => {
                return match state.peek(t, name) {
                    Ok(head) => Reply::Peek(head),
                    Err(e) => Reply::Value(Err(e)),
                };
            }
            // Successful copyout only releases temporary mappings and grant
            // bookkeeping. Failed copyout drops rights and needs the full sweep.
            Request::FinishReceive(true) => {
                let task = state.tasks.get_mut(&t).unwrap();
                task.grants.clear();
                let mappings = std::mem::take(&mut task.pending);
                drop(state);
                drop(mappings);
                return Reply::Value(Ok(0));
            }
            Request::Ready(_)
            | Request::ProcessGeneration(_)
            | Request::Pid
            | Request::IsSemaphore(_)
            | Request::CheckService(_, _)
            | Request::TaskPid(_)
            | Request::IdentityPid(_)
            | Request::Type(_)
            | Request::Refs(_, _) => return Reply::Value(state.simple(t, req)),
            Request::GetContext(name) => {
                return match state.space(t).get(name).and_then(Right::receiver) {
                    Ok(id) => {
                        let port = &state.ports[&id];
                        Reply::Context(if port.strict_guard { 0 } else { port.context })
                    }
                    Err(kr) => Reply::Value(Err(kr)),
                };
            }
            Request::TimerCancel(name) => {
                let timer = state
                    .space(t)
                    .get(name)
                    .and_then(Right::receiver)
                    .and_then(|id| {
                        state
                            .timers
                            .get_mut(&id)
                            .map(|arm| (id, arm.take()))
                            .ok_or(4u32)
                    });
                return match timer {
                    Ok((id, Some((when, ticks)))) => {
                        state.deadlines.remove(&(when, id));
                        Reply::TimerDeadline(ticks)
                    }
                    Ok((_, None)) => Reply::TimerDeadline(0),
                    Err(kr) => Reply::Value(Err(kr)),
                };
            }
            Request::TimerArm(name, ..) => {
                let result = state.simple(t, req);
                if result.is_ok() {
                    let id = state.tasks[&t].space.names[&name].receiver().unwrap();
                    state.ports[&id].watchers.notify();
                }
                return Reply::Value(result);
            }
            Request::Extract(name, disposition) => {
                if !(16..=21).contains(&disposition) {
                    return Reply::Value(Err(INVALID_VALUE));
                }
                match state.space(t).take(name, disposition) {
                    Ok(transfer) => {
                        if disposition == 20 {
                            let port = state.ports.get_mut(&transfer.id).unwrap();
                            port.make_send_count = port.make_send_count.wrapping_add(1);
                        }
                        let extracted = state.space(t).grant_local(transfer);
                        Reply::Extracted(extracted, transfer.kind)
                    }
                    Err(e) => Reply::Value(Err(e)),
                }
            }
            Request::TerminationEpoch => {
                if state.termination_epoch.is_none() {
                    state.termination_epoch = SharedMapping::create(4).ok();
                }
                return match &state.termination_epoch {
                    Some(mapping) => Reply::TerminationEpoch(mapping.name().to_owned()),
                    None => Reply::Value(Err(5)),
                };
            }
            Request::PendingTermination => {
                return Reply::Value(Ok(state.tasks[&t].terminated.unwrap_or(0)));
            }
            Request::TerminateProcess(pid, signal) => {
                Reply::Value(state.terminate_process(t, pid, signal))
            }
            Request::ExitStatus(pid) => {
                return Reply::ExitStatus(state.exit_status.remove(&pid));
            }
            Request::Audit(request) => Reply::Audit(state.audit(t, request)),
            Request::CaptureNextFrame => {
                self.capture_next
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                return Reply::Value(Ok(0));
            }
            Request::WatchFrame(rect, pixels) => {
                drop(state);
                return Reply::Value(self.presenter.lock().unwrap().watch(rect, pixels));
            }
            Request::WatchFrameMatch(rect, bgra, max_different) => {
                drop(state);
                return Reply::Value(self.presenter.lock().unwrap().watch_match(
                    rect,
                    bgra,
                    max_different,
                ));
            }
            Request::FrameChange => {
                drop(state);
                return Reply::Serial(self.presenter.lock().unwrap().change_qpc);
            }
            Request::LastPresentation => {
                return Reply::LastPresentation(state.display.last.clone());
            }
            Request::LastCursorPresentation => {
                return Reply::LastCursorPresentation(state.display.last_cursor);
            }
            Request::Present(id) => {
                drop(state);
                return Reply::Value(self.present(t, id, false, None).map(|_| 0));
            }
            Request::PresentCursor(id, destination) => {
                drop(state);
                return Reply::Value(self.present(t, id, true, destination).map(|_| 0));
            }
            Request::Display(req) => {
                let result = self.display(state, t, req);
                self.changed.notify_all();
                return result.unwrap_or_else(|e| Reply::Value(Err(e)));
            }
            Request::SetupStarted => {
                let image = state.tasks[&t].image.as_ref();
                if !image.is_some_and(|(path, ..)| setup_image(path)) {
                    return Reply::Value(Err(INVALID_VALUE));
                }
                self.setup_started.store(true, std::sync::atomic::Ordering::Relaxed);
                return Reply::Value(Ok(0));
            }
            Request::SetupExit(status) => {
                state.setup_failures = if status == 0 { 0 } else { state.setup_failures.saturating_add(1) };
                Reply::Value(Ok(0))
            }
            Request::DiskMatch(iterator, registration) => {
                return Reply::Value(state.arm_disk_match(t, iterator, registration));
            }
            Request::Disk(op) => {
                let uid = state.tasks[&t].credentials.user[1];
                let before = state.disk.stage();
                let result = state.disk.execute(op, uid);
                if state.disk.stage() != before {
                    state.notify_disk_matches();
                }
                return result.unwrap_or_else(|e| Reply::Value(Err(e)));
            }
            Request::HidGlobals(connection, enabled) => state
                .hid_globals(t, connection, enabled)
                .unwrap_or_else(|e| Reply::Value(Err(e))),
            Request::HidSetMouseLocation(connection, x, y) => {
                return Reply::Value(self.hid_set_mouse_location(&mut state, t, connection, x, y));
            }
            Request::HidMap(connection, keyboard) => state
                .hid_map(t, connection, keyboard)
                .unwrap_or_else(|e| Reply::Value(Err(e))),
            Request::HidOpen(connection, keyboard, open) => {
                Reply::Value(state.hid_open(t, connection, keyboard, open))
            }
            Request::HidNotify(connection, port, keyboard) => {
                Reply::Value(state.hid_notify(t, connection, port, keyboard))
            }
            Request::Stats => return Reply::Stats(state.stats()),
            Request::Clock => return Reply::Clock(state.clock.epoch()),
            Request::BootUuid => {
                if let Some(uuid) = &state.boot_uuid {
                    return Reply::BootUuid(uuid.clone());
                }
                let mut bytes = [0u8; 16];
                if getrandom::fill(&mut bytes).is_err() {
                    return Reply::Value(Err(5));
                }
                bytes[6] = (bytes[6] & 15) | 0x40;
                bytes[8] = (bytes[8] & 63) | 0x80;
                let hex = format!("{:032X}", u128::from_be_bytes(bytes));
                let uuid = format!(
                    "{}-{}-{}-{}-{}",
                    &hex[..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..],
                );
                state.boot_uuid = Some(uuid.clone());
                return Reply::BootUuid(uuid);
            }
            Request::SetImage(path, parent, group) => {
                if std::env::var_os("WSM_TRACE_BUTTON").is_some() && (path.ends_with("/WindowServer") || path.ends_with("/probe") || path.ends_with("/hidd")) {
                    eprintln!("tracking: {t} {path}");
                }
                state.tasks.get_mut(&t).unwrap().image = Some((path, parent, group));
                return Reply::Value(Ok(0));
            }
            Request::Processes => {
                let mut processes = Vec::new();
                for (&id, task) in &state.tasks {
                    // Observers have a Mach namespace but no guest image.
                    let Some((path, parent, pgid)) = &task.image else {
                        continue;
                    };
                    let name = path.rsplit('/').next().unwrap_or("").as_bytes();
                    let mut comm = [0; 16];
                    let len = name.len().min(comm.len());
                    comm[..len].copy_from_slice(&name[..len]);
                    let init = state.init == Some(id);
                    processes.push(ProcessInfo {
                        pid: if init { 1 } else { id as u32 },
                        parent: if init { 0 } else { *parent },
                        pgid: *pgid,
                        comm,
                        user: task.credentials.user,
                        group: task.credentials.group,
                    });
                }
                return Reply::Processes(processes);
            }
            Request::Image(pid) => {
                let id = if pid == 1 {
                    state.init
                } else {
                    Some(pid as Id).filter(|id| Some(*id) != state.init)
                };
                return match id
                    .and_then(|id| state.tasks.get(&id))
                    .and_then(|task| task.image.clone())
                {
                    Some((path, parent, group)) => Reply::Image(path, parent, group),
                    None => Reply::Value(Err(16)),
                };
            }
            Request::ShmOpen(name, create, exclusive) => {
                return state
                    .shm_open(t, name, create, exclusive)
                    .unwrap_or_else(|e| Reply::Value(Err(e)));
            }
            Request::OpenMemoryEntry(n) => {
                let Ok(Right::Port {
                    object, sends: 1.., ..
                }) = state.tasks[&t].space.get(n)
                else {
                    return Reply::Value(Err(INVALID_RIGHT));
                };
                let Some((mapping, prot, data_offset)) = state.memory_entries.get(object) else {
                    return Reply::Value(Err(INVALID_RIGHT));
                };
                return Reply::MemoryEntry(
                    mapping.name().to_owned(),
                    mapping.len(),
                    *prot,
                    *data_offset,
                );
            }
            Request::OpenFileport(n) => {
                return state
                    .open_fileport(t, n)
                    .unwrap_or_else(|e| Reply::Value(Err(e)));
            }
            Request::Status(n) => {
                let Ok(r) = state.tasks[&t].space.get(n) else {
                    return Reply::Value(Err(INVALID_NAME));
                };
                let Right::Port {
                    object,
                    receive: true,
                    sets,
                    ..
                } = r
                else {
                    return Reply::Value(Err(INVALID_RIGHT));
                };
                let mut words = [0; 10];
                words[0] = (!sets.is_empty()) as u32;
                words[1] = state.ports[object].seqno;
                words[3] = state.ports[object].limit.unwrap_or(5);
                words[4] = state.ports[object].queue.len() as u32;
                if state.ports[object].importance_donation {
                    words[9] |= 0x08; // MACH_PORT_STATUS_FLAG_IMP_DONATION
                }
                let id = *object;
                words[6] = (state.hid.notifies(id) || state.has_senders(id)) as u32;
                return Reply::Status(words);
            }
            // Signals notify before a combined signal/wait can block.
            Request::Semaphore(trap, args) => {
                return Reply::Value(self.semaphore(state, t, trap, args));
            }
            Request::Receive(n, size, timeout, options) => {
                return self
                    .receive(state, t, n, size, timeout, options)
                    .unwrap_or_else(|e| Reply::Value(Err(e)));
            }
            Request::WaitForSources(sources, micros, workq) => {
                return self
                    .wait_for_sources(state, t, &sources, micros, workq as usize)
                    .unwrap_or_else(|e| Reply::Value(Err(e)));
            }
            Request::Destruct(name, delta) => {
                // Apply the send adjustment first, including a possible
                // no-senders notification before the receive right moves.
                let result = (|| {
                    let right = state.tasks[&t].space.get(name)?;
                    let id = right.receiver()?;
                    if delta != 0 {
                        let last = delta == -(right.counts()[0] as i32);
                        state.modify(t, name, 0, delta)?;
                        if last {
                            state.release_sender(id);
                        }
                    }
                    state.modify(t, name, 1, -1)
                })();
                if result.is_ok() {
                    state.tasks[&t].waiting.notify();
                }
                return Reply::Value(result);
            }
            // Changing urefs can release at most one object. Only dropping
            // the last local send reference can affect another task. This
            // also covers bulk releases and the saturated uref count.
            Request::Deallocate(name) | Request::Modify(name, 0, _) => {
                let delta = match req {
                    Request::Modify(_, _, delta) => delta,
                    _ => -1,
                };
                let object = match state.tasks[&t].space.get(name) {
                    Ok(Right::Port { object, sends, .. })
                        if *sends != 0 && delta == -i32::from(*sends) =>
                    {
                        Some(*object)
                    }
                    _ => None,
                };
                let result = state.simple(t, req);
                if let Some(id) = object.filter(|_| result.is_ok()) {
                    state.release_sender(id);
                    state.tasks[&t].waiting.notify();
                }
                return Reply::Value(result);
            }
            // Dead names have no object. A send-once release posts its
            // notification directly and cannot discard queued transfers.
            Request::Modify(_, 2 | 4, _) => return Reply::Value(state.simple(t, req)),
            // Spawn, exec and registration replace small fixed tables. Only
            // their former entries can lose the last reference, even in a
            // session with thousands of unrelated send and surface rights.
            Request::Register(_)
            | Request::SetSpecial(..)
            | Request::StagePorts(None, _)
            | Request::InheritPorts(_) => {
                let old = state.tasks[&t].ports;
                let result = state.simple(t, req);
                if result.is_ok() {
                    let new = state.tasks[&t].ports;
                    for (&before, &after) in old.objects().zip(new.objects()) {
                        if before != 0 && before != after {
                            state.release_sender(before);
                        }
                    }
                }
                return Reply::Value(result);
            }
            Request::StagePorts(Some(_), _) | Request::CancelPorts => {
                let old = state.tasks[&t].staged;
                let result = state.simple(t, req);
                if result.is_ok()
                    && let Some((_, ports, audit)) = old
                {
                    for &id in ports.objects().chain(&audit) {
                        if id != 0 {
                            state.release_sender(id);
                        }
                    }
                }
                return Reply::Value(result);
            }
            // These requests cannot make an existing receive or semaphore
            // wait ready. In particular, creating a new port should not
            // awaken every idle guest process.
            Request::AuditPort(_)
            | Request::DenyAttach
            | Request::DebugAttach(_)
            | Request::Publish(..)
            | Request::ShmUnlink(_)
            | Request::Credentials(_)
            | Request::Registered(_)
            | Request::Backup(..)
            | Request::Insert(_, _, 19 | 20 | 21)
            | Request::ThreadPort(_)
            | Request::SelfPort(_)
            | Request::Allocate(_)
            | Request::Construct(..)
            | Request::IoPort
            | Request::MakeFileport(..)
            | Request::MakeMemoryEntry(..)
            | Request::SetContext(..)
            | Request::Guard(..)
            | Request::Unguard(..)
            | Request::AssertGuard(..)
            | Request::EnableDonation(_)
            | Request::TimerCreate
            | Request::TaskName(_)
            | Request::CreateIdentity
            | Request::ResolveIdentity(_)
            | Request::CreateSemaphore(..)
            | Request::Lookup(_)
            | Request::Special(_) => return Reply::Value(state.simple(t, req)),
            Request::NoSenders(name, ..) => {
                let result = state.simple(t, req);
                if result.is_ok() {
                    let id = state.tasks[&t].space.names[&name].receiver().unwrap();
                    state.notify_if_last_sender(id);
                }
                return Reply::Value(result);
            }
            // A receive-only release preserves any coalesced sends when a
            // backup exists. Destroy also releases sends under this name.
            // kill() accounts for sends discarded from queues in both cases.
            Request::Destroy(name) | Request::TimerDestroy(name) => {
                let released = match state.tasks[&t].space.get(name) {
                    Ok(Right::Port {
                        object, sends: 1.., ..
                    }) => Some(*object),
                    _ => None,
                };
                let result = state.simple(t, req);
                if let Some(id) = released
                    && result.is_ok()
                    && state.ports.contains_key(&id)
                {
                    state.release_sender(id);
                }
                state.tasks[&t].waiting.notify();
                return Reply::Value(result);
            }
            Request::Limit(..) | Request::Notify(..) | Request::NotifySendPossible(..) => {
                return Reply::Value(state.simple(t, req));
            }
            Request::RetireThread(_)
            | Request::DestroySemaphore(_)
            | Request::Modify(..)
            | Request::Member(..) => Reply::Value(state.simple(t, req)),
            _ => {
                let reply = state.simple(t, req);
                state.notify_no_senders();
                state.collect_fileports();
                Reply::Value(reply)
            }
        };
        // Membership or a local name may have changed, even for an
        // empty port set which had no member to register with.
        state.tasks[&t].waiting.notify();
        result
    }
    fn wait<'a>(
        &self,
        state: MutexGuard<'a, State>,
        deadline: Option<Instant>,
    ) -> MutexGuard<'a, State> {
        // Only port receivers depend on timer messages. They wait on
        // their own ports' deadlines in wait_on_ports below.
        Self::wait_on(&self.changed, state, deadline)
    }

    fn wait_on<'a>(
        changed: &Condvar,
        state: MutexGuard<'a, State>,
        deadline: Option<Instant>,
    ) -> MutexGuard<'a, State> {
        let mut state = match deadline {
            None => changed.wait(state).unwrap(),
            Some(d) => {
                changed
                    .wait_timeout(state, d.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .0
            }
        };
        state.expire_timers();
        state
    }

    // A blocking receive and a scheduler poll observe the same Mach ports.
    // Register under State so a sender cannot race the transition to sleep.
    // Only the timers among these ports can make this receive ready.
    fn wait_on_ports<'a>(
        &self,
        mut state: MutexGuard<'a, State>,
        owner: Id,
        waiter: &mut SourceWait,
        deadline: Option<Instant>,
    ) -> MutexGuard<'a, State> {
        let until = waiter.ports.iter()
            .filter_map(|id| state.timers.get(id).copied().flatten().map(|(when, _)| when))
            .chain(deadline)
            .min();
        // Compare the actual objects resolved by this poll, not the local
        // names. A set may have changed, or a name may have been recycled.
        // Keep only one registration per worker between waits. During an
        // active wait this slot is empty and detach wakes the owner below.
        let previous = state.tasks.get_mut(&owner).unwrap().last_wait.take();
        let registered = match previous {
            Some(old) if old.ports == waiter.ports && old.processes == waiter.processes => {
                waiter.ports.clear();
                waiter.processes.clear();
                old
            }
            other => {
                if let Some(old) = other {
                    old.unregister(&mut state);
                }
                for id in &waiter.ports {
                    state.ports.get_mut(id).unwrap().watchers.add(&waiter.wake);
                }
                for id in &waiter.processes {
                    state.tasks.get_mut(id).unwrap().observers.add(&waiter.wake);
                }
                std::mem::take(waiter)
            }
        };
        state
            .tasks
            .get_mut(&owner)
            .unwrap()
            .waiting
            .add(&registered.wake);
        let mut state = Self::wait_on(&registered.wake, state, until);
        if let Some(task) = state.tasks.get_mut(&owner) {
            task.waiting.remove(&registered.wake);
            if task.last_wait.is_none() {
                task.last_wait = Some(registered);
                return state;
            }
        }
        registered.unregister(&mut state);
        state
    }

    fn wait_for_sources(
        &self,
        mut state: MutexGuard<State>,
        task: Id,
        sources: &[WaitSource],
        micros: u32,
        workq: usize,
    ) -> Kr<Reply> {
        if sources.is_empty()
            || sources.len() > MAX_WAIT_SOURCES
            || micros > MAX_SOURCE_WAIT_US
            || workq > sources.len()
        {
            return Err(INVALID_VALUE);
        }
        let deadline = Instant::now() + Duration::from_micros(u64::from(micros));
        // A zero-time scheduler probe cannot park. Avoid allocating a
        // condition variable and collecting every port it would watch.
        let mut waiter = (micros != 0).then(SourceWait::default);
        loop {
            let entry = state.tasks.get(&task).ok_or(INVALID_NAME)?;
            if entry.terminated.is_some() {
                return Ok(Reply::Value(Ok(0)));
            }
            let map_ready = entry
                .remote_map
                .as_ref()
                .is_some_and(remote_map::Pending::is_ready);
            for (index, source) in sources.iter().enumerate() {
                // An invalid name is ready to return its error from the trap.
                let ready = match *source {
                    WaitSource::Process { pid, exec, exit } => {
                        match state.task_id_for_pid(pid).and_then(|id| state.tasks.get_key_value(&id)) {
                            None => exit,
                            Some((&id, process)) => {
                                if let Some(w) = &mut waiter {
                                    w.processes.push(id);
                                }
                                exec.is_some_and(|old| old != process.exec_generation)
                            }
                        }
                    }
                    WaitSource::Receive(_) if map_ready => true,
                    WaitSource::FsEvents(name) => state.fs_events.ready(task, name),
                    WaitSource::Send { name, disposition } => {
                        // Probe without consuming a right. Only ordinary sends
                        // can block on a full queue. Retry invalid names too,
                        // letting the original trap return its precise error.
                        let id = match disposition {
                            17 | 19 => entry.space.copy_send(name),
                            20 => entry.space.get(name).and_then(Right::receiver),
                            _ => Err(INVALID_RIGHT),
                        };
                        id.ok()
                            .and_then(|id| state.ports.get(&id).map(|p| (id, p)))
                            .is_none_or(|(id, port)| {
                                if let Some(w) = &mut waiter {
                                    w.ports.push(id);
                                }
                                !port.full()
                            })
                    }
                    WaitSource::Receive(name) | WaitSource::MachPort(name) => {
                        let result = match &mut waiter {
                            Some(w) => state.ready_in(entry, name, |id| w.ports.push(id)),
                            None => state.ready_in(entry, name, |_| {}),
                        };
                        !matches!(result, Ok(None))
                    }
                    WaitSource::Semaphore(name) => state.sem_id(task, name).map_or(true, |id| {
                        if let Some(w) = &mut waiter {
                            w.ports.push(id);
                        }
                        let sem = state.ports[&id].semaphore.as_ref().unwrap();
                        sem.count != 0 || sem.ready.contains(&task)
                    }),
                };
                if ready {
                    if index >= workq {
                        // The preceding Mach queues were empty under this same
                        // lock. Preserve process generations and the actual set
                        // member at the head without dequeuing the message.
                        let mut prefix = Vec::with_capacity(index + 1 - workq);
                        for &source in &sources[workq..=index] {
                            let query = match source {
                                WaitSource::MachPort(name) => Poll::Port(name),
                                WaitSource::Process { pid, .. } => Poll::Process(pid),
                                _ => return Err(INVALID_VALUE),
                            };
                            let ready =
                                if prefix.len() + workq < index && matches!(query, Poll::Port(_)) {
                                    Readiness::Port(Ok(None))
                                } else {
                                    state.poll(entry, query)
                                };
                            prefix.push((query, ready));
                        }
                        return Ok(Reply::Workq(prefix));
                    }
                    return Ok(Reply::Value(Ok(index as u32 + 1)));
                }
            }
            if Instant::now() >= deadline {
                return Ok(Reply::Value(Ok(0)));
            }
            state = self.wait_on_ports(state, task, waiter.as_mut().unwrap(), Some(deadline));
        }
    }
    fn semaphore(&self, mut state: MutexGuard<State>, t: Id, trap: i32, a: [u32; 4]) -> Kr<u32> {
        let deadline = match trap {
            -38 | -39 => {
                let i = if trap == -38 { 1 } else { 2 };
                if a[i + 1] >= 1_000_000_000 {
                    return Err(INVALID_VALUE);
                }
                Some(Instant::now() + Duration::new(a[i] as u64, a[i + 1]))
            }
            -37..=-33 => None,
            _ => return Err(4),
        };
        // Resolve both before mutation. XNU looks up the signal side first.
        let signal = match trap {
            -39 | -37 => Some(state.sem_id(t, a[1])?),
            -35..=-33 => Some(state.sem_id(t, a[0])?),
            _ => None,
        };
        let wait = if trap <= -36 {
            Some(state.sem_id(t, a[0])?)
        } else {
            None
        };
        let mut acquired = false;
        if let Some(id) = wait {
            let sem = state.sem(id)?;
            if sem.count > 0 {
                sem.count -= 1;
                acquired = true
            }
        }
        let target = if trap == -35 && a[1] != 0 {
            let Right::Port {
                object, sends: 1.., ..
            } = state.tasks[&t].space.get(a[1])?
            else {
                return Err(INVALID_RIGHT);
            };
            Some(
                state
                    .tasks
                    .iter()
                    .find_map(|(&task, entry)| {
                        (entry.space.reserved.get(&0x203) == Some(object)
                            || entry.threads.values().any(|id| id == object))
                        .then_some(task)
                    })
                    .ok_or(4u32)?,
            )
        } else {
            None
        };
        if let Some(id) = signal {
            let sem = state.sem(id)?;
            if trap == -34 {
                sem.ready.extend(sem.waiters.drain(..))
            } else if let Some(target) = target {
                let pos = sem.waiters.iter().position(|&w| w == target).ok_or(14u32)?;
                sem.waiters.remove(pos);
                sem.ready.insert(target);
            } else if let Some(first) = sem.waiters.pop_front() {
                sem.ready.insert(first);
            } else {
                sem.count = sem.count.saturating_add(1)
            }
            state.ports[&id].watchers.notify();
        }
        let Some(id) = wait else { return Ok(0) };
        if acquired {
            return Ok(0);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(49);
        }
        state.sem(id)?.waiters.push_back(t);
        let mut waiter = SourceWait::default();
        loop {
            if state
                .tasks
                .get(&t)
                .is_some_and(|task| task.terminated.is_some())
            {
                if let Ok(sem) = state.sem(id) {
                    sem.waiters.retain(|&x| x != t);
                }
                return Err(14); // KERN_ABORTED
            }
            waiter.ports.push(id);
            state = self.wait_on_ports(state, t, &mut waiter, deadline);
            if !state.tasks.contains_key(&t) {
                return Err(37);
            }
            if state
                .tasks
                .get(&t)
                .is_some_and(|task| task.terminated.is_some())
            {
                if let Ok(sem) = state.sem(id) {
                    sem.waiters.retain(|&x| x != t);
                }
                return Err(14); // KERN_ABORTED
            }
            let sem = state.sem(id)?;
            if sem.ready.remove(&t) {
                return Ok(0);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                sem.waiters.retain(|&x| x != t);
                return Err(49);
            }
        }
    }
}

mod queue;
