//! Exercise real BSD traps through the synthetic ARM64 entry.
#![cfg(all(windows, target_arch = "x86_64"))]
mod support;

use std::fs;
use support::{Fixture, trap};
use wsm::runtime::DarwinProcess;
use wsm::vfs::{GUEST_DEV_DATA, GUEST_DEV_ROOTFS};

fn call(p: &mut DarwinProcess, number: i32, args: &[u64]) -> Result<u64, i32> {
    let result = trap(p, number, args);
    if p.ctx.nzcv & (1 << 29) != 0 {
        Err(result)
    } else {
        Ok(result as u64)
    }
}

#[test]
fn pipe_readv_returns_progress_before_an_empty_second_vector() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = p.loaded.initial_sp - 512;
    let read = call(&mut p, 42, &[]).unwrap();
    let write = p.ctx.x[1];
    assert_ne!(read, write);
    assert!(p.vm.guest_write_bytes(base, b"pipe"));
    assert_eq!(call(&mut p, 4, &[write, base, 4]), Ok(4));
    let vectors = base + 64;
    for (i, word) in [base + 16, 4, base + 32, 4].into_iter().enumerate() {
        assert!(p.vm.write_u64(vectors + i as u64 * 8, word));
    }
    assert_eq!(call(&mut p, 120, &[read, vectors, 2]), Ok(4));
    assert_eq!(p.vm.read_u32(base + 16), Some(u32::from_le_bytes(*b"pipe")));
    assert_eq!(call(&mut p, 6, &[write]), Ok(0));
    assert_eq!(call(&mut p, 3, &[read, base, 4]), Ok(0));
}

#[test]
fn access_extended_reports_each_path_and_reuses_the_previous_name() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = p.loaded.initial_sp - 512;
    let results = base + 256;
    let mut table = vec![0; 48];
    table[..4].copy_from_slice(&48u32.to_le_bytes());
    table[4..8].copy_from_slice(&4u32.to_le_bytes());
    table[20..24].copy_from_slice(&(1u32 << 10).to_le_bytes());
    table.extend_from_slice(b"/bin/testprog\0");
    let missing = table.len() as u32;
    table[32..36].copy_from_slice(&missing.to_le_bytes());
    table.extend_from_slice(b"/bin/missing\0");
    assert!(p.vm.guest_write_bytes(base, &table));
    let size = table.len() as u64;
    assert_eq!(call(&mut p, 284, &[base, size, results, 0]), Ok(0));
    assert_eq!(p.vm.read_u32(results), Some(0));
    assert_eq!(p.vm.read_u32(results + 4), Some(30)); // Read-only System volume.
    assert_eq!(p.vm.read_u32(results + 8), Some(2));
    assert!(p.vm.write_u32(base, size as u32));
    assert_eq!(call(&mut p, 284, &[base, size, results, 0]), Err(22));
}

#[test]
fn setattrlist_accepts_an_attribute_buffer_larger_than_the_mode() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = p.loaded.initial_sp - 1024;
    assert!(p.vm.guest_write_bytes(base, b"/tmp/attributes\0"));
    call(&mut p, 5, &[base, 0x202, 0o600]).unwrap();
    let mut attrs = [0; 24];
    attrs[..2].copy_from_slice(&5u16.to_le_bytes());
    attrs[4..8].copy_from_slice(&0x2_0000u32.to_le_bytes());
    assert!(p.vm.guest_write_bytes(base + 64, &attrs));
    assert!(p.vm.write_u32(base + 128, 0o640));
    let mut set_mode = |size| call(&mut p, 221, &[base, base + 64, base + 128, size, 1]);
    assert_eq!(set_mode(3), Err(22));
    assert_eq!(set_mode(8193), Err(12));
    assert_eq!(set_mode(0x138), Ok(0));
    assert_eq!(
        p.vfs.stat("/", "/tmp/attributes", true).unwrap().mode,
        0o100640
    );
}

#[test]
fn setattrlist_copies_creation_time_and_mode_together() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = p.loaded.initial_sp - 1024;
    let attrs = base + 64;
    let buffer = base + 128;
    assert!(p.vm.guest_write_bytes(base, b"/tmp/replacement\0"));
    let fd = call(&mut p, 5, &[base, 0x202, 0o600]).unwrap();
    let mut list = [0; 24];
    list[..2].copy_from_slice(&5u16.to_le_bytes());
    list[4..8].copy_from_slice(&0x2_0200u32.to_le_bytes());
    assert!(p.vm.guest_write_bytes(attrs, &list));
    assert!(p.vm.write_u64(buffer, 1_700_000_000));
    assert!(p.vm.write_u64(buffer + 8, 1200));
    assert!(p.vm.write_u32(buffer + 16, 0o640));
    assert_eq!(call(&mut p, 221, &[base, attrs, buffer, 0x148, 1]), Ok(0));
    assert_eq!(call(&mut p, 228, &[fd, attrs, buffer, 64, 0]), Ok(0));
    assert_eq!(p.vm.read_u32(buffer), Some(24));
    assert_eq!(p.vm.read_u64(buffer + 4), Some(1_700_000_000));
    assert_eq!(p.vm.read_u64(buffer + 12), Some(1200));
    assert_eq!(p.vm.read_u32(buffer + 20), Some(0o100640));
}

#[test]
fn listxattr_returns_an_empty_list_for_an_existing_file() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = p.loaded.initial_sp - 512;
    assert!(p.vm.guest_write_bytes(base, b"/tmp/xattrs\0"));
    let fd = call(&mut p, 5, &[base, 0x202, 0o600]).unwrap();
    let buffer = base + 128;
    assert!(p.vm.write_u32(buffer, u32::MAX));
    assert_eq!(call(&mut p, 240, &[base, buffer, 128, 1]), Ok(0));
    assert_eq!(p.vm.read_u32(buffer), Some(u32::MAX));
    assert_eq!(call(&mut p, 241, &[fd, 0, 0, 0]), Ok(0));
    assert_eq!(call(&mut p, 241, &[fd, 0, 0, 1]), Err(22));
    assert_eq!(call(&mut p, 241, &[u64::MAX, 0, 0, 0]), Err(9));
    assert!(p.vm.guest_write_bytes(base, b"/tmp/missing\0"));
    assert_eq!(call(&mut p, 240, &[base, 0, 0, 0]), Err(2));
}

#[test]
fn madv_zero_clears_reused_calloc_storage_and_keeps_adjacent_pages() {
    use wsm::vm::GUEST_PAGE_SIZE as PAGE;

    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = 0x74_8140_0000;
    let size = 0x28000;
    let table = base + PAGE;
    p.vm.map_anon_fixed(base, 2 * PAGE + size, 3, 7).unwrap();
    for offset in (0..size + 2 * PAGE).step_by(PAGE as usize) {
        assert!(p.vm.write_u64(base + offset, u64::MAX));
    }
    assert!(p.vm.write_u64(table + size - 8, 123));
    // Darwin malloc reuses dirty pages and asks the kernel to zero them.
    assert_eq!(call(&mut p, 75, &[table, size, 11]), Ok(0));
    let mut bytes = vec![1; size as usize];
    assert!(p.vm.guest_read_bytes(table, &mut bytes));
    assert!(bytes.iter().all(|&b| b == 0));
    assert_eq!(p.vm.read_u64(base), Some(u64::MAX));
    assert_eq!(p.vm.read_u64(table + size), Some(u64::MAX));
    assert!(p.vm.write_u64(table, 42));
    assert_eq!(p.vm.read_u64(table), Some(42));
}

#[test]
fn madv_zero_validates_the_range_and_rejects_executable_or_read_only_memory() {
    use wsm::vm::GUEST_PAGE_SIZE as PAGE;

    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = 0x7_0000_0000;
    p.vm.map_anon_fixed(base, PAGE, 3, 7).unwrap();
    assert!(p.vm.write_u64(base, 42));
    assert_eq!(call(&mut p, 75, &[base, PAGE + 1, 11]), Err(22));
    assert_eq!(call(&mut p, 75, &[base, u64::MAX, 11]), Err(22));
    assert_eq!(call(&mut p, 75, &[base, 0, 11]), Ok(0));
    for prot in [1, 7] {
        p.vm.map_anon_fixed(base + PAGE, PAGE, prot, 7).unwrap();
        assert_eq!(call(&mut p, 75, &[base, 2 * PAGE, 11]), Err(1));
        assert_eq!(p.vm.read_u64(base), Some(42));
    }
}

#[test]
fn data_creation_uses_umask_once_and_fchmod_preserves_the_file_type() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let out = path + 256;
    assert!(p.vm.guest_write_bytes(path, b"/tmp/metadata\0"));
    assert_eq!(call(&mut p, 60, &[0o077]), Ok(0o022));
    let fd = call(&mut p, 5, &[path, 0x202, 0o666]).unwrap();
    let dup = call(&mut p, 41, &[fd]).unwrap();
    assert_eq!(call(&mut p, 339, &[fd, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4).unwrap() & 0xffff, 0o100600);
    // Opening an existing file with O_CREAT must not overwrite the mode.
    assert_eq!(call(&mut p, 60, &[0]), Ok(0o077));
    let other = call(&mut p, 398, &[path, 0x200, 0o777]).unwrap();
    assert_eq!(call(&mut p, 339, &[other, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4).unwrap() & 0xffff, 0o100600);
    assert_eq!(call(&mut p, 60, &[0o077]), Ok(0));
    assert_eq!(call(&mut p, 124, &[fd, 0o47640]), Ok(0));
    for n in [fd, dup, other] {
        assert_eq!(call(&mut p, 339, &[n, out]), Ok(0));
        assert_eq!(p.vm.read_u32(out + 4).unwrap() & 0xffff, 0o100640);
    }
    assert_eq!(call(&mut p, 124, &[other, 0o600]), Ok(0));
    assert!(p.vm.guest_write_bytes(path + 64, b"/tmp/renamed\0"));
    assert_eq!(call(&mut p, 128, &[path, path + 64]), Ok(0));
    let mut after = fixture.spawn("/").unwrap();
    let st = after.vfs.stat("/", "/tmp/renamed", true).unwrap();
    assert_eq!(st.mode, 0o100600);
    assert_eq!(st.size, 0);
}

#[test]
fn directory_creation_and_relative_open_persist_data_permissions() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    assert_eq!(call(&mut p, 60, &[0o027]), Ok(0o022));
    assert!(p.vm.guest_write_bytes(path, b"/tmp/private\0"));
    assert_eq!(call(&mut p, 136, &[path, 0o777]), Ok(0));
    let dir = call(&mut p, 5, &[path, 0, 0]).unwrap();
    assert_eq!(p.vfs.stat("/", "/tmp/private", true).unwrap().mode, 0o40750);
    assert_eq!(call(&mut p, 124, &[dir, 0o700]), Ok(0));
    assert!(p.vm.guest_write_bytes(path, b"subdir\0"));
    assert_eq!(call(&mut p, 475, &[dir, path, 0o777]), Ok(0));
    assert!(p.vm.guest_write_bytes(path, b"subdir/file\0"));
    call(&mut p, 463, &[dir, path, 0x202, 0o666]).unwrap();
    let mut after = fixture.spawn("/").unwrap();
    for (path, mode) in [
        ("/tmp/private", 0o40700),
        ("/tmp/private/subdir", 0o40750),
        ("/tmp/private/subdir/file", 0o100640),
    ] {
        assert_eq!(after.vfs.stat("/", path, true).unwrap().mode, mode);
    }
}

#[test]
fn renameatx_np_publishes_a_permissioned_directory_between_dirfds() {
    const RENAME_NOFOLLOW_ANY: u64 = 0x10;
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let from = p.loaded.initial_sp - 1024;
    let to = from + 128;
    assert!(p.vm.guest_write_bytes(from, b"/private/tmp\0"));
    let tmp = call(&mut p, 5, &[from, 0, 0]).unwrap();
    assert!(p.vm.guest_write_bytes(to, b"parent\0"));
    assert_eq!(call(&mut p, 475, &[tmp, to, 0o755]), Ok(0));
    let parent = call(&mut p, 463, &[tmp, to, 0, 0]).unwrap();
    assert!(p.vm.guest_write_bytes(from, b".staging\0"));
    assert_eq!(call(&mut p, 475, &[tmp, from, 0o700]), Ok(0));
    let staged = call(&mut p, 463, &[tmp, from, 0, 0]).unwrap();
    assert_eq!(call(&mut p, 124, &[staged, 0o750]), Ok(0));

    assert!(p.vm.guest_write_bytes(to, b"published\0"));
    assert_eq!(
        call(&mut p, 488, &[tmp, from, parent, to, RENAME_NOFOLLOW_ANY]),
        Ok(0)
    );
    assert_eq!(call(&mut p, 463, &[tmp, from, 0, 0]), Err(2));
    // The open directory descriptor follows the move.
    assert!(p.vm.guest_write_bytes(from, b"child\0"));
    call(&mut p, 463, &[staged, from, 0x202, 0o600]).unwrap();
    let mut after = fixture.spawn("/").unwrap();
    for (path, mode) in [
        ("/private/tmp/parent/published", 0o40750),
        ("/private/tmp/parent/published/child", 0o100600),
    ] {
        assert_eq!(after.vfs.stat("/", path, true).unwrap().mode, mode);
    }
}

#[test]
fn renameatx_np_nofollow_any_rejects_intermediate_links_on_either_side() {
    const RENAME_NOFOLLOW_ANY: u64 = 0x10;
    let fixture = Fixture::new();
    let tmp = fixture.0.join("Data/private/tmp");
    fs::create_dir(tmp.join("real")).unwrap();
    fs::write(tmp.join("real/old"), b"original").unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let from = p.loaded.initial_sp - 1024;
    let to = from + 128;
    assert!(p.vm.guest_write_bytes(from, b"/private/tmp\0"));
    let dir = call(&mut p, 5, &[from, 0, 0]).unwrap();
    assert!(p.vm.guest_write_bytes(from, b"real\0"));
    assert!(p.vm.guest_write_bytes(to, b"alias\0"));
    assert_eq!(call(&mut p, 474, &[from, dir, to]), Ok(0)); // symlinkat

    for (source, dest) in [("alias/old", "real/new"), ("real/old", "alias/new")] {
        assert!(p.vm.guest_write_bytes(from, format!("{source}\0").as_bytes()));
        assert!(p.vm.guest_write_bytes(to, format!("{dest}\0").as_bytes()));
        assert_eq!(
            call(&mut p, 488, &[dir, from, dir, to, RENAME_NOFOLLOW_ANY]),
            Err(62) // ELOOP
        );
        assert_eq!(fs::read(tmp.join("real/old")).unwrap(), b"original");
        assert!(!tmp.join("real/new").exists());
    }
    // Without the flag the same destination alias resolves normally.
    assert_eq!(call(&mut p, 488, &[dir, from, dir, to, 0]), Ok(0));
    assert_eq!(fs::read(tmp.join("real/new")).unwrap(), b"original");
    assert!(!tmp.join("real/old").exists());
}

#[test]
fn renameatx_np_unsupported_swap_leaves_both_files_intact() {
    const RENAME_SWAP: u64 = 0x2;
    let fixture = Fixture::new();
    let tmp = fixture.0.join("Data/private/tmp");
    fs::write(tmp.join("left"), b"left contents").unwrap();
    fs::write(tmp.join("right"), b"right contents").unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let from = p.loaded.initial_sp - 1024;
    let to = from + 128;
    assert!(p.vm.guest_write_bytes(from, b"/private/tmp\0"));
    let dir = call(&mut p, 5, &[from, 0, 0]).unwrap();
    assert!(p.vm.guest_write_bytes(from, b"left\0"));
    assert!(p.vm.guest_write_bytes(to, b"right\0"));
    assert_eq!(
        call(&mut p, 488, &[dir, from, dir, to, RENAME_SWAP]),
        Err(45) // ENOTSUP
    );
    assert_eq!(fs::read(tmp.join("left")).unwrap(), b"left contents");
    assert_eq!(fs::read(tmp.join("right")).unwrap(), b"right contents");
}

#[test]
fn path_metadata_uses_the_same_owner_and_volume_checks_as_descriptors() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let relative = path + 128;
    let out = path + 256;
    assert!(p.vm.guest_write_bytes(path, b"/tmp\0"));
    let dir = call(&mut p, 5, &[path, 0]).unwrap();
    assert!(p.vm.guest_write_bytes(path, b"/tmp/item\0"));
    assert!(p.vm.guest_write_bytes(relative, b"item\0"));
    let file = call(&mut p, 5, &[path, 0x202, 0o644]).unwrap();
    assert_eq!(call(&mut p, 15, &[path, 0o600]), Ok(0));
    assert_eq!(call(&mut p, 339, &[file, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4).unwrap() & 0xffff, 0o100600);
    assert_eq!(call(&mut p, 467, &[dir, relative, 0o640, 0]), Ok(0));
    assert_eq!(call(&mut p, 467, &[dir, relative, 0o777, 1]), Err(22));
    assert_eq!(
        call(&mut p, 468, &[dir, relative, 0, u64::MAX, 0x20]),
        Ok(0)
    );
    assert_eq!(call(&mut p, 16, &[path, 501, 20]), Err(1));
    assert!(p.vm.guest_write_bytes(path, b"/bin/testprog\0"));
    assert_eq!(call(&mut p, 15, &[path, 0o644]), Err(30));
    assert_eq!(call(&mut p, 16, &[path, 0, 0]), Err(30));
    assert_eq!(call(&mut p, 23, &[501]), Ok(0));
    assert_eq!(call(&mut p, 467, &[dir, relative, 0o777, 0]), Err(1));
    assert_eq!(call(&mut p, 468, &[dir, relative, 0, 0, 0]), Err(1));
    let mut other = fixture.spawn("/").unwrap();
    assert_eq!(
        other.vfs.stat("/", "/tmp/item", true).unwrap().mode,
        0o100640
    );
}

#[test]
fn fchmod_respects_the_data_boundary_and_guest_owner() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    assert_eq!(call(&mut p, 124, &[9876, 0o700]), Err(9));
    assert!(p.vm.guest_write_bytes(path, b"/bin/testprog\0"));
    let system = call(&mut p, 5, &[path, 0, 0]).unwrap();
    assert_eq!(call(&mut p, 124, &[system, 0o700]), Err(30));
    assert!(p.vm.guest_write_bytes(path, b"/tmp/owned\0"));
    let fd = call(&mut p, 5, &[path, 0x202, 0o600]).unwrap();
    assert_eq!(call(&mut p, 23, &[501]), Ok(0));
    assert_eq!(call(&mut p, 124, &[fd, 0o777]), Err(1));
    assert_eq!(p.vfs.stat("/", "/tmp/owned", true).unwrap().mode, 0o100600);
    // A guest cannot name the host metadata stream directly.
    assert!(p.vm.guest_write_bytes(path, b"/tmp/owned:wsm.mode\0"));
    assert!(call(&mut p, 5, &[path, 2, 0]).is_err());
}

#[test]
fn guarded_writes_preserve_offset_for_positioned_io() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let guard = path + 64;
    let iov = path + 128;
    assert!(p.vm.guest_write_bytes(path, b"/tmp/guarded\0"));
    assert!(p.vm.write_u64(guard, 42));
    let fd = call(&mut p, 441, &[path, guard, 31, 0x302, 0o600]).unwrap();
    assert!(p.vm.guest_write_bytes(path, b"abcd"));
    assert_eq!(call(&mut p, 485, &[fd, guard, path, 1]), Ok(1));
    assert_eq!(call(&mut p, 486, &[fd, guard, path + 2, 2, 2]), Ok(2));
    assert!(p.vm.write_u64(iov, path + 1));
    assert!(p.vm.write_u64(iov + 8, 1));
    assert_eq!(call(&mut p, 487, &[fd, guard, iov, 1]), Ok(1));
    assert_eq!(call(&mut p, 442, &[fd, guard]), Ok(0));
    assert_eq!(
        fs::read(fixture.0.join("Data/private/tmp/guarded")).unwrap(),
        b"abcd"
    );
}

#[test]
fn posix_shm_is_shared_until_unlinked_and_survives_close() {
    use wsm::ipc::Client;
    use wsm::session::Session;
    let fixture = Fixture::new();
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let mut a = fixture.spawn("/").unwrap();
    let mut b = fixture.spawn("/").unwrap();
    let name = a.loaded.initial_sp - 2048;
    for worker in [&mut a, &mut b] {
        worker.ipc = Client::connect(session.connect().unwrap()).unwrap();
        assert!(worker.vm.guest_write_bytes(name, b"notify-shm\0"));
    }
    let fd = call(&mut a, 266, &[name, 0xa02, 0o644]).unwrap();
    assert_eq!(call(&mut b, 266, &[name, 0xa02, 0o644]), Err(17));
    let read = call(&mut b, 266, &[name, 0, 0]).unwrap();
    assert_eq!(call(&mut a, 201, &[fd, 2048]), Ok(0));
    let map = |p: &mut DarwinProcess, fd: u64, prot: u64| {
        call(p, 197, &[0, 2048, prot, 1, fd, 0]).map(|_| p.ctx.x[0])
    };
    let write_va = map(&mut a, fd, 3).unwrap();
    assert_eq!(map(&mut b, read, 3), Err(13));
    let read_va = map(&mut b, read, 1).unwrap();
    assert_eq!(call(&mut a, 267, &[name]), Ok(0));
    assert_eq!(call(&mut b, 266, &[name, 0, 0]), Err(2));
    assert_eq!(call(&mut a, 6, &[fd]), Ok(0));
    assert_eq!(call(&mut b, 6, &[read]), Ok(0));
    assert!(a.vm.write_u32(write_va, 0xabcd));
    assert_eq!(b.vm.read_u32(read_va), Some(0xabcd));
    assert!(!b.vm.guest_write_bytes(read_va, &[0]));
}

#[test]
fn console_writes_guest_diagnostics_to_stderr() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    assert!(p.vm.guest_write_bytes(path, b"/dev/console\0"));
    let fd = call(&mut p, 5, &[path, 0x20001, 0]).unwrap();
    assert!(p.vm.guest_write_bytes(path, b"diagnostic\n"));
    assert_eq!(call(&mut p, 4, &[fd, path, 11]), Ok(11));
    let iov = path + 256;
    assert!(p.vm.write_u64(iov, path));
    assert!(p.vm.write_u64(iov + 8, 10));
    assert!(p.vm.write_u64(iov + 16, path + 10));
    assert!(p.vm.write_u64(iov + 24, 1));
    assert_eq!(call(&mut p, 412, &[fd, iov, 2]), Ok(11));
    assert_eq!(p.stderr_buf, b"diagnostic\ndiagnostic\n");
    assert!(p.stdout_buf.is_empty());
    assert_eq!(call(&mut p, 339, &[fd, path]), Ok(0));
    assert_eq!(p.vm.read_u32(path), Some(wsm::vfs::GUEST_DEV_DEVFS));
}

#[test]
fn spawn_inherits_the_open_file_even_when_its_name_is_reused() {
    let fixture = Fixture::new();
    let old = fixture.0.join("Data/private/tmp/open");
    let moved = old.with_file_name("moved");
    fs::write(&old, b"abc").unwrap();
    let base = wsm::loader::DEFAULT_EXE_BASE;
    let image = support::build_synthetic_macho64(
        base,
        &[
            0xd280_0060, // mov x0, #3
            0x1000_00c1, // adr x1, .+24
            0xd280_0022, // mov x2, #1
            0xd280_0090, // mov x16, #4
            0xd400_1001, // write(3, "!", 1)
            0xd280_0030, // mov x16, #1
            0xd400_1001, // exit(bytes_written)
            0x21,
        ],
        None,
        Some(base + 0x1000),
    );
    fs::write(fixture.0.join("rootfs/bin/write"), image).unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let pidp = path + 128;
    let status = path + 160;
    assert!(p.vm.guest_write_bytes(path, b"/tmp/open\0"));
    assert_eq!(call(&mut p, 5, &[path, 2, 0]), Ok(3));
    assert_eq!(call(&mut p, 199, &[3, 1, 0]), Ok(1));
    fs::rename(&old, &moved).unwrap();
    fs::write(&old, b"xyz").unwrap();
    assert!(p.vm.guest_write_bytes(path, b"/bin/write\0"));
    assert_eq!(call(&mut p, 244, &[pidp, path, 0, 0, 0]), Ok(0));
    let pid = p.vm.read_u32(pidp).unwrap() as u64;
    assert_eq!(call(&mut p, 7, &[pid, status, 0, 0]), Ok(pid));
    assert_eq!(p.vm.read_u32(status), Some(1 << 8));
    assert_eq!(call(&mut p, 199, &[3, 0, 1]), Ok(2));
    assert_eq!(fs::read(moved).unwrap(), b"a!c");
    assert_eq!(fs::read(old).unwrap(), b"xyz");
}

#[test]
fn fileport_follows_moved_right_across_worker_exit() {
    use std::process::Command;
    use wsm::{ipc::Client, session::Session};
    const WORKER: &str = "WSM_TEST_FILEPORT_SENDER";
    if let Some(dir) = std::env::var_os(WORKER) {
        let mut p = DarwinProcess::spawn(dir.as_ref(), "/", "/bin/testprog", &[], &[], true, false)
            .unwrap();
        let path = p.loaded.initial_sp - 2048;
        let msg = path + 128;
        assert!(p.vm.guest_write_bytes(path, b"/tmp/old\0"));
        let fd = call(&mut p, 5, &[path, 2, 0]).unwrap();
        let before = p.ipc.stats().unwrap().ports;
        assert_eq!(call(&mut p, 430, &[fd, 0]), Err(14));
        assert_eq!(p.ipc.stats().unwrap().ports, before);
        let dest = p.ipc.lookup("fileport-test").unwrap();
        assert!(p.vm.guest_write_bytes(msg, &[0; 40]));
        assert!(p.vm.write_u32(msg, 0x8000_0013));
        assert!(p.vm.write_u32(msg + 4, 40));
        assert!(p.vm.write_u32(msg + 8, dest));
        assert!(p.vm.write_u32(msg + 24, 1));
        assert!(p.vm.guest_write_bytes(msg + 38, &[17])); // MOVE_SEND
        assert_eq!(call(&mut p, 430, &[fd, msg + 28]), Ok(0));
        // Seek after export. A reopened path or a copied offset would be wrong.
        assert_eq!(call(&mut p, 199, &[fd, 2, 0]), Ok(2));
        assert_eq!(p.ipc.mach_msg(&mut p.vm, msg, 40, 0, 0, 0, 1, 0), 0);
        assert_eq!(call(&mut p, 6, &[fd]), Ok(0));
        return;
    }
    let fixture = Fixture::new();
    let old = fixture.0.join("Data/private/tmp/old");
    let moved = old.with_file_name("moved");
    fs::write(&old, b"hello").unwrap();
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let mut p = fixture.spawn("/").unwrap();
    p.ipc = Client::connect(session.connect().unwrap()).unwrap();
    let receive = p.ipc.allocate(1).unwrap();
    assert_eq!(p.ipc.publish("fileport-test", receive), 0);
    assert_eq!(call(&mut p, 431, &[receive as u64]), Err(22));
    let baseline = p.ipc.stats().unwrap();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    let status = session
        .configure(&mut cmd)
        .args(["--exact", "fileport_follows_moved_right_across_worker_exit"])
        .env(WORKER, &fixture.0)
        .status()
        .unwrap();
    assert!(status.success());
    fs::rename(&old, &moved).unwrap();
    fs::write(&old, b"other").unwrap();
    let msg = p.loaded.initial_sp - 2048;
    assert_eq!(
        p.ipc
            .mach_msg(&mut p.vm, 0, 0, msg, 128, receive, 0x102, 1000),
        0
    );
    let name = p.vm.read_u32(msg + 28).unwrap();
    let fd = call(&mut p, 431, &[name as u64]).unwrap();
    assert_eq!(call(&mut p, 92, &[fd, 50, msg]), Ok(0));
    assert_eq!(p.vm.read_cstring(msg, 256).unwrap(), "/private/tmp/moved");
    assert_eq!(call(&mut p, 92, &[fd, 1]), Ok(1));
    assert_eq!(p.ipc.deallocate(name), 0);
    assert_eq!(call(&mut p, 431, &[name as u64]), Err(22));
    assert_eq!(call(&mut p, 3, &[fd, msg, 3]), Ok(3));
    let mut got = [0; 3];
    assert!(p.vm.read_bytes(msg, &mut got));
    assert_eq!(&got, b"llo");
    assert_eq!(call(&mut p, 4, &[fd, msg, 3]), Ok(3));
    assert_eq!(fs::read(moved).unwrap(), b"hellollo");
    assert_eq!(fs::read(old).unwrap(), b"other");
    assert_eq!(p.ipc.stats().unwrap(), baseline);
}

#[test]
fn guest_files_preserve_offsets_flags_and_object_identity() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let dest = path + 128;
    let out = path + 256;
    let attrs = path + 512;
    let data = path + 640;
    assert!(p.vm.guest_write_bytes(path, b"/tmp/test\0"));
    assert!(p.vm.guest_write_bytes(dest, b"/tmp/moved\0"));
    assert!(p.vm.guest_write_bytes(data, b"abc"));
    // O_CLOEXEC | O_CREAT | O_EXCL | O_RDWR.
    let fd = call(&mut p, 5, &[path, 0x0100_0a02, 0o600]).unwrap();
    assert_eq!(call(&mut p, 5, &[path, 0xa02, 0o600]), Err(17));
    assert_eq!(call(&mut p, 92, &[fd, 1]), Ok(1));
    assert_eq!(call(&mut p, 92, &[fd, 3]), Ok(2));
    let dup = call(&mut p, 41, &[fd]).unwrap();
    assert_eq!(call(&mut p, 92, &[dup, 1]), Ok(0));
    assert_eq!(call(&mut p, 4, &[fd, data, 3]), Ok(3));
    assert_eq!(call(&mut p, 154, &[dup, data, 1, 1]), Ok(1));
    assert_eq!(call(&mut p, 199, &[dup, 0, 1]), Ok(3));
    assert_eq!(call(&mut p, 339, &[fd, out]), Ok(0));
    assert_eq!(p.vm.read_u64(out + 96), Some(3));
    let ino = p.vm.read_u64(out + 8).unwrap();
    assert_eq!(call(&mut p, 128, &[path, dest]), Ok(0));
    assert_eq!(call(&mut p, 92, &[dup, 50, out]), Ok(0));
    assert_eq!(p.vm.read_cstring(out, 256).unwrap(), "/private/tmp/moved");
    assert_eq!(
        fs::read(fixture.0.join("Data/private/tmp/moved")).unwrap(),
        b"aac"
    );
    // ATTR_CMN_NAME, FSID, FILEID, FULLPATH, ATTR_FILE_DATALENGTH.
    assert!(p.vm.guest_write_bytes(attrs, &[0; 24]));
    assert!(p.vm.write_u32(attrs, 5));
    assert!(p.vm.write_u32(attrs + 4, 0x0a00_0005));
    assert!(p.vm.write_u32(attrs + 16, 0x200));
    for (num, arg) in [(220, dest), (228, fd)] {
        assert_eq!(call(&mut p, num, &[arg, attrs, out, 256, 0]), Ok(0));
        assert_eq!(p.vm.read_u32(out + 12), Some(GUEST_DEV_ROOTFS));
        assert_eq!(p.vm.read_u64(out + 20), Some(ino));
        assert_eq!(p.vm.read_u64(out + 36), Some(3));
        for (pos, text) in [(out + 4, "moved"), (out + 28, "/private/tmp/moved")] {
            let offset = p.vm.read_u32(pos).unwrap() as u64;
            assert_eq!(p.vm.read_cstring(pos + offset, 128).unwrap(), text);
            assert_eq!(p.vm.read_u32(pos + 4), Some(text.len() as u32 + 1));
        }
    }
    // The four-argument syscall must ignore any live caller value in x4.
    p.ctx.x[4] = 0xdead_beef;
    assert_eq!(call(&mut p, 427, &[data, 4, out + 12, ino]), Err(34));
    assert_eq!(call(&mut p, 427, &[data, 256, out + 12, ino]), Ok(19));
    assert_eq!(p.vm.read_cstring(data, 256).unwrap(), "/private/tmp/moved");
    assert_eq!(call(&mut p, 6, &[fd]), Ok(0));
    assert_eq!(call(&mut p, 6, &[dup]), Ok(0));
    assert_eq!(call(&mut p, 10, &[dest]), Ok(0));
    assert_eq!(call(&mut p, 427, &[data, 256, out + 12, ino]), Err(2));
}

#[test]
fn volume_enumeration_matches_statfs_and_directory_attributes() {
    use wsm::vfs::{GUEST_DEV_DEVFS, GUEST_DEV_PREBOOT};
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("rootfs/System/Volumes/Preboot")).unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let list = path + 128;
    let out = path - 12288;
    let stride = 2168;
    assert_eq!(call(&mut p, 347, &[0, 0, 2]), Ok(4));
    assert_eq!(call(&mut p, 347, &[out, stride - 1, 2]), Ok(0));
    assert_eq!(call(&mut p, 347, &[out, stride + 100, 2]), Ok(1));
    assert_eq!(call(&mut p, 347, &[1, stride, 2]), Err(14));
    assert_eq!(call(&mut p, 347, &[out, u64::MAX, 2]), Err(22));
    assert_eq!(call(&mut p, 347, &[out, 4 * stride, 2]), Ok(4));
    for (index, dev) in [
        GUEST_DEV_ROOTFS,
        GUEST_DEV_DEVFS,
        GUEST_DEV_DATA,
        GUEST_DEV_PREBOOT,
    ]
    .into_iter()
    .enumerate()
    {
        let entry = out + index as u64 * stride;
        assert_eq!(p.vm.read_u32(entry + 48), Some(dev));
        assert_eq!(
            p.vm.read_u32(entry + 2136),
            Some(u32::from(dev == GUEST_DEV_DATA))
        );
    }
    assert!(p.vm.guest_write_bytes(list, &[0; 24]));
    assert!(p.vm.write_u32(list, 5));
    assert!(p.vm.write_u32(list + 12, 4));
    for (name, expected) in [
        ("/\0", 1),
        ("/System\0", 0),
        ("/System/Volumes/Preboot\0", 1),
        ("/dev\0", 1),
    ] {
        assert!(p.vm.guest_write_bytes(path, name.as_bytes()));
        assert_eq!(call(&mut p, 220, &[path, list, out, 8, 0]), Ok(0));
        assert_eq!(p.vm.read_u32(out + 4), Some(expected));
    }
    assert!(p.vm.guest_write_bytes(path, b"/\0"));
    assert!(p.vm.write_u32(list + 12, 0));
    assert!(p.vm.write_u32(list + 8, 0xc000_0000));
    assert_eq!(call(&mut p, 220, &[path, list, out, 44, 0x20]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(44));
    assert_ne!(p.vm.read_u32(out + 8).unwrap() & 0x20000, 0);
    assert!(p.vm.write_u32(list + 8, 0x8002_4000));
    assert_eq!(call(&mut p, 220, &[path, list, out, 40, 0]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(40));
    assert_eq!(p.vm.read_u32(out + 4), Some(0x5001));
    assert_eq!(p.vm.read_u32(out + 12), Some(2));
    assert_eq!(p.vm.read_u32(out + 28), Some(2));
}

#[test]
fn only_indexed_firmware_volumes_advertise_persistent_paths_from_file_ids() {
    use wsm_fwprep::fsmeta::{FsMetaEntry, FsMetaIndex};

    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let list = path + 128;
    let out = path - 4096;
    let capabilities = |p: &mut DarwinProcess, name: &str| {
        assert!(p.vm.guest_write_bytes(path, format!("{name}\0").as_bytes()));
        assert!(p.vm.guest_write_bytes(list, &[0; 24]));
        assert!(p.vm.write_u32(list, 5));
        assert!(p.vm.write_u32(list + 8, 0x8002_0000)); // ATTR_VOL_INFO | ATTR_VOL_CAPABILITIES
        assert_eq!(call(p, 220, &[path, list, out, 36, 0]), Ok(0));
        p.vm.read_u32(out + 4).unwrap() & 0x4001
    };
    assert_eq!(capabilities(&mut p, "/"), 0);
    FsMetaIndex {
        entries: vec![FsMetaEntry {
            guest_path: "/".into(),
            host_rel_path: String::new(),
            symlink_target: String::new(),
            mode: 0o40755,
            uid: 0,
            gid: 0,
            bsd_flags: 0,
            size: 0,
            xattrs: Default::default(),
        }],
    }
    .write_to_file(fixture.0.join("fsmeta.bin"))
    .unwrap();
    let mut p = fixture.spawn("/").unwrap();
    assert_eq!(capabilities(&mut p, "/"), 0x4001);
    assert_eq!(capabilities(&mut p, "/System/Volumes/Data"), 0);
    assert_eq!(capabilities(&mut p, "/dev"), 0);
}

#[test]
fn mounted_data_and_the_home_firmlink_share_one_directory() {
    let fixture = Fixture::new();
    let mount = "/System/Volumes/Data";
    let home = "/Users/phase-test";
    fs::create_dir_all(fixture.0.join("rootfs/System/Volumes/Data")).unwrap();
    fs::create_dir_all(fixture.0.join("rootfs/Users")).unwrap();
    fs::create_dir_all(fixture.0.join("Data/Users/phase-test")).unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let list = path + 256;
    let out = path - 4096;
    let put_path = |p: &mut DarwinProcess, name: &str| {
        assert!(p.vm.guest_write_bytes(path, format!("{name}\0").as_bytes()));
    };
    let attr_string = |p: &mut DarwinProcess, pos| {
        let offset = p.vm.read_u32(pos).unwrap() as u64;
        p.vm.read_cstring(pos + offset, 1024).unwrap()
    };

    put_path(&mut p, mount);
    assert_eq!(call(&mut p, 345, &[path, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 48), Some(GUEST_DEV_DATA));
    assert_eq!(p.vm.read_cstring(out + 88, 1024).unwrap(), mount);
    assert_eq!(call(&mut p, 338, &[path, out]), Ok(0));
    let mount_ino = p.vm.read_u64(out + 8).unwrap();
    assert!(p.vm.guest_write_bytes(list, &[0; 24]));
    assert!(p.vm.write_u32(list, 5));
    assert!(p.vm.write_u32(list + 12, 4)); // ATTR_DIR_MOUNTSTATUS
    assert_eq!(call(&mut p, 220, &[path, list, out, 8, 0]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4), Some(1));

    let users = p.vfs.stat("/", "/Users", true).unwrap();
    assert_eq!(users.dev, GUEST_DEV_DATA);
    let root = p.vfs.stat("/", "/", true).unwrap();
    put_path(&mut p, "/");
    assert_eq!(call(&mut p, 338, &[path, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(GUEST_DEV_ROOTFS));

    for dir in ["/", mount] {
        let entries = p.vfs.read_dir(dir).unwrap();
        let item = entries.iter().find(|entry| entry.name == "Users").unwrap();
        assert_eq!(item.ino, users.ino);
    }
    put_path(&mut p, "/Users");
    assert!(p.vm.guest_write_bytes(list, &[0; 24]));
    assert!(p.vm.write_u32(list, 5));
    assert!(p.vm.write_u32(list + 4, 0x0400_0000)); // ATTR_CMN_PARENTID
    assert_eq!(call(&mut p, 220, &[path, list, out, 16, 0]), Ok(0));
    assert_eq!(p.vm.read_u64(out + 4), Some(root.ino));
    assert_eq!(call(&mut p, 220, &[path, list, out, 16, 0x200]), Ok(0));
    assert_eq!(p.vm.read_u64(out + 4), Some(mount_ino));

    // Finder walks /Users using device ID, type, full path and mount status.
    assert!(p.vm.write_u32(list + 4, 0x0800_000a));
    assert!(p.vm.write_u32(list + 12, 4));
    assert_eq!(call(&mut p, 220, &[path, list, out, 64, 0x21]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4), Some(GUEST_DEV_ROOTFS));
    assert_eq!(p.vm.read_u32(out + 20), Some(0));
    assert_eq!(attr_string(&mut p, out + 12), "/Users");
    assert_eq!(call(&mut p, 220, &[path, list, out, 64, 0x221]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4), Some(GUEST_DEV_DATA));

    let canonical = p.vfs.stat("/", home, true).unwrap();
    put_path(&mut p, &format!("{mount}{home}"));
    let fd = call(&mut p, 5, &[path, 0, 0]).unwrap();
    assert_eq!(call(&mut p, 339, &[fd, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(GUEST_DEV_ROOTFS));
    assert_eq!(p.vm.read_u64(out + 8), Some(canonical.ino));
    assert_eq!(call(&mut p, 470, &[fd, 0, out, 0x600]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(GUEST_DEV_DATA));
    assert_eq!(p.vm.read_u64(out + 8), Some(canonical.ino));

    assert!(p.vm.write_u32(list + 4, 0x0e00_0005)); // Name, fsid, file ID, parent ID, full path.
    assert!(p.vm.write_u32(list + 12, 0));
    assert_eq!(call(&mut p, 228, &[fd, list, out, 512, 0]), Ok(0));
    assert_eq!(attr_string(&mut p, out + 4), "phase-test");
    assert_eq!(p.vm.read_u32(out + 12), Some(GUEST_DEV_ROOTFS));
    assert_eq!(p.vm.read_u64(out + 20), Some(canonical.ino));
    assert_eq!(p.vm.read_u64(out + 28), Some(users.ino));
    assert_eq!(attr_string(&mut p, out + 36), home);
    assert_eq!(
        call(&mut p, 427, &[path, 256, out + 12, canonical.ino]),
        Ok(home.len() as u64 + 1)
    );
    assert_eq!(p.vm.read_cstring(path, 256).unwrap(), home);
    assert_eq!(
        call(&mut p, 217, &[path, 256, out + 12, canonical.ino, 0x200]),
        Err(2)
    );
    assert_eq!(call(&mut p, 92, &[fd, 50, out]), Ok(0));
    assert_eq!(p.vm.read_cstring(out, 256).unwrap(), home);
    assert_eq!(call(&mut p, 92, &[fd, 102, out]), Ok(0));
    assert_eq!(
        p.vm.read_cstring(out, 256).unwrap(),
        format!("{mount}{home}")
    );
    assert!(p.vm.write_u32(list + 4, 0));
    assert!(p.vm.write_u32(list + 20, 0xa0)); // Physical path and real fsid.
    assert_eq!(call(&mut p, 228, &[fd, list, out, 512, 0x20]), Ok(0));
    assert_eq!(attr_string(&mut p, out + 4), format!("{mount}{home}"));
    assert_eq!(p.vm.read_u32(out + 12), Some(GUEST_DEV_DATA));
    assert!(p.vm.write_u64(list, GUEST_DEV_DATA as u64));
    assert_eq!(
        call(&mut p, 217, &[out, 256, list, canonical.ino, 0x280]),
        Ok((mount.len() + home.len() + 1) as u64)
    );
    assert_eq!(
        p.vm.read_cstring(out, 256).unwrap(),
        format!("{mount}{home}")
    );
    put_path(&mut p, &format!("{mount}/phase-test"));
    assert_eq!(call(&mut p, 338, &[path, out]), Err(2));
}

#[test]
fn preboot_has_a_separate_read_only_volume_identity() {
    use wsm::vfs::GUEST_DEV_PREBOOT;
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("rootfs/System/Volumes/Preboot")).unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let out = path - 4096;
    assert!(p.vm.guest_write_bytes(path, b"/System/Volumes/Preboot/\0"));
    assert_eq!(call(&mut p, 345, &[path, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 48), Some(GUEST_DEV_PREBOOT));
    assert_eq!(p.vm.read_u32(out + 64), Some(0x1001));
    assert_eq!(
        p.vm.read_cstring(out + 88, 1024).unwrap(),
        "/System/Volumes/Preboot"
    );
    assert_eq!(call(&mut p, 338, &[path, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(GUEST_DEV_PREBOOT));
    assert_eq!(call(&mut p, 33, &[path, 2]), Err(30));
}

#[test]
fn data_is_writable_and_system_stays_read_only() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("Data/Users")).unwrap();
    fs::create_dir_all(fixture.0.join("Data/private/var")).unwrap();
    fs::create_dir_all(fixture.0.join("rootfs/System")).unwrap();
    let lower = fixture.0.join("rootfs/System/readonly");
    fs::write(&lower, b"readonly").unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    assert!(p.vm.guest_write_bytes(path, b"/System/readonly\0"));
    assert_eq!(call(&mut p, 33, &[path, 2]), Err(30));
    assert_eq!(call(&mut p, 466, &[0, path, 2, 0]), Err(30));
    assert_eq!(call(&mut p, 33, &[path, 4]), Ok(0));
    let out = path - 4096;
    assert_eq!(call(&mut p, 345, &[path, out]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 48), Some(GUEST_DEV_ROOTFS));
    assert_eq!(p.vm.read_u32(out + 64), Some(0x5001));
    assert_eq!(p.vm.read_cstring(out + 88, 1024).unwrap(), "/");
    assert_eq!(call(&mut p, 345, &[path, 0]), Err(14));
    assert_eq!(call(&mut p, 346, &[999, out]), Err(9));
    assert_eq!(call(&mut p, 5, &[path, 0x401, 0]), Err(30));
    let fd = call(&mut p, 5, &[path, 0, 0]).unwrap();
    let write_check = |p: &mut DarwinProcess, filter: u64, arg: u64| {
        p.vm.guest_write_bytes(out + 128, b"Sandbox\0");
        p.vm.guest_write_bytes(out + 144, b"file-write-data\0");
        p.vm.write_u64(out, out + 80);
        p.vm.write_u64(out + 16, out + 144);
        p.vm.write_u64(out + 24, filter);
        p.vm.write_u64(out + 32, arg);
        p.vm.write_u64(out + 80, u64::MAX);
        assert_eq!(call(p, 381, &[out + 128, 2, out]), Ok(0));
        p.vm.read_u64(out + 80)
    };
    assert_eq!(write_check(&mut p, 0xf0, fd), Some(1));
    assert_eq!(write_check(&mut p, 1, path), Some(1));
    assert_eq!(call(&mut p, 92, &[fd, 4, 2]), Ok(0));
    assert_eq!(call(&mut p, 4, &[fd, path, 1]), Err(9));
    assert_eq!(call(&mut p, 10, &[path]), Err(30));
    assert_eq!(fs::read(lower).unwrap(), b"readonly");
    for value in ["/Users", "/tmp", "/var"] {
        assert!(p.vm.guest_write_bytes(path, format!("{value}/work\0").as_bytes()));
        assert_eq!(call(&mut p, 136, &[path, 0o755]), Ok(0));
        let dir = call(&mut p, 5, &[path, 0x0010_0000, 0]).unwrap();
        assert!(p.vm.guest_write_bytes(path + 256, b"file\0"));
        let file = call(&mut p, 463, &[dir, path + 256, 0x201, 0o644]).unwrap();
        assert_eq!(call(&mut p, 466, &[dir, path + 256, 2, 0]), Ok(0));
        assert_eq!(write_check(&mut p, 0xf0, file), Some(0));
        assert_eq!(write_check(&mut p, 1, path), Some(0));
        assert_eq!(call(&mut p, 346, &[file, out]), Ok(0));
        assert_eq!(p.vm.read_u32(out + 48), Some(GUEST_DEV_DATA));
        assert_eq!(p.vm.read_u32(out + 64), Some(0x1000));
        assert_eq!(
            p.vm.read_cstring(out + 88, 1024).unwrap(),
            "/System/Volumes/Data"
        );
        assert_eq!(call(&mut p, 3, &[file, path, 1]), Err(9));
        assert_eq!(call(&mut p, 6, &[file]), Ok(0));
        assert_eq!(call(&mut p, 472, &[dir, path + 256, 0]), Ok(0));
        assert_eq!(call(&mut p, 137, &[path]), Ok(0));
    }
    for value in [
        "/tmp/..\\..\\outside",
        "/tmp/../etc/probe",
        "/tmp/CON",
        "/tmp/file:stream",
    ] {
        assert!(p.vm.guest_write_bytes(path, format!("{value}\0").as_bytes()));
        assert!(call(&mut p, 5, &[path, 0x201, 0]).is_err());
    }
}

#[test]
fn getattrlist_home_walk_skips_directory_fields_for_a_symlink() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let target = path + 128;
    let list = target + 128;
    let out = list + 128;
    assert!(p.vm.guest_write_bytes(target, b"/tmp\0"));
    assert!(p.vm.guest_write_bytes(path, b"/tmp/alias\0"));
    assert_eq!(call(&mut p, 57, &[target, path]), Ok(0));
    // HomeDirMechanism asks for OBJTYPE and DIR_MOUNTSTATUS together.
    assert!(p.vm.guest_write_bytes(list, &[0; 24]));
    assert!(p.vm.write_u32(list, 5));
    assert!(p.vm.write_u32(list + 4, 8));
    assert!(p.vm.write_u32(list + 12, 4));
    assert!(p.vm.write_u32(out + 8, 0xdead_beef));
    assert_eq!(call(&mut p, 220, &[path, list, out, 12, 1]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(8));
    assert_eq!(p.vm.read_u32(out + 4), Some(5)); // VLNK
    assert_eq!(p.vm.read_u32(out + 8), Some(0xdead_beef));
    assert!(p.vm.write_u32(list + 16, 1)); // file link count is irrelevant to a directory
    assert_eq!(call(&mut p, 220, &[path, list, out, 32, 0]), Ok(0));
    assert_eq!(p.vm.read_u32(out), Some(12));
    assert_eq!(p.vm.read_u32(out + 4), Some(2)); // VDIR
    assert_eq!(p.vm.read_u32(out + 8), Some(0));
    assert!(p.vm.write_u32(list + 12, 0x8000_0000));
    assert_eq!(call(&mut p, 220, &[path, list, out, 32, 0]), Err(22));
}

#[test]
fn getattrlist_omits_cmn_error_on_successful_entries() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("rootfs/System/FeatureFlags/Domain")).unwrap();
    fs::write(
        fixture
            .0
            .join("rootfs/System/FeatureFlags/Domain/MenuBar.plist"),
        b"plist",
    )
    .unwrap();
    let mut p = fixture.spawn("/").unwrap();
    let path = p.loaded.initial_sp - 2048;
    let list = path + 128;
    let out = path - 4096;

    // Request ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_ERROR | ATTR_CMN_NAME | ATTR_CMN_OBJTYPE.
    assert!(p.vm.guest_write_bytes(list, &[0; 24]));
    assert!(p.vm.write_u32(list, 5));
    assert!(p.vm.write_u32(list + 4, 0xa000_0009));

    // Directory getattrlist: ATTR_CMN_ERROR must be cleared in returned_attrs and omitted from payload.
    assert!(p.vm.guest_write_bytes(path, b"/System/FeatureFlags/Domain\0"));
    assert_eq!(call(&mut p, 220, &[path, list, out, 256, 0x25]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4), Some(0x8000_0009));
    // Layout: [len:4][returned:20][name_attrref:8][objtype:4] -> objtype at +32 = VDIR (2).
    assert_eq!(p.vm.read_u32(out + 32), Some(2));
    let name_off = p.vm.read_u32(out + 24).unwrap() as u64;
    assert_eq!(
        p.vm.read_cstring(out + 24 + name_off, 64).unwrap(),
        "Domain"
    );

    // Regular file getattrlist: same layout, objtype = VREG (1).
    assert!(p.vm.guest_write_bytes(path, b"/System/FeatureFlags/Domain/MenuBar.plist\0"));
    assert_eq!(call(&mut p, 220, &[path, list, out, 256, 0x25]), Ok(0));
    assert_eq!(p.vm.read_u32(out + 4), Some(0x8000_0009));
    assert_eq!(p.vm.read_u32(out + 32), Some(1));

    // getattrlistbulk on the directory also clears ATTR_CMN_ERROR on successful entries.
    assert!(p.vm.guest_write_bytes(path, b"/System/FeatureFlags/Domain\0"));
    let dir = call(&mut p, 5, &[path, 0x0010_0000, 0]).unwrap();
    assert_eq!(call(&mut p, 461, &[dir, list, out, 256, 0x25]), Ok(1));
    assert_eq!(p.vm.read_u32(out + 4), Some(0x8000_0009));
    assert_eq!(p.vm.read_u32(out + 32), Some(1));
    let bulk_off = p.vm.read_u32(out + 24).unwrap() as u64;
    assert_eq!(
        p.vm.read_cstring(out + 24 + bulk_off, 64).unwrap(),
        "MenuBar.plist"
    );
    assert_eq!(call(&mut p, 6, &[dir]), Ok(0));

    // Requesting ATTR_CMN_ERROR without ATTR_CMN_RETURNED_ATTRS fails with EINVAL.
    assert!(p.vm.write_u32(list + 4, 0x2000_0008));
    assert_eq!(call(&mut p, 220, &[path, list, out, 256, 0]), Err(22));
}
