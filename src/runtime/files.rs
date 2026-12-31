//! Darwin open files, descriptor inheritance and writable Data operations.
use super::*;
use crate::vfs::{GUEST_DEV_DATA, GUEST_DEV_DEVFS, GUEST_DEV_PREBOOT, GUEST_DEV_ROOTFS, S_IFLNK};
use crate::vfs::{GUEST_DEV_RAM, RamMount, session_etc_path};
use crate::vfs::{UF_DATAVAULT, vault_root};
use serde::{Deserialize, Serialize};
use std::fs;
use std::time::SystemTime;

mod attrs;

const O_ACCMODE: u32 = 3;
const O_NOFOLLOW: u32 = 0x100;
const O_CREAT: u32 = 0x200;
const O_TRUNC: u32 = 0x400;
const O_EXCL: u32 = 0x800;
const O_DIRECTORY: u32 = 0x0010_0000;
const O_CLOEXEC: u32 = 0x0100_0000;
const ELOOP: i32 = 62;
const RENAME_NOFOLLOW_ANY: u32 = 0x10;

// The caller has already resolved this host path through Data (including
// any vault policy). Never write through the guest path or change host ACLs.
fn write_mode(host: &std::path::Path, mode: u32) -> Result<(), i32> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(GuestVfs::mode_stream(host))
        .and_then(|mut file| file.write_all(&((mode & 0o777) as u16).to_le_bytes()))
        .map_err(errno)
}

fn create_guest_link(
    vfs: &mut GuestVfs,
    path: &str,
    host: &std::path::Path,
    target: &str,
) -> Result<(), i32> {
    if target.is_empty() {
        return Err(ENOENT);
    }
    if target.len() >= 1024 {
        return Err(63); // ENAMETOOLONG
    }
    if vfs.stat_canonical(path).is_ok() {
        return Err(EEXIST);
    }
    let _file = File::create_new(host).map_err(errno)?;
    if let Err(err) = fs::write(GuestVfs::link_stream(host), target) {
        let _ = fs::remove_file(host);
        return Err(errno(err));
    }
    Ok(())
}

/// Resolve a transferred open file after a rename in another worker.
/// Keep the host name private and only accept guest-visible Data paths.
fn current_data_path(vfs: &GuestVfs, file: &File) -> Option<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;

    let mut name = vec![0u16; 512];
    loop {
        // SAFETY: file stays open and the buffer covers all advertised WCHARs.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                name.as_mut_ptr(),
                name.len() as u32,
                0,
            )
        } as usize;
        if len == 0 || len > 32768 {
            return None;
        }
        if len >= name.len() {
            name.resize(len + 1, 0);
            continue;
        }
        let host = std::path::PathBuf::from(String::from_utf16(&name[..len]).ok()?);
        let root = fs::canonicalize(&vfs.data_dir).ok()?;
        let rel = host.strip_prefix(root).ok()?.to_str()?;
        let guest = format!("/{}", rel.replace('\\', "/"));
        vfs.data_overlay_host_path(&guest)?;
        return Some(guest);
    }
}

pub(super) fn errno(e: io::Error) -> i32 {
    match e.kind() {
        io::ErrorKind::NotFound => ENOENT,
        io::ErrorKind::PermissionDenied => EACCES,
        io::ErrorKind::AlreadyExists => EEXIST,
        io::ErrorKind::NotADirectory => ENOTDIR,
        io::ErrorKind::IsADirectory => EISDIR,
        io::ErrorKind::DirectoryNotEmpty => 66,
        io::ErrorKind::InvalidInput => EINVAL,
        _ => 5, // EIO
    }
}

/// A worker may only import guest paths. Never serialize a host path or
/// replay open-time side effects such as O_TRUNC during descriptor transfer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FdSnapshot {
    path: String,
    flags: u32,
    offset: u64,
}

impl FdEntry {
    pub(super) fn protects_storage(&self) -> bool {
        match &self.kind {
            FdKind::File {
                guest_path, stat, ..
            } => {
                vault_root(guest_path).is_some()
                    || (stat.dev == GUEST_DEV_DATA && session_etc_path(guest_path))
            }
            FdKind::Dir {
                guest_path,
                entries,
                ..
            } => {
                vault_root(guest_path).is_some()
                    || entries.iter().any(|e| {
                        e.name.ends_with(".dv")
                            && vault_root(&format!("{guest_path}/{}", e.name)).is_some()
                    })
            }
            _ => false,
        }
    }

    pub(super) fn current_path(&self, vfs: &GuestVfs) -> Option<String> {
        match &self.kind {
            FdKind::Console(st) | FdKind::Disk(st, _) => Some(st.canonical_path.clone()),
            FdKind::File {
                guest_path,
                file,
                stat,
                ..
            } if matches!(stat.dev, GUEST_DEV_DATA | GUEST_DEV_RAM) => {
                current_data_path(vfs, file).or_else(|| Some(guest_path.clone()))
            }
            FdKind::File { guest_path, .. } | FdKind::Dir { guest_path, .. } => {
                Some(guest_path.clone())
            }
            _ => None,
        }
    }

    pub(super) fn duplicate(&self) -> Result<Self, i32> {
        let kind = match &self.kind {
            FdKind::Stdin => FdKind::Stdin,
            FdKind::Stdout => FdKind::Stdout,
            FdKind::Stderr => FdKind::Stderr,
            FdKind::Console(st) => FdKind::Console(st.clone()),
            FdKind::DevNull => FdKind::DevNull,
            FdKind::DevZero => FdKind::DevZero,
            FdKind::DevRandom => FdKind::DevRandom,
            FdKind::Disk(st, pos) => FdKind::Disk(st.clone(), *pos),
            FdKind::Pipe(file) => FdKind::Pipe(file.try_clone().map_err(errno)?),
            FdKind::FsEvents(st, watch) => FdKind::FsEvents(st.clone(), *watch),
            FdKind::Kqueue(q) => FdKind::Kqueue(q.clone()),
            FdKind::KernelEvent(socket) => FdKind::KernelEvent(socket.clone()),
            FdKind::Necp(fd) => FdKind::Necp(fd.clone()),
            FdKind::Socket(socket) => FdKind::Socket(socket.clone()),
            FdKind::Shm { file, stat } => FdKind::Shm {
                file: file.try_clone().map_err(errno)?,
                stat: stat.clone(),
            },
            FdKind::File {
                file,
                guest_path,
                stat,
                read_view,
            } => FdKind::File {
                file: file.try_clone().map_err(errno)?,
                guest_path: guest_path.clone(),
                stat: stat.clone(),
                read_view: read_view.clone(),
            },
            FdKind::Dir {
                guest_path,
                stat,
                entries,
                offset,
            } => FdKind::Dir {
                guest_path: guest_path.clone(),
                stat: stat.clone(),
                entries: entries.clone(),
                offset: *offset,
            },
        };
        Ok(Self {
            kind,
            flags: self.flags,
            cloexec: false,
        })
    }

    pub(super) fn snapshot(&self) -> Result<FdSnapshot, i32> {
        if self.protects_storage() {
            return Err(EACCES);
        }
        let (path, offset) = match &self.kind {
            FdKind::Stdin => ("stdin", 0),
            FdKind::Stdout => ("stdout", 0),
            FdKind::Stderr => ("stderr", 0),
            FdKind::Console(st) => (st.canonical_path.as_str(), 0),
            FdKind::Disk(st, pos) => (st.canonical_path.as_str(), *pos),
            FdKind::Pipe(_) => ("pipe", 0),
            FdKind::DevNull => ("/dev/null", 0),
            FdKind::DevZero => ("/dev/zero", 0),
            FdKind::DevRandom => ("/dev/random", 0),
            FdKind::FsEvents(_, None) => ("/dev/fsevents", 0),
            FdKind::FsEvents(_, Some(_)) => return Err(ENOTSUP),
            FdKind::File {
                guest_path, file, ..
            } => (
                guest_path.as_str(),
                (&*file).stream_position().map_err(errno)?,
            ),
            FdKind::Dir {
                guest_path, offset, ..
            } => (guest_path.as_str(), *offset as u64),
            FdKind::Kqueue(_) | FdKind::Shm { .. } | FdKind::KernelEvent(_) | FdKind::Socket(_) | FdKind::Necp(_) => return Err(ENOTSUP),
        };
        Ok(FdSnapshot {
            path: path.into(),
            flags: self.flags,
            offset,
        })
    }

    pub(super) fn stat(&self) -> Result<GuestStat, i32> {
        match &self.kind {
            FdKind::File { file, stat, .. } | FdKind::Shm { file, stat } => {
                let mut st = stat.clone();
                let metadata = file.metadata().map_err(errno)?;
                st.size = metadata.len();
                if matches!(st.dev, GUEST_DEV_DATA | GUEST_DEV_RAM) {
                    st.birth_time = metadata.created().ok();
                }
                Ok(st)
            }
            FdKind::Dir { stat, .. }
            | FdKind::Console(stat)
            | FdKind::Disk(stat, _)
            | FdKind::FsEvents(stat, _) => Ok(stat.clone()),
            _ => Err(EBADF),
        }
    }
}

impl DarwinProcess {
    pub(super) fn change_file_metadata(&mut self, num: u32, args: [u64; 5]) -> Result<(), i32> {
        let [a0, a1, a2, a3, a4] = args;
        if num == 123 {
            let st = self.fds.get(&(a0 as i32)).ok_or(EBADF)?.stat()?;
            return self.set_data_owner(&st, a1 as u32, a2 as u32);
        }
        let (fd, ptr, value, group, flags) = match num {
            15 | 16 => (DARWIN_AT_FDCWD, a0, a1, a2, 0),
            467 => (a0 as i32, a1, a2, 0, a3 as u32),
            468 => (a0 as i32, a1, a2, a3, a4 as u32),
            _ => return Err(EINVAL),
        };
        const AT_SYMLINK_NOFOLLOW: u32 = 0x20;
        if flags & !AT_SYMLINK_NOFOLLOW != 0 {
            return Err(EINVAL);
        }
        let (base, path) = self.at_path(fd, ptr)?;
        let st = self.vfs.stat(&base, &path, flags == 0)?;
        if matches!(num, 15 | 467) {
            self.set_data_mode(&st, value as u32)
        } else {
            self.set_data_owner(&st, value as u32, group as u32)
        }
    }

    fn set_data_owner(&mut self, st: &GuestStat, uid: u32, gid: u32) -> Result<(), i32> {
        if !matches!(st.dev, GUEST_DEV_DATA | GUEST_DEV_RAM) {
            return Err(EROFS);
        }
        let caller = self.credentials.user[1];
        let uid = if uid == u32::MAX { st.uid } else { uid };
        let gid = if gid == u32::MAX { st.gid } else { gid };
        if (caller == 0 || caller == st.uid) && (uid, gid) == (st.uid, st.gid) {
            return Ok(());
        }
        // Only guest root may hand a staged container to an installed
        // account. Never grant ownership of arbitrary Data or vault files.
        if caller != 0 {
            return Err(EPERM);
        }
        let path = &st.canonical_path;
        let host = st.host_path.as_deref().ok_or(EPERM)?;
        let stream = GuestVfs::container_owner_stream(path, host).ok_or(EPERM)?;
        if !self.vfs.installed_user(uid).is_some_and(|u| u.gid == gid) {
            return Err(EPERM);
        }
        let current = self.vfs.stat_canonical(path)?;
        if current.dev != st.dev || current.ino != st.ino || current.host_path != st.host_path {
            return Err(ENOENT);
        }
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&uid.to_le_bytes());
        bytes[4..].copy_from_slice(&gid.to_le_bytes());
        fs::write(stream, bytes).map_err(errno)?;
        for entry in self.fds.values_mut() {
            if let FdKind::File { stat, .. } | FdKind::Dir { stat, .. } = &mut entry.kind
                && stat.dev == st.dev
                && stat.ino == st.ino
            {
                stat.uid = uid;
                stat.gid = gid;
            }
        }
        Ok(())
    }

    pub(super) fn set_data_mode(&mut self, st: &GuestStat, mode: u32) -> Result<(), i32> {
        self.set_data_attributes(st, Some(mode), None)
    }

    fn set_data_attributes(
        &mut self,
        st: &GuestStat,
        mode: Option<u32>,
        birth_time: Option<SystemTime>,
    ) -> Result<(), i32> {
        use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };

        if !matches!(st.dev, GUEST_DEV_DATA | GUEST_DEV_RAM) {
            return Err(EROFS);
        }
        let path = &st.canonical_path;
        let host = self.vfs.data_overlay_host_path(path).ok_or(EACCES)?;
        // A stale descriptor must not chmod a replacement at the same name.
        if self.vfs.path_for_dev_ino(st.dev, st.ino) != Some(path.as_str()) {
            return Err(ENOENT);
        }
        let current = self.vfs.stat_canonical(path)?;
        if current.dev != st.dev || current.ino != st.ino {
            return Err(ENOENT);
        }
        let uid = self.credentials.user[1];
        if uid != 0 && uid != current.uid {
            return Err(EPERM);
        }
        let metadata_handle = if let Some(created) = birth_time {
            let file = OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&host)
                .map_err(errno)?;
            file.set_times(fs::FileTimes::new().set_created(created))
                .map_err(errno)?;
            Some(file)
        } else {
            None
        };
        if let Some(mode) = mode
            && let Err(error) = write_mode(&host, mode)
        {
            if let (Some(file), Some(original)) = (metadata_handle, current.birth_time) {
                let _ = file.set_times(fs::FileTimes::new().set_created(original));
            }
            return Err(error);
        }
        for entry in self.fds.values_mut() {
            if let FdKind::File { stat, .. } | FdKind::Dir { stat, .. } = &mut entry.kind
                && stat.dev == st.dev
                && stat.ino == st.ino
            {
                if let Some(mode) = mode {
                    stat.mode = (stat.mode & S_IFMT) | (mode as u16 & 0o777);
                }
                if birth_time.is_some() {
                    stat.birth_time = birth_time;
                }
            }
        }
        Ok(())
    }

    pub(super) fn sys_fchmod(&mut self, fd: i32, mode: u32) {
        let result = (|| {
            let entry = self.fds.get(&fd).ok_or(EBADF)?;
            let mut st = entry.stat()?;
            if let FdKind::File {
                file, guest_path, ..
            } = &entry.kind
                && st.dev == GUEST_DEV_DATA
                && !session_etc_path(guest_path)
                && vault_root(guest_path).is_none()
            {
                // Another worker may have renamed the open file.
                let path = current_data_path(&self.vfs, file).ok_or(ENOENT)?;
                if path != *guest_path {
                    st = self.vfs.stat_canonical(&path)?;
                }
            }
            self.set_data_mode(&st, mode)
        })();
        match result {
            Ok(()) => self.set_bsd_ok(0),
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn vault_directory(&self, fd: i32) -> Result<&str, i32> {
        match &self.fds.get(&fd).ok_or(EBADF)?.kind {
            FdKind::Dir {
                guest_path, stat, ..
            } if matches!(stat.dev, GUEST_DEV_DATA | GUEST_DEV_RAM) => Ok(guest_path),
            _ => Err(EPERM),
        }
    }

    pub(super) fn sys_storage_class(&mut self, args: u64) {
        let result = (|| {
            let fd = self.vm.read_u32(args).ok_or(EFAULT)? as i32;
            let ptr = self
                .vm
                .read_u64(args.checked_add(8).ok_or(EFAULT)?)
                .ok_or(EFAULT)?;
            let class = self.vm.read_cstring(ptr, 256).ok_or(EFAULT)?;
            self.vfs
                .set_storage_class(self.vault_directory(fd)?, &class)
        })();
        match result {
            Ok(()) => self.set_bsd_ok(0),
            Err(e) => self.set_bsd_err(e),
        }
    }

    pub(super) fn sys_vault_flags(&mut self, fd: i32, flags: u32) {
        if flags != UF_DATAVAULT {
            return self.set_bsd_err(ENOTSUP);
        }
        let path = match self.vault_directory(fd) {
            Ok(path) => path.to_owned(),
            Err(e) => return self.set_bsd_err(e),
        };
        if let Err(e) = self.vfs.enable_vault(&path) {
            return self.set_bsd_err(e);
        }
        for entry in self.fds.values_mut() {
            if let FdKind::Dir {
                guest_path, stat, ..
            } = &mut entry.kind
                && guest_path == &path
            {
                stat.bsd_flags |= UF_DATAVAULT;
            }
        }
        self.set_bsd_ok(0);
    }

    pub(super) fn sys_accessat(&mut self, fd: i32, ptr: u64, mode: u32, flags: u32) {
        if mode & !7 != 0 || flags & !0x30 != 0 {
            return self.set_bsd_err(EINVAL);
        }
        let stat = self
            .at_path(fd, ptr)
            .and_then(|(base, path)| self.path_metadata(&base, &path, flags & 0x20 == 0));
        match stat {
            Err(e) => self.set_bsd_err(e),
            Ok(st) if mode & 2 != 0 && volume_flags(st.dev) & 1 != 0 => self.set_bsd_err(EROFS),
            Ok(st) if mode & 1 != 0 && st.mode & 0o111 == 0 => self.set_bsd_err(EACCES),
            Ok(_) => self.set_bsd_ok(0),
        }
    }

    pub(super) fn sys_listxattr(&mut self, by_fd: bool, arg: u64, options: u32) {
        const XATTR_NOFOLLOW: u32 = 1;
        const XATTR_SHOWCOMPRESSION: u32 = 0x20;
        let allowed = XATTR_SHOWCOMPRESSION | if by_fd { 0 } else { XATTR_NOFOLLOW };
        if options & !allowed != 0 {
            return self.set_bsd_err(EINVAL);
        }
        let result = if by_fd {
            match self.fds.get(&(arg as i32)).map(|entry| &entry.kind) {
                Some(FdKind::File { .. } | FdKind::Dir { .. }) => Ok(()),
                Some(_) => Err(EPERM),
                None => Err(EBADF),
            }
        } else {
            self.at_path(DARWIN_AT_FDCWD, arg).and_then(|(base, path)| {
                let st = self.vfs.stat_metadata(&base, &path, options & XATTR_NOFOLLOW == 0)?;
                match st.mode & S_IFMT {
                    crate::vfs::S_IFREG | S_IFDIR | S_IFLNK => Ok(()),
                    _ => Err(EPERM),
                }
            })
        };
        match result {
            // The mounted volumes expose no guest xattrs. Internal NTFS
            // metadata streams are used by the VFS and stay private.
            Ok(()) => self.set_bsd_ok(0),
            Err(e) => self.set_bsd_err(e),
        }
    }

    pub(super) fn sys_access_extended(&mut self, entries: u64, size: usize, results: u64) {
        match self.access_extended(entries, size, results) {
            Ok(()) => self.set_bsd_ok(0),
            Err(e) => self.set_bsd_err(e),
        }
    }

    fn access_extended(&mut self, entries: u64, size: usize, results: u64) -> Result<(), i32> {
        const DESCRIPTOR: usize = 16;
        if size > 16 * 1024 {
            return Err(ENOMEM);
        }
        if size < DESCRIPTOR + 2 {
            return Err(EINVAL);
        }
        let mut table = vec![0; size];
        if !self.vm.guest_read_bytes(entries, &mut table) {
            return Err(EFAULT);
        }
        table[size - 1] = 0;
        let word = |offset| u32::from_le_bytes(table[offset..offset + 4].try_into().unwrap());
        let mut count = (size - 2) / DESCRIPTOR;
        let mut index = 0;
        // The earliest string offset ends the descriptor array. Offset zero
        // reuses the previous path and is invalid for the first request.
        while index < count {
            let offset = word(index * DESCRIPTOR) as usize;
            if offset == 0 {
                if index == 0 {
                    return Err(EINVAL);
                }
            } else {
                let limit = offset / DESCRIPTOR;
                if offset >= size || limit <= index {
                    return Err(EINVAL);
                }
                count = count.min(limit);
            }
            index += 1;
        }
        if count > 100 {
            return Err(ENOMEM);
        }
        let mut node = Err(ENOENT);
        let mut output = Vec::with_capacity(count * 4);
        for i in 0..count {
            let offset = word(i * DESCRIPTOR) as usize;
            if offset != 0 {
                let end = table[offset..].iter().position(|&b| b == 0).unwrap();
                let path = std::str::from_utf8(&table[offset..offset + end]).map_err(|_| EINVAL)?;
                node = if path.is_empty() {
                    Err(ENOENT)
                } else {
                    self.vfs.stat_metadata(&self.cwd, path, true)
                };
            }
            let flags = word(i * DESCRIPTOR + 4);
            let check = match &node {
                Ok(st) => self.check_extended_access(st, flags),
                Err(e @ (ENOENT | EACCES | EPERM | ENOTDIR)) => Err(*e),
                Err(e) => return Err(*e),
            };
            output.extend_from_slice(&check.err().unwrap_or(0).to_le_bytes());
        }
        self.vm
            .guest_write_bytes(results, &output)
            .then_some(())
            .ok_or(EFAULT)
    }

    fn check_extended_access(&mut self, st: &GuestStat, flags: u32) -> Result<(), i32> {
        const EXTENDED: u32 = 0x3f_fe00;
        const DELETE: u32 = 1 << 12;
        const WRITE_PERMISSIONS: u32 = 1 << 20;
        const CHANGE_OWNER: u32 = 1 << 21;
        let uid = self.credentials.user[0];
        let perms = |node: &GuestStat, mode: u32| {
            let shift = if uid == node.uid {
                6
            } else if self.credentials.group[0] == node.gid
                || self.supplementary_groups.contains(&node.gid)
            {
                3
            } else {
                0
            };
            if uid == 0 {
                mode & 1 == 0 || node.mode & S_IFMT == S_IFDIR || node.mode & 0o111 != 0
            } else {
                (u32::from(node.mode) >> shift) & mode == mode
            }
        };
        if flags & !(EXTENDED | 7) != 0 {
            return Err(EINVAL);
        }
        let mode = if flags & EXTENDED == 0 {
            flags & 7
        } else {
            const READ_DATA: u32 = 1 << 9;
            const EXECUTE: u32 = 1 << 11;
            const WRITE: u32 = (1 << 10) | (1 << 13) | (1 << 14) | (1 << 16) | (1 << 18);
            (u32::from(flags & READ_DATA != 0) << 2)
                | (u32::from(flags & WRITE != 0) << 1)
                | u32::from(flags & EXECUTE != 0)
        };
        let changes = mode & 2 != 0 || flags & (DELETE | WRITE_PERMISSIONS | CHANGE_OWNER) != 0;
        if changes && volume_flags(st.dev) & 1 != 0 {
            return Err(EROFS);
        }
        if changes && st.bsd_flags & 0x0002_0002 != 0 {
            return Err(EPERM);
        }
        if (flags & CHANGE_OWNER != 0 && uid != 0)
            || (flags & WRITE_PERMISSIONS != 0 && uid != 0 && uid != st.uid)
        {
            return Err(EPERM);
        }
        if !perms(st, mode) {
            return Err(EACCES);
        }
        if flags & DELETE != 0 {
            let path = &st.canonical_path;
            if vault_root(path) == Some(path) || crate::vfs::vault_ancestor(path) {
                return Err(EPERM);
            }
            let (parent, _) = path.rsplit_once('/').ok_or(ENOENT)?;
            let parent = if parent.is_empty() { "/" } else { parent };
            let parent = self.vfs.stat_canonical_metadata(parent)?;
            if !perms(&parent, 3) {
                return Err(EACCES);
            }
            if uid != 0 && parent.mode & 0o1000 != 0 && uid != parent.uid && uid != st.uid {
                return Err(EPERM);
            }
        }
        Ok(())
    }

    // sandbox_check returns its decision through a separate result pointer.
    // File write checks on read-only System must agree with open and access.
    // A NULL operation queries whether the target process is sandboxed at all.
    pub(super) fn sandbox_check(&mut self, args: u64) {
        if args.checked_add(40).is_none() {
            return self.set_bsd_err(EFAULT);
        }
        let Some(op_ptr) = self.vm.read_u64(args + 16) else {
            return self.set_bsd_err(EFAULT);
        };
        if op_ptr == 0 {
            let Some(out) = self.vm.read_u64(args) else {
                return self.set_bsd_err(EFAULT);
            };
            if out != 0 && !self.vm.write_u64(out, u64::from(self.sandboxed)) {
                return self.set_bsd_err(EFAULT);
            }
            return self.set_bsd_ok(0);
        }
        let op = self.vm.read_cstring(op_ptr, 128);
        if op.as_deref() == Some("file-write-data") {
            let denied = match self.vm.read_u64(args + 24) {
                Some(1) => {
                    let path = self
                        .vm
                        .read_u64(args + 32)
                        .and_then(|ptr| self.vm.read_cstring(ptr, 4096));
                    let Some(path) = path else {
                        return self.set_bsd_err(EFAULT);
                    };
                    match self.vfs.stat(&self.cwd, &path, true) {
                        Ok(st) => volume_flags(st.dev) & 1 != 0,
                        Err(e) => return self.set_bsd_err(e),
                    }
                }
                Some(0xf0) => {
                    let fd = self.vm.read_u32(args + 32).unwrap_or(u32::MAX) as i32;
                    match self.fds.get(&fd).map(|e| &e.kind) {
                        Some(FdKind::File { stat, .. } | FdKind::Dir { stat, .. }) => {
                            volume_flags(stat.dev) & 1 != 0
                        }
                        None => return self.set_bsd_err(EBADF),
                        _ => false,
                    }
                }
                _ => return self.set_bsd_ok(0),
            };
            let out = self.vm.read_u64(args).unwrap_or(0);
            if !self.vm.write_u64(out, denied as u64) {
                return self.set_bsd_err(EFAULT);
            }
        }
        self.set_bsd_ok(0);
    }

    pub(super) fn sys_statfs64(&mut self, by_fd: bool, arg: u64, out: u64) {
        let dev = if by_fd {
            match self.fds.get(&(arg as i32)).map(|entry| &entry.kind) {
                Some(FdKind::File { stat, .. } | FdKind::Dir { stat, .. }) => stat.dev,
                Some(
                    FdKind::DevNull
                    | FdKind::DevZero
                    | FdKind::DevRandom
                    | FdKind::Disk(..)
                    | FdKind::Console(_)
                    | FdKind::FsEvents(..),
                ) => GUEST_DEV_DEVFS,
                _ => return self.set_bsd_err(EBADF),
            }
        } else {
            let Some(path) = self.vm.read_cstring(arg, 4096) else {
                return self.set_bsd_err(EFAULT);
            };
            match self.path_metadata(&self.cwd.clone(), &path, true) {
                Ok(st) => st.dev,
                Err(e) => return self.set_bsd_err(e),
            }
        };
        let mount = if dev == GUEST_DEV_RAM {
            self.vfs.ram_mount()
        } else {
            None
        };
        if self
            .vm
            .guest_write_bytes(out, &Self::statfs64(dev, mount.as_ref()))
        {
            self.set_bsd_ok(0);
        } else {
            self.set_bsd_err(EFAULT);
        }
    }

    pub(super) fn sys_getfsstat64(&mut self, out: u64, size: i32, flags: u32) {
        // MNT_WAIT, MNT_NOWAIT and MNT_DWAIT all see the same mount snapshot.
        if size < 0 || !matches!(flags, 0 | 1 | 2 | 4) {
            return self.set_bsd_err(EINVAL);
        }
        let mut mounts = vec![GUEST_DEV_ROOTFS, GUEST_DEV_DEVFS, GUEST_DEV_DATA];
        if self.vfs.stat_canonical("/System/Volumes/Preboot").is_ok() {
            mounts.push(GUEST_DEV_PREBOOT);
        }
        let ram = self.vfs.ram_mount();
        if ram.is_some() {
            mounts.push(GUEST_DEV_RAM);
        }
        if out != 0 {
            mounts.truncate(size as usize / 2168);
            let records = mounts
                .iter()
                .flat_map(|&dev| Self::statfs64(dev, ram.as_ref()))
                .collect::<Vec<_>>();
            if !records.is_empty() && !self.vm.guest_write_bytes(out, &records) {
                return self.set_bsd_err(EFAULT);
            }
        }
        self.set_bsd_ok(mounts.len() as u64);
    }

    fn statfs64(dev: u32, ram: Option<&RamMount>) -> [u8; 2168] {
        let (fs, mount, source) = volume_names(dev, ram);
        // Darwin struct statfs64. Capacity is synthetic. The physical f_fsid
        // can be used with fsgetpath alongside the merged root's logical ID.
        let mut buf = [0u8; 2168];
        buf[0..4].copy_from_slice(&(GUEST_PAGE_SIZE as u32).to_le_bytes());
        buf[4..8].copy_from_slice(&(GUEST_PAGE_SIZE as u32).to_le_bytes());
        buf[8..16].copy_from_slice(&1_000_000u64.to_le_bytes());
        buf[16..24].copy_from_slice(&500_000u64.to_le_bytes());
        buf[24..32].copy_from_slice(&500_000u64.to_le_bytes());
        buf[48..52].copy_from_slice(&dev.to_le_bytes());
        buf[60..64].copy_from_slice(&volume_type(dev).to_le_bytes());
        // MNT_LOCAL on all volumes, MNT_ROOTFS only on System.
        let flags = volume_flags(dev);
        buf[64..68].copy_from_slice(&flags.to_le_bytes());
        if dev == GUEST_DEV_RAM
            && let Some(m) = ram
        {
            let capacity = u64::from(crate::ipc::disk::CAPACITY);
            let free = (capacity - m.used) / 4096;
            buf[0..4].copy_from_slice(&4096u32.to_le_bytes());
            buf[8..16].copy_from_slice(&(capacity / 4096).to_le_bytes());
            buf[16..24].copy_from_slice(&free.to_le_bytes());
            buf[24..32].copy_from_slice(&free.to_le_bytes());
            buf[64..68].copy_from_slice(&(flags | m.flags).to_le_bytes());
        }
        for (start, text) in [(72, fs), (88, mount), (1112, source)] {
            buf[start..start + text.len()].copy_from_slice(text.as_bytes());
        }
        buf[2136..2140].copy_from_slice(&u32::from(dev == GUEST_DEV_DATA).to_le_bytes());
        buf
    }

    fn data_path(&self, fd: i32, ptr: u64, nofollow: bool) -> Result<(String, std::path::PathBuf), i32> {
        let (base, raw) = self.at_path(fd, ptr)?;
        let path = self
            .vfs
            .resolve_path_checked(&base, &raw, false, nofollow)?;
        if matches!(
            path.as_str(),
            "/private/tmp" | "/private/var" | "/Users" | "/Volumes"
        ) {
            return Err(16); // EBUSY, cannot remove a mount point
        }
        if crate::vfs::ram_mount_path(&path) && self.vfs.ram_mount().is_some_and(|m| m.path == path)
        {
            return Err(16);
        }
        let host = self.vfs.data_overlay_host_path(&path).ok_or(EROFS)?;
        Ok((path, host))
    }

    fn mutate_data(&mut self, num: u32, a: [u64; 4], flags: u32) -> Result<u64, i32> {
        // dirhelper publishes its freshly permissioned directory with
        // renameatx_np. Never downgrade an unsupported atomic operation.
        if flags & !RENAME_NOFOLLOW_ANY != 0 {
            return Err(45); // ENOTSUP
        }
        let nofollow = flags & RENAME_NOFOLLOW_ANY != 0;
        let [a0, a1, a2, a3] = a;
        let (dir, ptr) = match num {
            57 => (DARWIN_AT_FDCWD, a1),
            474 => (a1 as i32, a2),
            465 | 472 | 475 | 488 => (a0 as i32, a1),
            _ => (DARWIN_AT_FDCWD, a0),
        };
        let (from, host) = self.data_path(dir, ptr, nofollow)?;
        if session_etc_path(&from) && !matches!(num, 10 | 472 | 128 | 465 | 488) {
            return Err(EROFS);
        }
        if !matches!(num, 136 | 292 | 475) && crate::vfs::vault_ancestor(&from) {
            return Err(16);
        }
        let domain = vault_root(&from);
        if matches!(num, 136 | 292 | 475) {
            let mode = match num {
                292 => a3, // mkdir_extended(path, uid, gid, mode, ...)
                475 => a2, // mkdirat(dirfd, path, mode)
                _ => a1,
            };
            if domain == Some(&from) {
                self.vfs.mkdir_vault(&from)?;
            } else {
                fs::create_dir(&host).map_err(errno)?;
            }
            if let Err(err) = write_mode(&host, mode as u32 & !self.umask) {
                let _ = fs::remove_dir(&host);
                return Err(err);
            }
            return Ok(0);
        }
        if domain == Some(&from) {
            return Err(EPERM);
        }
        match num {
            57 | 474 => {
                let target = self.vm.read_cstring(a0, 1024).ok_or(EFAULT)?;
                create_guest_link(&mut self.vfs, &from, &host, &target)?;
            }
            10 | 137 | 472 => {
                let source = self
                    .ipc
                    .fs_interested(1)
                    .then(|| self.vfs.stat_canonical(&from).ok())
                    .flatten();
                if num == 137 || num == 472 && a2 & 0x80 != 0 {
                    fs::remove_dir(host).map_err(errno)?;
                } else {
                    if host.is_dir() {
                        return Err(EISDIR);
                    }
                    fs::remove_file(host).map_err(errno)?;
                }
                self.vfs.move_data_node(&from, None);
                if domain.is_none() {
                    self.notify_fs_change(source, None);
                }
            }
            128 | 465 | 488 => {
                let (to, dst) = if num == 128 {
                    self.data_path(DARWIN_AT_FDCWD, a1, false)?
                } else {
                    self.data_path(a2 as i32, a3, nofollow)?
                };
                if self.vfs.overlay_device(&from) != self.vfs.overlay_device(&to) {
                    return Err(18);
                }
                if session_etc_path(&from) != session_etc_path(&to) {
                    return Err(18); // EXDEV across the private per-boot overlay
                }
                if domain != vault_root(&to)
                    || domain == Some(&to)
                    || crate::vfs::vault_ancestor(&to)
                {
                    return Err(EPERM);
                }
                let source = self
                    .ipc
                    .fs_interested(3)
                    .then(|| self.vfs.stat_canonical(&from).ok())
                    .flatten();
                let replaced = source
                    .as_ref()
                    .and_then(|_| self.vfs.stat_canonical(&to).ok());
                fs::rename(&host, &dst).map_err(errno)?;
                if from == to {
                    return Ok(0);
                }
                self.vfs.move_data_node(&from, Some(&to));
                if domain.is_none() {
                    self.notify_fs_change(source, Some((&to, replaced)));
                }
                for entry in self.fds.values_mut() {
                    if let FdKind::File {
                        guest_path, stat, ..
                    }
                    | FdKind::Dir {
                        guest_path, stat, ..
                    } = &mut entry.kind
                        && let Some(suffix) = guest_path.strip_prefix(&from)
                        && (suffix.is_empty() || suffix.starts_with('/'))
                    {
                        *guest_path = format!("{to}{suffix}");
                        stat.canonical_path.clone_from(guest_path);
                        stat.host_path = self.vfs.data_overlay_host_path(guest_path);
                    }
                }
                if let Some(suffix) = self.cwd.strip_prefix(&from)
                    && (suffix.is_empty() || suffix.starts_with('/'))
                {
                    self.cwd = format!("{to}{suffix}");
                }
            }
            _ => return Err(EINVAL),
        }
        Ok(0)
    }

    fn file_io(&mut self, num: u32, a: [u64; 4], flags: u32) -> Result<u64, i32> {
        let [a0, a1, a2, a3] = a;
        if num == 200 {
            let (cwd, raw) = self.at_path(DARWIN_AT_FDCWD, a0)?;
            let entry = self.open_fd(&cwd, &raw, 1)?;
            let FdKind::File { file, .. } = entry.kind else {
                return Err(EINVAL);
            };
            file.set_len(a1).map_err(errno)?;
            return Ok(0);
        }
        if !matches!(num, 95 | 154 | 201 | 408 | 415) {
            return self.mutate_data(num, a, flags);
        }
        let entry = self.fds.get_mut(&(a0 as i32)).ok_or(EBADF)?;
        if num == 201
            && let FdKind::Shm { file, .. } = &entry.kind
        {
            if entry.flags & O_ACCMODE != 2 || a1 > crate::vm::GUEST_VA_MAX {
                return Err(EINVAL);
            }
            if file.metadata().map_err(errno)?.len() != 0 {
                return Err(EINVAL);
            }
            file.set_len(crate::vm::align_up_16k(a1)).map_err(errno)?;
            return Ok(0);
        }
        let FdKind::File { file, .. } = &mut entry.kind else {
            return Err(EINVAL);
        };
        if matches!(num, 95 | 408) {
            file.sync_all().map_err(errno)?;
            return Ok(0);
        }
        if entry.flags & O_ACCMODE == 0 {
            return Err(EBADF);
        }
        if num == 201 {
            file.set_len(a1).map_err(errno)?;
            return Ok(0);
        }
        if a3 > i64::MAX as u64 {
            return Err(EINVAL);
        }
        let mut data = vec![0; a2.min(16 * 1024 * 1024) as usize];
        if !self.vm.guest_read_bytes(a1, &mut data) {
            return Err(EFAULT);
        }
        let saved = file.stream_position().map_err(errno)?;
        file.seek(SeekFrom::Start(a3)).map_err(errno)?;
        let result = file.write(&data);
        file.seek(SeekFrom::Start(saved)).map_err(errno)?;
        result.map(|n| n as u64).map_err(errno)
    }

    pub(super) fn sys_file_io(&mut self, num: u32, args: [u64; 4], flags: u32) {
        if self.is_disk(args[0] as i32) && matches!(num, 95 | 408 | 154 | 415) {
            if matches!(num, 95 | 408) {
                return self.set_bsd_ok(0);
            }
            return self.disk_transfer(
                args[0] as i32,
                args[1],
                args[2] as usize,
                Some(args[3]),
                true,
            );
        }
        match self.file_io(num, args, flags) {
            Ok(n) => self.set_bsd_ok(n),
            Err(e) => self.set_bsd_err(e),
        }
    }

    pub(super) fn fileport_fd(&mut self, port: u32) -> Result<FdEntry, i32> {
        let (snap, file) = self.ipc.open_fileport(port).map_err(|_| EINVAL)?;
        self.import_handle(snap, file)
    }

    pub(super) fn import_handle(
        &mut self,
        snap: FdSnapshot,
        file: Option<File>,
    ) -> Result<FdEntry, i32> {
        if vault_root(&snap.path).is_some() {
            return Err(EACCES);
        }
        let Some(file) = file else {
            return self.import_fd(&snap);
        };
        if snap.path == "pipe" {
            return Ok(FdEntry {
                kind: FdKind::Pipe(file),
                flags: snap.flags,
                cloexec: false,
            });
        }
        // A fileport still names the same open file after unlink or rename.
        let guest_path = current_data_path(&self.vfs, &file).unwrap_or(snap.path);
        if vault_root(&guest_path).is_some() {
            return Err(EACCES);
        }
        let mut stat = self.vfs.stat_canonical(&guest_path).unwrap_or_else(|_| {
            let (dev, ino) = self.vfs.intern_ino(GUEST_DEV_DATA, &guest_path);
            GuestStat {
                canonical_path: guest_path.clone(),
                host_path: None,
                dev,
                ino,
                mode: crate::vfs::S_IFREG | 0o644,
                uid: 0,
                gid: 0,
                size: 0,
                birth_time: None,
                bsd_flags: 0,
                symlink_target: None,
            }
        });
        stat.size = file.metadata().map_err(errno)?.len();
        Ok(FdEntry {
            kind: FdKind::File {
                file,
                guest_path,
                stat,
                read_view: Default::default(),
            },
            flags: snap.flags,
            cloexec: false,
        })
    }

    pub(super) fn sys_fileport(&mut self, num: u32, arg: u32, out: u64) {
        if num == 431 {
            match self.fileport_fd(arg) {
                Ok(mut entry) => {
                    entry.cloexec = true;
                    let fd = self.alloc_fd(entry);
                    self.set_bsd_ok(fd as u64);
                }
                Err(e) => self.set_bsd_err(e),
            }
            return;
        }
        let Some(entry) = self.fds.get(&(arg as i32)) else {
            return self.set_bsd_err(EBADF);
        };
        let Ok(info) = entry.snapshot() else {
            return self.set_bsd_err(EINVAL);
        };
        let file = match &entry.kind {
            FdKind::File { file, .. } | FdKind::Pipe(file) => Some(file),
            _ => None,
        };
        match self.ipc.make_fileport(info, file) {
            Ok(name) if self.vm.write_u32(out, name) => self.set_bsd_ok(0),
            Ok(name) => {
                self.ipc.deallocate(name);
                self.set_bsd_err(EFAULT);
            }
            Err(_) => self.set_bsd_err(EINVAL),
        }
    }

    pub(super) fn import_fd(&mut self, snap: &FdSnapshot) -> Result<FdEntry, i32> {
        let flags = snap.flags & !(O_TRUNC | O_CREAT | O_EXCL | O_CLOEXEC);
        let kind = match snap.path.as_str() {
            "stdin" => FdKind::Stdin,
            "stdout" => FdKind::Stdout,
            "stderr" => FdKind::Stderr,
            path if path.starts_with('/') => {
                let mut entry = self.open_fd("/", path, flags)?;
                match &mut entry.kind {
                    FdKind::File { file, .. } => {
                        file.seek(SeekFrom::Start(snap.offset)).map_err(errno)?;
                    }
                    FdKind::Dir { offset, .. } => *offset = snap.offset as usize,
                    FdKind::Disk(_, offset) => *offset = snap.offset,
                    _ => {}
                }
                return Ok(entry);
            }
            _ => return Err(EINVAL),
        };
        Ok(FdEntry {
            kind,
            flags,
            cloexec: false,
        })
    }

    pub(super) fn open_fd(&mut self, cwd: &str, path: &str, flags: u32) -> Result<FdEntry, i32> {
        self.open_fd_with_mode(cwd, path, flags, 0o666)
    }

    pub(super) fn open_fd_with_mode(
        &mut self,
        cwd: &str,
        path: &str,
        flags: u32,
        mode: u32,
    ) -> Result<FdEntry, i32> {
        if flags & O_ACCMODE == O_ACCMODE {
            return Err(EINVAL);
        }
        let create = flags & O_CREAT != 0;
        let exclusive = create && flags & O_EXCL != 0;
        let writable = flags & O_ACCMODE != 0;
        let truncate = flags & O_TRUNC != 0;
        let directory = flags & O_DIRECTORY != 0 || path.ends_with('/');
        let guest_path = self
            .vfs
            .resolve_path(cwd, path, !exclusive && flags & O_NOFOLLOW == 0)?;
        let opened = if disk::is_device(&guest_path) {
            self.disk_stat(&guest_path)
        } else {
            self.vfs.stat_for_open(&guest_path)
        };
        let stat = match opened {
            Ok(_) if exclusive => return Err(EEXIST),
            Ok(st) if st.mode & S_IFMT == S_IFLNK => return Err(ELOOP),
            Ok(st) if st.mode & S_IFMT != S_IFDIR && directory => return Err(ENOTDIR),
            Ok(st) => Some(st),
            Err(ENOENT) if create && !directory => None,
            Err(e) => return Err(e),
        };
        if stat.is_none() && vault_root(&guest_path) == Some(&guest_path) {
            return Err(EPERM);
        }
        let profile = boot::Profile::for_process(self.ipc.pid(), &self.loaded.canonical_exe_path);
        let kind = match guest_path.as_str() {
            path if disk::is_device(path) => {
                if self.credentials.user[1] != 0 {
                    return Err(EACCES);
                }
                if truncate {
                    return Err(EINVAL);
                }
                FdKind::Disk(stat.ok_or(ENOENT)?, 0)
            }
            "/dev/null" => FdKind::DevNull,
            "/dev/fsevents" if self.credentials.user[1] != 0 => return Err(EPERM),
            "/dev/fsevents" => FdKind::FsEvents(stat.ok_or(ENOENT)?, None),
            "/dev/console" | "/dev/tty" => FdKind::Console(stat.ok_or(ENOENT)?),
            "/dev/zero" => FdKind::DevZero,
            "/dev/urandom" | "/dev/random" => FdKind::DevRandom,
            _ if stat.as_ref().is_some_and(|st| st.mode & S_IFMT == S_IFDIR) => {
                if writable || truncate {
                    return Err(EISDIR);
                }
                let stat = stat.unwrap();
                let mut entries = self.vfs.read_dir_from_stat(&stat)?;
                if !matches!(profile, boot::Profile::Unfiltered | boot::Profile::FullGraphics) {
                    profile.filter_directory(&guest_path, std::sync::Arc::make_mut(&mut entries));
                }
                FdKind::Dir {
                    guest_path,
                    stat,
                    entries,
                    offset: 0,
                }
            }
            _ => {
                // Never open the read-only lower layer for modification,
                // including a firmware entry under a writable mount.
                let host = if writable || truncate || stat.is_none() {
                    if stat
                        .as_ref()
                        .is_some_and(|st| !matches!(st.dev, GUEST_DEV_DATA | GUEST_DEV_RAM))
                    {
                        return Err(EROFS);
                    }
                    self.vfs.data_overlay_host_path(&guest_path).ok_or(EROFS)?
                } else {
                    stat.as_ref()
                        .and_then(|st| st.host_path.clone())
                        .ok_or(ENOENT)?
                };
                let creating = stat.is_none();
                let file = match OpenOptions::new()
                    .read(flags & O_ACCMODE != 1)
                    .write(writable || creating || truncate)
                    .create_new(creating)
                    .truncate(truncate)
                    .open(&host)
                {
                    Ok(file) => file,
                    // Only the winner of a concurrent O_CREAT may apply mode.
                    Err(e)
                        if creating && !exclusive && e.kind() == io::ErrorKind::AlreadyExists =>
                    {
                        return self.open_fd(cwd, path, flags & !O_CREAT);
                    }
                    Err(e) => return Err(errno(e)),
                };
                if creating && let Err(err) = write_mode(&host, mode & !self.umask) {
                    let _ = fs::remove_file(&host);
                    return Err(err);
                }
                let mut stat = match stat {
                    Some(stat) if !matches!(stat.dev, GUEST_DEV_DATA | GUEST_DEV_RAM) => stat,
                    _ => self.vfs.stat_canonical(&guest_path)?,
                };
                let file = profile.open(&guest_path, file, &mut stat.size)?;
                FdKind::File {
                    file,
                    guest_path,
                    stat,
                    read_view: Default::default(),
                }
            }
        };
        Ok(FdEntry {
            kind,
            flags: flags & !(O_TRUNC | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW | O_DIRECTORY),
            cloexec: flags & O_CLOEXEC != 0,
        })
    }

    pub(super) fn at_path(&self, dirfd: i32, path_va: u64) -> Result<(String, String), i32> {
        let path = self.vm.read_cstring(path_va, 4096).ok_or(EFAULT)?;
        if self.trace_syscalls {
            eprintln!("[wsm] path fd={dirfd} {path:?}");
        }
        let cwd = if path.starts_with('/') || dirfd == DARWIN_AT_FDCWD {
            &self.cwd
        } else {
            match &self.fds.get(&dirfd).ok_or(EBADF)?.kind {
                FdKind::Dir { guest_path, .. } => guest_path,
                _ => return Err(ENOTDIR),
            }
        };
        Ok((cwd.clone(), path))
    }

    pub(super) fn sys_shm(&mut self, num: u32, ptr: u64, flags: u32, mode: u16) {
        let Some(name) = self.vm.read_cstring(ptr, 32) else {
            return self.set_bsd_err(EFAULT);
        };
        if name.is_empty() || name.len() > 31 {
            return self.set_bsd_err(EINVAL);
        }
        if num == 267 {
            return match self.ipc.shm_unlink(name) {
                Ok(()) => self.set_bsd_ok(0),
                Err(e) => self.set_bsd_err(e),
            };
        }
        if !matches!(flags & O_ACCMODE, 0 | 2) {
            return self.set_bsd_err(EINVAL);
        }
        let file = match self
            .ipc
            .shm_open(name.clone(), flags & O_CREAT != 0, flags & O_EXCL != 0)
        {
            Ok(file) => file,
            Err(e) => return self.set_bsd_err(e),
        };
        let (dev, ino) = self.vfs.intern_ino(GUEST_DEV_DEVFS, &name);
        let stat = GuestStat {
            canonical_path: name,
            host_path: None,
            dev,
            ino,
            mode: crate::vfs::S_IFREG | (mode & 0o777),
            uid: 0,
            gid: 0,
            size: 0,
            birth_time: None,
            bsd_flags: 0,
            symlink_target: None,
        };
        let fd = self.alloc_fd(FdEntry {
            kind: FdKind::Shm { file, stat },
            flags: flags & O_ACCMODE,
            cloexec: true,
        });
        self.set_bsd_ok(fd as u64);
    }

    pub(super) fn sys_openat(&mut self, dirfd: i32, path_va: u64, flags: u32, mode: u32) {
        match self
            .at_path(dirfd, path_va)
            .and_then(|(cwd, path)| self.open_fd_with_mode(&cwd, &path, flags, mode))
        {
            Ok(entry) => {
                let fd = self.alloc_fd(entry);
                self.set_bsd_ok(fd as u64);
            }
            Err(e) => self.set_bsd_err(e),
        }
    }

    pub(super) fn sys_dup(&mut self, fd: i32, newfd: Option<i32>) {
        let Some(entry) = self.fds.get(&fd) else {
            return self.set_bsd_err(EBADF);
        };
        if newfd == Some(fd) {
            return self.set_bsd_ok(fd as u64);
        }
        if newfd.is_some_and(|n| !(0..10240).contains(&n)) {
            return self.set_bsd_err(EBADF);
        }
        let cloned = match entry.duplicate() {
            Ok(e) => e,
            Err(e) => return self.set_bsd_err(e),
        };
        let target = if let Some(n) = newfd {
            if let Some(old) = self.fds.insert(n, cloned) {
                self.release_watch(&old);
                self.forget_fd(n);
            }
            n
        } else {
            self.alloc_fd(cloned)
        };
        self.set_bsd_ok(target as u64);
    }
}

fn volume_type(dev: u32) -> u32 {
    if dev == GUEST_DEV_DEVFS { 19 } else { 26 }
}

fn volume_flags(dev: u32) -> u32 {
    match dev {
        GUEST_DEV_ROOTFS => 0x5001,
        GUEST_DEV_PREBOOT => 0x1001,
        _ => 0x1000,
    }
}

fn volume_names(dev: u32, ram: Option<&RamMount>) -> (&str, &str, &str) {
    match dev {
        GUEST_DEV_RAM => ("apfs", ram.map_or("", |m| &m.path), "/dev/disk4s1"),
        GUEST_DEV_DEVFS => ("devfs", "/dev", "devfs"),
        GUEST_DEV_DATA => ("apfs", crate::vfs::DATA_MOUNT, "/dev/disk1s1"),
        GUEST_DEV_PREBOOT => ("apfs", "/System/Volumes/Preboot", "/dev/disk2"),
        _ => ("apfs", "/", "/dev/disk0"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_links_survive_rename_and_resolve_in_the_guest() {
        let tmp = tempfile::tempdir().unwrap();
        let mut vfs = GuestVfs::empty_at(tmp.path());
        let path = "/private/tmp/link";
        let host = vfs.data_overlay_host_path(path).unwrap();
        fs::create_dir_all(host.parent().unwrap()).unwrap();
        fs::write(host.with_file_name("target"), b"hello").unwrap();
        create_guest_link(&mut vfs, path, &host, "target").unwrap();
        assert_eq!(
            create_guest_link(&mut vfs, path, &host, "other"),
            Err(EEXIST)
        );
        assert_eq!(fs::metadata(&host).unwrap().len(), 0);
        assert!(!fs::symlink_metadata(&host).unwrap().is_symlink());
        fs::rename(&host, host.with_file_name("moved")).unwrap();
        let mut reopened = GuestVfs::open(tmp.path()).unwrap();
        let link = reopened.stat("/", "/tmp/moved", false).unwrap();
        assert_eq!(link.mode & S_IFMT, S_IFLNK);
        assert_eq!(link.symlink_target.as_deref(), Some("target"));
        assert_eq!(link.size, 6);
        let target = reopened.stat("/", "/tmp/moved", true).unwrap();
        assert_eq!(target.canonical_path, "/private/tmp/target");
        assert_eq!(target.size, 5);
    }
}
