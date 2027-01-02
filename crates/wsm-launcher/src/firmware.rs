use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wsm_fwprep::{
    InstallOptions, InstallStage,
    cache::dsc::{format_uuid, parse_cache_header, parse_subcache_entries},
    error::FwprepError,
    ipsw::{self, IpswInfo},
    manifest::{
        ManifestCacheSummary, ManifestSubcache, PrepManifest, verify_prepared_dir_with_progress,
    },
    trust_cache,
};

use crate::{
    Result,
    online::{self, Model, Release},
    storage,
};

const MAIN_CACHE: &str = "dyld_shared_cache_arm64e";
const REQUIRED: &[&str] = &[
    "fsmeta.bin",
    "registry.bin",
    "cache/cache_patches.bin",
    trust_cache::FILENAME,
    "Data/private/var/db/launchd.db/com.apple.launchd/overrides.plist",
    "rootfs/sbin/launchd",
    "rootfs/usr/lib/dyld",
    "rootfs/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer",
    "rootfs/System/Library/CoreServices/Setup Assistant.app/Contents/MacOS/Setup Assistant",
    "rootfs/System/Library/CoreServices/Setup Assistant.app/Contents/SharedSupport/SetupAssistantSpringboard",
];

#[derive(Default)]
pub struct Events {
    progress: bool,
    #[cfg(windows)]
    cancel: Option<OwnedHandle>,
}

impl Events {
    pub fn new(progress: bool, cancel: Option<&str>) -> Result<Self> {
        #[cfg(windows)]
        let cancel = cancel
            .map(|name| {
                use windows_sys::Win32::System::Threading::{
                    OpenEventW, SYNCHRONIZATION_SYNCHRONIZE,
                };
                let suffix = name
                    .strip_prefix(r"Local\WSM.Verify.")
                    .ok_or("invalid_request")?;
                if suffix.is_empty()
                    || suffix.len() > 64
                    || !suffix
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() || matches!(c, b'-' | b'{' | b'}'))
                {
                    return Err("invalid_request");
                }
                let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
                // The UI owns a manual-reset event for this job. Only wait access
                // is needed, and the handle closes with this one-request worker.
                let handle = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide.as_ptr()) };
                if handle.is_null() {
                    return Err("invalid_request");
                }
                Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
            })
            .transpose()?;
        #[cfg(not(windows))]
        if cancel.is_some() {
            return Err("invalid_request");
        }
        Ok(Self {
            progress,
            #[cfg(windows)]
            cancel,
        })
    }

    fn cancelled(&self) -> bool {
        #[cfg(windows)]
        if let Some(event) = &self.cancel {
            use windows_sys::Win32::{
                Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject,
            };
            return unsafe { WaitForSingleObject(event.as_raw_handle(), 0) } == WAIT_OBJECT_0;
        }
        false
    }

    fn emit(&self, event: Value) {
        if self.progress {
            let _ = writeln!(std::io::stdout().lock(), "{event}");
        }
    }

    pub fn stage(&self, name: &str) {
        self.emit(json!({"stage": name}));
    }
}

#[derive(Debug, serde::Serialize)]
pub struct Runtime {
    #[serde(rename = "runtimeId")]
    pub id: String,
    #[serde(rename = "runtime")]
    pub path: PathBuf,
    pub board: String,
    pub version: String,
    pub build: String,
    #[serde(skip)]
    verification_cancelled: bool,
    // Hold the check lock through publication of the registration.
    #[serde(skip)]
    checking: Option<File>,
}

#[derive(serde::Serialize)]
struct CatalogEntry {
    #[serde(flatten)]
    runtime: Runtime,
    #[serde(flatten)]
    label: Model,
    ready: bool,
}

fn model(models: &HashMap<String, Model>, board: &str) -> Model {
    models.get(board).cloned().unwrap_or_else(|| Model {
        model: board.to_owned(),
        variant: None,
    })
}

fn with_model(root: &Path, board: &str, mut value: Value) -> Value {
    let label = model(&online::cached_models(root), board);
    value["model"] = label.model.into();
    if let Some(variant) = label.variant {
        value["variant"] = variant.into();
    }
    value
}

fn managed_root(root: &Path, storage: &Path) -> PathBuf {
    let parent = if storage == root.join("Instances") {
        root
    } else {
        storage
    };
    parent.join("Runtimes")
}

fn managed_name(board: &str, build: &str, digest: &str) -> String {
    format!("{board}-{build}-{digest}-v1")
}

// A string identifies a usable runtime, not a claim that an optional full
// verification was performed. Remember actual failures, never stale busy flags.
#[derive(serde::Deserialize, serde::Serialize, PartialEq)]
#[serde(untagged)]
enum Registration {
    Available(String),
    Failed {
        failed: String,
    },
    // A managed directory or an existing instance can rediscover an unlisted
    // system. Keep its integrity status separate from catalog visibility.
    Hidden {
        hidden: String,
        verification_failed: bool,
    },
}

impl Registration {
    fn id(&self) -> &str {
        match self {
            Self::Available(id) | Self::Failed { failed: id } | Self::Hidden { hidden: id, .. } => {
                id
            }
        }
    }

    fn hidden(&self, id: &str) -> bool {
        matches!(self, Self::Hidden { hidden, .. } if hidden == id)
    }
}

fn registrations(root: &Path) -> Result<BTreeMap<PathBuf, Registration>> {
    match fs::read(root.join("runtimes.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "library_error"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(_) => Err("library_error"),
    }
}

/// Caller holds library.lock. Never drop unrelated entries for offline disks.
fn set_registration(root: &Path, path: &Path, value: Registration) -> Result<()> {
    let mut entries = registrations(root)?;
    if entries.get(path) != Some(&value) {
        entries.insert(path.to_owned(), value);
        storage::save(&root.join("runtimes.json"), &entries)?;
    }
    Ok(())
}

fn check_lock(root: &Path, path: &Path) -> PathBuf {
    let key = Sha256::digest(path.as_os_str().as_encoded_bytes());
    root.join(format!("verify-{key:x}.lock"))
}

fn checking(root: &Path, path: &Path) -> bool {
    match File::open(check_lock(root, path)) {
        Ok(lock) => lock.try_lock_shared().is_err(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

fn available(entry: Option<&Registration>, id: &str, linked: bool) -> bool {
    match entry.filter(|entry| entry.id() == id) {
        Some(Registration::Available(_)) => true,
        Some(Registration::Failed { .. }) => false,
        Some(Registration::Hidden {
            verification_failed,
            ..
        }) => linked && !verification_failed,
        None => linked,
    }
}

pub enum Membership {
    Launch,
    Linked,
    Managed,
    Registered,
}

pub fn require_ready(root: &Path, path: &Path, id: &str, membership: Membership) -> Result<()> {
    if checking(root, path) {
        return Err("busy");
    }
    let entries = registrations(root)?;
    let entry = entries.get(path);
    if !matches!(membership, Membership::Launch) && entry.is_some_and(|e| e.hidden(id)) {
        return Err("invalid_runtime");
    }
    // Mirror catalog discovery. The managed directory scan never overrides
    // a registration for a different manifest at the same path.
    let fallback = match membership {
        Membership::Launch | Membership::Linked => true,
        Membership::Managed => entry.is_none(),
        Membership::Registered => false,
    };
    available(entry, id, fallback)
        .then_some(())
        .ok_or("invalid_runtime")
}

pub fn register(root: &Path, runtime: &Runtime) -> Result<Value> {
    if runtime.verification_cancelled
        && !available(registrations(root)?.get(&runtime.path), &runtime.id, true)
    {
        // Cancelling a retry doesn't undo an earlier integrity failure.
        return Err("invalid_runtime");
    }
    set_registration(
        root,
        &runtime.path,
        Registration::Available(runtime.id.clone()),
    )?;
    let mut response = with_model(root, &runtime.board, json!(runtime));
    response["ok"] = Value::Bool(true);
    response["verificationCancelled"] = runtime.verification_cancelled.into();
    Ok(response)
}

/// A live worker owns the lock. Exiting releases it even on interruption.
pub fn prepare_existing(
    root: &Path,
    path: &Path,
    expected: Option<&str>,
    events: &Events,
) -> Result<Runtime> {
    let lock = {
        // Serialize admission with the final ready check and instance publication.
        // Never hold the library lock while reading the system or hashing files.
        let _guard = storage::lock(&root.join("library.lock"), true)?;
        storage::lock(&check_lock(root, path), false)?
    };
    let (candidate, manifest) = read_manifest(path)?;
    if expected.is_some_and(|id| id != candidate.id) {
        return Err("runtime_changed");
    }
    let id = candidate.id.clone();
    let mut runtime = match verify_manifest(root, candidate, &manifest, events) {
        Ok(runtime) => runtime,
        Err("invalid_runtime") => {
            let _guard = storage::lock(&root.join("library.lock"), true)?;
            set_registration(root, path, Registration::Failed { failed: id })?;
            return Err("invalid_runtime");
        }
        Err(error) => return Err(error),
    };
    runtime.checking = Some(lock);
    Ok(runtime)
}

fn managed_digest(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let (_, digest) = name.strip_suffix("-v1")?.rsplit_once('-')?;
    (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())).then_some(digest)
}

pub fn is_managed(root: &Path, storage: &Path, runtime: &Runtime) -> bool {
    managed_digest(&runtime.path).is_some_and(|digest| {
        runtime.path
            == managed_root(root, storage).join(managed_name(
                &runtime.board,
                &runtime.build,
                digest,
            ))
    })
}

pub fn current(path: &Path, id: &str) -> Result<Runtime> {
    let (runtime, _) = read_manifest(path).map_err(|_| "runtime_changed")?;
    if runtime.id != id {
        return Err("runtime_changed");
    }
    Ok(runtime)
}

// Even a manually imported directory must be dedicated to fwprep output.
// Never recursively delete a parent holding other files or a redirected tree.
fn deletion_key(path: &Path) -> Result<String> {
    let (_pin, key) = storage::pin_data(path).map_err(|_| "runtime_changed")?;
    for child in fs::read_dir(path).map_err(|_| "firmware_delete_failed")? {
        let child = child.map_err(|_| "firmware_delete_failed")?;
        let kind = child.file_type().map_err(|_| "firmware_delete_failed")?;
        match child.file_name().to_str() {
            Some("rootfs" | "cache" | "Data") if kind.is_dir() => {}
            Some(
                "manifest.json"
                | "fsmeta.bin"
                | "registry.bin"
                | trust_cache::FILENAME
                | "CryptexAppTrustCache.bin"
                | "CryptexSystemTrustCache.bin",
            ) if kind.is_file() => {}
            _ => return Err("firmware_mixed_directory"),
        }
    }
    if !path.join("rootfs").is_dir()
        || !path.join("cache").is_dir()
        || path
            .join("Data/.wsm-session.lock")
            .try_exists()
            .map_err(|_| "firmware_delete_failed")?
    {
        return Err("firmware_mixed_directory");
    }
    Ok(key)
}

/// Caller holds library.lock. Return only a detached directory for slow cleanup
/// after the lock is released, never the original path another job could reuse.
pub fn remove(
    root: &Path,
    runtime: &Runtime,
    membership: Membership,
    delete: bool,
) -> Result<Option<PathBuf>> {
    let path = &runtime.path;
    let id = &runtime.id;
    if checking(root, path) {
        return Err("busy");
    }
    let digest = managed_digest(path);
    let _install = digest
        .map(|digest| storage::lock(&root.join(format!("{digest}.lock")), false))
        .transpose()?;
    let mut entries = registrations(root)?;
    let entry = entries.get(path);
    let linked = matches!(membership, Membership::Linked);
    let listed = match entry {
        Some(entry) if entry.id() == id => !entry.hidden(id),
        None if matches!(membership, Membership::Managed) => quick_check(path).is_ok(),
        _ => linked,
    };
    if !listed {
        return Err("runtime_changed");
    }
    let index = root.join("runtimes.json");
    let failed = matches!(entry, Some(Registration::Failed { failed }) if failed == id);
    if !delete {
        if linked || digest.is_some() || failed {
            entries.insert(
                path.clone(),
                Registration::Hidden {
                    hidden: id.clone(),
                    verification_failed: failed,
                },
            );
        } else {
            entries.remove(path);
        }
        storage::save(&index, &entries)?;
        return Ok(None);
    }
    if linked
        || entries
            .keys()
            .any(|other| other != path && other.starts_with(path))
    {
        return Err("firmware_in_use");
    }
    let key = deletion_key(path)?;
    // Two copies of the same manifest can share a parent.
    let detached = path.with_file_name(format!(".deleting-firmware-{key}"));
    if detached
        .try_exists()
        .map_err(|_| "firmware_delete_failed")?
    {
        return Err("firmware_delete_failed");
    }
    fs::rename(path, &detached).map_err(|_| "firmware_delete_failed")?;
    let mut commit = || {
        current(&detached, id)?;
        if deletion_key(&detached)? != key {
            return Err("runtime_changed");
        }
        if entries.remove(path).is_some() {
            storage::save(&index, &entries)?;
        }
        Ok(())
    };
    commit().inspect_err(|_| {
        let _ = fs::rename(&detached, path);
    })?;
    Ok(Some(detached))
}

pub fn catalog<'a>(
    root: &Path,
    storage: &Path,
    linked: impl Iterator<Item = (&'a Path, &'a str)>,
) -> Value {
    let entries = match registrations(root) {
        Ok(entries) => entries,
        Err(error) => return json!({"ok":false, "error":error}),
    };
    let managed = managed_root(root, storage);
    let mut rows = Vec::new();
    // Probe each path once. An old instance and a newer explicit registration
    // can refer to different manifests at the same location. Only publish a
    // matching identity, and never discard a registration just because it is offline.
    let mut checked = HashMap::new();
    let mut include = |path: &Path, id: &str, linked: bool| {
        if entries.get(path).is_some_and(|e| e.hidden(id)) {
            return;
        }
        let candidate = checked
            .entry(path.to_owned())
            .or_insert_with(|| read_manifest(path).ok());
        if let Some((runtime, manifest)) = candidate.take_if(|(r, _)| r.id == id) {
            let ready = available(entries.get(path), id, linked)
                && !checking(root, path)
                && required_files(path, &manifest);
            rows.push((runtime, ready));
        }
    };
    for (path, id) in linked {
        include(path, id, true);
    }
    for (path, entry) in &entries {
        include(path, entry.id(), false);
    }
    // Managed installers publish only after preparing and checking the system.
    if storage::directory(&managed).as_ref() == Some(&managed)
        && let Ok(children) = fs::read_dir(&managed)
    {
        for entry in children.flatten() {
            let path = entry.path();
            if managed_digest(&path).is_some()
                && !entries.contains_key(&path)
                && !checked.contains_key(&path)
                && let Ok(runtime) = quick_check(&path)
                && is_managed(root, storage, &runtime)
            {
                rows.push((runtime, !checking(root, &path)));
            }
        }
    }
    rows.sort_by_key(|(r, _)| (!r.path.starts_with(&managed), r.path.clone()));
    let models = std::cell::LazyCell::new(|| online::cached_models(root));
    let runtimes: Vec<_> = rows
        .into_iter()
        .map(|(runtime, ready)| CatalogEntry {
            label: model(&models, &runtime.board),
            runtime,
            ready,
        })
        .collect();
    json!({"ok":true,"runtimes":runtimes})
}

fn matches(info: &IpswInfo, release: &Release) -> bool {
    info.board.eq_ignore_ascii_case(&release.board)
        && info.build == release.build
        && info.version == release.version
        && info.size == release.size
        && info.has_device_tree
        && info.has_system_cryptex
        && info.has_app_cryptex
        && info.trust_caches == 3
}

pub fn inspect(root: &Path, ipsw: &Path, lookup: bool) -> Result<Value> {
    let release = online::local(root, ipsw, lookup)?;
    let info = ipsw::inspect(ipsw, &release.board).map_err(|_| "invalid_ipsw")?;
    if !matches(&info, &release) {
        return Err("invalid_ipsw");
    }
    let mut result = with_model(root, &release.board, json!(release));
    result["ok"] = true.into();
    Ok(result)
}

fn valid_cache(path: &Path, part: &ManifestSubcache, cache: &ManifestCacheSummary) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == part.size_bytes)
    {
        return false;
    }
    let main = part.filename == MAIN_CACHE;
    // fwprep reads up to 4 MiB of the main file for the subcache table. The
    // manifest can be incomplete even when every file listed in it hashes OK.
    let size = if main {
        part.size_bytes.min(4 << 20)
    } else {
        512
    };
    let mut prefix = vec![0; size as usize];
    if file.read_exact(&mut prefix).is_err() {
        return false;
    }
    let Ok(header) = parse_cache_header(&prefix) else {
        return false;
    };
    if format_uuid(&header.uuid) != part.uuid {
        return false;
    }
    if !main {
        return true;
    }
    if header.subcache_array_count as usize + 1 != cache.subcaches.len() {
        return false;
    }
    let Ok(entries) = parse_subcache_entries(&prefix, &header) else {
        return false;
    };
    let mut expected = cache
        .subcaches
        .iter()
        .filter(|part| part.filename != MAIN_CACHE)
        .map(|part| (part.filename.as_str(), &part.uuid))
        .collect::<std::collections::BTreeMap<_, _>>();
    expected.len() + 1 == cache.subcaches.len()
        && entries.len() == expected.len()
        && entries.into_iter().all(|sub| {
            let name = format!("{MAIN_CACHE}{}", sub.file_suffix);
            expected.remove(name.as_str()) == Some(&format_uuid(&sub.uuid))
        })
}

fn required_files(dir: &Path, m: &PrepManifest) -> bool {
    if m.schema_version != 1
        || !m.data_initialized
        || m.static_trust_cache_sha256.is_none()
        || m.cryptex_trust_cache_sha256.len() != 2
        || m.fs.is_none()
        || m.registry.is_none()
        || REQUIRED.iter().any(|p| {
            !dir.join(p)
                .metadata()
                .is_ok_and(|f| f.is_file() && f.len() > 0)
        })
        || m.cryptex_trust_cache_sha256
            .keys()
            .any(|v| !dir.join(v.filename()).is_file())
    {
        return false;
    }
    let Some(cache) = &m.cache else { return false };
    let Some(original) = [
        "rootfs/System/Cryptexes/OS/System/Library/dyld",
        "rootfs/System/Library/dyld",
        "rootfs/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld",
    ]
    .iter()
    .map(|p| dir.join(p))
    .find(|p| p.join(MAIN_CACHE).is_file()) else {
        return false;
    };
    cache.main_cache == MAIN_CACHE
        && cache
            .subcaches
            .iter()
            .any(|c| c.filename == MAIN_CACHE && c.uuid == cache.main_uuid)
        && cache.subcaches.iter().all(|c| {
            let name = &c.filename;
            name.starts_with(MAIN_CACHE)
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
                && valid_cache(&dir.join("cache").join(name), c, cache)
                && valid_cache(&original.join(name), c, cache)
        })
}

fn read_manifest(path: &Path) -> Result<(Runtime, PrepManifest)> {
    if storage::directory(path).as_deref() != Some(path) {
        return Err("invalid_runtime");
    }
    let bytes = fs::read(path.join("manifest.json")).map_err(|_| "invalid_runtime")?;
    let manifest: PrepManifest = serde_json::from_slice(&bytes).map_err(|_| "invalid_runtime")?;
    let board = manifest.device_class.to_ascii_lowercase();
    if !online::valid_board(&board)
        || manifest.product_version.is_empty()
        || manifest.product_build_version.is_empty()
    {
        return Err("invalid_runtime");
    }
    let runtime = Runtime {
        id: format!("{:x}", Sha256::digest(&bytes)),
        path: path.to_owned(),
        board,
        version: manifest.product_version.clone(),
        build: manifest.product_build_version.clone(),
        verification_cancelled: false,
        checking: None,
    };
    Ok((runtime, manifest))
}

pub fn quick_check(path: &Path) -> Result<Runtime> {
    let (runtime, manifest) = read_manifest(path)?;
    if !required_files(path, &manifest) {
        return Err("invalid_runtime");
    }
    Ok(runtime)
}

pub fn verify(root: &Path, path: &Path, events: &Events) -> Result<Runtime> {
    let (runtime, manifest) = read_manifest(path)?;
    verify_manifest(root, runtime, &manifest, events)
}

fn verify_manifest(
    root: &Path,
    mut runtime: Runtime,
    manifest: &PrepManifest,
    events: &Events,
) -> Result<Runtime> {
    if events.progress {
        events.emit(with_model(root, &runtime.board, json!({
            "stage":"verify", "board":runtime.board, "version":runtime.version, "build":runtime.build,
        })));
    }
    let path = &runtime.path;
    if !required_files(path, manifest) {
        return Err("invalid_runtime");
    }
    let mut last = 0;
    let check = verify_prepared_dir_with_progress(path, |done, total| {
        if events.cancelled() {
            return Err(FwprepError::VerificationCancelled);
        }
        if events.progress && total != 0 && (done == 0 || done == total || done - last >= 64 << 20)
        {
            events.emit(json!({"stage":"verify","done":done,"total":total}));
            last = done;
        }
        Ok(())
    });
    match check {
        Ok(_) => {}
        Err(FwprepError::VerificationCancelled) => runtime.verification_cancelled = true,
        Err(_) => return Err("invalid_runtime"),
    }
    if runtime.id != quick_check(path)?.id {
        return Err("runtime_changed");
    }
    Ok(runtime)
}

fn verify_source(mut source: &File, release: &Release, events: &Events) -> Result<()> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 4 << 20];
    let mut done = 0_u64;
    events.emit(json!({"stage":"hash","done":0,"total":release.size}));
    loop {
        let read = source.read(&mut buffer).map_err(|_| "invalid_ipsw")?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        done += read as u64;
        if done.is_multiple_of(64 << 20) || done == release.size {
            events.emit(json!({"stage":"hash","done":done,"total":release.size}));
        }
    }
    if done != release.size || format!("{:x}", hash.finalize()) != release.sha256 {
        return Err("hash_mismatch");
    }
    Ok(())
}

pub fn install(
    root: &Path,
    storage: &Path,
    ipsw: &Path,
    selection: Option<&Release>,
    allow_network: bool,
    events: &Events,
) -> Result<Runtime> {
    if !ipsw.is_absolute() || !ipsw.is_file() {
        return Err("invalid_ipsw");
    }
    // Keep the verified file open without write/delete sharing through extraction.
    let mut open = File::options();
    open.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    let source = open.open(ipsw).map_err(|_| "invalid_ipsw")?;
    let release = match selection {
        Some(selected) => online::resolve(root, selected)?,
        None => online::local(root, ipsw, allow_network)?,
    };
    let board = &release.board;
    let digest = &release.sha256;
    let identity = ipsw::inspect(ipsw, board).map_err(|_| "invalid_ipsw")?;
    if !matches(&identity, &release) {
        return Err("unverified_source");
    }
    let _lock = storage::lock(&root.join(format!("{digest}.lock")), false)?;
    let final_path = managed_root(root, storage).join(managed_name(board, &release.build, digest));
    let parent = final_path.parent().unwrap();
    fs::create_dir_all(parent).map_err(|_| "invalid_storage")?;
    if storage::directory(parent).as_deref() != Some(parent) {
        return Err("invalid_storage");
    }
    verify_source(&source, &release, events)?;
    if final_path.exists() {
        let current = prepare_existing(root, &final_path, None, events)?;
        if current.version != release.version
            || current.build != release.build
            || current.board != *board
        {
            return Err("runtime_changed");
        }
        return Ok(current);
    }
    // 35.71 GiB prepared, plus working files and initial Data headroom. IPSW is
    // already on disk; never double-count it on a separate destination drive.
    #[cfg(windows)]
    if storage::free_bytes(parent)? < 40 << 30 {
        return Err("no_space");
    }
    events.stage("prepare");
    let cache = root.join("Cache").join(format!("{digest}.fcs.pem"));
    let dependency = wsm_fwprep::prepare_wkms(ipsw, board, &cache, allow_network)
        .map_err(|_| "network_error")?
        .ok_or("network_required")?;
    let stage = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(parent)
        .map_err(|_| "invalid_storage")?;
    let opts = InstallOptions {
        ipsw_path: ipsw.to_owned(),
        out_dir: stage.path().to_owned(),
        board: board.clone(),
        aea_key: None,
        fcs_key_pem: Some(dependency),
        cryptex_dmg_override: None,
        rewrite_code: false,
        skip_system_os: false,
    };
    wsm_fwprep::run_install_with_progress(&opts, |step| {
        events.stage(match step {
            InstallStage::Extract => "extract",
            InstallStage::Cache => "cache",
            InstallStage::Registry => "registry",
        })
    })
    .map_err(|error| match error {
        wsm_fwprep::error::FwprepError::Io(e) if e.kind() == std::io::ErrorKind::StorageFull => {
            "no_space"
        }
        _ => "install_failed",
    })?;
    let mut runtime = verify(root, stage.path(), events)?;
    if runtime.version != release.version
        || runtime.build != release.build
        || runtime.board != *board
    {
        return Err("runtime_changed");
    }
    fs::rename(stage.path(), &final_path).map_err(|_| "install_failed")?;
    let _ = stage.keep();
    runtime.path = final_path;
    Ok(runtime)
}
