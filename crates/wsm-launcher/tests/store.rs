//! Exercise the same request/response and disk format used by the launcher.
//! No guest processes, network, real library or Apple firmware are involved.
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wsm_fwprep::{
    cache::arm64e_rewrite::write_cache_patches,
    fsmeta::FsMetaIndex,
    registry::{DeviceTreeNode, serialize_registry_bin},
};

fn request(root: &Path, input: Value) -> Value {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wsm-launcher-store"))
        .env("LOCALAPPDATA", root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let text = std::str::from_utf8(&output.stdout).unwrap();
    let mut lines = text
        .lines()
        .map(|s| serde_json::from_str::<Value>(s).unwrap())
        .collect::<Vec<_>>();
    let result = lines.pop().unwrap();
    if input["progress"] == true {
        let mut expected = Vec::new();
        if input["catalogOnly"] != true {
            expected.push(json!({"stage":"verify","version":"27.3","build":"26C62",
                "board":"j313ap","model":"MacBook Air (M1, Late 2020)"}));
            if result["verificationCancelled"] != true {
                expected.push(json!({"stage":"verify","done":0,"total":512}));
                expected.push(json!({"stage":"verify","done":512,"total":512}));
            }
        }
        if input["op"] == "create" {
            expected.push(json!({"stage":"create"}));
        }
        assert_eq!(lines, expected);
    } else {
        assert!(lines.is_empty());
    }
    result
}

fn prepared(runtime: &Path) {
    let write = |relative: &str, data: &[u8]| {
        let path = runtime.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
        format!("{:x}", Sha256::digest(data))
    };
    let fs_digest = write("fsmeta.bin", &FsMetaIndex { entries: vec![] }.to_bytes());
    let registry = serialize_registry_bin(&DeviceTreeNode::new("root"));
    let reg_digest = write("registry.bin", &registry);
    let mut payload = [0u8; 48];
    payload[0] = 2;
    payload[20] = 1;
    let trust_digest = write("StaticTrustCache.bin", &payload);
    write("CryptexSystemTrustCache.bin", &payload);
    write("CryptexAppTrustCache.bin", &payload);
    for file in [
        "rootfs/sbin/launchd",
        "rootfs/usr/lib/dyld",
        "rootfs/System/Library/PrivateFrameworks/SkyLight.framework/Versions/A/Resources/WindowServer",
        "rootfs/System/Library/CoreServices/Setup Assistant.app/Contents/MacOS/Setup Assistant",
        "rootfs/System/Library/CoreServices/Setup Assistant.app/Contents/SharedSupport/SetupAssistantSpringboard",
    ] {
        write(file, b"test");
    }
    write(
        "Data/private/var/db/launchd.db/com.apple.launchd/overrides.plist",
        br#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict/></plist>"#,
    );
    write("Data/Users/wsm/marker", b"do not copy");
    let mut cache = [0u8; 512];
    cache[..8].copy_from_slice(b"dyld_v1 ");
    let cache_digest = write("cache/dyld_shared_cache_arm64e", &cache);
    write(
        "rootfs/System/Library/dyld/dyld_shared_cache_arm64e",
        &cache,
    );
    let patches = runtime.join("cache/cache_patches.bin");
    write_cache_patches(&patches, &[]).unwrap();
    let patches_digest = format!("{:x}", Sha256::digest(fs::read(patches).unwrap()));
    let uuid = "00000000-0000-0000-0000-000000000000";
    let manifest = json!({
        "schema_version":1, "product_version":"27.3", "product_build_version":"26C62",
        "device_class":"j313ap", "data_initialized":true,
        "cache":{"main_cache":"dyld_shared_cache_arm64e","main_uuid":uuid,"shared_region_start":0,
            "total_rebased_pointers":0,"instructions_scanned":0,"pac_rewritten":0,
            "tls_rewritten":0,"ldraa_fallback_svcs":0,"total_patches":0,
            "patches_sha256":patches_digest,"subcaches":[
                {"filename":"dyld_shared_cache_arm64e","uuid":uuid,"sha256":cache_digest,
                 "size_bytes":512,"rebased_pointers":0}]},
        "fs":{"fsmeta_sha256":fs_digest,"total_entries":0,"files":0,"dirs":0,"symlinks":0,"remapped_host_names":0},
        "registry":{"registry_sha256":reg_digest,"node_count":1},
        "static_trust_cache_sha256":trust_digest,
        "cryptex_trust_cache_sha256":{"App":trust_digest,"System":trust_digest}
    });
    write("manifest.json", manifest.to_string().as_bytes());
}

fn create(root: &Path) -> Value {
    let result = request(
        root,
        json!({"op":"create","name":" 工作室 ","runtime":root.join("系统"),"progress":true}),
    );
    assert_eq!(result["ok"], true, "{result}");
    let instance = result["instances"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(instance["id"], result["selected"]);
    assert_eq!(instance["name"], "工作室");
    assert_eq!(instance["view"], "fit");
    assert_eq!(instance["exclusiveKeyboard"], true);
    assert!(
        fs::read_dir(instance["data"].as_str().unwrap())
            .unwrap()
            .next()
            .is_none()
    );
    instance
}

#[test]
fn guest_confirmations_are_independent_and_survive_relaunch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let check = |action| request(root, json!({"op":"guestConfirmation","action":action}));
    let skip = |action| {
        request(
            root,
            json!({"op":"guestConfirmation","action":action,"skip":true}),
        )
    };
    assert_eq!(check("end")["skip"], false);
    assert_eq!(check("reset")["skip"], false);
    assert_eq!(skip("reset")["skip"], true);
    assert_eq!(check("reset")["skip"], true);
    assert_eq!(check("end")["skip"], false);
    assert_eq!(skip("end")["skip"], true);
    assert_eq!(check("reset")["skip"], true);
    assert_eq!(check("end")["skip"], true);
}

#[test]
fn download_threads_default_to_six_and_survive_relaunch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let list = || request(root, json!({"op":"list"}));
    let state = list();
    assert_eq!(state["downloadThreads"], 6);
    for threads in [1, 16, 8, 0, 17] {
        let result = request(
            root,
            json!({"op":"settings","storage":state["storage"],"downloadThreads":threads}),
        );
        if (1..=16).contains(&threads) {
            assert_eq!(list()["downloadThreads"], threads);
        } else {
            assert_eq!(result["error"], "invalid_threads");
            assert_eq!(list()["downloadThreads"], 8);
        }
    }
}

#[test]
fn firmware_catalog_keeps_distinct_model_and_build() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (board, build) in [
        ("j293ap", "25D123"),
        ("j575cap", "26C62"),
        ("j833ctap", "26C91"),
    ] {
        let path = root.join(board);
        prepared(&path);
        let file = path.join("manifest.json");
        let mut m: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        m["device_class"] = json!(board);
        m["product_build_version"] = json!(build);
        fs::write(&file, m.to_string()).unwrap();
        let response = request(root, json!({"op":"prepareFirmware","runtime":path}));
        assert_eq!(response["board"], board, "{response}");
        assert_eq!(response["build"], build);
    }
    let catalog = || request(root, json!({"op":"catalog"}));
    let original = catalog();
    let rows = original["runtimes"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row["model"] == row["board"]));
    assert!(rows.iter().all(|row| row.get("variant").is_none()));

    let devices = root.join("WSM/IpswCatalog/devices.json");
    fs::create_dir_all(devices.parent().unwrap()).unwrap();
    let cache = json!([
        {"identifier":"MacBookPro17,1","boardconfig":"J293AP","name":"MacBook Pro (M1, 2020)"},
        {"identifier":"Mac16,9","boardconfig":"J575cAP","name":"Mac Studio (2025)"},
        {"identifier":"Mac15,14","boardconfig":"J575dAP","name":"Mac Studio (2025)"},
        {"identifier":"iPhone18,2","boardconfig":"J833ctAP","name":"Phone"}
    ]);
    fs::write(&devices, cache.to_string()).unwrap();
    let mut expected = original.clone();
    expected["runtimes"][0]["model"] = cache[0]["name"].clone();
    expected["runtimes"][1]["model"] = cache[1]["name"].clone();
    expected["runtimes"][1]["variant"] = cache[1]["identifier"].clone();
    assert_eq!(catalog(), expected);
    let selected = request(
        root,
        json!({"op":"prepareFirmware","runtime":root.join("j575cap")}),
    );
    assert_eq!(selected["model"], expected["runtimes"][1]["model"]);
    assert_eq!(selected["variant"], expected["runtimes"][1]["variant"]);

    fs::write(&devices, b"invalid").unwrap();
    assert_eq!(catalog(), original);
}

#[test]
fn firmware_registration_survives_restart_without_creating_an_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    prepared(&runtime);
    let catalog = || request(root, json!({"op":"catalog"}));
    let register = || request(root, json!({"op":"prepareFirmware","runtime":runtime}));
    let empty = catalog();
    assert_eq!(empty["runtimes"], json!([]));
    assert!(empty.get("url").is_none());
    let response = register();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(register(), response);
    let manifest = fs::read(runtime.join("manifest.json")).unwrap();
    let mut entry = json!({
        "runtime":response["runtime"],
        "runtimeId":format!("{:x}", Sha256::digest(&manifest)),
        "version":"27.3", "build":"26C62", "board":"j313ap"
    });
    assert_eq!(
        Path::new(entry["runtime"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        runtime.canonicalize().unwrap()
    );
    let mut expected = entry.clone();
    expected["ok"] = json!(true);
    expected["verificationCancelled"] = json!(false);
    expected["model"] = json!("MacBook Air (M1, Late 2020)");
    assert_eq!(response, expected);
    assert_eq!(request(root, json!({"op":"list"}))["instances"], json!([]));
    let linked = catalog();
    entry["model"] = json!("MacBook Air (M1, Late 2020)");
    entry["ready"] = json!(true);
    assert_eq!(linked["runtimes"], json!([entry]));
    let offline = root.join("offline");
    fs::rename(&runtime, &offline).unwrap();
    assert_eq!(catalog(), empty);
    fs::rename(&offline, &runtime).unwrap();
    assert_eq!(catalog(), linked);
    let a = create(root);
    assert_eq!(a["runtimeId"], response["runtimeId"]);
    assert_eq!(catalog(), linked);
    assert_eq!(
        fs::read(runtime.join("Data/Users/wsm/marker")).unwrap(),
        b"do not copy"
    );
}

fn firmware_action(root: &Path, op: &str, row: &Value) -> Value {
    request(
        root,
        json!({"op":op,"runtime":row["runtime"],"runtimeId":row["runtimeId"]}),
    )
}

#[test]
fn firmware_removal_and_deletion_are_scoped_to_the_selected_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("系统");
    let other = root.join("copy");
    prepared(&path);
    prepared(&other);
    let register = |path: &Path| request(root, json!({"op":"prepareFirmware","runtime":path}));
    let row = register(&path);
    let copy = register(&other);
    assert_eq!(row["runtimeId"], copy["runtimeId"]);
    let catalog = || request(root, json!({"op":"catalog"}))["runtimes"].clone();
    let delete = || firmware_action(root, "deleteFirmware", &row);
    assert_eq!(firmware_action(root, "removeFirmware", &row)["ok"], true);
    assert!(path.join("manifest.json").is_file());
    assert_eq!(catalog().as_array().unwrap().len(), 1);
    assert_eq!(catalog()[0]["runtime"], copy["runtime"]);
    assert_eq!(delete()["error"], "runtime_changed");
    assert_eq!(register(&path), row);

    let unrelated = path.join("keep.ipsw");
    fs::write(&unrelated, b"unrelated").unwrap();
    assert_eq!(delete()["error"], "firmware_mixed_directory");
    assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
    fs::rename(unrelated, root.join("keep.ipsw")).unwrap();
    assert_eq!(delete(), json!({"ok":true}));
    assert!(!path.exists());
    assert!(root.join("keep.ipsw").is_file());
    assert_eq!(catalog().as_array().unwrap().len(), 1);
    assert_eq!(catalog()[0]["runtime"], copy["runtime"]);
    assert!(other.join("manifest.json").is_file());
}

#[test]
#[cfg(windows)]
fn firmware_deletion_rolls_back_when_the_catalog_cannot_be_committed() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root.join("system");
    prepared(&path);
    let row = request(root, json!({"op":"prepareFirmware","runtime":path}));
    let catalog = || request(root, json!({"op":"catalog"}));
    let before = catalog();
    let _reader = fs::File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(root.join("WSM/runtimes.json"))
        .unwrap();
    assert_eq!(
        firmware_action(root, "deleteFirmware", &row)["error"],
        "library_error"
    );
    assert_eq!(catalog(), before);
    assert!(path.join("manifest.json").is_file());
}

#[test]
fn unlisted_managed_firmware_stays_hidden_until_added_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let path = root
        .join("WSM/Runtimes")
        .join(format!("j313ap-26C62-{}-v1", "a".repeat(64)));
    prepared(&path);
    let catalog = || request(root, json!({"op":"catalog"}))["runtimes"].clone();
    let row = catalog()[0].clone();
    let installer = fs::File::create(root.join(format!("WSM/{}.lock", "a".repeat(64)))).unwrap();
    installer.try_lock().unwrap();
    for op in ["removeFirmware", "deleteFirmware"] {
        assert_eq!(firmware_action(root, op, &row)["error"], "busy");
    }
    drop(installer);
    assert_eq!(firmware_action(root, "removeFirmware", &row)["ok"], true);
    assert_eq!(catalog(), json!([]));
    let stale = json!({"op":"create","name":"A","catalogOnly":true,
        "runtime":row["runtime"],"runtimeId":row["runtimeId"]});
    assert_eq!(request(root, stale)["error"], "invalid_runtime");
    assert_eq!(firmware_action(root, "prepareFirmware", &row)["ok"], true);
    assert_eq!(catalog()[0], row);
    assert_eq!(
        firmware_action(root, "deleteFirmware", &row),
        json!({"ok":true})
    );
    assert!(!path.exists());
    assert_eq!(catalog(), json!([]));
}

#[test]
fn unlisting_keeps_existing_instances_launchable_but_never_clears_a_failed_check() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    prepared(&runtime);
    let instance = create(root);
    let launch = || request(root, json!({"op":"launch","id":instance["id"]}));
    let catalog = || request(root, json!({"op":"catalog"}))["runtimes"].clone();
    let row = catalog()[0].clone();
    assert_eq!(
        firmware_action(root, "deleteFirmware", &row)["error"],
        "firmware_in_use"
    );
    assert_eq!(firmware_action(root, "removeFirmware", &row)["ok"], true);
    assert_eq!(catalog(), json!([]));
    assert_eq!(launch()["instance"], instance);
    let stale = json!({"op":"create","name":"A","catalogOnly":true,
        "runtime":row["runtime"],"runtimeId":row["runtimeId"]});
    assert_eq!(request(root, stale)["error"], "invalid_runtime");
    assert_eq!(firmware_action(root, "prepareFirmware", &row)["ok"], true);
    assert_eq!(catalog()[0], row);
    fs::write(runtime.join("registry.bin"), b"corrupt").unwrap();
    assert_eq!(
        firmware_action(root, "prepareFirmware", &row)["error"],
        "invalid_runtime"
    );
    assert_eq!(firmware_action(root, "removeFirmware", &row)["ok"], true);
    assert_eq!(catalog(), json!([]));
    assert_eq!(launch()["error"], "invalid_runtime");
    assert!(Path::new(instance["data"].as_str().unwrap()).is_dir());
}

#[test]
fn firmware_actions_reject_a_replaced_catalog_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    prepared(&runtime);
    let link = || request(root, json!({"op":"prepareFirmware","runtime":runtime}));
    let catalog = || request(root, json!({"op":"catalog"}));
    assert_eq!(link()["ok"], true);
    let row = catalog()["runtimes"][0].clone();
    let check = || {
        request(
            root,
            json!({"op":"prepareFirmware","runtime":row["runtime"],"runtimeId":row["runtimeId"]}),
        )
    };
    let create = || {
        request(
            root,
            json!({"op":"create","name":"工作室","runtime":row["runtime"],"runtimeId":row["runtimeId"]}),
        )
    };
    assert_eq!(check()["runtimeId"], row["runtimeId"]);
    let snapshot = create();
    assert_eq!(snapshot["instances"][0]["runtimeId"], row["runtimeId"]);

    let file = runtime.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    manifest["device_class"] = json!("j293ap");
    fs::write(file, manifest.to_string()).unwrap();
    for op in ["removeFirmware", "deleteFirmware"] {
        assert_eq!(firmware_action(root, op, &row)["error"], "runtime_changed");
    }
    assert_eq!(check()["error"], "runtime_changed");
    assert_eq!(create()["error"], "runtime_changed");
    assert_eq!(request(root, json!({"op":"list"})), snapshot);
    assert_eq!(catalog()["runtimes"], json!([]));
    let replacement = link();
    assert_eq!(replacement["board"], "j293ap");
    assert_ne!(replacement["runtimeId"], row["runtimeId"]);
}

#[test]
fn firmware_catalog_prefers_managed_system_and_rechecks_registered_identities() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let catalog = || request(root, json!({"op":"catalog"}));
    let runtime = root.join("系统");
    prepared(&runtime);
    let instance = create(root);
    let managed = root
        .join("WSM/Runtimes")
        .join(format!("j313ap-26C62-{}-v1", "a".repeat(64)));
    prepared(&managed);
    let discovered = catalog();
    assert_eq!(discovered["runtimes"].as_array().unwrap().len(), 2);
    assert_eq!(
        Path::new(discovered["runtimes"][0]["runtime"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        managed.canonicalize().unwrap()
    );
    assert_eq!(discovered["runtimes"][1]["runtime"], instance["runtime"]);
    let register = |path: &Path| request(root, json!({"op":"prepareFirmware","runtime":path}));
    assert_eq!(
        register(&managed)["runtime"],
        discovered["runtimes"][0]["runtime"]
    );
    assert_eq!(register(&runtime)["runtime"], instance["runtime"]);
    assert_eq!(catalog(), discovered);

    // A managed directory name alone cannot override a registered identity.
    let file = managed.join("manifest.json");
    let original = fs::read(&file).unwrap();
    let mut replacement = original.clone();
    replacement.push(b' ');
    fs::write(&file, &replacement).unwrap();
    let replacement_id = format!("{:x}", Sha256::digest(&replacement));
    assert_eq!(catalog()["runtimes"].as_array().unwrap().len(), 1);
    let rejected = request(
        root,
        json!({"op":"create","name":"A","catalogOnly":true,
        "runtime":managed,"runtimeId":replacement_id}),
    );
    assert_eq!(rejected["error"], "invalid_runtime");
    fs::write(&file, original).unwrap();

    // A replacement at the same path is unavailable until explicitly verified.
    let path = runtime.join("manifest.json");
    let mut changed: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    changed["product_build_version"] = json!("another-build");
    fs::write(&path, changed.to_string()).unwrap();
    assert_eq!(catalog()["runtimes"].as_array().unwrap().len(), 1);
    let fresh = register(&runtime);
    assert_eq!(fresh["build"], "another-build", "{fresh}");
    assert_ne!(fresh["runtimeId"], instance["runtimeId"]);
    assert_eq!(catalog()["runtimes"][1]["runtimeId"], fresh["runtimeId"]);
    assert_eq!(
        request(root, json!({"op":"launch","id":instance["id"]}))["error"],
        "runtime_changed"
    );
    fs::rename(&managed, root.join("offline")).unwrap();
    assert_eq!(catalog()["runtimes"].as_array().unwrap().len(), 1);
    assert_eq!(catalog()["runtimes"][0]["build"], "another-build");
}

#[test]
fn firmware_registration_rejects_invalid_sources_and_preserves_broken_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    let register = || request(root, json!({"op":"prepareFirmware","runtime":runtime}));
    prepared(&runtime);
    // The quick file checks alone cannot catch this digest mismatch.
    fs::write(runtime.join("registry.bin"), b"corrupt").unwrap();
    assert_eq!(register()["error"], "invalid_runtime");
    let ipsw = root.join("bad.ipsw");
    fs::write(&ipsw, b"bad").unwrap();
    assert_eq!(
        request(root, json!({"op":"prepareFirmware","ipsw":ipsw}))["error"],
        "invalid_ipsw"
    );
    assert_eq!(fs::read(ipsw).unwrap(), b"bad");
    let catalog = request(root, json!({"op":"catalog"}));
    assert_eq!(catalog["runtimes"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["runtimes"][0]["ready"], false);
    prepared(&runtime);
    let index = root.join("WSM/runtimes.json");
    fs::write(&index, b"corrupt").unwrap();
    assert_eq!(register()["error"], "library_error");
    assert_eq!(
        request(root, json!({"op":"catalog"}))["error"],
        "library_error"
    );
    assert_eq!(fs::read(index).unwrap(), b"corrupt");
}

#[test]
fn catalog_only_creation_requires_an_available_matching_system() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("external");
    let storage = root.join("custom");
    fs::create_dir(&storage).unwrap();
    prepared(&runtime);
    let id = format!(
        "{:x}",
        Sha256::digest(fs::read(runtime.join("manifest.json")).unwrap())
    );
    let create =
        || json!({"op":"create","catalogOnly":true,"name":"A","runtime":runtime,"runtimeId":id});
    let catalog = || request(root, json!({"op":"catalog"}));
    let check = || {
        request(
            root,
            json!({"op":"prepareFirmware","runtime":runtime,"runtimeId":id,"storage":storage}),
        )
    };
    assert_eq!(request(root, create())["error"], "invalid_runtime");
    let mut missing_id = create();
    missing_id.as_object_mut().unwrap().remove("runtimeId");
    assert_eq!(request(root, missing_id)["error"], "invalid_request");
    assert_eq!(check()["ok"], true);
    assert_eq!(catalog()["runtimes"][0]["ready"], true);
    let mut first = create();
    first["progress"] = true.into();
    let created = request(root, first);
    assert_eq!(created["instances"][0]["runtimeId"], id);

    // A live check blocks a stale picker. The OS releases the lock if its
    // worker is interrupted, with no persistent verification requirement.
    let path = fs::read_dir(root.join("WSM"))
        .unwrap()
        .flatten()
        .find(|entry| entry.file_name().to_string_lossy().starts_with("verify-"))
        .unwrap()
        .path();
    let held = fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    held.try_lock().unwrap();
    assert_eq!(catalog()["runtimes"][0]["ready"], false);
    assert_eq!(
        firmware_action(root, "removeFirmware", &catalog()["runtimes"][0])["error"],
        "busy"
    );
    assert_eq!(request(root, create())["error"], "busy");
    assert_eq!(check()["error"], "busy");
    drop(held);
    assert_eq!(catalog()["runtimes"][0]["ready"], true);

    // A known failed hash must outweigh an existing instance pointing at the
    // same unchanged manifest. Only a successful retry clears that failure.
    let file = runtime.join("registry.bin");
    let valid = fs::read(&file).unwrap();
    fs::write(&file, b"corrupt").unwrap();
    assert_eq!(check()["error"], "invalid_runtime");
    fs::write(&file, valid).unwrap();
    assert_eq!(catalog()["runtimes"][0]["ready"], false);
    assert_eq!(request(root, create())["error"], "invalid_runtime");
    let launch = || request(root, json!({"op":"launch","id":created["selected"]}));
    assert_eq!(launch()["error"], "invalid_runtime");
    assert_eq!(check()["ok"], true);
    assert_eq!(catalog()["runtimes"][0]["ready"], true);
    assert_eq!(launch()["ok"], true);
    let mut wrong_id = create();
    wrong_id["runtimeId"] = json!("a".repeat(64));
    assert_eq!(request(root, wrong_id)["error"], "runtime_changed");
    assert_eq!(request(root, json!({"op":"list"})), created);
}

#[cfg(windows)]
#[test]
fn cancelling_verification_preserves_basic_checks_and_allows_catalog_creation() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("system");
    prepared(&runtime);
    let name = format!(
        r"Local\WSM.Verify.{{{:08x}-1111-2222-3333-123456789abc}}",
        std::process::id()
    );
    let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
    let raw = unsafe { CreateEventW(std::ptr::null(), 1, 1, wide.as_ptr()) };
    assert!(!raw.is_null());
    let event = unsafe { OwnedHandle::from_raw_handle(raw) };
    let add = || json!({"op":"prepareFirmware","runtime":runtime,"cancelEvent":name});
    let mut action = add();
    action["progress"] = true.into();
    let result = request(root, action.clone());
    assert_eq!(result["verificationCancelled"], true, "{result}");
    assert_eq!(
        request(root, json!({"op":"catalog"}))["runtimes"][0]["ready"],
        true
    );
    let create = json!({"op":"create","name":"A","runtime":runtime,"runtimeId":result["runtimeId"],
        "catalogOnly":true,"progress":true});
    assert_eq!(request(root, create)["ok"], true);
    action["runtimeId"] = result["runtimeId"].clone();
    assert_ne!(unsafe { ResetEvent(event.as_raw_handle()) }, 0);
    assert_eq!(
        request(root, action.clone())["verificationCancelled"],
        false
    );
    assert_ne!(unsafe { SetEvent(event.as_raw_handle()) }, 0);
    assert_eq!(request(root, action)["verificationCancelled"], true);
    let mut stale = add();
    stale["runtimeId"] = json!("b".repeat(64));
    assert_eq!(request(root, stale)["error"], "runtime_changed");
    fs::remove_file(runtime.join("rootfs/sbin/launchd")).unwrap();
    assert_eq!(request(root, add())["error"], "invalid_runtime");
    // Restoring the file allows a retry, but cancelling a retry cannot erase
    // an actual failure even when the manifest and basic checks now match.
    prepared(&runtime);
    assert_eq!(request(root, add())["error"], "invalid_runtime");
    assert_eq!(
        request(root, json!({"op":"catalog"}))["runtimes"][0]["ready"],
        false
    );
}

#[test]
fn verification_can_stop_inside_a_cache_file() {
    use wsm_fwprep::{error::FwprepError, manifest::verify_prepared_dir_with_progress};
    let tmp = tempfile::tempdir().unwrap();
    let runtime = tmp.path();
    prepared(runtime);
    let size = 2 << 20;
    let cache = vec![0u8; size];
    fs::write(runtime.join("cache/dyld_shared_cache_arm64e"), &cache).unwrap();
    let path = runtime.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let entry = &mut manifest["cache"]["subcaches"][0];
    entry["size_bytes"] = size.into();
    entry["sha256"] = json!(format!("{:x}", Sha256::digest(&cache)));
    fs::write(&path, manifest.to_string()).unwrap();
    let mut seen = 0;
    let result = verify_prepared_dir_with_progress(runtime, |done, total| {
        if done != 0 {
            assert_eq!(total, size as u64);
            seen = done;
            return Err(FwprepError::VerificationCancelled);
        }
        Ok(())
    });
    assert!(matches!(result, Err(FwprepError::VerificationCancelled)));
    assert!(seen > 0 && seen < size as u64);
    wsm_fwprep::manifest::verify_prepared_dir(runtime).unwrap();
}

#[test]
fn shared_runtime_independent_data_selection_and_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    prepared(&root.join("系统"));
    assert_eq!(request(root, json!({"op":"list"}))["selected"], "");
    let a = create(root);
    let b = create(root);
    assert_ne!(a["id"], b["id"]);
    assert_ne!(a["data"], b["data"]);
    assert_eq!(a["runtimeId"], b["runtimeId"]);
    let catalog = request(root, json!({"op":"catalog"}));
    assert_eq!(catalog["runtimes"][0]["runtime"], a["runtime"]);
    assert_eq!(catalog["runtimes"][0]["build"], a["build"]);
    let run = request(root, json!({"op":"launch","id":a["id"]}));
    assert_eq!(run["instance"], a);
    assert_eq!(request(root, json!({"op":"list"}))["selected"], b["id"]);
    request(root, json!({"op":"select","id":a["id"]}));
    assert_eq!(request(root, json!({"op":"list"}))["selected"], a["id"]);
    fs::remove_file(root.join("WSM/library.json")).unwrap();
    let rebuilt = request(root, json!({"op":"list"}));
    assert_eq!(rebuilt["instances"].as_array().unwrap().len(), 2);
    assert_eq!(rebuilt["selected"], rebuilt["instances"][0]["id"]);
}

#[test]
fn merge_independent_edits_and_reject_conflicts_without_switching_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    prepared(&root.join("系统"));
    let a = create(root);
    let b = create(root);
    let id = &a["id"];
    let changed = request(
        root,
        json!({"op":"rename","id":id,"revision":1,"view":"pixels","guestScale":"2","exclusiveKeyboard":false}),
    );
    assert_eq!(changed["instances"][0]["revision"], 2);
    let saved = request(
        root,
        json!({"op":"rename","id":id,"revision":1,"base":a,"name":"新名称","view":"fit","exclusiveKeyboard":true}),
    );
    assert_eq!(saved["selected"], b["id"]);
    assert_eq!(saved["instances"][0]["name"], "新名称");
    assert_eq!(saved["instances"][0]["view"], "pixels");
    assert_eq!(saved["instances"][0]["exclusiveKeyboard"], false);
    assert_eq!(saved["instances"][1]["exclusiveKeyboard"], true);
    assert_eq!(saved["instances"][0]["revision"], 3);
    for edit in [
        json!({"op":"rename","id":id,"revision":1,"name":"旧值"}),
        json!({"op":"rename","id":id,"revision":1,"base":a,"name":"冲突"}),
        json!({"op":"rename","id":id,"revision":1,"base":b,"height":900}),
    ] {
        assert_eq!(request(root, edit)["error"], "conflict");
    }
    let invalid = request(
        root,
        json!({"op":"rename","id":id,"revision":3,"displayPolicy":"manual","width":3840}),
    );
    assert_eq!(invalid["error"], "invalid_display");
    assert_eq!(request(root, json!({"op":"list"})), saved);
}

#[test]
fn offline_and_replaced_data_are_never_initialized() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    prepared(&root.join("系统"));
    let storage = root.join("数据 外部");
    fs::create_dir(&storage).unwrap();
    assert_eq!(
        request(root, json!({"op":"settings","storage":storage}))["ok"],
        true
    );
    let a = create(root);
    let data = Path::new(a["data"].as_str().unwrap());
    assert!(
        data.canonicalize()
            .unwrap()
            .starts_with(storage.canonicalize().unwrap())
    );
    let launch = || request(root, json!({"op":"launch","id":a["id"]}));
    fs::rename(&storage, root.join("offline")).unwrap();
    assert_eq!(request(root, json!({"op":"list"}))["instances"][0], a);
    assert_eq!(launch()["error"], "data_unavailable");
    assert!(!storage.exists());
    fs::rename(root.join("offline"), &storage).unwrap();
    fs::remove_file(root.join("WSM/library.json")).unwrap();
    assert_eq!(request(root, json!({"op":"list"}))["instances"][0], a);
    fs::rename(data, data.with_file_name("old")).unwrap();
    assert_eq!(launch()["error"], "data_unavailable");
    assert!(!data.exists());
    fs::create_dir(data).unwrap();
    assert_eq!(launch()["error"], "data_unavailable");
    assert_eq!(fs::read_dir(data).unwrap().count(), 0);
}

#[test]
fn invalid_or_partial_sources_never_publish_an_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    prepared(&runtime);
    assert_eq!(
        request(root, json!({"op":"create","name":"  ","runtime":runtime}))["error"],
        "invalid_name"
    );
    let request_create = || json!({"op":"create","name":"A","runtime":runtime});
    let mut overlap = request_create();
    overlap["storage"] = json!(runtime.join("Data"));
    assert_eq!(request(root, overlap)["error"], "invalid_storage");
    let ipsw = root.join("bad.ipsw");
    fs::write(&ipsw, b"invalid").unwrap();
    assert_eq!(
        request(root, json!({"op":"create","name":"A","ipsw":ipsw}))["error"],
        "invalid_ipsw"
    );
    assert_eq!(fs::read(&ipsw).unwrap(), b"invalid");
    fs::write(runtime.join("registry.bin"), b"corrupt").unwrap();
    assert_eq!(request(root, request_create())["error"], "invalid_runtime");
    fs::remove_file(runtime.join("rootfs/sbin/launchd")).unwrap();
    assert_eq!(request(root, request_create())["error"], "invalid_runtime");
    assert_eq!(request(root, json!({"op":"list"}))["instances"], json!([]));
}

#[test]
fn concurrent_creates_keep_both_entries_and_validate_boot_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    prepared(&runtime);
    std::thread::scope(|scope| {
        let commands = [0, 1].map(|_| {
            scope.spawn(|| request(root, json!({"op":"create","name":"A","runtime":runtime})))
        });
        for command in commands {
            assert_eq!(command.join().unwrap()["ok"], true);
        }
    });
    let instances = request(root, json!({"op":"list"}));
    assert_eq!(instances["instances"].as_array().unwrap().len(), 2);
    let launch = || request(root, json!({"op":"launch","id":instances["selected"]}));
    let manifest = runtime.join("manifest.json");
    let mut modified: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    modified["product_build_version"] = json!("new");
    fs::write(&manifest, modified.to_string()).unwrap();
    assert_eq!(launch()["error"], "runtime_changed");
    fs::remove_file(runtime.join("rootfs/System/Library/dyld/dyld_shared_cache_arm64e")).unwrap();
    assert_eq!(launch()["error"], "invalid_runtime");
    fs::write(root.join("WSM/library.json"), b"corrupt").unwrap();
    assert_eq!(
        request(root, json!({"op":"settings","storage":root}))["error"],
        "library_error"
    );
    assert_eq!(fs::read(root.join("WSM/library.json")).unwrap(), b"corrupt");
}

#[test]
fn missing_index_recovers_offline_locations_after_another_creation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    prepared(&root.join("系统"));
    let external = root.join("external");
    let offline = root.join("offline");
    fs::create_dir(&external).unwrap();
    assert_eq!(
        request(root, json!({"op":"settings","storage":external}))["ok"],
        true
    );
    let a = create(root);
    let marker = Path::new(a["data"].as_str().unwrap()).join("marker");
    fs::write(&marker, b"original").unwrap();
    fs::rename(&external, &offline).unwrap();
    fs::remove_file(root.join("WSM/library.json")).unwrap();
    let b = create(root);
    assert!(!external.exists());
    fs::rename(&offline, &external).unwrap();
    let list = request(root, json!({"op":"list"}));
    assert_eq!(list["selected"], b["id"]);
    assert_eq!(list["instances"].as_array().unwrap().len(), 2);
    assert_eq!(
        request(root, json!({"op":"launch","id":a["id"]}))["instance"],
        a
    );
    assert_eq!(fs::read(&marker).unwrap(), b"original");
    let selected = request(root, json!({"op":"select","id":a["id"]}));
    assert_eq!(request(root, json!({"op":"list"})), selected);
}

#[test]
fn reject_ambiguous_library_without_replacing_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    prepared(&root.join("系统"));
    let instance = create(root);
    let index = root.join("WSM/library.json");
    let mut duplicate: Value = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    duplicate["instances"]
        .as_array_mut()
        .unwrap()
        .push(instance.clone());
    let broken = serde_json::to_vec(&duplicate).unwrap();
    fs::write(&index, &broken).unwrap();
    assert_eq!(
        request(root, json!({"op":"select","id":instance["id"]}))["error"],
        "library_error"
    );
    assert_eq!(fs::read(&index).unwrap(), broken);
}

#[test]
fn cannot_use_other_system_or_legacy_data_as_instance_storage() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    prepared(&runtime);
    let other = root.join("unregistered");
    prepared(&other);
    let old_data = root.join("WSM/DesktopData/Users");
    fs::create_dir_all(&old_data).unwrap();
    for storage in [old_data, other.join("rootfs/usr"), other.join("Data/Users")] {
        for op in ["catalog", "settings", "create"] {
            let result = request(
                root,
                json!({"op":op,"name":"A","runtime":runtime,"storage":storage}),
            );
            assert_eq!(result["error"], "invalid_storage", "{op}: {result}");
        }
    }
    assert_eq!(request(root, json!({"op":"list"}))["instances"], json!([]));
}

#[test]
fn reject_runtime_that_omits_a_referenced_subcache_from_the_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let runtime = root.join("系统");
    prepared(&runtime);
    let cache = runtime.join("cache/dyld_shared_cache_arm64e");
    let mut header = fs::read(&cache).unwrap();
    header[0x10..0x14].copy_from_slice(&0x200u32.to_le_bytes());
    header[0x188..0x18c].copy_from_slice(&0x198u32.to_le_bytes());
    header[0x18c..0x190].copy_from_slice(&1u32.to_le_bytes());
    fs::write(&cache, &header).unwrap();
    fs::write(
        runtime.join("rootfs/System/Library/dyld/dyld_shared_cache_arm64e"),
        &header,
    )
    .unwrap();
    let path = runtime.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["cache"]["subcaches"][0]["sha256"] = json!(format!("{:x}", Sha256::digest(&header)));
    fs::write(path, manifest.to_string()).unwrap();
    wsm_fwprep::manifest::verify_prepared_dir(&runtime).unwrap();
    let result = request(root, json!({"op":"create","name":"A","runtime":runtime}));
    assert_eq!(result["error"], "invalid_runtime");
    assert_eq!(request(root, json!({"op":"list"}))["instances"], json!([]));
}

#[test]
fn removal_preserves_files_and_deletion_checks_the_exact_idle_volume() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    prepared(&root.join("系统"));
    let sibling = create(root);
    let target = create(root);
    let data = Path::new(target["data"].as_str().unwrap());
    let dir = data.parent().unwrap();
    let file = data.join("document");
    fs::write(&file, b"keep").unwrap();
    let removed = request(root, json!({"op":"removeInstance","id":target["id"]}));
    assert_eq!(removed["selected"], sibling["id"]);
    assert_eq!(removed["instances"], json!([sibling]));
    assert_eq!(request(root, json!({"op":"list"})), removed);
    assert_eq!(fs::read(file).unwrap(), b"keep");
    let restored = request(root, json!({"op":"importInstance","path":dir}));
    assert_eq!(restored["selected"], target["id"]);
    let delete = |key: &Value| {
        request(
            root,
            json!({"op":"deleteInstance","id":target["id"],
        "data":data,"dataKey":key}),
        )
    };
    assert_eq!(delete(&sibling["dataKey"])["error"], "instance_moved");
    let lock = fs::File::create(data.join(".wsm-session.lock")).unwrap();
    lock.try_lock().unwrap();
    assert_eq!(delete(&target["dataKey"])["error"], "instance_busy");
    assert_eq!(request(root, json!({"op":"list"})), restored);
    drop(lock);
    assert_eq!(delete(&target["dataKey"]), removed);
    assert!(!dir.exists());
    assert!(Path::new(sibling["data"].as_str().unwrap()).is_dir());
    assert!(root.join("系统/manifest.json").is_file());
}

#[test]
fn import_reuses_the_exact_volume_and_recovers_only_the_chosen_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("原实例库");
    let target = tmp.path().join("新实例库");
    prepared(&source.join("系统"));
    let original = create(&source);
    let _sibling = create(&source);
    let edited = request(
        &source,
        json!({"op":"rename","id":original["id"],"revision":1,"name":"旧工作室",
               "displayPolicy":"manual","width":1440,"height":900,"guestScale":"2","view":"pixels"}),
    );
    let instance = &edited["instances"][0];
    let data = Path::new(instance["data"].as_str().unwrap());
    let dir = data.parent().unwrap();
    let manifest = fs::read(dir.join("instance.json")).unwrap();
    let account = data.join("private/var/db/dslocal/nodes/Default/users/test.plist");
    let document = data.join("Users/test/Documents/文档.txt");
    for file in [&account, &document] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, b"original").unwrap();
    }
    #[cfg(windows)]
    fs::write(document.with_file_name("文档.txt:wsm.owner"), b"501").unwrap();

    let import = || request(&target, json!({"op":"importInstance","path":dir}));
    let first = import();
    assert_eq!(first["instances"], json!([instance]), "{first}");
    assert_eq!(first["selected"], instance["id"]);
    assert_eq!(request(&target, json!({"op":"list"})), first);
    let other = request(
        &target,
        json!({"op":"create","name":"另一台","runtime":instance["runtime"]}),
    );
    assert_ne!(other["selected"], instance["id"]);
    let again = import();
    assert_eq!(again["instances"], other["instances"]);
    assert_eq!(again["selected"], instance["id"]);
    fs::remove_file(target.join("WSM/library.json")).unwrap();
    let recovered = request(&target, json!({"op":"list"}));
    assert_eq!(recovered["instances"].as_array().unwrap().len(), 2);
    let launch = request(&target, json!({"op":"launch","id":instance["id"]}));
    assert_eq!(&launch["instance"], instance);
    assert_eq!(fs::read(dir.join("instance.json")).unwrap(), manifest);
    assert_eq!(fs::read(account).unwrap(), b"original");
    assert_eq!(fs::read(&document).unwrap(), b"original");
    #[cfg(windows)]
    assert_eq!(
        fs::read(document.with_file_name("文档.txt:wsm.owner")).unwrap(),
        b"501"
    );
    assert!(!data.join(".wsm-session.lock").exists());
}

#[test]
fn failed_import_does_not_initialize_or_publish_an_instance() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("original");
    let target = tmp.path().join("target");
    prepared(&source.join("系统"));
    let instance = create(&source);
    let data = Path::new(instance["data"].as_str().unwrap());
    let dir = data.parent().unwrap();
    let import = |path: &Path| request(&target, json!({"op":"importInstance","path":path}));
    assert_eq!(import(data)["error"], "invalid_instance");
    let moved = dir.with_file_name("moved");
    fs::rename(dir, &moved).unwrap();
    assert_eq!(import(&moved)["error"], "instance_moved");
    assert!(!dir.exists());
    fs::rename(&moved, dir).unwrap();
    let offline = dir.join("offline");
    fs::rename(data, &offline).unwrap();
    assert_eq!(import(dir)["error"], "data_unavailable");
    assert!(!data.exists());
    fs::create_dir(data).unwrap();
    assert_eq!(import(dir)["error"], "data_unavailable");
    fs::remove_dir(data).unwrap();
    fs::rename(offline, data).unwrap();
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(data.join(".wsm-session.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    assert_eq!(import(dir)["error"], "instance_busy");
    drop(lock);
    let manifest = dir.join("instance.json");
    let bytes = fs::read(&manifest).unwrap();
    let mut wrong = instance.clone();
    wrong["runtimeId"] = json!("a".repeat(64));
    fs::write(&manifest, wrong.to_string()).unwrap();
    assert_eq!(import(dir)["error"], "runtime_changed");
    fs::write(&manifest, &bytes).unwrap();
    fs::write(source.join("系统/registry.bin"), b"broken").unwrap();
    assert_eq!(import(dir)["error"], "invalid_runtime");
    assert_eq!(fs::read(manifest).unwrap(), bytes);
    assert_eq!(
        request(&target, json!({"op":"list"}))["instances"],
        json!([])
    );
    assert!(!target.join("WSM/locations.json").exists());
}

#[test]
fn import_rejects_a_second_volume_with_a_registered_id() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    let target = tmp.path().join("target");
    prepared(&source.join("系统"));
    prepared(&target.join("系统"));
    let mut instance = create(&source);
    let existing = create(&target);
    let before = request(&target, json!({"op":"list"}));
    let old = Path::new(instance["data"].as_str().unwrap())
        .parent()
        .unwrap();
    let duplicate = old.with_file_name(existing["id"].as_str().unwrap());
    fs::rename(old, &duplicate).unwrap();
    instance["id"] = existing["id"].clone();
    instance["data"] = json!(duplicate.join("Data"));
    fs::write(duplicate.join("instance.json"), instance.to_string()).unwrap();
    let conflict = request(&target, json!({"op":"importInstance","path":duplicate}));
    assert_eq!(conflict["error"], "instance_conflict");
    assert_eq!(request(&target, json!({"op":"list"})), before);
}
