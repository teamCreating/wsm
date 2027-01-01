use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use wsm_fwprep::aea::parse_aea_key_str;
use wsm_fwprep::cache::dsc::prepare_shared_cache;
use wsm_fwprep::data::init_data_volume;
use wsm_fwprep::fsmeta::materialize_rootfs;
use wsm_fwprep::manifest::verify_prepared_dir;
use wsm_fwprep::registry::build_registry_from_im4p;
use wsm_fwprep::{InstallOptions, extract_nodes_from_dmg, run_install};

#[derive(Parser, Debug)]
#[command(
    name = "wsm-fwprep",
    version,
    about = "Pure Rust offline Apple Silicon macOS IPSW firmware preparation toolchain for WSM"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Print the selected BuildIdentity as JSON, without extraction or network I/O
    Inspect {
        #[arg(long)]
        ipsw: PathBuf,
        #[arg(long, default_value = "j313ap")]
        board: String,
    },

    /// End-to-end IPSW preparation: unpack rootfs, prepare shared cache, compile registry.bin & Data/
    Install {
        /// Path to official Apple Silicon macOS .ipsw file
        #[arg(long)]
        ipsw: PathBuf,
        /// Output directory (e.g. ./runtime-out)
        #[arg(long)]
        out: PathBuf,
        /// Target Apple Silicon board or device class (default: j313ap / MacBookAir10,1)
        #[arg(long, default_value = "j313ap")]
        board: String,
        /// Optional 32-byte AEA symmetric key (64-char hex or base64) for AEA images
        #[arg(long)]
        aea_key: Option<String>,
        /// Optional PKCS#8 PEM P-256 private key file for Apple WKMS FCS unwrapping
        #[arg(long)]
        fcs_key_pem: Option<PathBuf>,
        /// Optional pre-decrypted Cryptex1,SystemOS .dmg override for offline workflows
        #[arg(long)]
        cryptex_dmg: Option<PathBuf>,
        /// Enable legacy static arm64e PAC/TLS code rewriting (disabled by default for Dynarmic)
        #[arg(long, default_value_t = false)]
        rewrite_code: bool,
        /// Reuse existing extracted System OS rootfs/ and fsmeta.bin, refreshing Cryptex + cache + manifest
        #[arg(long, default_value_t = false)]
        skip_system_os: bool,
    },

    /// Extract APFS rootfs/ and fsmeta.bin from an IPSW or standalone DMG files
    Extract {
        /// Path to .ipsw file (optional if --system-dmg is given)
        #[arg(long)]
        ipsw: Option<PathBuf>,
        /// Standalone System OS .dmg path
        #[arg(long)]
        system_dmg: Option<PathBuf>,
        /// Optional standalone Cryptex1,SystemOS .dmg path
        #[arg(long)]
        cryptex_dmg: Option<PathBuf>,
        /// Target board when extracting from --ipsw
        #[arg(long, default_value = "j313ap")]
        board: String,
        /// Output directory where rootfs/ and fsmeta.bin will be written
        #[arg(long)]
        out: PathBuf,
    },

    /// Rebase dyld_shared_cache_arm64e (+ subcaches) to slide 0 and rewrite arm64e PAC/TLS instructions
    Cache {
        /// Path to main dyld_shared_cache_arm64e file
        #[arg(long)]
        cache: PathBuf,
        /// Output directory for prepared cache files and cache_patches.bin
        #[arg(long)]
        out: PathBuf,
    },

    /// Compile DeviceTree.*.im4p into binary registry.bin with WSM virtual display & HID nodes
    Registry {
        /// Path to DeviceTree.*.im4p file
        #[arg(long)]
        im4p: PathBuf,
        /// Output path for registry.bin
        #[arg(long)]
        out: PathBuf,
        /// Optional JSON dump path for human inspection
        #[arg(long)]
        dump_json: Option<PathBuf>,
    },

    /// Initialize writable macOS Data/ directory and launchd service overrides
    Data {
        /// Output Data directory path
        #[arg(long)]
        out: PathBuf,
        /// Target board identifier
        #[arg(long, default_value = "j313ap")]
        board: String,
    },

    /// Add matching static and Cryptex trust caches from an IPSW to an existing runtime
    TrustCache {
        #[arg(long)]
        ipsw: PathBuf,
        /// Runtime containing manifest.json, which supplies the board and build
        #[arg(long)]
        dir: PathBuf,
    },

    /// Add the matching App cryptex (including Safari) to an existing runtime
    AppCryptex {
        #[arg(long)]
        ipsw: PathBuf,
        #[arg(long)]
        dir: PathBuf,
    },

    /// Inspect old decmpfs type 9 extraction errors. Only replace zero-filled copies with --apply.
    RepairInline {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        apply: bool,
    },

    /// Verify manifest.json, fsmeta.bin, registry.bin, trust cache, shared caches, and Data/
    Verify {
        /// Prepared runtime output directory containing manifest.json
        #[arg(long)]
        dir: PathBuf,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> wsm_fwprep::error::Result<()> {
    match cli.command {
        Commands::Inspect { ipsw, board } => {
            let info = wsm_fwprep::ipsw::inspect(&ipsw, &board)?;
            println!("{}", serde_json::to_string(&info)?);
        }
        Commands::Install {
            ipsw,
            out,
            board,
            aea_key,
            fcs_key_pem,
            cryptex_dmg,
            rewrite_code,
            skip_system_os,
        } => {
            let parsed_key = match aea_key {
                Some(s) => Some(parse_aea_key_str(&s)?),
                None => None,
            };
            let manifest = run_install(&InstallOptions {
                ipsw_path: ipsw,
                out_dir: out.clone(),
                board,
                aea_key: parsed_key,
                fcs_key_pem,
                cryptex_dmg_override: cryptex_dmg,
                rewrite_code,
                skip_system_os,
            })?;
            println!(
                "Prepared macOS {} ({}) for {} -> {}",
                manifest.product_version,
                manifest.product_build_version,
                manifest.device_class,
                out.display()
            );
            if let Some(fs_sum) = &manifest.fs {
                println!(
                    "  rootfs: {} entries ({} files, {} dirs, {} symlinks, {} remapped)",
                    fs_sum.total_entries,
                    fs_sum.files,
                    fs_sum.dirs,
                    fs_sum.symlinks,
                    fs_sum.remapped_host_names
                );
            }
            if let Some(c) = &manifest.cache {
                println!(
                    "  cache: {} ({} subcaches), {} pointers rebased, {} PAC + {} TLS instructions rewritten",
                    c.main_uuid,
                    c.subcaches.len(),
                    c.total_rebased_pointers,
                    c.pac_rewritten,
                    c.tls_rewritten
                );
            }
            if let Some(r) = &manifest.registry {
                println!("  registry.bin: {} DeviceTree nodes", r.node_count);
            }
        }
        Commands::Extract {
            ipsw,
            system_dmg,
            cryptex_dmg,
            board,
            out,
        } => {
            if system_dmg.is_none()
                && let Some(ipsw_path) = ipsw
            {
                let summary = wsm_fwprep::extract_ipsw(&InstallOptions {
                    ipsw_path,
                    out_dir: out.clone(),
                    board,
                    aea_key: None,
                    fcs_key_pem: None,
                    cryptex_dmg_override: cryptex_dmg,
                    rewrite_code: false,
                    skip_system_os: false,
                })?;
                println!(
                    "Extracted {} entries -> {}",
                    summary.total_entries,
                    out.display()
                );
                return Ok(());
            }
            let Some(dmg_path) = system_dmg else {
                return Err(wsm_fwprep::error::FwprepError::invalid(
                    "cli",
                    "extract requires either --ipsw or --system-dmg",
                ));
            };
            let sys_nodes = extract_nodes_from_dmg(&dmg_path)?;

            let cry_nodes = if let Some(cdmg) = cryptex_dmg {
                extract_nodes_from_dmg(&cdmg)?
            } else {
                Vec::new()
            };

            let (idx, stats) = materialize_rootfs(&sys_nodes, &cry_nodes, out.join("rootfs"))?;
            idx.write_to_file(out.join("fsmeta.bin"))?;
            println!(
                "Extracted {} entries ({} files, {} symlinks, {} remapped) -> {}",
                stats.total_entries,
                stats.files,
                stats.symlinks,
                stats.remapped_host_names,
                out.display()
            );
        }
        Commands::Cache { cache, out } => {
            let rep = prepare_shared_cache(&cache, &out)?;
            println!(
                "Prepared shared cache {} ({} files): {} pointers rebased, {} PAC + {} TLS instructions rewritten ({} fallback SVCs)",
                rep.main_uuid,
                rep.subcaches.len(),
                rep.total_rebased_pointers,
                rep.rewrite_stats.pac_rewritten,
                rep.rewrite_stats.tls_rewritten,
                rep.rewrite_stats.ldraa_fallback_svcs
            );
        }
        Commands::Registry {
            im4p,
            out,
            dump_json,
        } => {
            let raw = fs::read(&im4p)?;
            let tree = build_registry_from_im4p(&raw, &out, dump_json.as_deref())?;
            println!(
                "Compiled registry.bin ({} nodes) -> {}",
                tree.node_count(),
                out.display()
            );
        }
        Commands::Data { out, board } => {
            let rep = init_data_volume(&out, &board)?;
            println!(
                "Initialized Data volume ({} dirs, {} disabled services) -> {}",
                rep.created_dirs,
                rep.disabled_services,
                out.display()
            );
        }
        Commands::TrustCache { ipsw, dir } => {
            let count = wsm_fwprep::trust_cache::add_to_runtime(&ipsw, &dir)?;
            let prepared =
                wsm_fwprep::manifest::PrepManifest::read_from_file(dir.join("manifest.json"))?;
            println!(
                "Prepared {} ({count} entries)",
                dir.join(wsm_fwprep::trust_cache::FILENAME).display()
            );
            for volume in prepared.cryptex_trust_cache_sha256.keys() {
                println!("Prepared {}", dir.join(volume.filename()).display());
            }
        }
        Commands::AppCryptex { ipsw, dir } => {
            let summary = wsm_fwprep::add_app_cryptex(&ipsw, &dir)?;
            println!(
                "Installed App cryptex, {} catalog entries",
                summary.total_entries
            );
        }
        Commands::RepairInline { dir, apply } => {
            let report = wsm_fwprep::fsmeta::repair_inline(&dir, apply)?;
            println!(
                "{} files {}. {} already correct, {} mismatches left untouched",
                report.recoverable,
                if apply { "restored" } else { "recoverable" },
                report.correct,
                report.conflicts
            );
        }
        Commands::Verify { dir } => {
            let rep = verify_prepared_dir(&dir)?;
            println!(
                "Verified {}: {} subcaches, {} fsmeta entries, {} registry nodes, {} instruction patches, {} trust cache entries OK",
                dir.display(),
                rep.verified_subcaches,
                rep.verified_fsmeta_entries,
                rep.verified_registry_nodes,
                rep.verified_patches,
                rep.verified_trust_cache_entries
            );
        }
    }
    Ok(())
}
