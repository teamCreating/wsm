//! Mach shared entries back XPC's zero-copy print reply buffer.
#![cfg(all(windows, target_arch = "x86_64"))]

#[path = "common/memory_entry.rs"]
mod memory_entry;
mod support;

use memory_entry::{make_entry, map_entry, map_into, map_with_copy, request};

use support::{Fixture, trap};
use wsm::ipc::Client;
use wsm::runtime::{DarwinProcess, MACH_PORT_TASK_SELF};
use wsm::session::Session;
use wsm::vm::{GUEST_PAGE_SIZE as PAGE, PROT_READ, PROT_WRITE};

#[test]
fn xpc_connection_checks_service_and_delivers_no_senders_once() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let service = p.ipc.allocate(1).unwrap();
    let other = p.ipc.allocate(1).unwrap();
    assert_eq!(p.ipc.insert(service, service, 20), 0);
    assert!(p.vm.write_u32(msg, 0x810));
    assert!(p.vm.write_u32(msg + 4, 0));
    assert!(p.vm.write_u32(msg + 8, service));
    assert_eq!(trap(&mut p, -24, &[0x103, msg, 0, msg + 16]), 0);
    let connection = p.vm.read_u32(msg + 16).unwrap();
    for (target, expected) in [(service, 0), (other, 20)] {
        let data: Vec<_> = [
            0x1513u32,
            40,
            MACH_PORT_TASK_SELF,
            0x9003,
            0,
            3240,
            0,
            1,
            connection,
            target,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        assert!(p.vm.guest_write_bytes(msg, &data));
        assert_eq!(trap(&mut p, -31, &[msg, 3, 40, 64, 0x9003, 0, 0]), 0);
        assert_eq!(p.vm.read_u32(msg + 32), Some(expected));
    }
    let args = [0x103, connection as u64, 70, 1, other as u64, 21, msg];
    assert_eq!(trap(&mut p, -77, &args), 0);
    assert_eq!(p.ipc.ready_port(other), Ok(0));
    assert_eq!(p.ipc.deallocate(connection), 0);
    assert_eq!(
        p.ipc.mach_msg(&mut p.vm, 0, 0, msg, 128, other, 0x102, 0),
        0
    );
    assert_eq!(p.vm.read_u32(msg + 20), Some(70));
    assert_eq!(p.vm.read_u32(msg + 32), Some(1));
    assert_eq!(p.ipc.ready_port(other), Ok(0));
}

const RW: u32 = PROT_READ | PROT_WRITE;
const NAMED_PURGEABLE_RW: u32 = 0x60003;

// The Metal bundle checks an application's mappings before accepting
// newBufferWithBytesNoCopy. Exercise the same packed Mach requests.
fn region(p: &mut DarwinProcess, id: u32, address: u64, flavor: u32, count: u32) -> u64 {
    let msg = p.loaded.initial_sp - 512;
    let words = [
        0x1513,
        48,
        MACH_PORT_TASK_SELF,
        0x9003,
        0,
        id,
        0,
        1,
        address as u32,
        (address >> 32) as u32,
        flavor,
        count,
    ];
    let bytes: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(p.vm.guest_write_bytes(msg, &bytes));
    assert_eq!(trap(p, -31, &[msg, 3, 48, 256, 0x9003, 0, 0]), 0);
    assert_eq!(p.vm.read_u32(msg + 20), Some(id + 100));
    msg
}

#[test]
fn mach_vm_read_discards_undelivered_ool_pages() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let request = [
        0x1513,
        48,
        MACH_PORT_TASK_SELF,
        0x9003,
        0,
        4804,
        0,
        1,
        msg as u32,
        (msg >> 32) as u32,
        48,
        0,
    ];
    let bytes: Vec<_> = request.into_iter().flat_map(u32::to_le_bytes).collect();
    assert!(p.vm.guest_write_bytes(msg, &bytes));
    let regions = |p: &DarwinProcess| {
        let mut next = 0;
        let mut mapped = Vec::new();
        while let Some(region) = p.vm.region_at_or_after(next) {
            next = region.base + region.len;
            mapped.push(region);
        }
        mapped
    };
    let initial = regions(&p);
    for (addr, size, options, expected) in [
        (msg, 0, 1, 0),
        (msg, 48, 3, 0x1000_4004),
        (0, 256, 3, 0x1000_4008),
    ] {
        assert_eq!(p.dispatch_mig_rpc(msg, 48, addr, size, options), expected);
        assert_eq!(regions(&p), initial);
    }
}

#[test]
fn mach_vm_read_returns_an_independent_out_of_line_copy() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = p.vm.map_anon(0, PAGE * 2, RW, false).unwrap();
    let src = base + PAGE - 3;
    assert!(p.vm.guest_write_bytes(src, b"services"));
    let msg = region(&mut p, 4804, src, 8, 0);
    assert_eq!(p.vm.read_u32(msg + 4), Some(56));
    assert_eq!(p.vm.read_u32(msg + 24), Some(1));
    assert_eq!(p.vm.read_u32(msg + 36), Some(0x0100_0101));
    assert_eq!(p.vm.read_u32(msg + 40), Some(8));
    assert_eq!(p.vm.read_u32(msg + 52), Some(8));
    let copy = p.vm.read_u64(msg + 28).unwrap();
    assert!(p.vm.guest_write_bytes(src, b"changed!"));
    let mut bytes = [0; 8];
    assert!(p.vm.guest_read_bytes(copy, &mut bytes));
    assert_eq!(&bytes, b"services");
    p.vm.unmap(copy, 8);
    assert!(p.vm.guest_read_bytes(src, &mut bytes));
    assert_eq!(&bytes, b"changed!");
    p.vm.protect(base + PAGE, PAGE, 0).unwrap();
    let msg = region(&mut p, 4804, src, 8, 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some(2));
    p.vm.unmap(base + PAGE, PAGE);
    let msg = region(&mut p, 4804, src, 8, 0);
    assert_eq!(p.vm.read_u32(msg + 32), Some(1));
    let msg = region(&mut p, 4804, src, 0, 1);
    assert_eq!(p.vm.read_u32(msg + 32), Some(4));
}

#[test]
fn metal_buffer_queries_observe_permissions_holes_and_object_offsets() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let addr = p.vm.map_anon(0, PAGE * 3, RW, false).unwrap();
    p.vm.protect(addr + PAGE, PAGE, PROT_READ).unwrap();
    let msg = region(&mut p, 4816, addr + 16, 9, 9);
    assert_eq!(p.vm.read_u32(msg + 4), Some(104));
    assert_eq!(p.vm.read_u32(msg + 24), Some(1));
    assert_eq!(p.vm.read_u32(msg + 28), Some(0));
    assert_eq!(p.vm.read_u32(msg + 36), Some(17 << 16));
    assert_eq!(p.vm.read_u64(msg + 48), Some(addr));
    assert_eq!(p.vm.read_u64(msg + 56), Some(PAGE));
    assert_eq!(p.vm.read_u32(msg + 64), Some(9));
    assert_eq!(p.vm.read_u32(msg + 68), Some(RW));
    let msg = region(&mut p, 4815, addr, 0, 19);
    assert_eq!(p.vm.read_u32(msg + 4), Some(136));
    assert_eq!(p.vm.read_u32(msg + 32), Some(0));
    assert_eq!(p.vm.read_u64(msg + 36), Some(addr));
    assert_eq!(p.vm.read_u64(msg + 44), Some(PAGE));
    assert_eq!(p.vm.read_u32(msg + 52), Some(0));
    assert_eq!(p.vm.read_u32(msg + 56), Some(19));
    assert_eq!(p.vm.read_u32(msg + 60), Some(RW));
    assert_eq!(p.vm.read_u32(msg + 108), Some(0));
    let object = p.vm.read_u64(msg + 128).unwrap();
    assert_ne!(object, 0);
    let msg = region(&mut p, 4815, addr + PAGE, 3, 19);
    assert_eq!(p.vm.read_u32(msg + 60), Some(PROT_READ));
    assert_eq!(p.vm.read_u64(msg + 72), Some(PAGE));
    assert_eq!(p.vm.read_u64(msg + 128), Some(object));
    p.vm.unmap(addr + PAGE, PAGE);
    let msg = region(&mut p, 4816, addr + PAGE + 1, 9, 9);
    assert_eq!(p.vm.read_u64(msg + 48), Some(addr + 2 * PAGE));
    assert_eq!(p.vm.read_u64(msg + 88), Some(2 * PAGE));
    for (id, address, flavor, count, error) in [
        (4816, addr, 9, 8, 4),
        (4816, addr, u32::MAX, 9, 4),
        (4816, u64::MAX, 9, 9, 1),
        (4815, u64::MAX, 0, 19, 1),
    ] {
        let msg = region(&mut p, id, address, flavor, count);
        assert_eq!(p.vm.read_u32(msg + 4), Some(36));
        assert_eq!(p.vm.read_u32(msg + 32), Some(error));
    }
}

#[test]
fn remote_map_requires_task_control_and_shares_live_entry_pages() {
    let fixture = Fixture::new();
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let mut client = fixture.spawn("/").unwrap();
    client.ipc = Client::connect(session.connect().unwrap()).unwrap();
    let inbox = client.ipc.allocate(1).unwrap();
    assert_eq!(client.ipc.publish("map-client", inbox), 0);
    let source = client.vm.map_anon(0, PAGE * 2, RW, false).unwrap();
    assert!(client.vm.write_u32(source, 11));
    assert!(client.vm.write_u32(source + PAGE, 22));
    let (entry, _) = make_entry(&mut client, source, PAGE * 2, RW).unwrap();
    let (read_only, _) = make_entry(&mut client, source, PAGE * 2, PROT_READ).unwrap();
    let connection = session.connect().unwrap();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let mut target = fixture.spawn("/").unwrap();
            target.ipc = Client::connect(connection).unwrap();
            let dest = target.ipc.lookup("map-client").unwrap();
            let reply = target.ipc.allocate(1).unwrap();
            let msg = target.loaded.initial_sp - 512;
            // COPY_SEND the target's own task control right. While waiting
            // for our send-once reply the worker services the remote map.
            let words = [
                0x8000_1513,
                44,
                dest,
                reply,
                0,
                71,
                1,
                MACH_PORT_TASK_SELF,
                0,
                19 << 16,
                target.ipc.pid(),
            ];
            let data: Vec<_> = words.into_iter().flat_map(u32::to_le_bytes).collect();
            assert!(target.vm.guest_write_bytes(msg, &data));
            assert_eq!(
                trap(
                    &mut target,
                    -31,
                    &[msg, 0x113, 44, 128, reply.into(), 15000, 0]
                ),
                0
            );
            assert_eq!(target.vm.read_u32(msg + 20), Some(72));
            let dst = target.vm.read_u64(msg + 24).unwrap();
            assert_eq!(target.vm.query_region(dst), Some((dst, PAGE, RW, RW)));
            assert_eq!(target.vm.read_u32(dst), Some(22));
            assert_eq!(target.vm.read_u32(dst + PAGE - 4), Some(33));
            assert!(target.vm.write_u32(dst, 44));
        });

        let msg = client.loaded.initial_sp - 512;
        assert_eq!(
            trap(
                &mut client,
                -31,
                &[msg, 0x102, 0, 128, inbox.into(), 10000, 0]
            ),
            0
        );
        assert_eq!(client.vm.read_u32(msg + 20), Some(71));
        let reply = client.vm.read_u32(msg + 8).unwrap();
        let control = client.vm.read_u32(msg + 28).unwrap();
        let pid = client.vm.read_u32(msg + 40).unwrap();
        assert_ne!(control, MACH_PORT_TASK_SELF);
        assert_eq!(trap(&mut client, -46, &[control.into(), msg]), 0);
        assert_eq!(client.vm.read_u32(msg), Some(pid));
        assert_eq!(trap(&mut client, -44, &[0x103, pid.into(), msg]), 0);
        let name = client.vm.read_u32(msg).unwrap();
        assert_ne!(name, control);
        // Neither a task name nor a receive-only port grants map authority.
        assert_eq!(map_into(&mut client, name, entry, PAGE, PAGE, RW), Err(17));
        assert_eq!(
            map_into(&mut client, control, inbox, PAGE, PAGE, RW),
            Err(17)
        );
        assert_eq!(
            map_into(&mut client, control, read_only, PAGE, PAGE, RW),
            Err(2)
        );
        assert_eq!(map_into(&mut client, control, entry, PAGE, 1, RW), Err(4));
        assert_eq!(client.ipc.refs(entry, 0), Ok(1));

        let dst = map_into(&mut client, control, entry, PAGE, PAGE, RW).unwrap();
        // The remote view outlives both memory-entry rights. Change a
        // word after mapping so a one-time copy could not satisfy the test.
        assert_eq!(client.ipc.deallocate(read_only), 0);
        assert_eq!(client.ipc.deallocate(entry), 0);
        assert!(client.vm.write_u32(source + 2 * PAGE - 4, 33));
        for (i, w) in [18, 32, reply, 0, 0, 72].into_iter().enumerate() {
            assert!(client.vm.write_u32(msg + i as u64 * 4, w));
        }
        assert!(client.vm.write_u64(msg + 24, dst));
        assert_eq!(trap(&mut client, -31, &[msg, 0x11, 32, 0, 0, 1000, 0]), 0);
        worker.join().unwrap();
        assert_eq!(client.vm.read_u32(source), Some(11));
        assert_eq!(client.vm.read_u32(source + PAGE), Some(44));
    });
}

#[test]
fn subpage_read_only_entry_shares_live_bytes_without_granting_writes() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let src = p.vm.map_anon(0, PAGE, RW, false).unwrap();
    assert!(p.vm.write_u32(src, 42));
    let (name, span) = make_entry(&mut p, src, 64, PROT_READ).unwrap();
    assert_eq!(span, PAGE);
    assert_eq!(map_entry(&mut p, name, 64, 0, RW), Err(2));
    let dst = map_entry(&mut p, name, 64, 0, PROT_READ).unwrap();
    assert_eq!(
        p.vm.query_region(dst),
        Some((dst, PAGE, PROT_READ, PROT_READ))
    );
    assert_eq!(p.vm.read_u32(dst), Some(42));
    assert!(!p.vm.write_u32(dst, 73));
    assert!(p.vm.protect(dst, PAGE, RW).is_err());
    assert!(p.vm.write_u32(src + PAGE - 4, 17));
    assert_eq!(p.vm.read_u32(dst + PAGE - 4), Some(17));
    assert_eq!(p.ipc.deallocate(name), 0);
}

#[test]
fn private_entry_maps_only_the_requested_range_and_isolates_writers() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let src = p.vm.map_anon(0, 2 * PAGE, RW, false).unwrap();
    assert!(p.vm.write_u32(src, 10));
    assert!(p.vm.write_u32(src + PAGE, 11));
    let (name, _) = make_entry(&mut p, src, PAGE * 2, 0x200043).unwrap();
    let private = |p: &mut DarwinProcess, offset| {
        map_with_copy(p, MACH_PORT_TASK_SELF, name, PAGE, offset, RW, true)
    };
    assert_eq!(private(&mut p, 1), Err(4));
    assert_eq!(private(&mut p, PAGE * 2), Err(4));
    let a = private(&mut p, PAGE).unwrap();
    assert_eq!(p.vm.read_u32(a), Some(11));
    assert!(p.vm.write_u32(a, 12));
    let b = private(&mut p, PAGE).unwrap();
    assert_eq!(p.vm.read_u32(b), Some(11));
    assert!(p.vm.write_u32(b, 13));
    let shared = map_entry(&mut p, name, PAGE, PAGE, RW).unwrap();
    assert_eq!(p.vm.read_u32(shared), Some(11));
    assert_eq!(p.ipc.deallocate(name), 0);
    assert_eq!(p.vm.read_u32(a), Some(12));
    assert_eq!(p.vm.read_u32(b), Some(13));
}

#[test]
fn masked_copy_is_detached_and_never_grants_extra_permissions() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let src = p.vm.map_anon(0, PAGE * 2, RW, false).unwrap();
    assert!(p.vm.write_u32(src, 41));
    let (copy, _) = make_entry(&mut p, src, PAGE, 0x200043).unwrap();
    let dst = map_entry(&mut p, copy, PAGE, 0, RW).unwrap();
    assert!(p.vm.write_u32(src, 42));
    assert_eq!(p.vm.read_u32(dst), Some(41));
    assert!(p.vm.write_u32(dst, 43));
    assert_eq!(p.vm.read_u32(src), Some(42));
    assert_eq!(p.ipc.deallocate(copy), 0);
    p.vm.protect(src + PAGE, PAGE, PROT_READ).unwrap();
    assert_eq!(make_entry(&mut p, src, PAGE * 2, 0x200003), Err(2));
    let (restricted, _) = make_entry(&mut p, src, PAGE * 2, 0x200043).unwrap();
    assert_eq!(map_entry(&mut p, restricted, PAGE, 0, RW), Err(2));
    assert!(map_entry(&mut p, restricted, PAGE * 2, 0, PROT_READ).is_ok());
    assert_eq!(p.ipc.deallocate(restricted), 0);
    p.vm.unmap(src + PAGE, PAGE);
    assert_eq!(make_entry(&mut p, src, PAGE * 2, 0x200043), Err(1));
}

#[test]
fn immutable_copy_entry_is_independent_of_live_shared_mappings() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let (source, _) = make_entry(&mut p, 0, PAGE, NAMED_PURGEABLE_RW).unwrap();
    let src = map_entry(&mut p, source, PAGE, 0, RW).unwrap();
    assert!(p.vm.write_u32(src, 11));
    let (copy, _) = make_entry(&mut p, src, PAGE, 0x200001).unwrap();
    assert!(p.vm.write_u32(src, 22));
    let dst = map_entry(&mut p, copy, PAGE, 0, PROT_READ).unwrap();
    assert_eq!(p.vm.read_u32(dst), Some(11));
    assert_eq!(map_entry(&mut p, copy, PAGE, 0, RW), Err(2));
    assert_eq!(make_entry(&mut p, src, PAGE, 0x600001), Err(4));
    assert_eq!(p.ipc.deallocate(copy), 0);
    assert_eq!(p.ipc.deallocate(source), 0);
}

#[test]
fn named_purgeable_entry_rounds_up_and_shares_zero_filled_storage() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let (name, span) = make_entry(&mut p, 0, PAGE + 1, NAMED_PURGEABLE_RW).unwrap();
    assert_eq!(span, PAGE * 2);
    let a = map_entry(&mut p, name, PAGE + 1, 0, RW).unwrap();
    let b = map_entry(&mut p, name, 1, PAGE, RW).unwrap();
    assert_ne!(a + PAGE, b);
    assert_eq!(p.vm.read_u64(b), Some(0));
    assert!(p.vm.write_u64(a + PAGE, 0x123456789));
    assert_eq!(p.vm.read_u64(b), Some(0x123456789));
    assert!(p.vm.write_u32(b + PAGE - 4, 73));
    assert_eq!(p.vm.read_u32(a + 2 * PAGE - 4), Some(73));
    assert_eq!(p.ipc.deallocate(name), 0);
}

#[test]
fn core_animation_shared_buffer_retains_data_address_across_pages() {
    const SHARE_DATA: u32 = 0x400000 | 0x100000;
    const ANYWHERE_RETURN_DATA: u32 = 1 | 0x100000;
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let base = p.vm.map_anon(0, 3 * PAGE, RW, false).unwrap();
    let start = base + PAGE - 16;
    for size in [0, u64::MAX] {
        assert_eq!(make_entry(&mut p, start, size, SHARE_DATA | RW), Err(4));
    }
    let (name, span) = make_entry(&mut p, start, PAGE + 32, SHARE_DATA | RW).unwrap();
    assert_eq!(span, 2 * PAGE + 16);
    let map = |p: &mut DarwinProcess, name, len, prot| {
        memory_entry::map_with_flags(
            p,
            MACH_PORT_TASK_SELF,
            name,
            len,
            0,
            prot,
            false,
            ANYWHERE_RETURN_DATA,
        )
    };
    assert_eq!(map(&mut p, name, span + 1, RW), Err(4));
    assert_eq!(map(&mut p, name, u64::MAX, RW), Err(4));
    let dst = map(&mut p, name, PAGE + 32, RW).unwrap();
    assert_eq!(dst % PAGE, PAGE - 16);
    assert!(p.vm.write_u32(start, 0xaabbccdd));
    assert_eq!(p.vm.read_u32(dst), Some(0xaabbccdd));
    assert!(p.vm.write_u32(dst + PAGE + 28, 101));
    assert_eq!(p.vm.read_u32(start + PAGE + 28), Some(101));
    let page = map_entry(&mut p, name, PAGE, 0, RW).unwrap();
    assert_eq!(page % PAGE, 0);
    assert_eq!(p.vm.read_u32(page + PAGE - 16), Some(0xaabbccdd));
    let (read, _) = make_entry(&mut p, start, PAGE + 32, SHARE_DATA | PROT_READ).unwrap();
    assert_eq!(map(&mut p, read, span, RW), Err(2));
    assert!(map(&mut p, read, span, PROT_READ).is_ok());
}

#[test]
fn memory_entry_rejects_overflow_invalid_source_and_flags() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let initial = p.ipc.stats().unwrap().mappings;
    let src = p.vm.map_anon(0, PAGE, RW, false).unwrap();
    for (addr, size, flags) in [
        (0, 0, NAMED_PURGEABLE_RW),
        (0, u64::MAX, NAMED_PURGEABLE_RW),
        (src, u64::MAX, PROT_READ),
        (src + 1, 64, PROT_READ),
        (src, 64, NAMED_PURGEABLE_RW),
        (src, 64, 0),
        (src, 64, 7),
        (0, 1, NAMED_PURGEABLE_RW | 0x400000),
    ] {
        assert_eq!(make_entry(&mut p, addr, size, flags), Err(4));
    }
    assert_eq!(p.ipc.stats().unwrap().mappings, initial);
    let (name, span) = make_entry(&mut p, 0, 1, NAMED_PURGEABLE_RW).unwrap();
    assert_eq!(span, PAGE);
    for (size, offset) in [
        (0, 0),
        (u64::MAX, 0),
        (1, u64::MAX),
        (PAGE + 1, 0),
        (1, PAGE),
    ] {
        assert_eq!(map_entry(&mut p, name, size, offset, RW), Err(4));
    }
    assert_eq!(p.ipc.deallocate(name), 0);
    assert_eq!(p.ipc.stats().unwrap().mappings, initial);
}

#[test]
fn memory_entry_respects_bounds_and_survives_last_send_right() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let msg = p.loaded.initial_sp - 512;
    let page = 0x4000;
    let src = p.vm.map_anon(0, 2 * page, 3, false).unwrap();
    assert!(p.vm.write_u32(src + page, 42));
    let initial = p.ipc.stats().unwrap().mappings;
    request(&mut p, msg, 4817, 68, 0);
    assert!(p.vm.write_u64(msg + 48, 2 * page));
    assert!(p.vm.write_u64(msg + 56, src));
    assert!(p.vm.write_u32(msg + 64, 0x400043));
    assert_eq!(trap(&mut p, -31, &[msg, 3, 68, 64, 0x9003, 0, 0]), 0);
    assert_eq!(p.vm.read_u32(msg + 4), Some(56));
    assert_eq!(p.vm.read_u32(msg + 20), Some(4917));
    assert_eq!(p.vm.read_u32(msg + 24), Some(1));
    assert_eq!(p.vm.read_u64(msg + 48), Some(2 * page));
    let name = p.vm.read_u32(msg + 28).unwrap();
    assert_eq!(p.ipc.stats().unwrap().mappings, initial + 1);

    for (offset, max, expected) in [(2 * page, 3, 4), (page, 7, 2), (page, 3, 0)] {
        request(&mut p, msg, 4811, 100, name);
        assert!(p.vm.write_u64(msg + 56, page));
        assert!(p.vm.write_u32(msg + 72, 1));
        assert!(p.vm.write_u64(msg + 76, offset));
        assert!(p.vm.write_u32(msg + 88, 3));
        assert!(p.vm.write_u32(msg + 92, max));
        assert_eq!(trap(&mut p, -31, &[msg, 3, 100, 64, 0x9003, 0, 0]), 0);
        assert_eq!(p.vm.read_u32(msg + 32), Some(expected));
    }
    let dst = p.vm.read_u64(msg + 36).unwrap();
    assert_eq!(p.ipc.deallocate(name), 0);
    assert_eq!(p.ipc.stats().unwrap().mappings, initial);
    assert_eq!(p.vm.read_u32(dst), Some(42));
    assert!(p.vm.write_u32(dst, 73));
    assert_eq!(p.vm.read_u32(src + page), Some(73));
}

#[test]
fn core_animation_immutable_read_only_entries_preserve_data_offset_and_reject_writes() {
    use std::io::Write;
    use wsm::vm::MappedFile;

    const SHARE_DATA: u32 = 0x400000 | 0x100000;
    const ANYWHERE_RETURN_DATA: u32 = 1 | 0x100000;

    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();

    // 1. Subrange of a read-only FileView with non-zero data_offset (CA::Render::Shmem::port()).
    let mut file = tempfile::NamedTempFile::new().unwrap();
    let mut payload = vec![0u8; (3 * PAGE) as usize];
    let file_off = (PAGE + 64) as usize;
    payload[file_off..file_off + 4].copy_from_slice(&0x11223344u32.to_le_bytes());
    payload[file_off + PAGE as usize..file_off + PAGE as usize + 4]
        .copy_from_slice(&0x55667788u32.to_le_bytes());
    file.write_all(&payload).unwrap();
    file.flush().unwrap();
    let mapped = MappedFile::open_readonly(file.path()).unwrap();
    let file_base = p.vm.find_free_range(3 * PAGE, 0, false).unwrap();
    p.vm.map_file_fixed(file_base, 3 * PAGE, mapped, 0, PROT_READ, PROT_READ, false)
        .unwrap();

    let start = file_base + PAGE + 64;
    // Write request on immutable read-only file mapping must fail with KERN_PROTECTION_FAILURE (2).
    assert_eq!(
        make_entry(&mut p, start, PAGE + 128, SHARE_DATA | RW),
        Err(2)
    );
    // Read-only share request (0x0050_0001) succeeds and preserves data_offset.
    let (entry, span) = make_entry(&mut p, start, PAGE + 128, SHARE_DATA | PROT_READ).unwrap();
    assert_eq!(span, 2 * PAGE - 64);
    assert_eq!(
        memory_entry::map_with_flags(
            &mut p,
            MACH_PORT_TASK_SELF,
            entry,
            PAGE + 128,
            0,
            RW,
            false,
            ANYWHERE_RETURN_DATA,
        ),
        Err(2)
    );
    let dst = memory_entry::map_with_flags(
        &mut p,
        MACH_PORT_TASK_SELF,
        entry,
        PAGE + 128,
        0,
        PROT_READ,
        false,
        ANYWHERE_RETURN_DATA,
    )
    .unwrap();
    assert_eq!(dst % PAGE, 64);
    assert_eq!(p.vm.read_u32(dst), Some(0x11223344));
    assert_eq!(p.vm.read_u32(dst + PAGE), Some(0x55667788));
    assert_eq!(p.ipc.deallocate(entry), 0);

    // 2. Immutable read-only anonymous mapping (prot=R, max_prot=R).
    let ro_anon = p
        .vm
        .map_anon_aligned(0, PAGE, 0, PROT_READ, PROT_READ, false)
        .unwrap();
    assert!(p.vm.write_bytes_force(ro_anon + 16, &0xdeadbeefu32.to_le_bytes()));
    assert_eq!(make_entry(&mut p, ro_anon, PAGE, SHARE_DATA | RW), Err(2));
    let (ro_entry, ro_span) =
        make_entry(&mut p, ro_anon, PAGE, SHARE_DATA | PROT_READ).unwrap();
    assert_eq!(ro_span, PAGE);
    let ro_dst = map_entry(&mut p, ro_entry, PAGE, 0, PROT_READ).unwrap();
    assert_eq!(p.vm.read_u32(ro_dst + 16), Some(0xdeadbeef));
    assert_eq!(map_entry(&mut p, ro_entry, PAGE, 0, RW), Err(2));
    assert_eq!(p.ipc.deallocate(ro_entry), 0);

    // 3. Read-only mapping with writable max_prot (prot=R, max_prot=RW):
    //    write request must fail with KERN_PROTECTION_FAILURE (2).
    let rw_then_ro = p.vm.map_anon(0, PAGE, RW, false).unwrap();
    p.vm.protect(rw_then_ro, PAGE, PROT_READ).unwrap();
    assert_eq!(
        make_entry(&mut p, rw_then_ro, PAGE, SHARE_DATA | RW),
        Err(2)
    );
}
