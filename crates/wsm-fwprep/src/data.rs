use std::fs;
use std::path::Path;

use plist::{Dictionary, Value};

use crate::error::Result;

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
