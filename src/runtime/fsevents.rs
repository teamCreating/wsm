//! Darwin /dev/fsevents. The controller creates a separate stream descriptor.
//! Sessiond queues whole records for successful Data volume renames and removals.
use super::*;

const CLONE: u32 = 0x8018_7301;
const DEVICE_FILTER: u32 = 0x800c_7364;
const FIONBIO: u32 = 0x8004_667e;
const NONBLOCK: u32 = 4;

impl DarwinProcess {
    pub(super) fn release_watch(&mut self, entry: &FdEntry) {
        if let FdKind::FsEvents(_, Some(id)) = entry.kind
            && !self
                .fds
                .values()
                .any(|fd| matches!(fd.kind, FdKind::FsEvents(_, Some(w)) if w == id))
        {
            let _ = self.ipc.fs_unwatch(id);
        }
    }

    pub(super) fn fs_ioctl(&mut self, fd: i32, cmd: u32, arg: u64) {
        match self.fs_control(fd, cmd, arg) {
            Ok(()) => self.set_bsd_ok(0),
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn fs_control(&mut self, fd: i32, cmd: u32, arg: u64) -> Result<(), i32> {
        let entry = self.fds.get_mut(&fd).ok_or(EBADF)?;
        let FdKind::FsEvents(st, watch) = &entry.kind else {
            return Err(ENOTTY);
        };
        match (cmd, *watch) {
            (CLONE, None) => {
                if self.credentials.user[1] != 0 {
                    return Err(EPERM);
                }
                let list = self.vm.read_u64(arg).ok_or(EFAULT)?;
                let n = self.vm.read_u32(arg + 8).ok_or(EFAULT)?;
                let depth = self.vm.read_u32(arg + 12).ok_or(EFAULT)?;
                let out = self.vm.read_u64(arg + 16).ok_or(EFAULT)?;
                if !(1..=4096).contains(&n) {
                    return Err(EINVAL);
                }
                let mut actions = vec![0; n as usize];
                if !self.vm.guest_read_bytes(list, &mut actions) {
                    return Err(EFAULT);
                }
                let st = st.clone();
                let id = self.ipc.fs_watch(actions, depth).map_err(|e| e as i32)?;
                let stream = self.alloc_fd(FdEntry {
                    kind: FdKind::FsEvents(st, Some(id)),
                    flags: 2,
                    cloexec: false,
                });
                if !self.vm.write_u32(out, stream as u32) {
                    self.fds.remove(&stream);
                    let _ = self.ipc.fs_unwatch(id);
                    return Err(EFAULT);
                }
                Ok(())
            }
            (DEVICE_FILTER, Some(id)) => {
                let count = self.vm.read_u32(arg).ok_or(EFAULT)?;
                if count > 256 {
                    return Err(EINVAL);
                }
                let ptr = self.vm.read_u64(arg + 4).ok_or(EFAULT)?;
                let mut devs = vec![0; count as usize * 4];
                if !self.vm.guest_read_bytes(ptr, &mut devs) {
                    return Err(EFAULT);
                }
                let devs = devs
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_le_bytes)
                    .collect();
                self.ipc.fs_filter(id, devs).map_err(|e| e as i32)
            }
            (FIONBIO, Some(_)) => {
                let flag = self.vm.read_u32(arg).ok_or(EFAULT)?;
                entry.flags = (entry.flags & !NONBLOCK) | if flag == 0 { 0 } else { NONBLOCK };
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    pub(super) fn read_fs_events(
        &mut self,
        watch: Option<u32>,
        flags: u32,
        addr: u64,
        count: usize,
    ) {
        let Some(id) = watch else {
            return self.set_bsd_err(5);
        }; // EIO
        if count < 2048 {
            return self.set_bsd_err(EINVAL);
        }
        match self.ipc.fs_read(id, count.min(65536) as u32) {
            Err(e) => self.set_bsd_err(e as i32),
            Ok(bytes) if bytes.is_empty() => {
                if flags & NONBLOCK != 0 {
                    self.set_bsd_err(35);
                } else {
                    // Keep the other guest threads, including the Mach server,
                    // runnable while the subscription waits for activity.
                    self.wait_until(crate::ipc::WaitSource::FsEvents(id), None);
                }
            }
            Ok(bytes) if self.vm.guest_write_bytes(addr, &bytes) => {
                self.set_bsd_ok(bytes.len() as u64)
            }
            _ => self.set_bsd_err(EFAULT),
        }
    }

    pub(super) fn notify_fs_change(
        &mut self,
        source: Option<GuestStat>,
        dest: Option<(&str, Option<GuestStat>)>,
    ) {
        let Some(source) = source else { return };
        let kind = if dest.is_some() { 3u32 } else { 1u32 };
        let mut record = Vec::new();
        record.extend_from_slice(&kind.to_le_bytes());
        record.extend_from_slice(&self.ipc.pid().to_le_bytes());
        node(&mut record, &source.canonical_path, Some(&source));
        if let Some((path, replaced)) = dest {
            node(&mut record, path, replaced.as_ref());
        }
        field(&mut record, 5, &self.clock.now_ticks_24mhz().to_le_bytes());
        record.extend_from_slice(&0xb33fu16.to_le_bytes());
        let _ = self.ipc.fs_notify(kind, source.dev, record);
    }
}

fn field(out: &mut Vec<u8>, tag: u16, bytes: &[u8]) {
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn node(out: &mut Vec<u8>, path: &str, stat: Option<&GuestStat>) {
    field(out, 2, format!("{path}\0").as_bytes());
    if let Some(st) = stat {
        field(out, 9, &st.dev.to_le_bytes());
        field(out, 7, &st.ino.to_le_bytes());
        field(out, 10, &u32::from(st.mode).to_le_bytes());
        field(out, 8, &st.uid.to_le_bytes());
        field(out, 11, &0u32.to_le_bytes());
    }
}
