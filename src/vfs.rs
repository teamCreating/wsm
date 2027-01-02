//! Guest Virtual File System (`GuestVfs`) backed by `runtime-out/fsmeta.bin`, `rootfs/`,
//! and writable `Data/` overlay.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use wsm_fwprep::fsmeta::{FsMetaEntry, FsMetaIndex, FsMetaView, normalize_guest_path};
mod mount;
use mount::SETUP_HOME;
pub(crate) use mount::{RamMount, ram_mount_path, session_etc_path};
mod vault;
pub(crate) use vault::{UF_DATAVAULT, vault_ancestor, vault_root};
#[cfg(all(windows, target_arch = "x86_64"))]
mod fsmeta;
#[cfg(all(windows, target_arch = "x86_64"))]
mod wallpaper;
#[cfg(all(windows, target_arch = "x86_64"))]
mod misses;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use fsmeta::InheritedIndex;

// Reject Win32 path aliases, alternate streams and reserved devices.
fn valid_host_segment(seg: &str) -> bool {
    if seg.ends_with(['.', ' ']) || seg.contains(['\\', ':', '\0', '<', '>', '"', '|', '?', '*']) {
        return false;
    }
    let stem = seg.split('.').next().unwrap().trim_end();
    if ["CON", "AUX", "PRN", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return false;
    }
    let Some((prefix, suffix)) = stem.split_at_checked(3) else {
        return true;
    };
    !(prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        || !matches!(suffix, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
}

// A single lookup may need both a checked name and the leaf's attributes.
// Never cache these across calls: the guest can change Data between lookups.
struct CheckedChild {
    path: PathBuf,
    leaf: Leaf,
}

enum Leaf {
    Missing,
    Present(HostMetadata),
    PathOnly,
}

struct HostMetadata {
    is_dir: bool,
    empty_file: bool,
    size: u64,
    birth_time: Option<std::time::SystemTime>,
}

impl HostMetadata {
    fn from_std(md: &fs::Metadata) -> Result<Self, i32> {
        #[cfg(windows)]
        let link = std::os::windows::fs::MetadataExt::file_attributes(md) & 0x400 != 0;
        #[cfg(not(windows))]
        let link = md.is_symlink();
        if link {
            return Err(13);
        }
        Ok(Self {
            is_dir: md.is_dir(),
            empty_file: md.is_file() && md.len() == 0,
            size: md.len(),
            birth_time: md.created().ok(),
        })
    }
}

impl CheckedChild {
    fn existing(self) -> Option<(PathBuf, HostMetadata)> {
        let md = match self.leaf {
            Leaf::Missing => return None,
            Leaf::Present(md) => md,
            Leaf::PathOnly => {
                HostMetadata::from_std(&fs::symlink_metadata(&self.path).ok()?).ok()?
            }
        };
        Some((self.path, md))
    }
}

fn checked_child(root: &Path, rel: &str) -> Result<PathBuf, i32> {
    Ok(checked_child_info(root, rel)?.path)
}

// Firmware links are resolved in guest space. Never follow host links or
// junctions when translating the resulting name into a Windows path.
fn checked_child_info(root: &Path, rel: &str) -> Result<CheckedChild, i32> {
    let mut path = root.to_path_buf();
    let segments = rel.split('/').filter(|s| !s.is_empty());
    for seg in segments.clone() {
        if !valid_host_segment(seg) {
            return Err(13); // EACCES
        }
        path.push(seg);
    }
    #[cfg(windows)]
    if let Some(leaf) = guarded_reparse_attribute(&path) {
        return Ok(CheckedChild { path, leaf: leaf? });
    }

    let mut prefix = root.to_path_buf();
    let mut leaf = Leaf::PathOnly;
    for seg in std::iter::once("").chain(segments) {
        if !seg.is_empty() {
            prefix.push(seg);
        }
        #[cfg(windows)]
        if let Some(link) = reparse_attribute(&prefix) {
            if link {
                return Err(13);
            }
            continue;
        }
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => {
                let md = HostMetadata::from_std(&meta)?;
                if prefix == path {
                    leaf = Leaf::Present(md);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if prefix == path {
                    leaf = Leaf::Missing;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => return Err(20),
            Err(_) => return Err(13),
        }
    }
    Ok(CheckedChild { path, leaf })
}

#[cfg(windows)]
fn guarded_reparse_attribute(path: &Path) -> Option<Result<Leaf, i32>> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use std::sync::OnceLock;
    use windows_sys::Win32::{
        Foundation::{STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND, UNICODE_STRING},
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT},
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
    };

    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root: *mut c_void,
        name: *mut UNICODE_STRING,
        attributes: u32,
        security_descriptor: *mut c_void,
        security_qos: *mut c_void,
    }
    // FILE_NETWORK_OPEN_INFORMATION from ntifs.h, including the logical
    // file size needed to recognize the guest's empty link placeholders.
    #[repr(C)]
    #[derive(Default)]
    struct NetworkOpenInformation {
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        allocation_size: i64,
        end_of_file: i64,
        attributes: u32,
    }
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    const OBJ_DONT_REPARSE: u32 = 0x1000;
    type QueryAttributes =
        unsafe extern "system" fn(*const ObjectAttributes, *mut NetworkOpenInformation) -> i32;
    static QUERY: OnceLock<Option<QueryAttributes>> = OnceLock::new();

    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        || components.any(|part| match part {
            Component::Normal(name) => {
                name.as_encoded_bytes().ends_with(b" ") || name.as_encoded_bytes().ends_with(b".")
            }
            Component::ParentDir | Component::CurDir => true,
            _ => false,
        })
        || !path.is_absolute()
    {
        return None;
    }
    let query = (*QUERY.get_or_init(|| unsafe {
        let ntdll = GetModuleHandleW(windows_sys::core::w!("ntdll.dll"));
        GetProcAddress(ntdll, c"NtQueryFullAttributesFile".as_ptr().cast())
            .map(|proc| std::mem::transmute::<_, QueryAttributes>(proc))
    }))?;
    let mut name = [0u16; 512];
    name[..4].copy_from_slice(&[92, 63, 63, 92]); // Windows NT prefix: \??\
    let mut len = 4;
    for ch in path.as_os_str().encode_wide() {
        if ch == 0 || ch == 47 || len == name.len() - 1 {
            return None;
        }
        name[len] = ch;
        len += 1;
    }
    let mut name = UNICODE_STRING {
        Length: (len * 2) as u16,
        MaximumLength: ((len + 1) * 2) as u16,
        Buffer: name.as_mut_ptr(),
    };
    let attrs = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root: std::ptr::null_mut(),
        name: &mut name,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: std::ptr::null_mut(),
        security_qos: std::ptr::null_mut(),
    };
    let mut info = NetworkOpenInformation::default();
    // Query the full path in one call. Windows returns the leaf's own
    // attributes and rejects intermediate reparses. For other statuses
    // retain the component walk and its path/error semantics.
    match unsafe { query(&attrs, &mut info) } {
        0 if info.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 => Some(Err(13)),
        0 => {
            use std::time::{Duration, UNIX_EPOCH};
            // NT timestamps are in 100 ns intervals since 1601-01-01.
            let ticks = u64::try_from(info.creation_time).ok()?;
            let birth_time = UNIX_EPOCH
                .checked_sub(Duration::from_secs(11_644_473_600))?
                .checked_add(Duration::new(
                    ticks / 10_000_000,
                    (ticks % 10_000_000) as u32 * 100,
                ));
            let is_dir = info.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
            let size = u64::try_from(info.end_of_file).ok()?;
            Some(Ok(Leaf::Present(HostMetadata {
                is_dir,
                empty_file: !is_dir && size == 0,
                size,
                birth_time,
            })))
        }
        // A missing parent is common for dyld-only libraries in the OS
        // cryptex. Avoid walking every prefix again for those misses.
        STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Some(Ok(Leaf::Missing)),
        _ => None,
    }
}

#[cfg(windows)]
fn reparse_attribute(path: &Path) -> Option<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
    };

    // Check each prefix without opening a metadata handle. The attribute is
    // from the link itself. Keep std's long-path and error handling fallback.
    let mut name = [0u16; windows_sys::Win32::Foundation::MAX_PATH as usize];
    for (i, ch) in path.as_os_str().encode_wide().enumerate() {
        if ch == 0 || i == name.len() - 1 {
            return None;
        }
        name[i] = ch;
    }
    let attributes = unsafe { GetFileAttributesW(name.as_ptr()) };
    (attributes != INVALID_FILE_ATTRIBUTES)
        .then_some(attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

pub const GUEST_DEV_ROOTFS: u32 = 0x0100_0001;
pub const GUEST_DEV_DATA: u32 = 0x0100_0002;
pub const GUEST_DEV_DEVFS: u32 = 0x0100_0003;
pub const GUEST_DEV_PREBOOT: u32 = 0x0100_0004;
pub(crate) const GUEST_DEV_RAM: u32 = 0x0100_0005;
pub(crate) const DATA_MOUNT: &str = "/System/Volumes/Data";
const DATA_FIRMLINKS: [&str; 4] = [
    "/Users",
    "/Library/Preferences",
    "/private/tmp",
    "/private/var",
];

fn data_firmlink(path: &str) -> bool {
    DATA_FIRMLINKS.iter().any(|root| {
        path.strip_prefix(root)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
    })
}

fn canonical_data_alias(path: &str) -> &str {
    path.strip_prefix(DATA_MOUNT)
        .filter(|path| data_firmlink(path))
        .unwrap_or(path)
}

pub(crate) fn path_without_firmlink(dev: u32, path: &str) -> String {
    if dev == GUEST_DEV_DATA && data_firmlink(path) {
        format!("{DATA_MOUNT}{path}")
    } else {
        path.to_owned()
    }
}

// The physical mount shows the supported Data subtrees and their parents.
// Its ancestors inside Data have no writable counterpart in the merged tree.
fn data_mount_children(path: &str) -> &'static [&'static str] {
    match path.strip_prefix(DATA_MOUNT) {
        Some("") => &["Library", "Users", "private"],
        Some("/Library") => &["Preferences"],
        Some("/private") => &["tmp", "var"],
        _ => &[],
    }
}

// CarbonCore registers Preboot separately from the System volume, even
// when both directories come from the same extracted firmware index.
fn firmware_device(path: &str) -> u32 {
    if path == "/System/Volumes/Preboot" || path.starts_with("/System/Volumes/Preboot/") {
        GUEST_DEV_PREBOOT
    } else {
        GUEST_DEV_ROOTFS
    }
}

pub const S_IFMT: u16 = 0o170000;
pub const S_IFCHR: u16 = 0o020000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFLNK: u16 = 0o120000;

pub const DT_UNKNOWN: u8 = 0;
pub const DT_CHR: u8 = 2;
pub const DT_DIR: u8 = 4;
pub const DT_REG: u8 = 8;
pub const DT_LNK: u8 = 10;

/// Resolved guest filesystem node metadata.
#[derive(Debug, Clone)]
pub struct GuestStat {
    pub canonical_path: String,
    pub host_path: Option<PathBuf>,
    pub dev: u32,
    pub ino: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub birth_time: Option<std::time::SystemTime>,
    pub bsd_flags: u32,
    pub symlink_target: Option<String>,
}

impl GuestStat {
    /// Use the System device ID for both halves of the merged root. The
    /// physical mount records retain separate device IDs for statfs.
    pub(crate) fn logical_device(&self) -> u32 {
        if self.dev == GUEST_DEV_DATA && data_firmlink(&self.canonical_path) {
            GUEST_DEV_ROOTFS
        } else {
            self.dev
        }
    }
}

#[derive(Debug, Clone)]
pub struct GuestDirEntry {
    pub name: String,
    pub ino: u64,
    pub d_type: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostPath {
    Required,
    Opening,
    MetadataOnly,
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod local;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use local::user_folder;

/// Read-only `rootfs/` + `fsmeta.bin` + writable `Data/` overlay VFS.
pub struct GuestVfs {
    pub runtime_dir: PathBuf,
    pub rootfs_dir: PathBuf,
    pub data_dir: PathBuf,
    mounts_dir: Option<PathBuf>,
    // New, per-boot system configuration files are private to guest root.
    pub(crate) effective_uid: u32,
    pub cache_dir: PathBuf,
    plugin_root: Option<PathBuf>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    login_wallpaper: Option<tempfile::NamedTempFile>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    misses: Option<Arc<misses::Misses>>,
    pub(crate) storage_classes: Vec<String>,
    index: Arc<FirmwareIndex>,
    catalog_time: Option<std::time::SystemTime>,
    /// Read-only installed paths, numbered immediately after the firmware
    /// index so that both names have independent, stable inode identities.
    policy: Arc<[FsMetaEntry]>,
    dyld_views: HashMap<PathBuf, Weak<crate::vm::MappedFile>>,
    localizations: HashMap<String, HashSet<String>>,
    firmware_dirs: HashMap<String, Arc<Vec<GuestDirEntry>>>,
    /// Only dynamic nodes need tables.
    ino_to_path: HashMap<(u32, u64), String>,
    path_to_ino: HashMap<String, (u32, u64)>,
    next_dynamic_ino: u64,
}

type FirmwareIndex = FsMetaView<IndexData<u8>, IndexData<usize>>;

enum IndexData<T> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    Mapping(fsmeta::Section<T>),
    Local(Vec<T>),
}

impl<T> AsRef<[T]> for IndexData<T> {
    fn as_ref(&self) -> &[T] {
        match self {
            #[cfg(all(windows, target_arch = "x86_64"))]
            Self::Mapping(file) => file.as_slice(),
            Self::Local(values) => values,
        }
    }
}

fn local_index(bytes: Vec<u8>) -> Result<FirmwareIndex, String> {
    let (data, offsets) = FsMetaView::new(IndexData::Local(bytes))
        .map_err(|e| format!("read fsmeta.bin: {e}"))?
        .into_parts();
    FirmwareIndex::from_validated_parts(data, IndexData::Local(offsets))
        .map_err(|e| format!("read fsmeta.bin: {e}"))
}

fn empty_index() -> FirmwareIndex {
    local_index(FsMetaIndex { entries: vec![] }.to_bytes()).unwrap()
}

const LIBRARY_DEFAULTS: [&str; 2] = ["/Library/User Pictures", "/Library/User Template"];

fn installed_default_path(path: &str) -> bool {
    path.starts_with("/private/etc")
        || LIBRARY_DEFAULTS.iter().any(|root| {
            path.strip_prefix(root)
                .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
        })
}

// The installer normally populates these trees on Data. ContactsUI enumerates
// the stock pictures and DirectoryTools copies the home skeleton from here.
fn installed_defaults(index: &FirmwareIndex, rootfs: &Path, data: &Path) -> Vec<FsMetaEntry> {
    const TEMPLATE: &str = "/System/Library/Templates/Data";
    let mut entries = Vec::new();
    for installed in LIBRARY_DEFAULTS {
        let source = format!("{TEMPLATE}{installed}");
        let Some(start) = index.find(&source) else {
            continue;
        };
        if !index.get(start).is_some_and(|entry| entry.is_dir())
            || index.find(installed).is_some()
            || !checked_child(rootfs, &installed[1..])
                .is_ok_and(|path| matches!(path.try_exists(), Ok(false)))
        {
            continue;
        }
        let prefix = format!("{source}/");
        for i in start..index.len() {
            let path = index.path(i).unwrap();
            if !path.starts_with(&source) {
                break;
            }
            if i != start && !path.starts_with(&prefix) {
                continue;
            }
            let mut entry = index.get(i).unwrap().clone();
            entry.guest_path = path[TEMPLATE.len()..].to_string();
            if entry.is_dir() {
                entry.host_rel_path.clear();
            }
            entries.push(entry);
        }
    }
    entries.extend(etc_defaults(index, rootfs, data));
    entries.sort_unstable_by(|a, b| a.guest_path.cmp(&b.guest_path));
    entries
}

// Project the installer's PAM policy, CA bundle and default timezone link for a
// fresh system. Keep the original link so the guest can select its zoneinfo
// database and ICU can read the timezone name without scanning every zone.
fn etc_defaults(index: &FirmwareIndex, rootfs: &Path, data: &Path) -> Vec<FsMetaEntry> {
    const TEMPLATE: &str = "/System/Library/Templates/Data";
    const ETC: &str = "/System/Library/Templates/Data/private/etc";
    let Some(start) = index.find(ETC) else {
        return Vec::new();
    };
    let missing = |root: &Path, path: &str| {
        checked_child(root, path).is_ok_and(|p| matches!(p.try_exists(), Ok(false)))
    };
    let installed = !missing(rootfs, "private/etc");
    let mut policy = Vec::new();
    for i in start..index.len() {
        let path = index.path(i).unwrap();
        if !path.starts_with(ETC) {
            break;
        }
        let guest = &path[TEMPLATE.len()..];
        let timezone = guest == "/private/etc/localtime";
        if !(timezone
            || matches!(guest, "/private/etc" | "/private/etc/pam.d" | "/private/etc/ssl" | "/private/etc/ssl/cert.pem")
            || guest.starts_with("/private/etc/pam.d/"))
            || index.find(guest).is_some()
            || (installed && !missing(rootfs, &guest[1..]))
        {
            continue;
        }
        let mut entry = index.get(i).unwrap().clone();
        if timezone
            && (!entry.is_symlink()
                || entry.symlink_target.is_empty()
                || !missing(data, &guest[1..]))
        {
            continue;
        }
        entry.guest_path = guest.to_string();
        // Never let directory fallback expose unrelated template files.
        if entry.is_dir() {
            entry.host_rel_path.clear();
        }
        policy.push(entry);
    }
    policy
}

impl GuestVfs {
    // fsmeta records directory contents but no per-entry timestamps. Use
    // the snapshot's modification time for immutable catalog directories.
    pub(crate) fn directory_mtime(&self, st: &GuestStat) -> Option<std::time::SystemTime> {
        if st.mode & S_IFMT != S_IFDIR {
            return None;
        }
        if st.ino >= 2 && st.ino - 2 < self.index.len() as u64 && st.dev == GUEST_DEV_ROOTFS {
            return self.catalog_time;
        }
        None
    }

    pub fn open(runtime_dir: impl AsRef<Path>) -> Result<Self, String> {
        let runtime_dir = std::path::absolute(runtime_dir.as_ref())
            .map_err(|err| format!("resolve runtime directory: {err}"))?;
        let path = runtime_dir.join("fsmeta.bin");
        let index = if path
            .try_exists()
            .map_err(|e| format!("stat fsmeta.bin: {e}"))?
        {
            #[cfg(all(windows, target_arch = "x86_64"))]
            let index = fsmeta::open(&path)?;
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            let index = local_index(fs::read(&path).map_err(|e| format!("read fsmeta.bin: {e}"))?)?;
            index
        } else {
            empty_index()
        };
        let mut vfs = Self::with_index(runtime_dir, index)?;
        #[cfg(all(windows, target_arch = "x86_64"))]
        if vfs.plugin_root.is_some() && !vfs.index.is_empty() {
            vfs.misses = misses::Misses::new().map(Arc::new);
        }
        Ok(vfs)
    }

    fn with_index(runtime_dir: PathBuf, index: FirmwareIndex) -> Result<Self, String> {
        let rootfs_dir = runtime_dir.join("rootfs");
        // Isolated boot tests can share the immutable firmware while using a
        // separate writable volume for each launchd session and its clients.
        let data_dir = std::env::var_os("WSM_DATA_DIR")
            .filter(|dir| !dir.is_empty())
            .map(std::path::absolute)
            .transpose()
            .map_err(|err| format!("resolve Data directory: {err}"))?
            .unwrap_or_else(|| runtime_dir.join("Data"));
        let cache_dir = runtime_dir.join("cache");
        let policy = installed_defaults(&index, &rootfs_dir, &data_dir);
        let next_dynamic_ino = (index.len() + policy.len()) as u64 + 1_000_000;
        let catalog_time = fs::metadata(runtime_dir.join("fsmeta.bin"))
            .and_then(|m| m.modified())
            .ok();
        let mut vfs = Self {
            runtime_dir,
            rootfs_dir,
            data_dir,
            mounts_dir: std::env::var_os("WSM_MOUNTS_DIR")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
            cache_dir,
            #[cfg(all(windows, target_arch = "x86_64"))]
            login_wallpaper: None,
            #[cfg(all(windows, target_arch = "x86_64"))]
            misses: None,
            effective_uid: u32::MAX,
            storage_classes: Vec::new(),
            plugin_root: std::env::var_os("WSM_REIMS_DLL")
                .map(PathBuf::from)
                .filter(|dll| dll.is_absolute() && crate::system_services_enabled())
                .and_then(|dll| dll.parent().map(Path::to_owned)),
            index: Arc::new(index),
            catalog_time,
            policy: policy.into(),
            dyld_views: HashMap::new(),
            localizations: HashMap::new(),
            firmware_dirs: HashMap::new(),
            ino_to_path: HashMap::new(),
            path_to_ino: HashMap::new(),
            next_dynamic_ino,
        };
        vfs.register_devices();
        Ok(vfs)
    }

    /// Create an empty/synthetic VFS for unit tests (without needing a full IPSW `runtime-out`).
    pub fn empty_at(runtime_dir: impl AsRef<Path>) -> Self {
        let runtime_dir = runtime_dir.as_ref().to_path_buf();
        let mut vfs = Self {
            rootfs_dir: runtime_dir.join("rootfs"),
            data_dir: runtime_dir.join("Data"),
            mounts_dir: None,
            effective_uid: u32::MAX,
            cache_dir: runtime_dir.join("cache"),
            plugin_root: None,
            #[cfg(all(windows, target_arch = "x86_64"))]
            login_wallpaper: None,
            #[cfg(all(windows, target_arch = "x86_64"))]
            misses: None,
            storage_classes: Vec::new(),
            runtime_dir,
            index: Arc::new(empty_index()),
            catalog_time: None,
            policy: Arc::default(),
            dyld_views: HashMap::new(),
            localizations: HashMap::new(),
            firmware_dirs: HashMap::new(),
            ino_to_path: HashMap::new(),
            path_to_ino: HashMap::new(),
            next_dynamic_ino: 1_000_000,
        };
        for dev_path in [
            "/",
            "/dev",
            "/dev/null",
            "/dev/zero",
            "/dev/urandom",
            "/dev/random",
        ] {
            vfs.intern_ino(GUEST_DEV_DEVFS, dev_path);
        }
        vfs
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn for_exec(&self) -> Self {
        // The new Mach-O is loaded from the same prepared volumes. Reuse
        // their validated metadata and reset process-local Data identities.
        let mut vfs = Self {
            runtime_dir: self.runtime_dir.clone(),
            rootfs_dir: self.rootfs_dir.clone(),
            data_dir: self.data_dir.clone(),
            mounts_dir: self.mounts_dir.clone(),
            effective_uid: self.effective_uid,
            cache_dir: self.cache_dir.clone(),
            plugin_root: self.plugin_root.clone(),
            login_wallpaper: None,
            misses: self.misses.clone(),
            index: Arc::clone(&self.index),
            catalog_time: self.catalog_time,
            policy: Arc::clone(&self.policy),
            dyld_views: self.dyld_views.clone(),
            localizations: HashMap::new(),
            firmware_dirs: HashMap::new(),
            storage_classes: Vec::new(),
            ino_to_path: HashMap::new(),
            path_to_ino: HashMap::new(),
            next_dynamic_ino: (self.index.len() + self.policy.len()) as u64 + 1_000_000,
        };
        vfs.register_devices();
        vfs
    }

    fn register_devices(&mut self) {
        for path in ["/dev", "/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
            self.intern_ino(GUEST_DEV_DEVFS, path);
        }
    }

    pub(crate) fn map_dyld_file(&mut self, path: &Path) -> Result<Arc<crate::vm::MappedFile>, String> {
        if let Some(view) = self.dyld_views.get(path).and_then(Weak::upgrade) {
            return Ok(view);
        }
        let view = crate::vm::MappedFile::open_readonly(path)?;
        self.dyld_views.insert(path.to_owned(), Arc::downgrade(&view));
        Ok(view)
    }

    fn root_entry(&self, path: &str) -> Option<(usize, &FsMetaEntry)> {
        if let Some(i) = self.index.find(path) {
            return Some((i, self.index.get(i)?));
        }
        if !installed_default_path(path) {
            return None;
        }
        let i = self
            .policy
            .binary_search_by(|e| e.guest_path.as_str().cmp(path))
            .ok()?;
        Some((self.index.len() + i, &self.policy[i]))
    }

    pub fn intern_ino(&mut self, dev: u32, canonical_path: &str) -> (u32, u64) {
        if dev == firmware_device(canonical_path)
            && let Some((i, _)) = self.root_entry(canonical_path)
        {
            return (dev, i as u64 + 2);
        }
        if let Some(&pair) = self.path_to_ino.get(canonical_path) {
            if pair.0 == dev {
                return pair;
            }
            self.ino_to_path.remove(&pair);
        }
        let ino = self.next_dynamic_ino;
        self.next_dynamic_ino += 1;
        self.path_to_ino
            .insert(canonical_path.to_string(), (dev, ino));
        self.ino_to_path
            .insert((dev, ino), canonical_path.to_string());
        (dev, ino)
    }

    pub fn path_for_dev_ino(&self, dev: u32, ino: u64) -> Option<&str> {
        if matches!(dev, GUEST_DEV_ROOTFS | GUEST_DEV_PREBOOT)
            && let Some(i) = ino.checked_sub(2).and_then(|n| usize::try_from(n).ok())
            && let Some(path) = self.index.path(i).or_else(|| {
                self.policy
                    .get(i - self.index.len())
                    .map(|e| e.guest_path.as_str())
            })
        {
            return (firmware_device(path) == dev && !self.path_to_ino.contains_key(path))
                .then_some(path);
        }
        self.ino_to_path
            .get(&(dev, ino))
            .map(String::as_str)
            .filter(|path| self.check_storage(path).is_ok())
    }

    pub(crate) fn path_for_fsid(&self, dev: u32, ino: u64, real: bool) -> Option<(u32, &str)> {
        if let Some(path) = self.path_for_dev_ino(dev, ino) {
            return Some((dev, path));
        }
        if dev == GUEST_DEV_ROOTFS && !real {
            return self
                .path_for_dev_ino(GUEST_DEV_DATA, ino)
                .filter(|path| data_firmlink(path))
                .map(|path| (GUEST_DEV_DATA, path));
        }
        None
    }

    pub(crate) fn has_persistent_file_ids(&self, dev: u32) -> bool {
        matches!(dev, GUEST_DEV_ROOTFS | GUEST_DEV_PREBOOT) && !self.index.is_empty()
    }

    /// Preserve a surviving descriptor's Data identity across exec. Reserve
    /// even unlinked IDs so a later creation cannot revive a stale descriptor.
    #[cfg(all(windows, target_arch = "x86_64"))]
    pub(crate) fn inherit_data_inode(&mut self, previous: &Self, stat: &GuestStat) {
        if stat.dev != GUEST_DEV_DATA {
            return;
        }
        self.next_dynamic_ino = self.next_dynamic_ino.max(previous.next_dynamic_ino);
        let path = &stat.canonical_path;
        if previous.data_dir != self.data_dir
            || vault_root(path).is_some()
            || previous.path_for_dev_ino(stat.dev, stat.ino) != Some(path.as_str())
        {
            return;
        }
        let id = (stat.dev, stat.ino);
        self.path_to_ino.insert(path.clone(), id);
        self.ino_to_path.insert(id, path.clone());
    }

    /// Update cached Data object identities only after a successful host
    /// rename or unlink, including any previously resolved descendants.
    pub(crate) fn move_data_node(&mut self, from: &str, to: Option<&str>) {
        if let Some(to) = to
            && let Some(replaced) = self.path_to_ino.remove(to)
        {
            self.ino_to_path.remove(&replaced);
        }
        let prefix = format!("{from}/");
        let paths: Vec<_> = self
            .path_to_ino
            .iter()
            .filter(|(p, id)| {
                matches!(id.0, GUEST_DEV_DATA | GUEST_DEV_RAM)
                    && (p.as_str() == from || p.starts_with(&prefix))
            })
            .map(|(p, id)| (p.clone(), *id))
            .collect();
        for (old, id) in paths {
            self.path_to_ino.remove(&old);
            self.ino_to_path.remove(&id);
            if let Some(to) = to {
                let new = format!("{to}{}", &old[from.len()..]);
                self.path_to_ino.insert(new.clone(), id);
                self.ino_to_path.insert(id, new);
            }
        }
    }

    /// Resolve a guest path relative to `cwd`, normalizing `.` / `..` and following up to 32
    /// symlinks (unless `follow_final_symlink == false`, as in `lstat`).
    pub fn resolve_path(
        &self,
        cwd: &str,
        raw_path: &str,
        follow_final_symlink: bool,
    ) -> Result<String, i32> {
        self.resolve_path_checked(cwd, raw_path, follow_final_symlink, false)
    }

    pub(crate) fn resolve_path_checked(
        &self,
        cwd: &str,
        raw_path: &str,
        follow_final_symlink: bool,
        nofollow_any: bool,
    ) -> Result<String, i32> {
        if raw_path.is_empty() {
            return Err(2); // ENOENT
        }
        let mut current = if raw_path.starts_with('/') {
            raw_path.to_string()
        } else if cwd == "/" {
            format!("/{raw_path}")
        } else {
            format!("{cwd}/{raw_path}")
        };

        let mut hops = 0usize;
        loop {
            let mut resolved = String::with_capacity(current.len());
            let mut raw_segs = current.split('/').filter(|s| !s.is_empty()).peekable();
            let mut restarted = false;

            while let Some(seg) = raw_segs.next() {
                if seg == "." {
                    continue;
                }
                if seg == ".." {
                    resolved.truncate(resolved.rfind('/').unwrap_or(0));
                    continue;
                }
                let parent_len = resolved.len();
                resolved.push('/');
                resolved.push_str(seg);
                let lookup = canonical_data_alias(&resolved);
                self.check_storage(lookup)?;
                if !follow_final_symlink && raw_segs.peek().is_none() {
                    continue;
                }
                if let Some(target) = self.read_symlink_direct(lookup) {
                    if nofollow_any {
                        return Err(62); // ELOOP
                    }
                    hops += 1;
                    if hops > 32 {
                        return Err(62); // ELOOP
                    }
                    if target.starts_with('/') {
                        resolved = target;
                    } else {
                        resolved.truncate(parent_len);
                        resolved.push('/');
                        resolved.push_str(&target);
                    }
                    for trailing in raw_segs {
                        resolved.push('/');
                        resolved.push_str(trailing);
                    }
                    current = std::mem::take(&mut resolved);
                    restarted = true;
                    break;
                }
            }

            if !restarted {
                return Ok(if resolved.is_empty() {
                    "/".to_string()
                } else {
                    let canonical = canonical_data_alias(&resolved);
                    if canonical.len() == resolved.len() {
                        resolved
                    } else {
                        canonical.to_owned()
                    }
                });
            }
        }
    }

    // Store a guest link as an empty file plus a named NTFS data stream.
    // Its target is interpreted only by resolve_path, never by Windows.
    pub(crate) fn link_stream(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(":wsm.symlink");
        PathBuf::from(name)
    }

    // Keep guest rwx bits on the Data object. A rename moves the stream
    // along with its contents, without changing any Windows permissions.
    #[cfg(windows)]
    pub(crate) fn mode_stream(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(":wsm.mode");
        PathBuf::from(name)
    }

    #[cfg(windows)]
    pub(crate) fn data_mode(path: &Path, default: u16) -> Result<u16, i32> {
        use std::io::Read;
        let mut file = match fs::File::open(Self::mode_stream(path)) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(default),
            Err(_) => return Err(13),
        };
        let mut bytes = [0; 2];
        file.read_exact(&mut bytes).map_err(|_| 5)?;
        // File type and special bits never come from the guest stream.
        Ok((default & S_IFMT) | (u16::from_le_bytes(bytes) & 0o777))
    }

    fn data_link(&self, canonical: &str) -> Option<String> {
        let (path, md) = self.visible_overlay(canonical)?;
        if !md.empty_file {
            return None;
        }
        Self::data_link_target(&path)
    }

    fn data_link_target(path: &Path) -> Option<String> {
        use std::io::Read;
        let stream = fs::File::open(Self::link_stream(path)).ok()?;
        let mut target = String::new();
        // Read one byte past the limit to distinguish a long target from
        // an exact 1024-byte one without a second lookup of the stream.
        stream.take(1025).read_to_string(&mut target).ok()?;
        (1..=1024).contains(&target.len()).then_some(target)
    }

    fn read_symlink_direct(&self, canonical_path: &str) -> Option<String> {
        if let Some(target) = self.data_link(canonical_path) {
            return Some(target);
        }
        if vault_root(canonical_path).is_some() {
            return None;
        }
        // Built-in macOS firmlink/symlink aliases when fsmeta doesn't list them
        match canonical_path {
            #[cfg(all(windows, target_arch = "x86_64"))]
            wallpaper::SELECTOR if self.login_wallpaper.is_some() => {
                return None;
            }
            // SetupAssistant resolves installed-system paths through the
            // Data volume role. Keep all resolution in the guest namespace.
            "/.resolve/33" if self.index.find(canonical_path).is_none() => {
                return Some("..".to_string());
            }
            "/var" => {
                if let Some(e) = self.index.lookup("/var")
                    && e.is_symlink()
                {
                    return Some(e.symlink_target.clone());
                }
                return Some("private/var".to_string());
            }
            "/tmp" => {
                if let Some(e) = self.index.lookup("/tmp")
                    && e.is_symlink()
                {
                    return Some(e.symlink_target.clone());
                }
                return Some("private/tmp".to_string());
            }
            "/etc" => {
                if let Some(e) = self.index.lookup("/etc")
                    && e.is_symlink()
                {
                    return Some(e.symlink_target.clone());
                }
                return Some("private/etc".to_string());
            }
            _ => {}
        }
        // resolve_path already collapses separators and dot components.
        let normalized;
        let lookup = if canonical_path.trim_end().len() == canonical_path.len() {
            canonical_path
        } else {
            normalized = normalize_guest_path(canonical_path);
            &normalized
        };
        if !installed_default_path(lookup) {
            return self.index.symlink_target(lookup).map(str::to_owned);
        }
        let (_, entry) = self.root_entry(lookup)?;
        (entry.is_symlink() && !entry.symlink_target.is_empty())
            .then(|| entry.symlink_target.clone())
    }

    /// Map writable guest paths (`/private/var/...`, `/private/tmp/...`, `/Users/...`, `/Library/Preferences/...`) to `Data/...`.
    pub fn data_overlay_host_path(&self, canonical_path: &str) -> Option<PathBuf> {
        Some(self.data_overlay_child(canonical_path)?.path)
    }

    // Lookup sees the covered directory of MNT_UNION mounts. Creation and
    // mutation continue to resolve exclusively into the upper volume.
    fn visible_overlay(&self, path: &str) -> Option<(PathBuf, HostMetadata)> {
        let path = canonical_data_alias(path);
        let upper = self.data_overlay_child(path)?;
        if let Some(node) = upper.existing() {
            return Some(node);
        }
        if !ram_mount_path(path) {
            return None;
        }
        let mount = self.ram_mount()?;
        if mount.path != SETUP_HOME || mount.flags & 0x20 == 0 || !mount.contains(path) {
            return None;
        }
        checked_child_info(&self.data_dir, &path[1..])
            .ok()?
            .existing()
    }

    fn data_overlay_child(&self, canonical_path: &str) -> Option<CheckedChild> {
        let canonical_path = canonical_data_alias(canonical_path);
        if let Some(base) = self.mounts_dir.as_ref() {
            if session_etc_path(canonical_path) {
                // A volatile upper layer for new files only. Do not mask
                // installed names, redirect PAM policy or write to rootfs.
                if self.effective_uid != 0
                    || self.root_entry(canonical_path).is_some()
                    || checked_child_info(&self.rootfs_dir, &canonical_path[1..])
                        .ok()?
                        .existing()
                        .is_some()
                {
                    return None;
                }
                return checked_child_info(base, canonical_path.strip_prefix("/private/")?).ok();
            }
            if ram_mount_path(canonical_path)
                && let Some(m) = self.ram_mount()
                && let Some(s) = canonical_path.strip_prefix(&m.path)
                && (s.is_empty() || s.starts_with('/'))
            {
                let uuid = wsm_fwprep::cache::dsc::format_uuid(&m.uuid);
                return checked_child_info(base, &format!("{uuid}{s}")).ok();
            }
            if canonical_path == "/Volumes" || canonical_path.starts_with("/Volumes/") {
                return checked_child_info(base, &canonical_path[1..]).ok();
            }
        }
        if let Some(root) = vault_root(canonical_path) {
            self.check_storage(canonical_path).ok()?;
            return Some(CheckedChild {
                path: self.vault_host(root, canonical_path).ok()?,
                leaf: Leaf::PathOnly,
            });
        }
        data_firmlink(canonical_path)
            .then(|| checked_child_info(&self.data_dir, &canonical_path[1..]).ok())
            .flatten()
    }

    pub fn stat(
        &mut self,
        cwd: &str,
        raw_path: &str,
        follow_symlink: bool,
    ) -> Result<GuestStat, i32> {
        let canonical = self.resolve_path(cwd, raw_path, follow_symlink)?;
        self.stat_canonical(&canonical)
    }

    pub fn stat_canonical(&mut self, canonical: &str) -> Result<GuestStat, i32> {
        self.stat_with_host(canonical, HostPath::Required)
    }

    pub(crate) fn stat_for_open(&mut self, canonical: &str) -> Result<GuestStat, i32> {
        self.stat_with_host(canonical, HostPath::Opening)
    }

    pub(crate) fn stat_metadata(
        &mut self,
        cwd: &str,
        path: &str,
        follow_symlink: bool,
    ) -> Result<GuestStat, i32> {
        let canonical = self.resolve_path(cwd, path, follow_symlink)?;
        self.stat_canonical_metadata(&canonical)
    }

    pub(crate) fn stat_canonical_metadata(&mut self, canonical: &str) -> Result<GuestStat, i32> {
        self.stat_with_host(canonical, HostPath::MetadataOnly)
    }

    fn missing_firmware_localization(&mut self, path: &str) -> bool {
        let Some((parent, name)) = path.rsplit_once('/') else {
            return false;
        };
        let Some(locale) = name.strip_suffix(".lproj") else {
            return false;
        };
        if !locale.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            || locale.is_empty()
            || !valid_host_segment(name)
            || !parent.contains("/Resources")
            || !path.starts_with("/System/")
            || self.index.is_empty()
        {
            return false;
        }
        if let Some(names) = self.localizations.get(parent) {
            return !names.contains(&name.to_ascii_lowercase());
        }
        // CFBundle tries every locale in multiple resource directories. The
        // prepared System tree is immutable during a worker's lifetime. Read
        // each directory once, including host names absent from fsmeta.
        let Ok(dir) = checked_child(&self.rootfs_dir, parent.trim_start_matches('/')) else {
            return false;
        };
        let names = match fs::read_dir(dir) {
            Ok(entries) => {
                let mut names = HashSet::new();
                for entry in entries {
                    let Ok(entry) = entry else { return false };
                    let entry = entry.file_name();
                    // Delegate Unicode case folding to Windows when needed.
                    let Some(entry) = entry.to_str().filter(|s| s.is_ascii()) else {
                        return false;
                    };
                    names.insert(entry.to_ascii_lowercase());
                }
                names
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
            Err(_) => return false,
        };
        let missing = !names.contains(&name.to_ascii_lowercase());
        if self.localizations.len() < 4096 {
            self.localizations.insert(parent.to_owned(), names);
        }
        missing
    }

    fn stat_with_host(&mut self, canonical: &str, host: HostPath) -> Result<GuestStat, i32> {
        let normalized = normalize_guest_path(canonical);
        let alias = canonical_data_alias(&normalized);
        let canonical = if alias.len() == normalized.len() {
            normalized
        } else {
            alias.to_owned()
        };
        self.check_storage(&canonical)?;

        // 1. Virtual `/dev/*` nodes
        if canonical == "/dev" {
            let (dev, ino) = self.intern_ino(GUEST_DEV_DEVFS, "/dev");
            return Ok(GuestStat {
                canonical_path: canonical,
                host_path: None,
                dev,
                ino,
                mode: S_IFDIR | 0o555,
                uid: 0,
                gid: 0,
                size: 0,
                birth_time: None,
                bsd_flags: 0,
                symlink_target: None,
            });
        }
        if matches!(
            canonical.as_str(),
            "/dev/null"
                | "/dev/zero"
                | "/dev/urandom"
                | "/dev/random"
                | "/dev/tty"
                | "/dev/fsevents"
                | "/dev/console"
        ) {
            let permissions = if canonical == "/dev/fsevents" {
                0o644
            } else {
                0o666
            };
            let (dev, ino) = self.intern_ino(GUEST_DEV_DEVFS, &canonical);
            return Ok(GuestStat {
                canonical_path: canonical,
                host_path: None,
                dev,
                ino,
                mode: S_IFCHR | permissions,
                uid: 0,
                gid: 0,
                size: 0,
                birth_time: None,
                bsd_flags: 0,
                symlink_target: None,
            });
        }

        // 2. Check writable Data/ overlay first
        if !data_mount_children(&canonical).is_empty() {
            let (dev, ino) = self.intern_ino(GUEST_DEV_DATA, &canonical);
            return Ok(GuestStat {
                dev,
                ino,
                canonical_path: canonical,
                host_path: None,
                mode: S_IFDIR | 0o555,
                uid: 0,
                gid: 0,
                size: 0,
                birth_time: None,
                bsd_flags: 0,
                symlink_target: None,
            });
        }
        if let Some((host_p, md)) = self.visible_overlay(&canonical) {
            let (dev, ino) = self.intern_ino(self.overlay_device(&canonical), &canonical);
            let target = if md.empty_file {
                Self::data_link_target(&host_p)
            } else {
                None
            };
            #[cfg(all(windows, target_arch = "x86_64"))]
            let (uid, gid) = self.data_owner(&canonical, &host_p)?;
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            let (uid, gid) = (0, 0);
            let mode = if target.is_some() {
                S_IFLNK | 0o777
            } else if md.is_dir {
                // Match the installed Data template for private containers
                // and the shared parent of per-user trust databases.
                S_IFDIR
                    | match canonical.as_str() {
                        "/private/var/root/Library/Containers"
                        | "/private/var/root/Library/Group Containers" => 0o700,
                        "/private/var/setup/Library/Containers"
                        | "/private/var/setup/Library/Group Containers"
                            if uid == 248 =>
                        {
                            0o700
                        }
                        path if uid >= 501
                            && path
                                .strip_prefix("/Users/")
                                .and_then(|rest| rest.split_once('/'))
                                .is_some_and(|(_, path)| {
                                    matches!(
                                        path,
                                        "Library/Containers" | "Library/Group Containers"
                                    )
                                }) =>
                        {
                            0o700
                        }
                        "/private/var/protected/trustd/private" => 0o777,
                        _ => 0o755,
                    }
            } else {
                S_IFREG | 0o644
            };
            #[cfg(windows)]
            let mode = Self::data_mode(&host_p, mode)?;
            let bsd_flags = self.vault_flags(&canonical)?;
            return Ok(GuestStat {
                canonical_path: canonical,
                host_path: Some(host_p),
                dev,
                ino,
                mode,
                uid,
                gid,
                size: target.as_ref().map_or(md.size, |s| s.len() as u64),
                birth_time: md.birth_time,
                bsd_flags,
                symlink_target: target,
            });
        }

        if vault_root(&canonical).is_some() {
            return Err(2);
        }

        // 3. Check `fsmeta.bin` index
        if let Some((i, entry)) = self.root_entry(&canonical) {
            #[cfg(all(windows, target_arch = "x86_64"))]
            if canonical == wallpaper::SELECTOR && let Some(file) = &self.login_wallpaper {
                return Ok(GuestStat {
                    dev: firmware_device(&canonical),
                    canonical_path: canonical,
                    host_path: Some(file.path().to_owned()),
                    ino: i as u64 + 2,
                    mode: S_IFREG | 0o444,
                    uid: entry.uid,
                    gid: entry.gid,
                    size: file.as_file().metadata().map_err(|_| 5)?.len(),
                    birth_time: None,
                    bsd_flags: entry.bsd_flags as u32,
                    symlink_target: None,
                });
            }
            // Attributes are served from the immutable firmware index. Only
            // callers that access a host object need a checked host path. An
            // indexed directory descriptor initially represents its catalog.
            let host_path = if host == HostPath::MetadataOnly
                || (host == HostPath::Opening && entry.mode & S_IFMT == S_IFDIR)
            {
                None
            } else if entry.host_rel_path.is_empty() {
                if canonical == "/" {
                    Some(self.rootfs_dir.clone())
                } else {
                    None
                }
            } else {
                Some(checked_child(&self.rootfs_dir, &entry.host_rel_path)?)
            };
            return Ok(GuestStat {
                dev: firmware_device(&canonical),
                canonical_path: canonical,
                host_path,
                ino: i as u64 + 2,
                mode: entry.mode,
                uid: entry.uid,
                gid: entry.gid,
                size: entry.size,
                birth_time: None,
                bsd_flags: entry.bsd_flags as u32,
                symlink_target: if entry.is_symlink() {
                    Some(entry.symlink_target.clone())
                } else {
                    None
                },
            });
        }

        // 4. Direct host fallback inside `rootfs/` (for files present on disk without fsmeta entry)
        let rel = canonical.trim_start_matches('/');
        let direct = if self.missing_firmware_localization(&canonical) {
            None
        } else if let Some(parent) = &self.plugin_root
            && (canonical == "/Library/GPUBundles"
                || canonical == "/Library/GPUBundles/reims-graphics.bundle"
                || canonical.starts_with("/Library/GPUBundles/reims-graphics.bundle/"))
        {
            // The host bridge and its guest Metal plugin are built together.
            // Keep the prepared System and writable Data volumes unchanged.
            Some(checked_child_info(
                parent,
                canonical.trim_start_matches("/Library/"),
            )?)
        } else {
            #[cfg(all(windows, target_arch = "x86_64"))]
            let result = match &self.misses {
                Some(misses) => misses.check(&self.rootfs_dir, rel)?,
                None => Some(checked_child_info(&self.rootfs_dir, rel)?),
            };
            #[cfg(not(all(windows, target_arch = "x86_64")))]
            let result = Some(checked_child_info(&self.rootfs_dir, rel)?);
            result
        };
        if let Some((direct, md)) = direct.and_then(CheckedChild::existing) {
            let (dev, ino) = self.intern_ino(firmware_device(&canonical), &canonical);
            let mode = if md.is_dir {
                S_IFDIR | 0o755
            } else {
                S_IFREG | 0o755
            };
            return Ok(GuestStat {
                canonical_path: canonical,
                host_path: Some(direct),
                dev,
                ino,
                mode,
                uid: 0,
                gid: 0,
                size: md.size,
                birth_time: None,
                bsd_flags: 0,
                symlink_target: None,
            });
        }

        // The OS cryptex supplies additional libraries at the System volume's
        // install names, including loginwindow's libLaunchServicesSupport.
        if canonical.starts_with("/usr/lib/") || canonical.starts_with("/System/Library/") {
            // The alias name cannot enumerate the cryptex entries directly.
            let host = if host == HostPath::Opening { HostPath::Required } else { host };
            let mut st = self.stat_with_host(&format!("/System/Cryptexes/OS{canonical}"), host)?;
            st.canonical_path = canonical;
            return Ok(st);
        }
        Err(2) // ENOENT
    }

    pub fn lookup_fsmeta(&self, canonical_path: &str) -> Option<&FsMetaEntry> {
        self.root_entry(&normalize_guest_path(canonical_path))
            .map(|(_, e)| e)
    }

    pub fn read_dir(&mut self, canonical_dir: &str) -> Result<Vec<GuestDirEntry>, i32> {
        let st = self.stat_canonical(canonical_dir)?;
        self.read_dir_from_stat(&st).map(Arc::unwrap_or_clone)
    }

    pub(crate) fn read_dir_from_stat(
        &mut self,
        st: &GuestStat,
    ) -> Result<Arc<Vec<GuestDirEntry>>, i32> {
        let dir = &st.canonical_path;
        if (st.mode & S_IFMT) != S_IFDIR {
            return Err(20); // ENOTDIR
        }
        let immutable = st.dev == GUEST_DEV_ROOTFS && dir.starts_with("/System/Library/");
        if immutable && let Some(entries) = self.firmware_dirs.get(dir) {
            return Ok(Arc::clone(entries));
        }

        let mut entries: BTreeMap<String, GuestDirEntry> = BTreeMap::new();
        entries.insert(
            ".".to_string(),
            GuestDirEntry {
                name: ".".to_string(),
                ino: st.ino,
                d_type: DT_DIR,
            },
        );
        let parent = parent_of(&dir).to_string();
        let parent_ino = self
            .stat_canonical_metadata(&parent)
            .map(|p| p.ino)
            .unwrap_or(st.ino);
        entries.insert(
            "..".to_string(),
            GuestDirEntry {
                name: "..".to_string(),
                ino: parent_ino,
                d_type: DT_DIR,
            },
        );

        // 1. Enumerate the sorted prefix range. Skip nested subtrees as
        // contiguous runs, so listing / doesn't visit every firmware file.
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        let items = &self.index;
        let mut idx = items.partition_point(0, |path| path <= prefix.as_str());
        while let Some(path) = items.path(idx).filter(|_| vault_root(&dir).is_none()) {
            let Some(name) = path.strip_prefix(&prefix) else {
                break;
            };
            if let Some(slash) = name.find('/') {
                let subtree = &path[..prefix.len() + slash + 1];
                idx = items.partition_point(idx, |child| child.starts_with(subtree));
                continue;
            }
            let name = name.to_string();
            let (_, ino) = self
                .path_to_ino
                .get(path)
                .copied()
                .unwrap_or((GUEST_DEV_ROOTFS, idx as u64 + 2));
            let d_type = mode_to_dtype(items.get(idx).unwrap().mode);
            entries.insert(name.clone(), GuestDirEntry { name, ino, d_type });
            idx += 1;
        }

        // Only reuse listings constructed entirely from indexed directory
        // children. Fallback walks retain their host validation on every open.
        let indexed = entries.len() > 2;
        let mount_entries: &[&str] = match dir.as_str() {
            "/" => &["Users"],
            "/Library" => &["Preferences"],
            "/private" => &["tmp", "var"],
            "/System/Volumes" => &["Data"],
            _ => data_mount_children(&dir),
        };

        // 2. Fallback / overlay entries from host Data/ or rootfs/ directory
        let mut scan_dirs = Vec::new();
        let overlay = if st.dev == GUEST_DEV_DATA && st.host_path.is_some() {
            st.host_path.clone()
        } else {
            self.data_overlay_host_path(dir)
        };
        // MNT_UNION exposes entries of the covered directory as well.
        if st.dev == GUEST_DEV_RAM
            && let Some(m) = self.ram_mount()
            && m.flags & 0x20 != 0
            && m.path == SETUP_HOME
            && let Ok(lower) = checked_child_info(&self.data_dir, &dir[1..])
            && let Some((path, md)) = lower.existing()
            && md.is_dir
        {
            scan_dirs.push((GUEST_DEV_DATA, path));
        }
        if let Some(overlay_dir) = overlay
            && overlay_dir.is_dir()
        {
            scan_dirs.push((GUEST_DEV_DATA, overlay_dir));
        }
        if (entries.len() <= 2 || dir == "/private/etc/pam.d")
            && !(self.plugin_root.is_some() && dir == "/Library/GPUBundles")
            && matches!(st.dev, GUEST_DEV_ROOTFS | GUEST_DEV_PREBOOT)
        {
            let host_dir = match &st.host_path {
                Some(path) => Some(path.clone()),
                None => self.stat_canonical(dir)?.host_path,
            };
            if let Some(host_dir) = host_dir.filter(|path| path.is_dir()) {
                scan_dirs.push((st.dev, host_dir));
            }
        }

        if dir == "/private/etc"
            && self.effective_uid == 0
            && let Some(base) = &self.mounts_dir
            && let Ok(etc) = checked_child(base, "etc")
        {
            scan_dirs.push((GUEST_DEV_DATA, etc));
        }
        for (dev, host_dir) in scan_dirs {
            if let Ok(rd) = fs::read_dir(host_dir) {
                for item in rd.flatten() {
                    let name = item.file_name().to_string_lossy().into_owned();
                    if dev != GUEST_DEV_DATA
                        && (entries.contains_key(&name) || mount_entries.contains(&name.as_str()))
                    {
                        continue;
                    }
                    let child_guest = if dir == "/" {
                        format!("/{name}")
                    } else {
                        format!("{dir}/{name}")
                    };
                    if vault_root(&child_guest) == Some(&child_guest) {
                        continue;
                    }
                    if dir == "/private/etc"
                        && dev == GUEST_DEV_DATA
                        && self.data_overlay_child(&child_guest).is_none()
                    {
                        continue;
                    }
                    let child_dev = if dev == GUEST_DEV_DATA {
                        self.overlay_device(&child_guest)
                    } else {
                        firmware_device(&child_guest)
                    };
                    let (_, ino) = self.intern_ino(child_dev, &child_guest);
                    let d_type = item
                        .file_type()
                        .ok()
                        .map(|ft| {
                            if ft.is_dir() {
                                DT_DIR
                            } else if ft.is_symlink() || self.data_link(&child_guest).is_some() {
                                DT_LNK
                            } else {
                                DT_REG
                            }
                        })
                        .unwrap_or(DT_UNKNOWN);
                    entries.insert(name.clone(), GuestDirEntry { name, ino, d_type });
                }
            }
        }

        if dir == "/private" || dir == "/Library" || installed_default_path(dir) {
            let start = self.policy.partition_point(|e| e.guest_path < prefix);
            for (i, entry) in self.policy.iter().enumerate().skip(start) {
                let Some(name) = entry.guest_path.strip_prefix(&prefix) else {
                    break;
                };
                if !name.contains('/') {
                    entries.entry(name.into()).or_insert_with(|| GuestDirEntry {
                        name: name.into(),
                        ino: (self.index.len() + i) as u64 + 2,
                        d_type: mode_to_dtype(entry.mode),
                    });
                }
            }
        }
        for &name in mount_entries {
            let path = format!("{}/{name}", dir.trim_end_matches('/'));
            if let Ok(child) = self.stat_canonical(&path)
                && (child.dev == GUEST_DEV_DATA || data_mount_children(&dir).is_empty())
            {
                entries.insert(
                    name.to_owned(),
                    GuestDirEntry {
                        name: name.to_owned(),
                        ino: child.ino,
                        d_type: mode_to_dtype(child.mode),
                    },
                );
            }
        }
        self.enumerate_vaults(&dir, &mut entries);
        if self.plugin_root.is_some() {
            let child = match dir.as_str() {
                "/Library" => Some("GPUBundles"),
                "/Library/GPUBundles" => Some("reims-graphics.bundle"),
                _ => None,
            };
            if let Some(name) = child
                && let Ok(child) = self.stat_canonical(&format!("{dir}/{name}"))
            {
                entries
                    .entry(name.to_string())
                    .or_insert_with(|| GuestDirEntry {
                        name: name.to_string(),
                        ino: child.ino,
                        d_type: mode_to_dtype(child.mode),
                    });
            }
        }
        let entries = Arc::new(entries.into_values().collect());
        if immutable && indexed && self.firmware_dirs.len() < 4096 {
            self.firmware_dirs.insert(dir.clone(), Arc::clone(&entries));
        }
        Ok(entries)
    }
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(idx) => &path[..idx],
    }
}

fn mode_to_dtype(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFDIR => DT_DIR,
        S_IFREG => DT_REG,
        S_IFLNK => DT_LNK,
        S_IFCHR => DT_CHR,
        _ => DT_UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn session_etc_is_shared_by_root_workers_without_shadowing_installed_files() {
        let root = tempfile::tempdir().unwrap();
        let mounts = tempfile::tempdir().unwrap();
        let mut creator = GuestVfs::empty_at(root.path());
        creator.mounts_dir = Some(mounts.path().to_owned());
        creator.effective_uid = 0;
        let installed = creator.rootfs_dir.join("private/etc");
        fs::create_dir_all(&installed).unwrap();
        fs::write(installed.join("policy"), b"installed").unwrap();
        fs::create_dir(mounts.path().join("etc")).unwrap();
        for name in ["policy", "pam.d/other", "new:stream", "..", "AUX"] {
            let path = format!("/private/etc/{name}");
            assert!(creator.data_overlay_host_path(&path).is_none());
        }
        let mut reader = creator.for_exec();
        let path = creator.resolve_path("/", "/etc/test.conf", true).unwrap();
        let host = creator.data_overlay_host_path(&path).unwrap();
        fs::write(&host, b"session").unwrap();
        assert_eq!(reader.stat("/", "/etc/test.conf", true).unwrap().size, 7);
        let listed = |vfs: &mut GuestVfs| {
            vfs.read_dir("/private/etc")
                .unwrap()
                .iter()
                .any(|e| e.name == "test.conf")
        };
        assert!(listed(&mut reader));
        reader.effective_uid = 501;
        assert!(!listed(&mut reader));
        assert_eq!(reader.stat("/", "/etc/test.conf", true).unwrap_err(), 2);
        assert!(reader.data_overlay_host_path(&path).is_none());
        assert_eq!(reader.stat("/", "/etc/policy", true).unwrap().size, 9);
        assert!(!creator.data_dir.exists());
        drop(mounts);
        assert_eq!(creator.stat_canonical(&path).unwrap_err(), 2);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn ram_mount_is_shared_only_inside_one_desktop_session() {
        let root = tempfile::tempdir().unwrap();
        let mut vfs = GuestVfs::empty_at(root.path());
        let mounts = tempfile::tempdir().unwrap();
        fs::create_dir_all(mounts.path().join("Volumes/Temp")).unwrap();
        vfs.mounts_dir = Some(mounts.path().to_owned());
        let mut other = vfs.for_exec();
        let mut mount = RamMount {
            path: "/Volumes/../Data".into(),
            name: "Test".into(),
            uuid: [7; 16],
            flags: 0,
            used: 4096,
        };
        assert_eq!(vfs.mount_ram(&mount), Err(22));
        mount.path = "/Volumes/Temp".into();
        assert_eq!(
            other.stat_canonical(&mount.path).unwrap().dev,
            GUEST_DEV_DATA
        );
        vfs.mount_ram(&mount).unwrap();
        assert_eq!(other.mount_ram(&mount), Err(16));
        let file = "/Volumes/Temp/file";
        fs::write(vfs.data_overlay_host_path(file).unwrap(), b"contents").unwrap();
        assert_eq!(other.stat_canonical(file).unwrap().dev, GUEST_DEV_RAM);
        assert_eq!(
            other.stat_canonical(&mount.path).unwrap().dev,
            GUEST_DEV_RAM
        );
        assert_eq!(other.overlay_device("/Volumes/Temp 2"), GUEST_DEV_DATA);
        assert!(!vfs.data_dir.exists());
        assert!(
            GuestVfs::empty_at(root.path())
                .data_overlay_host_path(file)
                .is_none()
        );
        other.unmount_ram(&mount.path).unwrap();
        assert_eq!(vfs.stat_canonical(file).unwrap_err(), 2);
        vfs.mount_ram(&mount).unwrap();
        assert_eq!(
            fs::read(other.data_overlay_host_path(file).unwrap()).unwrap(),
            b"contents"
        );
        vfs.unmount_ram(&mount.path).unwrap();
        mount.path = SETUP_HOME.into();
        mount.flags = 0x0830_0038;
        let lower = vfs.data_dir.join("private/var/setup");
        fs::create_dir_all(&lower).unwrap();
        fs::write(lower.join("covered"), b"lower").unwrap();
        other.mount_ram(&mount).unwrap();
        let covered = "/private/var/setup/covered";
        assert_eq!(vfs.stat_canonical(covered).unwrap().size, 5);
        assert_eq!(
            vfs.stat_canonical("/private/var/setup/file").unwrap().size,
            8
        );
        fs::write(vfs.data_overlay_host_path(covered).unwrap(), b"temporary").unwrap();
        assert_eq!(other.stat_canonical(covered).unwrap().size, 9);
        other.unmount_ram(&mount.path).unwrap();
        assert_eq!(fs::read(lower.join("covered")).unwrap(), b"lower");
        assert_eq!(
            vfs.stat_canonical("/private/var/setup/file").unwrap_err(),
            2
        );
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn checked_data_lookups_observe_creation_and_link_changes() {
        let root = tempfile::tempdir().unwrap();
        let mut vfs = GuestVfs::empty_at(root.path());
        let guest = "/private/tmp/link";
        let path = vfs.data_overlay_host_path(guest).unwrap();
        assert_eq!(vfs.stat("/", guest, true).unwrap_err(), 2);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert_eq!(vfs.data_overlay_host_path(guest), Some(path.clone()));
        assert_eq!(vfs.stat("/", guest, true).unwrap_err(), 2);
        assert!(
            vfs.data_overlay_host_path("/private/tmp/missing/../file")
                .is_none()
        );

        let target = path.with_file_name("target");
        fs::write(&target, b"hello").unwrap();
        fs::write(&path, []).unwrap();
        let stream = GuestVfs::link_stream(&path);
        assert_eq!(vfs.stat("/", guest, false).unwrap().mode & S_IFMT, S_IFREG);
        fs::write(&stream, "target").unwrap();
        let link = vfs.stat("/", guest, false).unwrap();
        assert_eq!(link.mode & S_IFMT, S_IFLNK);
        assert_eq!(link.symlink_target.as_deref(), Some("target"));
        assert_eq!(link.size, 6);
        let followed = vfs.stat("/", guest, true).unwrap();
        assert_eq!(followed.canonical_path, "/private/tmp/target");
        assert_eq!(followed.size, 5);
        assert_eq!(
            followed.birth_time,
            fs::metadata(&target).unwrap().created().ok()
        );

        for len in [0, 1024, 1025] {
            fs::write(&stream, "x".repeat(len)).unwrap();
            assert_eq!(vfs.data_link(guest).is_some(), len == 1024);
        }
        fs::write(&stream, "target").unwrap();
        fs::write(&path, b"regular file").unwrap();
        assert!(vfs.data_link(guest).is_none());
        assert_eq!(vfs.stat("/", guest, true).unwrap().canonical_path, guest);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn checked_child_rejects_host_links_even_before_missing_descendants() {
        use std::os::windows::fs::symlink_dir;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("file"), b"outside").unwrap();
        let link = root.path().join("redirect");
        // Some Windows test accounts lack SeCreateSymbolicLinkPrivilege.
        if let Err(e) = symlink_dir(outside.path(), &link) {
            if e.raw_os_error() == Some(1314) {
                return;
            }
            panic!("create test directory link: {e}");
        }
        for rel in ["redirect", "redirect/file", "redirect/missing"] {
            assert_eq!(checked_child(root.path(), rel), Err(13));
        }
        assert_eq!(checked_child(&link, "missing"), Err(13));
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn data_home_uses_local_owner_only_with_an_exact_record() {
        use plist::{Dictionary, Value};
        let root = tempfile::tempdir().unwrap();
        let mut vfs = GuestVfs::empty_at(root.path());
        let users = vfs
            .data_dir
            .join("private/var/db/dslocal/nodes/Default/users");
        fs::create_dir_all(&users).unwrap();
        for dir in [
            "Users/lee/Library",
            "Users/lee2",
            "Users/Shared",
            "private/var/tmp",
        ] {
            fs::create_dir_all(vfs.data_dir.join(dir)).unwrap();
        }
        fs::write(vfs.data_dir.join("Users/lee/Library/prefs"), b"data").unwrap();
        let write = |file: &str, name: &str, home: &str, uid: &str, gid: &str| {
            let mut record = Dictionary::new();
            for (key, value) in [("name", name), ("home", home), ("uid", uid), ("gid", gid)] {
                record.insert(key.into(), Value::Array(vec![Value::String(value.into())]));
            }
            Value::Dictionary(record)
                .to_writer_binary(fs::File::create(users.join(format!("{file}.plist"))).unwrap())
                .unwrap();
        };
        let mut owner = |path| {
            let stat = vfs.stat("/", path, true).unwrap();
            assert_eq!(stat.dev, GUEST_DEV_DATA);
            (stat.uid, stat.gid)
        };
        assert_eq!(owner("/Users/lee"), (0, 0));
        write("lee", "lee", "/Users/lee", "537", "24");
        for path in [
            "/Users/lee",
            "/Users/lee/Library",
            "/Users/lee/Library/prefs",
        ] {
            assert_eq!(owner(path), (537, 24));
        }
        write("Shared", "Shared", "/Users/Shared", "537", "24");
        for path in [
            "/Users",
            "/Users/lee2",
            "/Users/lee/../Shared",
            "/private/var/tmp",
        ] {
            assert_eq!(owner(path), (0, 0));
        }
        for (name, home, uid, gid) in [
            ("other", "/Users/lee", "537", "24"),
            ("lee", "/Users/lee/../lee2", "537", "24"),
            ("lee", "/private/var/tmp", "537", "24"),
            ("lee", "/Users/lee", "-1", "24"),
            ("lee", "/Users/lee", "537", "4294967295"),
        ] {
            write("lee", name, home, uid, gid);
            assert_eq!(owner("/Users/lee"), (0, 0));
            assert_eq!(owner("/Users/lee2"), (0, 0));
            assert_eq!(owner("/private/var/tmp"), (0, 0));
        }
        fs::write(users.join("lee.plist"), b"malformed").unwrap();
        assert_eq!(owner("/Users/lee/Library/prefs"), (0, 0));
    }

    #[test]
    fn data_volume_resolver_uses_the_same_overlay_as_var() {
        let root = tempfile::tempdir().unwrap();
        let mut vfs = GuestVfs::empty_at(root.path());
        let db = vfs.data_dir.join("private/var/db");
        fs::create_dir_all(&db).unwrap();
        let path = "/.resolve/33/private/var/db/.AppleSetupDone";
        assert_eq!(vfs.stat("/", path, true).unwrap_err(), 2);
        fs::write(db.join(".AppleSetupDone"), []).unwrap();
        let marker = vfs.stat("/", path, true).unwrap();
        let direct = vfs.stat("/", "/var/db/.AppleSetupDone", true).unwrap();
        assert_eq!(marker.dev, GUEST_DEV_DATA);
        assert_eq!(marker.ino, direct.ino);
        assert_eq!(marker.canonical_path, direct.canonical_path);
        assert!(
            vfs.stat("/", "/.resolve/330/private/var/db/.AppleSetupDone", true)
                .is_err()
        );
    }

    #[test]
    fn only_the_guest_graphics_bundle_is_exposed() {
        let root = tempfile::tempdir().unwrap();
        let plugins = root.path().join("GPUBundles");
        let bundle = plugins.join("reims-graphics.bundle");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(bundle.join("Info.plist"), b"test").unwrap();
        fs::write(plugins.join("other.bundle"), b"hidden").unwrap();
        fs::create_dir_all(root.path().join("rootfs/Library")).unwrap();
        let mut vfs = GuestVfs::empty_at(root.path());
        let dir = "/Library/GPUBundles";
        assert!(vfs.stat_canonical(dir).is_err());
        vfs.plugin_root = Some(root.path().to_owned());
        let info = vfs
            .stat_canonical(&format!("{dir}/reims-graphics.bundle/Info.plist"))
            .unwrap();
        assert_eq!(info.host_path.unwrap(), bundle.join("Info.plist"));
        assert_eq!(info.dev, GUEST_DEV_ROOTFS);
        assert!(vfs.stat_canonical(&format!("{dir}/other.bundle")).is_err());
        assert_eq!(
            vfs.read_dir(dir)
                .unwrap()
                .into_iter()
                .map(|e| e.name)
                .collect::<Vec<_>>(),
            [".", "..", "reims-graphics.bundle"]
        );
        assert!(
            vfs.read_dir("/Library")
                .unwrap()
                .iter()
                .any(|e| e.name == "GPUBundles")
        );
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn setup_resources_are_read_only_and_enumerable_at_installed_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("rootfs");
        let template = "/System/Library/Templates/Data";
        let mut entries = Vec::new();
        let mut add = |path: &str, directory: bool| {
            let host = root.join(&path[1..]);
            if directory {
                fs::create_dir_all(host).unwrap();
            } else {
                fs::write(host, b"fixture").unwrap();
            }
            entries.push(FsMetaEntry {
                guest_path: path.into(),
                host_rel_path: path[1..].into(),
                symlink_target: String::new(),
                mode: if directory {
                    S_IFDIR | 0o755
                } else {
                    S_IFREG | 0o444
                },
                uid: 0,
                gid: 0,
                bsd_flags: 0,
                size: if directory { 0 } else { 7 },
                xattrs: BTreeMap::new(),
            });
        };
        add("/Library", true);
        let examples = [
            ("User Pictures", "Animals", "Owl.heic"),
            ("User Template", "Non_localized", ".localized"),
        ];
        for (folder, category, file) in examples {
            let base = format!("{template}/Library/{folder}");
            add(&base, true);
            add(&format!("{base}/{category}"), true);
            add(&format!("{base}/{category}/{file}"), false);
            add(&format!("{base}.bak"), true);
        }
        let mut link = entries.last().unwrap().clone();
        link.guest_path = format!("{template}/Library/User Pictures/Default");
        link.host_rel_path.clear();
        link.mode = S_IFLNK | 0o777;
        link.symlink_target = "Animals/Owl.heic".into();
        entries.push(link);
        FsMetaIndex { entries }
            .write_to_file(tmp.path().join("fsmeta.bin"))
            .unwrap();
        let mut vfs = GuestVfs::open(tmp.path()).unwrap();
        assert_eq!(
            vfs.stat("/", "/Library/User Pictures/Default", true)
                .unwrap()
                .canonical_path,
            "/Library/User Pictures/Animals/Owl.heic"
        );
        for (folder, category, file) in examples {
            let mut path = "/Library".to_string();
            for name in [folder, category, file] {
                let listing = vfs.read_dir(&path).unwrap();
                let child = listing.iter().find(|e| e.name == name).unwrap();
                path.push('/');
                path.push_str(name);
                let st = vfs.stat_canonical(&path).unwrap();
                assert_eq!(child.ino, st.ino);
                assert_eq!(child.d_type, mode_to_dtype(st.mode));
                assert_eq!(vfs.path_for_dev_ino(st.dev, st.ino), Some(path.as_str()));
                assert!(vfs.data_overlay_host_path(&path).is_none());
            }
            let alias = vfs.stat_canonical(&path).unwrap();
            let source = vfs.stat_canonical(&format!("{template}{path}")).unwrap();
            assert_ne!(alias.ino, source.ino);
            assert_eq!(alias.host_path, source.host_path);
            assert_eq!(fs::read(alias.host_path.unwrap()).unwrap(), b"fixture");
            assert_eq!(
                vfs.stat_canonical(&format!("/Library/{folder}.bak"))
                    .unwrap_err(),
                2
            );
        }
        fs::create_dir_all(root.join("Library/User Pictures")).unwrap();
        let mut installed = GuestVfs::open(tmp.path()).unwrap();
        assert_eq!(
            installed
                .stat_canonical("/Library/User Pictures/Animals")
                .unwrap_err(),
            2
        );
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[test]
    fn etc_templates_have_read_only_installed_names_and_distinct_inodes() {
        let root = tempfile::tempdir().unwrap();
        let template = "/System/Library/Templates/Data/private/etc";
        let node = |path: &str, mode, target: &str| FsMetaEntry {
            guest_path: path.into(),
            host_rel_path: path[1..].into(),
            symlink_target: target.into(),
            mode,
            uid: 0,
            gid: 0,
            bsd_flags: 0,
            size: 0,
            xattrs: BTreeMap::new(),
        };
        let dir = S_IFDIR | 0o755;
        let file = S_IFREG | 0o444;
        let source = format!("{template}/pam.d/other");
        let installed = "/private/etc/pam.d/other";
        let timezone = format!("{template}/localtime");
        let zone = "/var/db/timezone/zoneinfo/Europe/Paris";
        let rootfs = root.path().join("rootfs");
        let host = rootfs.join(&source[1..]);
        fs::create_dir_all(host.parent().unwrap()).unwrap();
        fs::write(&host, b"template").unwrap();
        fs::write(rootfs.join(&template[1..]).join("passwd"), []).unwrap();
        let entries = vec![
            node("/private", dir, ""),
            node("/etc", S_IFLNK | 0o755, "private/etc"),
            node(template, dir, ""),
            node(&format!("{template}/passwd"), file, ""),
            node(&timezone, S_IFLNK | 0o755, zone),
            node(&format!("{template}/localtime.bak"), file, ""),
            node(&format!("{template}/pam.d"), dir, ""),
            node(&format!("{template}/pam.d.bak"), file, ""),
            node(&source, file, ""),
            node(&format!("{template}/pam.d/link"), S_IFLNK | 0o755, "other"),
            node(&format!("{template}/pam.d/login"), file, ""),
            node("/private/etc/pam.d/login", S_IFREG | 0o644, ""),
        ];
        FsMetaIndex { entries }
            .write_to_file(root.path().join("fsmeta.bin"))
            .unwrap();
        let mut vfs = GuestVfs::open(root.path()).unwrap();
        let link = vfs.stat("/", "/etc/localtime", false).unwrap();
        assert_eq!(link.canonical_path, "/private/etc/localtime");
        assert_eq!(link.symlink_target.as_deref(), Some(zone));
        assert_eq!(link.mode & S_IFMT, S_IFLNK);
        assert_ne!(link.ino, vfs.stat_canonical(&timezone).unwrap().ino);
        assert_eq!(
            vfs.resolve_path("/", "/etc/localtime", true).unwrap(),
            vfs.resolve_path("/", zone, true).unwrap()
        );
        assert_eq!(vfs.stat("/", "/etc/localtime.bak", true).unwrap_err(), 2);
        let original = vfs.stat_canonical(&source).unwrap();
        let alias = vfs.stat("/", "/etc/pam.d/link", true).unwrap();
        assert_eq!(alias.canonical_path, installed);
        assert_eq!(alias.dev, GUEST_DEV_ROOTFS);
        assert_eq!(alias.host_path, original.host_path);
        assert_eq!(fs::read(alias.host_path.unwrap()).unwrap(), b"template");
        assert_eq!(alias.mode, file);
        assert_ne!(alias.ino, original.ino);
        assert_eq!(vfs.intern_ino(alias.dev, installed).1, alias.ino);
        assert_eq!(vfs.lookup_fsmeta(installed).unwrap().guest_path, installed);
        assert!(vfs.data_overlay_host_path(installed).is_none());
        assert_eq!(
            vfs.stat("/", "/etc/pam.d/login", true).unwrap().mode,
            S_IFREG | 0o644
        );
        assert_eq!(vfs.stat("/", "/etc/passwd", true).unwrap_err(), 2);
        assert_eq!(vfs.stat("/", "/etc/pam.d.bak", true).unwrap_err(), 2);
        for (parent, expected) in [
            ("/private", &["etc"][..]),
            ("/private/etc", &["localtime", "pam.d"][..]),
            ("/private/etc/pam.d", &["link", "login", "other"][..]),
        ] {
            let entries = vfs.read_dir(parent).unwrap();
            assert!(
                entries
                    .iter()
                    .skip(2)
                    .map(|e| e.name.as_str())
                    .eq(expected.iter().copied())
            );
            for entry in entries.iter().skip(2) {
                let st = vfs.stat(parent, &entry.name, false).unwrap();
                assert_eq!(entry.ino, st.ino);
                assert_eq!(entry.d_type, mode_to_dtype(st.mode));
                assert_eq!(
                    vfs.path_for_dev_ino(st.dev, st.ino),
                    Some(st.canonical_path.as_str())
                );
            }
        }
        let mut reopened = GuestVfs::open(root.path()).unwrap();
        assert_eq!(reopened.stat_canonical(installed).unwrap().ino, alias.ino);
        assert_eq!(
            reopened.stat("/", "/etc/localtime", false).unwrap().ino,
            link.ino
        );
        let data = root.path().join("configured-data");
        fs::create_dir_all(data.join("private/etc")).unwrap();
        fs::write(data.join("private/etc/localtime"), b"existing timezone").unwrap();
        assert!(
            etc_defaults(&vfs.index, &rootfs, &data)
                .iter()
                .all(|entry| entry.guest_path != "/private/etc/localtime")
        );
        let host = rootfs.join(&installed[1..]);
        fs::create_dir_all(host.parent().unwrap()).unwrap();
        fs::write(&host, b"installed").unwrap();
        let localtime = rootfs.join("private/etc/localtime");
        fs::write(&localtime, b"installed timezone").unwrap();
        let mut with_policy = GuestVfs::open(root.path()).unwrap();
        let custom = with_policy.stat("/", "/etc/localtime", true).unwrap();
        assert_eq!(custom.mode & S_IFMT, S_IFREG);
        assert_eq!(custom.host_path, Some(localtime));
        assert_eq!(
            with_policy.stat_canonical(installed).unwrap().host_path,
            Some(host)
        );
        assert!(
            with_policy
                .read_dir("/private/etc/pam.d")
                .unwrap()
                .iter()
                .any(|e| e.name == "other")
        );
    }

    #[test]
    fn firmware_directory_and_inode_lookups_share_one_sorted_index() {
        let entries = [
            "/",
            "/a",
            "/a-b",
            "/a/b",
            "/a/b/深",
            "/a/b/深/child",
            "/a/c",
            "/a0",
            "/z",
        ]
        .map(|path| FsMetaEntry {
            guest_path: path.to_string(),
            host_rel_path: String::new(),
            symlink_target: String::new(),
            mode: S_IFDIR | 0o755,
            uid: 0,
            gid: 0,
            bsd_flags: 0,
            size: 0,
            xattrs: BTreeMap::new(),
        })
        .into();
        let root = std::env::temp_dir().join(format!("wsm-fsmeta-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        FsMetaIndex { entries }
            .write_to_file(root.join("fsmeta.bin"))
            .unwrap();
        let mut vfs = GuestVfs::open(&root).unwrap();
        let dir = vfs.stat_canonical_metadata("/a").unwrap();
        assert_eq!(
            vfs.directory_mtime(&dir),
            fs::metadata(root.join("fsmeta.bin"))
                .unwrap()
                .modified()
                .ok()
        );
        let dynamic_nodes = vfs.path_to_ino.len();
        for (path, expected) in [
            ("/", &[".", "..", "a", "a-b", "a0", "z"][..]),
            ("/a", &[".", "..", "b", "c"]),
            ("/a/b", &[".", "..", "深"]),
        ] {
            let entries = vfs.read_dir(path).unwrap();
            assert_eq!(
                entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
                expected
            );
            for entry in entries {
                let stat = vfs.stat(path, &entry.name, true).unwrap();
                assert_eq!(stat.ino, entry.ino);
                assert_eq!(
                    vfs.path_for_dev_ino(stat.dev, stat.ino),
                    Some(stat.canonical_path.as_str())
                );
            }
        }
        assert_eq!(vfs.path_to_ino.len(), dynamic_nodes);
        assert_eq!(vfs.ino_to_path.len(), dynamic_nodes);
        assert_eq!(vfs.path_for_dev_ino(GUEST_DEV_ROOTFS, 1), None);
        assert_eq!(vfs.path_for_dev_ino(GUEST_DEV_ROOTFS, u64::MAX), None);
        let original = vfs.intern_ino(GUEST_DEV_ROOTFS, "/a");
        let overlay = vfs.intern_ino(GUEST_DEV_DATA, "/a");
        assert_eq!(vfs.path_for_dev_ino(original.0, original.1), None);
        assert_eq!(vfs.path_for_dev_ino(overlay.0, overlay.1), Some("/a"));
        vfs.move_data_node("/a", None);
        assert_eq!(vfs.path_for_dev_ino(original.0, original.1), Some("/a"));
        drop(vfs);
        fs::remove_file(root.join("fsmeta.bin")).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
