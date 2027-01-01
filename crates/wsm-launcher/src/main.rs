//! Single-request, UTF-8 JSONL interface for the WinUI launcher.

mod firmware;
mod library;
mod storage;

use std::io;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FirmwareSource {
    runtime: Option<PathBuf>,
    ipsw: Option<PathBuf>,
    storage: Option<PathBuf>,
    #[serde(default)]
    allow_network: bool,
    #[serde(default)]
    progress: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Request {
    List,
    ProbeGraphics,
    Catalog {
        storage: Option<PathBuf>,
    },
    Inspect {
        ipsw: PathBuf,
    },
    Create {
        name: String,
        #[serde(flatten)]
        source: FirmwareSource,
    },
    PrepareFirmware {
        #[serde(flatten)]
        source: FirmwareSource,
    },
    ImportInstance {
        path: PathBuf,
    },
    Select {
        id: String,
    },
    Settings {
        storage: PathBuf,
    },
    Rename {
        id: String,
        revision: u64,
        base: Option<library::Base>,
        #[serde(flatten)]
        changes: library::Changes,
    },
    Launch {
        id: String,
    },
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn probe_graphics() -> Result<Value> {
    // Probe in this disposable process: reims keeps process-global callbacks,
    // device state and allocations for as long as its DLL is loaded.
    let exe = std::env::current_exe().map_err(|_| "components_missing")?;
    let mut bridge = wsm_vgpu::Reims::load(&exe.with_file_name("wsm_reims.dll"))
        .map_err(|_| "components_missing")?;
    let mut input = [0_u8; 64 * 4 * 4];
    for (i, byte) in input.iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    let mut output = [0_u8; 64 * 4 * 4];
    bridge
        .blit(64, 4, 256, &input, &mut output)
        .map_err(|_| "vulkan_unavailable")?;
    if output != input || bridge.device_info().is_err() {
        return Err("vulkan_unavailable");
    }
    Ok(json!({"ok":true}))
}

fn run() -> Result<Value> {
    let request = serde_json::from_reader(io::stdin().lock()).map_err(|_| "invalid_request")?;
    match request {
        #[cfg(all(windows, target_arch = "x86_64"))]
        Request::ProbeGraphics => probe_graphics(),
        Request::Inspect { ipsw } => firmware::inspect(&ipsw),
        request => {
            let root =
                PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("library_error")?).join("WSM");
            library::execute(&root, request)
        }
    }
}

fn main() {
    let response = run().unwrap_or_else(|error| json!({"ok":false, "error":error}));
    println!("{response}");
}
