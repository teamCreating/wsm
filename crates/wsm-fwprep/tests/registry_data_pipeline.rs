use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;

use plist::{Dictionary, Value};
use sha2::{Digest, Sha384};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use wsm_fwprep::aea::{AEA_COMP_LZFSE, encrypt_aea_profile1};
use wsm_fwprep::apfs::{
    APFS_MAGIC, APFS_TYPE_DIR_REC, APFS_TYPE_FILE_EXTENT, APFS_TYPE_INODE, BTNODE_FIXED_KV_SIZE,
    BTNODE_LEAF, BTNODE_ROOT, NX_MAGIC, ROOT_DIR_INO_NUM, S_IFDIR, S_IFREG, stamp_fletcher64,
};
use wsm_fwprep::codec::lzfse::encode_lzfse_lzvn;
use wsm_fwprep::data::init_data_volume;
use wsm_fwprep::dmg::build_synthetic_dmg;
use wsm_fwprep::fsmeta::{FsMetaEntry, FsMetaIndex};
use wsm_fwprep::manifest::verify_prepared_dir;
use wsm_fwprep::registry::{
    DeviceTreeNode, build_im4p_der, build_registry_from_im4p, deserialize_registry_bin,
    serialize_apple_devicetree,
};
use wsm_fwprep::{InstallOptions, InstallStage, add_app_cryptex, run_install_with_progress};

#[test]
fn im4p_devicetree_registry_and_data_init() {
    let tmp = tempfile::tempdir().unwrap();

    // Build synthetic Apple DeviceTree -> LZFSE compress -> wrap in DER IM4P
    let mut root = DeviceTreeNode::new("device-tree");
    root.set_prop_str("model", "MacBookAir10,1");
    let mut arm_io = DeviceTreeNode::new("arm-io");
    arm_io.set_prop_str("compatible", "arm-io,t8103");
    root.children.push(arm_io);

    let raw_dt = serialize_apple_devicetree(&root);
    let comp_dt = encode_lzfse_lzvn(&raw_dt);
    let im4p = build_im4p_der("dtre", "DeviceTree.j313ap", &comp_dt);

    let reg_bin = tmp.path().join("registry.bin");
    let reg_json = tmp.path().join("registry.json");
    build_registry_from_im4p(&im4p, &reg_bin, Some(&reg_json)).expect("build registry.bin");

    let decoded = deserialize_registry_bin(&fs::read(&reg_bin).unwrap()).unwrap();
    let disp = decoded.find_by_name("display0").expect("display0 injected");
    assert_eq!(
        disp.properties.get("width").unwrap().as_slice(),
        &1920u32.to_le_bytes()
    );
    assert_eq!(
        disp.properties.get("height").unwrap().as_slice(),
        &1080u32.to_le_bytes()
    );
    assert_eq!(
        disp.properties.get("pixel-format").unwrap().as_slice(),
        b"BGRA\0"
    );

    let hid = decoded.find_by_name("wsm-hid").expect("wsm-hid injected");
    assert_eq!(
        hid.properties.get("IONameMatch").unwrap().as_slice(),
        b"IOHIDDevice\0"
    );
    assert!(reg_json.exists());

    // Data volume initialization
    let data_dir = tmp.path().join("Data");
    let rep = init_data_volume(&data_dir, "j313ap").unwrap();
    assert_eq!(rep.disabled_services, 0);
    let launchd_db = data_dir.join("private/var/db/launchd.db/com.apple.launchd");
    for name in ["overrides.plist", "disabled.plist"] {
        let plist = Value::from_file(launchd_db.join(name)).unwrap();
        assert!(plist.as_dictionary().unwrap().is_empty());
    }
}

#[test]
fn reinitializing_data_preserves_guest_settings() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    init_data_volume(data, "j313ap").unwrap();
    let launchd_db = data.join("private/var/db/launchd.db/com.apple.launchd");
    let overrides = launchd_db.join("overrides.plist");
    let disabled = launchd_db.join("disabled.plist");
    let display = data.join("Library/Preferences/com.apple.windowserver.plist");
    let mut settings = Dictionary::new();
    settings.insert("Disabled".into(), Value::Boolean(false));
    let mut overrides_dict = Dictionary::new();
    overrides_dict.insert("com.apple.powerd".into(), Value::Dictionary(settings));
    plist::to_file_binary(&overrides, &Value::Dictionary(overrides_dict)).unwrap();
    let mut disabled_dict = Dictionary::new();
    disabled_dict.insert("org.example.worker".into(), Value::Boolean(true));
    plist::to_file_binary(&disabled, &Value::Dictionary(disabled_dict)).unwrap();
    let paths = [&overrides, &disabled, &display];
    let before = paths.map(|path| fs::read(path).unwrap());

    let report = init_data_volume(data, "another-board").unwrap();
    assert_eq!(report.disabled_services, 0);
    assert_eq!(paths.map(|path| fs::read(path).unwrap()), before);
}

#[test]
fn end_to_end_synthetic_ipsw_install_and_verify() {
    let tmp = tempfile::tempdir().unwrap();
    let ipsw_path = tmp.path().join("SyntheticMac.ipsw");
    let out_dir = tmp.path().join("runtime-out");

    // 1. Minimal raw APFS System DMG with /bin/echo
    let sys_apfs = make_single_file_apfs("bin_echo", b"\xCF\xFA\xED\xFEhello-wsm");
    let sys_dmg = build_synthetic_dmg(&sys_apfs).unwrap();

    // 2. Minimal Cryptex AEA-encrypted DMG
    let sym_key = [0x77u8; 32];
    let cry_apfs = make_single_file_apfs("cryptex_marker", b"cryptex-ok");
    let cry_dmg = build_synthetic_dmg(&cry_apfs).unwrap();
    let cry_aea = encrypt_aea_profile1(
        &cry_dmg,
        &sym_key,
        &BTreeMap::new(),
        AEA_COMP_LZFSE,
        4096,
        4,
    )
    .unwrap();

    // 3. Synthetic DeviceTree IM4P
    let mut dt = DeviceTreeNode::new("device-tree");
    dt.children.push(DeviceTreeNode::new("arm-io"));
    let im4p = build_im4p_der(
        "dtre",
        "j313ap",
        &encode_lzfse_lzvn(&serialize_apple_devicetree(&dt)),
    );

    // 4. BuildManifest.plist
    let mut payload = vec![0; 48];
    payload[0] = 2;
    payload[20] = 1;
    payload[44] = 2;
    let cache = build_im4p_der("trst", "1", &payload);
    let manifest_plist = build_synthetic_manifest_plist(&cache);

    // 5. Pack into .ipsw ZIP
    {
        let f = File::create(&ipsw_path).unwrap();
        let mut zip = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        zip.start_file("BuildManifest.plist", opts).unwrap();
        zip.write_all(&manifest_plist).unwrap();
        zip.start_file("000-00001.dmg", opts).unwrap();
        zip.write_all(&sys_dmg).unwrap();
        zip.start_file("000-00002.dmg.aea", opts).unwrap();
        zip.write_all(&cry_aea).unwrap();
        // The AppOS .dmg in 26C62 is deflated in the ZIP and contains raw APFS.
        zip.start_file("app.dmg", opts).unwrap();
        zip.write_all(&make_single_file_apfs("Safari", b"app-os"))
            .unwrap();
        zip.start_file("Firmware/all_flash/DeviceTree.j313ap.im4p", opts)
            .unwrap();
        zip.write_all(&im4p).unwrap();
        zip.start_file("Firmware/Static.trustcache", opts).unwrap();
        zip.write_all(&cache).unwrap();
        zip.finish().unwrap();
    }

    let before = fs::read(&ipsw_path).unwrap();
    let info = wsm_fwprep::ipsw::inspect(&ipsw_path, "j313ap").unwrap();
    assert_eq!(info.board, "j313ap");
    assert_eq!(info.build, "24D60");
    assert_eq!(info.size, before.len() as u64);
    assert!(info.has_device_tree && info.has_system_cryptex && info.has_app_cryptex);
    assert_eq!(info.trust_caches, 1);
    assert!(wsm_fwprep::ipsw::inspect(&ipsw_path, "unknown").is_err());
    let cache = tmp.path().join("private/cache");
    assert!(wsm_fwprep::prepare_wkms(&ipsw_path, "j313ap", &cache, false).unwrap().is_none());
    assert_eq!(fs::read(&ipsw_path).unwrap(), before);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);

    // 6. Run full install pipeline
    let mut stages = Vec::new();
    let options = InstallOptions {
        ipsw_path: ipsw_path.clone(),
        out_dir: out_dir.clone(),
        board: "j313ap".to_string(),
        aea_key: Some(sym_key),
        fcs_key_pem: None,
        cryptex_dmg_override: None,
        rewrite_code: false,
        skip_system_os: false,
    };
    let manifest = run_install_with_progress(&options, |stage| stages.push(stage))
        .expect("run_install on synthetic IPSW");
    assert_eq!(stages, [InstallStage::Extract, InstallStage::Registry]);

    assert_eq!(manifest.product_version, "15.3");
    assert_eq!(manifest.product_build_version, "24D60");
    assert_eq!(manifest.device_class, "j313ap");
    assert!(manifest.data_initialized);
    assert!(manifest.fs.is_some());
    assert!(manifest.registry.is_some());
    let trust_path = out_dir.join(wsm_fwprep::trust_cache::FILENAME);
    assert_eq!(fs::read(&trust_path).unwrap(), payload);

    // 7. Run offline verify
    let vrep = verify_prepared_dir(&out_dir).expect("verify_prepared_dir");
    assert!(vrep.verified_fsmeta_entries >= 3);
    assert!(vrep.verified_registry_nodes >= 4);
    assert_eq!(vrep.verified_trust_cache_entries, 1);
    let app = out_dir.join("rootfs/System/Cryptexes/App/Safari");
    assert_eq!(fs::read(&app).unwrap(), b"app-os");
    assert!(!out_dir.join("rootfs/System/Cryptexes/OS/Safari").exists());
    assert!(!out_dir.join("rootfs/Safari").exists());
    fs::remove_file(&app).unwrap();
    let repaired = add_app_cryptex(&ipsw_path, &out_dir).unwrap();
    assert_eq!(repaired.total_entries, vrep.verified_fsmeta_entries);
    assert_eq!(fs::read(app).unwrap(), b"app-os");
    verify_prepared_dir(&out_dir).unwrap();
    payload[24] ^= 1;
    fs::write(trust_path, payload).unwrap();
    assert!(verify_prepared_dir(&out_dir).is_err());
}

fn build_synthetic_manifest_plist(cache: &[u8]) -> Vec<u8> {
    let make_entry = |path: &str| {
        let mut info = Dictionary::new();
        info.insert("Path".into(), Value::String(path.into()));
        let mut d = Dictionary::new();
        d.insert("Info".into(), Value::Dictionary(info));
        Value::Dictionary(d)
    };
    let mut manifest = Dictionary::new();
    let mut trust_cache = make_entry("Firmware/Static.trustcache");
    trust_cache
        .as_dictionary_mut()
        .unwrap()
        .insert("Digest".into(), Value::Data(Sha384::digest(cache).to_vec()));
    manifest.insert("StaticTrustCache".into(), trust_cache);
    manifest.insert("OS".into(), make_entry("000-00001.dmg"));
    manifest.insert("Cryptex1,SystemOS".into(), make_entry("000-00002.dmg.aea"));
    manifest.insert("Cryptex1,AppOS".into(), make_entry("app.dmg"));
    manifest.insert(
        "DeviceTree".into(),
        make_entry("Firmware/all_flash/DeviceTree.j313ap.im4p"),
    );

    let mut id_info = Dictionary::new();
    id_info.insert("DeviceClass".into(), Value::String("j313ap".into()));

    let mut id = Dictionary::new();
    id.insert("Info".into(), Value::Dictionary(id_info));
    id.insert("Manifest".into(), Value::Dictionary(manifest));

    let mut root = Dictionary::new();
    root.insert("ProductVersion".into(), Value::String("15.3".into()));
    root.insert("ProductBuildVersion".into(), Value::String("24D60".into()));
    root.insert(
        "BuildIdentities".into(),
        Value::Array(vec![Value::Dictionary(id)]),
    );

    let mut out = Vec::new();
    plist::to_writer_xml(&mut out, &Value::Dictionary(root)).unwrap();
    out
}

#[test]
fn app_upgrade_respects_the_system_link_and_preserves_other_volumes() {
    use wsm_fwprep::cache::dsc::sha256_file;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ipsw = dir.join("test.ipsw");
    let mut zip = ZipWriter::new(File::create(&ipsw).unwrap());
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("BuildManifest.plist", stored).unwrap();
    zip.write_all(&build_synthetic_manifest_plist(&[])).unwrap();
    zip.start_file("app.dmg", stored).unwrap();
    zip.write_all(&make_single_file_apfs("Safari", b"app-os"))
        .unwrap();
    zip.finish().unwrap();

    let link = "/System/Cryptexes/App";
    let mount = "/System/Volumes/Preboot/Cryptexes/App";
    let path = dir.join("fsmeta.bin");
    let symlink = FsMetaEntry {
        guest_path: link.into(),
        host_rel_path: String::new(),
        symlink_target: format!("../..{mount}"),
        mode: wsm_fwprep::apfs::S_IFLNK | 0o755,
        uid: 0,
        gid: 0,
        bsd_flags: 0,
        size: 0,
        xattrs: BTreeMap::new(),
    };
    let os = "/System/Cryptexes/OS";
    let os_mount = "/System/Volumes/Preboot/Cryptexes/OS";
    let parent = FsMetaEntry {
        guest_path: "/System/Cryptexes".into(),
        host_rel_path: "System/Cryptexes".into(),
        symlink_target: String::new(),
        mode: wsm_fwprep::apfs::S_IFDIR | 0o755,
        ..symlink.clone()
    };
    let framework = FsMetaEntry {
        guest_path: format!("{os}/WebKit.framework/Resources"),
        symlink_target: "Versions/Current/Resources".into(),
        ..symlink.clone()
    };
    FsMetaIndex {
        entries: vec![
            parent,
            symlink.clone(),
            FsMetaEntry {
                guest_path: os.into(),
                symlink_target: format!("../..{os_mount}"),
                ..symlink.clone()
            },
            framework.clone(),
        ],
    }
    .write_to_file(&path)
    .unwrap();
    let manifest_path = dir.join("manifest.json");
    let mut manifest = serde_json::json!({
        "schema_version":1, "device_class":"j313ap", "product_version":"15.3",
        "product_build_version":"wrong", "data_initialized":false, "other":42,
        "fs":{"fsmeta_sha256":sha256_file(&path).unwrap(), "total_entries":4,
              "files":0, "dirs":1, "symlinks":3, "remapped_host_names":0}
    });
    fs::write(&manifest_path, manifest.to_string()).unwrap();
    assert!(add_app_cryptex(&ipsw, dir).is_err());
    assert!(!dir.join("rootfs").exists());
    manifest["product_build_version"] = "24D60".into();
    fs::write(&manifest_path, manifest.to_string()).unwrap();
    add_app_cryptex(&ipsw, dir).unwrap();
    let idx = FsMetaIndex::read_from_file(path).unwrap();
    assert_eq!(idx.lookup(link), Some(&symlink));
    assert!(idx.lookup(os).unwrap().is_symlink());
    assert_eq!(
        idx.lookup(os_mount).unwrap().host_rel_path,
        "System/Cryptexes/OS"
    );
    let alias = idx
        .lookup(&format!("{os_mount}/WebKit.framework/Resources"))
        .unwrap();
    assert!(alias.is_symlink());
    assert_eq!(alias.symlink_target, framework.symlink_target);
    assert!(idx.lookup(mount).unwrap().is_dir());
    let file = idx.lookup(&format!("{mount}/Safari")).unwrap();
    assert_eq!(
        fs::read(dir.join("rootfs").join(&file.host_rel_path)).unwrap(),
        b"app-os"
    );
    assert!(!dir.join("Data").exists());
    assert!(!dir.join("cache").exists());
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(manifest_path).unwrap()).unwrap();
    assert_eq!(json["other"], 42);
    verify_prepared_dir(dir).unwrap();
}

fn make_single_file_apfs(filename: &str, data: &[u8]) -> Vec<u8> {
    const BLK: usize = 4096;
    let mut img = vec![0u8; BLK * 8];
    // Block 0: NXSB
    img[32..36].copy_from_slice(NX_MAGIC);
    img[36..40].copy_from_slice(&(BLK as u32).to_le_bytes());
    img[160..168].copy_from_slice(&1u64.to_le_bytes());
    img[180..184].copy_from_slice(&1u32.to_le_bytes());
    img[184..192].copy_from_slice(&100u64.to_le_bytes());
    stamp_fletcher64(&mut img[0..BLK]);
    // Block 1: Container OMAP
    img[BLK + 48..BLK + 56].copy_from_slice(&2u64.to_le_bytes());
    stamp_fletcher64(&mut img[BLK..BLK * 2]);
    // Block 2: Container OMAP leaf (100 -> 3)
    write_single_omap(&mut img[BLK * 2..BLK * 3], 100, 3);
    // Block 3: APSB
    img[BLK * 3 + 32..BLK * 3 + 36].copy_from_slice(APFS_MAGIC);
    img[BLK * 3 + 128..BLK * 3 + 136].copy_from_slice(&4u64.to_le_bytes());
    img[BLK * 3 + 136..BLK * 3 + 144].copy_from_slice(&6u64.to_le_bytes());
    stamp_fletcher64(&mut img[BLK * 3..BLK * 4]);
    // Block 4: Vol OMAP
    img[BLK * 4 + 48..BLK * 4 + 56].copy_from_slice(&5u64.to_le_bytes());
    stamp_fletcher64(&mut img[BLK * 4..BLK * 5]);
    // Block 5: Vol OMAP leaf (6 -> 6)
    write_single_omap(&mut img[BLK * 5..BLK * 6], 6, 6);
    // Block 7: file data
    img[BLK * 7..BLK * 7 + data.len()].copy_from_slice(data);

    // Block 6: FS B-Tree
    let mut recs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut root_in = vec![0u8; 92];
    root_in[8..16].copy_from_slice(&ROOT_DIR_INO_NUM.to_le_bytes());
    root_in[72..74].copy_from_slice(&(S_IFDIR | 0o755).to_le_bytes());
    recs.push((
        (((APFS_TYPE_INODE as u64) << 60) | ROOT_DIR_INO_NUM)
            .to_le_bytes()
            .to_vec(),
        root_in,
    ));

    let mut f_in = vec![0u8; 92];
    f_in[8..16].copy_from_slice(&10u64.to_le_bytes());
    f_in[72..74].copy_from_slice(&(S_IFREG | 0o755).to_le_bytes());
    f_in[84..92].copy_from_slice(&(data.len() as u64).to_le_bytes());
    recs.push((
        (((APFS_TYPE_INODE as u64) << 60) | 10)
            .to_le_bytes()
            .to_vec(),
        f_in,
    ));

    let mut drec_k = Vec::new();
    drec_k
        .extend_from_slice(&(((APFS_TYPE_DIR_REC as u64) << 60) | ROOT_DIR_INO_NUM).to_le_bytes());
    drec_k.extend_from_slice(&((filename.len() + 1) as u32).to_le_bytes());
    drec_k.extend_from_slice(filename.as_bytes());
    drec_k.push(0);
    recs.push((drec_k, 10u64.to_le_bytes().to_vec()));

    let mut ext_k = Vec::new();
    ext_k.extend_from_slice(&(((APFS_TYPE_FILE_EXTENT as u64) << 60) | 10).to_le_bytes());
    ext_k.extend_from_slice(&0u64.to_le_bytes());
    let mut ext_v = Vec::new();
    ext_v.extend_from_slice(&(BLK as u64).to_le_bytes());
    ext_v.extend_from_slice(&7u64.to_le_bytes());
    recs.push((ext_k, ext_v));

    let blk = &mut img[BLK * 6..BLK * 7];
    let flags: u16 = BTNODE_ROOT | BTNODE_LEAF;
    blk[32..34].copy_from_slice(&flags.to_le_bytes());
    blk[36..40].copy_from_slice(&(recs.len() as u32).to_le_bytes());
    let toc_len = (recs.len() * 8) as u16;
    blk[42..44].copy_from_slice(&toc_len.to_le_bytes());
    let key_area = 56 + toc_len as usize;
    let val_end = BLK - 40;
    let mut kc = 0usize;
    let mut vc = 0usize;
    for (i, (k, v)) in recs.iter().enumerate() {
        vc += v.len();
        let tp = 56 + i * 8;
        blk[tp..tp + 2].copy_from_slice(&(kc as u16).to_le_bytes());
        blk[tp + 2..tp + 4].copy_from_slice(&(k.len() as u16).to_le_bytes());
        blk[tp + 4..tp + 6].copy_from_slice(&(vc as u16).to_le_bytes());
        blk[tp + 6..tp + 8].copy_from_slice(&(v.len() as u16).to_le_bytes());
        blk[key_area + kc..key_area + kc + k.len()].copy_from_slice(k);
        blk[val_end - vc..val_end - vc + v.len()].copy_from_slice(v);
        kc += k.len();
    }
    stamp_fletcher64(blk);
    img
}

fn write_single_omap(blk: &mut [u8], oid: u64, paddr: u64) {
    let flags: u16 = BTNODE_ROOT | BTNODE_LEAF | BTNODE_FIXED_KV_SIZE;
    blk[32..34].copy_from_slice(&flags.to_le_bytes());
    blk[36..40].copy_from_slice(&1u32.to_le_bytes());
    blk[42..44].copy_from_slice(&4u16.to_le_bytes());
    blk[56..58].copy_from_slice(&0u16.to_le_bytes());
    blk[58..60].copy_from_slice(&16u16.to_le_bytes());
    blk[60..68].copy_from_slice(&oid.to_le_bytes());
    let vp = 4096 - 40 - 16;
    blk[vp + 8..vp + 16].copy_from_slice(&paddr.to_le_bytes());
    stamp_fletcher64(blk);
}
