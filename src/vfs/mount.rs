//! A per-desktop mount namespace for the guest's temporary APFS volume.
use super::*;

pub(super) const SETUP_HOME: &str = "/private/var/setup";

pub(crate) fn session_etc_path(path: &str) -> bool {
    path.strip_prefix("/private/etc/")
        .is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

pub(crate) fn ram_mount_path(path: &str) -> bool {
    path.starts_with("/Volumes/") || path == SETUP_HOME || path.starts_with("/private/var/setup/")
}

#[cfg_attr(
    all(windows, target_arch = "x86_64"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub(crate) struct RamMount {
    pub path: String,
    pub name: String,
    pub uuid: [u8; 16],
    pub flags: u32,
    pub used: u64,
}

impl RamMount {
    pub(super) fn contains(&self, path: &str) -> bool {
        path.strip_prefix(&self.path)
            .is_some_and(|s| s.is_empty() || s.starts_with('/'))
    }
}

impl GuestVfs {
    // The desktop supervisor supplies one private directory for all workers.
    // Keep the mount table and backing store outside the visible Volumes tree.
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    pub(super) fn ram_mount(&self) -> Option<RamMount> {
        None
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn ram_mount(&self) -> Option<RamMount> {
        let table = self.mounts_dir.as_ref()?.join("mount.json");
        serde_json::from_slice(&fs::read(table).ok()?).ok()
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn mount_ram(&self, mount: &RamMount) -> Result<(), i32> {
        use std::io::Write;
        let base = self.mounts_dir.as_ref().ok_or(45)?;
        let parent = if mount.path == SETUP_HOME && mount.flags & 0x20 != 0 {
            &self.data_dir
        } else {
            let component = mount.path.strip_prefix("/Volumes/").ok_or(22)?;
            if component.is_empty() || !valid_host_segment(component) || component.contains('/') {
                return Err(22);
            }
            base
        };
        let (_, md) = checked_child_info(parent, &mount.path[1..])?
            .existing()
            .ok_or(2)?;
        if !md.is_dir {
            return Err(20);
        }
        let dir = base.join(wsm_fwprep::cache::dsc::format_uuid(&mount.uuid));
        fs::create_dir_all(dir).map_err(|_| 5)?;
        let mut tmp = tempfile::NamedTempFile::new_in(base).map_err(|_| 5)?;
        tmp.write_all(&serde_json::to_vec(mount).map_err(|_| 5)?)
            .map_err(|_| 5)?;
        tmp.persist_noclobber(base.join("mount.json"))
            .map_err(|e| {
                if e.error.kind() == std::io::ErrorKind::AlreadyExists {
                    16
                } else {
                    5
                }
            })?;
        Ok(())
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn unmount_ram(&self, path: &str) -> Result<(), i32> {
        let base = self.mounts_dir.as_ref().ok_or(45)?;
        if self.ram_mount().is_none_or(|m| m.path != path) {
            return Err(22);
        }
        fs::remove_file(base.join("mount.json")).map_err(|_| 5)
    }

    pub(crate) fn overlay_device(&self, path: &str) -> u32 {
        if ram_mount_path(path) && self.ram_mount().is_some_and(|m| m.contains(path)) {
            GUEST_DEV_RAM
        } else {
            GUEST_DEV_DATA
        }
    }
}
