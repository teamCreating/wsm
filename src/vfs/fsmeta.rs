//! Immutable firmware catalog shared only by a worker and its descendants.
//! The file handle keeps the no-write/no-delete share mode in force even
//! after the original validator exits. Neither section has a global name.

use super::{FirmwareIndex, GuestVfs, IndexData};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::Path;
use windows_sys::Win32::Foundation::{DuplicateHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, GetFileInformationByHandle,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READONLY, PAGE_READWRITE, UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use wsm_fwprep::fsmeta::FsMetaView;

pub(super) struct Section<T> {
    handle: OwnedHandle,
    view: *const T,
    len: usize,
    file: Option<File>,
}

// Only u8 and usize are mapped. The only writable view is gone before any
// slices exist, and all handles retained by the VFS have read-only access.
unsafe impl<T: Send> Send for Section<T> {}
unsafe impl<T: Sync> Sync for Section<T> {}

impl<T> Section<T> {
    fn map(handle: OwnedHandle, len: usize, file: Option<File>) -> io::Result<Self> {
        let bytes = len
            .checked_mul(size_of::<T>())
            .filter(|&n| n != 0 && n <= isize::MAX as usize)
            .ok_or(io::ErrorKind::InvalidData)?;
        let view = unsafe { MapViewOfFile(handle.as_raw_handle(), FILE_MAP_READ, 0, 0, bytes) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            view: view.Value.cast(),
            len,
            file,
        })
    }

    pub(super) fn as_slice(&self) -> &[T] {
        // MapViewOfFile is page aligned and checked the exact view size.
        unsafe { std::slice::from_raw_parts(self.view, self.len) }
    }
}

impl<T> Drop for Section<T> {
    fn drop(&mut self) {
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.view.cast_mut().cast(),
            });
        }
    }
}

fn duplicate(handle: RawHandle, process: RawHandle, access: u32) -> io::Result<usize> {
    let mut copy = std::ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle,
            process,
            &mut copy,
            access,
            0,
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(copy as usize)
}

fn section(file: RawHandle, protection: u32, len: usize) -> io::Result<OwnedHandle> {
    let raw = unsafe {
        CreateFileMappingW(
            file,
            std::ptr::null(),
            protection,
            (len >> 32) as u32,
            len as u32,
            std::ptr::null(),
        )
    };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn share_table(words: &[usize]) -> io::Result<Section<usize>> {
    let bytes = size_of_val(words);
    let writable = section(INVALID_HANDLE_VALUE, PAGE_READWRITE, bytes)?;
    let view = unsafe { MapViewOfFile(writable.as_raw_handle(), FILE_MAP_WRITE, 0, 0, bytes) };
    if view.Value.is_null() {
        return Err(io::Error::last_os_error());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(words.as_ptr(), view.Value.cast(), words.len());
        if UnmapViewOfFile(view) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let copy = duplicate(
        writable.as_raw_handle(),
        unsafe { GetCurrentProcess() },
        FILE_MAP_READ,
    )?;
    drop(writable);
    Section::map(
        unsafe { OwnedHandle::from_raw_handle(copy as _) },
        words.len(),
        None,
    )
}

pub(super) fn open(path: &Path) -> Result<FirmwareIndex, String> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let len = file.metadata().map_err(|e| e.to_string())?.len() as usize;
    let mapping: Section<u8> = section(file.as_raw_handle(), PAGE_READONLY, len)
        .and_then(|handle| Section::map(handle, len, Some(file)))
        .map_err(|e| format!("map fsmeta.bin: {e}"))?;
    // Validation reads the whole catalog. Let Windows combine cold page-ins
    // for this first reader. Inherited views do not repeat the prefetch.
    if len >= 1 << 20 {
        use windows_sys::Win32::System::Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY};
        let range = WIN32_MEMORY_RANGE_ENTRY {
            VirtualAddress: mapping.view.cast_mut().cast(),
            NumberOfBytes: len,
        };
        // This is a read-ahead hint only. A failure falls back to page faults.
        unsafe { PrefetchVirtualMemory(GetCurrentProcess(), 1, &range, 0) };
    }
    // This is the sole publication point. Validate every entry, string, and
    // xattr before copying the table into an anonymous read-only section.
    let (data, words) = FsMetaView::new(IndexData::Mapping(mapping))
        .map_err(|e| format!("read fsmeta.bin: {e}"))?
        .into_parts();
    let table = if words.is_empty() {
        IndexData::Local(words)
    } else {
        IndexData::Mapping(share_table(&words).map_err(|e| format!("share fsmeta offsets: {e}"))?)
    };
    FirmwareIndex::from_validated_parts(data, table).map_err(|e| e.to_string())
}

/// Sent only inside the private spawn pipe. Handles are in the target
/// process and are never exposed as guest descriptors or environment values.
#[derive(Serialize, Deserialize)]
pub(crate) struct InheritedIndex {
    misses: Option<String>,
    file: usize,
    data: usize,
    table: usize,
    words: usize,
}

fn identity(file: &File) -> io::Result<(u32, u32, u32, usize)> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
        (info.nFileSizeHigh as usize) << 32 | info.nFileSizeLow as usize,
    ))
}

impl GuestVfs {
    pub(crate) fn duplicate_index(&self, child: RawHandle) -> io::Result<Option<InheritedIndex>> {
        let (IndexData::Mapping(data), IndexData::Mapping(table)) = self.index.backing() else {
            return Ok(None);
        };
        let file = data.file.as_ref().ok_or(io::ErrorKind::InvalidData)?;
        // On partial failure launch_child terminates the unstarted worker,
        // releasing any already-duplicated handles there.
        Ok(Some(InheritedIndex {
            misses: self.misses.as_ref().map(|m| m.name().to_owned()),
            file: duplicate(file.as_raw_handle(), child, FILE_READ_ATTRIBUTES)?,
            data: duplicate(data.handle.as_raw_handle(), child, FILE_MAP_READ)?,
            table: duplicate(table.handle.as_raw_handle(), child, FILE_MAP_READ)?,
            words: table.len,
        }))
    }

    pub(crate) fn open_worker(
        runtime: &Path,
        inherited: Option<InheritedIndex>,
    ) -> Result<Self, String> {
        let Some(index) = inherited else {
            return Self::open(runtime);
        };
        let runtime = std::path::absolute(runtime).map_err(|e| e.to_string())?;
        let misses = index
            .misses
            .as_deref()
            .and_then(super::misses::Misses::open);
        let (data, table) = index
            .attach(&runtime.join("fsmeta.bin"))
            .map_err(|e| format!("inherit fsmeta.bin: {e}"))?;
        let index = FirmwareIndex::from_validated_parts(
            IndexData::Mapping(data),
            IndexData::Mapping(table),
        )
        .map_err(|e| e.to_string())?;
        let mut vfs = Self::with_index(runtime, index)?;
        vfs.misses = misses.map(std::sync::Arc::new);
        Ok(vfs)
    }
}

impl InheritedIndex {
    fn attach(self, path: &Path) -> io::Result<(Section<u8>, Section<usize>)> {
        if [self.file, self.data, self.table]
            .iter()
            .any(|&h| h == 0 || h > u32::MAX as usize)
            || self.file == self.data
            || self.file == self.table
            || self.data == self.table
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // The parent created three distinct owned duplicates in this worker.
        let (file, data, table) = unsafe {
            (
                File::from_raw_handle(self.file as _),
                OwnedHandle::from_raw_handle(self.data as _),
                OwnedHandle::from_raw_handle(self.table as _),
            )
        };
        let id = identity(&file)?;
        if id != identity(&File::open(path)?)? {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok((
            Section::map(data, id.3, Some(file))?,
            Section::map(table, self.words, None)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{FsMetaEntry, FsMetaIndex, S_IFLNK, S_IFREG};

    #[test]
    fn worker_catalog_is_read_only_bound_to_the_file_and_survives_the_parent() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let path = root.path().join("fsmeta.bin");
        let entries = [("/file", S_IFREG, ""), ("/link", S_IFLNK, "file")]
            .map(|(name, mode, target)| FsMetaEntry {
                guest_path: name.to_owned(),
                host_rel_path: String::new(),
                symlink_target: target.to_owned(),
                mode,
                uid: 0,
                gid: 0,
                bsd_flags: 0,
                size: 0,
                xattrs: Default::default(),
            })
            .into();
        let bytes = FsMetaIndex { entries }.to_bytes();
        std::fs::write(&path, &bytes).unwrap();
        // Identical contents and length do not make this the same file.
        std::fs::write(other.path().join("fsmeta.bin"), &bytes).unwrap();
        let parent = GuestVfs::open(root.path()).unwrap();
        let duplicate = |vfs: &GuestVfs| {
            vfs.duplicate_index(unsafe { GetCurrentProcess() })
                .unwrap()
                .unwrap()
        };
        assert!(GuestVfs::open_worker(other.path(), Some(duplicate(&parent))).is_err());
        let handles = duplicate(&parent);
        for raw in [handles.data, handles.table] {
            let view = unsafe { MapViewOfFile(raw as _, FILE_MAP_WRITE, 0, 0, 0) };
            assert!(view.Value.is_null());
        }
        let child = GuestVfs::open_worker(root.path(), Some(handles)).unwrap();
        drop(parent);
        assert!(OpenOptions::new().write(true).open(&path).is_err());
        let worker = GuestVfs::open_worker(root.path(), Some(duplicate(&child))).unwrap();
        drop(child);
        assert_eq!(worker.resolve_path("/", "/link", true).unwrap(), "/file");
        assert_eq!(worker.lookup_fsmeta("/file").unwrap().mode, S_IFREG);
        drop(worker);
        // A fresh open still validates the last record even if no lookup
        // would have touched it during startup.
        std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(GuestVfs::open(root.path()).is_err());
    }
}
