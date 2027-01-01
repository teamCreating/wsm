use std::fs;
use std::path::Path;

use plist::{Dictionary, Value};

use crate::error::Result;

/// Identify a managed Data directory without changing its contents. The open
/// handle denies renames and deletion while the desktop owns the volume. This
/// is independent of the session's exclusive lock and never creates a volume.
#[cfg(windows)]
pub fn pin_data_directory(dir: &Path) -> std::io::Result<(fs::File, String)> {
    use std::io;
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    };
    let handle = fs::File::options()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        != FILE_ATTRIBUTE_DIRECTORY
    {
        return Err(io::Error::other("expected an ordinary Data directory"));
    }
    let key = format!(
        "{:08x}{:08x}{:08x}",
        info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
    );
    Ok((handle, key))
}

#[derive(Debug, Clone)]
pub struct DataInitReport {
    pub created_dirs: usize,
    /// Services disabled by this initialization, excluding existing user settings.
    pub disabled_services: usize,
}

fn create_plist(path: &Path, value: &Value) -> Result<()> {
    match fs::File::create_new(path) {
        Ok(file) => plist::to_writer_xml(file, value)?,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

/// Initialize missing Data volume directories and preferences without replacing
/// guest settings or overriding the firmware's launchd service policy.
pub fn init_data_volume(data_dir: impl AsRef<Path>, board: &str) -> Result<DataInitReport> {
    let data_dir = data_dir.as_ref();

    let subdirs = [
        "private/var/db/launchd.db/com.apple.launchd",
        "private/var/run",
        "private/var/db/timezone",
        "private/var/db/dslocal/nodes/Default/users",
        "private/var/db/dslocal/nodes/Default/groups",
        "private/var/tmp",
        "private/var/log",
        "private/var/folders",
        "private/tmp",
        "Users/wsm/Desktop",
        "Users/wsm/Documents",
        "Users/wsm/Library/Preferences",
        "Library/Preferences",
    ];

    for rel in &subdirs {
        fs::create_dir_all(data_dir.join(rel))?;
    }

    // The prepared-volume manifest requires a readable overrides.plist.
    let launchd_db = data_dir.join("private/var/db/launchd.db/com.apple.launchd");
    let empty = Value::Dictionary(Dictionary::new());
    for name in ["overrides.plist", "disabled.plist"] {
        create_plist(&launchd_db.join(name), &empty)?;
    }

    // Baseline WindowServer preferences (single-plane BGRA8 1920x1080 virtual display)
    let mut ws_prefs = Dictionary::new();
    ws_prefs.insert("WSMTargetBoard".into(), Value::String(board.to_string()));
    ws_prefs.insert("DisplayWidth".into(), Value::Integer(1920.into()));
    ws_prefs.insert("DisplayHeight".into(), Value::Integer(1080.into()));
    ws_prefs.insert("PixelFormat".into(), Value::String("BGRA".into()));
    ws_prefs.insert("EnableMetal".into(), Value::Boolean(false));

    create_plist(
        &data_dir.join("Library/Preferences/com.apple.windowserver.plist"),
        &Value::Dictionary(ws_prefs),
    )?;

    Ok(DataInitReport {
        created_dirs: subdirs.len(),
        disabled_services: 0,
    })
}
