//! ARM64 sys/attr.h records. Attribute references are relative to their own
//! position, and variable length data follows all fixed-size fields.
use super::*;
use crate::vfs::S_IFCHR;

const RETURNED: u32 = 0x8000_0000;
const ERROR: u32 = 0x2000_0000;
const PACK_INVALID: u64 = 8;
const REPORT_FULLSIZE: u64 = 4;
const COMMON_EXTENDED: u64 = 0x20;
const RETURN_REALDEV: u64 = 0x200;
const ATTR_MAX_BUFFER: usize = 8192;
const CRTIME: u32 = 0x200;
const ACCESSMASK: u32 = 0x2_0000;
const VALID: [u32; 5] = [0xfe27_ffff, 0xc01a_f081, 0x3f, 0x36af, 0];
const VOL_CAP_FMT_PERSISTENTOBJECTIDS: u32 = 0x0000_0001;
const VOL_CAP_FMT_PATH_FROM_ID: u32 = 0x0000_4000;

#[derive(Clone, Copy)]
struct Attributes([u32; 5]);

impl Attributes {
    fn read(vm: &mut VmSpace, ptr: u64) -> Result<Self, i32> {
        let mut data = [0u8; 24];
        if !vm.guest_read_bytes(ptr, &mut data) {
            return Err(EFAULT);
        }
        if data[..2] != 5u16.to_le_bytes() {
            return Err(EINVAL);
        }
        let mut masks = [0; 5];
        for (out, bytes) in masks.iter_mut().zip(data[4..].chunks_exact(4)) {
            *out = u32::from_le_bytes(bytes.try_into().unwrap());
        }
        Ok(Self(masks))
    }

    fn encode(
        self,
        vfs: &mut GuestVfs,
        st: &GuestStat,
        opts: u64,
        bulk: bool,
    ) -> Result<Vec<u8>, i32> {
        let directory = st.mode & S_IFMT == S_IFDIR;
        let mut supported = VALID;
        // ATTR_CMN_ERROR is only set in returned_attrs when a per-entry error occurs.
        // Successful getattrlist/getattrlistbulk records omit the bit and error word.
        supported[0] &= !ERROR;
        let other_kind = if directory { 3 } else { 2 };
        supported[other_kind] = 0;
        if opts & COMMON_EXTENDED != 0 {
            supported[4] = 0xf0;
        }
        // XNU getattrlist_setupvattr parses only the group for the vnode
        // being inspected. A no-follow walk can ask for type and mount
        // status together, even when a path component is a symbolic link.
        let mut requested = self.0;
        if !bulk && requested[1] == 0 {
            requested[other_kind] = 0;
        }
        let mut returned = requested;
        for (mask, valid) in returned.iter_mut().zip(supported) {
            *mask &= valid;
        }
        if requested[0] & RETURNED == 0 && (returned != requested || opts & PACK_INVALID != 0) {
            return Err(EINVAL);
        }
        let mut bytes = vec![0u8; 4];
        let mut strings = Vec::new();
        let path = st.canonical_path.as_str();
        let real = opts & RETURN_REALDEV != 0;
        let dev = if real || returned[1] != 0 {
            st.dev
        } else {
            st.logical_device()
        };
        let physical = (real && returned[0] & 0x0400_0080 != 0 || returned[4] & 0x20 != 0)
            .then(|| crate::vfs::path_without_firmlink(st.dev, path));
        let name = path.rsplit('/').next().unwrap_or("/");
        let name = if name.is_empty() { "/" } else { name };
        let parent_id = if returned[0] & 0x0400_0080 != 0 {
            let node = if real {
                physical.as_deref().unwrap_or(path)
            } else {
                path
            };
            let (parent, _) = node.rsplit_once('/').unwrap_or(("/", node));
            let parent = if parent.is_empty() { "/" } else { parent };
            vfs.stat_canonical_metadata(parent).map(|p| p.ino).unwrap_or(st.ino)
        } else {
            0
        };
        let allocated = st.size.saturating_add(4095) & !4095;
        let writable = volume_flags(st.dev) & 1 == 0;
        let ram = if st.dev == GUEST_DEV_RAM {
            vfs.ram_mount()
        } else {
            None
        };
        let (filesystem, mount, source) = volume_names(st.dev, ram.as_ref());
        let object_type: u32 = match st.mode & S_IFMT {
            S_IFDIR => 2,
            S_IFCHR => 4,
            S_IFLNK => 5,
            _ => 1,
        };

        // ATTR_CMN_RETURNED_ATTRS and ATTR_CMN_ERROR precede other fields.
        if returned[0] & RETURNED != 0 {
            for attr in returned {
                bytes.extend(attr.to_le_bytes());
            }
        }
        if returned[0] & ERROR != 0 {
            bytes.extend(0u32.to_le_bytes());
        }
        for (group, mut mask) in requested.into_iter().enumerate() {
            if group == 0 {
                mask &= !(RETURNED | ERROR);
            }
            while mask != 0 {
                let bit = 1u32 << mask.trailing_zeros();
                mask &= !bit;
                let valid = returned[group] & bit != 0;
                if !valid && opts & PACK_INVALID == 0 {
                    continue;
                }
                let start = bytes.len();
                // Common, volume, directory, file and fork groups, respectively.
                match (group, bit) {
                    (0, 1 | 0x0800_0000)
                    | (1, 0x1000 | 0x2000 | 0x8000 | 0x0010_0000)
                    | (4, 0x20) => {
                        let text = match (group, bit) {
                            (0, 1) => name,
                            (0, _) => path,
                            (4, _) => physical.as_deref().unwrap_or(path),
                            (_, 0x1000) => mount,
                            (_, 0x2000) => match st.dev {
                                GUEST_DEV_DATA => "Data",
                                GUEST_DEV_RAM => ram.as_ref().map_or("", |m| m.name.as_str()),
                                GUEST_DEV_PREBOOT => "Preboot",
                                GUEST_DEV_DEVFS => "devfs",
                                _ => "Macintosh HD",
                            },
                            (_, 0x8000) => source,
                            _ => filesystem,
                        };
                        if valid {
                            strings.push((start, text));
                        }
                        bytes.extend(0u64.to_le_bytes());
                    }
                    (0, 2) => bytes.extend(dev.to_le_bytes()),
                    (0, 4) => bytes.extend((dev as u64).to_le_bytes()),
                    (0, 8) => bytes.extend(object_type.to_le_bytes()),
                    (0, 16) => bytes.extend(26u32.to_le_bytes()), // VT_APFS
                    (0, 0x20 | 0x40 | 0x0200_0000) => bytes.extend(st.ino.to_le_bytes()),
                    (0, 0x80 | 0x0400_0000) => bytes.extend(parent_id.to_le_bytes()),
                    (0, 0x100) => bytes.extend(0u32.to_le_bytes()),
                    (0, CRTIME) => bytes.extend(encode_birth_time(st)),
                    (0, 0x400) => bytes.extend(encode_timespec(vfs.directory_mtime(st))),
                    (0, 0x800..=0x2000 | 0x1000_0000) => bytes.extend([0; 16]), // timespec
                    (0, 0x4000) => bytes.extend([0; 32]),                       // Finder info
                    (0, 0x8000) => bytes.extend(st.uid.to_le_bytes()),
                    (0, 0x1_0000) => bytes.extend(st.gid.to_le_bytes()),
                    (0, ACCESSMASK) => bytes.extend((st.mode as u32).to_le_bytes()),
                    (0, 0x4_0000) => bytes.extend(st.bsd_flags.to_le_bytes()),
                    (0, 0x20_0000) => {
                        bytes.extend((if writable { 7u32 } else { 5u32 }).to_le_bytes())
                    }
                    (0, 0x4000_0000) => bytes.extend(0u32.to_le_bytes()), // ATTR_CMN_DATA_PROTECT_FLAGS
                    (1, 1) => bytes.extend(volume_type(st.dev).to_le_bytes()),
                    (1, 0x4000) => bytes.extend(volume_flags(st.dev).to_le_bytes()),
                    (1, 0x20000) => {
                        // vol_capabilities_attr_t has two four-word arrays.
                        // Report only capabilities backed by the guest VFS.
                        // Firmware object IDs resolve through the same sorted
                        // index in every worker. Data IDs are process-local.
                        let mut format = if st.dev == GUEST_DEV_DEVFS {
                            0
                        } else {
                            // Symlinks, case preservation, fast statfs, 64-bit IDs.
                            0x0002_0602
                        };
                        if vfs.has_persistent_file_ids(st.dev) {
                            format |= VOL_CAP_FMT_PERSISTENTOBJECTIDS | VOL_CAP_FMT_PATH_FROM_ID;
                        }
                        for word in [format, 2, 0, 0, format, 2, 0, 0] {
                            bytes.extend(word.to_le_bytes());
                        }
                    }
                    (1, 0x80000) => bytes.extend(u32::from(st.dev == GUEST_DEV_DATA).to_le_bytes()),
                    (1, 0x4000_0000) => {
                        // vol_attributes_attr_t: validattr, then nativeattr.
                        // Computed sizes, times and access rights are synthetic.
                        for word in VALID.into_iter().chain([0x0207_8009, 0, 0, 0x202, 0]) {
                            bytes.extend(word.to_le_bytes());
                        }
                    }
                    (1, 0x8000_0000) => {} // ATTR_VOL_INFO
                    (2, 1) => bytes.extend(2u32.to_le_bytes()),
                    (2, 2) => {
                        let count = if directory {
                            vfs.read_dir(path)?.len().saturating_sub(2) as u32
                        } else {
                            0
                        };
                        bytes.extend(count.to_le_bytes());
                    }
                    // ATTR_DIR_MOUNTSTATUS reports DIR_MNTSTATUS_MNTPOINT
                    // on each volume root, including the root filesystem.
                    (2, 4) => bytes.extend(u32::from(path == mount).to_le_bytes()),
                    (3, 0x20) => bytes.extend(0u32.to_le_bytes()),
                    (2, 8) | (3, 4 | 0x400) => bytes.extend(allocated.to_le_bytes()),
                    (1, 0x80) | (2, 0x10) | (3, 8) => {
                        bytes.extend((GUEST_PAGE_SIZE as u32).to_le_bytes())
                    }
                    (2, 0x20) | (3, 2 | 0x200) => bytes.extend(st.size.to_le_bytes()),
                    (3, 1 | 0x80) => bytes.extend(1u32.to_le_bytes()),
                    (3, 0x1000 | 0x2000) => bytes.extend(0u64.to_le_bytes()),
                    (4, 0x10) => bytes.extend(st.ino.to_le_bytes()), // ATTR_CMNEXT_LINKID
                    (4, 0x40) => bytes.extend(st.dev.to_le_bytes()), // ATTR_CMNEXT_REALDEVID
                    (4, 0x80) => bytes.extend((st.dev as u64).to_le_bytes()), // ATTR_CMNEXT_REALFSID
                    _ => return Err(EINVAL),
                }
                if !valid {
                    bytes[start..].fill(0);
                }
            }
        }
        for (pos, text) in strings {
            let offset = (bytes.len() - pos) as u32;
            bytes[pos..pos + 4].copy_from_slice(&offset.to_le_bytes());
            bytes[pos + 4..pos + 8].copy_from_slice(&((text.len() + 1) as u32).to_le_bytes());
            bytes.extend(text.as_bytes());
            bytes.push(0);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
        }
        if bulk {
            bytes.resize(bytes.len().next_multiple_of(8), 0);
        }
        let len = bytes.len() as u32;
        bytes[..4].copy_from_slice(&len.to_le_bytes());
        Ok(bytes)
    }
}

impl DarwinProcess {
    fn attributes(&mut self, num: u32, args: [u64; 6]) -> Result<u64, i32> {
        let [id, path, list, buf, size, opts] = args;
        let attrs = Attributes::read(&mut self.vm, list)?;
        if self.trace_syscalls {
            eprintln!("[wsm] attrlist {:x?}", attrs.0);
        }
        let size = size as usize;
        if num == 461 {
            let entry = self.fds.get_mut(&(id as i32)).ok_or(EBADF)?;
            let FdKind::Dir {
                guest_path,
                entries,
                offset,
                ..
            } = &mut entry.kind
            else {
                return Err(ENOTDIR);
            };
            let mut next = *offset;
            let mut out = Vec::new();
            let mut count = 0;
            while let Some(child) = entries.get(next) {
                let name = &child.name;
                if name == "." || name == ".." {
                    next += 1;
                    continue;
                }
                let st = match self.vfs.stat_metadata(guest_path, name, false) {
                    Ok(st) => st,
                    Err(ENOENT) => {
                        next += 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let record = attrs.encode(&mut self.vfs, &st, opts, true)?;
                if out.len() + record.len() > size {
                    if count == 0 {
                        return Err(ERANGE);
                    }
                    break;
                }
                out.extend(record);
                next += 1;
                count += 1;
            }
            if !self.vm.guest_write_bytes(buf, &out) {
                return Err(EFAULT);
            }
            *offset = next;
            return Ok(count);
        }
        let st = if num == 228 {
            self.fds.get(&(id as i32)).ok_or(EBADF)?.stat()?
        } else {
            let (cwd, path) = self.at_path(id as i32, path)?;
            if num == 221 {
                self.vfs.stat(&cwd, &path, opts & 1 == 0)?
            } else {
                self.vfs.stat_metadata(&cwd, &path, opts & 1 == 0)?
            }
        };
        if num == 221 {
            let [common, volume, dir, file, fork] = attrs.0;
            if opts & !1 != 0
                || common & !(CRTIME | ACCESSMASK) != 0
                || volume | dir | file | fork != 0
            {
                return Err(ENOTSUP);
            }
            let has_birth_time = common & CRTIME != 0;
            let has_mode = common & ACCESSMASK != 0;
            let time_size = if has_birth_time { 16 } else { 0 };
            // Foundation passes the capacity of its shared attribute buffer.
            if size < time_size + if has_mode { 4 } else { 0 } {
                return Err(EINVAL);
            }
            if size > ATTR_MAX_BUFFER {
                return Err(ENOMEM);
            }
            let mut data = vec![0; size];
            if !self.vm.guest_read_bytes(buf, &mut data) {
                return Err(EFAULT);
            }
            let birth_time = has_birth_time
                .then(|| decode_birth_time(&data[..16]))
                .transpose()?;
            let mode = has_mode
                .then(|| u32::from_le_bytes(data[time_size..time_size + 4].try_into().unwrap()));
            if common != 0 {
                self.set_data_attributes(&st, mode, birth_time)?;
            }
            return Ok(0);
        }
        let mut record = attrs.encode(&mut self.vfs, &st, opts, false)?;
        let n = record.len().min(size);
        if opts & REPORT_FULLSIZE == 0 {
            record[..4].copy_from_slice(&(n as u32).to_le_bytes());
        }
        if !self.vm.guest_write_bytes(buf, &record[..n]) {
            return Err(EFAULT);
        }
        Ok(0)
    }

    pub(in crate::runtime) fn sys_attributes(&mut self, num: u32, args: [u64; 6]) {
        match self.attributes(num, args) {
            Ok(n) => self.set_bsd_ok(n),
            Err(e) => self.set_bsd_err(e),
        }
    }
}

fn decode_birth_time(bytes: &[u8]) -> Result<SystemTime, i32> {
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanos = i64::from_le_bytes(bytes[8..].try_into().unwrap());
    if !(0..1_000_000_000).contains(&nanos) {
        return Err(EINVAL);
    }
    let magnitude = std::time::Duration::from_secs(seconds.unsigned_abs());
    let epoch = std::time::UNIX_EPOCH;
    let rounded = if seconds < 0 {
        epoch.checked_sub(magnitude)
    } else {
        epoch.checked_add(magnitude)
    };
    rounded
        .and_then(|time| time.checked_add(std::time::Duration::from_nanos(nanos as u64)))
        .ok_or(EINVAL)
}
