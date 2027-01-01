//! Per-IOKit-connection IOSharedDataQueue. All producers serialize on the
//! session kernel lock. A guest updates its queue head through the mapped view.
use super::*;
use std::sync::atomic::{AtomicU32, Ordering};
use wsm_display::Input;

const MAPPING: usize = 65536;
const HEADER: usize = 12;
const CAPACITY: usize = MAPPING - HEADER - 28; // IODataQueueAppendix
const POINTER: u64 = 0x1_0000_0001;
const KEYBOARD: u64 = 0x1_0000_0002;

#[derive(Default)]
pub(super) struct Hid {
    queues: BTreeMap<Id, Subscription>,
    globals: BTreeMap<Id, Globals>,
    retrying: bool,
}

struct Globals {
    page: SharedMapping,
    active: bool,
    buttons: u32,
    pending: Option<Position>,
}

impl Globals {
    fn modifier(&self, usage: u16, down: bool) {
        // IOLLEvent.h NX_DEVICE*KEYMASK and the device-independent flags.
        // Preserve the shared flag while either left or right key is held.
        let (side, pair, generic) = match usage {
            0xe0 => (0x0001, 0x2001, 0x040000),
            0xe4 => (0x2000, 0x2001, 0x040000),
            0xe1 => (0x0002, 0x0006, 0x020000),
            0xe5 => (0x0004, 0x0006, 0x020000),
            0xe2 => (0x0020, 0x0060, 0x080000),
            0xe6 => (0x0040, 0x0060, 0x080000),
            0xe3 => (0x0008, 0x0018, 0x100000),
            0xe7 => (0x0010, 0x0018, 0x100000),
            _ => return,
        };
        // EvGlobals.eventFlags is shared with WindowServer. Preserve all
        // non-modifier flags, even if the guest is updating them concurrently.
        let flags = unsafe { AtomicU32::from_ptr(self.page.page_ptr(0).add(GLOBALS + 12).cast()) };
        let _ = flags.fetch_update(Ordering::AcqRel, Ordering::Acquire, |flags| {
            let flags = if down { flags | side } else { flags & !side };
            Some(if flags & pair != 0 {
                flags | generic
            } else {
                flags & !generic
            })
        });
    }
}

#[derive(Clone, Copy)]
struct Position {
    // Signed 24.8 desktop coordinates, clipped to the active display.
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    buttons: u32,
}

struct Subscription {
    keyboard: bool,
    open: bool,
    notify: Option<Id>,
    ring: Option<SharedMapping>,
    buttons: u32,
    position: Option<(f64,f64)>,
    pending: VecDeque<(u64, Input)>,
}

impl Subscription {
    fn queue(&mut self, ticks: u64, event: Input) {
        // Coalesce motion only between button transitions. A quick press and
        // release while the guest queue is full must still generate a click.
        if let Input::Pointer { buttons, .. } = event {
            let mut history = self.pending.iter().rev();
            if let Some((_, Input::Pointer { buttons: last, .. })) = history.next()
                && buttons == *last
            {
                let prior = history.find_map(|(_, input)| match input {
                    Input::Pointer { buttons, .. } => Some(*buttons),
                    _ => None,
                });
                // Keep the original location of the press/release itself.
                if prior.unwrap_or(self.buttons) == buttons {
                    self.pending.pop_back();
                }
            }
        }
        // A stalled reader must not grow the queue indefinitely. On sustained
        // overload prefer the latest state of each button and physical key.
        if self.pending.len() == 256 {
            let replace = self.pending.iter().position(|(_, old)| match (event, old) {
                (Input::Key { usage, .. }, Input::Key { usage: prior, .. }) => usage == *prior,
                (_, Input::Scroll { .. }) => true,
                _ => false,
            });
            let index = match (replace, event) {
                (Some(index), _) => index,
                (None, Input::Scroll { .. }) => return,
                (None, Input::Pointer { .. }) => 0,
                (None, Input::Key { .. }) => {
                    // A newly pressed key must not evict another key's
                    // only release. The Win32 scan table emits fewer than
                    // 256 usages, so at least one old state is superseded.
                    let mut seen = std::collections::BTreeSet::new();
                    let mut oldest = None;
                    for (i, (_, old)) in self.pending.iter().enumerate().rev() {
                        if let Input::Key { usage, .. } = old
                            && !seen.insert(*usage)
                        {
                            oldest = Some(i);
                        }
                    }
                    oldest.unwrap_or(0)
                }
            };
            self.pending.remove(index);
        }
        self.pending.push_back((ticks, event));
    }
}

impl Hid {
    pub(super) fn mappings(&self) -> usize {
        self.globals.len() + self.queues.values().filter(|q| q.ring.is_some()).count()
    }

    pub(super) fn notifies(&self, destination: Id) -> bool {
        self.queues.values().any(|q| q.notify == Some(destination))
    }

    pub(super) fn drop_port(&mut self, id: Id) {
        self.globals.remove(&id);
        self.queues.remove(&id);
        for q in self.queues.values_mut() {
            if q.notify == Some(id) {
                q.notify = None;
                q.pending.clear();
            }
        }
    }
}

impl Client {
    pub(crate) fn hid_set_mouse_location(&mut self, connection: u32, x: i32, y: i32) -> Kr<()> {
        self.value(Request::HidSetMouseLocation(connection, x, y))
            .map(drop)
    }

    pub(crate) fn hid_globals(
        &mut self,
        connection: u32,
        enabled: Option<bool>,
    ) -> Kr<Arc<SharedMapping>> {
        match self.call(Request::HidGlobals(connection, enabled)) {
            Reply::MemoryEntry(name, MAPPING, _, _) => SharedMapping::open(&name, MAPPING)
                .map(Arc::new)
                .map_err(|_| INVALID_RIGHT),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }

    pub(crate) fn hid_open(&mut self, connection: u32, keyboard: bool, open: bool) -> Kr<()> {
        self.value(Request::HidOpen(connection, keyboard, open))
            .map(drop)
    }

    pub(crate) fn hid_map(&mut self, connection: u32, keyboard: bool) -> Kr<Arc<SharedMapping>> {
        match self.call(Request::HidMap(connection, keyboard)) {
            Reply::MemoryEntry(name, MAPPING, _, _) => SharedMapping::open(&name, MAPPING)
                .map(Arc::new)
                .map_err(|_| INVALID_RIGHT),
            Reply::Value(Err(e)) => Err(e),
            _ => Err(5),
        }
    }

    pub(crate) fn hid_notify(&mut self, connection: u32, port: u32, keyboard: bool) -> Kr<()> {
        self.value(Request::HidNotify(connection, port, keyboard))
            .map(drop)
    }
}

impl Kernel {
    pub(crate) fn input(self: &Arc<Self>, event: Input) {
        let mut state = self.state.lock().unwrap();
        state.input(event);
        self.retry_hid(&mut state);
    }

    pub(super) fn hid_set_mouse_location(
        self: &Arc<Self>,
        state: &mut State,
        t: Id,
        connection: u32,
        x: i32,
        y: i32,
    ) -> Kr<u32> {
        let id = state.space(t).copy_send(connection)?;
        let (width, height) = state.display_size();
        let globals = state.hid.globals.get_mut(&id).ok_or(INVALID_RIGHT)?;
        if globals.active {
            // WindowServer is changing its own cursor. Do not send another
            // device event back to it or move the Windows system pointer.
            let clip = |v: i32, size: u32| (v.max(0) as u32).min((size << 8) - 1);
            globals.pending = Some(Position {
                x: clip(x, width),
                y: clip(y, height),
                width,
                height,
                buttons: globals.buttons,
            });
            state.flush_globals();
            self.retry_hid(state);
        }
        Ok(0)
    }

    fn retry_hid(self: &Arc<Self>, state: &mut State) {
        if state.hid.retrying || !state.hid.pending() {
            return;
        }
        // A guest holding cursorSema or draining a full queue must not
        // block the Win32 thread.
        let kernel = Arc::downgrade(self);
        let worker = std::thread::Builder::new()
            .name("wsm-hid".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(16));
                    let Some(kernel) = kernel.upgrade() else {
                        break;
                    };
                    let mut state = kernel.state.lock().unwrap();
                    state.flush_hid();
                    if !state.hid.pending() {
                        state.hid.retrying = false;
                        break;
                    }
                }
            });
        state.hid.retrying = worker.is_ok();
    }
}

impl Hid {
    fn pending(&self) -> bool {
        self.globals.values().any(|g| g.pending.is_some())
            || self.queues.values().any(|q| !q.pending.is_empty())
    }
}

// IOHIDShared.h v4, arm64: EvOffsets, EvGlobals, then 240 NXEQElements
// of 8 bytes of linkage followed by an 88-byte NXEvent.
const GLOBALS: usize = 8;
const EVENTS: usize = 224;
const SLOT: usize = 96;
const SLOTS: usize = 240;
fn initialize_globals() -> Kr<SharedMapping> {
    let page = SharedMapping::create(MAPPING).map_err(|_| 6u32)?;
    // Only the kernel owns the page until initialization completes.
    let put = |off: usize, value: u32| unsafe {
        page.page_ptr(0).add(off).cast::<u32>().write(value);
    };
    put(0, GLOBALS as u32);
    for (at, value) in [
        (4, 13),
        (44, 4),
        (48, (EVENTS + SLOT * SLOTS) as u32),
        (204, 0x10100),
        (208, 76),
        (212, 1),
        (216, 1),
    ] {
        put(GLOBALS + at, value);
    }
    for slot in 0..SLOTS {
        put(GLOBALS + EVENTS + slot * SLOT, ((slot + 1) % SLOTS) as u32);
    }
    Ok(page)
}

fn update_pointer(page: &SharedMapping, pos: Position) -> bool {
    let Position {
        x,
        y,
        buttons,
        width,
        height,
    } = pos;
    // The same view is accessible to the guest, so use aligned atomics.
    let word = |offset: usize| unsafe {
        AtomicU32::from_ptr(page.page_ptr(0).add(GLOBALS + offset).cast())
    };
    if word(0)
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    for (at, val) in [
        (8, buttons),
        (20, (x >> 8) | ((y >> 8) << 16)),
        (28, width << 16),
        (32, height << 16),
        (56, x),
        (60, y),
        (64, x),
        (68, y),
    ] {
        word(at).store(val, Ordering::Release);
    }
    word(0).store(0, Ordering::Release);
    true
}

impl State {
    pub(super) fn hid_globals(
        &mut self,
        t: Id,
        connection: u32,
        enabled: Option<bool>,
    ) -> Kr<Reply> {
        let id = self.space(t).copy_send(connection)?;
        if !self.io_ports.contains(&id) {
            return Err(INVALID_RIGHT);
        }
        let globals = match self.hid.globals.entry(id) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(Globals {
                page: initialize_globals()?,
                active: false,
                buttons: 0,
                pending: None,
            }),
        };
        if let Some(value) = enabled {
            globals.active = value;
            if !value {
                globals.pending = None;
            }
        }
        Ok(Reply::MemoryEntry(globals.page.name().into(), MAPPING, 3, 0))
    }

    fn subscription(&mut self, t: Id, connection: u32, keyboard: bool) -> Kr<&mut Subscription> {
        let id = self.space(t).copy_send(connection)?;
        if !self.io_ports.contains(&id) {
            return Err(INVALID_RIGHT);
        }
        let q = self.hid.queues.entry(id).or_insert(Subscription {
            keyboard,
            open: false,
            notify: None,
            ring: None,
            buttons: 0,
            position: None,
            pending: VecDeque::new(),
        });
        if q.keyboard != keyboard {
            return Err(INVALID_VALUE);
        }
        Ok(q)
    }

    pub(super) fn hid_open(
        &mut self,
        t: Id,
        connection: u32,
        keyboard: bool,
        open: bool,
    ) -> Kr<u32> {
        let queue = self.subscription(t, connection, keyboard)?;
        if open && queue.open {
            return Err(0xe00002d2); // kIOReturnStillOpen
        }
        queue.open = open;
        queue.buttons = 0;
        queue.pending.clear();
        Ok(0)
    }

    pub(super) fn hid_map(&mut self, t: Id, connection: u32, keyboard: bool) -> Kr<Reply> {
        let q = self.subscription(t, connection, keyboard)?;
        if q.ring.is_none() {
            let ring = SharedMapping::create(MAPPING).map_err(|_| 6u32)?;
            // A new pagefile section starts zeroed. Set the queue size before
            // sharing the name. The appendix is reserved for the guest.
            unsafe {
                ring.page_ptr(0).cast::<u32>().write(CAPACITY as u32);
            }
            q.ring = Some(ring);
        }
        Ok(Reply::MemoryEntry(
            q.ring.as_ref().unwrap().name().into(),
            MAPPING,
            3,
            0,
        ))
    }

    pub(super) fn hid_notify(
        &mut self,
        t: Id,
        connection: u32,
        port: u32,
        keyboard: bool,
    ) -> Kr<u32> {
        let destination = if port == 0 {
            None
        } else {
            let space = self.space(t);
            let id = space
                .get(port)?
                .receiver()
                .or_else(|_| space.copy_send(port))?;
            if self.ports.get(&id).is_none_or(|p| p.kernel_owner.is_some()) {
                return Err(INVALID_RIGHT);
            }
            Some(id)
        };
        let q = self.subscription(t, connection, keyboard)?;
        q.notify = destination;
        if destination.is_none() {
            q.pending.clear();
        }
        if let Some(target) = destination
            && let Some(ring) = &q.ring
            && index(ring, 4).load(Ordering::Acquire) != index(ring, 8).load(Ordering::Acquire)
        {
            self.hid_wake(target);
        }
        Ok(0)
    }

    fn hid_wake(&mut self, id: Id) {
        let sequence = self.serial();
        if let Some(port) = self.ports.get_mut(&id)
            && !port.queue.iter().any(|m| {
                m.sender_pid == 0
                    && m.packet.bytes.len() == 24
                    && message::word(&m.packet.bytes, 20) == 0
            })
        {
            mark("wake", id, 0, sequence, 0);
            // mach_msg_header_t, id 0. Queue receive fills the local name.
            let mut bytes = vec![0; 24];
            message::put(&mut bytes, 0, 17 << 8);
            message::put(&mut bytes, 4, 24);
            port.enqueue(Message {
                sender_pid: 0,
                credentials: Credentials::default(),
                packet: Packet {
                    bytes,
                    ..Default::default()
                },
                transfers: vec![],
                mappings: vec![],
                sequence,
            });
        }
    }

    fn display_size(&self) -> (u32, u32) {
        self.display
            .last
            .as_ref()
            .map(|p| (p.width, p.height))
            .unwrap_or_else(|| self.display.mode.pixels())
    }

    pub(super) fn input(&mut self, event: Input) {
        let ticks = self.clock.now_ticks_24mhz();
        if let Input::Pointer { x, y, buttons } = event {
            mark("hid", buttons as Id, 0, 0, 0);
            let (width, height) = self.display_size();
            let pixel = |v: f64, size: u32| {
                (v.clamp(0., 1.) * size.saturating_sub(1) as f64).round() as u32
            };
            let pos = Position {
                x: pixel(x, width) << 8,
                y: pixel(y, height) << 8,
                width,
                height,
                buttons,
            };
            for globals in self.hid.globals.values_mut() {
                if globals.active {
                    globals.buttons = buttons;
                    globals.pending = Some(pos);
                }
            }
        } else if let Input::Key { usage, down } = event {
            for globals in self.hid.globals.values().filter(|g| g.active) {
                globals.modifier(usage, down);
            }
        }
        for q in self.hid.queues.values_mut() {
            if q.open
                && q.notify.is_some()
                && q.ring.is_some()
                && q.keyboard == matches!(event, Input::Key { .. })
            {
                q.queue(ticks, event);
            }
        }
        self.flush_hid();
    }

    fn flush_globals(&mut self) {
        for globals in self.hid.globals.values_mut() {
            if let Some(pos) = globals.pending
                && update_pointer(&globals.page, pos)
            {
                globals.pending = None;
            }
        }
    }

    fn flush_hid(&mut self) {
        self.flush_globals();
        let mut wake = Vec::new();
        for q in self.hid.queues.values_mut() {
            let (Some(ring), Some(target)) = (&q.ring, q.notify) else {
                continue;
            };
            while let Some(&(ticks, event)) = q.pending.front() {
                let mut bytes = encode(ticks, event, q.buttons);
                if let Input::Pointer{x,y,buttons} = event && buttons != q.buttons && q.position == Some((x,y)) {
                    bytes[16..20].fill(0);
                    bytes[36..40].copy_from_slice(&2u32.to_le_bytes());
                    bytes[44..68].fill(0);
                }
                let Some(was_empty) = enqueue(ring, &bytes) else {
                    break;
                };
                if let Input::Pointer { buttons, x, y } = event {
                    q.position = Some((x,y));
                    q.buttons = buttons;
                }
                q.pending.pop_front();
                if was_empty {
                    wake.push(target);
                }
            }
        }
        for target in wake {
            self.hid_wake(target);
        }
    }
}

fn index(ring: &SharedMapping, offset: usize) -> &AtomicU32 {
    debug_assert!(offset == 4 || offset == 8);
    // The view is page aligned and remains mapped for the returned lifetime.
    unsafe { AtomicU32::from_ptr(ring.page_ptr(0).add(offset).cast()) }
}

/// On success, tell the caller whether a reader may need waking. A full
/// queue or malformed guest indices leave both the payload and tail intact.
fn enqueue(ring: &SharedMapping, data: &[u8]) -> Option<bool> {
    let head = index(ring, 4);
    let tail = index(ring, 8);
    let read = head.load(Ordering::Acquire) as usize;
    let write = tail.load(Ordering::Acquire) as usize;
    if read > CAPACITY || write > CAPACITY || !(read | write).is_multiple_of(4) {
        return None;
    }
    let needed = data.len() + 4;
    let start = if write < read {
        if read - write <= needed {
            return None;
        }
        write
    } else if CAPACITY - write >= needed {
        write
    } else if read > needed {
        0
    } else {
        return None;
    };
    // Never trust the guest's queueSize field. All ranges above fit in the
    // original section. Avoid creating Rust slices over guest-writable data.
    unsafe {
        let base = ring.page_ptr(0).add(HEADER);
        if start != write && write < CAPACITY {
            // The overlong entry at the end directs the reader back to zero.
            base.add(write).cast::<u32>().write(data.len() as u32);
        }
        base.add(start).cast::<u32>().write(data.len() as u32);
        std::ptr::copy_nonoverlapping(data.as_ptr(), base.add(start + 4), data.len());
    }
    tail.store((start + needed) as u32, Ordering::Release);
    // Close the race with a consumer draining the last old entry while
    // the producer publishes the new tail.
    std::sync::atomic::fence(Ordering::SeqCst);
    Some(head.load(Ordering::Acquire) as usize == write)
}

/// Packed IOHIDSystemQueueElement and IOHIDEventData. Each changed mouse
/// button is a child with its own queue header and depth 1.
fn encode(ticks: u64, event: Input, previous: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(136);
    let sender = if matches!(event, Input::Key { .. }) {
        KEYBOARD
    } else {
        POINTER
    };
    let changed = match event {
        Input::Pointer { buttons, .. } => buttons ^ previous,
        _ => 0,
    };
    let count = 1 + changed.count_ones();
    let header = |dst: &mut Vec<u8>, kind: u32, size: u32, options: u32, child: u32| {
        dst.extend(ticks.to_le_bytes());
        dst.extend(sender.to_le_bytes());
        // IOHIDEvent::readBytes counts children in postorder. appendChild
        // sets IsCollection in the parent's event data only.
        let event_count = if child == 0 { count } else { child };
        let depth = u32::from(child != 0);
        let flags = if child == 0 && count > 1 {
            options | 2
        } else {
            options
        };
        for word in [options, 0, event_count, size, kind, flags, depth] {
            dst.extend(word.to_le_bytes());
        }
    };
    match event {
        Input::Key { usage, down } => {
            header(&mut bytes, 3, 32, 1, 0);
            bytes.extend(7u16.to_le_bytes()); // keyboard/keypad usage page
            bytes.extend(usage.to_le_bytes());
            bytes.extend((down as u32).to_le_bytes());
            bytes.extend(0u32.to_le_bytes());
            bytes.extend(1u32.to_le_bytes());
        }
        Input::Scroll { x, y } => {
            header(&mut bytes, 6, 28, 0, 0);
            for value in [x, y, 0.0] {
                bytes.extend(((value * 65536.) as i32).to_le_bytes());
            }
        }
        Input::Pointer { x, y, buttons } => {
            header(&mut bytes, 17, 48, 1, 0);
            for value in [x, y, 0.0] {
                bytes.extend(value.clamp(0., 1.).to_le_bytes());
            }
            bytes.extend(buttons.to_le_bytes());
            bytes.extend(0u32.to_le_bytes());
            let mut mask = changed;
            for child in 1..count {
                let bit = mask.trailing_zeros();
                mask &= mask - 1;
                let down = (buttons >> bit) & 1;
                header(&mut bytes, 2, 32, 1, child);
                bytes.extend(buttons.to_le_bytes());
                bytes.extend((down << 16).to_le_bytes());
                bytes.extend([bit as u8 + 1, 1, 0, 0]);
                bytes.extend(down.to_le_bytes());
            }
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::message::word;

    fn get(ring: &SharedMapping, offset: usize) -> u32 {
        assert!(offset <= MAPPING - 4);
        unsafe { ring.page_ptr(0).add(offset).cast::<u32>().read_unaligned() }
    }

    #[test]
    fn modifier_flags_survive_one_sided_release() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let system = client.io_port().unwrap();
        let page = client.hid_globals(system, Some(true)).unwrap();
        for (usage, down, flags) in [
            (0xe1, true, 0x020002),
            (0xe5, true, 0x020006),
            (0xe1, false, 0x020004),
            (0xe4, true, 0x062004),
            (0x04, true, 0x062004),
            (0xe5, false, 0x042000),
            (0xe4, false, 0),
        ] {
            kernel.input(Input::Key { usage, down });
            assert_eq!(get(&page, GLOBALS + 12), flags);
        }
    }

    #[test]
    fn delayed_worker_and_device_use_the_same_ticks() {
        let kernel = Arc::new(Kernel::default());
        let mut first = Client::local(kernel.clone());
        let boot = first.clock().unwrap();
        std::thread::sleep(Duration::from_millis(12));
        let mut late = Client::local(kernel.clone());
        let clock = late.clock().unwrap();
        assert_eq!(boot.epoch(), clock.epoch());
        let key = late.io_port().unwrap();
        let target = late.allocate(1).unwrap();
        let ring = late.hid_map(key, true).unwrap();
        late.hid_open(key, true, true).unwrap();
        late.hid_notify(key, target, true).unwrap();
        let start = clock.now_ticks_24mhz();
        kernel.input(Input::Key {
            usage: 4,
            down: true,
        });
        let end = clock.now_ticks_24mhz();
        let ticks = get(&ring, HEADER + 4) as u64 | ((get(&ring, HEADER + 8) as u64) << 32);
        assert!((start..=end).contains(&ticks));
    }

    #[test]
    fn stalled_keyboard_retains_a_unique_shift_release_under_repeat_load() {
        let mut q = Subscription {
            keyboard: true,
            open: true,
            notify: None,
            ring: None,
            buttons: 0,
            position: None,
            pending: VecDeque::new(),
        };
        let release = Input::Key {
            usage: 0xe1,
            down: false,
        };
        q.queue(0, release);
        for tick in 1..256 {
            q.queue(
                tick,
                Input::Key {
                    usage: 4,
                    down: true,
                },
            );
        }
        let new_key = Input::Key {
            usage: 5,
            down: true,
        };
        q.queue(256, new_key);
        assert_eq!(q.pending.len(), 256);
        assert_eq!(q.pending.front(), Some(&(0, release)));
        assert_eq!(q.pending.back(), Some(&(256, new_key)));
    }

    #[test]
    fn full_rings_preserve_keys_and_clicks_in_order() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let mut subscribe = |keyboard| {
            let device = client.io_port().unwrap();
            let target = client.allocate(1).unwrap();
            let ring = client.hid_map(device, keyboard).unwrap();
            client.hid_open(device, keyboard, true).unwrap();
            client.hid_notify(device, target, keyboard).unwrap();
            index(&ring, 8).store(CAPACITY as u32, Ordering::Release);
            ring
        };
        let keyboard = subscribe(true);
        let mouse = subscribe(false);
        for down in [true, false] {
            kernel.input(Input::Key { usage: 4, down });
            kernel.input(Input::Pointer {
                x: 0.1,
                y: 0.2,
                buttons: down as u32,
            });
            kernel.input(Input::Pointer {
                x: 0.3,
                y: 0.4,
                buttons: down as u32,
            });
            kernel.input(Input::Pointer {
                x: 0.5,
                y: 0.5,
                buttons: down as u32,
            });
        }
        assert_eq!(client.stats().unwrap().messages, 0);
        for ring in [&keyboard, &mouse] {
            index(ring, 4).store(CAPACITY as u32, Ordering::Release);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while kernel.state.lock().unwrap().hid.retrying {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(index(&keyboard, 8).load(Ordering::Acquire), 128);
        assert_eq!(index(&mouse, 8).load(Ordering::Acquire), 440);
        for (index, down) in [(0, 1), (1, 0)] {
            assert_eq!(get(&keyboard, HEADER + index * 64 + 4 + 48), down);
            let click = HEADER + index * 220 + 4;
            assert_eq!(get(&mouse, click + 68), down);
            assert_eq!(get(&mouse, click + 76 + 56), down);
            assert_eq!(get(&mouse, click + 48), (0.1f64.to_bits() >> 32) as u32);
            assert_eq!(
                get(&mouse, click + 140 + 48),
                (0.5f64.to_bits() >> 32) as u32
            );
        }
        assert_eq!(client.stats().unwrap().messages, 2);
    }

    #[test]
    fn enabled_pointer_updates_evglobals_and_releases_mapping() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let conn = client.io_port().unwrap();
        let map = client.hid_globals(conn, None).unwrap();
        assert_eq!(get(&map, 0), 8);
        assert_eq!(get(&map, GLOBALS + 44), 4);
        assert_eq!(get(&map, GLOBALS + 48), 23264);
        assert_eq!(get(&map, GLOBALS + EVENTS + 239 * SLOT), 0);
        let motion = Input::Pointer {
            x: 1.,
            y: 0.5,
            buttons: 1,
        };
        kernel.input(motion);
        assert_eq!(get(&map, GLOBALS + 20), 0);
        client.hid_globals(conn, Some(true)).unwrap();
        kernel.input(motion);
        assert_eq!(get(&map, GLOBALS + 20), 1919 | (540 << 16));
        assert_eq!(get(&map, GLOBALS + 64), 1919 << 8);
        assert_eq!(get(&map, GLOBALS + 68), 540 << 8);
        assert_eq!(get(&map, GLOBALS + 8), 1);
        assert_eq!(get(&map, GLOBALS + 28), 1920 << 16);
        assert_eq!(get(&map, GLOBALS + 32), 1080 << 16);
        client.hid_set_mouse_location(conn, -1, i32::MAX).unwrap();
        assert_eq!(get(&map, GLOBALS + 20), 1079 << 16);
        assert_eq!(get(&map, GLOBALS + 8), 1);
        client.deallocate(conn);
        assert_eq!(client.stats().unwrap().mappings, 0);
    }

    #[test]
    fn locked_cursor_keeps_latest_coordinates_without_duplicate_events() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let system = client.io_port().unwrap();
        let mouse = client.io_port().unwrap();
        let map = client.hid_globals(system, Some(true)).unwrap();
        let target = client.allocate(1).unwrap();
        let ring = client.hid_map(mouse, false).unwrap();
        client.hid_open(mouse, false, true).unwrap();
        client.hid_notify(mouse, target, false).unwrap();
        let lock = unsafe { AtomicU32::from_ptr(map.page_ptr(0).add(GLOBALS).cast()) };
        lock.store(1, Ordering::Release);
        for (x, y) in [(0.25, 0.125), (1., 1.)] {
            kernel.input(Input::Pointer { x, y, buttons: 0 });
        }
        assert_eq!(get(&map, GLOBALS + 20), 0);
        assert_eq!(index(&ring, 8).load(Ordering::Acquire), 160);
        lock.store(0, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while kernel.state.lock().unwrap().hid.retrying {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(get(&map, GLOBALS + 20), 1919 | (1079 << 16));
        assert_eq!(get(&map, GLOBALS + 64), 1919 << 8);
        assert_eq!(get(&map, GLOBALS + 68), 1079 << 8);
        assert_eq!(index(&ring, 8).load(Ordering::Acquire), 160);
        assert_eq!(client.stats().unwrap().messages, 1);
    }

    #[test]
    fn full_pointer_ring_retries_the_last_button_release() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let mouse = client.io_port().unwrap();
        let target = client.allocate(1).unwrap();
        let ring = client.hid_map(mouse, false).unwrap();
        client.hid_open(mouse, false, true).unwrap();
        client.hid_notify(mouse, target, false).unwrap();
        kernel.input(Input::Pointer {
            x: 0.,
            y: 0.,
            buttons: 1,
        });
        assert_eq!(index(&ring, 8).load(Ordering::Acquire), 140);
        index(&ring, 8).store(CAPACITY as u32, Ordering::Release);
        kernel.input(Input::Pointer {
            x: 1.,
            y: 1.,
            buttons: 0,
        });
        assert_eq!(index(&ring, 8).load(Ordering::Acquire), CAPACITY as u32);
        index(&ring, 4).store(CAPACITY as u32, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while index(&ring, 8).load(Ordering::Acquire) != 140 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(get(&ring, HEADER), 136);
        assert_eq!(get(&ring, HEADER + 4 + 68), 0);
        assert_eq!(get(&ring, HEADER + 4 + 76 + 56), 0);
        assert_eq!(client.stats().unwrap().messages, 1);
    }

    #[test]
    fn event_layout_and_button_children() {
        let key = encode(
            23,
            Input::Key {
                usage: 0xe4,
                down: true,
            },
            0,
        );
        assert_eq!(key.len(), 60);
        assert_eq!(key[..8], 23u64.to_le_bytes());
        assert_eq!(key[8..16], KEYBOARD.to_le_bytes());
        assert_eq!(word(&key, 24), 1);
        assert_eq!(word(&key, 28), 32);
        assert_eq!(word(&key, 32), 3);
        assert_eq!(word(&key, 44), 0x00e4_0007);
        assert_eq!(word(&key, 48), 1);
        assert_eq!(word(&key, 56), 1);
        let mouse = Input::Pointer {
            x: 0.75,
            y: 0.125,
            buttons: 2,
        };
        let pointer = encode(99, mouse, 1);
        assert_eq!(pointer.len(), 76 + 2 * 60);
        assert_eq!(pointer[8..16], POINTER.to_le_bytes());
        assert_eq!(word(&pointer, 24), 3);
        assert_eq!(word(&pointer, 16), 1);
        assert_eq!(word(&pointer, 32), 17);
        assert_eq!(word(&pointer, 36), 3);
        assert_eq!(pointer[44..52], 0.75f64.to_le_bytes());
        assert_eq!(pointer[52..60], 0.125f64.to_le_bytes());
        assert_eq!(word(&pointer, 68), 2);
        for (child, button, down) in [(76, 1, 0), (136, 2, 1)] {
            assert_eq!(word(&pointer, child + 24), u32::from(button));
            assert_eq!(word(&pointer, child + 32), 2);
            assert_eq!(word(&pointer, child + 36), 1);
            assert_eq!(word(&pointer, child + 40), 1);
            assert_eq!(word(&pointer, child + 48), down << 16);
            assert_eq!(pointer[child + 52], button);
            assert_eq!(word(&pointer, child + 56), down);
        }
        let motion = encode(100, mouse, 2);
        assert_eq!(motion.len(), 76);
        assert_eq!(word(&motion, 36), 1);
        let right_click = encode(101, mouse, 0);
        assert_eq!(word(&right_click, 24), 2);
        assert_eq!(word(&right_click, 76 + 24), 1);
        assert_eq!(right_click[76 + 52], 2);
        let scroll = encode(101, Input::Scroll { x: -0.25, y: 1.5 }, 0);
        assert_eq!(scroll.len(), 56);
        assert_eq!(word(&scroll, 32), 6);
        assert_eq!(word(&scroll, 44) as i32, -16384);
        assert_eq!(word(&scroll, 48), 98304);
    }

    #[test]
    fn wrap_full_and_malformed_offsets() {
        let ring = SharedMapping::create(MAPPING).unwrap();
        let data = [0xa5; 60];
        let head = index(&ring, 4);
        let tail = index(&ring, 8);
        let end = CAPACITY as u32;
        for (r, w) in [
            (64, 0),
            (0, end),
            (64, end - 4),
            (1, 0),
            (0, 1),
            (0, end + 4),
            (u32::MAX, 0),
        ] {
            head.store(r, Ordering::Release);
            tail.store(w, Ordering::Release);
            assert_eq!(enqueue(&ring, &data), None);
            assert_eq!(tail.load(Ordering::Acquire), w);
        }
        head.store(end - 8, Ordering::Release);
        tail.store(end - 8, Ordering::Release);
        assert_eq!(enqueue(&ring, &data), Some(true));
        assert_eq!(get(&ring, HEADER + CAPACITY - 8), 60);
        assert_eq!(get(&ring, HEADER), 60);
        assert_eq!(get(&ring, HEADER + 4), 0xa5a5a5a5);
        assert_eq!(tail.load(Ordering::Acquire), 64);
        assert_eq!(enqueue(&ring, &data), Some(false));
        assert_eq!(tail.load(Ordering::Acquire), 128);
    }

    #[test]
    fn independent_mappings_notify_on_empty_and_retire() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let key = client.io_port().unwrap();
        let mouse = client.io_port().unwrap();
        let target = client.allocate(1).unwrap();
        let other = client.allocate(1).unwrap();
        assert!(client.hid_map(target, true).is_err());
        assert!(client.hid_notify(key, mouse, true).is_err());
        let a = client.hid_map(key, true).unwrap();
        assert!(client.hid_map(key, false).is_err());
        assert_eq!(a.name(), client.hid_map(key, true).unwrap().name());
        assert_eq!(get(&a, 0), CAPACITY as u32);
        client.hid_notify(mouse, other, false).unwrap();
        let b = client.hid_map(mouse, false).unwrap();
        let press = Input::Key {
            usage: 4,
            down: true,
        };
        kernel.input(press);
        assert_eq!(get(&a, 8), 0);
        client.hid_notify(key, target, true).unwrap();
        assert_eq!(client.status(target).unwrap()[6], 1);
        kernel.input(press);
        assert_eq!(get(&a, 8), 0);
        client.hid_open(key, true, true).unwrap();
        assert_eq!(client.hid_open(key, true, true), Err(0xe00002d2));
        client.hid_open(mouse, false, true).unwrap();
        kernel.input(press);
        kernel.input(Input::Key {
            usage: 4,
            down: false,
        });
        assert_eq!(get(&a, 8), 128);
        assert_eq!(get(&a, 12), 60);
        assert_eq!(get(&a, 16 + 48), 1);
        assert_eq!(get(&a, 80 + 48), 0);
        assert_eq!(get(&b, 8), 0);
        assert_eq!(client.stats().unwrap().messages, 1);
        let Reply::Message(packet, _, false) = client.call(Request::Receive(target, 64, Some(0), 0))
        else {
            panic!()
        };
        assert_eq!(packet.bytes.len(), 24);
        assert_eq!(word(&packet.bytes, 12), target);
        assert_eq!(word(&packet.bytes, 20), 0);
        index(&a, 4).store(128, Ordering::Release);
        client.hid_open(key, true, false).unwrap();
        kernel.input(press);
        assert_eq!(get(&a, 8), 128);
        client.hid_open(key, true, true).unwrap();
        kernel.input(press);
        assert_eq!(client.ready_port(target), Ok(target));
        kernel.input(Input::Scroll { x: 0., y: -1. });
        assert_eq!(client.ready_port(other), Ok(other));
        assert_eq!(get(&b, 8), 60);
        assert_eq!(client.destroy(other), 0);
        kernel.input(Input::Scroll { x: 0., y: -1. });
        assert_eq!(get(&b, 8), 60);
        assert_eq!(client.stats().unwrap().mappings, 2);
        assert_eq!(client.deallocate(mouse), 0);
        assert_eq!(client.deallocate(key), 0);
        assert_eq!(client.status(target).unwrap()[6], 0);
        assert_eq!(client.stats().unwrap().mappings, 0);
    }
}
