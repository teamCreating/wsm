use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wsm_fwprep::{
    InstallOptions, InstallStage,
    cache::dsc::{format_uuid, parse_cache_header, parse_subcache_entries},
    ipsw::{self, IpswInfo},
    manifest::{ManifestCacheSummary, ManifestSubcache, PrepManifest, verify_prepared_dir},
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

#[derive(Clone, Copy)]
pub struct Events(pub bool);

impl Events {
    fn emit(self, event: Value) {
        if self.0 {
            let _ = writeln!(std::io::stdout().lock(), "{event}");
        }
    }

    pub fn stage(self, name: &str) {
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
    #[serde(flatten)]
    label: Option<Model>,
    pub version: String,
    pub build: String,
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

// Unlike instances, a linked system may live on a read-only external disk.
// Remember its canonical location and verified manifest identity only here.
fn registrations(root: &Path) -> Result<BTreeMap<PathBuf, String>> {
    match fs::read(root.join("runtimes.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "library_error"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(_) => Err("library_error"),
    }
}

/// The caller verifies or installs the runtime first, then holds library.lock
/// for this read-modify-write. A disconnected drive must stay registered.
pub fn register(root: &Path, runtime: &Runtime) -> Result<Value> {
    let mut entries = registrations(root)?;
    if entries.get(&runtime.path) != Some(&runtime.id) {
        entries.insert(runtime.path.clone(), runtime.id.clone());
        storage::save(&root.join("runtimes.json"), &entries)?;
    }
    let mut response = json!(runtime);
    response["ok"] = Value::Bool(true);
    Ok(response)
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
    let mut runtimes = Vec::new();
    // Probe each path once. An old instance and a newer explicit registration
    // can refer to different manifests at the same location. Only publish a
    // matching identity, and never discard a registration just because it is offline.
    let mut checked = HashMap::new();
    let mut include = |path: &Path, id: &str| {
        let candidate = checked
            .entry(path.to_owned())
            .or_insert_with(|| quick_check(path).ok());
        if let Some(runtime) = candidate.take_if(|r| r.id == id) {
            runtimes.push(runtime);
        }
    };
    for (path, id) in linked {
        include(path, id);
    }
    for (path, id) in entries {
        include(&path, &id);
    }
    // Also discover a managed install published before registration completed.
    if storage::directory(&managed).as_ref() == Some(&managed)
        && let Ok(entries) = fs::read_dir(&managed)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some((_, digest)) = name.strip_suffix("-v1").and_then(|s| s.rsplit_once('-'))
            else {
                continue;
            };
            if digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
                && !checked.contains_key(&path)
                && let Ok(runtime) = quick_check(&path)
                && name == managed_name(&runtime.board, &runtime.build, digest)
            {
                runtimes.push(runtime);
            }
        }
    }
    runtimes.sort_by_key(|r| (!r.path.starts_with(&managed), r.path.clone()));
    if !runtimes.is_empty() {
        let models = online::cached_models(root);
        for runtime in &mut runtimes {
            runtime.label = Some(
                models
                    .get(&runtime.board)
                    .cloned()
                    .unwrap_or_else(|| Model {
                        model: runtime.board.clone(),
                        variant: None,
                    }),
            );
        }
    }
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
    let mut result = json!(release);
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
        || !online::valid_board(&m.device_class.to_ascii_lowercase())
        || m.product_version.is_empty()
        || m.product_build_version.is_empty()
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

pub fn quick_check(path: &Path) -> Result<Runtime> {
    if storage::directory(path).as_deref() != Some(path) {
        return Err("invalid_runtime");
    }
    let bytes = fs::read(path.join("manifest.json")).map_err(|_| "invalid_runtime")?;
    let manifest: PrepManifest = serde_json::from_slice(&bytes).map_err(|_| "invalid_runtime")?;
    if !required_files(path, &manifest) {
        return Err("invalid_runtime");
    }
    Ok(Runtime {
        id: format!("{:x}", Sha256::digest(&bytes)),
        path: path.to_owned(),
        board: manifest.device_class.to_ascii_lowercase(),
        label: None,
        version: manifest.product_version,
        build: manifest.product_build_version,
    })
}

pub fn verify(path: &Path, events: Events) -> Result<Runtime> {
    events.stage("verify");
    let runtime = quick_check(path)?;
    verify_prepared_dir(path).map_err(|_| "invalid_runtime")?;
    if runtime.id != quick_check(path)?.id {
        return Err("runtime_changed");
    }
    Ok(runtime)
}

fn verify_source(mut source: &File, release: &Release, events: Events) -> Result<()> {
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
    events: Events,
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
        let current = verify(&final_path, events)?;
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
    let mut runtime = verify(stage.path(), events)?;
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
