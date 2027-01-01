use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::cache::arm64e_rewrite::read_cache_patches;
use crate::cache::dsc::sha256_file_with_progress;
use crate::error::{FwprepError, Result};
use crate::fsmeta::FsMetaIndex;
use crate::registry::deserialize_registry_bin;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestSubcache {
    pub filename: String,
    pub uuid: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub rebased_pointers: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestCacheSummary {
    pub main_cache: String,
    pub main_uuid: String,
    pub shared_region_start: u64,
    pub total_rebased_pointers: u64,
    pub instructions_scanned: u64,
    pub pac_rewritten: u64,
    pub tls_rewritten: u64,
    pub ldraa_fallback_svcs: u64,
    pub total_patches: usize,
    pub patches_sha256: String,
    pub subcaches: Vec<ManifestSubcache>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestFsSummary {
    pub fsmeta_sha256: String,
    pub total_entries: usize,
    pub files: usize,
    pub dirs: usize,
    pub symlinks: usize,
    pub remapped_host_names: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestRegistrySummary {
    pub registry_sha256: String,
    pub node_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrepManifest {
    pub schema_version: u32,
    pub product_version: String,
    pub product_build_version: String,
    pub device_class: String,
    pub fs: Option<ManifestFsSummary>,
    pub cache: Option<ManifestCacheSummary>,
    pub registry: Option<ManifestRegistrySummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_trust_cache_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cryptex_trust_cache_sha256: crate::trust_cache::CryptexDigests,
    pub data_initialized: bool,
}

impl PrepManifest {
    pub fn write_to_file(&self, path: impl AsRef<Path>) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)?;
        Ok(())
    }

    pub fn read_from_file(path: impl AsRef<Path>) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }
}

#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub verified_trust_cache_entries: usize,
    pub verified_subcaches: usize,
    pub verified_fsmeta_entries: usize,
    pub verified_registry_nodes: usize,
    pub verified_patches: usize,
}

/// Offline integrity verification of a prepared runtime directory (`manifest.json`, `fsmeta.bin`,
/// `registry.bin`, `StaticTrustCache.bin`, `cache/`, `cache_patches.bin`, and `Data/`).
pub fn verify_prepared_dir(dir: impl AsRef<Path>) -> Result<VerifyReport> {
    verify_prepared_dir_with_progress(dir, |_, _| Ok(()))
}

/// Report bytes hashed across the prepared shared cache files. Other stages
/// have no byte total and poll the same callback for cancellation.
pub fn verify_prepared_dir_with_progress(
    dir: impl AsRef<Path>,
    mut progress: impl FnMut(u64, u64) -> Result<()>,
) -> Result<VerifyReport> {
    progress(0, 0)?;
    let dir = dir.as_ref();
    let manifest_path = dir.join("manifest.json");
    let manifest = PrepManifest::read_from_file(&manifest_path)?;

    let mut report = VerifyReport {
        verified_trust_cache_entries: 0,
        verified_subcaches: 0,
        verified_fsmeta_entries: 0,
        verified_registry_nodes: 0,
        verified_patches: 0,
    };

    if let Some(expected) = &manifest.static_trust_cache_sha256 {
        let payload = fs::read(dir.join(crate::trust_cache::FILENAME))?;
        report.verified_trust_cache_entries =
            crate::trust_cache::verify_payload(&payload, expected)?;
    }
    for (volume, expected) in &manifest.cryptex_trust_cache_sha256 {
        let payload = fs::read(dir.join(volume.filename()))?;
        report.verified_trust_cache_entries +=
            crate::trust_cache::verify_payload(&payload, expected)?;
    }

    if let Some(fs_sum) = &manifest.fs {
        let fsmeta_path = dir.join("fsmeta.bin");
        let actual_sha = sha256_file_with_progress(&fsmeta_path, |_| progress(0, 0))?;
        if actual_sha != fs_sum.fsmeta_sha256 {
            return Err(FwprepError::integrity(
                "verify",
                format!(
                    "fsmeta.bin SHA-256 mismatch: expected {}, got {}",
                    fs_sum.fsmeta_sha256, actual_sha
                ),
            ));
        }
        let idx = FsMetaIndex::read_from_file(&fsmeta_path)?;
        if idx.entries.len() != fs_sum.total_entries {
            return Err(FwprepError::integrity(
                "verify",
                format!(
                    "fsmeta.bin entry count mismatch: expected {}, got {}",
                    fs_sum.total_entries,
                    idx.entries.len()
                ),
            ));
        }
        report.verified_fsmeta_entries = idx.entries.len();
    }

    if let Some(reg_sum) = &manifest.registry {
        let reg_path = dir.join("registry.bin");
        let actual_sha = sha256_file_with_progress(&reg_path, |_| progress(0, 0))?;
        if actual_sha != reg_sum.registry_sha256 {
            return Err(FwprepError::integrity(
                "verify",
                format!(
                    "registry.bin SHA-256 mismatch: expected {}, got {}",
                    reg_sum.registry_sha256, actual_sha
                ),
            ));
        }
        let tree = deserialize_registry_bin(&fs::read(&reg_path)?)?;
        if tree.node_count() != reg_sum.node_count {
            return Err(FwprepError::integrity(
                "verify",
                format!(
                    "registry.bin node count mismatch: expected {}, got {}",
                    reg_sum.node_count,
                    tree.node_count()
                ),
            ));
        }
        report.verified_registry_nodes = tree.node_count();
    }

    if let Some(cache_sum) = &manifest.cache {
        let cache_dir = dir.join("cache");
        let total = cache_sum
            .subcaches
            .iter()
            .try_fold(0u64, |sum, sc| sum.checked_add(sc.size_bytes))
            .ok_or_else(|| FwprepError::integrity("verify", "cache size overflow"))?;
        let mut done = 0u64;
        progress(done, total)?;
        for sc in &cache_sum.subcaches {
            let p = cache_dir.join(&sc.filename);
            let actual = sha256_file_with_progress(&p, |n| {
                done += n;
                if done < total {
                    progress(done, total)?;
                }
                Ok(())
            })?;
            if actual != sc.sha256 {
                return Err(FwprepError::integrity(
                    "verify",
                    format!(
                        "subcache '{}' SHA-256 mismatch: expected {}, got {}",
                        sc.filename, sc.sha256, actual
                    ),
                ));
            }
            report.verified_subcaches += 1;
        }
        if done == total {
            progress(done, total)?;
        }
        let patches_path = cache_dir.join("cache_patches.bin");
        let actual_p_sha = sha256_file_with_progress(&patches_path, |_| progress(0, 0))?;
        if actual_p_sha != cache_sum.patches_sha256 {
            return Err(FwprepError::integrity(
                "verify",
                format!(
                    "cache_patches.bin SHA-256 mismatch: expected {}, got {}",
                    cache_sum.patches_sha256, actual_p_sha
                ),
            ));
        }
        let patches = read_cache_patches(&patches_path)?;
        report.verified_patches = patches.len();
    }

    if manifest.data_initialized {
        let overrides_path =
            dir.join("Data/private/var/db/launchd.db/com.apple.launchd/overrides.plist");
        if !overrides_path.exists() {
            return Err(FwprepError::NotFound(format!(
                "missing expected launchd overrides.plist at {}",
                overrides_path.display()
            )));
        }
        let _ = plist::Value::from_file(&overrides_path)?;
    }

    Ok(report)
}
