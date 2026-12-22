//! Per-user Darwin data vaults. Reserve this namespace at mkdir time so
//! no ordinary descriptor can ever refer to a file that becomes protected.
//! The backing store is outside all guest mounts. Neither a Windows alias
//! nor renaming an ordinary Data directory can expose a protected file.
use super::*;
use sha2::{Digest, Sha256};

pub(crate) const UF_DATAVAULT: u32 = 0x80;
const FOLDERS: &str = "/private/var/folders/";

// The mount points have no corresponding Windows directory inside the
// guest tree. Keep their ancestors stable even when no vault is mounted
// in the caller's namespace.
pub(crate) fn vault_ancestor(path: &str) -> bool {
    let mut parts = path.split('/');
    if parts.next() != Some("")
        || parts.next() != Some("private")
        || parts.next() != Some("var")
        || !parts
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("folders"))
    {
        return false;
    }
    matches!(parts.nth(2), None | Some("0")) && parts.next().is_none()
}

pub(crate) fn vault_root(path: &str) -> Option<&str> {
    let mut parts = path.strip_prefix(FOLDERS)?.split('/');
    let shard = parts.next()?;
    let key = parts.next()?;
    if parts.next()? != "0" {
        return None;
    }
    let class = parts.next()?;
    if !class.ends_with(".dv") {
        return None;
    }
    Some(&path[..FOLDERS.len() + shard.len() + key.len() + 4 + class.len()])
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    const PARENT: &str = "/private/var/folders/zz/zyxvpxvq6csfxvn_n0000000000000/0";
    const CLASS: &str = "com.example.Test.dv";

    #[test]
    fn vault_reopens_only_with_the_exact_class() {
        let tmp = tempfile::tempdir().unwrap();
        let mut owner = GuestVfs::empty_at(tmp.path());
        let dir = format!("{PARENT}/{CLASS}");
        let path = format!("{dir}/secret");
        fs::create_dir_all(owner.data_overlay_host_path(PARENT).unwrap()).unwrap();
        assert!(vault_ancestor(PARENT));
        assert!(!vault_ancestor(&dir));
        assert_eq!(owner.mkdir_vault(&dir), Err(13));
        owner.storage_classes.push(CLASS.into());
        owner.mkdir_vault(&dir).unwrap();
        assert_eq!(owner.enable_vault(&dir), Err(13));
        assert_eq!(owner.set_storage_class(&dir, "wrong.dv"), Err(13));
        owner.set_storage_class(&dir, CLASS).unwrap();
        assert_eq!(owner.stat("/", &dir, true).unwrap().bsd_flags, 0);
        owner.enable_vault(&dir).unwrap();
        let secret = owner.data_overlay_host_path(&path).unwrap();
        fs::write(&secret, b"content").unwrap();
        let st = owner.stat("/", &path, true).unwrap();
        assert_eq!(st.size, 7);
        let mounted = format!("{DATA_MOUNT}{path}");
        assert_eq!(owner.stat("/", &mounted, true).unwrap().ino, st.ino);
        let mut guest = GuestVfs::empty_at(tmp.path());
        guest.storage_classes.push(CLASS.to_ascii_lowercase());
        let alias = path.strip_prefix("/private").unwrap();
        let link = guest
            .data_overlay_host_path(&format!("{PARENT}/link"))
            .unwrap();
        fs::write(&link, []).unwrap();
        fs::write(GuestVfs::link_stream(&link), &path).unwrap();
        for candidate in [
            &dir,
            &path,
            alias,
            &mounted,
            &format!("{PARENT}/link"),
            &format!("{dir}/../other"),
        ] {
            assert_eq!(guest.stat("/", candidate, true).unwrap_err(), 13);
        }
        assert!(guest.data_overlay_host_path(&path).is_none());
        assert!(
            guest
                .read_dir(PARENT)
                .unwrap()
                .iter()
                .all(|e| e.name != CLASS)
        );
        assert!(guest.read_dir(&dir).is_err());
        assert!(guest.stat("/", &path.to_ascii_lowercase(), true).is_err());
        guest.storage_classes.push(CLASS.into());
        assert_eq!(guest.stat("/", &dir, true).unwrap().bsd_flags, UF_DATAVAULT);
        assert!(
            guest
                .read_dir(PARENT)
                .unwrap()
                .iter()
                .any(|e| e.name == CLASS)
        );
        assert_eq!(
            fs::read(guest.stat("/", alias, true).unwrap().host_path.unwrap()).unwrap(),
            b"content"
        );
        owner.storage_classes.clear();
        assert_eq!(owner.path_for_dev_ino(st.dev, st.ino), None);
    }
}

impl GuestVfs {
    pub(super) fn check_storage(&self, path: &str) -> Result<(), i32> {
        let Some(root) = vault_root(path) else {
            return Ok(());
        };
        let mut parts = root[FOLDERS.len()..].split('/');
        let shard = parts.next().unwrap();
        let key = parts.next().unwrap();
        let class = parts.nth(1).unwrap();
        if shard.len() != 2
            || key.len() != 30
            || !shard
                .bytes()
                .chain(key.bytes())
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            || !self.storage_classes.iter().any(|name| name == class)
        {
            return Err(13);
        }
        Ok(())
    }

    pub(super) fn vault_host(&self, root: &str, path: &str) -> Result<PathBuf, i32> {
        let rel = format!(
            ".wsm-vaults/{:x}{}",
            Sha256::digest(root),
            &path[root.len()..]
        );
        checked_child(&self.data_dir, &rel)
    }

    pub(crate) fn mkdir_vault(&self, path: &str) -> Result<(), i32> {
        self.check_storage(path)?;
        if vault_root(path) != Some(path) {
            return Err(13);
        }
        if !self
            .data_overlay_host_path(parent_of(path))
            .is_some_and(|p| p.is_dir())
        {
            return Err(2);
        }
        let host = self.vault_host(path, path)?;
        fs::create_dir_all(host.parent().ok_or(13)?).map_err(|_| 13)?;
        fs::create_dir(host).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                17
            } else {
                13
            }
        })
    }

    fn vault_stream(&self, path: &str, stream: &str) -> Result<PathBuf, i32> {
        self.check_storage(path)?;
        if vault_root(path) != Some(path) {
            return Err(13);
        }
        let dir = self.vault_host(path, path)?;
        if !dir.is_dir() {
            return Err(20);
        }
        let mut name = dir.into_os_string();
        name.push(stream);
        Ok(name.into())
    }

    pub(crate) fn set_storage_class(&self, path: &str, class: &str) -> Result<(), i32> {
        if path.rsplit('/').next() != Some(class) {
            return Err(13);
        }
        let stream = self.vault_stream(path, ":wsm.storage")?;
        fs::write(stream, class).map_err(|_| 13)
    }

    pub(crate) fn enable_vault(&self, path: &str) -> Result<(), i32> {
        let stream = self.vault_stream(path, ":wsm.storage")?;
        if fs::read_to_string(stream).map_err(|_| 13)? != path.rsplit('/').next().unwrap() {
            return Err(13);
        }
        fs::write(
            self.vault_stream(path, ":wsm.datavault")?,
            [UF_DATAVAULT as u8],
        )
        .map_err(|_| 13)
    }

    pub(super) fn vault_flags(&self, path: &str) -> Result<u32, i32> {
        if vault_root(path) != Some(path) {
            return Ok(0);
        }
        let stream = self.vault_stream(path, ":wsm.datavault")?;
        match fs::read(stream) {
            Ok(value) if value == [UF_DATAVAULT as u8] => Ok(UF_DATAVAULT),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            _ => Err(13),
        }
    }

    pub(super) fn enumerate_vaults(
        &mut self,
        dir: &str,
        entries: &mut BTreeMap<String, GuestDirEntry>,
    ) {
        if !dir.starts_with(FOLDERS) || !dir.ends_with("/0") {
            return;
        }
        for name in self.storage_classes.clone() {
            let path = format!("{dir}/{name}");
            if vault_root(&path) == Some(&path)
                && let Ok(st) = self.stat_canonical(&path)
            {
                entries.insert(
                    name.clone(),
                    GuestDirEntry {
                        name,
                        ino: st.ino,
                        d_type: DT_DIR,
                    },
                );
            }
        }
    }
}
