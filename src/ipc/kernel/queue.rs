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
            port.queue.push_back(Message {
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
    pub(super) fn discard_replies(&mut self, msg: &Message) {
        for (_, right) in &msg.transfers {
            if right.kind == 18 {
                self.abandoned_reply(right.id);
            }
        }
    }

    pub(super) fn notify_no_senders(&mut self) {
        let mut due = BTreeSet::new();
        for (&id, &(_, sync)) in &self.no_senders {
            if self.ports[&id].make_send_count >= sync {
                due.insert(id);
            }
        }
        if due.is_empty() {
            return;
        }
        for task in self.tasks.values() {
            for id in task.stashed() {
                due.remove(id);
            }
            for right in task.space.names.values() {
                if let Right::Port {
                    object, sends: 1.., ..
                } = right
                {
                    due.remove(object);
                }
            }
            if due.is_empty() {
                return;
            }
        }
        for msg in self.ports.values().flat_map(|p| &p.queue) {
            for (_, right) in &msg.transfers {
                if right.kind == 17 {
                    due.remove(&right.id);
                }
            }
            if due.is_empty() {
                return;
            }
        }
        for id in due {
            let (target, _) = self.no_senders.remove(&id).unwrap();
            let count = self.ports[&id].make_send_count;
            let seq = self.serial();
            if let Some(port) = self.ports.get_mut(&target) {
                port.queue
                    .push_back(Message::name_notification(seq, count, 70));
            }
        }
    }
    pub(super) fn send_possible(&mut self, target: Id, name: u32) {
        let seq = self.serial();
        if let Some(dest) = self.ports.get_mut(&target) {
            dest.queue
                .push_back(Message::name_notification(seq, name, 66));
        }
    }

    pub(super) fn wake_senders(&mut self, id: Id) {
        if self.ports[&id].full() {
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
        let task = self.tasks.get(&t).ok_or(BAD_RECEIVER)?;
        let names = &task.space.names;
        match names.get(&n) {
            Some(Right::Set) => Ok(names
                .iter()
                .filter_map(|(&member, r)| {
                    let Right::Port {
                        receive: true,
                        object,
                        sets,
                        ..
                    } = r
                    else {
                        return None;
                    };
                    if !sets.contains(&n) {
                        return None;
                    }
                    Some((member, *object, self.ports[object].queue.front()?.sequence))
                })
                .min_by_key(|x| x.2)
                .map(|(member, id, _)| (member, id))),
            Some(Right::Port {
                receive: true,
                object,
                ..
            }) => Ok((!self.ports[object].queue.is_empty()).then_some((n, *object))),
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
        mut state: MutexGuard<State>,
        t: Id,
        mut packet: Packet,
        timeout: Option<u32>,
        notify: bool,
    ) -> Kr<u32> {
        let until = deadline(timeout);
        let descriptors = message::descriptors(&packet.bytes)?;
        let mappings = message::open(&packet)?;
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
            || (reply == 0 && local != 0)
            || (reply != 0 && !(17..=21).contains(&local))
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
                    }
                    return Err(0x10000004);
                }
                state = self.wait(state, until);
                continue;
            }
            // Consume the voucher's send disposition transactionally. WSM
            // currently carries no voucher attributes into the receiver.
            if voucher != 0 {
                rights
                    .take(original, voucher, voucher_disp, false)
                    .map_err(|_| 0x10000005u32)?;
                put(b, 16, 0);
            }
            let mut transfers = Vec::new();
            let mut made_sends = Vec::new();
            if remote == 20 {
                made_sends.push(dest.id);
            }
            let mut new_bits = (bits & 0x80000000) | ((dest.kind as u32) << 8);
            if reply != 0 {
                let right = rights
                    .take(original, reply, local, true)
                    .map_err(|_| 0x10000009u32)?;
                if local == 20 {
                    made_sends.push(right.id);
                }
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
            put(b, 8, 0);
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
            rights.commit(state.space(t));
            state.ports.get_mut(&dest.id).unwrap().queue.push_back(msg);
            state.notify_no_senders();
            if voucher_disp == 17 {
                state.collect_fileports();
            }
            return Ok(0);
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
            if let Some(found) = state.ready(t, n)? {
                break found;
            }
            if until.is_some_and(|d| Instant::now() >= d) {
                return Err(0x10004003);
            }
            state = self.wait(state, until)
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
        // Only a formerly full queue can have blocked senders. A destructive
        // short receive can also produce port-death or send-once notifications.
        if was_full {
            state.wake_senders(id);
        }
        if was_full || too_large {
            self.changed.notify_all();
        }
        if too_large {
            state.discard_replies(&msg);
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
                }
                let task = state.tasks.get_mut(&t).unwrap();
                let name = task.space.grant(right);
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
        state.tasks.get_mut(&t).unwrap().pending = mappings;
        Ok(Reply::Message(packet, trailer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
