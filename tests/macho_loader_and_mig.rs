//! Phase 2 verification suite for Fat/arm64e Mach-O loader, `KernelArgs` stack,
//! `mach_msg2_trap (-47)` MIG `TASK_BOOTSTRAP_PORT -> MACH_PORT_NULL`, and `GuestVfs`.

#![cfg(all(windows, target_arch = "x86_64"))]

use std::fs;

use wsm::commpage::HostClock;
mod support;
use support::{Fixture, trap};
use wsm::loader::{CPU_SUBTYPE_ARM64E, load_guest_process, parse_macho64};
use wsm::runtime::{MACH_PORT_NULL, MACH_PORT_TASK_SELF};
use wsm::vfs::GuestVfs;
use wsm::vm::VmSpace;

#[test]
fn csops_reads_preboot_metadata_without_granting_platform_status() {
    let fixture = Fixture::new();
    let preboot = "System/Volumes/Preboot/Cryptexes/OS";
    fs::create_dir_all(fixture.0.join("rootfs").join(preboot)).unwrap();
    for (path, guest, expected) in [
        ("rootfs/System/Volumes/Preboot/Cryptexes/OS", preboot, 0),
        ("Data/private/tmp", "private/tmp", 2), // ENOENT for a writable copy
    ] {
        fs::copy(fixture.0.join("rootfs/bin/testprog"), fixture.0.join(path).join("helper"))
            .unwrap();
        let mut proc = wsm::runtime::DarwinProcess::spawn(
            &fixture.0,
            "/",
            &format!("/{guest}/helper"),
            &[],
            &[],
            true,
            false,
        )
        .unwrap();
        let buf = proc.ctx.sp - 128;
        assert_eq!(trap(&mut proc, 169, &[0, 6, buf, 8]), expected);
        if expected == 0 {
            assert_eq!(proc.vm.read_u64(buf), Some(0x1000)); // Fat slice offset
        }
        assert!(proc.vm.write_u32(buf, u32::MAX));
        assert_eq!(trap(&mut proc, 169, &[0, 0, buf, 4]), expected);
        assert_eq!(proc.vm.read_u32(buf), Some(if expected == 0 { 0 } else { u32::MAX }));
        assert_eq!(trap(&mut proc, 169, &[0, 16, buf, 8]), expected);
    }
}

#[test]
fn fat_arm64e_loader_kernel_args_and_mig_bootstrap_null() {
    let fixture = Fixture::new();
    let tmp = &fixture.0;
    let exe_fat = fs::read(tmp.join("rootfs/bin/testprog")).unwrap();

    // Verify Fat arm64e slice selection
    let parsed = parse_macho64(&exe_fat).unwrap();
    assert_eq!(parsed.cpusubtype & 0xFF, CPU_SUBTYPE_ARM64E);
    assert_eq!(parsed.dylinker.as_deref(), Some("/usr/lib/dyld"));

    // Verify KernelArgs stack & execution via DarwinProcess
    let mut proc = fixture.spawn("/").expect("spawn synthetic dyld process");

    assert_eq!(proc.loaded.entry_pc, 0x1_0400_1000);
    assert_eq!(proc.loaded.initial_sp % 16, 0);
    assert_eq!(
        proc.vm.read_u64(proc.loaded.initial_sp),
        Some(proc.loaded.exe_mh_addr)
    );
    assert_eq!(proc.vm.read_u64(proc.loaded.initial_sp + 8), Some(2)); // argc = 2

    // Test MIG 3409 (task_get_special_port_from_user, TASK_BOOTSTRAP_PORT=4) -> MACH_PORT_NULL complex reply
    let msg_va = 0x1_6F90_0000u64;
    let mut req = [0u8; 40];
    req[0..4].copy_from_slice(&0x1513u32.to_le_bytes()); // msgh_bits
    req[4..8].copy_from_slice(&36u32.to_le_bytes()); // msgh_size
    req[8..12].copy_from_slice(&MACH_PORT_TASK_SELF.to_le_bytes()); // remote
    req[12..16].copy_from_slice(&0x9003u32.to_le_bytes()); // local reply port
    req[20..24].copy_from_slice(&3409i32.to_le_bytes()); // msgh_id = task_get_special_port_from_user
    req[32..36].copy_from_slice(&4u32.to_le_bytes()); // which = TASK_BOOTSTRAP_PORT
    assert!(proc.vm.guest_write_bytes(msg_va, &req));

    let kr = trap(
        &mut proc,
        -47,
        &[
            msg_va,
            0x2_0000_0003, // MACH64_SEND_KOBJECT_CALL | MACH_SEND_MSG | MACH_RCV_MSG
            (36 << 32) | 0x1513,
            (0x9003 << 32) | MACH_PORT_TASK_SELF as u64,
            3409 << 32,
            0x9003 << 32,
            64,
            0,
        ],
    );
    assert_eq!(kr, 0);
    let reply_bits = proc.vm.read_u32(msg_va).unwrap();
    let reply_id = proc.vm.read_u32(msg_va + 20).unwrap();
    let desc_count = proc.vm.read_u32(msg_va + 24).unwrap();
    let port_name = proc.vm.read_u32(msg_va + 28).unwrap();
    let mut disp_type = [0u8; 2];
    proc.vm.read_bytes(msg_va + 38, &mut disp_type);
    assert_ne!(
        reply_bits & 0x8000_0000,
        0,
        "reply must be MACH_MSGH_BITS_COMPLEX"
    );
    assert_eq!(reply_id, 3509);
    assert_eq!(desc_count, 1);
    assert_eq!(port_name, MACH_PORT_NULL);
    assert_eq!(disp_type[0], 17, "MACH_MSG_TYPE_MOVE_SEND");
    assert_eq!(disp_type[1], 0, "MACH_MSG_PORT_DESCRIPTOR");

    // Verify GuestVfs directory listing & path resolution
    let mut vfs = GuestVfs::open(tmp).unwrap();
    let entries = vfs.read_dir("/bin").unwrap();
    assert!(entries.iter().any(|e| e.name == "testprog"));
    assert_eq!(
        vfs.resolve_path("/bin", "./testprog", true).unwrap(),
        "/bin/testprog"
    );

    // Verify load_guest_process standalone helper also works
    let mut vm2 = VmSpace::new();
    let clock = HostClock::new();
    let loaded2 = load_guest_process(
        &mut vm2,
        &mut vfs,
        &clock,
        "/",
        "/bin/testprog",
        &["/bin/testprog".into()],
        &[],
    )
    .unwrap();
    assert_eq!(loaded2.entry_pc, 0x1_0400_1000);
}

#[test]
fn invalid_guest_cwd_rejected_before_launch() {
    let fixture = Fixture::new();
    for cwd in ["/missing", "/bin/testprog"] {
        let err = fixture
            .spawn(cwd)
            .err()
            .expect("cwd must be an existing directory");
        assert!(err.contains(cwd), "{err}");
    }
    assert_eq!(fixture.spawn("/bin/.").unwrap().cwd, "/bin");
}

#[test]
fn mig_size_errors_and_unknown_id() {
    let fixture = Fixture::new();
    let mut proc = fixture.spawn("/").unwrap();
    let msg = proc.loaded.initial_sp - 256;
    assert!(proc.vm.write_u32(msg + 20, 3409));
    assert_eq!(proc.dispatch_mig_rpc(msg, 20, msg, 40, 3), 0x1000_0008);
    assert_eq!(proc.dispatch_mig_rpc(msg, 32, msg, 40, 3), 0x1000_0008);
    assert_eq!(proc.dispatch_mig_rpc(msg, 36, msg, 24, 3), 0x1000_4004);
    assert_eq!(proc.vm.read_u32(msg + 20), Some(3409));
    assert_eq!(proc.dispatch_mig_rpc(msg, 36, 0, 40, 3), 0x1000_4008);
    assert_eq!(proc.dispatch_mig_rpc(0, 36, msg, 40, 3), 0x1000_0002);

    assert!(proc.vm.write_u32(msg + 20, i32::MAX as u32));
    assert_eq!(proc.dispatch_mig_rpc(msg, 24, msg, 36, 3), 0);
    assert_eq!(proc.vm.read_u32(msg + 32), Some((-303i32) as u32));
}

#[test]
fn fixed_mapping_and_protection_traps_match_mig() {
    let fixture = Fixture::new();
    let mut proc = fixture.spawn("/").unwrap();
    let task = MACH_PORT_TASK_SELF as u64;
    let msg = proc.loaded.initial_sp - 256;
    let ptr = msg + 128;
    let base = 0x3_1000_0000;
    let size = 0x4000;
    assert!(proc.vm.write_u64(ptr, base));
    assert_eq!(trap(&mut proc, -10, &[task, ptr, size, 0]), 0);
    assert!(proc.vm.write_u32(base, 42));
    assert_eq!(trap(&mut proc, -10, &[task, ptr, size, 0]), 3);
    assert_eq!(trap(&mut proc, -15, &[task, ptr, size, 0, 0, 0]), 3);
    assert!(proc.vm.write_u32(msg + 20, 4800));
    assert!(proc.vm.write_u64(msg + 32, base));
    assert!(proc.vm.write_u64(msg + 40, size));
    assert!(proc.vm.write_u32(msg + 48, 0));
    assert_eq!(proc.dispatch_mig_rpc(msg, 52, msg, 44, 3), 0);
    assert_eq!(proc.vm.read_u32(msg + 32), Some(3));
    assert_eq!(proc.vm.read_u32(base), Some(42));

    // Explicit overwrite with VM_PROT_NONE replaces the page with inaccessible zeroes.
    assert_eq!(trap(&mut proc, -15, &[task, ptr, size, 0, 0x4000, 0]), 0);
    assert_eq!(proc.vm.query_region(base).unwrap().2, 0);
    assert_eq!(trap(&mut proc, -14, &[task, base, size, 0, 3]), 0);
    assert_eq!(proc.vm.read_u32(base), Some(0));
    assert_eq!(trap(&mut proc, -14, &[task, base + size, size, 0, 1]), 1);
    assert_eq!(trap(&mut proc, 74, &[base + size, size, 1]), 12);

    // Lower maximum protection via MIG, then try to restore write through both traps.
    assert!(proc.vm.write_u32(msg + 20, 4802));
    assert!(proc.vm.write_u64(msg + 32, base));
    assert!(proc.vm.write_u64(msg + 40, size));
    assert!(proc.vm.write_u32(msg + 48, 1));
    assert!(proc.vm.write_u32(msg + 52, 1));
    assert_eq!(proc.dispatch_mig_rpc(msg, 56, msg, 36, 3), 0);
    assert_eq!(proc.vm.read_u32(msg + 32), Some(0));
    assert_eq!(trap(&mut proc, -14, &[task, base, size, 0, 3]), 2);
    assert_eq!(trap(&mut proc, 74, &[base, size, 3]), 13);
}

#[test]
fn user_port_set_receives_messages_even_with_a_kernel_rpc_id() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let task = MACH_PORT_TASK_SELF as u64;
    let msg = p.loaded.initial_sp - 512;
    let count = msg + 120;
    assert_eq!(trap(&mut p, -16, &[task, 1, msg]), 0);
    let port = p.vm.read_u32(msg).unwrap() as u64;
    assert_eq!(trap(&mut p, -21, &[task, port, port, 20]), 0);
    assert_eq!(trap(&mut p, -16, &[task, 3, msg]), 0);
    let set = p.vm.read_u32(msg).unwrap() as u64;
    assert_eq!(trap(&mut p, -22, &[task, port, set]), 0);
    assert_eq!(trap(&mut p, -22, &[task, port, set]), 11);
    assert!(p.vm.write_u32(count, 10));
    assert_eq!(trap(&mut p, -40, &[task, port, 2, msg, count]), 0);
    assert_eq!(p.vm.read_u32(count), Some(10));
    assert_eq!(p.vm.read_u32(msg), Some(1));

    let bytes: Vec<_> = [19u32, 28, port as u32, 0, 0, 3418, 12345]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    assert!(p.vm.guest_write_bytes(msg, &bytes));
    assert_eq!(
        trap(
            &mut p,
            -47,
            &[msg, 1, (28 << 32) | 19, port, 3418 << 32, 0, 0, 0]
        ),
        0
    );
    let recv = msg + 128;
    assert_eq!(trap(&mut p, -32, &[msg, 0x102, 0, 64, set, 0, 0, recv]), 0);
    assert_eq!(p.vm.read_u32(recv + 12), Some(port as u32));
    assert_eq!(p.vm.read_u32(recv + 20), Some(3418));
    assert_eq!(p.vm.read_u32(recv + 24), Some(12345));
    assert_eq!(
        trap(&mut p, -31, &[msg, 0x102, 0, 64, set, 0, 0]),
        0x1000_4003
    );
}

#[test]
fn mig_semaphore_create_and_destroy_share_the_fast_trap_namespace() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let reply_port = trap(&mut p, -26, &[]) as u32;
    let words = [
        0x1513u32,
        40,
        MACH_PORT_TASK_SELF,
        reply_port,
        0,
        3418,
        0,
        1,
        0,
        0,
    ];
    let req: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let args = [msg, 3, 40, 64, reply_port as u64, 0, 0];
    assert!(p.vm.guest_write_bytes(msg, &req));
    assert_eq!(trap(&mut p, -31, &args), 0);
    assert_eq!(p.vm.read_u32(msg + 20), Some(3518));
    assert_eq!(p.vm.read_u32(msg + 24), Some(1));
    let sem = p.vm.read_u32(msg + 28).unwrap();
    assert_eq!(trap(&mut p, -38, &[sem as u64, 0, 0]), 49);
    assert_eq!(trap(&mut p, -33, &[sem as u64]), 0);
    assert_eq!(trap(&mut p, -38, &[sem as u64, 0, 0]), 0);

    let words = [
        0x8000_1513u32,
        40,
        MACH_PORT_TASK_SELF,
        reply_port,
        0,
        3419,
        1,
        sem,
        0,
        17 << 16,
    ];
    let req: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(p.vm.guest_write_bytes(msg, &req));
    assert_eq!(trap(&mut p, -31, &args), 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));
    assert_eq!(trap(&mut p, -33, &[sem as u64]), 15);
    assert!(p.vm.guest_write_bytes(msg, &req));
    assert_eq!(trap(&mut p, -31, &args), 0x1000_000a);
}

#[test]
fn thread_info_reports_sched_policy_and_validates_capacity() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let thread = wsm::runtime::MACH_PORT_THREAD_SELF;
    let reply = trap(&mut p, -26, &[]) as u32;
    for (flavor, capacity, expected) in [
        (3, 9, None),
        (3, 10, Some(&[0, 0, 0, 0, 0, 1, 1, 0, 0, 0][..])),
        (10, 4, None),
        (10, 32, Some(&[63, 31, 31, 0, 0][..])),
        (99, 32, None),
    ] {
        let request = [0x1513u32, 40, thread, reply, 0, 3612, 0, 1, flavor, capacity];
        let bytes: Vec<_> = request.into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(p.vm.guest_write_bytes(msg, &bytes));
        assert_eq!(trap(&mut p, -31, &[msg, 3, 40, 116, reply as u64, 0, 0]), 0);
        assert_eq!(p.vm.read_u32(msg + 20), Some(3712));
        if let Some(words) = expected {
            assert_eq!(p.vm.read_u32(msg + 32), Some(0));
            assert_eq!(p.vm.read_u32(msg + 36), Some(words.len() as u32));
            for (i, word) in words.iter().enumerate() {
                assert_eq!(p.vm.read_u32(msg + 40 + i as u64 * 4), Some(*word));
            }
        } else {
            assert_eq!(p.vm.read_u32(msg + 32), Some(4));
        }
    }
}

#[test]
fn thread_exception_ports_validate_rights_and_replace_only_selected_masks() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 1024;
    let thread = wsm::runtime::MACH_PORT_THREAD_SELF;
    let reply = trap(&mut p, -26, &[]) as u32;
    let handler = p.ipc.allocate(1).unwrap();
    let set = |name: u32, mask: u32| {
        [
            0x8000_1513u32, 60, thread, reply, 0, 3613, 1, name, 0, 19 << 16, 0, 1, mask,
            0x8000_0002, 1,
        ]
    };
    let send = |p: &mut wsm::runtime::DarwinProcess, words: &[u32]| {
        let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        assert!(p.vm.guest_write_bytes(msg, &bytes));
        trap(p, -31, &[msg, 3, bytes.len() as u64, 960, reply as u64, 0, 0])
    };
    assert_eq!(send(&mut p, &set(handler, 2)), 0x1000_000a);
    assert_eq!(p.ipc.insert(handler, handler, 20), 0);
    let mut bad = set(handler, 2);
    bad[6] = 0;
    assert_eq!(send(&mut p, &bad), 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some((-304i32) as u32));
    assert_eq!(send(&mut p, &set(handler, 6)), 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));
    assert_eq!(send(&mut p, &set(0, 4)), 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));
    let get = [0x1513u32, 36, thread, reply, 0, 3614, 0, 1, 6];
    assert_eq!(send(&mut p, &get), 0);
    for (off, expected) in [
        (4, 436), (20, 3714), (24, 32), (28, handler), (420, 1),
        (424, 2), (428, 0x8000_0002), (432, 1),
    ] {
        assert_eq!(p.vm.read_u32(msg + off), Some(expected));
    }
    assert_eq!(p.ipc.refs(handler, 0), Ok(2));
    for options in [1, 3] {
        let bytes: Vec<_> = get.into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(p.vm.guest_write_bytes(msg, &bytes));
        let kr = trap(&mut p, -31, &[msg, options, 36, 40, reply as u64, 0, 0]);
        assert_eq!(kr == 0, options == 1);
        assert_eq!(p.ipc.refs(handler, 0), Ok(2));
    }
    assert_eq!(send(&mut p, &set(0, 2)), 0);
    assert_eq!(send(&mut p, &get), 0);
    assert_eq!(p.vm.read_u32(msg + 420), Some(0));
}

#[test]
fn thread_extended_policy_roundtrips_and_preserves_the_default() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let thread = wsm::runtime::MACH_PORT_THREAD_SELF;
    let reply = trap(&mut p, -26, &[]) as u32;
    for (id, arg, timeshare, is_default) in [
        (3618, 0, 1, 1),
        (3617, 0, 0, 0),
        (3618, 0, 0, 0),
        (3618, 1, 1, 1),
    ] {
        let request = [0x1513u32, 44, thread, reply, 0, id, 0, 1, 1, 1, arg];
        let bytes: Vec<_> = request.into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(p.vm.guest_write_bytes(msg, &bytes));
        let args = [msg, 3, 44, 116, reply as u64, 0, 0];
        assert_eq!(trap(&mut p, -31, &args), 0);
        assert_eq!(p.vm.read_u32(msg + 20), Some(id + 100));
        assert_eq!(p.vm.read_u32(msg + 32), Some(0));
        if id == 3618 {
            assert_eq!(p.vm.read_u32(msg + 4), Some(48));
            assert_eq!(p.vm.read_u32(msg + 36), Some(1));
            assert_eq!(p.vm.read_u32(msg + 40), Some(timeshare));
            assert_eq!(p.vm.read_u32(msg + 44), Some(is_default));
        }
    }
    // THREAD_PRECEDENCE_POLICY (flavor 3, 1 word, 44-byte request)
    let set_prec = [0x1513u32, 44, thread, reply, 0, 3617, 0, 1, 3, 1, 0x3d];
    let bytes: Vec<_> = set_prec.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(p.vm.guest_write_bytes(msg, &bytes));
    assert_eq!(trap(&mut p, -31, &[msg, 3, 44, 116, reply as u64, 0, 0]), 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));

    let get_prec = [0x1513u32, 44, thread, reply, 0, 3618, 0, 1, 3, 1, 0];
    let bytes: Vec<_> = get_prec.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(p.vm.guest_write_bytes(msg, &bytes));
    assert_eq!(trap(&mut p, -31, &[msg, 3, 44, 116, reply as u64, 0, 0]), 0);
    assert_eq!(p.vm.read_u32(msg + 4), Some(48));
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));
    assert_eq!(p.vm.read_u32(msg + 36), Some(1));
    assert_eq!(p.vm.read_u32(msg + 40), Some(0x3d));
    assert_eq!(p.vm.read_u32(msg + 44), Some(0));

    // THREAD_TIME_CONSTRAINT_POLICY (flavor 2, 4 words, 56-byte request)
    let set_tc = [
        0x1513u32, 56, thread, reply, 0, 3617, 0, 1, 2, 4, 100, 20, 40, 1,
    ];
    let bytes: Vec<_> = set_tc.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(p.vm.guest_write_bytes(msg, &bytes));
    assert_eq!(trap(&mut p, -31, &[msg, 3, 56, 116, reply as u64, 0, 0]), 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));

    let get_tc = [0x1513u32, 44, thread, reply, 0, 3618, 0, 1, 2, 4, 0];
    let bytes: Vec<_> = get_tc.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(p.vm.guest_write_bytes(msg, &bytes));
    assert_eq!(trap(&mut p, -31, &[msg, 3, 44, 116, reply as u64, 0, 0]), 0);
    assert_eq!(p.vm.read_u32(msg + 4), Some(60));
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));
    assert_eq!(p.vm.read_u32(msg + 36), Some(4));
    assert_eq!(p.vm.read_u32(msg + 40), Some(100));
    assert_eq!(p.vm.read_u32(msg + 52), Some(1));
    assert_eq!(p.vm.read_u32(msg + 56), Some(0));
}

#[test]
fn mig_remap_alias_and_private_copy() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let reply = trap(&mut p, -26, &[]) as u32;
    let size = 0x4000;
    let src = p.vm.map_anon(0, size, 3, false).unwrap();
    assert!(p.vm.write_u32(src, 42));
    for copy in [1, 0] {
        let head = [
            0x8000_1513u32,
            92,
            MACH_PORT_TASK_SELF,
            reply,
            0,
            4813,
            1,
            MACH_PORT_TASK_SELF,
            0,
            19 << 16,
            0,
            1,
        ];
        let mut req: Vec<_> = head.into_iter().flat_map(u32::to_le_bytes).collect();
        req.resize(92, 0);
        assert!(p.vm.guest_write_bytes(msg, &req));
        assert!(p.vm.write_u64(msg + 56, size));
        assert!(p.vm.write_u32(msg + 72, 1));
        assert!(p.vm.write_u64(msg + 76, src));
        assert!(p.vm.write_u32(msg + 84, copy));
        assert_eq!(trap(&mut p, -31, &[msg, 3, 92, 64, reply as u64, 0, 0]), 0);
        assert_eq!(p.vm.read_u32(msg + 20), Some(4913));
        assert_eq!(p.vm.read_u32(msg + 32), Some(0));
        let dst = p.vm.read_u64(msg + 36).unwrap();
        assert_ne!(dst, src);
        assert_eq!(p.vm.read_u32(msg + 44), Some(3));
        assert_eq!(p.vm.read_u32(dst), Some(42));
        assert!(p.vm.write_u32(dst, 17));
        assert_eq!(p.vm.read_u32(src), Some(if copy != 0 { 42 } else { 17 }));
    }
}

#[test]
fn mig_host_clock_and_task_info_validate_endpoints() {
    use wsm::runtime::{MACH_PORT_CLOCK_CALENDAR, MACH_PORT_HOST_SELF};
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let reply = trap(&mut p, -26, &[]) as u32;
    let task = MACH_PORT_TASK_SELF as u64;
    let host = MACH_PORT_HOST_SELF as u64;
    assert_eq!(trap(&mut p, -18, &[task, host]), 0);
    assert_eq!(trap(&mut p, -29, &[]) as u64, host);
    let call = |p: &mut wsm::runtime::DarwinProcess, port, id, size, arg, count| {
        let words = [0x1513u32, size, port, reply, 0, id, 0, 1, arg, count];
        let req: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
        assert!(p.vm.guest_write_bytes(msg, &req));
        assert_eq!(
            trap(p, -31, &[msg, 3, size as u64, 128, reply as u64, 0, 0]),
            0
        );
        assert_eq!(p.vm.read_u32(msg + 20), Some(id + 100));
    };
    call(&mut p, MACH_PORT_HOST_SELF, 200, 40, 5, 8);
    assert_eq!(p.vm.read_u32(msg + 36), Some(8));
    assert_eq!(p.vm.read_u32(msg + 52), Some(31));
    call(&mut p, MACH_PORT_TASK_SELF, 200, 40, 5, 8);
    assert_eq!(p.vm.read_u32(msg + 32), Some((-303i32) as u32));
    call(&mut p, MACH_PORT_TASK_SELF, 3405, 40, 15, 8);
    assert_eq!(p.vm.read_u32(msg + 60), Some(p.ipc.pid()));
    // The shared-cache dyld registers a new image list after bootstrap.
    let pid = p.ipc.pid() as u64;
    let info = msg - 512;
    assert!(p.vm.write_u32(info, 17));
    assert_eq!(trap(&mut p, 336, &[15, pid, 0, 0, info, 0x170]), 0);
    assert_eq!(trap(&mut p, 336, &[15, pid, 0, 0, 0, 0x170]), 14);
    assert_eq!(trap(&mut p, 336, &[15, pid + 1, 0, 0, info, 4]), 1);
    call(&mut p, MACH_PORT_TASK_SELF, 3405, 40, 17, 5);
    assert_eq!(p.vm.read_u32(msg + 36), Some(5));
    assert_eq!(p.vm.read_u64(msg + 40), Some(info));
    assert_eq!(p.vm.read_u64(msg + 48), Some(0x170));
    assert_eq!(p.vm.read_u32(info), Some(17));
    call(&mut p, MACH_PORT_HOST_SELF, 206, 36, 1, 0);
    assert_eq!(p.vm.read_u32(msg + 28), Some(MACH_PORT_CLOCK_CALENDAR));
    call(&mut p, MACH_PORT_CLOCK_CALENDAR, 1000, 24, 0, 0);
    assert!(p.vm.read_u32(msg + 36).unwrap() > 1_600_000_000);
    assert!(p.vm.read_u32(msg + 40).unwrap() < 1_000_000_000);
}
