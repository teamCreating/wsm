use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Request, Result, firmware, storage};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    name: String,
    display_policy: String,
    width: u32,
    height: u32,
    guest_scale: String,
    view: String,
    #[serde(default = "default_exclusive_keyboard")]
    exclusive_keyboard: bool,
}

fn default_exclusive_keyboard() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Changes {
    name: Option<String>,
    display_policy: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    guest_scale: Option<String>,
    view: Option<String>,
    exclusive_keyboard: Option<bool>,
}

impl Preferences {
    fn new(name: String) -> Result<Self> {
        let mut prefs = Self {
            name,
            display_policy: "follow".into(),
            width: 1920,
            height: 1080,
            guest_scale: "auto".into(),
            view: "fit".into(),
            exclusive_keyboard: default_exclusive_keyboard(),
        };
        prefs.validate()?;
        Ok(prefs)
    }

    fn validate(&mut self) -> Result<()> {
        self.name = self.name.trim().to_owned();
        if self.name.is_empty()
            || self.name.encode_utf16().count() > 128
            || self.name.chars().any(char::is_control)
        {
            return Err("invalid_name");
        }
        if !matches!(self.display_policy.as_str(), "follow" | "manual")
            || !(1024..=3840).contains(&self.width)
            || !(640..=2160).contains(&self.height)
            || (self.display_policy == "manual"
                && self.guest_scale == "2"
                && (self.width > 1920 || self.height > 1080))
            || !matches!(self.guest_scale.as_str(), "auto" | "1" | "2")
            || !matches!(self.view.as_str(), "fit" | "pixels")
        {
            return Err("invalid_display");
        }
        Ok(())
    }

    // A details window may submit its full draft after the guest edited one field.
    // Ignore unchanged draft fields and reject competing writes to the same field.
    fn merge(&mut self, changes: Changes, base: &Self) -> Result<()> {
        macro_rules! apply {
            ($($field:ident),*) => {$(
                if let Some(value) = changes.$field && value != base.$field {
                    if self.$field != base.$field && self.$field != value {
                        return Err("conflict");
                    }
                    self.$field = value;
                }
            )*};
        }
        apply!(
            name,
            display_policy,
            width,
            height,
            guest_scale,
            view,
            exclusive_keyboard
        );
        self.validate()
    }
}

#[derive(Debug, Deserialize)]
pub struct Base {
    id: String,
    revision: u64,
    #[serde(flatten)]
    prefs: Preferences,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Instance {
    id: String,
    runtime_id: String,
    runtime: PathBuf,
    data: PathBuf,
    data_key: String,
    version: String,
    build: String,
    revision: u64,
    #[serde(flatten)]
    prefs: Preferences,
}

impl Instance {
    fn dir(&self) -> Result<&Path> {
        let dir = self.data.parent().ok_or("library_error")?;
        if !self.data.is_absolute()
            || !self.runtime.is_absolute()
            || !valid_id(&self.id)
            || self.revision == 0
            || self.runtime_id.len() != 64
            || !self.runtime_id.bytes().all(lower_hex)
            || !dir.ends_with(&self.id)
            || !self.data.ends_with("Data")
            || self.data.starts_with(&self.runtime)
            || self.runtime.starts_with(&self.data)
        {
            return Err("library_error");
        }
        Ok(dir)
    }

    fn pin_data(&self) -> Result<fs::File> {
        let (pin, key) = storage::pin_data(&self.data)?;
        if storage::directory(&self.data).as_ref() != Some(&self.data) || key != self.data_key {
            return Err("data_unavailable");
        }
        Ok(pin)
    }

    fn current(&self) -> Result<Instance> {
        let current = read_instance(self.dir()?).map_err(|_| "data_unavailable")?;
        let mut expected = self.clone();
        if current.revision > self.revision {
            expected.prefs = current.prefs.clone();
            expected.revision = current.revision;
        }
        if current != expected {
            return Err("library_error");
        }
        Ok(current)
    }

    // A never-booted instance has no session lock. Import is read-only, so
    // don't create the file or initialize any part of the original volume.
    fn idle_volume(&self) -> Result<Option<fs::File>> {
        let path = self.data.join(".wsm-session.lock");
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(meta) if meta.is_file() => {}
            _ => return Err("data_unavailable"),
        }
        let file = fs::File::open(path).map_err(|_| "data_unavailable")?;
        file.try_lock_shared().map_err(|_| "instance_busy")?;
        Ok(Some(file))
    }
}

fn lower_hex(c: u8) -> bool {
    c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(lower_hex)
}

fn read_instance(dir: &Path) -> Result<Instance> {
    let path = dir.join("instance.json");
    let meta = fs::symlink_metadata(&path).map_err(|_| "invalid_instance")?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return Err("invalid_instance");
    }
    let bytes = fs::read(path).map_err(|_| "invalid_instance")?;
    let mut instance: Instance = serde_json::from_slice(&bytes).map_err(|_| "invalid_instance")?;
    instance.prefs.validate().map_err(|_| "invalid_instance")?;
    if instance.dir().map_err(|_| "invalid_instance")? != dir {
        // The guest's platform identity depends on the original volume path.
        return Err("instance_moved");
    }
    Ok(instance)
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub enum GuestAction {
    End,
    Reset,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Library {
    schema_version: u32,
    storage: PathBuf,
    #[serde(default = "default_threads")]
    download_threads: u32,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    skip_guest_confirmations: BTreeSet<GuestAction>,
    selected: String,
    // Keep the last known snapshot so unplugging an external disk preserves the list.
    instances: Vec<Instance>,
    // Recovery can overlap a disconnected drive. A settings change or a new
    // instance must not make that drive disappear from the next recovery pass.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pending_roots: BTreeSet<PathBuf>,
}

fn default_threads() -> u32 {
    6
}

// Created instances use storage roots. Explicit imports record an exact
// manifest so index recovery doesn't register every sibling in another library.
fn locations(root: &Path) -> Result<BTreeSet<PathBuf>> {
    match fs::read(root.join("locations.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "library_error"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(_) => Err("library_error"),
    }
}

impl Library {
    fn open(root: &Path) -> Result<Self> {
        let mut library: Self = match fs::read(root.join("library.json")) {
            Ok(data) => serde_json::from_slice(&data).map_err(|_| "library_error")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let storage = root.join("Instances");
                let mut pending_roots = locations(root)?;
                pending_roots.insert(storage.clone());
                Self {
                    schema_version: 1,
                    storage,
                    download_threads: default_threads(),
                    skip_guest_confirmations: BTreeSet::new(),
                    selected: String::new(),
                    instances: Vec::new(),
                    pending_roots,
                }
            }
            Err(_) => return Err("library_error"),
        };
        if library.schema_version != 1 || !library.storage.is_absolute() {
            return Err("library_error");
        }
        let mut recovered = Vec::new();
        for dir in std::mem::take(&mut library.pending_roots) {
            if dir.file_name().is_some_and(|n| n == "instance.json") && !dir.is_dir() {
                if let Some(folder) = dir.parent()
                    && storage::directory(folder).as_deref() == Some(folder)
                    && let Ok(instance) = read_instance(folder)
                {
                    recovered.push(instance);
                } else {
                    library.pending_roots.insert(dir);
                }
                continue;
            }
            if storage::directory(&dir).as_ref() != Some(&dir) {
                library.pending_roots.insert(dir);
                continue;
            }
            for entry in fs::read_dir(&dir).map_err(|_| "library_error")? {
                let entry = entry.map_err(|_| "library_error")?;
                if valid_id(&entry.file_name().to_string_lossy())
                    && entry.file_type().is_ok_and(|t| t.is_dir())
                    && let Ok(instance) = read_instance(&entry.path())
                {
                    recovered.push(instance);
                }
            }
        }
        recovered.sort_by(|a, b| a.id.cmp(&b.id));
        // A later creation can add the parent of an explicit import as a root.
        recovered.dedup();
        library.instances.extend(recovered);
        let mut ids = BTreeSet::new();
        for instance in &mut library.instances {
            instance.dir()?;
            if !ids.insert(instance.id.clone()) {
                return Err("library_error");
            }
            instance.prefs.validate().map_err(|_| "library_error")?;
            // instance.json is authoritative if a previous rename committed just
            // before the process exited without updating the index.
            if let Ok(newer) = instance.current() {
                *instance = newer;
            }
        }
        if !library.instances.iter().any(|i| i.id == library.selected) {
            library.selected = library
                .instances
                .first()
                .map(|i| i.id.clone())
                .unwrap_or_default();
        }
        Ok(library)
    }

    fn snapshot(&self) -> Value {
        json!({"ok":true,"storage":self.storage,"selected":self.selected,"instances":self.instances,
               "downloadThreads":self.download_threads.clamp(1,16)})
    }

    fn save(&self, root: &Path) -> Result<Value> {
        storage::save(&root.join("library.json"), self)?;
        Ok(self.snapshot())
    }

    fn find(&mut self, id: &str) -> Result<&mut Instance> {
        self.instances
            .iter_mut()
            .find(|i| i.id == id)
            .ok_or("not_found")
    }

    fn check_storage(&self, path: &Path) -> Result<()> {
        for i in &self.instances {
            if path.starts_with(&i.runtime) || path.starts_with(i.dir()?) {
                return Err("invalid_storage");
            }
        }
        // A directory needn't be in this library to belong to another boot or
        // a prepared system. Never place downloads or instance data inside it.
        if path.ancestors().any(|p| {
            p.join(".wsm-session.lock").is_file()
                || (p.join("instance.json").is_file() && p.join("Data").is_dir())
                || (p.join("manifest.json").is_file() && p.join("rootfs").is_dir())
        }) {
            return Err("invalid_storage");
        }
        Ok(())
    }

    fn membership(&self, root: &Path, runtime: &firmware::Runtime) -> firmware::Membership {
        use firmware::Membership;
        let mut links = self
            .instances
            .iter()
            .filter(|i| i.runtime == runtime.path)
            .peekable();
        if links.peek().is_none() && firmware::is_managed(root, &self.storage, runtime) {
            Membership::Managed
        } else if links.any(|i| i.runtime_id == runtime.id) {
            Membership::Linked
        } else {
            Membership::Registered
        }
    }

    fn check_firmware_deletion(&self, root: &Path, path: &Path) -> Result<()> {
        if root.starts_with(path)
            || self.storage.starts_with(path)
            || path.starts_with(root.join("DesktopData"))
        {
            return Err("firmware_mixed_directory");
        }
        for instance in &self.instances {
            let dir = instance.dir()?;
            if instance.runtime.starts_with(path)
                || path.starts_with(&instance.runtime)
                || dir.starts_with(path)
                || path.starts_with(dir)
            {
                return Err("firmware_in_use");
            }
        }
        let parent = path.parent().ok_or("firmware_mixed_directory")?;
        self.check_storage(parent)
            .map_err(|_| "firmware_mixed_directory")
    }

    fn registered(&self, candidate: &Instance) -> Result<bool> {
        for other in &self.instances {
            if other == candidate {
                return Ok(true);
            }
            if other.id == candidate.id || other.data_key == candidate.data_key {
                return Err("instance_conflict");
            }
        }
        Ok(false)
    }

    fn import(&mut self, root: &Path, instance: Instance) -> Result<Value> {
        self.selected = instance.id.clone();
        if self.registered(&instance)? {
            return self.save(root);
        }
        let dir = instance.dir()?;
        let parent = dir.parent().ok_or("invalid_instance")?;
        self.check_storage(parent)?;
        if dir.starts_with(root.join("DesktopData"))
            || root.starts_with(dir)
            || instance.runtime.starts_with(dir)
            || self.instances.iter().any(|i| {
                i.data.starts_with(dir)
                    || i.runtime.starts_with(dir)
                    || instance.runtime.starts_with(&i.data)
                    || i.data.starts_with(&instance.runtime)
            })
        {
            return Err("invalid_instance");
        }
        let mut roots = locations(root)?;
        if parent != root.join("Instances") && !roots.contains(parent) {
            roots.insert(dir.join("instance.json"));
            storage::save(&root.join("locations.json"), &roots)?;
        }
        self.instances.push(instance);
        self.save(root)
    }

    fn remove(
        &mut self,
        root: &Path,
        id: &str,
        delete: Option<(PathBuf, String)>,
    ) -> Result<Value> {
        let index = self
            .instances
            .iter()
            .position(|i| i.id == id)
            .ok_or("not_found")?;
        let instance = self.instances.remove(index);
        if self.selected == id {
            self.selected = self
                .instances
                .first()
                .map(|i| i.id.clone())
                .unwrap_or_default();
        }
        let Some((data, key)) = delete else {
            // Unlisting must also work for a disconnected drive.
            return self.save(root);
        };
        let dir = instance.dir()?;
        if data != instance.data
            || key != instance.data_key
            || storage::directory(dir).as_deref() != Some(dir)
            || root.starts_with(dir)
            || instance.runtime.starts_with(dir)
            || self
                .instances
                .iter()
                .any(|i| i.data.starts_with(dir) || i.runtime.starts_with(dir))
        {
            return Err("instance_moved");
        }
        let pin = instance.pin_data()?;
        instance.current()?;
        let idle = instance.idle_volume()?;
        // Detach the whole directory before committing the index. Never run
        // recursive deletion at the original, launchable path.
        let detached = dir.with_file_name(format!(".deleting-{id}"));
        if detached.try_exists().map_err(|_| "delete_failed")? {
            return Err("delete_failed");
        }
        drop(idle);
        drop(pin);
        fs::rename(dir, &detached).map_err(|_| "delete_failed")?;
        let commit = || {
            let mut moved = instance.clone();
            moved.data = detached.join("Data");
            if storage::directory(&detached).as_ref() != Some(&detached) {
                return Err("instance_moved");
            }
            // Recheck after releasing the Windows handles needed for rename.
            let _pin = moved.pin_data()?;
            let _idle = moved.idle_volume()?;
            self.save(root)
        };
        let mut result = commit().inspect_err(|_| {
            let _ = fs::rename(&detached, dir);
        })?;
        if fs::remove_dir_all(&detached).is_err() {
            result["cleanupPath"] = json!(detached);
        }
        Ok(result)
    }

    fn create(
        &mut self,
        root: &Path,
        storage: &Path,
        runtime: firmware::Runtime,
        prefs: Preferences,
    ) -> Result<Value> {
        self.check_storage(storage)?;
        if storage::directory(storage).as_deref() != Some(storage)
            || storage.starts_with(&runtime.path)
            || self
                .instances
                .iter()
                .any(|i| i.data.starts_with(&runtime.path) || runtime.path.starts_with(&i.data))
        {
            return Err("invalid_storage");
        }
        if storage != root.join("Instances") {
            let mut roots = locations(root)?;
            if roots.insert(storage.to_owned()) {
                storage::save(&root.join("locations.json"), &roots)?;
            }
        }
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| "library_error")?;
        let id = format!("{:032x}", u128::from_be_bytes(bytes));
        // The temporary directory already has its final random name. Register
        // only after both Data and instance.json exist on the requested volume.
        let dir = tempfile::Builder::new()
            .prefix(&id)
            .rand_bytes(0)
            .tempdir_in(storage)
            .map_err(|_| "invalid_storage")?;
        let data = dir.path().join("Data");
        fs::create_dir(&data).map_err(|_| "invalid_storage")?;
        // Hold the checked directory handle until both JSON files have been
        // published so a concurrent move cannot redirect the instance record.
        let (_pin, data_key) = storage::pin_data(&data)?;
        if storage::directory(&data).as_ref() != Some(&data) {
            return Err("invalid_storage");
        }
        let instance = Instance {
            id: id.clone(),
            runtime_id: runtime.id,
            runtime: runtime.path,
            data_key,
            data,
            version: runtime.version,
            build: runtime.build,
            prefs,
            revision: 1,
        };
        storage::save(&dir.path().join("instance.json"), &instance)?;
        self.selected = id;
        self.instances.push(instance);
        let result = self.save(root)?;
        let _ = dir.keep();
        Ok(result)
    }
}

fn storage_path(root: &Path, path: &Path) -> Result<PathBuf> {
    if path == root.join("Instances") && !path.exists() {
        fs::create_dir_all(path).map_err(|_| "invalid_storage")?;
    }
    let path = storage::directory(path).ok_or("invalid_storage")?;
    if path.starts_with(root.join("DesktopData")) {
        return Err("invalid_storage");
    }
    Ok(path)
}

pub fn execute(root: &Path, request: Request) -> Result<Value> {
    if !root.is_absolute() {
        return Err("library_error");
    }
    fs::create_dir_all(root).map_err(|_| "library_error")?;
    let root = storage::directory(root).ok_or("library_error")?;
    let root = root.as_path();
    let lock = || storage::lock(&root.join("library.lock"), true);
    let guard = lock()?;
    let mut lib = Library::open(root)?;
    match request {
        Request::List => Ok(lib.snapshot()),
        Request::GuestConfirmation { action, skip } => {
            if skip && lib.skip_guest_confirmations.insert(action) {
                lib.save(root)?;
            }
            Ok(json!({"ok":true, "skip":lib.skip_guest_confirmations.contains(&action)}))
        }
        Request::Catalog { storage } => {
            drop(guard);
            let storage = storage_path(root, storage.as_deref().unwrap_or(&lib.storage))?;
            lib.check_storage(&storage)?;
            storage::probe(&storage)?;
            let linked = lib
                .instances
                .iter()
                .map(|i| (i.runtime.as_path(), i.runtime_id.as_str()));
            Ok(firmware::catalog(root, &storage, linked))
        }
        Request::RemoveFirmware {
            ref runtime,
            ref runtime_id,
        }
        | Request::DeleteFirmware {
            ref runtime,
            ref runtime_id,
        } => {
            let delete = matches!(request, Request::DeleteFirmware { .. });
            let runtime = firmware::current(runtime, runtime_id)?;
            if delete {
                lib.check_firmware_deletion(root, &runtime.path)?;
            }
            let membership = lib.membership(root, &runtime);
            let detached = firmware::remove(root, &runtime, membership, delete)?;
            drop(guard);
            let mut result = json!({"ok":true});
            if let Some(path) = detached
                && fs::remove_dir_all(&path).is_err()
            {
                result["cleanupPath"] = json!(path);
            }
            Ok(result)
        }
        Request::Create { ref source, .. } | Request::PrepareFirmware { ref source, .. } => {
            let (prefs, catalog_only) = match &request {
                Request::Create {
                    name, catalog_only, ..
                } => (Some(Preferences::new(name.clone())?), *catalog_only),
                _ => (None, false),
            };
            let storage = storage_path(root, source.storage.as_deref().unwrap_or(&lib.storage))?;
            lib.check_storage(&storage)?;
            drop(guard);
            let cancel = match &request {
                Request::PrepareFirmware { cancel_event, .. } => cancel_event.as_deref(),
                _ => None,
            };
            let events = firmware::Events::new(source.progress, cancel)?;
            let runtime = match (&source.runtime, &source.ipsw) {
                (Some(path), None) => {
                    let path = storage::directory(path).ok_or("invalid_runtime")?;
                    if storage.starts_with(&path) {
                        return Err("invalid_storage");
                    }
                    storage::probe(&storage)?;
                    let runtime = if prefs.is_none() {
                        firmware::prepare_existing(
                            root,
                            &path,
                            source.runtime_id.as_deref(),
                            &events,
                        )?
                    } else if catalog_only {
                        if source.runtime_id.is_none() {
                            return Err("invalid_request");
                        }
                        firmware::quick_check(&path)?
                    } else {
                        firmware::verify(root, &path, &events)?
                    };
                    if let Some(expected) = &source.runtime_id
                        && expected != &runtime.id
                    {
                        return Err("runtime_changed");
                    }
                    runtime
                }
                (None, Some(path)) if !catalog_only && source.runtime_id.is_none() => {
                    storage::probe(&storage)?;
                    firmware::install(
                        root,
                        &storage,
                        path,
                        source.release.as_ref(),
                        source.allow_network,
                        &events,
                    )?
                }
                _ => return Err("invalid_request"),
            };
            let _guard = lock()?;
            // A concurrent deletion may have detached the verified directory.
            firmware::current(&runtime.path, &runtime.id)?;
            if let Some(prefs) = prefs {
                let mut latest = Library::open(root)?;
                if catalog_only {
                    // Recheck the catalog membership under the publication lock.
                    let source = latest.membership(root, &runtime);
                    firmware::require_ready(root, &runtime.path, &runtime.id, source)?;
                }
                events.stage("create");
                latest.create(root, &storage, runtime, prefs)
            } else {
                firmware::register(root, &runtime)
            }
        }
        Request::RemoveInstance { id } => lib.remove(root, &id, None),
        Request::DeleteInstance { id, data, data_key } => {
            lib.remove(root, &id, Some((data, data_key)))
        }
        Request::ImportInstance { path } => {
            let dir = storage::directory(&path).ok_or("invalid_instance")?;
            let _folder = storage::pin_data(&dir)?;
            let instance = read_instance(&dir)?;
            let _volume = instance.pin_data()?;
            if lib.registered(&instance)? {
                lib.selected = instance.id;
                return lib.save(root);
            }
            drop(guard);
            // Catch a busy source promptly without preventing another launcher
            // from starting it while we verify a large shared runtime.
            drop(instance.idle_volume()?);
            let runtime = firmware::verify(root, &instance.runtime, &firmware::Events::default())?;
            if runtime.id != instance.runtime_id
                || runtime.version != instance.version
                || runtime.build != instance.build
            {
                return Err("runtime_changed");
            }
            let _guard = lock()?;
            let mut lib = Library::open(root)?;
            let instance = instance.current()?;
            firmware::current(&instance.runtime, &instance.runtime_id)?;
            let _idle = instance.idle_volume()?;
            lib.import(root, instance)
        }
        Request::Select { id } => {
            lib.find(&id)?;
            lib.selected = id;
            lib.save(root)
        }
        Request::Settings {
            storage,
            download_threads,
        } => {
            if let Some(threads) = download_threads {
                if !(1..=16).contains(&threads) {
                    return Err("invalid_threads");
                }
                lib.download_threads = threads;
            }
            let path = storage_path(root, &storage)?;
            lib.check_storage(&path)?;
            storage::probe(&path)?;
            lib.storage = path;
            lib.save(root)
        }
        Request::Rename {
            id,
            revision,
            base,
            changes,
        } => {
            let instance = lib.find(&id)?;
            let _pin = instance.pin_data()?;
            instance.current()?;
            let previous = instance.prefs.clone();
            let base = match base {
                Some(b)
                    if b.id == id && b.revision == revision && revision <= instance.revision =>
                {
                    b.prefs
                }
                None if revision == instance.revision => previous.clone(),
                _ => return Err("conflict"),
            };
            instance.prefs.merge(changes, &base)?;
            if instance.prefs != previous {
                instance.revision = instance.revision.checked_add(1).ok_or("library_error")?;
                storage::save(&instance.dir()?.join("instance.json"), instance)?;
            }
            lib.save(root)
        }
        Request::Launch { id } => {
            let instance = lib.find(&id)?.current()?;
            firmware::require_ready(
                root,
                &instance.runtime,
                &instance.runtime_id,
                firmware::Membership::Launch,
            )?;
            drop(guard);
            let _pin = instance.pin_data()?;
            if firmware::quick_check(&instance.runtime)?.id != instance.runtime_id {
                return Err("runtime_changed");
            }
            Ok(json!({"ok":true,"instance":instance}))
        }
        Request::Inspect { .. } | Request::Online { .. } | Request::ProbeGraphics => {
            Err("invalid_request")
        }
    }
}
