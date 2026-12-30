//! IOServiceUserNotification delivery for the session's dynamic disk entries.
use super::*;

impl State {
    // IOIteratorNext arms the notification when it drains the initial set.
    // Check for an intervening attach under the same lock as registration.
    pub(super) fn arm_disk_match(&mut self, t: Id, name: u32, reg: disk::Match) -> Kr<u32> {
        if reg.reference.len() > 8 || !(1..=6).contains(&reg.stage) {
            return Err(INVALID_VALUE);
        }
        let space = self.space(t);
        let iterator = space.copy_send(name)?;
        let wake = space.get(reg.wake)?.receiver()?;
        if !self.io_ports.contains(&iterator) || self.ports[&iterator].kernel_owner != Some(t) {
            return Err(INVALID_RIGHT);
        }
        if self.disk.stage() >= reg.stage {
            return Ok(1);
        }
        self.disk_matches.insert(iterator, (wake, reg));
        Ok(0)
    }

    pub(super) fn notify_disk_matches(&mut self) {
        let stage = self.disk.stage();
        let ready: Vec<_> = self
            .disk_matches
            .iter()
            .filter_map(|(&id, (_, m))| (stage >= m.stage).then_some(id))
            .collect();
        for iterator in ready {
            let (wake, reg) = self.disk_matches.remove(&iterator).unwrap();
            // XNU OSNotificationHeader64. The iterator is the reply right,
            // so IOKitLib can distinguish a live subscription from a stale ping.
            let size = 32 + 8 * reg.reference.len();
            let mut bytes = vec![0; 32];
            message::put(&mut bytes, 0, (17 << 8) | 17);
            message::put(&mut bytes, 4, size as u32);
            message::put(&mut bytes, 20, 53);
            message::put(&mut bytes, 28, if reg.publish { 100 } else { 101 });
            for reference in reg.reference {
                bytes.extend(reference.to_le_bytes());
            }
            let sequence = self.serial();
            self.ports.get_mut(&iterator).unwrap().queued_sends += 1;
            self.ports.get_mut(&wake).unwrap().enqueue(Message {
                sender_pid: 0,
                credentials: Credentials::default(),
                packet: Packet {
                    bytes,
                    ..Default::default()
                },
                transfers: vec![(
                    TransferSlot::Inline(8),
                    Transfer {
                        id: iterator,
                        kind: 17,
                    },
                )],
                mappings: vec![],
                sequence,
            });
        }
    }
}
