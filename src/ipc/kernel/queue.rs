use super::*;
use message::{put, word};

const INVALID_DEST: u32 = 0x10000003;
const BAD_HEADER: u32 = 0x10000010;
const BAD_RECEIVER: u32 = 0x10004002;
fn deadline(ms: Option<u32>) -> Option<Instant> {
    ms.map(|n| Instant::now() + Duration::from_millis(n as u64))
}

impl Message {
    pub(super) fn port_destroyed(sequence: Id, id: Id) -> Self {
        // mach_port_destroyed_notification_t carries a single receive right.
        let mut bytes = vec![0; 40];
        put(&mut bytes, 0, 0x80000000 | (18 << 8));
        put(&mut bytes, 4, 40);
        put(&mut bytes, 20, 69);
        put(&mut bytes, 24, 1);
        bytes[38] = 16;
        Self {
            sender_pid: 0,
            credentials: Credentials::default(),
            packet: Packet {
                bytes,
                ..Default::default()
            },
            transfers: vec![(TransferSlot::Inline(28), Transfer { id, kind: 16 })],
            mappings: vec![],
            sequence,
        }
    }
    pub(super) fn dead_name(sequence: Id, name: u32) -> Self {
        Self::name_notification(sequence, name, 72)
    }
    fn name_notification(sequence: Id, name: u32, kind: u32) -> Self {
        let mut bytes = vec![0; 36];
        put(&mut bytes, 0, 18 << 8);
        put(&mut bytes, 4, 36);
        put(&mut bytes, 20, kind);
        bytes[28] = 1; // NDR.int_rep = little endian
        put(&mut bytes, 32, name);
        Self {
            sender_pid: 0,
            credentials: Credentials::default(),
            packet: Packet {
                bytes,
                ..Default::default()
            },
            transfers: vec![],
            mappings: vec![],
            sequence,
        }
    }
    pub(super) fn receivers(&self) -> impl Iterator<Item = Id> + '_ {
        self.transfers
            .iter()
            .filter_map(|(_, t)| (t.kind == 16).then_some(t.id))
    }
}
impl Port {
    // Ordinary messages, kernel notifications and timers all publish
    // readiness here, including notifications produced during teardown.
    pub(super) fn enqueue(&mut self, message: Message) {
        self.queue.push_back(message);
        self.watchers.notify();
    }

    pub(super) fn full(&self) -> bool {
        self.queue.len() >= self.limit.unwrap_or(5) as usize
    }
}
impl State {
    // MACH_NOTIFY_SEND_ONCE is a header-only kernel message. A failed RPC
    // still wakes its caller if the server dies without using its reply right.
    pub(super) fn abandoned_reply(&mut self, id: Id) {
        let sequence = self.serial();
        if let Some(port) = self.ports.get_mut(&id) {
            let mut bytes = vec![0; 24];
            put(&mut bytes, 0, 18 << 8);
            put(&mut bytes, 4, 24);
            put(&mut bytes, 20, 71);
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
    pub(super) fn discard_transfers(&mut self, msg: &Message) {
        for (_, right) in &msg.transfers {
            if right.kind == 18 {
                self.abandoned_reply(right.id);
            } else if right.kind == 17 && let Some(port) = self.ports.get_mut(&right.id) {
                port.queued_sends -= 1;
            }
        }
    }

    pub(super) fn known_sender(&self, id: Id) -> bool {
        let port = &self.ports[&id];
        port.queued_sends != 0
            || port.last_sender.is_some_and(|(t, name)| {
                matches!(self.tasks.get(&t).and_then(|task| task.space.names.get(&name)),
                Some(Right::Port { object, sends: 1.., .. }) if *object == id)
        })
    }

    pub(super) fn has_senders(&mut self, id: Id) -> bool {
        if self.known_sender(id) {
            return true;
        }
        let holders = self.ports[&id].holders;
        for (&t, task) in holders.candidates(&self.tasks) {
            if let Some(name) = task.space.port_name(id)
                && matches!(task.space.names[&name], Right::Port { sends: 1.., .. })
            {
                self.ports.get_mut(&id).unwrap().last_sender = Some((t, name));
                return true;
            }
            if task.stashed().any(|&held| held == id) {
                return true;
            }
        }
        false
    }

    pub(super) fn notify_if_last_sender(&mut self, id: Id) {
        let Some(&(target, sync)) = self.no_senders.get(&id) else { return };
        let count = self.ports[&id].make_send_count;
        if count < sync || self.has_senders(id) {
            return;
        }
        self.no_senders.remove(&id);
        let seq = self.serial();
        if let Some(port) = self.ports.get_mut(&target) {
            port.enqueue(Message::name_notification(seq, count, 70));
        }
    }

    // A single deallocation or consumed voucher can only release this
    // object. A sweep of every process and queued message is unnecessary.
    pub(super) fn release_sender(&mut self, id: Id) {
        self.notify_if_last_sender(id);
        if (self.io_ports.contains(&id)
            || self.fileports.contains_key(&id)
            || self.audit_ports.contains_key(&id)
            || self.memory_entries.contains_key(&id)
            || self.display.is_surface_port(id))
            && !self.has_senders(id)
        {
            self.kill([id]);
        }
    }

    pub(super) fn notify_no_senders(&mut self) {
        let mut due = BTreeSet::new();
        for (&id, &(_, sync)) in &self.no_senders {
            let port = &self.ports[&id];
            if port.make_send_count >= sync && !self.known_sender(id) {
                due.insert(id);
            }
        }
        self.exclude_senders(&mut due);
        for id in due {
            let (target, _) = self.no_senders.remove(&id).unwrap();
            let count = self.ports[&id].make_send_count;
            let seq = self.serial();
            if let Some(port) = self.ports.get_mut(&target) {
                port.enqueue(Message::name_notification(seq, count, 70));
            }
        }
    }

    pub(super) fn exclude_senders(&mut self, due: &mut BTreeSet<Id>) {
        if due.is_empty() {
            return;
        }
        // A disconnect generally invalidates only a few hints. Look those
        // objects up directly instead of walking every task's full namespace.
        if due.len() <= 8 {
            due.retain(|&id| !self.has_senders(id));
            return;
        }
        for (&t, task) in &self.tasks {
            for id in task.stashed() {
                due.remove(id);
            }
            for (&name, right) in &task.space.names {
                if let Right::Port {
                    object, sends: 1.., ..
                } = right
                    && due.remove(object)
                {
                    self.ports.get_mut(object).unwrap().last_sender = Some((t, name));
                }
            }
            if due.is_empty() {
                return;
            }
        }
    }
    pub(super) fn send_possible(&mut self, target: Id, name: u32) {
        let seq = self.serial();
        if let Some(dest) = self.ports.get_mut(&target) {
            dest.enqueue(Message::name_notification(seq, name, 66));
        }
    }

    pub(super) fn wake_senders(&mut self, id: Id) {
        if self.ports[&id].full() {
            return;
        }
        self.ports[&id].watchers.notify();
        if !std::mem::take(&mut self.ports.get_mut(&id).unwrap().armed_senders) {
            return;
        }
        let mut notices = Vec::new();
        for task in self.tasks.values_mut() {
            let s = &mut task.space;
            s.notifications.retain(|&name, request| {
                if matches!(request.kind, NotificationKind::SendPossible { armed: true })
                    && s.names.get(&name).and_then(Right::object) == Some(id)
                {
                    notices.push((request.target, name));
                    return false;
                }
                true
            });
        }
        for (target, name) in notices {
            self.send_possible(target, name);
        }
    }

    pub(super) fn ready(&self, t: Id, n: u32) -> Kr<Option<(u32, Id)>> {
        self.ready_tracking(t, n, |_| {})
    }

    pub(super) fn ready_tracking(
        &self,
        t: Id,
        n: u32,
        observe: impl FnMut(Id),
    ) -> Kr<Option<(u32, Id)>> {
        let task = self.tasks.get(&t).ok_or(BAD_RECEIVER)?;
        self.ready_in(task, n, observe)
    }

    pub(super) fn ready_in(
        &self,
        task: &Task,
        n: u32,
        mut observe: impl FnMut(Id),
    ) -> Kr<Option<(u32, Id)>> {
        let names = &task.space.names;
        match names.get(&n) {
            Some(Right::Set) => Ok(task
                .space
                .members
                .range((n, 0)..=(n, u32::MAX))
                .filter_map(|(&(_, member), &object)| {
                    observe(object);
                    Some((member, object, self.ports[&object].queue.front()?.sequence))
                })
                .min_by_key(|x| x.2)
                .map(|(member, id, _)| (member, id))),
            Some(Right::Port {
                receive: true,
                object,
                ..
            }) => {
                observe(*object);
                Ok((!self.ports[object].queue.is_empty()).then_some((n, *object)))
            }
            _ => Err(BAD_RECEIVER),
        }
    }
}

/// Stage transfers using only the names mentioned by the message. Reads after
/// a move use the staged namespace, including the absence of a consumed name.
#[derive(Default)]
struct SendRights {
    touched: BTreeSet<u32>,
    pending: Space,
}

impl SendRights {
    fn take(&mut self, original: &Space, name: u32, disposition: u32, body: bool) -> Kr<Transfer> {
        if matches!(disposition, 19..=21) {
            let source = if self.touched.contains(&name) {
                &self.pending
            } else {
                original
            };
            let right = source.get(name)?;
            return match (disposition, right) {
                (19, Right::Port { object, sends: 1.., .. }) => Ok(Transfer { id: *object, kind: 17 }),
                (19, Right::Dead(_)) if body => Ok(Transfer { id: Id::MAX, kind: 17 }),
                (20 | 21, _) => Ok(Transfer { id: right.receiver()?, kind: disposition as u8 - 3 }),
                _ => Err(INVALID_RIGHT),
            };
        }
        if self.touched.insert(name) {
            self.pending.names.insert(name, original.get(name)?.clone());
        }
        if body {
            self.pending.take_message(name, disposition)
        } else {
            self.pending.take(name, disposition)
        }
    }

    fn commit(mut self, original: &mut Space) {
        for name in self.touched {
            if let Some(right) = self.pending.names.remove(&name) {
                // MOVE_RECEIVE can leave a send right under the same name.
                // Only commit the membership change once the send succeeds.
                if matches!(right, Right::Port { receive: false, .. }) {
                    original.leave_sets(name);
                }
                original.names.insert(name, right);
            } else {
                original.remove(name);
            }
        }
    }
}

impl Kernel {
    pub(super) fn send(
        &self,
        t: Id,
        mut packet: Packet,
        timeout: Option<u32>,
        notify: bool,
    ) -> Kr<MutexGuard<'_, State>> {
        // Parsing the immutable descriptor layout and mapping out-of-line
        // data need no right lookup. Keep MapViewOfFile outside State.
        let descriptors = message::descriptors(&packet.bytes)?;
        let mappings = message::open(&packet, &descriptors)?;
        let mut state = self.state.lock().unwrap();
        if !state.tasks.contains_key(&t) {
            return Err(INVALID_NAME);
        }
        state.expire_timers();
        let until = deadline(timeout);
        let b = &mut packet.bytes;
        let bits = word(b, 0);
        let dst = word(b, 8);
        let reply = word(b, 12);
        let remote = bits & 255;
        let local = (bits >> 8) & 255;
        let voucher = word(b, 16);
        let voucher_disp = (bits >> 16) & 255;
        if !(17..=21).contains(&remote)
            || !matches!((voucher, voucher_disp), (0, 0) | (1.., 17 | 19))
            || (local == 0 && reply != 0)
            || (local != 0 && !(17..=21).contains(&local))
        {
            return Err(BAD_HEADER);
        }
        // Stage transfers until the complete message can be enqueued. On
        // wake, repeat lookup because the destination may have died.
        loop {
            if state
                .tasks
                .get(&t)
                .is_some_and(|task| task.terminated.is_some())
            {
                return Err(0x10000007); // MACH_SEND_INTERRUPTED
            }
            let original = &state.tasks.get(&t).ok_or(INVALID_DEST)?.space;
            let mut rights = SendRights::default();
            let dest = rights
                .take(original, dst, remote, false)
                .map_err(|_| INVALID_DEST)?;
            let port = state.ports.get(&dest.id).ok_or(INVALID_DEST)?;
            if port.kernel_owner.is_some()
                || state.fileports.contains_key(&dest.id)
                || state.audit_ports.contains_key(&dest.id)
                || state.memory_entries.contains_key(&dest.id)
                || state.display.is_surface_port(dest.id)
            {
                return Err(INVALID_DEST);
            }
            if dest.kind != 18 && port.full() {
                if until.is_some_and(|d| Instant::now() >= d) {
                    // MACH_SEND_NOTIFY arms a delayed request on a full
                    // queue, even though the message itself was not sent.
                    if notify
                        && let Some(Notification {
                            kind: NotificationKind::SendPossible { armed },
                            ..
                        }) = state.space(t).notifications.get_mut(&dst)
                    {
                        *armed = true;
                        state.ports.get_mut(&dest.id).unwrap().armed_senders = true;
                    }
                    return Err(0x10000004);
                }
                // Only space on this destination, port death or a change to
                // our own task can unblock the send. Recheck after waking.
                let mut waiter = SourceWait::default();
                waiter.ports.push(dest.id);
                state = self.wait_on_ports(state, t, &mut waiter, until);
                continue;
            }
            // A send right moved or made for the reply or body stays live
            // in the queued transfers. Only a consumed destination or voucher
            // can drop the last send or reach a no-senders sync count here.
            let mut moved_voucher = None;
            // Consume the voucher's send disposition transactionally. WSM
            // currently carries no voucher attributes into the receiver.
            if voucher != 0 {
                let right = rights
                    .take(original, voucher, voucher_disp, false)
                    .map_err(|_| 0x10000005u32)?;
                moved_voucher = (voucher_disp == 17).then_some(right.id);
                put(b, 16, 0);
            }
            // A moved receive right or semaphore send can invalidate another
            // wait in the sender. Kernel-owned semaphores cannot be destinations.
            let mut sender_changed = moved_voucher.is_some() || remote == 17;
            let mut transfers = Vec::new();
            let mut made_sends = Vec::new();
            if remote == 20 {
                made_sends.push(dest.id);
            }
            let mut new_bits = (bits & 0x80000000) | ((dest.kind as u32) << 8);
            // XNU ipc_kmsg_copyin_header_validate allows a null local name
            // with a send disposition. QuartzCore reuses the received header
            // for synchronous replies and clears only msgh_local_port.
            // Translate the type even when there is no right to transfer.
            if matches!(reply, 0 | u32::MAX) {
                new_bits |= match local {
                    17 | 19 | 20 => 17,
                    18 | 21 => 18,
                    _ => 0,
                };
            } else {
                let right = rights
                    .take(original, reply, local, true)
                    .map_err(|_| 0x10000009u32)?;
                if local == 20 {
                    made_sends.push(right.id);
                }
                sender_changed |= local == 17;
                new_bits |= right.kind as u32;
                transfers.push((TransferSlot::Inline(8), right));
            }
            let mut ports = packet.ports.iter().copied().enumerate();
            for &off in &descriptors {
                let ty = b[off + 11];
                if !matches!(ty, 0 | 2) {
                    continue;
                }
                let user_disposition = b[off + 10] as u32;
                sender_changed |= user_disposition == 16;
                // Even null and dead names must carry a receive disposition.
                b[off + 10] = match user_disposition {
                    16..=18 => user_disposition as u8,
                    19 | 20 => 17,
                    21 => 18,
                    _ => return Err(SEND_INVALID_RIGHT),
                };
                let mut stage = |slot, source| -> Kr<()> {
                    if source != 0 && source != u32::MAX {
                        let right = rights
                            .take(original, source, user_disposition, true)
                            .map_err(|_| SEND_INVALID_RIGHT)?;
                        sender_changed |= user_disposition == 17;
                        if user_disposition == 20 {
                            made_sends.push(right.id);
                        }
                        transfers.push((slot, right));
                    }
                    Ok(())
                };
                if ty == 0 {
                    stage(TransferSlot::Inline(off), word(b, off))?;
                } else {
                    for (index, name) in ports.by_ref().take(word(b, off + 12) as usize) {
                        stage(TransferSlot::Array(index), name)?;
                    }
                }
            }
            put(b, 0, new_bits);
            let len = b.len() as u32;
            put(b, 4, len);
            put(b, 8, if reply == u32::MAX { u32::MAX } else { 0 });
            put(b, 12, 0);
            let msg = Message {
                // Capture the authenticated task at send time. The sender can
                // exit while the message is queued.
                credentials: state.tasks[&t].credentials,
                sender_pid: if state.init == Some(t) { 1 } else { t as u32 },
                packet,
                transfers,
                mappings,
                sequence: state.serial(),
            };
            for id in msg.receivers() {
                let mut next = Some(dest.id);
                while let Some(ancestor) = next {
                    if ancestor == id {
                        return Err(SEND_INVALID_RIGHT);
                    }
                    next = state.ports[&ancestor].transit;
                }
            }
            for id in msg.receivers() {
                // Context is a pointer in the sender's address space. An
                // ordinary MOVE_RECEIVE never conveys the sender's guard.
                let port = state.ports.get_mut(&id).unwrap();
                port.transit = Some(dest.id);
                port.context = 0;
                port.guarded = false;
                port.strict_guard = false;
            }
            for id in made_sends {
                let port = state.ports.get_mut(&id).unwrap();
                port.make_send_count = port.make_send_count.wrapping_add(1);
            }
            for (_, right) in &msg.transfers {
                if right.kind == 17 && let Some(port) = state.ports.get_mut(&right.id) {
                    port.queued_sends += 1;
                }
            }
            mark("send", t, dest.id, msg.sequence, 0);
            rights.commit(state.space(t));
            state.ports.get_mut(&dest.id).unwrap().enqueue(msg);
            if matches!(remote, 17 | 20) {
                state.notify_if_last_sender(dest.id);
            }
            if let Some(id) = moved_voucher {
                state.release_sender(id);
            }
            if sender_changed {
                state.tasks[&t].waiting.notify();
            }
            return Ok(state);
        }
    }

    pub(super) fn receive(
        &self,
        mut state: MutexGuard<State>,
        t: Id,
        n: u32,
        capacity: u32,
        timeout: Option<u32>,
        options: u32,
    ) -> Kr<Reply> {
        let until = deadline(timeout);
        let mut waiter = (timeout != Some(0)).then(SourceWait::default);
        let (member, id) = loop {
            if state
                .tasks
                .get(&t)
                .is_some_and(|task| task.terminated.is_some())
            {
                return Err(0x10004005); // MACH_RCV_INTERRUPTED
            }
            if let Some(pending) = &mut state.tasks.get_mut(&t).ok_or(INVALID_NAME)?.remote_map
                && let Some(request) = pending.claim()
            {
                return Ok(request);
            }
            let ready = match &mut waiter {
                Some(w) => state.ready_tracking(t, n, |id| w.ports.push(id)),
                None => state.ready(t, n),
            };
            if let Some(found) = ready? {
                break found;
            }
            if until.is_some_and(|d| Instant::now() >= d) {
                return Err(0x10004003);
            }
            state = self.wait_on_ports(state, t, waiter.as_mut().unwrap(), until);
        };
        let port = state.ports.get_mut(&id).unwrap();
        let q = &mut port.queue;
        let size = q.front().unwrap().packet.bytes.len() as u32;
        let too_large = size + trailer_size(options) > capacity;
        if too_large && options & 4 != 0 {
            return Ok(Reply::TooLarge(size, (options & 8 != 0).then_some(member)));
        }
        let seqno = port.seqno;
        port.seqno = seqno.wrapping_add(1);
        let context = port.context;
        let was_full = q.len() >= port.limit.unwrap_or(5) as usize;
        let msg = q.pop_front().unwrap();
        mark("recv", msg.sender_pid as Id, t, msg.sequence, u32::from_le_bytes(msg.packet.bytes[20..24].try_into().unwrap()) as Id);
        // Only a formerly full queue can have blocked senders. A destructive
        // short receive can also produce port-death or send-once notifications.
        if was_full {
            state.wake_senders(id);
        }
        if too_large {
            state.discard_transfers(&msg);
            state.kill(msg.receivers());
            state.notify_no_senders();
            state.collect_fileports();
            return Err(0x10004004);
        }
        let Message {
            sender_pid,
            credentials,
            mut packet,
            transfers,
            mappings,
            ..
        } = msg;
        let mut trailer = trailer(options, seqno, sender_pid, context);
        if sender_pid != 0 && trailer.len() >= 20 {
            put(&mut trailer, 12, credentials.user[1]);
            put(&mut trailer, 16, credentials.group[1]);
            if trailer.len() >= 52 {
                for (i, v) in credentials.token(sender_pid).into_iter().enumerate() {
                    put(&mut trailer, 20 + i * 4, v);
                }
            }
        }
        put(&mut packet.bytes, 12, member);
        for (offset, right) in transfers {
            let name = if let Some(p) = state.ports.get_mut(&right.id) {
                if right.kind == 16 {
                    p.transit = None
                } else if right.kind == 17 {
                    p.queued_sends -= 1;
                }
                p.holders.include(t);
                let task = state.tasks.get_mut(&t).unwrap();
                let name = task.space.grant_local(right);
                let kind = match right.kind {
                    16 => 1,
                    17 => 0,
                    18 => 2,
                    _ => unreachable!(),
                };
                task.grants.push((name, kind));
                name
            } else {
                u32::MAX
            };
            match offset {
                TransferSlot::Inline(off) => put(&mut packet.bytes, off, name),
                TransferSlot::Array(index) => packet.ports[index] = name,
            }
        }
        let task = state.tasks.get_mut(&t).unwrap();
        task.pending = mappings;
        let needs_ack = !task.pending.is_empty() || !task.grants.is_empty();
        Ok(Reply::Message(packet, trailer, needs_ack))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send_header(client: &mut Client, bits: u32, dest: u32, reply: u32, voucher: u32) {
        let packet = Packet {
            bytes: [bits, 24, dest, reply, voucher, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            ..Default::default()
        };
        assert_eq!(client.value(Request::Send(packet, Some(0), false)), Ok(0));
    }

    #[test]
    fn send_right_snapshot_checks_local_urefs_without_consuming_them() {
        let mut client = Client::default();
        let port = client.allocate(1).unwrap();
        let other = client.allocate(1).unwrap();
        assert_eq!(client.insert(port, port, 20), 0);
        let query = || {
            vec![
                Poll::SendRight(port),
                Poll::SendRight(other),
                Poll::SendRight(0),
            ]
        };
        assert_eq!(
            client.poll(query()),
            [true, false, false].map(Readiness::SendRight)
        );
        assert_eq!(client.refs(port, 0), Ok(1));
        assert_eq!(client.deallocate(port), 0);
        assert_eq!(client.poll(query()), [false; 3].map(Readiness::SendRight));
        assert_eq!(client.refs(port, 1), Ok(1));
    }

    #[test]
    fn bulk_uref_release_notifies_only_on_the_last_send() {
        let mut client = Client::default();
        let watched = client.allocate(1).unwrap();
        let target = client.allocate(1).unwrap();
        assert_eq!(client.insert(watched, watched, 20), 0);
        assert_eq!(client.notify_no_senders(watched, target, 21, 1), Ok(0));
        assert_eq!(client.modify(watched, 0, 10), 0);
        assert_eq!(client.modify(watched, 0, -12), INVALID_VALUE);
        assert_eq!(client.modify(watched, 0, -7), 0);
        assert_eq!(client.ready_port(target), Ok(0));
        assert_eq!(client.modify(watched, 0, 65535), 0);
        assert_eq!(client.modify(watched, 0, -4), 0);
        assert_eq!(client.refs(watched, 0), Ok(65535));
        assert_eq!(client.ready_port(target), Ok(0));
        assert_eq!(client.modify(watched, 0, -65535), 0);
        assert_eq!(client.ready_port(target), Ok(target));
    }

    #[test]
    fn no_senders_fires_for_consumed_destinations_and_vouchers() {
        for bits in [17, 20, 19 | (17 << 16)] {
            let mut client = Client::default();
            let watched = client.allocate(1).unwrap();
            let target = client.allocate(1).unwrap();
            if bits != 20 {
                assert_eq!(client.insert(watched, watched, 20), 0);
            }
            assert_eq!(client.notify_no_senders(watched, target, 21, 1), Ok(0));
            assert_eq!(client.ready_port(target), Ok(0));
            if bits > 255 {
                let dest = client.allocate(1).unwrap();
                assert_eq!(client.insert(dest, dest, 20), 0);
                send_header(&mut client, bits, dest, 0, watched);
            } else {
                send_header(&mut client, bits, watched, 0, 0);
            }
            let Reply::Message(packet, _, false) =
                client.call(Request::Receive(target, 128, Some(0), 0))
            else {
                panic!("missing no-senders notification");
            };
            assert_eq!(word(&packet.bytes, 20), 70);
            assert_eq!(word(&packet.bytes, 32), 1);
        }
    }

    #[test]
    fn connection_construction_and_destruction_are_atomic_on_bad_options() {
        let mut c = Client::default();
        let service = c.allocate(1).unwrap();
        let before = c.stats().unwrap();
        assert_eq!(c.construct(2, 1025, 0, None), Err(4));
        assert_eq!(c.construct(0x10, 0, 0, Some(service)), Err(INVALID_RIGHT));
        assert_eq!(c.stats().unwrap(), before);
        assert_eq!(c.insert(service, service, 20), 0);
        let name = c.construct(0x33, 7, 1234, Some(service)).unwrap();
        assert_eq!(c.status(name).unwrap()[3], 7);
        assert_eq!(c.check_service(name, service), Ok(0));
        assert_eq!(c.port_context(name), Ok(0));
        assert_eq!(c.assert_guard(name, 1234), 0);
        assert_eq!(c.destruct(name, -2), Err(INVALID_VALUE));
        assert_eq!(c.refs(name, 0), Ok(1));
        assert_eq!(c.refs(name, 1), Ok(1));
        assert_eq!(c.notify_no_senders(name, service, 21, 1), Ok(0));
        assert_eq!(c.destruct(name, -1), Ok(0));
        assert_eq!(c.refs(name, 1), Err(INVALID_NAME));
        assert_eq!(c.ready_port(service), Ok(service));
        assert_eq!(c.stats().unwrap().ports, before.ports);
    }

    #[test]
    fn shared_port_tracks_grants_and_falls_back_for_many_namespaces() {
        let mut state = State::default();
        for t in 1..=5 {
            state.tasks.insert(t, Task::default());
        }
        let id = state.port(Port::default());
        let recv = state.grant(4, Transfer { id, kind: 16 });
        let once = state.grant(2, Transfer { id, kind: 18 });
        let send = state.grant(2, Transfer { id, kind: 17 });
        let holders = state.ports[&id].holders;
        assert_eq!(
            holders
                .candidates(&state.tasks)
                .map(|(&t, _)| t)
                .collect::<Vec<_>>(),
            [2, 4]
        );
        state.modify(2, send, 0, -1).unwrap();
        assert!(!state.has_senders(id));
        let last = state.grant(5, Transfer { id, kind: 17 });
        assert!(state.ports[&id].holders.shared);
        assert!(state.has_senders(id));
        state.modify(4, recv, 1, -1).unwrap();
        assert_eq!(state.space(2).get(once).unwrap().counts()[4], 1);
        assert_eq!(state.space(5).get(last).unwrap().counts()[4], 1);
    }

    #[test]
    fn port_death_retires_coalesced_and_all_send_once_names() {
        let mut state = State::default();
        let id = state.port(Port::default());
        let other = state.port(Port::default());
        state.tasks.insert(1, Task::default());
        state.space(1).next = 0x1003;
        let first = state.grant(1, Transfer { id, kind: 18 });
        let send = state.grant(1, Transfer { id, kind: 17 });
        let second = state.grant(1, Transfer { id, kind: 18 });
        let keep = state.grant(
            1,
            Transfer {
                id: other,
                kind: 17,
            },
        );
        assert_eq!(state.grant(1, Transfer { id, kind: 17 }), send);
        let space = state.space(1);
        assert_eq!(space.object_names(id).collect::<Vec<_>>(), [first, send, second]);
        state.kill([id]);
        let space = state.space(1);
        assert_eq!(space.first_object_name(id), None);
        assert_eq!(space.port_name(other), Some(keep));
        for (name, count) in [(first, 1), (second, 1), (send, 2)] {
            assert_eq!(space.get(name).unwrap().counts()[4], count);
        }
    }

    #[test]
    fn queued_reply_holds_the_last_send_until_discarded() {
        let mut client = Client::default();
        let watched = client.allocate(1).unwrap();
        let target = client.allocate(1).unwrap();
        let dest = client.allocate(1).unwrap();
        assert_eq!(client.insert(dest, dest, 20), 0);
        assert_eq!(client.insert(watched, watched, 20), 0);
        assert_eq!(client.notify_no_senders(watched, target, 21, 1), Ok(0));
        send_header(&mut client, 19 | (17 << 8), dest, watched, 0);
        assert_eq!(client.ready_port(target), Ok(0));
        assert_eq!(client.destroy(dest), 0);
        assert_eq!(client.ready_port(target), Ok(target));
    }

    #[test]
    fn queued_copy_and_received_right_each_hold_the_last_sender() {
        let mut client = Client::default();
        let watched = client.allocate(1).unwrap();
        let target = client.allocate(1).unwrap();
        let dest = client.allocate(1).unwrap();
        assert_eq!(client.insert(watched, watched, 20), 0);
        assert_eq!(client.notify_no_senders(watched, target, 21, 1), Ok(0));
        send_header(&mut client, 20 | (19 << 8), dest, watched, 0);
        assert_eq!(client.deallocate(watched), 0);
        assert_eq!(client.status(watched).unwrap()[6], 1);
        assert_eq!(client.ready_port(target), Ok(0));
        let Reply::Message(packet, _, true) = client.call(Request::Receive(dest, 128, Some(0), 0))
        else {
            panic!("missing queued message");
        };
        assert_eq!(word(&packet.bytes, 8), watched);
        assert_eq!(client.value(Request::FinishReceive(true)), Ok(0));
        assert_eq!(client.ready_port(target), Ok(0));
        assert_eq!(client.deallocate(watched), 0);
        assert_eq!(client.status(watched).unwrap()[6], 0);
        assert_eq!(client.ready_port(target), Ok(target));
    }

    #[test]
    fn send_wait_observes_capacity_and_right_loss_without_sending() {
        let mut client = Client::default();
        let name = client.allocate(1).unwrap();
        assert_eq!(client.insert(name, name, 20), 0);
        assert_eq!(client.set_qlimit(name, 1), 0);
        let source = WaitSource::Send { name, disposition: 17 };
        send_header(&mut client, 19, name, 0, 0);
        assert_eq!(client.wait_for_sources(vec![source], 0), None);
        assert_eq!(client.set_qlimit(name, 2), 0);
        assert_eq!(client.wait_for_sources(vec![source], 0), Some(0));
        assert_eq!(client.set_qlimit(name, 1), 0);
        assert!(matches!(client.call(Request::Receive(name, 128, Some(0), 0)), Reply::Message(..)));
        assert_eq!(client.wait_for_sources(vec![source], 0), Some(0));
        assert_eq!(client.refs(name, 0), Ok(1));
        send_header(&mut client, 19, name, 0, 0);
        assert_eq!(client.deallocate(name), 0);
        assert_eq!(client.wait_for_sources(vec![source], 0), Some(0));
        let make = WaitSource::Send { name, disposition: 20 };
        assert_eq!(client.wait_for_sources(vec![make], 0), None);
        assert_eq!(client.destroy(name), 0);
        assert_eq!(client.wait_for_sources(vec![make], 0), Some(0));
    }

    #[test]
    fn process_waits_distinguish_exec_from_exit() {
        let kernel = Arc::new(Kernel::default());
        let mut observer = Client::local(kernel.clone());
        let mut worker = Client::local(kernel);
        let pid = worker.pid();
        let generation = observer.process_generation(pid).unwrap();
        let exit = WaitSource::Process { pid, exec: None, exit: true };
        let exec = WaitSource::Process { pid, exec: Some(generation), exit: false };
        assert_eq!(observer.wait_for_sources(vec![exit, exec], 0), None);
        worker.stage_ports(None, PortActions::default()).unwrap();
        assert_eq!(observer.wait_for_sources(vec![exit, exec], 0), Some(1));
        drop(worker);
        assert_eq!(observer.wait_for_sources(vec![exec, exit], 0), Some(1));
    }

    #[test]
    fn last_sender_hint_cannot_keep_a_stale_name_or_dead_task_alive() {
        let mut state = State::default();
        let ports: Vec<_> = (0..12).map(|_| state.port(Port::default())).collect();
        let candidates = || ports.iter().copied().collect::<BTreeSet<_>>();
        state.tasks.insert(1, Task::default());
        state.tasks.insert(2, Task::default());
        let mut names = Vec::new();
        for &id in &ports {
            names.push(state.grant(1, Transfer { id, kind: 17 }));
        }
        let mut due = candidates();
        state.exclude_senders(&mut due);
        assert!(due.is_empty());
        assert!(ports.iter().all(|&id| state.known_sender(id)));
        let a = ports[0];
        state.space(1).remove(names[0]);
        state.space(1).install(names[0], Right::Once(ports[1]));
        assert!(!state.has_senders(a));
        state.grant(2, Transfer { id: a, kind: 17 });
        assert!(state.has_senders(a));
        state.tasks.remove(&2);
        assert!(!state.has_senders(a));
        state.tasks.get_mut(&1).unwrap().ports.registered[0] = a;
        assert!(state.has_senders(a));
        state.tasks.remove(&1);
        assert!(!state.has_senders(a));
    }

    #[test]
    fn timer_deadlines_follow_rearm_cancel_and_port_death() {
        let kernel = Arc::new(Kernel::default());
        let mut client = Client::local(kernel.clone());
        let a = client.timer_create();
        let b = client.timer_create();
        let pending = || kernel.state.lock().unwrap().deadlines.len();
        let second = crate::commpage::APPLE_TIMEBASE_HZ;
        assert_eq!(client.timer_arm(a, 10 * second, 0), 0);
        assert_eq!(client.timer_arm(a, 20 * second, 0), 0);
        assert_eq!(client.timer_arm(b, 30 * second, 0), 0);
        assert_eq!(pending(), 2);
        assert_eq!(client.timer_cancel(a), Ok(20 * second));
        assert_eq!(client.timer_destroy(b), 0);
        assert_eq!(pending(), 0);
        assert_eq!(client.timer_arm(a, 0, 0), 0);
        assert_eq!(client.ready_port(a), Ok(a));
        assert_eq!(pending(), 0);
    }

    #[test]
    fn set_members_follow_only_committed_moves_and_live_receivers() {
        let mut state = State::default();
        state.tasks.insert(1, Task::default());
        let id = state.port(Port::default());
        let space = state.space(1);
        space.next = 0x1003;
        let a = space.add(Right::Set);
        let b = space.add(Right::Set);
        let name = state.grant(1, Transfer { id, kind: 16 });
        state.grant(1, Transfer { id, kind: 17 });
        let space = state.space(1);
        for set in [a, b] {
            space.member(name, set, -22).unwrap();
        }
        let mut staged = SendRights::default();
        staged.take(space, name, 16, true).unwrap();
        assert_eq!(space.members.len(), 2);
        staged.commit(space);
        assert!(space.members.is_empty());
        assert_eq!(space.grant_local(Transfer { id, kind: 16 }), name);
        space.member(name, a, -20).unwrap();
        space.member(name, b, -20).unwrap();
        assert_eq!(space.members, BTreeMap::from([((b, name), id)]));
        state.modify(1, b, 3, -1).unwrap();
        assert!(state.space(1).members.is_empty());
        assert_eq!(state.space(1).member(name, 0, -20), Err(12));
        state.space(1).member(name, a, -22).unwrap();
        state.kill([id]);
        assert!(state.space(1).members.is_empty());
        assert_eq!(state.ready(1, a), Ok(None));
    }

    #[test]
    fn source_wait_tracks_empty_member_queues_by_object() {
        let mut client = Client::default();
        let set = client.allocate(3).unwrap();
        let first = client.allocate(1).unwrap();
        let second = client.allocate(1).unwrap();
        let other = client.allocate(1).unwrap();
        for name in [first, second] {
            assert_eq!(client.member(name, set, -22), 0);
        }
        {
            let Service::Local(kernel, task) = &client.service else {
                unreachable!();
            };
            let state = kernel.state.lock().unwrap();
            let mut ports = Vec::new();
            assert_eq!(
                state.ready_tracking(*task, set, |id| ports.push(id)),
                Ok(None)
            );
            let names = &state.tasks[task].space.names;
            assert_eq!(
                ports,
                [first, second].map(|n| names[&n].receiver().unwrap())
            );
            assert!(!ports.contains(&names[&other].receiver().unwrap()));
        }
        send_header(&mut client, 20, second, 0, 0);
        assert_eq!(
            client.wait_for_sources(vec![WaitSource::MachPort(set)], 0),
            Some(0)
        );
        assert_eq!(client.ready_port(set), Ok(second));
    }

    #[test]
    #[ignore = "wall-clock check for short Mach waits on an idle Windows host"]
    fn short_source_waits_respect_the_scheduler_deadline() {
        let mut client = Client::default();
        let receiver = client.allocate(1).unwrap();
        for micros in [1000, 4000] {
            let requested = Duration::from_micros(micros.into());
            let mut samples = [Duration::ZERO; 31];
            for sample in &mut samples {
                let start = Instant::now();
                assert_eq!(
                    client.wait_for_sources(vec![WaitSource::Receive(receiver)], micros),
                    None
                );
                *sample = start.elapsed();
                assert!(*sample >= requested);
            }
            samples.sort_unstable();
            let median = samples[samples.len() / 2];
            eprintln!("Mach wait {requested:?}: median {median:?}");
            assert!(median < requested + Duration::from_millis(3));
        }
    }

    #[test]
    fn cached_wait_tracks_changed_members_and_releases_watchers_on_detach() {
        let kernel = Arc::new(Kernel::default());
        let mut observer = Client::local(kernel.clone());
        let mut owner = Client::local(kernel.clone());
        let set = observer.allocate(3).unwrap();
        let a = observer.allocate(1).unwrap();
        let b = observer.allocate(1).unwrap();
        let server = owner.allocate(1).unwrap();
        assert_eq!(owner.publish("wait-server", server), 0);
        assert_eq!(owner.set_qlimit(server, 0), 0);
        let dest = observer.lookup("wait-server").unwrap();
        let Service::Local(_, t) = &observer.service else {
            unreachable!()
        };
        let t = *t;
        let id = |n| {
            kernel.state.lock().unwrap().tasks[&t].space.names[&n]
                .object()
                .unwrap()
        };
        let (ia, ib, external) = (id(a), id(b), id(dest));
        let watchers = |id| kernel.state.lock().unwrap().ports[&id].watchers.0.clone();
        let wait = |client: &mut Client| {
            client.wait_for_sources(
                vec![
                    WaitSource::MachPort(set),
                    WaitSource::Send {
                        name: dest,
                        disposition: 19,
                    },
                ],
                3000,
            )
        };
        assert_eq!(observer.member(a, set, -22), 0);
        assert_eq!(wait(&mut observer), None);
        let first = watchers(ia);
        assert_eq!(first.len(), 1);
        assert_eq!(wait(&mut observer), None);
        assert!(Arc::ptr_eq(&first[0], &watchers(ia)[0]));
        assert_eq!(observer.member(a, set, -23), 0);
        assert_eq!(observer.member(b, set, -22), 0);
        assert_eq!(wait(&mut observer), None);
        assert!(watchers(ia).is_empty());
        assert_eq!(watchers(ib).len(), 1);
        assert_eq!(watchers(external).len(), 1);
        send_header(&mut observer, 20, b, 0, 0);
        assert_eq!(wait(&mut observer), Some(0));
        drop(observer);
        assert!(watchers(external).is_empty());
    }

    #[test]
    fn blocked_send_wakes_on_capacity_and_port_death() {
        let kernel = Arc::new(Kernel::default());
        let mut receiver = Client::local(kernel.clone());
        let name = receiver.allocate(1).unwrap();
        assert_eq!(receiver.publish("blocked", name), 0);
        assert_eq!(receiver.set_qlimit(name, 0), 0);
        for destroy in [false, true] {
            let mut sender = Client::local(kernel.clone());
            let dest = sender.lookup("blocked").unwrap();
            let packet = Packet {
                bytes: [19u32, 24, dest, 0, 0, 0]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect(),
                ..Default::default()
            };
            let wait =
                std::thread::spawn(move || sender.value(Request::Send(packet, Some(5000), false)));
            let limit = Instant::now() + Duration::from_secs(4);
            loop {
                let state = kernel.state.lock().unwrap();
                if !state.ports[&state.services["blocked"]]
                    .watchers
                    .0
                    .is_empty()
                {
                    break;
                }
                drop(state);
                assert!(Instant::now() < limit);
                std::thread::yield_now();
            }
            if destroy {
                assert_eq!(receiver.destroy(name), 0);
                assert_eq!(wait.join().unwrap(), Err(INVALID_DEST));
            } else {
                assert_eq!(receiver.set_qlimit(name, 1), 0);
                assert_eq!(wait.join().unwrap(), Ok(0));
                assert_eq!(receiver.ready_port(name), Ok(name));
            }
        }
    }

    #[test]
    fn waiting_for_multiple_sources_leaves_the_signaled_source_available() {
        let mut client = Client::default();
        let receiver = client.allocate(1).unwrap();
        let semaphore = client.semaphore_create(0, 0).unwrap();
        let sources = || vec![WaitSource::Receive(receiver), WaitSource::Semaphore(semaphore)];
        assert_eq!(client.wait_for_sources(sources(), 0), None);
        assert_eq!(client.semaphore(-33, &[u64::from(semaphore)]), 0);
        assert_eq!(client.wait_for_sources(sources(), 0), Some(1));
        assert_eq!(client.semaphore(-38, &[u64::from(semaphore), 0, 0]), 0);
        assert_eq!(client.wait_for_sources(sources(), 0), None);
    }
}
