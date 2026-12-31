use std::{fs, io::Write};

use serde_json::json;
use sha2::{Digest, Sha384};
use wsm_fwprep::{
    manifest::verify_prepared_dir,
    registry::build_im4p_der,
    trust_cache::{Cryptex, FILENAME, add_to_runtime, validate_payload},
};
use zip::{ZipWriter, write::SimpleFileOptions};

fn payload() -> Vec<u8> {
    let mut bytes = vec![0; 72];
    bytes[0] = 2;
    bytes[20] = 2;
    bytes[24] = 1;
    bytes[48] = 2;
    bytes
}

#[test]
fn v2_requires_complete_ordered_entries() {
    let mut bytes = payload();
    assert_eq!(validate_payload(&bytes).unwrap(), 2);
    for len in 0..bytes.len() {
        assert!(validate_payload(&bytes[..len]).is_err());
    }
    for (offset, new) in [(0, 1), (20, 0), (23, 255), (48, 1), (48, 0)] {
        let mut bad = bytes.clone();
        bad[offset] = new;
        assert!(validate_payload(&bad).is_err());
    }
    bytes.push(0);
    assert!(validate_payload(&bytes).is_err());
}

#[test]
fn cryptex_caches_require_the_matching_envelope_and_manifest_hash() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let ipsw = dir.join("cache.ipsw");
    let pack = |system_kind: &str| {
        let mut zip = ZipWriter::new(fs::File::create(&ipsw).unwrap());
        let mut entries = plist::Dictionary::new();
        entries.insert("OS".into(), plist::plist!({"Info": {"Path": "os"}}));
        for (i, (key, kind)) in [
            ("StaticTrustCache", "trst"),
            ("Cryptex1,SystemTrustCache", system_kind),
            ("Cryptex1,AppTrustCache", "trca"),
        ]
        .into_iter()
        .enumerate()
        {
            let mut data = payload();
            data[4] = i as u8;
            let im4p = build_im4p_der(kind, "1", &data);
            let digest = plist::Value::Data(Sha384::digest(&im4p).to_vec());
            entries.insert(
                key.into(),
                plist::plist!({"Info": {"Path": key}, "Digest": digest}),
            );
            zip.start_file(key, SimpleFileOptions::default()).unwrap();
            zip.write_all(&im4p).unwrap();
        }
        let build = plist::plist!({
            "ProductVersion": "27.3",
            "ProductBuildVersion": "26C62",
            "BuildIdentities": [{
                "Info": {"DeviceClass": "j313ap"},
                "Manifest": plist::Value::Dictionary(entries),
            }],
        });
        zip.start_file("BuildManifest.plist", SimpleFileOptions::default())
            .unwrap();
        plist::to_writer_xml(&mut zip, &build).unwrap();
        zip.finish().unwrap();
    };
    fs::write(
        dir.join("manifest.json"),
        json!({
            "schema_version": 1, "product_version": "27.3", "product_build_version": "26C62",
            "device_class": "j313ap", "data_initialized": false,
        })
        .to_string(),
    )
    .unwrap();
    pack("trca");
    assert!(add_to_runtime(&ipsw, dir).is_err());
    assert!(!dir.join(Cryptex::System.filename()).exists());
    pack("trcs");
    add_to_runtime(&ipsw, dir).unwrap();
    assert_eq!(
        verify_prepared_dir(dir)
            .unwrap()
            .verified_trust_cache_entries,
        6
    );
    fs::copy(
        dir.join(Cryptex::App.filename()),
        dir.join(Cryptex::System.filename()),
    )
    .unwrap();
    assert!(verify_prepared_dir(dir).is_err());
}

#[test]
fn upgrade_checks_selected_identity_and_digest_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let ipsw = dir.join("test.ipsw");
    let manifest = dir.join("manifest.json");
    let cache = dir.join(FILENAME);
    let good = build_im4p_der("trst", "1", &payload());
    let pack = |im4p: &[u8], digest: &[u8]| {
        let mut zip = ZipWriter::new(fs::File::create(&ipsw).unwrap());
        let identity = |board: &str, path: &str| {
            plist::plist!({
                "Info": {"DeviceClass": board},
                "Manifest": {
                    "OS": {"Info": {"Path": "os"}},
                    "StaticTrustCache": {
                        "Info": {"Path": path},
                        "Digest": plist::Value::Data(digest.into()),
                    },
                },
            })
        };
        let build = plist::plist!({
            "ProductVersion": "27.3",
            "ProductBuildVersion": "26C62",
            "BuildIdentities": [
                identity("other", "missing.trustcache"),
                identity("j313ap", "selected.trustcache"),
            ],
        });
        zip.start_file("BuildManifest.plist", SimpleFileOptions::default())
            .unwrap();
        plist::to_writer_xml(&mut zip, &build).unwrap();
        zip.start_file("selected.trustcache", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(im4p).unwrap();
        zip.finish().unwrap();
    };
    let meta = json!({
        "schema_version": 1,
        "product_version": "27.3",
        "product_build_version": "26C62",
        "device_class": "j313ap",
        "data_initialized": false,
        "newer_field": "preserve me",
    });
    pack(&good, &Sha384::digest(&good));
    for key in ["device_class", "product_version", "product_build_version"] {
        let mut wrong = meta.clone();
        wrong[key] = "wrong".into();
        fs::write(&manifest, wrong.to_string()).unwrap();
        assert!(add_to_runtime(&ipsw, dir).is_err());
        assert!(!cache.exists());
        assert_eq!(fs::read_to_string(&manifest).unwrap(), wrong.to_string());
    }
    fs::write(&manifest, meta.to_string()).unwrap();
    assert_eq!(
        verify_prepared_dir(dir)
            .unwrap()
            .verified_trust_cache_entries,
        0
    );
    assert_eq!(add_to_runtime(&ipsw, dir).unwrap(), 2);
    let original = fs::read(&manifest).unwrap();
    let mut updated: serde_json::Value = serde_json::from_slice(&original).unwrap();
    updated
        .as_object_mut()
        .unwrap()
        .remove("static_trust_cache_sha256");
    assert_eq!(updated, meta);
    assert_eq!(
        verify_prepared_dir(dir)
            .unwrap()
            .verified_trust_cache_entries,
        2
    );
    let wrong = build_im4p_der("dtre", "1", &payload());
    for (im4p, digest) in [
        (&good, vec![0; 48]),
        (&good, vec![0; 32]),
        (&wrong, Sha384::digest(&wrong).to_vec()),
    ] {
        pack(im4p, &digest);
        assert!(add_to_runtime(&ipsw, dir).is_err());
        assert_eq!(fs::read(&cache).unwrap(), payload());
        assert_eq!(fs::read(&manifest).unwrap(), original);
    }
}
