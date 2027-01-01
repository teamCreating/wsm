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
        assert_eq!(
            lines,
            [json!({"stage":"verify"}), json!({"stage":"create"})]
        );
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
    assert!(
        fs::read_dir(instance["data"].as_str().unwrap())
            .unwrap()
            .next()
            .is_none()
    );
    instance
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
    assert_eq!(empty["runtime"], "");
    let response = register();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(register(), response);
    let manifest = fs::read(runtime.join("manifest.json")).unwrap();
    let entry = json!({
        "runtime":response["runtime"],
        "runtimeId":format!("{:x}", Sha256::digest(&manifest)),
        "version":"27.3", "build":"26C62"
    });
    assert_eq!(
        Path::new(entry["runtime"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        runtime.canonicalize().unwrap()
    );
    let mut expected = entry.clone();
    expected["ok"] = json!(true);
    assert_eq!(response, expected);
    assert_eq!(request(root, json!({"op":"list"}))["instances"], json!([]));
    let linked = catalog();
    assert_eq!(linked["runtime"], response["runtime"]);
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

#[test]
fn firmware_catalog_prefers_managed_system_and_rechecks_registered_identities() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let catalog = || request(root, json!({"op":"catalog"}));
    let runtime = root.join("系统");
    prepared(&runtime);
    let instance = create(root);
    let managed = root.join("WSM/Runtimes").join(format!(
        "j313ap-26C62-{}-v1",
        catalog()["sha256"].as_str().unwrap()
    ));
    prepared(&managed);
    let discovered = catalog();
    assert_eq!(discovered["runtimes"].as_array().unwrap().len(), 2);
    assert_eq!(discovered["runtime"], discovered["runtimes"][0]["runtime"]);
    assert_eq!(discovered["runtimes"][1]["runtime"], instance["runtime"]);
    let register = |path: &Path| request(root, json!({"op":"prepareFirmware","runtime":path}));
    assert_eq!(register(&managed)["runtime"], discovered["runtime"]);
    assert_eq!(register(&runtime)["runtime"], instance["runtime"]);
    assert_eq!(catalog(), discovered);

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
    assert_eq!(catalog()["runtime"], "");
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
    assert_eq!(
        request(root, json!({"op":"catalog"}))["runtimes"],
        json!([])
    );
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
    assert_eq!(catalog["runtime"], a["runtime"]);
    assert_eq!(catalog["build"], a["build"]);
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
        json!({"op":"rename","id":id,"revision":1,"view":"pixels","guestScale":"2"}),
    );
    assert_eq!(changed["instances"][0]["revision"], 2);
    let saved = request(
        root,
        json!({"op":"rename","id":id,"revision":1,"base":a,"name":"新名称","view":"fit"}),
    );
    assert_eq!(saved["selected"], b["id"]);
    assert_eq!(saved["instances"][0]["name"], "新名称");
    assert_eq!(saved["instances"][0]["view"], "pixels");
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
