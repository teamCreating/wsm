pub mod aea;
pub mod apfs;
pub mod cache;
pub mod codec;
pub mod data;
pub mod dmg;
pub mod error;
pub mod fsmeta;
pub mod ipsw;
pub mod manifest;
pub mod registry;
pub mod trust_cache;

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::aea::{
    AeaKeySource, AeaRandomReader, parse_aea_prologue_from_reader, parse_fcs_pem_private_key,
};
use crate::apfs::{ApfsContainer, ApfsNode};
use crate::cache::dsc::{prepare_shared_cache_with_options, sha256_file};
use crate::data::init_data_volume;
use crate::dmg::{BlockReader, DmgReader, SubBlockReader, find_apfs_partition};
use crate::error::{FwprepError, Result};
use crate::fsmeta::StreamingRootfsMaterializer;
use crate::ipsw::IpswArchive;
use crate::manifest::{
    ManifestCacheSummary, ManifestFsSummary, ManifestRegistrySummary, ManifestSubcache,
    PrepManifest,
};
use crate::registry::build_registry_from_im4p;

/// Configuration for the end-to-end `wsm-fwprep install` pipeline.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub ipsw_path: PathBuf,
    pub out_dir: PathBuf,
    pub board: String,
    pub aea_key: Option<[u8; 32]>,
    pub fcs_key_pem: Option<PathBuf>,
    pub cryptex_dmg_override: Option<PathBuf>,
    pub rewrite_code: bool,
    pub skip_system_os: bool,
}

/// Extract all APFS nodes from a UDIF DMG (auto-detecting GPT APFS partition or raw APFS).
pub fn extract_nodes_from_dmg(dmg_path: impl AsRef<Path>) -> Result<Vec<ApfsNode>> {
    let file = File::open(dmg_path.as_ref())?;
    let mut dmg = DmgReader::open(file)?;
    extract_nodes_from_block_reader(&mut dmg)
}

/// Extract all APFS nodes from any `BlockReader` (GPT+APFS or raw APFS).
pub fn extract_nodes_from_block_reader<B: BlockReader>(reader: &mut B) -> Result<Vec<ApfsNode>> {
    if let Some(part) = find_apfs_partition(reader)? {
        let mut sub = SubBlockReader::new(reader, part.byte_offset(), part.byte_length());
        let mut container = ApfsContainer::open(&mut sub)?;
        let dump = container.extract_volume(0)?;
        Ok(dump.nodes)
    } else {
        let mut container = ApfsContainer::open(reader)?;
        let dump = container.extract_volume(0)?;
        Ok(dump.nodes)
    }
}

const APP_LINK: &str = "/System/Cryptexes/App";
const APP_PREBOOT: &str = "/System/Volumes/Preboot/Cryptexes/App";

#[derive(Clone, Copy)]
enum Volume {
    System,
    OsCryptex,
    AppCryptex,
}

fn stream_container_to_rootfs<B: BlockReader>(
    container: &mut ApfsContainer<'_, B>,
    materializer: &mut StreamingRootfsMaterializer,
    volume: Volume,
) -> Result<()> {
    // The System volume normally supplies a symlink here. GuestVfs follows
    // it before looking up the bundle, so populate its target, not its children.
    let app_root = match materializer.symlink_target(APP_LINK) {
        Some("../../System/Volumes/Preboot/Cryptexes/App" | APP_PREBOOT) => APP_PREBOOT,
        Some(target) if matches!(volume, Volume::AppCryptex) => {
            return Err(FwprepError::unsupported(
                "AppOS",
                format!("mount link {target}"),
            ));
        }
        _ => APP_LINK,
    };
    container.stream_volume_to_rootfs(0, |meta, write_cb| {
        let norm = crate::fsmeta::normalize_guest_path(&meta.path);
        match volume {
            Volume::System => materializer.add_node(&norm, &meta, write_cb)?,
            Volume::OsCryptex => {
                if norm == "/" {
                    return Ok(());
                }
                let cryptex_path = format!("/System/Cryptexes/OS{norm}");
                materializer.add_node(&cryptex_path, &meta, write_cb)?;
                if norm.starts_with("/System/") {
                    materializer.add_alias(&norm, &cryptex_path);
                }
            }
            Volume::AppCryptex => {
                if norm == "/" {
                    let (parent, _) = app_root.rsplit_once('/').unwrap();
                    if !materializer.has_guest_path(parent) {
                        materializer.add_node(parent, &meta, None)?;
                    }
                }
                let path = format!("{app_root}{norm}");
                materializer.add_node(&path, &meta, write_cb)?;
                if norm == "/System/Applications/Safari.app" {
                    materializer.add_alias(
                        "/Applications/Safari.app",
                        "/System/Library/Templates/Data/Applications/Safari.app",
                    );
                }
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// Stream all APFS nodes from any `BlockReader` (GPT+APFS or raw APFS) directly into `materializer`.
pub fn stream_block_reader_to_rootfs<B: BlockReader>(
    reader: &mut B,
    materializer: &mut StreamingRootfsMaterializer,
    is_cryptex: bool,
) -> Result<()> {
    let volume = if is_cryptex {
        Volume::OsCryptex
    } else {
        Volume::System
    };
    stream_volume(reader, materializer, volume)
}

fn stream_volume<B: BlockReader>(
    reader: &mut B,
    materializer: &mut StreamingRootfsMaterializer,
    volume: Volume,
) -> Result<()> {
    if let Some(part) = find_apfs_partition(reader)? {
        let mut sub = SubBlockReader::new(reader, part.byte_offset(), part.byte_length());
        let mut container = ApfsContainer::open(&mut sub)?;
        stream_container_to_rootfs(&mut container, materializer, volume)
    } else {
        let mut container = ApfsContainer::open(reader)?;
        stream_container_to_rootfs(&mut container, materializer, volume)
    }
}

/// Resolve the AEA key source for an AEA entry inside an IPSW (checking `--aea-key`, `--fcs-key-pem`,
/// `<ipsw>.fcs.pem` cache, or fetching the public Apple WKMS `com.apple.wkms.fcs-key-url` via `curl.exe`).
fn resolve_aea_key_for_reader<R: Read + Seek>(
    reader: &mut R,
    base_offset: u64,
    opts: &InstallOptions,
) -> Result<AeaKeySource> {
    if let Some(sym) = opts.aea_key {
        return Ok(AeaKeySource::SymmetricKey(sym));
    }
    if let Some(pem_path) = &opts.fcs_key_pem {
        let pem = fs::read_to_string(pem_path)?;
        return Ok(AeaKeySource::FcsPrivateKey(parse_fcs_pem_private_key(
            &pem,
        )?));
    }

    let cache_pem_path = PathBuf::from(format!("{}.fcs.pem", opts.ipsw_path.display()));
    if let Ok(cached) = fs::read_to_string(&cache_pem_path)
        && let Ok(scalar) = parse_fcs_pem_private_key(&cached)
    {
        return Ok(AeaKeySource::FcsPrivateKey(scalar));
    }
    let pem_text = fetch_wkms(reader, base_offset)?;
    let scalar = parse_fcs_pem_private_key(&pem_text)?;
    let _ = fs::write(&cache_pem_path, &pem_text);
    Ok(AeaKeySource::FcsPrivateKey(scalar))
}

fn fetch_wkms<R: Read + Seek>(reader: &mut R, base_offset: u64) -> Result<String> {
    let prologue = parse_aea_prologue_from_reader(reader, base_offset)?;
    let url_bytes = prologue
        .auth_kv
        .get("com.apple.wkms.fcs-key-url")
        .ok_or_else(|| {
            FwprepError::NotFound(
                "AEA image has no com.apple.wkms.fcs-key-url; pass --aea-key or --fcs-key-pem"
                    .into(),
            )
        })?;
    let url = std::str::from_utf8(url_bytes)
        .map_err(|_| FwprepError::invalid("aea", "non-UTF-8 fcs-key-url"))?
        .trim_end_matches('\0')
        .trim();

    if !url.starts_with("https://wkms-public.apple.com/") {
        return Err(FwprepError::invalid("aea-fcs", "unsupported WKMS endpoint"));
    }
    #[cfg(windows)]
    let mut curl = {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot")
            .ok_or_else(|| FwprepError::NotFound("SystemRoot".into()))?;
        let mut command = Command::new(PathBuf::from(root).join("System32/curl.exe"));
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    };
    #[cfg(not(windows))]
    let mut curl = Command::new("curl");
    // Disable .curlrc, URL globbing and all redirects. Never expose the response
    // or the request URL through diagnostics.
    let output = curl
        .args([
            "-q",
            "-fgs",
            "--proto",
            "=https",
            "--max-time",
            "60",
            "--max-filesize",
            "16384",
            "--location",
            "--max-redirs",
            "0",
            url,
        ])
        .output()
        .map_err(|_| FwprepError::invalid("aea-fcs", "curl unavailable"))?;
    if !output.status.success() {
        return Err(FwprepError::invalid("aea-fcs", "WKMS request failed"));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| FwprepError::invalid("aea-fcs", "invalid WKMS response"))
}

/// Resolve the launcher's dependency before extracting a verified IPSW. Supply
/// the returned path as fcs_key_pem so install performs no implicit downloads.
/// The launcher uses a private, per-IPSW cache. An existing sidecar is read-only.
pub fn prepare_wkms(
    ipsw: &Path,
    board: &str,
    cache: &Path,
    allow_network: bool,
) -> Result<Option<PathBuf>> {
    let mut sidecar = ipsw.as_os_str().to_owned();
    sidecar.push(".fcs.pem");
    for path in [cache, Path::new(&sidecar)] {
        if let Ok(cached) = fs::read_to_string(path)
            && parse_fcs_pem_private_key(&cached).is_ok()
        {
            return Ok(Some(path.to_owned()));
        }
    }
    if !allow_network {
        return Ok(None);
    }
    let mut archive = IpswArchive::open(ipsw)?;
    let manifest = archive.parse_manifest(board)?;
    let image = manifest
        .cryptex_system_os_path
        .ok_or_else(|| FwprepError::NotFound("Cryptex1,SystemOS".into()))?;
    let (offset, _) = archive
        .stored_entry_range(&image)?
        .ok_or_else(|| FwprepError::unsupported("aea-fcs", "compressed AEA image"))?;
    let response = fetch_wkms(&mut File::open(ipsw)?, offset)?;
    parse_fcs_pem_private_key(&response)?;
    let parent = cache
        .parent()
        .ok_or_else(|| FwprepError::invalid("aea-fcs", "cache path"))?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(response.as_bytes())?;
    temp.persist(cache).map_err(|e| e.error)?;
    Ok(Some(cache.to_owned()))
}

/// A `Read + Seek` view over a `[base, base + len)` range of an underlying `File`.
struct FileRangeReader {
    file: File,
    base: u64,
    len: u64,
    pos: u64,
}

impl FileRangeReader {
    fn open(path: &Path, base: u64, len: u64) -> Result<Self> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(base))?;
        Ok(Self {
            file,
            base,
            len,
            pos: 0,
        })
    }
}

impl Read for FileRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let max = (self.len - self.pos).min(buf.len() as u64) as usize;
        let n = self.file.read(&mut buf[..max])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for FileRangeReader {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before start of range",
            ));
        }
        let clamped = next as u64;
        self.file.seek(SeekFrom::Start(self.base + clamped))?;
        self.pos = clamped;
        Ok(self.pos)
    }
}

impl BlockReader for FileRangeReader {
    fn total_len(&self) -> u64 {
        self.len
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(buf)?;
        Ok(())
    }
}

fn stream_image<R: BlockReader + Read + Seek>(
    mut reader: R,
    materializer: &mut StreamingRootfsMaterializer,
    volume: Volume,
) -> Result<()> {
    // AppOS can be a raw APFS container despite the .dmg suffix.
    // A UDIF with an uncompressed first chunk can also start with NXSB.
    let len = reader.total_len();
    if len >= 512 && reader.read_vec(len - 512, 4)? == dmg::KOLY_MAGIC {
        let mut dmg = DmgReader::open(reader)?;
        stream_volume(&mut dmg, materializer, volume)
    } else {
        stream_volume(&mut reader, materializer, volume)
    }
}

fn stream_ipsw_image_to_rootfs(
    archive: &mut IpswArchive,
    entry_name: &str,
    work_dir: &Path,
    opts: &InstallOptions,
    materializer: &mut StreamingRootfsMaterializer,
    volume: Volume,
) -> Result<()> {
    let extracted;
    let (path, start, len) = if let Some((start, len)) = archive.stored_entry_range(entry_name)? {
        (opts.ipsw_path.clone(), start, len)
    } else {
        // Deflated entries need a seekable copy only for the duration of this mount.
        extracted = tempfile::NamedTempFile::new_in(work_dir)?.into_temp_path();
        let path = archive.extract_entry_to_file(entry_name, &extracted)?;
        let len = path.metadata()?.len();
        (path, 0, len)
    };
    if entry_name.to_ascii_lowercase().ends_with(".aea") {
        let mut f = File::open(path)?;
        let key_src = resolve_aea_key_for_reader(&mut f, start, opts)?;
        let aea = AeaRandomReader::open_range(f, start, len, &key_src)?;
        stream_image(aea, materializer, volume)
    } else {
        stream_image(
            FileRangeReader::open(&path, start, len)?,
            materializer,
            volume,
        )
    }
}

fn extract_volumes(
    opts: &InstallOptions,
    archive: &mut IpswArchive,
    ipsw_manifest: &ipsw::IpswManifest,
    work_dir: &Path,
) -> Result<ManifestFsSummary> {
    let rootfs_dir = opts.out_dir.join("rootfs");
    let fsmeta_path = opts.out_dir.join("fsmeta.bin");
    let mut materializer = if opts.skip_system_os && fsmeta_path.exists() {
        let existing = crate::fsmeta::FsMetaIndex::read_from_file(&fsmeta_path)?;
        StreamingRootfsMaterializer::from_existing(&rootfs_dir, existing)?
    } else {
        StreamingRootfsMaterializer::new(&rootfs_dir)?
    };

    if !opts.skip_system_os {
        stream_ipsw_image_to_rootfs(
            archive,
            &ipsw_manifest.system_os_path,
            work_dir,
            opts,
            &mut materializer,
            Volume::System,
        )?;
    }

    if let Some(override_dmg) = &opts.cryptex_dmg_override {
        let f = File::open(override_dmg)?;
        let mut dmg = DmgReader::open(f)?;
        stream_block_reader_to_rootfs(&mut dmg, &mut materializer, true)?;
    } else if let Some(cryptex_entry) = &ipsw_manifest.cryptex_system_os_path {
        stream_ipsw_image_to_rootfs(
            archive,
            cryptex_entry,
            work_dir,
            opts,
            &mut materializer,
            Volume::OsCryptex,
        )?;
    }
    extract_app_cryptex(archive, ipsw_manifest, work_dir, opts, &mut materializer)?;
    write_catalog(&fsmeta_path, materializer)
}

fn extract_app_cryptex(
    archive: &mut IpswArchive,
    ipsw_manifest: &ipsw::IpswManifest,
    work_dir: &Path,
    opts: &InstallOptions,
    materializer: &mut StreamingRootfsMaterializer,
) -> Result<()> {
    if let Some(entry) = &ipsw_manifest.cryptex_app_os_path {
        stream_ipsw_image_to_rootfs(
            archive,
            entry,
            work_dir,
            opts,
            materializer,
            Volume::AppCryptex,
        )?;
    }
    Ok(())
}

fn write_catalog(
    path: &Path,
    mut materializer: StreamingRootfsMaterializer,
) -> Result<ManifestFsSummary> {
    // Keep the physical dyld cache where the loader expects it. macOS
    // accesses Safari.framework and WebKit through the Preboot symlink.
    const OS: &str = "/System/Cryptexes/OS";
    const MOUNT: &str = "/System/Volumes/Preboot/Cryptexes/OS";
    if matches!(
        materializer.symlink_target(OS),
        Some("../../System/Volumes/Preboot/Cryptexes/OS" | MOUNT)
    ) {
        materializer.alias_mount(OS, MOUNT)?;
    }
    let (index, stats) = materializer.finish();
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(&index.to_bytes())?;
    let fsmeta_sha256 = sha256_file(tmp.path())?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(ManifestFsSummary {
        fsmeta_sha256,
        total_entries: stats.total_entries,
        files: stats.files,
        dirs: stats.dirs,
        symlinks: stats.symlinks,
        remapped_host_names: stats.remapped_host_names,
    })
}

/// Extract the selected IPSW's read-only volumes without rebuilding dyld or Data.
pub fn extract_ipsw(opts: &InstallOptions) -> Result<ManifestFsSummary> {
    let mut archive = IpswArchive::open(&opts.ipsw_path)?;
    let source = archive.parse_manifest(&opts.board)?;
    fs::create_dir_all(&opts.out_dir)?;
    extract_volumes(opts, &mut archive, &source, &opts.out_dir)
}

/// Upgrade an existing runtime without replacing its OS, caches or user data.
pub fn add_app_cryptex(ipsw: &Path, dir: &Path) -> Result<ManifestFsSummary> {
    let manifest_path = dir.join("manifest.json");
    let bytes = fs::read(&manifest_path)?;
    let prepared: PrepManifest = serde_json::from_slice(&bytes)?;
    let mut archive = IpswArchive::open(ipsw)?;
    let source = archive.parse_manifest(&prepared.device_class)?;
    trust_cache::check_identity(&prepared, &source)?;
    if source.cryptex_app_os_path.is_none() {
        return Err(FwprepError::NotFound("Cryptex1,AppOS".into()));
    }
    let path = dir.join("fsmeta.bin");
    let old = prepared
        .fs
        .ok_or_else(|| FwprepError::invalid("AppOS", "no fsmeta digest"))?;
    if sha256_file(&path)? != old.fsmeta_sha256 {
        return Err(FwprepError::integrity("AppOS", "fsmeta SHA-256 mismatch"));
    }
    // Windows holds a read-only mapping while the desktop is running.
    fs::OpenOptions::new().write(true).open(&path)?;
    let existing = fsmeta::FsMetaIndex::read_from_file(&path)?;
    let mut materializer =
        StreamingRootfsMaterializer::from_existing(dir.join("rootfs"), existing)?;
    let opts = InstallOptions {
        ipsw_path: ipsw.to_owned(),
        out_dir: dir.to_owned(),
        board: prepared.device_class,
        aea_key: None,
        fcs_key_pem: None,
        cryptex_dmg_override: None,
        rewrite_code: false,
        skip_system_os: true,
    };
    let cryptexes = trust_cache::install_cryptexes(
        &mut archive,
        &source,
        dir,
        &prepared.cryptex_trust_cache_sha256,
    )?;
    extract_app_cryptex(&mut archive, &source, dir, &opts, &mut materializer)?;
    let summary = write_catalog(&path, materializer)?;
    let mut json: serde_json::Value = serde_json::from_slice(&bytes)?;
    json["fs"] = serde_json::to_value(&summary)?;
    if !cryptexes.is_empty() {
        json["cryptex_trust_cache_sha256"] = serde_json::to_value(cryptexes)?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut tmp, &json)?;
    tmp.persist(manifest_path).map_err(|e| e.error)?;
    Ok(summary)
}

/// Run the full Phase 1/2 offline preparation pipeline from an Apple Silicon macOS IPSW.
pub fn run_install(opts: &InstallOptions) -> Result<PrepManifest> {
    run_install_with_progress(opts, |_| {})
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallStage {
    Extract,
    Cache,
    Registry,
}

pub fn run_install_with_progress(
    opts: &InstallOptions,
    mut stage: impl FnMut(InstallStage),
) -> Result<PrepManifest> {
    fs::create_dir_all(&opts.out_dir)?;
    let work_dir = opts.out_dir.join(".work");
    fs::create_dir_all(&work_dir)?;

    let mut archive = IpswArchive::open(&opts.ipsw_path)?;
    let ipsw_manifest = archive.parse_manifest(&opts.board)?;
    if opts.skip_system_os && opts.out_dir.join("manifest.json").exists() {
        let prepared = PrepManifest::read_from_file(opts.out_dir.join("manifest.json"))?;
        trust_cache::check_identity(&prepared, &ipsw_manifest)?;
    }
    let trust_payload = ipsw_manifest
        .static_trust_cache
        .as_ref()
        .map(|asset| trust_cache::extract(&mut archive, asset))
        .transpose()?;
    if trust_payload.is_none() && opts.out_dir.join(trust_cache::FILENAME).exists() {
        return Err(FwprepError::invalid(
            "install",
            "refusing to reuse a stale StaticTrustCache.bin",
        ));
    }

    let rootfs_dir = opts.out_dir.join("rootfs");
    stage(InstallStage::Extract);
    let fs_summary = extract_volumes(opts, &mut archive, &ipsw_manifest, &work_dir)?;

    // 4. Prepare dyld_shared_cache_arm64e if present in rootfs
    let cache_summary = if let Some(main_dsc) = find_shared_cache_in_rootfs(&rootfs_dir) {
        stage(InstallStage::Cache);
        let cache_out = opts.out_dir.join("cache");
        let rep = prepare_shared_cache_with_options(&main_dsc, &cache_out, opts.rewrite_code)?;
        let patches_sha = sha256_file(cache_out.join("cache_patches.bin"))?;
        Some(ManifestCacheSummary {
            main_cache: rep.main_cache_name,
            main_uuid: rep.main_uuid,
            shared_region_start: rep.shared_region_start,
            total_rebased_pointers: rep.total_rebased_pointers,
            instructions_scanned: rep.rewrite_stats.instructions_scanned,
            pac_rewritten: rep.rewrite_stats.pac_rewritten,
            tls_rewritten: rep.rewrite_stats.tls_rewritten,
            ldraa_fallback_svcs: rep.rewrite_stats.ldraa_fallback_svcs,
            total_patches: rep.total_patches,
            patches_sha256: patches_sha,
            subcaches: rep
                .subcaches
                .into_iter()
                .map(|s| ManifestSubcache {
                    filename: s.filename,
                    uuid: s.uuid,
                    sha256: s.sha256,
                    size_bytes: s.size_bytes,
                    rebased_pointers: s.rebased_pointers,
                })
                .collect(),
        })
    } else {
        None
    };

    // 5. Build IOKit registry.bin from DeviceTree IM4P
    let registry_summary = if let Some(dt_entry) = &ipsw_manifest.device_tree_path {
        stage(InstallStage::Registry);
        let im4p_bytes = archive.read_entry_bytes(dt_entry)?;
        let reg_path = opts.out_dir.join("registry.bin");
        let tree = build_registry_from_im4p(&im4p_bytes, &reg_path, None)?;
        Some(ManifestRegistrySummary {
            registry_sha256: sha256_file(&reg_path)?,
            node_count: tree.node_count(),
        })
    } else {
        None
    };

    // 6. Initialize writable Data/ directory
    let _data_rep = init_data_volume(opts.out_dir.join("Data"), &ipsw_manifest.device_class)?;

    // Clean up temporary .work directory
    let _ = fs::remove_dir_all(&work_dir);

    // 7. Write manifest.json
    let cryptex_trust_cache_sha256 = trust_cache::install_cryptexes(
        &mut archive,
        &ipsw_manifest,
        &opts.out_dir,
        &Default::default(),
    )?;
    let manifest = PrepManifest {
        schema_version: 1,
        product_version: ipsw_manifest.product_version,
        product_build_version: ipsw_manifest.product_build_version,
        device_class: ipsw_manifest.device_class,
        fs: Some(fs_summary),
        cache: cache_summary,
        registry: registry_summary,
        cryptex_trust_cache_sha256,
        static_trust_cache_sha256: trust_payload
            .as_deref()
            .map(|payload| trust_cache::install(&opts.out_dir, payload))
            .transpose()?,
        data_initialized: true,
    };
    manifest.write_to_file(opts.out_dir.join("manifest.json"))?;
    Ok(manifest)
}

fn find_shared_cache_in_rootfs(rootfs_dir: &Path) -> Option<PathBuf> {
    let candidates = [
        "System/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64e",
        "System/Library/dyld/dyld_shared_cache_arm64e",
        "System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64e",
    ];
    for rel in candidates {
        let p = rootfs_dir.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}
