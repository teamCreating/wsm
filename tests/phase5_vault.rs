//! Real Darwin traps with an isolated Data directory and synthetic dyld.
#![cfg(all(windows, target_arch = "x86_64"))]
mod support;
use std::fs;
use support::{Fixture, trap};
use wsm::runtime::DarwinProcess;

fn call(p: &mut DarwinProcess, number: i32, args: &[u64]) -> Result<u64, i32> {
    let value = trap(p, number, args);
    if p.ctx.nzcv & (1 << 29) == 0 {
        Ok(value as u64)
    } else {
        Err(value)
    }
}

const PARENT: &str = "/private/var/folders/zz/zyxvpxvq6csfxvn_n0000000000000/0";
const CLASS: &str = "com.apple.LaunchServices.dv";

#[test]
fn staged_container_owner_survives_publication_and_reopen() {
    let fixture = Fixture::new();
    let data = fixture.0.join("Data");
    let accounts = data.join("private/var/db/dslocal/nodes/Default/users");
    fs::create_dir_all(&accounts).unwrap();
    fs::create_dir_all(data.join("Users/test")).unwrap();
    fs::write(
        accounts.join("test.plist"),
        r#"<plist version="1.0"><dict>
        <key>name</key><array><string>test</string></array>
        <key>home</key><array><string>/Users/test</string></array>
        <key>uid</key><array><string>501</string></array>
        <key>gid</key><array><string>20</string></array>
        </dict></plist>"#,
    )
    .unwrap();
    let stage = "/private/var/root/Library/Caches/com.apple.containermanagerd/System/Staging";
    let dest = "/private/var/containers/Data/ProtectedSystem";
    for dir in [stage, dest] {
        fs::create_dir_all(data.join(&dir[1..])).unwrap();
    }
    let mut p = fixture.spawn("/").unwrap();
    let src = p.loaded.initial_sp - 4096;
    let dst = src + 256;
    let buf = dst + 256;
    assert!(p.vm.guest_write_bytes(src, format!("{stage}/new\0").as_bytes()));
    assert!(p.vm.guest_write_bytes(dst, format!("{dest}/published\0").as_bytes()));
    assert_eq!(call(&mut p, 136, &[src, 0o700]), Ok(0));
    let fd = call(&mut p, 5, &[src, 0x1100100, 0]).unwrap();
    assert_eq!(call(&mut p, 123, &[fd, 501, 0]), Err(1));
    assert_eq!(call(&mut p, 123, &[fd, 502, 20]), Err(1));
    assert_eq!(call(&mut p, 123, &[fd, 501, 20]), Ok(0));
    assert_eq!(call(&mut p, 339, &[fd, buf]), Ok(0));
    assert_eq!(p.vm.read_u32(buf + 16), Some(501));
    assert_eq!(p.vm.read_u32(buf + 20), Some(20));
    assert_eq!(call(&mut p, 6, &[fd]), Ok(0));
    assert_eq!(call(&mut p, 128, &[src, dst]), Ok(0));
    let mut other = fixture.spawn("/").unwrap();
    let stat = other
        .vfs
        .stat("/", &format!("{dest}/published"), true)
        .unwrap();
    assert_eq!((stat.uid, stat.gid, stat.mode & 0o777), (501, 20, 0o700));
    let fd = call(&mut p, 5, &[dst, 0, 0]).unwrap();
    assert_eq!(call(&mut p, 23, &[502]), Ok(0));
    assert_eq!(call(&mut p, 123, &[fd, 501, 20]), Err(1));
}

#[test]
fn container_metadata_uses_default_protection_and_preserves_link_target() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 4096;
    let link = path + 128;
    let list = link + 128;
    let mode = list + 32;
    assert!(p.vm.guest_write_bytes(path, b"/tmp/metadata.plist\0"));
    assert!(p.vm.guest_write_bytes(link, b"/tmp/metadata.link\0"));
    let default_class = u64::from(u32::MAX);
    assert_eq!(call(&mut p, 216, &[path, 0x701, 1, 0, 0o600]), Err(45));
    assert_eq!(
        call(&mut p, 216, &[path, 0x701, default_class, 1, 0o600]),
        Err(45)
    );
    let fd = call(&mut p, 216, &[path, 0x701, default_class, 0, 0o600]).unwrap();
    assert_eq!(call(&mut p, 123, &[fd, 0, 0]), Ok(0));
    assert_eq!(call(&mut p, 123, &[fd, 501, 20]), Err(1));
    assert_eq!(call(&mut p, 6, &[fd]), Ok(0));
    assert_eq!(call(&mut p, 123, &[fd, 0, 0]), Err(9));
    let name = mode + 16;
    assert!(p.vm.guest_write_bytes(name, b"com.apple.metadata:com_apple_backup_excludeItem\0"));
    assert_eq!(call(&mut p, 238, &[link, name, 1]), Err(2));
    assert_eq!(call(&mut p, 57, &[path, link]), Ok(0));
    assert_eq!(call(&mut p, 238, &[link, name, 1]), Err(93));
    assert!(p.vm.guest_write_bytes(list, &[0; 24]));
    assert!(p.vm.write_u32(list, 5));
    assert!(p.vm.write_u32(list + 4, 0x2_0000));
    assert!(p.vm.write_u32(mode, 0o700));
    assert_eq!(call(&mut p, 221, &[link, list, mode, 3, 1]), Err(22));
    assert_eq!(call(&mut p, 221, &[link, list, mode, 4, 1]), Ok(0));
    for (follow, expected) in [(1, 0o700), (0, 0o600)] {
        assert_eq!(call(&mut p, 220, &[link, list, mode, 8, follow]), Ok(0));
        assert_eq!(p.vm.read_u32(mode + 4).unwrap() & 0o777, expected);
    }
}

#[test]
fn unsigned_root_cannot_grant_a_storage_class() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let buf = p.loaded.initial_sp - 4096;
    assert!(p.vm.guest_write_bytes(buf, b"/tmp\0"));
    let fd = call(&mut p, 5, &[buf, 0, 0]).unwrap();
    assert!(p.vm.write_u64(buf, fd));
    assert!(p.vm.write_u64(buf + 8, buf + 64));
    assert!(p.vm.guest_write_bytes(buf + 64, format!("{CLASS}\0").as_bytes()));
    assert!(p.vm.guest_write_bytes(buf + 128, b"Sandbox\0"));
    assert_eq!(call(&mut p, 381, &[buf + 128, 0x105, buf]), Err(13));
    assert_eq!(call(&mut p, 35, &[fd, 0x80]), Err(13));
    assert!(p.vm.guest_write_bytes(buf, format!("{PARENT}/{CLASS}\0").as_bytes()));
    assert_eq!(call(&mut p, 136, &[buf, 0o700]), Err(13));
}

#[test]
#[ignore = "requires a prepared runtime with lsd and its matching static trust cache"]
fn verified_storage_grant_is_private_and_cannot_be_transferred() {
    let fixture = Fixture::new();
    let runtime = std::path::PathBuf::from(
        std::env::var_os("WSM_RUNTIME_DIR").unwrap_or_else(|| "runtime-out".into()),
    );
    for file in ["StaticTrustCache.bin", "manifest.json"] {
        fs::copy(runtime.join(file), fixture.0.join(file)).unwrap();
    }
    fs::copy(
        runtime.join("rootfs/usr/libexec/lsd"),
        fixture.0.join("rootfs/bin/testprog"),
    )
    .unwrap();
    let mut p = fixture.spawn("/").unwrap();
    assert_eq!(p.vfs.data_dir, fixture.0.join("Data"));
    fs::create_dir_all(p.vfs.data_overlay_host_path(PARENT).unwrap()).unwrap();
    let buf = p.loaded.initial_sp - 4096;
    let dir = format!("{PARENT}/{CLASS}");
    assert!(p.vm.guest_write_bytes(buf, format!("{dir}\0").as_bytes()));
    assert_eq!(call(&mut p, 136, &[buf, 0o700]), Ok(0));
    let fd = call(&mut p, 5, &[buf, 0x60100000, 0]).unwrap();
    assert_eq!(call(&mut p, 35, &[fd, 0x80]), Err(13));
    assert!(p.vm.write_u64(buf, fd));
    assert!(p.vm.write_u64(buf + 8, buf + 64));
    assert!(p.vm.guest_write_bytes(buf + 64, format!("{CLASS}\0").as_bytes()));
    assert!(p.vm.guest_write_bytes(buf + 128, b"Sandbox\0"));
    assert_eq!(call(&mut p, 381, &[buf + 128, 0x105, buf]), Ok(0));
    assert_eq!(call(&mut p, 35, &[fd, 0x80]), Ok(0));
    assert_eq!(call(&mut p, 339, &[fd, buf]), Ok(0));
    assert_eq!(p.vm.read_u32(buf + 116), Some(0x80));
    assert!(p.vm.guest_write_bytes(buf, b"database\0"));
    let file = call(&mut p, 463, &[fd, buf, 0x202, 0o600]).unwrap();
    assert_eq!(call(&mut p, 430, &[file, buf + 128]), Err(22));
    assert!(p.vm.guest_write_bytes(buf + 128, b"/tmp/database\0"));
    assert_eq!(
        call(&mut p, 465, &[fd, buf, (-2i64) as u64, buf + 128]),
        Err(1)
    );
    let mut guest = fixture.spawn("/").unwrap();
    assert_eq!(guest.vfs.stat("/", &dir, true).unwrap().bsd_flags, 0x80);
    fs::write(fixture.0.join("StaticTrustCache.bin"), []).unwrap();
    let mut denied = fixture.spawn("/").unwrap();
    assert_eq!(denied.vfs.stat("/", &dir, true).unwrap_err(), 13);
}
