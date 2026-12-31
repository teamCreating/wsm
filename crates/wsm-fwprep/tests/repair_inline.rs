use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};
use wsm_fwprep::apfs::{S_IFLNK, S_IFREG, UF_COMPRESSED};
use wsm_fwprep::error::FwprepError;
use wsm_fwprep::fsmeta::{FsMetaEntry, FsMetaIndex, repair_inline};
use wsm_fwprep::manifest::{ManifestFsSummary, PrepManifest};

fn inline(path: &str, payload: &[u8]) -> FsMetaEntry {
    let size = payload.len() as u64;
    let mut header = b"fpmc".to_vec();
    header.extend_from_slice(&9u32.to_le_bytes());
    header.extend_from_slice(&size.to_le_bytes());
    header.push(0xcc);
    header.extend_from_slice(payload);
    FsMetaEntry {
        guest_path: format!("/{path}"),
        host_rel_path: path.into(),
        symlink_target: String::new(),
        mode: S_IFREG | 0o644,
        uid: 0,
        gid: 0,
        bsd_flags: UF_COMPRESSED,
        size,
        xattrs: [("com.apple.decmpfs".into(), header)].into(),
    }
}

fn prepare(dir: &Path, entries: Vec<FsMetaEntry>) {
    fs::create_dir_all(dir.join("rootfs")).unwrap();
    let total_entries = entries.len();
    let files = entries.iter().filter(|e| e.is_file()).count();
    let data = FsMetaIndex { entries }.to_bytes();
    fs::write(dir.join("fsmeta.bin"), &data).unwrap();
    PrepManifest {
        schema_version: 1,
        product_version: "test".into(),
        product_build_version: "test".into(),
        device_class: "test".into(),
        fs: Some(ManifestFsSummary {
            fsmeta_sha256: format!("{:x}", Sha256::digest(&data)),
            total_entries,
            files,
            dirs: 0,
            symlinks: total_entries - files,
            remapped_host_names: 0,
        }),
        cache: None,
        registry: None,
        static_trust_cache_sha256: None,
        cryptex_trust_cache_sha256: Default::default(),
        data_initialized: false,
    }
    .write_to_file(dir.join("manifest.json"))
    .unwrap();
}

#[test]
fn preview_then_repair_restores_only_same_length_zero_filled_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let mut symlink = inline("link", b"data");
    symlink.mode = S_IFLNK | 0o777;
    symlink.symlink_target = "edited".into();
    let mut plain = inline("plain", b"data");
    plain.bsd_flags = 0;
    prepare(
        dir,
        vec![
            inline("Resources/test.plist", b"bplist00\0\xcc"),
            inline("correct", b"data"),
            inline("edited", b"data"),
            inline("missing", b"data"),
            inline("short", b"data"),
            plain,
            symlink,
        ],
    );
    let root = dir.join("rootfs");
    fs::create_dir(root.join("Resources")).unwrap();
    let target = root.join("Resources/test.plist");
    fs::write(&target, [0; 10]).unwrap();
    fs::write(root.join("correct"), b"data").unwrap();
    fs::write(root.join("edited"), [0, 1, 0, 0]).unwrap();
    fs::write(root.join("short"), [0; 3]).unwrap();
    fs::write(root.join("plain"), [0; 4]).unwrap();
    fs::write(root.join("link"), [0; 4]).unwrap();
    let index = fs::read(dir.join("fsmeta.bin")).unwrap();

    for (apply, recoverable, correct) in [(false, 1, 1), (true, 1, 1), (true, 0, 2)] {
        let report = repair_inline(dir, apply).unwrap();
        assert_eq!(report.recoverable, recoverable);
        assert_eq!(report.correct, correct);
        assert_eq!(report.conflicts, 3);
        let expected = if apply { *b"bplist00\0\xcc" } else { [0; 10] };
        assert_eq!(fs::read(&target).unwrap(), expected);
        assert_eq!(fs::read(root.join("correct")).unwrap(), b"data");
        assert_eq!(fs::read(root.join("edited")).unwrap(), [0, 1, 0, 0]);
        assert_eq!(fs::read(root.join("short")).unwrap(), [0; 3]);
        assert_eq!(fs::read(root.join("plain")).unwrap(), [0; 4]);
        assert_eq!(fs::read(root.join("link")).unwrap(), [0; 4]);
        assert!(!root.join("missing").exists());
        assert_eq!(fs::read(dir.join("fsmeta.bin")).unwrap(), index);
    }
}

#[test]
fn mismatched_metadata_digest_blocks_preview_and_repair() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    prepare(dir, vec![inline("a", b"good")]);
    let target = dir.join("rootfs/a");
    fs::write(&target, [0; 4]).unwrap();
    // Both indexes are well formed and describe a repairable file.
    FsMetaIndex {
        entries: vec![inline("a", b"edit")],
    }
    .write_to_file(dir.join("fsmeta.bin"))
    .unwrap();
    for apply in [false, true] {
        assert!(matches!(
            repair_inline(dir, apply),
            Err(FwprepError::Integrity { .. })
        ));
        assert_eq!(fs::read(&target).unwrap(), [0; 4]);
    }
}

#[test]
fn invalid_host_paths_reject_the_entire_plan_before_writing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("Data")).unwrap();
    let outside = dir.join("Data/keep");
    fs::write(&outside, [0; 4]).unwrap();
    for path in [
        "",
        "../Data/keep",
        "nested/../../Data/keep",
        "a:extra",
        outside.to_str().unwrap(),
    ] {
        let mut bad = inline("z", b"data");
        bad.host_rel_path = path.into();
        prepare(dir, vec![inline("a", b"data"), bad]);
        let inside = dir.join("rootfs/a");
        fs::write(&inside, [0; 4]).unwrap();
        assert!(
            matches!(
                repair_inline(dir, true),
                Err(FwprepError::InvalidFormat { .. })
            ),
            "accepted {path:?}"
        );
        assert_eq!(fs::read(&inside).unwrap(), [0; 4]);
        assert_eq!(fs::read(&outside).unwrap(), [0; 4]);
    }
}

#[test]
fn inconsistent_payload_length_or_alias_prevents_partial_repairs() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let mut malformed = inline("z", b"data");
    malformed.xattrs.get_mut("com.apple.decmpfs").unwrap().pop();
    let mut alias = inline("z", b"edit");
    alias.host_rel_path = "a".into();
    for bad in [malformed, alias] {
        prepare(dir, vec![inline("a", b"data"), bad]);
        let target = dir.join("rootfs/a");
        fs::write(&target, [0; 4]).unwrap();
        assert!(matches!(
            repair_inline(dir, true),
            Err(FwprepError::InvalidFormat { .. })
        ));
        assert_eq!(fs::read(&target).unwrap(), [0; 4]);
    }
}
