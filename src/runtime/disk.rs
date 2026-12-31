//! Guest block and raw device aliases share the session's memory disk.
use super::*;
use crate::ipc::disk::{CAPACITY, MAX_IO, Operation};
use crate::vfs::{GUEST_DEV_DEVFS, S_IFCHR};

pub(super) fn is_device(path: &str) -> bool {
    matches!(
        path,
        "/dev/disk1s1" | "/dev/rdisk1s1" | "/dev/disk3"
            | "/dev/rdisk3"
            | "/dev/disk4"
            | "/dev/rdisk4"
            | "/dev/disk4s1"
            | "/dev/rdisk4s1"
    )
}

impl DarwinProcess {
    pub(super) fn ram_mount_call(
        &mut self,
        num: u32,
        arg: u64,
        dir: u64,
        flags: u64,
        data: u64,
    ) -> Result<(), i32> {
        if self.credentials.user[1] != 0 {
            return Err(EPERM);
        }
        let path = self
            .vm
            .read_cstring(if num == 159 { arg } else { dir }, 1024)
            .ok_or(EFAULT)?;
        let path = self.vfs.resolve_path(&self.cwd, &path, true)?;
        if !crate::vfs::ram_mount_path(&path) {
            return Err(ENOTSUP);
        }
        if num == 159 {
            return self.vfs.unmount_ram(&path);
        }
        let fs = self.vm.read_cstring(arg, 16).ok_or(EFAULT)?;
        let source = self.vm.read_u64(data).ok_or(EFAULT)?;
        let source = self.vm.read_cstring(source, 1024).ok_or(EFAULT)?;
        // Only the synthesized, writable APFS slice of this boot's disk.
        if fs != "apfs" || source != "/dev/disk4s1" || flags & !0x0830_0038 != 0 {
            return Err(ENOTSUP);
        }
        let volume = self.ipc.disk_container().and_then(|c| c.volume).ok_or(6)?;
        let info = self.ipc.apfs_space().ok_or(6)?;
        self.vfs.mount_ram(&crate::vfs::RamMount {
            path,
            name: volume.name,
            uuid: volume.uuid,
            flags: flags as u32,
            used: info.used,
        })
    }

    pub(super) fn is_disk(&self, fd: i32) -> bool {
        matches!(self.fds.get(&fd).map(|e| &e.kind), Some(FdKind::Disk(..)))
    }

    pub(super) fn path_metadata(
        &mut self,
        base: &str,
        path: &str,
        follow: bool,
    ) -> Result<GuestStat, i32> {
        let path = self.vfs.resolve_path(base, path, follow)?;
        if is_device(&path) {
            self.disk_stat(&path)
        } else {
            self.vfs.stat_canonical_metadata(&path)
        }
    }

    pub(super) fn disk_stat(&mut self, path: &str) -> Result<GuestStat, i32> {
        if self.trace_syscalls {
            eprintln!("[wsm] disk stat pid={} path={path}", self.ipc.pid());
        }
        let stage = if path.ends_with("disk1s1") {
            0
        } else if path.ends_with("4s1") {
            6
        } else if path.ends_with('4') {
            4
        } else {
            2
        };
        if !is_device(path) || self.ipc.disk_stage() < stage {
            return Err(ENOENT);
        }
        let (dev, ino) = self.vfs.intern_ino(GUEST_DEV_DEVFS, path);
        let kind = if path.starts_with("/dev/disk") {
            0o060000
        } else {
            S_IFCHR
        };
        Ok(GuestStat {
            canonical_path: path.into(),
            host_path: None,
            dev,
            ino,
            mode: kind | 0o600,
            uid: 0,
            gid: 5,
            size: 0,
            birth_time: None,
            bsd_flags: 0,
            symlink_target: None,
        })
    }

    pub(super) fn disk_transfer(
        &mut self,
        fd: i32,
        addr: u64,
        count: usize,
        offset: Option<u64>,
        write: bool,
    ) {
        let Some(FdEntry {
            kind: FdKind::Disk(stat, cursor),
            flags,
            ..
        }) = self.fds.get_mut(&fd)
        else {
            return self.set_bsd_err(EBADF);
        };
        if *flags & 3 == if write { 0 } else { 1 } {
            return self.set_bsd_err(EBADF);
        }
        // A synthesized APFS volume has no linear block range in its store.
        if stat.canonical_path.ends_with("4s1") || stat.canonical_path.ends_with("disk1s1") {
            return self.set_bsd_err(ENOTSUP);
        }
        let start = offset.unwrap_or(*cursor);
        if start > u64::from(CAPACITY) {
            return self.set_bsd_err(EINVAL);
        }
        // MAX_IO limits one IPC message. StorageKit also uses larger writes
        // and treats a short pwrite as a formatting failure.
        let len = count.min(CAPACITY as usize - start as usize);
        if write && len == 0 && count > 0 {
            return self.set_bsd_err(28);
        }
        if self.trace_syscalls {
            eprintln!(
                "[wsm] disk transfer pid={} start={start} len={len} write={write}",
                self.ipc.pid()
            );
        }
        let mut done = 0;
        while done < len {
            let n = (len - done).min(MAX_IO);
            let pos = start as u32 + done as u32;
            let result = (|| {
                let ptr = addr.checked_add(done as u64).ok_or(EFAULT)?;
                if write {
                    let mut buf = vec![0; n];
                    if !self.vm.guest_read_bytes(ptr, &mut buf) {
                        return Err(EFAULT);
                    }
                    self.ipc.disk_io(Operation::Write(pos, buf))?;
                } else {
                    let data = self.ipc.disk_io(Operation::Read(pos, n as u32))?;
                    if data.len() != n || !self.vm.guest_write_bytes(ptr, &data) {
                        return Err(EFAULT);
                    }
                }
                Ok(())
            })();
            if let Err(e) = result {
                if done == 0 {
                    return self.set_bsd_err(e);
                }
                break;
            }
            done += n;
        }
        if offset.is_none() {
            *cursor += done as u64;
        }
        self.set_bsd_ok(done as u64);
    }

    fn disk_unmap(&mut self, fd: i32, arg: u64) -> Result<(), i32> {
        if self.fds[&fd].flags & 3 == 0 {
            return Err(EBADF);
        }
        let base = self.vm.read_u64(arg).ok_or(EFAULT)?;
        let count = self
            .vm
            .read_u32(arg.checked_add(8).ok_or(EFAULT)?)
            .ok_or(EFAULT)?;
        let options = self
            .vm
            .read_u32(arg.checked_add(12).ok_or(EFAULT)?)
            .ok_or(EFAULT)?;
        if count > 1024 || options != 0 {
            return Err(EINVAL);
        }
        let mut extents = Vec::with_capacity(count as usize);
        for i in 0..count {
            let ptr = base.checked_add(u64::from(i) * 16).ok_or(EFAULT)?;
            extents.push((
                self.vm.read_u64(ptr).ok_or(EFAULT)?,
                self.vm
                    .read_u64(ptr.checked_add(8).ok_or(EFAULT)?)
                    .ok_or(EFAULT)?,
            ));
        }
        self.ipc.disk_io(Operation::Unmap(extents)).map(drop)
    }

    pub(super) fn disk_ioctl(&mut self, fd: i32, cmd: u32, arg: u64) {
        if self.trace_syscalls {
            eprintln!("[wsm] disk ioctl pid={} cmd={cmd:x}", self.ipc.pid());
        }
        let block_size = match &self.fds[&fd].kind {
            FdKind::Disk(stat, _) if stat.canonical_path.ends_with("disk1s1") => {
                let ok=match cmd {
                    0x40046418 | 0x4004644d => self.vm.write_u32(arg,4096),
                    0x40086419 => self.vm.write_u64(arg,GUEST_PAGE_SIZE*1_000_000/4096),
                    _=>return self.set_bsd_err(ENOTTY),
                };
                return if ok {self.set_bsd_ok(0)} else {self.set_bsd_err(EFAULT)};
            }
            FdKind::Disk(stat, _) if stat.canonical_path.ends_with("4s1") => {
                if matches!(cmd, 0x4004644c | 0x8010641f) {
                    return self.set_bsd_err(ENOTTY);
                }
                4096
            }
            FdKind::Disk(stat, _) if stat.canonical_path.ends_with('4') => 4096,
            _ => 512,
        };
        // Darwin sys/disk.h. The memory disk has no volatile write cache.
        let written = match cmd {
            0x40046418 | 0x4004644d => self.vm.write_u32(arg, block_size),
            0x40086419 => self.vm.write_u64(arg, u64::from(CAPACITY / block_size)),
            0x40046417 | 0x4004641d => self.vm.write_u32(arg, 1),
            0x40086440 | 0x40086441 => self
                .vm
                .write_u64(arg, (MAX_IO / block_size as usize) as u64),
            0x40086446 | 0x40086447 => self.vm.write_u64(arg, MAX_IO as u64),
            0x4004644c => self.vm.write_u32(arg, 0x10), // DK_FEATURE_UNMAP
            0x8010641f => {
                return match self.disk_unmap(fd, arg) {
                    Ok(()) => self.set_bsd_ok(0),
                    Err(e) => self.set_bsd_err(e),
                };
            }
            0x20006416 | 0x80186416 => return self.set_bsd_ok(0),
            _ => return self.set_bsd_err(ENOTTY),
        };
        if written {
            self.set_bsd_ok(0)
        } else {
            self.set_bsd_err(EFAULT)
        }
    }
}
