//! Host paths and atomic file operations. Do not take the desktop's own volume lock.
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use tempfile::NamedTempFile;

use crate::Result;

pub fn directory(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        return None;
    }
    let resolved = path.canonicalize().ok()?;
    #[cfg(windows)]
    {
        // canonicalize resolves junctions and returns a verbatim path. Store DOS paths
        // for WinUI, excluding UNC shares and non-disk namespaces.
        use std::path::{Component, Prefix};
        if !matches!(resolved.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::VerbatimDisk(_)))
        {
            return None;
        }
        let normal = PathBuf::from(resolved.to_str()?.strip_prefix(r"\\?\")?);
        (normal.canonicalize().ok()? == resolved).then_some(normal)
    }
    #[cfg(not(windows))]
    Some(resolved)
}

pub fn lock(path: &Path, wait: bool) -> Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        // Do not let a second process replace a still-locked file and thereby
        // acquire a different lock for the same library or installation.
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let file = options.open(path).map_err(|_| "library_error")?;
    if wait {
        file.lock().map_err(|_| "library_error")?;
    } else {
        file.try_lock().map_err(|_| "busy")?;
    }
    Ok(file)
}

pub fn save(path: &Path, data: &impl Serialize) -> Result<()> {
    fn write(path: &Path, data: &impl Serialize) -> io::Result<()> {
        let mut temp = NamedTempFile::new_in(path.parent().unwrap())?;
        serde_json::to_writer_pretty(&mut temp, data)?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        temp.persist(path)?;
        Ok(())
    }
    write(path, data).map_err(|_| "library_error")
}

pub fn probe(dir: &Path) -> Result<()> {
    fn check(dir: &Path) -> io::Result<()> {
        let mut temp = NamedTempFile::new_in(dir)?;
        temp.write_all(b"WSM")?;
        #[cfg(windows)]
        {
            // GuestVfs uses alternate data streams for ownership, modes and links.
            let mut stream = temp.path().as_os_str().to_owned();
            stream.push(":wsm.owner");
            fs::write(&stream, b"probe")?;
            if fs::read(&stream)? != b"probe" || fs::read(temp.path())? != b"WSM" {
                return Err(io::Error::other("alternate stream unavailable"));
            }
        }
        temp.as_file().try_lock().map_err(io::Error::from)?;
        temp.close()
    }
    check(dir).map_err(|_| "invalid_storage")
}

#[cfg(windows)]
pub fn pin_data(dir: &Path) -> Result<(File, String)> {
    wsm_fwprep::data::pin_data_directory(dir).map_err(|_| "data_unavailable")
}

#[cfg(unix)]
pub fn pin_data(dir: &Path) -> Result<(File, String)> {
    use std::os::unix::fs::MetadataExt;
    let file = File::open(dir).map_err(|_| "data_unavailable")?;
    let info = file.metadata().map_err(|_| "data_unavailable")?;
    Ok((file, format!("{:x}{:016x}", info.dev(), info.ino())))
}

#[cfg(windows)]
pub fn free_bytes(dir: &Path) -> Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes = 0;
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut bytes, null_mut(), null_mut()) } == 0 {
        return Err("invalid_storage");
    }
    Ok(bytes)
}

#[cfg(all(test, windows))]
#[test]
fn locked_index_file_cannot_be_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.lock");
    let moved = dir.path().join("old");
    let guard = lock(&path, true).unwrap();
    assert_eq!(lock(&path, false).unwrap_err(), "busy");
    assert!(fs::rename(&path, &moved).is_err());
    drop(guard);
    fs::rename(&path, &moved).unwrap();
}
