//! Two Windows workers and an independent wsm-sessiond. Exercise the same
//! guest buffers, descriptor conversion and service used by DarwinProcess.
#![cfg(all(windows, target_arch = "x86_64"))]
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    GetProcessHandleCount, OpenProcess, PROCESS_QUERY_INFORMATION,
};
use wsm::{
    ipc::Client,
    session::Session,
    shared::SharedMapping,
    vm::{GUEST_PAGE_SIZE, VmSpace},
};

#[path = "common/memory_entry.rs"]
mod memory_entry;
mod support;
use memory_entry::{make_entry, map_entry};
use support::{Fixture, trap};
use wsm::runtime::DarwinProcess;

const BUF: u64 = 0x2_0010_0000;
const MEM: u64 = 0x1_0100_0000;
const SIZE: usize = 16 * 1024 * 1024;
fn vm() -> VmSpace {
    let mut vm = VmSpace::new();
    vm.map_anon_fixed(BUF, GUEST_PAGE_SIZE, 3, 3).unwrap();
    vm
}
fn header(vm: &mut VmSpace, bits: u32, dest: u32, reply: u32, id: u32) {
    for (i, v) in [bits, 0, dest, reply, 0, id].into_iter().enumerate() {
        assert!(vm.write_u32(BUF + i as u64 * 4, v));
    }
}
fn recv(c: &mut Client, vm: &mut VmSpace, name: u32) -> u32 {
    assert_eq!(c.mach_msg(vm, 0, 0, BUF, 512, name, 0x102, 10000), 0);
    vm.read_u32(BUF + 20).unwrap()
}
fn send(c: &mut Client, vm: &mut VmSpace, len: u32) -> u32 {
    c.mach_msg(vm, BUF, len, 0, 0, 0, 0x11, 0)
}
fn pattern() -> Vec<u8> {
    (0..SIZE)
        .map(|i| (i ^ (i >> 11) ^ (i >> 18)) as u8)
        .collect()
}

#[test]
fn synchronous_reply_can_reuse_the_received_header_with_a_null_local_port() {
    let mut c = Client::default();
    let mut mem = vm();
    let inbox = c.allocate(1).unwrap();
    let reply = c.allocate(1).unwrap();
    header(&mut mem, 0x8000_1514, inbox, reply, 40002);
    assert!(mem.write_u32(BUF + 24, 0));
    assert_eq!(send(&mut c, &mut mem, 28), 0);
    assert_eq!(recv(&mut c, &mut mem, inbox), 40002);
    assert_eq!(mem.read_u32(BUF), Some(0x8000_1112));
    // CA::Render::Server::CmdStreamMsg clears the local name but leaves
    // its disposition in the copied message header.
    assert!(mem.write_u32(BUF + 12, 0));
    assert_eq!(send(&mut c, &mut mem, 28), 0);
    assert_eq!(recv(&mut c, &mut mem, reply), 40002);
    assert_eq!(mem.read_u32(BUF), Some(0x8000_1211));
    assert_eq!(mem.read_u32(BUF + 8), Some(0));
    assert_eq!(mem.read_u32(BUF + 12), Some(reply));
    for (local, name) in [(0, reply), (16, 0), (22, 0)] {
        header(&mut mem, (local << 8) | 20, inbox, name, 1);
        assert_eq!(send(&mut c, &mut mem, 24), 0x1000_0010);
    }
    assert_eq!(c.peek_port(inbox), Ok(None));
}

#[test]
fn optional_port_descriptors_have_receive_dispositions() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let mut mem = vm();
    let inbox = p.ipc.allocate(1).unwrap();
    for name in [0, u32::MAX] {
        for (sent, received) in [(16, 16), (17, 17), (18, 18), (19, 17), (20, 17), (21, 18)] {
            header(&mut mem, 0x8000_0014, inbox, 0, 42);
            for (idx, value) in [1, name, 0, sent << 16].into_iter().enumerate() {
                assert!(mem.write_u32(BUF + 24 + idx as u64 * 4, value));
            }
            assert_eq!(send(&mut p.ipc, &mut mem, 40), 0);
            assert_eq!(recv(&mut p.ipc, &mut mem, inbox), 42);
            assert_eq!(mem.read_u32(BUF + 28), Some(name));
            assert_eq!(mem.read_u32(BUF + 36), Some(received << 16));
        }
    }
}

#[test]
fn dead_names_copy_into_message_descriptors_as_mach_port_dead() {
    let mut c = Client::default();
    let inbox = c.allocate(1).unwrap();
    let mut m = vm();

    for (disposition, received, remaining) in [(19, 17, 4), (17, 17, 3), (18, 18, 3)] {
        let dead = c.allocate(4).unwrap();
        assert_eq!(c.modify(dead, 4, 3), 0);
        header(&mut m, 0x8000_0014, inbox, 0, 43);
        assert!(m.write_u32(BUF + 24, 1));
        assert!(m.write_u32(BUF + 28, dead));
        assert!(m.write_u32(BUF + 36, disposition << 16));

        assert_eq!(send(&mut c, &mut m, 40), 0);
        assert_eq!(c.refs(dead, 4), Ok(remaining));
        assert_eq!(recv(&mut c, &mut m, inbox), 43);
        assert_eq!(m.read_u32(BUF + 28), Some(u32::MAX));
        assert_eq!(m.read_u32(BUF + 36), Some(received << 16));
    }

    // Copying a dead name preserves every uref. Moving send and send-once
    // each consume exactly one, even when several remain on the same name.
    let dead = c.allocate(4).unwrap();
    assert_eq!(c.modify(dead, 4, 2), 0);
    for (disposition, remaining) in [(17, 2), (18, 1), (19, 1)] {
        header(&mut m, 0x8000_0014, inbox, 0, 43);
        assert!(m.write_u32(BUF + 24, 1));
        assert!(m.write_u32(BUF + 28, dead));
        assert!(m.write_u32(BUF + 36, disposition << 16));
        assert_eq!(send(&mut c, &mut m, 40), 0);
        assert_eq!(c.refs(dead, 4), Ok(remaining));
        assert_eq!(recv(&mut c, &mut m, inbox), 43);
        assert_eq!(m.read_u32(BUF + 28), Some(u32::MAX));
    }

    for disposition in [16, 20, 21] {
        let dead = c.allocate(4).unwrap();
        header(&mut m, 0x8000_0014, inbox, 0, 44);
        assert!(m.write_u32(BUF + 24, 1));
        assert!(m.write_u32(BUF + 28, dead));
        assert!(m.write_u32(BUF + 36, disposition << 16));
        assert_eq!(send(&mut c, &mut m, 40), 0x1000_000a);
        assert_eq!(c.refs(dead, 4), Ok(1));
        assert_eq!(c.peek_port(inbox), Ok(None));
    }
}

#[test]
fn dead_name_message_copyin_preserves_send_rights_and_header_reply_references() {
    let mut c = Client::default();
    let inbox = c.allocate(1).unwrap();
    let mut m = vm();
    let dead = c.allocate(4).unwrap();
    assert_eq!(c.modify(dead, 4, 2), 0);

    // The reply field uses the header's local disposition. COPY_SEND must
    // preserve all dead-name references while carrying MACH_PORT_DEAD.
    header(&mut m, 20 | (19 << 8), inbox, dead, 49);
    assert_eq!(send(&mut c, &mut m, 24), 0);
    assert_eq!(c.refs(dead, 4), Ok(3));
    assert_eq!(recv(&mut c, &mut m, inbox), 49);
    assert_eq!(m.read_u32(BUF + 8), Some(u32::MAX));
    assert_eq!(m.read_u32(BUF).unwrap() & 255, 17);

    // Once the last reference is moved, the old local name is removed.
    header(&mut m, 20 | (18 << 8), inbox, dead, 50);
    assert_eq!(send(&mut c, &mut m, 24), 0);
    assert_eq!(c.refs(dead, 4), Ok(2));
    assert_eq!(recv(&mut c, &mut m, inbox), 50);
    assert_eq!(m.read_u32(BUF + 8), Some(u32::MAX));
    assert_eq!(m.read_u32(BUF).unwrap() & 255, 18);
}

#[test]
fn dead_names_copy_into_ool_port_arrays_and_reply_headers() {
    let mut c = Client::default();
    let inbox = c.allocate(1).unwrap();
    let mut m = vm();
    m.map_anon_fixed(MEM, GUEST_PAGE_SIZE, 3, 3).unwrap();

    for (disposition, received, remaining) in [(19, 17, 4), (17, 17, 3), (18, 18, 3)] {
        let dead = c.allocate(4).unwrap();
        assert_eq!(c.modify(dead, 4, 3), 0);
        assert!(m.write_u32(MEM, dead));
        header(&mut m, 0x8000_0014, inbox, 0, 45);
        assert!(m.write_u32(BUF + 24, 1));
        ool_ports(&mut m, 28, MEM, 1, disposition, false);
        assert_eq!(send(&mut c, &mut m, 44), 0);
        assert_eq!(c.refs(dead, 4), Ok(remaining));
        assert_eq!(recv(&mut c, &mut m, inbox), 45);
        assert_eq!(m.read_u32(BUF + 36), Some(0x0200_0101 | (received << 16)));
        let array = m.read_u64(BUF + 28).unwrap();
        assert_eq!(m.read_u32(array), Some(u32::MAX));
    }

    let dead = c.allocate(4).unwrap();
    assert_eq!(c.modify(dead, 4, 2), 0);
    for (disposition, received, remaining) in [(17, 17, 2), (18, 18, 1), (19, 17, 1)] {
        assert!(m.write_u32(MEM, dead));
        header(&mut m, 0x8000_0014, inbox, 0, 45);
        assert!(m.write_u32(BUF + 24, 1));
        ool_ports(&mut m, 28, MEM, 1, disposition, false);
        assert_eq!(send(&mut c, &mut m, 44), 0);
        assert_eq!(c.refs(dead, 4), Ok(remaining));
        assert_eq!(recv(&mut c, &mut m, inbox), 45);
        let array = m.read_u64(BUF + 28).unwrap();
        assert_eq!(m.read_u32(array), Some(u32::MAX));
        assert_eq!(m.read_u32(BUF + 36), Some(0x0200_0101 | (received << 16)));
    }

    for disposition in [16, 20, 21] {
        let dead = c.allocate(4).unwrap();
        assert!(m.write_u32(MEM, dead));
        header(&mut m, 0x8000_0014, inbox, 0, 46);
        assert!(m.write_u32(BUF + 24, 1));
        ool_ports(&mut m, 28, MEM, 1, disposition, false);
        assert_eq!(send(&mut c, &mut m, 44), 0x1000_000a);
        assert_eq!(c.refs(dead, 4), Ok(1));
        assert_eq!(c.peek_port(inbox), Ok(None));
    }

    for (disposition, received, remaining) in [(19, 17, 1), (17, 17, 0), (18, 18, 0)] {
        let dead = c.allocate(4).unwrap();
        if disposition == 17 {
            assert_eq!(c.modify(dead, 4, 1), 0);
        }
        header(&mut m, 20 | (disposition << 8), inbox, dead, 47);
        assert_eq!(send(&mut c, &mut m, 24), 0);
        assert_eq!(
            c.refs(dead, 4),
            match (disposition, remaining) {
                (17, 0) => Ok(1),
                (_, 0) => Err(15),
                _ => Ok(remaining),
            }
        );
        assert_eq!(recv(&mut c, &mut m, inbox), 47);
        assert_eq!(m.read_u32(BUF + 8), Some(u32::MAX));
        assert_eq!(m.read_u32(BUF).unwrap() & 255, received);
    }

    for disposition in [20, 21] {
        let dead = c.allocate(4).unwrap();
        header(&mut m, 20 | (disposition << 8), inbox, dead, 48);
        assert_eq!(send(&mut c, &mut m, 24), 0x1000_0009);
        assert_eq!(c.refs(dead, 4), Ok(1));
        assert_eq!(c.peek_port(inbox), Ok(None));
    }
}

fn guest_send(proc: &mut DarwinProcess, len: u32) -> u32 {
    trap(proc, -31, &[BUF, 0x11, len as u64, 0, 0, 0, 0]) as u32
}
fn guest_receive(proc: &mut DarwinProcess, name: u32) -> u32 {
    assert_eq!(
        trap(proc, -31, &[BUF, 0x102, 0, 512, name as u64, 10000, 0]),
        0
    );
    proc.vm.read_u32(BUF + 20).unwrap()
}
fn server() {
    // The parent owns the fixture directory so force-killing this process
    // cannot strand the synthetic guest files.
    let fixture =
        std::mem::ManuallyDrop::new(Fixture(std::env::var_os("WSM_TEST_PEER").unwrap().into()));
    let mut b = fixture.spawn("/").unwrap();
    b.vm.map_anon_fixed(BUF, GUEST_PAGE_SIZE, 3, 3).unwrap();
    let inbox = b.ipc.allocate(1).unwrap();
    let set = b.ipc.allocate(3).unwrap();
    assert_eq!(b.ipc.member(inbox, set, -22), 0);
    assert_eq!(b.ipc.publish("inbox", inbox), 0);
    assert_eq!(guest_receive(&mut b, set), 77);
    assert_eq!(b.vm.read_u32(BUF + 12), Some(inbox));
    assert_eq!(b.vm.read_u32(BUF), Some(0x80001112));
    let once = b.vm.read_u32(BUF + 8).unwrap();
    let callback = b.vm.read_u32(BUF + 28).unwrap();
    assert_eq!(b.ipc.port_type(once), Ok(1 << 18));
    assert_eq!(b.ipc.port_type(callback), Ok(1 << 16));
    let addr = b.vm.read_u64(BUF + 40).unwrap();
    assert_ne!(addr, MEM);
    let entry = b.vm.read_u32(BUF + 56).unwrap();
    let shared = map_entry(&mut b, entry, SIZE as u64, 0, 3).unwrap();
    assert_eq!(b.ipc.deallocate(entry), 0);
    let mut bytes = vec![0; SIZE];
    assert!(b.vm.guest_read_bytes(addr, &mut bytes));
    assert!(bytes == pattern());
    // The same source arrived as a snapshot and as a live memory entry.
    // Only writes through the latter should reach the other worker.
    assert!(b.vm.guest_read_bytes(shared, &mut bytes));
    assert!(bytes == pattern());
    for i in (0..SIZE).step_by(GUEST_PAGE_SIZE as usize) {
        assert!(b.vm.write_u32(shared + i as u64, !(i as u32)));
        assert!(b.vm.write_u32(addr + i as u64, i as u32));
    }
    header(&mut b.vm, 18, once, 0, 78);
    assert_eq!(guest_send(&mut b, 24), 0);
    assert_eq!(guest_send(&mut b, 24), 0x10000003);
    header(&mut b.vm, 19, callback, 0, 79);
    assert_eq!(guest_send(&mut b, 24), 0);
    // The daemon must observe EOF even while dispatch is sleeping.
    let sem = b.ipc.semaphore_create(0, 0).unwrap();
    panic!("unexpected wake {}", trap(&mut b, -36, &[sem as u64]));
}
struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn handles(pid: u32) -> u32 {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid);
        assert!(!process.is_null());
        let mut count = 0;
        let ok = GetProcessHandleCount(process, &mut count);
        CloseHandle(process);
        assert_ne!(ok, 0);
        count
    }
}
fn until(label: &str, mut check: impl FnMut() -> bool) {
    let stop = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(
            Instant::now() < stop,
            "no progress while waiting for {label}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
#[test]
fn cross_process_ool_and_forced_exit() {
    if std::env::var_os("WSM_TEST_PEER").is_some() {
        return server();
    }
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let fixture = Fixture::new();
    let mut a = fixture.spawn("/").unwrap();
    a.ipc = Client::connect(session.connect().unwrap()).unwrap();
    a.vm.map_anon_fixed(BUF, GUEST_PAGE_SIZE, 3, 3).unwrap();
    let notify = a.ipc.allocate(1).unwrap();
    let reply = a.ipc.allocate(1).unwrap();
    let callback = a.ipc.allocate(1).unwrap();
    assert_eq!(a.ipc.insert(callback, callback, 20), 0);
    // Running a guest trap initializes the session-wide termination mapping.
    // Sample after this setup so the baseline includes its persistent handle.
    let pid = a.ipc.pid() as i32;
    assert_eq!(trap(&mut a, 20, &[]), pid);
    let baseline = a.ipc.stats().unwrap();
    let before = handles(session.id());
    for _ in 0..3 {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "cross_process_ool_and_forced_exit",
                "--nocapture",
            ])
            .env("WSM_TEST_PEER", &fixture.0);
        let mut b = Worker(session.configure(&mut command).spawn().unwrap());
        let mut dest = 0;
        until("peer inbox publication", || {
            assert!(b.0.try_wait().unwrap().is_none());
            if let Ok(n) = a.ipc.lookup("inbox") {
                dest = n;
                true
            } else {
                false
            }
        });
        assert_eq!(
            trap(
                &mut a,
                -77,
                &[0x103, dest as u64, 72, 1, notify as u64, 21, BUF]
            ),
            0
        );
        a.vm.map_anon_fixed(MEM, SIZE as u64, 3, 3).unwrap();
        assert!(a.vm.guest_write_bytes(MEM, &pattern()));
        let (entry, span) = make_entry(&mut a, MEM, SIZE as u64, 3).unwrap();
        assert_eq!(span, SIZE as u64);
        let prepare = |vm: &mut VmSpace| {
            header(vm, 0x80001513, dest, reply, 77);
            vm.write_u32(BUF + 24, 3);
            vm.write_u32(BUF + 28, callback);
            vm.write_u32(BUF + 32, 0);
            vm.write_u32(BUF + 36, 19 << 16);
            vm.write_u64(BUF + 40, MEM);
            vm.write_u32(BUF + 48, 0x01000100);
            vm.write_u32(BUF + 52, SIZE as u32);
            vm.write_u32(BUF + 56, entry);
            vm.write_u32(BUF + 60, 0);
            vm.write_u32(BUF + 64, 19 << 16);
        };
        prepare(&mut a.vm);
        assert_eq!(guest_send(&mut a, 68), 0);
        assert_eq!(guest_receive(&mut a, reply), 78);
        assert_eq!(guest_receive(&mut a, callback), 79);
        for i in (0..SIZE).step_by(GUEST_PAGE_SIZE as usize) {
            assert_eq!(a.vm.read_u32(MEM + i as u64), Some(!(i as u32)));
        }
        until("peer receive waiter", || a.ipc.stats().unwrap().waiters == 1);
        // Leave a fresh snapshot and a live entry in an orphaned queue.
        prepare(&mut a.vm);
        assert_eq!(guest_send(&mut a, 68), 0);
        assert_eq!(a.ipc.deallocate(entry), 0);
        let name = a.vm.shared_mapping(MEM, SIZE).unwrap().name().to_owned();
        a.vm.unmap(MEM, SIZE as u64);
        assert_eq!(a.ipc.stats().unwrap().mappings, 2);
        b.0.kill().unwrap();
        assert!(!b.0.wait().unwrap().success());
        assert_eq!(guest_receive(&mut a, notify), 72);
        assert_eq!(a.vm.read_u32(BUF + 32), Some(dest));
        assert_eq!(a.ipc.port_type(dest), Ok(1 << 20));
        assert_eq!(a.ipc.refs(dest, 4), Ok(2));
        assert_eq!(a.ipc.modify(dest, 4, -2), 0);
        assert_eq!(
            a.ipc.mach_msg(&mut a.vm, 0, 0, BUF, 128, notify, 0x102, 0),
            0x10004003
        );
        assert_eq!(guest_receive(&mut a, reply), 71);
        assert_eq!(a.ipc.stats().unwrap(), baseline);
        assert!(SharedMapping::open(&name, SIZE).is_err());
        until("session handle cleanup", || handles(session.id()) <= before);
    }
}

#[test]
fn voucher_send_dispositions_commit_only_on_successful_send() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    p.vm.map_anon_fixed(BUF, GUEST_PAGE_SIZE, 3, 3).unwrap();
    let inbox = p.ipc.allocate(1).unwrap();
    assert_eq!(trap(&mut p, -70, &[0x303, 0, 0, BUF]), 0);
    let voucher = p.vm.read_u32(BUF).unwrap();
    assert_eq!(p.ipc.refs(voucher, 0), Ok(1));

    // A bad reply right fails after staging the voucher move.
    header(&mut p.vm, 0x11_1314, inbox, inbox, 90);
    assert!(p.vm.write_u32(BUF + 16, voucher));
    assert_eq!(guest_send(&mut p, 24), 0x1000_0009);
    assert_eq!(p.ipc.refs(voucher, 0), Ok(1));

    for (disposition, refs) in [(19, 1), (17, 0)] {
        header(&mut p.vm, disposition << 16 | 20, inbox, 0, 91);
        assert!(p.vm.write_u32(BUF + 16, voucher));
        assert_eq!(guest_send(&mut p, 24), 0);
        assert_eq!(p.ipc.refs(voucher, 0), Ok(refs));
        assert_eq!(guest_receive(&mut p, inbox), 91);
        // Without MACH_RCV_VOUCHER the sender's name must not leak.
        assert_eq!(p.vm.read_u32(BUF), Some(17 << 8));
        assert_eq!(p.vm.read_u32(BUF + 16), Some(0));
    }
    header(&mut p.vm, 19 << 16 | 20, inbox, 0, 92);
    assert!(p.vm.write_u32(BUF + 16, voucher));
    assert_eq!(guest_send(&mut p, 24), 0x1000_0005);
}

// arm64 mach_msg_ool_ports_descriptor_t is 4-byte packed. Its count is
// measured in 32-bit port names, even though the array address is 64-bit.
fn ool_ports(m: &mut VmSpace, off: u64, addr: u64, count: u32, disp: u32, deallocate: bool) {
    assert!(m.write_u64(BUF + off, addr));
    let flags = 0x0200_0100 | (disp << 16) | u32::from(deallocate);
    assert!(m.write_u32(BUF + off + 8, flags));
    assert!(m.write_u32(BUF + off + 12, count));
}

fn ool_workers(session: &Session) -> (Client, Client, u32, u32) {
    let connect = || Client::connect(session.connect().unwrap()).unwrap();
    let (mut a, mut b) = (connect(), connect());
    let inbox = b.allocate(1).unwrap();
    assert_eq!(b.publish("ool_inbox", inbox), 0);
    let dest = a.lookup("ool_inbox").unwrap();
    (a, b, dest, inbox)
}

#[test]
fn virtual_copy_snapshots_aligned_pages_before_the_receiver_runs() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let (mut a, mut b, dest, inbox) = ool_workers(&session);
    let (mut src, mut dst) = (vm(), vm());
    src.map_anon_fixed(MEM, GUEST_PAGE_SIZE, 3, 3).unwrap();
    for value in [11, 22] {
        assert!(src.write_u32(MEM, value));
        header(&mut src, 0x8000_0013, dest, 0, value);
        assert!(src.write_u32(BUF + 24, 1));
        assert!(src.write_u64(BUF + 28, MEM));
        assert!(src.write_u32(BUF + 36, 0x0100_0100));
        assert!(src.write_u32(BUF + 40, GUEST_PAGE_SIZE as u32));
        assert_eq!(send(&mut a, &mut src, 44), 0);
    }
    assert!(src.write_u32(MEM, 0));
    for value in [11, 22] {
        assert_eq!(recv(&mut b, &mut dst, inbox), value);
        let addr = dst.read_u64(BUF + 28).unwrap();
        assert_eq!(dst.read_u32(addr), Some(value));
        assert!(dst.write_u32(addr, 33));
        assert_eq!(src.read_u32(MEM), Some(0));
    }
}

#[test]
fn ool_ports_translate_names_and_rights_around_an_ordinary_ool_descriptor() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let (mut a, mut b, dest, inbox) = ool_workers(&session);
    let (mut src, mut dst) = (vm(), vm());
    let copied = a.allocate(1).unwrap();
    let moved = a.allocate(1).unwrap();
    assert_eq!(a.insert(copied, copied, 20), 0);
    assert_eq!(a.insert(moved, moved, 20), 0);
    // Occupy the sender's numeric name and give b a pre-existing send uref.
    let _other = b.allocate(1).unwrap();
    assert_eq!(a.publish("callback", copied), 0);
    let known = b.lookup("callback").unwrap();
    assert_ne!(known, copied);
    src.map_anon_fixed(MEM, 2 * GUEST_PAGE_SIZE, 3, 3).unwrap();
    let second = MEM + GUEST_PAGE_SIZE;
    for (i, name) in [copied, 0, u32::MAX, copied].into_iter().enumerate() {
        assert!(src.write_u32(MEM + i as u64 * 4, name));
    }
    assert!(src.write_u32(second, moved));
    assert!(src.write_u32(BUF + 256, 0xdead_beef));
    header(&mut src, 0x8000_0013, dest, 0, 94);
    assert!(src.write_u32(BUF + 24, 3));
    ool_ports(&mut src, 28, MEM, 4, 19, false);
    assert!(src.write_u64(BUF + 44, BUF + 256));
    assert!(src.write_u32(BUF + 52, 0x0100_0100));
    assert!(src.write_u32(BUF + 56, 4));
    ool_ports(&mut src, 60, second, 1, 17, true);
    assert_eq!(send(&mut a, &mut src, 76), 0);
    assert_eq!(a.refs(copied, 0), Ok(1));
    assert_eq!(a.port_type(moved), Ok(1 << 17));
    assert!(src.is_range_free(second, GUEST_PAGE_SIZE));
    // A queued array is a snapshot, independent of later guest writes.
    assert!(src.write_u32(MEM, 0));

    assert_eq!(recv(&mut b, &mut dst, inbox), 94);
    assert_eq!(dst.read_u32(BUF + 4), Some(76));
    assert_eq!(dst.read_u32(BUF + 24), Some(3));
    for (off, count) in [(28, 4), (60, 1)] {
        assert_eq!(dst.read_u32(BUF + off + 8), Some(0x0211_0101));
        assert_eq!(dst.read_u32(BUF + off + 12), Some(count));
    }
    let array = dst.read_u64(BUF + 28).unwrap();
    let data = dst.read_u64(BUF + 44).unwrap();
    let other = dst.read_u64(BUF + 60).unwrap();
    assert_eq!(dst.read_u32(data), Some(0xdead_beef));
    for (i, name) in [known, 0, u32::MAX, known].into_iter().enumerate() {
        assert_eq!(dst.read_u32(array + i as u64 * 4), Some(name));
    }
    let remote = dst.read_u32(other).unwrap();
    assert_ne!(remote, moved);
    assert_eq!(b.refs(known, 0), Ok(3));
    assert_eq!(b.refs(remote, 0), Ok(1));
    assert_eq!(src.read_u32(MEM + 12), Some(copied));
    for (target, local, id) in [(known, copied, 95), (remote, moved, 96)] {
        assert_eq!(b.port_type(target), Ok(1 << 16));
        header(&mut dst, 19, target, 0, id);
        assert_eq!(send(&mut b, &mut dst, 24), 0);
        assert_eq!(recv(&mut a, &mut src, local), id);
    }
}

#[test]
fn ool_ports_failed_copyin_preserves_all_moves_and_deallocated_buffers() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let (mut a, mut b, dest, inbox) = ool_workers(&session);
    let mut src = vm();
    let first = a.allocate(1).unwrap();
    let second = a.allocate(1).unwrap();
    assert_eq!(a.insert(first, first, 20), 0);
    assert_eq!(a.insert(second, second, 20), 0);
    let baseline = a.stats().unwrap();
    src.map_anon_fixed(MEM, GUEST_PAGE_SIZE, 3, 3).unwrap();
    assert!(src.write_u32(MEM, first));
    assert!(src.write_u32(MEM + 4, second));
    assert!(src.write_u32(MEM + GUEST_PAGE_SIZE - 4, second));
    header(&mut src, 0x8000_0011, dest, 0, 97);
    assert!(src.write_u32(BUF + 24, 2));
    ool_ports(&mut src, 28, MEM, 1, 17, true);
    ool_ports(&mut src, 44, MEM + 4, u32::MAX, 17, false);
    assert_eq!(send(&mut a, &mut src, 60), 0x1000_000e);
    ool_ports(&mut src, 44, MEM + 4, 1, 22, false);
    assert_eq!(send(&mut a, &mut src, 60), 0x1000_000a);
    for (base, last, error) in [
        // Only one of the two names fits before the unmapped page.
        (MEM + GUEST_PAGE_SIZE - 4, 0, 0x1000_000c),
        (MEM + 4, 0xdead_beef, 0x1000_000a),
        (MEM + 4, first, 0x1000_000a), // already moved by the first array
        (MEM + 4, second, 0x1000_000a), // already moved in this array
    ] {
        assert!(src.write_u32(MEM + 8, last));
        ool_ports(&mut src, 44, base, 2, 17, false);
        assert_eq!(send(&mut a, &mut src, 60), error);
        assert_eq!(src.read_u32(MEM), Some(first));
        for name in [dest, first, second] {
            assert_eq!(a.refs(name, 0), Ok(1));
        }
        assert_eq!(b.peek_port(inbox), Ok(None));
        assert_eq!(a.stats().unwrap(), baseline);
    }
}

#[test]
fn ool_ports_empty_array_does_not_consume_the_following_send_once_right() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let (mut a, mut b, dest, inbox) = ool_workers(&session);
    let (mut src, mut dst) = (vm(), vm());
    let reply = a.allocate(1).unwrap();
    assert!(src.write_u32(BUF + 256, reply));
    header(&mut src, 0x8000_0013, dest, 0, 99);
    assert!(src.write_u32(BUF + 24, 2));
    ool_ports(&mut src, 28, MEM, 0, 20, false);
    ool_ports(&mut src, 44, BUF + 256, 1, 21, false);
    assert_eq!(send(&mut a, &mut src, 60), 0);
    assert_eq!(recv(&mut b, &mut dst, inbox), 99);
    assert_eq!(dst.read_u64(BUF + 28), Some(0));
    assert_eq!(dst.read_u32(BUF + 36), Some(0x0211_0101));
    assert_eq!(dst.read_u32(BUF + 40), Some(0));
    assert_eq!(dst.read_u32(BUF + 52), Some(0x0212_0101));
    let once = dst.read_u32(dst.read_u64(BUF + 44).unwrap()).unwrap();
    assert_eq!(b.port_type(once), Ok(1 << 18));
    header(&mut dst, 18, once, 0, 100);
    assert_eq!(send(&mut b, &mut dst, 24), 0);
    assert_eq!(send(&mut b, &mut dst, 24), 0x1000_0003);
    assert_eq!(recv(&mut a, &mut src, reply), 100);
}

#[test]
fn ool_ports_failed_copyout_reverts_coalesced_grants_and_destroys_moved_receivers() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let (mut a, mut b, dest, inbox) = ool_workers(&session);
    let (mut src, mut dst) = (vm(), vm());
    assert_eq!(b.insert(inbox, inbox, 20), 0);
    let baseline = a.stats().unwrap();
    let ports = [a.allocate(1).unwrap(), a.allocate(1).unwrap()];
    for (i, name) in [dest, dest, ports[0], ports[1]].into_iter().enumerate() {
        assert!(src.write_u32(BUF + 256 + i as u64 * 4, name));
    }
    header(&mut src, 0x8000_0013, dest, 0, 98);
    assert!(src.write_u32(BUF + 24, 2));
    ool_ports(&mut src, 28, BUF + 256, 2, 19, false);
    ool_ports(&mut src, 44, BUF + 264, 2, 16, false);
    assert_eq!(send(&mut a, &mut src, 60), 0);
    for name in ports {
        assert_eq!(a.port_type(name), Err(15));
    }
    assert_eq!(
        b.mach_msg(&mut dst, 0, 0, 0, 128, inbox, 0x102, 0),
        0x1000_4008
    );
    assert_eq!(b.refs(inbox, 0), Ok(1));
    assert_eq!(a.stats().unwrap(), baseline);
}

#[test]
fn direct_workers_use_inits_registered_server_when_bootstrap_is_cleared() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let connect = || Client::connect(session.connect().unwrap()).unwrap();
    let mut init = connect();
    init.claim_init().unwrap();
    let server = init.allocate(1).unwrap();
    let explicit = init.allocate(1).unwrap();
    assert_eq!(init.insert(server, server, 20), 0);
    assert_eq!(init.insert(explicit, explicit, 20), 0);
    assert_eq!(init.register_ports([server, 0, 0]), 0);
    init.set_bootstrap(explicit).unwrap();
    let first = connect();
    init.set_bootstrap(0).unwrap();
    assert_eq!(init.bootstrap(), Ok(0));
    let second = connect();

    // Confirm the destination in init's namespace, since port names are local.
    let mut m = vm();
    for (mut worker, expected) in [(first, explicit), (second, server)] {
        assert_eq!(worker.registered_port(0), Ok(0));
        let dest = worker.bootstrap().unwrap();
        assert_eq!(worker.port_type(dest), Ok(1 << 16));
        header(&mut m, 19, dest, 0, 93);
        assert_eq!(send(&mut worker, &mut m, 24), 0);
        assert_eq!(recv(&mut init, &mut m, expected), 93);
    }
}

#[test]
fn remote_peek_tracks_the_oldest_port_set_message_without_dequeuing() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let mut c = Client::connect(session.connect().unwrap()).unwrap();
    let mut m = vm();
    let a = c.allocate(1).unwrap();
    let b = c.allocate(1).unwrap();
    let set = c.allocate(3).unwrap();
    assert_eq!(c.member(a, set, -22), 0);
    assert_eq!(c.member(b, set, -22), 0);
    assert_eq!(c.peek_port(0), Err(0x10004002));
    assert_eq!(c.peek_port(set), Ok(None));
    assert_eq!(c.ready_port(set), Ok(0));
    let baseline = c.stats().unwrap().messages;

    header(&mut m, 20, b, 0, 42);
    assert_eq!(send(&mut c, &mut m, 32), 0);
    header(&mut m, 20, a, 0, 43);
    assert_eq!(send(&mut c, &mut m, 24), 0);
    assert_eq!(c.peek_port(a), Ok(Some((a, 24))));
    assert_eq!(c.peek_port(set), Ok(Some((b, 32))));
    assert_eq!(c.ready_port(set), Ok(b));
    assert!(m.write_u32(BUF + 12, 0));
    assert_eq!(c.mach_msg(&mut m, 0, 0, BUF, 16, set, 0x106, 0), 0x10004004);
    assert_eq!(m.read_u32(BUF + 4), Some(32));
    assert_eq!(m.read_u32(BUF + 12), Some(0));
    // MACH_RCV_LARGE_IDENTITY (0x8) reports the member name at msgh_local_port.
    assert_eq!(c.mach_msg(&mut m, 0, 0, BUF, 16, set, 0x10e, 0), 0x10004004);
    assert_eq!(m.read_u32(BUF + 4), Some(32));
    assert_eq!(m.read_u32(BUF + 12), Some(b));
    assert_eq!(c.peek_port(set), Ok(Some((b, 32))));
    assert_eq!(c.stats().unwrap().messages, baseline + 2);
    assert_eq!(recv(&mut c, &mut m, b), 42);
    assert_eq!(m.read_u32(BUF + 12), Some(b));
    assert_eq!(c.peek_port(set), Ok(Some((a, 24))));

    // Without MACH_RCV_LARGE, a short receive discards the message.
    assert_eq!(c.mach_msg(&mut m, 0, 0, BUF, 8, set, 0x102, 0), 0x10004004);
    assert_eq!(c.peek_port(set), Ok(None));
    assert_eq!(
        c.mach_msg(&mut m, 0, 0, BUF, 512, set, 0x102, 0),
        0x10004003
    );
    assert_eq!(c.stats().unwrap().messages, baseline);
}

#[test]
fn rights_rollback_receive_transfer_and_queue_limits() {
    let mut c = Client::default();
    let baseline = c.stats().unwrap();
    let mut m = vm();
    let dest = c.allocate(1).unwrap();
    let p = c.allocate(1).unwrap();
    assert_eq!(c.insert(p, p, 20), 0);
    header(&mut m, 0x80000014, dest, 0, 9);
    m.write_u32(BUF + 24, 2);
    m.write_u32(BUF + 28, p);
    m.write_u32(BUF + 36, 17 << 16);
    m.write_u32(BUF + 40, p);
    m.write_u32(BUF + 48, 17 << 16);
    assert_eq!(send(&mut c, &mut m, 52), 0x1000000a);
    assert_eq!(c.refs(p, 0), Ok(1));
    assert_eq!(c.set_qlimit(dest, 1), 0);
    m.write_u32(BUF + 48, 16 << 16);
    assert_eq!(send(&mut c, &mut m, 52), 0);
    assert_eq!(c.port_type(p), Err(15));
    assert_eq!(send(&mut c, &mut m, 52), 0x10000004);
    assert_eq!(
        c.mach_msg(&mut m, 0, 0, BUF, 32, dest, 0x106, 0),
        0x10004004
    );
    assert_eq!(m.read_u32(BUF + 4), Some(52));
    assert_eq!(recv(&mut c, &mut m, dest), 9);
    let n = m.read_u32(BUF + 28).unwrap();
    assert_eq!(m.read_u32(BUF + 40), Some(n));
    assert_eq!(c.port_type(n), Ok(3 << 16));
    assert_eq!(c.destroy(n), 0);
    assert_eq!(c.destroy(dest), 0);
    assert_eq!(c.stats().unwrap(), baseline);
}
#[test]
fn copyout_fault_drops_in_flight_receivers_and_releases_rights() {
    let mut c = Client::default();
    let mut m = vm();
    let dest = c.allocate(1).unwrap();
    let reply = c.allocate(1).unwrap();
    let before = c.stats().unwrap();
    let port = c.allocate(1).unwrap();
    header(&mut m, 0x80001414, dest, reply, 42);
    m.write_u32(BUF + 24, 1);
    m.write_u32(BUF + 28, port);
    m.write_u32(BUF + 36, 16 << 16);
    assert_eq!(send(&mut c, &mut m, 40), 0);
    assert_eq!(c.mach_msg(&mut m, 0, 0, 0, 128, dest, 0x102, 0), 0x10004008);
    assert_eq!(c.refs(reply, 0), Ok(0));
    assert_eq!(c.stats().unwrap(), before);
}

#[test]
fn replacing_and_cancelling_a_dead_name_request_returns_the_previous_once_right() {
    let mut c = Client::default();
    let mut m = vm();
    let port = c.allocate(1).unwrap();
    let notify = c.allocate(1).unwrap();
    assert_eq!(c.insert(port, port, 20), 0);
    assert_eq!(c.request_dead_name(port, notify, 21), Ok(0));
    let old = c.request_dead_name(port, notify, 21).unwrap();
    assert_eq!(c.port_type(old), Ok(1 << 18));
    assert_eq!(c.deallocate(old), 0);
    assert_eq!(recv(&mut c, &mut m, notify), 71);
    let cancelled = c.request_dead_name(port, 0, 0).unwrap();
    assert_eq!(c.port_type(cancelled), Ok(1 << 18));
    assert_eq!(c.modify(port, 1, -1), 0);
    assert_eq!(c.refs(port, 4), Ok(1));
    assert_eq!(c.request_dead_name(port, cancelled, 18), Ok(0));
    assert_eq!(c.refs(port, 4), Ok(2));
    assert_eq!(c.port_type(cancelled), Err(15));
    assert_eq!(recv(&mut c, &mut m, notify), 72);
    assert_eq!(m.read_u32(BUF + 32), Some(port));
}

#[test]
fn semaphore_send_right_wakes_a_waiter_and_destruction_terminates_a_wait() {
    let session = Session::start(env!("CARGO_BIN_EXE_wsm-sessiond")).unwrap();
    let connect = || Client::connect(session.connect().unwrap()).unwrap();
    let (mut a, mut b) = (connect(), connect());
    let mut m = vm();
    let sem = a.semaphore_create(0, 0).unwrap();
    let inbox = b.allocate(1).unwrap();
    assert_eq!(b.publish("semaphore_receiver", inbox), 0);
    let dest = a.lookup("semaphore_receiver").unwrap();
    header(&mut m, 0x80000013, dest, 0, 99);
    m.write_u32(BUF + 24, 1);
    m.write_u32(BUF + 28, sem);
    m.write_u32(BUF + 36, 19 << 16);
    assert_eq!(send(&mut a, &mut m, 40), 0);
    assert_eq!(recv(&mut b, &mut m, inbox), 99);
    let remote = m.read_u32(BUF + 28).unwrap();
    for broadcast in [false, true] {
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| b.semaphore(-38, &[remote as u64, 10, 0]));
            until("semaphore receive waiter", || a.stats().unwrap().waiters == 1);
            if broadcast {
                assert_eq!(a.semaphore(-34, &[sem as u64]), 0);
            } else {
                assert_eq!(a.semaphore(-33, &[sem as u64]), 0);
            }
            assert_eq!(waiter.join().unwrap(), 0);
        });
    }
    std::thread::scope(|scope| {
        let waiter = scope.spawn(|| b.semaphore(-38, &[remote as u64, 10, 0]));
        until("callback receive waiter", || a.stats().unwrap().waiters == 1);
        assert_eq!(a.semaphore_destroy(sem), 0);
        assert_eq!(waiter.join().unwrap(), 37);
    });
    assert_eq!(b.port_type(remote), Ok(1 << 20));
}
