//! Exercise IOKit MIG via a separate guest worker, including LP64 descriptors.
#![cfg(all(windows, target_arch = "x86_64"))]
mod support;
use std::process::Command;
use support::{Fixture, trap};
use wsm::{runtime::DarwinProcess, session::Session};

const BUF: u64 = 0x2_0000_0000;

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().copied().flat_map(u32::to_le_bytes).collect()
}
fn rpc(p: &mut DarwinProcess, port: u32, id: u32, body: &[u8]) {
    assert_eq!(rpc_status(p, port, id, body), 0, "rpc {id}");
}

fn rpc_status(p: &mut DarwinProcess, port: u32, id: u32, body: &[u8]) -> u32 {
    let size = 24 + body.len() as u32;
    let bits = if matches!(id, 2862 | 2863 | 2867 | 2869) {
        0x80001513
    } else {
        0x1513
    };
    let request = [words(&[bits, size, port, 0, 0, id]), body.to_vec()].concat();
    assert!(p.vm.guest_write_bytes(BUF, &request));
    assert_eq!(trap(p, -31, &[BUF, 3, size as u64, 8192, 0, 0]), 0);
    assert_eq!(p.vm.read_u32(BUF + 20), Some(id + 100));
    if p.vm.read_u32(BUF).unwrap() >> 31 == 0 {
        p.vm.read_u32(BUF + 32).unwrap()
    } else {
        0
    }
}
fn port(p: &DarwinProcess) -> u32 {
    assert_eq!(p.vm.read_u32(BUF + 24), Some(1));
    let value = p.vm.read_u32(BUF + 28).unwrap();
    assert_ne!(value, 0);
    value
}
fn connect(p: &mut DarwinProcess, main: u32, class: &str, kind: u32) -> u32 {
    let xml = format!("<dict><key>IOProviderClass</key><string>{class}</string></dict>");
    let mut data = words(&[0, 1, 0, xml.len() as u32 + 1]);
    data.extend(xml.as_bytes());
    data.resize((data.len() + 1).next_multiple_of(4), 0);
    rpc(p, main, 2873, &data);
    let service = port(p);
    rpc(
        p,
        service,
        2862,
        &words(&[2, 0x103, 0, 19 << 16, 0, 0, 1 << 24, 0, 0, 1, kind, 0, 1, 0]),
    );
    let client = port(p);
    assert_eq!(p.vm.read_u32(BUF + 48), Some(0));
    client
}
fn method(
    p: &mut DarwinProcess,
    client: u32,
    selector: u32,
    input: &[u64],
    bytes: &[u8],
    cap: u32,
    n: u32,
) {
    let data = method_body(selector, input, bytes, cap, n);
    rpc(p, client, 2865, &data);
    assert_eq!(p.vm.read_u32(BUF + 36), Some(cap));
    assert_eq!(p.vm.read_u32(BUF + 40 + cap as u64), Some(n));
}

fn method_body(selector: u32, input: &[u64], bytes: &[u8], cap: u32, n: u32) -> Vec<u8> {
    let mut data = words(&[0, 1, selector, input.len() as u32]);
    data.extend(input.iter().copied().flat_map(u64::to_le_bytes));
    data.extend((bytes.len() as u32).to_le_bytes());
    data.extend(bytes);
    data.resize(data.len().next_multiple_of(4), 0);
    data.extend(words(&[0, 0, 0, 0, cap, n, 0, 0, 0, 0]));
    data
}

fn assert_swap_yields(p: &mut DarwinProcess, fb: u32, body: &[u8]) {
    let len = 24 + body.len() as u32;
    let request = [words(&[0x1513, len, fb, 0, 0, 2865]), body.to_vec()].concat();
    assert!(p.vm.guest_write_bytes(BUF, &request));
    let pc = p.ctx.pc;
    assert_eq!(p.dispatch_mig_rpc(BUF, len, BUF, 8192, 3), 0);
    assert_eq!(p.ctx.pc, pc - 4);
    assert_eq!(p.vm.read_u32(BUF + 20), Some(2865));
    assert!(p.ipc.last_presentation().unwrap().is_none());
}

fn exercise(graphics: bool, test: &str) {
    if std::env::var_os("WSM_IOKIT_WORKER").is_none() {
        let s = Session::start_phase5(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", test, "--include-ignored", "--nocapture"])
            .env("WSM_IOKIT_WORKER", "1");
        assert!(s.configure(&mut cmd).status().unwrap().success());
        return;
    }
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    if test == "guest_io_clients" {
        // Both workers get their commpage boot epoch from sessiond, including
        // the peer that starts after the first process has already run.
        let before = p.clock.now_ticks_24mhz();
        let peer = f.spawn("/").unwrap();
        let peer_tick = peer.clock.now_ticks_24mhz();
        assert!((before..=p.clock.now_ticks_24mhz()).contains(&peer_tick));
        assert_eq!(
            peer.vm.read_u64(wsm::commpage::COMMPAGE_RW_BASE + 0xa0),
            Some(p.clock.boot_time_usec())
        );
    }
    p.vm.map_anon_fixed(BUF, 0x4000, 3, 3).unwrap();
    rpc(&mut p, 0x303, 205, &[]);
    let main = port(&p);
    if test == "guest_display_device_tree" {
        display_device_tree(&mut p, main);
        return;
    }
    if test == "data_volume_disk_user" {
        let client = connect(&mut p, main, "AppleAPFSContainer", 0);
        method(&mut p, client, 0x37, &[], &words(&[0]), 8, 0);
        assert_eq!(p.vm.read_u64(BUF + 40), Some(1));
        let list = |p: &mut DarwinProcess| {
            method(p, client, 0x0e, &[], &words(&[0, 1]), 24, 0);
            assert_eq!(p.vm.read_u64(BUF + 40), Some(1));
            let mut uuid = [0; 16];
            assert!(p.vm.guest_read_bytes(BUF + 48, &mut uuid));
            uuid
        };
        let uuid = list(&mut p);
        assert_ne!(uuid, [0; 16]);
        assert_eq!(list(&mut p), uuid);
        // Invalid slot, wrong count, short buffer and a per-user lookup.
        for (selector, input, cap) in [
            (0x37, words(&[1]), 8),
            (0x0e, words(&[1, 1]), 24),
            (0x0e, words(&[0, 0]), 24),
            (0x0e, words(&[0, 1]), 8),
            (0x0d, vec![0; 24], 520),
        ] {
            let body = method_body(selector, &[], &input, cap, 0);
            assert_eq!(rpc_status(&mut p, client, 2865, &body), 0xe00002c7);
        }
        return;
    }
    let root = connect(&mut p, main, "IOSurfaceRoot", 0);
    let fb = connect(&mut p, main, "IOMobileFramebuffer", 0);
    if test == "swap_waits_for_guest_writer_and_honors_cancel" {
        test_pending_swap(&mut p, main, root, fb);
        return;
    }
    let keyboard = connect(&mut p, main, "IOHIDKeyboard", 0x65737563);
    rpc(
        &mut p,
        keyboard,
        2863,
        &words(&[1, 0x103, 0, 19 << 16, 0, 1, 0, 0, 0, 0, 0, 1]),
    );
    let queue = p.vm.read_u64(BUF + 36).unwrap();
    assert_eq!(p.vm.read_u64(BUF + 44), Some(65536));
    assert_eq!(p.vm.read_u32(queue), Some(65536 - 40));
    let notify = p.ipc.allocate(1).unwrap();
    let system = connect(&mut p, main, "IOHIDSystem", 0);
    method(&mut p, system, 0, &[4], &[], 0, 0);
    method(&mut p, system, 1, &[1], &[], 0, 0);
    rpc(
        &mut p,
        system,
        2863,
        &words(&[1, 0x103, 0, 19 << 16, 0, 1, 0, 0, 0, 0, 0, 1]),
    );
    let page = p.vm.read_u64(BUF + 36).unwrap();
    let globals = page + u64::from(p.vm.read_u32(page).unwrap());
    let x = (960 << 8) + 127;
    let y = (540 << 8) + 1;
    let position = words(&[1, 2, 3, 4, x, y, p.ipc.pid()]);
    method(&mut p, system, 4, &[], &position, 0, 0);
    assert_eq!(p.vm.read_u32(globals + 20), Some(960 | (540 << 16)));
    for offset in [56, 64] {
        assert_eq!(p.vm.read_u32(globals + offset), Some(x));
        assert_eq!(p.vm.read_u32(globals + offset + 4), Some(y));
    }
    let mut registration = words(&[1, notify, 0, 20 << 16, 0, 1, 0, 0, 0]);
    rpc(&mut p, system, 2867, &registration);
    registration[24] = 1;
    assert_eq!(rpc_status(&mut p, system, 2867, &registration), 0xe00002c7);
    rpc(&mut p, system, 2816, &words(&[0, 1]));
    rpc(
        &mut p,
        keyboard,
        2867,
        &words(&[1, notify, 0, 20 << 16, 0, 1, 0, 0, 0]),
    );
    method(&mut p, fb, 8, &[], &[], 0, 2);
    assert_eq!(p.vm.read_u64(BUF + 44), Some(1920));
    assert_eq!(p.vm.read_u64(BUF + 52), Some(1080));
    let create=b"<dict><key>IOSurfaceWidth</key><integer>321</integer><key>IOSurfaceHeight</key><integer>240</integer><key>IOSurfaceAllocSize</key><integer>393216</integer></dict>";
    method(&mut p, root, 0, &[], create, 0x120, 0);
    let base = p.vm.read_u64(BUF + 40).unwrap();
    let state = p.vm.read_u64(BUF + 48).unwrap();
    let id = p.vm.read_u32(BUF + 64).unwrap();
    assert_eq!(p.vm.read_u32(state + 12), Some(1));
    assert_eq!(p.vm.read_u64(BUF + 72), Some(393216));
    assert!(p.vm.write_u32(base + 393216 - 4, 42));
    for (selector, count) in [(0, 1), (0, 2), (1, 1), (1, 0)] {
        assert_eq!(trap(&mut p, -100, &[root as u64, selector, id as u64]), 0);
        assert_eq!(p.vm.read_u64(state + 24), Some(count));
    }
    method(&mut p, root, 4, &[id as u64], &[], 0x120, 0);
    assert_eq!(p.vm.read_u64(BUF + 40), Some(base));
    assert_eq!(trap(&mut p, -100, &[root as u64, 2, id as u64, 0, 0]), 0);
    assert!(p.vm.write_u32(base, 0xff123456));
    assert_eq!(
        trap(&mut p, -100, &[root as u64, 3, id as u64, 0, BUF + 8192]),
        0
    );
    assert_eq!(p.vm.read_u32(BUF + 8192), Some(2));
    assert_ne!(
        trap(&mut p, -100, &[root as u64, 3, id as u64, 0, BUF + 8192]),
        0
    );
    assert_eq!(p.vm.read_u32(state + 12), Some(2));
    assert_eq!(
        trap(&mut p, -100, &[root as u64, 2, id as u64, 1, BUF + 8192]),
        0
    );
    assert_eq!(
        trap(&mut p, -100, &[root as u64, 3, id as u64, 1, BUF + 8192]),
        0
    );
    assert_eq!(p.vm.read_u32(BUF + 8192), Some(2));
    method(&mut p, fb, 4, &[], &[], 0, 1);
    let token = p.vm.read_u32(BUF + 44).unwrap();
    let mut display = vec![0; 0x830];
    assert!(p.ipc.last_cursor_presentation().unwrap().is_none());
    display[0xd8..0xdc].copy_from_slice(&token.to_le_bytes());
    display[0x18c..0x190].copy_from_slice(&2u32.to_le_bytes());
    method(&mut p, fb, 5, &[], &display, 0, 0);
    method(&mut p, fb, 6, &[token.into(), 1, 0], &[], 0, 0);
    assert!(p.ipc.last_presentation().unwrap().is_none());
    let hidden = p.ipc.last_cursor_presentation().unwrap().unwrap();
    assert_eq!((hidden.serial, hidden.surface), (1, 0));
    assert_eq!(hidden.destination, Some([0; 4]));
    // The 0x830 SwapEnd layout moves both the surface ID and the signed
    // cursor destination by 0x40. A clipped cursor can start off screen.
    let cursor_id = p
        .ipc
        .create_surface(wsm::surface::SurfaceDesc::bgra(16, 16))
        .unwrap()
        .id;
    method(&mut p, root, 4, &[cursor_id.into()], &[], 0x120, 0);
    let image = words(&[cursor_id, 2, 3, 12, 11, 4, 5]);
    method(&mut p, root, 0x2e, &[], &image, 0, 0);
    for bad in [
        image[..24].to_vec(),
        words(&[cursor_id, 2, 3, 12, 11, 4, 14]),
    ] {
        let request = method_body(0x2e, &[], &bad, 0, 0);
        assert_eq!(rpc_status(&mut p, root, 2865, &request), 0xe00002c2);
    }
    for (serial, x) in [(2, -3i32), (3, 45)] {
        method(&mut p, fb, 4, &[], &[], 0, 1);
        let token = p.vm.read_u32(BUF + 44).unwrap();
        display[0xd8..0xe4].copy_from_slice(&words(&[token, id, cursor_id]));
        display[0x15c..0x16c].copy_from_slice(&words(&[x as u32, 25, 16, 16]));
        method(&mut p, fb, 5, &[], &display, 0, 0);
        let cursor = p.ipc.last_cursor_presentation().unwrap().unwrap();
        assert_eq!(cursor.producer_pid, p.ipc.pid());
        assert_eq!((cursor.serial, cursor.surface), (serial, cursor_id));
        assert_eq!(cursor.destination, Some([x, 25, 16, 16]));
        assert!(p.ipc.last_presentation().unwrap().is_none());
    }
    assert_eq!(trap(&mut p, -100, &[root as u64, 5, cursor_id.into()]), 0);
    p.ipc.release_surface(cursor_id).unwrap();
    if graphics {
        let rgfx = connect(&mut p, main, "IOAccelerator", 0x52474658);
        method(&mut p, rgfx, 3, &[], &[], 0, 3);
        assert_eq!(p.vm.read_u64(BUF + 60), Some(1));
        method(&mut p, rgfx, 0x100, &[], &[], 0, 6);
        let ctx = p.vm.read_u64(BUF + 44).unwrap();
        assert_ne!(ctx, 0);
        let window = p.vm.read_u64(BUF + 44 + 24).unwrap();
        assert_eq!(p.vm.read_u64(BUF + 44 + 32), Some(1 << 30));
        assert!(!p.vm.guest_read_bytes(window, &mut [0; 4]));
        method(&mut p, rgfx, 0x101, &[0x40000, 0x4000], &[], 0, 1);
        let offset = p.vm.read_u64(BUF + 44).unwrap();
        assert!(p.vm.write_u32(window + offset + 0x3fffc, 0xace));
        assert_eq!(p.vm.read_u32(window + offset + 0x3fffc), Some(0xace));
        let obj = (ctx << 40) | 1;
        method(
            &mut p,
            rgfx,
            0x103,
            &[obj, offset, offset + 0x20000, 0x8000, 0x8000, 0],
            &[],
            0,
            1,
        );
        assert_eq!(p.vm.read_u64(BUF + 44), Some(0));
        // Register this plane as an outstanding RGFX write. Inspect one
        // SwapEnd SVC retry before simulating the bundle's retire message.
        method(&mut p, rgfx, 0x109, &[base, 1344 * 240, 393216], &[], 0, 4);
        let block = p.vm.read_u64(BUF + 44).unwrap();
        let posted = [obj, 1, 1, block, id.into()]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect::<Vec<_>>();
        method(&mut p, rgfx, 0x10c, &[], &posted, 0, 0);
        assert!(p.ipc.lock_surface(id, 0).is_err());
        method(&mut p, fb, 4, &[], &[], 0, 1);
        let swap = p.vm.read_u32(BUF + 44).unwrap();
        let mut state = vec![0; 0xac];
        state[0x98..0xa0].copy_from_slice(&words(&[swap, id]));
        let end = method_body(5, &[], &state, 0, 0);
        assert_swap_yields(&mut p, fb, &end);
        method(&mut p, rgfx, 9, &[obj, 1], &[], 0, 0);
        method(&mut p, fb, 5, &[], &state, 0, 0);
        method(&mut p, fb, 6, &[swap.into(), 1, 0], &[], 0, 0);
        method(&mut p, rgfx, 8, &[block], &[], 0, 0);
        method(&mut p, rgfx, 0x104, &[obj], &[], 0, 0);
        method(&mut p, rgfx, 0x102, &[offset], &[], 0, 0);
        assert!(!p.vm.guest_read_bytes(window + offset, &mut [0; 4]));
        rpc(&mut p, rgfx, 2816, &words(&[0, 1]));
        let gpu = connect(&mut p, main, "IOAccelerator", 5);
        method(&mut p, gpu, 2, &[], &[], 536, 0);
        method(&mut p, gpu, 0, &[], &[], 64, 0);
        let frame = p.ipc.last_presentation().unwrap().unwrap();
        assert_eq!(frame.producer_pid, p.ipc.pid());
        assert!(frame.nonuniform);
        assert_eq!(frame.nonuniform_count, 1);
        assert_eq!(
            (frame.width, frame.height, frame.serial, frame.surface),
            (321, 240, 1, id)
        );
        assert_eq!(frame.image, "/bin/testprog");
        assert_eq!(rpc_status(&mut p, fb, 2865, &end), 0xe00002c2);
        method(&mut p, fb, 4, &[], &[], 0, 1);
        let swap = p.vm.read_u32(BUF + 44).unwrap();
        let mut cursor = vec![0; 0x150];
        cursor[0x98..0xa0].copy_from_slice(&words(&[swap, id]));
        cursor[0x14c] = 2;
        method(&mut p, fb, 5, &[], &cursor, 0, 0);
        assert_eq!(p.ipc.last_presentation().unwrap(), Some(frame));
    }
    for refs in [1, 0] {
        assert_eq!(trap(&mut p, -100, &[root as u64, 5, id as u64]), 0);
        assert_eq!(p.vm.read_u32(base).is_some(), refs == 1);
    }
    assert!(p.ipc.lookup_surface(id).is_err());
}

#[test]
fn data_volume_disk_user() {
    exercise(false, "data_volume_disk_user")
}

#[test]
fn guest_io_clients() {
    exercise(false, "guest_io_clients")
}

#[test]
fn swap_waits_for_guest_writer_and_honors_cancel() {
    exercise(false, "swap_waits_for_guest_writer_and_honors_cancel")
}

fn test_pending_swap(p: &mut DarwinProcess, main: u32, root: u32, fb: u32) {
    use wsm::vm::{GUEST_PAGE_SIZE, PROT_EXEC, PROT_READ};
    const BAD: u32 = 0xe00002c2;
    let other = connect(p, main, "IOMobileFramebuffer", 0);
    let create = b"<dict><key>IOSurfaceWidth</key><integer>16</integer><key>IOSurfaceHeight</key><integer>16</integer></dict>";
    method(p, root, 0, &[], create, 0x120, 0);
    let id = p.vm.read_u32(BUF + 64).unwrap();
    let begin = |p: &mut DarwinProcess| {
        method(p, fb, 4, &[], &[], 0, 1);
        p.vm.read_u32(BUF + 44).unwrap()
    };
    let cancel = |token: u64| method_body(0x34, &[token], &[], 0, 0);
    let wait = |token: u32| method_body(6, &[token.into(), 1, 0], &[], 0, 0);
    let held = begin(p);
    p.ipc.lock_surface(id, 0).unwrap();
    let mut display = vec![0; 0x830];
    display[0xd8..0xe0].copy_from_slice(&words(&[held, id]));
    display[0x18c] = 1;
    let end = method_body(5, &[], &display, 0, 0);
    // A producer that never retires must time out without claiming success.
    assert_eq!(rpc_status(p, fb, 2865, &end), 49);
    assert!(p.ipc.last_presentation().unwrap().is_none());
    assert_eq!(rpc_status(p, fb, 2865, &wait(held)), BAD);
    assert_eq!(rpc_status(p, other, 2865, &cancel(held.into())), BAD);
    assert_eq!(rpc_status(p, fb, 2865, &cancel(held as u64 + 1)), BAD);
    assert_eq!(rpc_status(p, fb, 2865, &cancel(held as u64 | 1 << 32)), BAD);
    rpc(p, fb, 2865, &cancel(held.into()));
    assert_eq!(rpc_status(p, fb, 2865, &cancel(held.into())), BAD);
    assert_eq!(rpc_status(p, fb, 2865, &end), BAD);
    assert_eq!(rpc_status(p, fb, 2865, &wait(held)), BAD);

    // Cancel while SwapEnd is yielding. The pending retry must not publish
    // even if a later unlock removes the contention.
    let cancelled = begin(p);
    display[0xd8..0xdc].copy_from_slice(&cancelled.to_le_bytes());
    let end = method_body(5, &[], &display, 0, 0);
    assert_swap_yields(p, fb, &end);
    rpc(p, fb, 2865, &cancel(cancelled.into()));
    p.ipc.unlock_surface(id).unwrap();
    assert_eq!(rpc_status(p, fb, 2865, &end), BAD);
    assert!(p.ipc.last_presentation().unwrap().is_none());
    assert_eq!(rpc_status(p, fb, 2865, &wait(cancelled)), BAD);

    // Reuse the held surface as a cursor so this test needs no GPU or window.
    // The child yields once, then performs IOSurfaceUnlock on the same vCPU.
    p.ipc.lock_surface(id, 0).unwrap();
    let token = begin(p);
    display[0xd8..0xe4].copy_from_slice(&words(&[token, 0, id]));
    display[0x15c..0x16c].copy_from_slice(&words(&[12, 34, 16, 16]));
    display[0x18c] = 2;
    let body = method_body(5, &[], &display, 0, 0);
    let size = 24 + body.len() as u32;
    let request = [words(&[0x1513, size, fb, 0, 0, 2865]), body].concat();
    assert!(p.vm.guest_write_bytes(BUF, &request));
    let code =
        p.vm.map_anon(0, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC, false)
            .unwrap();
    let svc = 0xd4001001;
    let child = words(&[
        0xd2802e90, svc,        // thread_selfid, yield to SwapEnd
        0xf9400060, // ldr x0,[x3] (IOSurfaceRoot connection)
        0xf9400462, // ldr x2,[x3,#8] (surface ID)
        0xd2800061, // mov x1,#3 (unlock)
        0xd2800003, 0xd2800004, // clear flags and seed pointer
        0x92800c70, svc, // mov x16,#-100 (iokit_user_client_trap)
        0xd2800000, 0xd2803350, svc, // sigsuspend
        0xd4200000,
    ]);
    let parent = words(&[
        svc,        // bsdthread_create
        0xaa0803e0, // mov x0,x8 (message)
        0xd2800061, // mov x1,#3 (send + receive)
        0xaa0903e2, // mov x2,x9 (message size)
        0xd2840003, // mov x3,#8192
        0xd2800004, 0xd2800005, 0x928003d0, svc, // mach_msg
        0xd2800030, svc, // exit
    ]);
    assert!(p.vm.write_bytes_force(code, &child));
    assert!(p.vm.write_bytes_force(code + 256, &parent));
    let reg = p.ctx.sp - 512;
    assert!(p.vm.guest_write_bytes(reg, &[0; 60]));
    assert!(p.vm.write_u64(reg, 60));
    assert!(p.vm.write_u32(reg + 24, 256));
    assert!(p.vm.write_u32(reg + 32, 24));
    assert_ne!(
        trap(p, 366, &[code, code, GUEST_PAGE_SIZE, reg, 60, 160]) & 0x40000000,
        0
    );
    let args = BUF + 8192;
    assert!(p.vm.write_u64(args, root.into()));
    assert!(p.vm.write_u64(args + 8, id.into()));
    p.ctx.pc = code + 256;
    p.ctx.x[8] = BUF;
    p.ctx.x[9] = size.into();
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, args, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 0);
    assert_eq!(p.vm.read_u32(BUF + 20), Some(2965));
    assert_eq!(p.vm.read_u32(BUF + 32), Some(0));
    let cursor = p.ipc.last_cursor_presentation().unwrap().unwrap();
    assert_eq!((cursor.surface, cursor.serial), (id, 1));
    assert_eq!(cursor.destination, Some([12, 34, 16, 16]));
    rpc(p, fb, 2865, &wait(token));
    assert_eq!(rpc_status(p, fb, 2865, &cancel(token.into())), BAD);
    rpc(p, fb, 2865, &wait(token));
}

#[test]
#[ignore = "needs WSM_REIMS_DLL and a Windows desktop, opens a test window"]
fn guest_swap() {
    exercise(true, "guest_swap")
}

#[test]
fn guest_display_device_tree() {
    exercise(false, "guest_display_device_tree")
}

#[test]
fn guest_display_modes() {
    const NAME: &str = "guest_display_modes";
    let cases = [
        (1024u32, 640u32, 1u32),
        (1373, 911, 1),
        (1440, 900, 2),
        (1920, 1080, 2),
    ];
    let Some(case) = std::env::var("WSM_DISPLAY_CASE").ok() else {
        for (i, (width, height, scale)) in cases.into_iter().enumerate() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("WSM_DISPLAY_CASE", i.to_string())
                .env("WSM_DISPLAY_MODE", format!("{width}x{height}@{scale}"))
                .status()
                .unwrap();
            assert!(status.success());
        }
        return;
    };
    if std::env::var_os("WSM_IOKIT_WORKER").is_none() {
        let session = Session::start_phase5(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        // Only the session owner receives the mode. It must survive a worker
        // launched with a different environment.
        command
            .args(["--exact", NAME, "--nocapture"])
            .env_remove("WSM_DISPLAY_MODE")
            .env("WSM_IOKIT_WORKER", "1");
        assert!(session.configure(&mut command).status().unwrap().success());
        return;
    }
    let (width, height, scale) = cases[case.parse::<usize>().unwrap()];
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    p.vm.map_anon_fixed(BUF, 0x4000, 3, 3).unwrap();
    rpc(&mut p, 0x303, 205, &[]);
    let main = port(&p);
    let fb = connect(&mut p, main, "IOMobileFramebuffer", 0);
    method(&mut p, fb, 8, &[], &[], 0, 2);
    assert_eq!(p.vm.read_u64(BUF + 44), Some((width * scale).into()));
    assert_eq!(p.vm.read_u64(BUF + 52), Some((height * scale).into()));
    method(&mut p, fb, 28, &[], &[], 0, 1);
    assert_eq!(p.vm.read_u64(BUF + 44), Some((110 * scale).into()));
    method(&mut p, fb, 29, &[], &[], 8, 0);
    assert_eq!(
        p.vm.read_u32(BUF + 40),
        Some((height as f32 / 110.).to_bits())
    );
    assert_eq!(
        p.vm.read_u32(BUF + 44),
        Some((width as f32 / 110.).to_bits())
    );
    let short = method_body(29, &[], &[], 7, 0);
    assert_ne!(rpc_status(&mut p, fb, 2865, &short), 0);

    // Before any frame is presented pointer clipping must already use the
    // session's render size, not the host window or the firmware template.
    let system = connect(&mut p, main, "IOHIDSystem", 0);
    method(&mut p, system, 0, &[4], &[], 0, 0);
    method(&mut p, system, 1, &[1], &[], 0, 0);
    rpc(
        &mut p,
        system,
        2863,
        &words(&[1, 0x103, 0, 19 << 16, 0, 1, 0, 0, 0, 0, 0, 1]),
    );
    let page = p.vm.read_u64(BUF + 36).unwrap();
    let globals = page + u64::from(p.vm.read_u32(page).unwrap());
    let position = words(&[1, 2, 3, 4, 4096 << 8, 4096 << 8, p.ipc.pid()]);
    method(&mut p, system, 4, &[], &position, 0, 0);
    assert_eq!(
        p.vm.read_u32(globals + 56),
        Some(((width * scale) << 8) - 1)
    );
    assert_eq!(
        p.vm.read_u32(globals + 60),
        Some(((height * scale) << 8) - 1)
    );
}

fn display_device_tree(p: &mut DarwinProcess, main: u32) {
    fn strings(values: &[&str]) -> Vec<u8> {
        let mut bytes = words(&[0, 1]);
        for value in values {
            bytes.extend(words(&[0, value.len() as u32 + 1]));
            bytes.extend(value.as_bytes());
            bytes.resize((bytes.len() + 1).next_multiple_of(4), 0);
        }
        bytes
    }
    const BUS: &str = "IODeviceTree:/arm-io";
    const POWER: &str = "IOPower:/IOPowerConnection/IOPMrootDomain";
    rpc(p, main, 2809, &strings(&[POWER]));
    let power = port(p);
    rpc(p, power, 2826, &strings(&["IOPower"]));
    assert_eq!(p.vm.read_cstring(BUF + 44, 128).as_deref(), Some(POWER));
    assert_ne!(
        rpc_status(p, main, 2809, &strings(&["IOPower:/bad/IOPMrootDomain"])),
        0
    );
    let _client = connect(p, main, "IOPMrootDomain", 0);
    let wake = p.ipc.allocate(1).unwrap();
    let mut interest = words(&[1, wake, 0, 20 << 16]);
    interest.extend(strings(&["IOAppPowerStateInterest"]));
    interest.extend(words(&[1, 0, 0]));
    rpc(p, power, 2869, &interest);
    let _notification = port(p);
    const PANEL: &str = "IODeviceTree:/arm-io/disp0";
    let plane = strings(&["IODeviceTree"]);
    rpc(p, main, 2809, &strings(&[BUS]));
    let bus = port(p);
    rpc(p, bus, 2826, &plane);
    assert_eq!(p.vm.read_cstring(BUF + 44, 128).as_deref(), Some(BUS));
    rpc(p, bus, 2813, &plane);
    let children = port(p);
    rpc(p, children, 2802, &[]);
    let panel = port(p);
    rpc(p, panel, 2826, &plane);
    assert_eq!(p.vm.read_cstring(BUF + 44, 128).as_deref(), Some(PANEL));
    rpc(p, panel, 2871, &[]);
    let id = p.vm.read_u64(BUF + 36).unwrap();
    assert_ne!(id, 0);
    rpc(p, main, 2809, &strings(&[PANEL]));
    let direct = port(p);
    rpc(p, direct, 2871, &[]);
    assert_eq!(p.vm.read_u64(BUF + 36), Some(id));
    assert_ne!(
        rpc_status(p, main, 2809, &strings(&["IODeviceTree:/arm-io/disp1"])),
        0
    );

    // IOMobileFramebuffer counts the display-subsystem prefix in CFData
    // before it registers the first-match notification for framebuffer services.
    let out = BUF + 0x3000;
    let mut query = strings(&["IODeviceTree", "device_type"]);
    query.extend(0u32.to_le_bytes());
    query.extend(out.to_le_bytes());
    query.extend(128u64.to_le_bytes());
    rpc(p, panel, 2889, &query);
    let mut expected = words(&[0xd3, 0x8a00_0012]);
    expected.extend(b"display-subsystem\0");
    expected.resize(expected.len().next_multiple_of(4), 0);
    assert_eq!(p.vm.read_u64(BUF + 28), Some(0));
    assert_eq!(p.vm.read_u64(BUF + 52), Some(expected.len() as u64));
    let mut actual = vec![0; expected.len()];
    assert!(p.vm.guest_read_bytes(out, &mut actual));
    assert_eq!(actual, expected);
    rpc(p, children, 2802, &[]);
    assert_eq!(p.vm.read_u32(BUF + 28), Some(0));

    rpc(p, main, 2809, &strings(&["IODeviceTree:/chosen"]));
    let chosen = port(p);
    rpc(p, chosen, 2829, &strings(&["IOService"]));
    assert_eq!(p.vm.read_u32(BUF + 36), Some(0));
    for (name, data) in [
        (
            "syscfg-v2-data",
            words(&[0x53436667, 24, 24, 0x20002, 0, 0]),
        ),
        ("housing-color", words(&[1, 0, 0, 2])),
    ] {
        let mut query = strings(&["IODeviceTree", name]);
        query.extend(0u32.to_le_bytes());
        query.extend(out.to_le_bytes());
        query.extend(128u64.to_le_bytes());
        rpc(p, chosen, 2889, &query);
        assert_eq!(
            p.vm.read_u32(out + 4),
            Some(0x8a00_0000 | data.len() as u32)
        );
        let mut actual = vec![0; data.len()];
        assert!(p.vm.guest_read_bytes(out + 8, &mut actual));
        assert_eq!(actual, data);
    }
}
