use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};

use plist::Value;
use zip::ZipArchive;

use crate::error::{FwprepError, Result};
use crate::trust_cache::Cryptex;

#[derive(Debug, Clone)]
pub struct StaticTrustCache {
    pub path: String,
    pub digest: [u8; 48],
}

/// Metadata extracted from `BuildManifest.plist` for a selected target identity.
#[derive(Debug, Clone)]
pub struct IpswManifest {
    pub product_version: String,
    pub product_build_version: String,
    pub device_class: String,
    pub board_id: Option<String>,
    pub system_os_path: String,
    pub cryptex_system_os_path: Option<String>,
    pub cryptex_app_os_path: Option<String>,
    pub device_tree_path: Option<String>,
    pub static_trust_cache: Option<StaticTrustCache>,
    pub cryptex_trust_caches: Vec<(Cryptex, StaticTrustCache)>,
}

/// Read the selected identity without extracting images, resolving external
/// dependencies or writing beside the original IPSW. This is not a digest check.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IpswInfo {
    pub version: String,
    pub build: String,
    pub board: String,
    pub size: u64,
    pub has_device_tree: bool,
    pub has_system_cryptex: bool,
    pub has_app_cryptex: bool,
    pub trust_caches: usize,
}

pub fn inspect(path: &Path, board: &str) -> Result<IpswInfo> {
    let mut archive = IpswArchive::open(path)?;
    let identity = archive.parse_manifest(board)?;
    Ok(IpswInfo {
        version: identity.product_version,
        build: identity.product_build_version,
        board: identity.device_class,
        size: path.metadata()?.len(),
        has_device_tree: identity.device_tree_path.is_some(),
        has_system_cryptex: identity.cryptex_system_os_path.is_some(),
        has_app_cryptex: identity.cryptex_app_os_path.is_some(),
        trust_caches: usize::from(identity.static_trust_cache.is_some())
            + identity.cryptex_trust_caches.len(),
    })
}

/// Reader over an Apple IPSW (ZIP64) archive.
pub struct IpswArchive {
    archive: ZipArchive<BufReader<File>>,
}

impl IpswArchive {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path.as_ref())?;
        let reader = BufReader::new(file);
        let archive = ZipArchive::new(reader)?;
        Ok(Self { archive })
    }

    /// List all entry names in the ZIP archive.
    pub fn entry_names(&self) -> Vec<String> {
        self.archive.file_names().map(ToString::to_string).collect()
    }

    /// Read a small entry (e.g. `BuildManifest.plist`, `DeviceTree.*.im4p`) into memory.
    pub fn read_entry_bytes(&mut self, name: &str) -> Result<Vec<u8>> {
        self.read_entry_bounded(name, 128 << 20)
    }

    pub(crate) fn read_entry_bounded(&mut self, name: &str, limit: u64) -> Result<Vec<u8>> {
        let mut entry = self
            .archive
            .by_name(name)
            .map_err(|_| FwprepError::NotFound(format!("IPSW entry '{name}'")))?;
        let size = entry.size();
        if size > limit {
            return Err(FwprepError::invalid(
                "ipsw",
                format!("entry '{name}' exceeds {limit} bytes"),
            ));
        }
        let mut buf = Vec::with_capacity(size as usize);
        entry.by_ref().take(size + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 != size {
            return Err(FwprepError::integrity(
                "ipsw",
                format!("size mismatch for '{name}'"),
            ));
        }
        Ok(buf)
    }

    /// Return `(data_start_offset, uncompressed_size)` if the entry is stored uncompressed
    /// (`CompressionMethod::Stored`), allowing direct streaming random access without extracting
    /// multi-GiB files to disk or RAM.
    pub fn stored_entry_range(&mut self, name: &str) -> Result<Option<(u64, u64)>> {
        let entry = self
            .archive
            .by_name(name)
            .map_err(|_| FwprepError::NotFound(format!("IPSW entry '{name}'")))?;
        if entry.compression() == zip::CompressionMethod::Stored {
            Ok(Some((entry.data_start(), entry.size())))
        } else {
            Ok(None)
        }
    }

    /// Stream-extract a potentially multi-GiB entry (System DMG / Cryptex AEA) to disk
    /// without buffering the whole payload in RAM.
    pub fn extract_entry_to_file(&mut self, name: &str, dest: impl AsRef<Path>) -> Result<PathBuf> {
        let dest = dest.as_ref().to_path_buf();
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut entry = self
            .archive
            .by_name(name)
            .map_err(|_| FwprepError::NotFound(format!("IPSW entry '{name}'")))?;
        let mut out = File::create(&dest)?;
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        loop {
            let n = entry.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
        }
        out.flush()?;
        Ok(dest)
    }

    /// Parse `BuildManifest.plist` and select the best matching `BuildIdentity` for `board`
    /// (e.g. `j313ap`, or product type `MacBookAir10,1`).
    pub fn parse_manifest(&mut self, board: &str) -> Result<IpswManifest> {
        let raw = self.read_entry_bytes("BuildManifest.plist")?;
        parse_build_manifest(&raw, board)
    }
}

/// Parse `BuildManifest.plist` bytes directly (also used in unit/integration tests).
pub fn parse_build_manifest(plist_bytes: &[u8], preferred_board: &str) -> Result<IpswManifest> {
    let val = Value::from_reader(std::io::Cursor::new(plist_bytes))?;
    let root = val
        .as_dictionary()
        .ok_or_else(|| FwprepError::invalid("ipsw", "BuildManifest.plist root is not a dict"))?;

    let product_version = root
        .get("ProductVersion")
        .and_then(Value::as_string)
        .unwrap_or("unknown")
        .to_string();
    let product_build_version = root
        .get("ProductBuildVersion")
        .and_then(Value::as_string)
        .unwrap_or("unknown")
        .to_string();

    let identities = root
        .get("BuildIdentities")
        .and_then(Value::as_array)
        .ok_or_else(|| FwprepError::invalid("ipsw", "missing BuildIdentities array"))?;

    if identities.is_empty() {
        return Err(FwprepError::invalid("ipsw", "BuildIdentities is empty"));
    }

    // Never silently fall back to the first identity for an unknown board.
    let board = if preferred_board.eq_ignore_ascii_case("MacBookAir10,1") {
        "j313ap"
    } else {
        preferred_board
    };
    let selected = identities
        .iter()
        .find(|id| identity_matches(id, board))
        .ok_or_else(|| FwprepError::NotFound(format!("BuildIdentity for '{preferred_board}'")))?;

    let id_dict = selected
        .as_dictionary()
        .ok_or_else(|| FwprepError::invalid("ipsw", "BuildIdentity is not a dict"))?;

    let info = id_dict.get("Info").and_then(Value::as_dictionary);
    let device_class = info
        .and_then(|d| d.get("DeviceClass"))
        .and_then(Value::as_string)
        .ok_or_else(|| FwprepError::invalid("ipsw", "BuildIdentity missing DeviceClass"))?
        .to_string();

    let board_id = id_dict
        .get("ApBoardID")
        .and_then(Value::as_string)
        .map(ToString::to_string);

    let manifest = id_dict
        .get("Manifest")
        .and_then(Value::as_dictionary)
        .ok_or_else(|| FwprepError::invalid("ipsw", "BuildIdentity missing Manifest dict"))?;

    let system_os_path = extract_manifest_path(manifest, "OS")
        .ok_or_else(|| FwprepError::NotFound("Manifest.OS.Info.Path".into()))?;
    let cryptex_system_os_path = extract_manifest_path(manifest, "Cryptex1,SystemOS");
    let cryptex_app_os_path = extract_manifest_path(manifest, "Cryptex1,AppOS");
    let device_tree_path = extract_manifest_path(manifest, "DeviceTree");
    let trust_cache = |key: &str| -> Result<Option<StaticTrustCache>> {
        let Some(entry) = manifest.get(key) else {
            return Ok(None);
        };
        let path = extract_manifest_path(manifest, key)
            .ok_or_else(|| FwprepError::NotFound(format!("Manifest.{key}.Info.Path")))?;
        let digest = entry
            .as_dictionary()
            .and_then(|d| d.get("Digest"))
            .and_then(Value::as_data)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| {
                FwprepError::invalid("ipsw", format!("expected {key} SHA-384 Digest"))
            })?;
        Ok(Some(StaticTrustCache { path, digest }))
    };
    let mut cryptex_trust_caches = Vec::new();
    for (volume, key) in [
        (Cryptex::System, "Cryptex1,SystemTrustCache"),
        (Cryptex::App, "Cryptex1,AppTrustCache"),
    ] {
        if let Some(asset) = trust_cache(key)? {
            cryptex_trust_caches.push((volume, asset));
        }
    }

    Ok(IpswManifest {
        product_version,
        product_build_version,
        device_class,
        board_id,
        system_os_path,
        cryptex_system_os_path,
        cryptex_app_os_path,
        device_tree_path,
        static_trust_cache: trust_cache("StaticTrustCache")?,
        cryptex_trust_caches,
    })
}

fn identity_matches(identity: &Value, board: &str) -> bool {
    let Some(dict) = identity.as_dictionary() else {
        return false;
    };
    let class = dict
        .get("Info")
        .and_then(Value::as_dictionary)
        .and_then(|info| info.get("DeviceClass"));
    !board.is_empty()
        && [class, dict.get("ApBoardID")]
            .into_iter()
            .flatten()
            .filter_map(Value::as_string)
            .any(|name| name.eq_ignore_ascii_case(board))
}

fn extract_manifest_path(manifest: &plist::Dictionary, key: &str) -> Option<String> {
    manifest
        .get(key)
        .and_then(Value::as_dictionary)
        .and_then(|entry| entry.get("Info"))
        .and_then(Value::as_dictionary)
        .and_then(|info| info.get("Path"))
        .and_then(Value::as_string)
        .map(ToString::to_string)
}
