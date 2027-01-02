//! Exercise ARM64 pthread and workqueue entry points through actual SVCs.
mod support;

use support::{Fixture, trap};
use wsm::runtime::{DarwinProcess, MACH_PORT_THREAD_SELF};
use wsm::vm::{GUEST_PAGE_SIZE, PROT_EXEC, PROT_READ, PROT_WRITE};

const SVC: u32 = 0xd4001001;
const BRK: u32 = 0xd4200000;

fn mov(reg: u32, n: u32) -> u32 {
    0xd2800000 | (n << 5) | reg
}

fn code(p: &mut DarwinProcess, insns: &[u32]) -> u64 {
    let addr =
        p.vm.map_anon(0, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC, false)
            .unwrap();
    let bytes = insns
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .collect::<Vec<_>>();
    assert!(p.vm.write_bytes_force(addr, &bytes));
    addr
}

fn register(p: &mut DarwinProcess, start: u64) {
    let data = p.ctx.sp - 512;
    assert!(p.vm.guest_write_bytes(data, &[0; 60]));
    assert!(p.vm.write_u64(data, 60));
    assert!(p.vm.write_u32(data + 24, 256));
    assert!(p.vm.write_u32(data + 32, 24));
    let result = trap(p, 366, &[start, start, GUEST_PAGE_SIZE, data, 60, 160]);
    assert_eq!(result & 0x4000_001e, 0x4000_001e);
    assert_eq!(p.vm.read_u64(data), Some(56));
}

#[test]
fn registration_authenticates_arm64e_thread_entries() {
    use wsm::commpage::HostClock;
    use wsm::dynarmic::{DynarmicCpu, StepExit};

    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let start = p.loaded.entry_pc;
    p.ctx.pc = code(&mut p, &[0xdac1_23e0]); // paciza x0
    p.ctx.x[0] = start;
    let clock = HostClock::new();
    let mut cpu = DynarmicCpu::new(&mut p.vm, &clock, 0).unwrap();
    assert!(matches!(
        cpu.step_one(&mut p.vm, &clock, &mut p.ctx),
        StepExit::Halted { .. }
    ));
    drop(cpu);
    let signed = p.ctx.x[0];
    assert_ne!(signed, start);
    let invalid = start
        | if signed ^ start == (1 << 48) {
            1 << 49
        } else {
            1 << 48
        };
    assert_eq!(
        trap(&mut p, 366, &[signed, invalid, GUEST_PAGE_SIZE, 0, 0]),
        22
    );
    register(&mut p, signed);
}

#[test]
fn native_fp16_conversion_executes_following_instructions() {
    let fixture = Fixture::new();
    let mut p = fixture.spawn("/").unwrap();
    let data = p.ctx.sp - 128;
    assert!(p.vm.write_u64(data + 16, data + 48));
    assert!(p.vm.write_u64(data + 24, 42));
    assert!(p.vm.write_u32(data + 64, 0));
    p.ctx.x[19] = data;
    p.ctx.x[22] = 256;
    p.ctx.pc = code(
        &mut p,
        &[
            0x9ee3_02c0, // ucvtf h0, x22
            0xa941_2269, // ldp x9, x8, [x19, #16]
            0x7d00_2120, // str h0, [x9, #16]
            0xaa08_03e0, // mov x0, x8
            mov(16, 1),
            SVC,
        ],
    );
    assert_eq!(p.run().unwrap(), 42);
    assert_eq!(p.vm.read_u32(data + 64), Some(0x5c00));
}

#[test]
fn appkit_scroll_work_interval_lifecycle() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let params = p.ctx.sp - 128;
    let sample = params + 16;
    // Language Chooser on 26C62 sends CREATE2 with just WORK_INTERVAL_TYPE_CA_CLIENT.
    assert!(p.vm.guest_write_bytes(params, &[0; 56]));
    assert!(p.vm.write_u32(params + 12, 0x3000_0000));
    let create = [4, 0, params, 16];
    let before = p.ipc.stats().unwrap().ports;
    assert_eq!(trap(&mut p, 499, &create), 0);
    let id = p.vm.read_u64(params).unwrap();
    assert_ne!(id, 0);
    assert_eq!(p.vm.read_u32(params + 8), Some(0)); // no join port
    assert_eq!(p.vm.read_u32(params + 12), Some(0x3000_0000));
    assert_eq!(trap(&mut p, 499, &create), 37); // EALREADY
    assert_eq!(trap(&mut p, 499, &[3, id, sample, 39]), 22);
    assert_eq!(trap(&mut p, 499, &[3, id, 1, 40]), 14);
    assert_eq!(trap(&mut p, 499, &[2, id + 1, 0, 0]), 22);
    assert_eq!(trap(&mut p, 499, &[3, id, sample, 40]), 0);
    assert_eq!(trap(&mut p, 499, &[2, id, 0, 0]), 0);
    assert_eq!(trap(&mut p, 499, &create), 0);
    assert_ne!(p.vm.read_u64(params), Some(id));
    assert_eq!(trap(&mut p, 499, &[3, id, sample, 40]), 22);
    assert_eq!(trap(&mut p, 499, &[2, id, 0, 0]), 22);
    assert_eq!(trap(&mut p, 499, &[5, 0, 0, 0]), 0);
    assert_eq!(p.ipc.stats().unwrap().ports, before);
}

#[test]
fn rejected_work_interval_creation_leaves_the_thread_available() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let params =
        p.vm.map_anon(0, GUEST_PAGE_SIZE, PROT_READ | PROT_WRITE, false)
            .unwrap();
    let create = [4, 0, params, 16];
    assert_eq!(trap(&mut p, 499, &[4, 0, params, 15]), 22);
    assert_eq!(trap(&mut p, 499, &[4, 1, params, 16]), 22);
    assert_eq!(trap(&mut p, 499, &[4, 0, 0, 16]), 22);
    assert!(p.vm.write_u32(params + 12, 0x2000_0001));
    assert_eq!(trap(&mut p, 499, &create), 45); // joinable render server
    assert!(p.vm.write_u32(params + 12, 0x3000_0000));
    p.vm.protect(params, GUEST_PAGE_SIZE, PROT_READ).unwrap();
    assert_eq!(trap(&mut p, 499, &create), 14); // copyout failed
    assert_eq!(p.vm.read_u64(params), Some(0));
    p.vm.protect(params, GUEST_PAGE_SIZE, PROT_READ | PROT_WRITE)
        .unwrap();
    assert_eq!(trap(&mut p, 499, &create), 0);
}

#[test]
fn ca_client_interval_is_exclusive_until_its_thread_exits() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let params = p.ctx.sp - 128;
    assert!(p.vm.guest_write_bytes(params, &[0; 16]));
    assert!(p.vm.write_u32(params + 12, 0x3000_0000));
    let worker = code(
        &mut p,
        &[
            0xaa0103f3, // mov x19,x1 (thread port)
            0xaa0303e2, // mov x2,x3 (params)
            mov(0, 4),
            mov(1, 0),
            mov(3, 16),
            mov(16, 499),
            SVC, // CREATE2, then yield to the main thread
            mov(0, 0),
            mov(1, 0),
            0xaa1303e2, // mov x2,x19
            mov(3, 0),
            mov(16, 361),
            SVC, // terminate without explicitly destroying the interval
            BRK,
        ],
    );
    register(&mut p, worker);
    p.ctx.pc = code(
        &mut p,
        &[
            SVC,        // bsdthread_create
            0xaa0103e2, // mov x2,x1 (params)
            mov(0, 4),
            mov(1, 0),
            mov(3, 16),
            mov(16, 499),
            SVC, // competing CREATE2
            mov(16, 1),
            SVC,
        ],
    );
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0, params, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 37); // EALREADY
    let worker_id = p.vm.read_u64(params).unwrap();
    assert_ne!(worker_id, 0);
    assert_eq!(trap(&mut p, 499, &[4, 0, params, 16]), 0);
    assert_ne!(p.vm.read_u64(params), Some(worker_id));
}

#[test]
fn custom_stack_tls_identity_and_termination() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let start = code(
        &mut p,
        &[
            0xf9000060, // str x0,[x3]
            0xf9000461, // str x1,[x3,#8]
            0xf9000862, // str x2,[x3,#16]
            0xf9000c65, // str x5,[x3,#24]
            0xd53bd069, // mrs x9,tpidrro_el0
            0xf9001069, // str x9,[x3,#32]
            0x910003e9, // mov x9,sp
            0xf9001469, // str x9,[x3,#40]
            mov(16, 372),
            SVC,
            0xf9001860, // str x0,[x3,#48]
            0x92800350, // mov x16,#-27
            SVC,
            0xf9001c60, // str x0,[x3,#56]
            0xaa0103e2, // mov x2,x1
            mov(0, 0),
            mov(1, 0),
            mov(3, 0),
            mov(16, 361),
            SVC,
            BRK,
        ],
    );
    register(&mut p, start);
    let main = code(
        &mut p,
        &[SVC, mov(16, 372), SVC, mov(16, 372), SVC, mov(16, 1), SVC],
    );
    let stack =
        p.vm.map_anon(0, 2 * GUEST_PAGE_SIZE, PROT_READ | PROT_WRITE, false)
            .unwrap();
    let pthread = stack + GUEST_PAGE_SIZE;
    let output = pthread + 1024;
    let before = p.ipc.stats().unwrap();
    p.ctx.pc = main;
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, output, pthread, pthread, 0x0100_0000]);
    p.ctx.tpidrro_el0 = 0x9988;
    assert_eq!(p.run().unwrap(), 1);
    assert_eq!(p.ctx.tpidrro_el0, 0x9988);
    let read = |offset| p.vm.read_u64(output + offset).unwrap();
    let port = read(8);
    assert_ne!(port, MACH_PORT_THREAD_SELF as u64);
    assert_ne!(port, 0);
    assert_eq!(p.vm.read_u64(pthread + 256 + 24), Some(port));
    assert_eq!(read(0), pthread);
    assert_eq!(read(16), 0x1234);
    assert_eq!(read(24), 0x1100_0000);
    assert_eq!(read(32), pthread + 256);
    assert_eq!(read(40), pthread);
    assert_eq!(read(48), 2);
    assert_eq!(read(56), port);
    assert_eq!(p.ipc.stats().unwrap(), before);
}

#[test]
fn workqueue_reuses_a_parked_worker_and_its_stack() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let output = 0x7_0000_0000;
    p.vm.map_anon_fixed(
        output,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();
    let worker = code(
        &mut p,
        &[
            0xd2c000e9, // movz x9,#7,lsl #32
            0xf9000120, // str x0,[x9]
            0xf9000521, // str x1,[x9,#8]
            0xf9000922, // str x2,[x9,#16]
            0xf9000d24, // str x4,[x9,#24]
            mov(0, 4),
            mov(16, 368),
            SVC,
            BRK,
        ],
    );
    register(&mut p, worker);
    assert_eq!(trap(&mut p, 367, &[]), 0);
    let before = p.ipc.stats().unwrap().ports;
    let mut first = None;
    for (op, expected) in [(0x20, 0x244004), (0x30, 0x1264004)] {
        assert_eq!(trap(&mut p, 368, &[op, 0, 1, 0x800]), 0);
        assert_eq!(p.ipc.stats().unwrap().ports, before + 1);
        let pthread = p.vm.read_u64(output).unwrap();
        let port = p.vm.read_u64(output + 8).unwrap();
        assert_ne!(port, 0);
        assert_eq!(*first.get_or_insert((pthread, port)), (pthread, port));
        assert_eq!(p.vm.read_u64(output + 16), Some(pthread - 512 * 1024));
        assert_eq!(p.vm.read_u64(output + 24), Some(expected));
    }
}

#[test]
fn direct_event_delivery_supplies_kevent_and_workloop_id() {
    for (syscall, queue, flags, ret, manager) in [
        (374, u64::MAX, 0x23, 0x40, false),
        (374, u64::MAX, 0x23, 0x40, true),
        (375, 91, 0x403, 0x100, false),
    ] {
        let f = Fixture::new();
        let mut p = f.spawn("/").unwrap();
        let output = 0x7_0000_0000;
        p.vm.map_anon_fixed(
            output,
            GUEST_PAGE_SIZE,
            PROT_READ | PROT_WRITE,
            PROT_READ | PROT_WRITE,
        )
        .unwrap();
        let worker = code(
            &mut p,
            &[
                0xd2c000e9, // movz x9,#7,lsl #32
                0xf940006a, // ldr x10,[x3]
                0xf900012a, // str x10,[x9]
                0xf9000524, // str x4,[x9,#8]
                0xf9000925, // str x5,[x9,#16]
                0xf85f806a, // ldur x10,[x3,#-8]
                0xf9000d2a, // str x10,[x9,#24]
                mov(0, ret),
                mov(1, 0),
                mov(2, 0),
                mov(16, 368),
                SVC,
                BRK,
            ],
        );
        register(&mut p, worker);
        assert_eq!(trap(&mut p, 367, &[]), 0);
        let event = p.ctx.sp - 256;
        assert!(p.vm.guest_write_bytes(event, &[0; 72]));
        assert!(p.vm.write_u64(event, 987));
        if manager {
            // libdispatch registers the manager wakeup once. Later pokes
            // carry NOTE_TRIGGER but no priority of their own.
            assert!(p.vm.write_u32(event + 8, 0x0021_fff6)); // ADD | CLEAR
            assert!(p.vm.write_u32(event + 12, 0x0200_0000));
            assert_eq!(
                trap(&mut p, syscall, &[queue, event, 1, 0, 0, 0, 0, flags]),
                0
            );
            assert_eq!(p.vm.read_u64(output), Some(0));
            assert!(p.vm.write_u32(event + 8, 0xfff6));
            assert!(p.vm.write_u32(event + 12, 0));
        } else {
            assert!(p.vm.write_u32(event + 8, 0x0011_fff6)); // EV_ADD | EV_ONESHOT, EVFILT_USER
        }
        assert!(p.vm.write_u32(event + 24, 0x0100_0000));
        assert_eq!(
            trap(&mut p, syscall, &[queue, event, 1, 0, 0, 0, 0, flags]),
            0
        );
        assert_eq!(p.vm.read_u64(output), Some(987));
        let worker_flags = p.vm.read_u64(output + 8).unwrap();
        assert_ne!(worker_flags & 0x80000, 0);
        assert_eq!(worker_flags & 0x100000 != 0, manager);
        assert_eq!(worker_flags & 0x4000 != 0, !manager);
        assert_eq!(p.vm.read_u64(output + 16), Some(1));
        if syscall == 375 {
            assert_ne!(worker_flags & 0x400000, 0);
            assert_eq!(p.vm.read_u64(output + 24), Some(queue));
        }
    }
}

#[test]
fn workloop_sync_wait_blocks_until_matching_wake() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let event = p.ctx.sp - 1024;
    assert!(p.vm.guest_write_bytes(event, &[0; 256]));
    for (offset, flags, op) in [(0, 9, 4), (72, 6, 0x28)] {
        assert!(p.vm.write_u64(event + offset, 0x1703));
        assert!(p.vm.write_u32(event + offset + 8, flags << 16 | 0xffef));
        assert!(p.vm.write_u32(event + offset + 24, op));
    }
    let start = code(
        &mut p,
        &[
            0xaa0303e8, // mov x8,x3
            mov(0, 91),
            0xaa0803e1, // mov x1,x8
            mov(2, 1),
            mov(3, 0),
            mov(4, 0),
            mov(7, 0x403),
            mov(16, 375),
            SVC,
            mov(9, 1),
            0xf9006109, // str x9,[x8,#192]
            mov(16, 372),
            SVC,
            BRK,
        ],
    );
    register(&mut p, start);
    p.ctx.pc = code(
        &mut p,
        &[
            SVC,
            mov(16, 372),
            SVC,        // a runnable child would set the word here
            0xf940610a, // ldr x10,[x8,#192]
            mov(0, 91),
            0x91012101, // add x1,x8,#72
            mov(2, 1),
            mov(3, 0),
            mov(4, 0),
            mov(7, 0x403),
            mov(16, 375),
            SVC,
            0xaa0a03e0, // mov x0,x10
            mov(16, 1),
            SVC,
        ],
    );
    p.ctx.x[8] = event;
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, event, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 0);
    assert_eq!(p.vm.read_u64(event + 192), Some(1));
}

#[test]
fn workloop_retains_early_wake_across_owner_updates() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let event = p.ctx.sp - 256;
    assert!(p.vm.guest_write_bytes(event, &[0; 72]));
    assert!(p.vm.write_u64(event, 0x1703));
    assert!(p.vm.write_u32(event + 8, 0x0009_ffef));
    // Match libdispatch's speculative wake then ownership refresh.
    assert!(p.vm.write_u64(event + 48, event + 80));
    assert!(p.vm.write_u64(event + 80, 0x1703));
    assert!(p.vm.write_u64(event + 56, 2));
    assert!(p.vm.write_u64(event + 64, 0x1702));
    assert!(p.vm.write_u32(event + 24, 0x188));
    let args = [91, event, 1, 0, 0, 0, 0, 0x403];
    assert_eq!(trap(&mut p, 375, &args), 0);
    assert!(p.vm.write_u64(event + 56, 0));
    assert!(p.vm.write_u32(event + 24, 0x88));
    assert_eq!(trap(&mut p, 375, &args), 0);
    assert!(p.vm.write_u32(event + 24, 4));
    assert_eq!(trap(&mut p, 375, &args), 0);
    // A serviced waiter removes its knote with EV_DELETE|NOTE_WL_SYNC_WAKE.
    assert!(p.vm.write_u32(event + 8, 0x0006_ffef));
    assert!(p.vm.write_u32(event + 24, 0x28));
    assert_eq!(trap(&mut p, 375, &args), 0);
}

#[test]
fn scheduler_preempts_a_thread_without_syscalls() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let word = p.ctx.sp - 256;
    assert!(p.vm.write_u64(word, 0));
    let start = code(
        &mut p,
        &[
            mov(9, 1),
            0xd2a0040a, // movz x10,#32,lsl #16
            0xf100054a, // subs x10,x10,#1
            0x54ffffe1, // b.ne .-4
            0xf9000069, // str x9,[x3]
            mov(16, 372),
            SVC,
            BRK,
        ],
    );
    register(&mut p, start);
    // The child runs first. Its spin loop exceeds a single scheduling quantum.
    // An unbounded run would leave a 1 visible when the parent next executes.
    p.ctx.pc = code(&mut p, &[SVC, 0xf9400100, mov(16, 1), SVC]); // ldr x0,[x8]
    p.ctx.x[8] = word;
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, word, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 0);
}

#[test]
fn mach_timedwait_allows_sibling_to_signal() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let sem = u64::from(p.ipc.semaphore_create(0, 0).unwrap());
    let start = code(
        &mut p,
        &[
            mov(16, 372),
            SVC,        // yield to parent first
            0xaa0303e0, // mov x0,x3
            0x92800410, // mov x16,#-33 (semaphore_signal)
            SVC,
            0xaa0103e2, // mov x2,x1
            mov(0, 0),
            mov(1, 0),
            mov(3, 0),
            mov(16, 361),
            SVC,
            BRK,
        ],
    );
    register(&mut p, start);
    p.ctx.pc = code(
        &mut p,
        &[
            SVC,
            0xaa0803e0, // mov x0,x8
            mov(1, 1),
            mov(2, 0),
            0x928004b0, // mov x16,#-38 (semaphore_timedwait)
            SVC,
            mov(16, 1),
            SVC,
        ],
    );
    p.ctx.x[8] = sem;
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, sem, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 0);
    assert_eq!(p.ipc.semaphore(-38, &[sem, 0, 0]), 49);
}

#[test]
fn invalid_registration_and_failed_create_do_not_leak_thread_ports() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let start = p.loaded.entry_pc;
    assert_eq!(trap(&mut p, 360, &[1, 0, 0, 0, 0]), 22);
    assert_eq!(trap(&mut p, 366, &[start, start, 4096, 1, 56]), 14);
    register(&mut p, start);
    let before = p.ipc.stats().unwrap();
    assert_eq!(trap(&mut p, 360, &[1, 0, 0x1234, 0x1234, 0x0100_0000]), 14);
    assert_eq!(p.ipc.stats().unwrap(), before);
    assert_eq!(trap(&mut p, 368, &[0x20, 0, 1, 0x800]), 22);
    assert_eq!(trap(&mut p, 367, &[]), 0);
    assert_eq!(trap(&mut p, 368, &[0x20, 0, u32::MAX.into(), 0x800]), 35);
}

#[test]
fn combined_mach_send_and_receive_retries_only_the_receive() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let request = p.ipc.allocate(1).unwrap();
    let reply = p.ipc.allocate(1).unwrap();
    let buf = p.ctx.sp - 1024;
    for (base, port, id) in [(buf, request, 71), (buf + 256, reply, 72)] {
        assert_eq!(p.ipc.insert(port, port, 20), 0);
        assert!(p.vm.guest_write_bytes(base, &[0; 24]));
        assert!(p.vm.write_u32(base, 19));
        assert!(p.vm.write_u32(base + 8, port));
        assert!(p.vm.write_u32(base + 20, id));
    }
    let start = code(
        &mut p,
        &[
            mov(16, 372),
            SVC,        // let the parent issue the request
            0xaa0303e0, // mov x0,x3
            mov(1, 1),
            mov(2, 24),
            0x928003d0, // mov x16,#-31
            SVC,
            mov(0, 0),
            mov(1, 0),
            mov(2, 0),
            mov(3, 0),
            mov(16, 361),
            SVC,
            BRK,
        ],
    );
    register(&mut p, start);
    p.ctx.pc = code(
        &mut p,
        &[
            SVC,
            0xaa0803e0, // mov x0,x8
            mov(1, 0x103),
            mov(2, 24),
            mov(3, 128),
            0xaa0903e4, // mov x4,x9
            mov(5, 1000),
            0x928003d0, // mov x16,#-31
            SVC,
            mov(16, 1),
            SVC,
        ],
    );
    p.ctx.x[8] = buf;
    p.ctx.x[9] = reply.into();
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, buf + 256, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 0);
    assert_eq!(p.vm.read_u32(buf + 20), Some(72));
    assert_eq!(
        p.ipc.mach_msg(&mut p.vm, 0, 0, buf, 128, request, 0x102, 0),
        0
    );
    assert_eq!(p.vm.read_u32(buf + 20), Some(71));
    assert_eq!(p.ipc.ready_port(request), Ok(0));
}

#[test]
fn mach_self_suspend_requires_a_resume_for_each_hold() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let buf = p.ctx.sp - 1024;
    // The child suspends itself. The parent adds a second hold, releases
    // both in turn, then tries an extra resume during an unrelated wait.
    let ids = [3605, 3605, 3606, 3606, 3606];
    for (i, id) in ids.into_iter().enumerate() {
        let msg = buf + 64 * i as u64;
        for (j, word) in [0x1513, 24, 0, 0x9003, 0, id].into_iter().enumerate() {
            assert!(p.vm.write_u32(msg + 4 * j as u64, word));
        }
    }
    // x8 holds the shared buffer, x9 the child's actual Mach thread port.
    let rpc = |i: u32| {
        [
            0x91000100 | ((64 * i) << 10), // add x0,x8,#offset
            0xb9000809,                    // str w9,[x0,#8]
            mov(1, 0x113),                 // send + receive, bounded on error
            mov(2, 24),
            mov(3, 64),
            mov(4, 0x9003),
            mov(5, 0),
            0x928003d0, // mov x16,#-31 (mach_msg)
            SVC,
        ]
    };
    assert!(p.vm.write_u64(buf + 320, u64::MAX));
    let mut child = vec![
        0xaa0303e8, // mov x8,x3
        0xaa0103e9, // mov x9,x1
    ];
    child.extend(rpc(0));
    child.extend([
        0xf900a100, // str x0,[x8,#320] only after the final resume
        mov(0, 0),
        mov(16, 410), // sigsuspend keeps the thread alive for the extra resume
        SVC,
        BRK,
    ]);
    let start = code(&mut p, &child);
    register(&mut p, start);
    let mut parent = vec![
        SVC,        // bsdthread_create runs the child first
        0xf9408c09, // ldr x9,[x0,#280] (TSD thread port)
        mov(16, 372),
        SVC, // give the child a chance to run if its self-suspend failed
    ];
    for i in 1..=4 {
        parent.push(0xf940a10a); // ldr x10,[x8,#320]
        parent.push(0xf900a10a | (i << 10)); // str x10,[x8,#320 + 8*i]
        parent.extend(rpc(i));
    }
    parent.extend([mov(16, 1), SVC]);
    p.ctx.pc = code(&mut p, &parent);
    p.ctx.x[8] = buf;
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, buf, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 0);
    for (i, id) in ids.into_iter().enumerate() {
        let msg = buf + 64 * i as u64;
        assert_eq!(p.vm.read_u32(msg + 20), Some(id + 100));
        let expected = if i == 4 { 5 } else { 0 }; // KERN_FAILURE on underflow
        assert_eq!(p.vm.read_u32(msg + 32), Some(expected));
    }
    for (i, observed) in [u64::MAX, u64::MAX, u64::MAX, 0].into_iter().enumerate() {
        assert_eq!(p.vm.read_u64(buf + 328 + 8 * i as u64), Some(observed));
    }
}

#[test]
fn suspended_thread_resumes_on_targeted_signal() {
    interrupt_thread_wait(410);
}

#[test]
fn empty_select_resumes_on_targeted_signal() {
    interrupt_thread_wait(93);
}

fn interrupt_thread_wait(syscall: u32) {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let start = code(
        &mut p,
        &[
            mov(0, 0),
            mov(4, 0), // null select timeout, nfds = 0
            mov(16, syscall),
            SVC,
            0xf9000060, // str x0,[x3]
            mov(16, 372),
            SVC,
            BRK,
        ],
    );
    register(&mut p, start);
    let word = p.ctx.sp - 256;
    assert!(p.vm.write_u64(word, 0));
    p.ctx.pc = code(
        &mut p,
        &[
            SVC,
            0xf9408c00, // ldr x0,[x0,#280] (TSD thread port)
            mov(1, 30),
            mov(16, 328),
            SVC,
            0xf9400100, // ldr x0,[x8]
            mov(16, 1),
            SVC,
        ],
    );
    p.ctx.x[8] = word;
    p.ctx.x[16] = 360;
    p.ctx.x[..5].copy_from_slice(&[0x1234, word, GUEST_PAGE_SIZE, 0, 0]);
    assert_eq!(p.run().unwrap(), 4); // EINTR
}

#[test]
fn semwait_timeout_signals_companion_exactly_once() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let wait = u64::from(p.ipc.semaphore_create(0, 0).unwrap());
    let companion = u64::from(p.ipc.semaphore_create(0, 0).unwrap());
    assert_eq!(
        trap(&mut p, 423, &[wait, companion, 1, 1, 0, 5_000_000]),
        60
    );
    assert_eq!(trap(&mut p, 334, &[companion, 0, 1, 1, 0, 0]), 0);
    assert_eq!(trap(&mut p, 334, &[companion, 0, 1, 1, 0, 0]), 60);
}

#[test]
fn ulock_timeout_and_mismatched_values() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let word = p.ctx.sp - 256;
    assert!(p.vm.write_u64(word, 0));
    assert_eq!(trap(&mut p, 515, &[1, word, 1, 0]), 0);
    assert_eq!(trap(&mut p, 515, &[1, word, 0, 500]), 60);
    assert_eq!(trap(&mut p, 544, &[0x0100_0004, word, 0, 1000]), -60);
}

#[test]
fn psynch_cvwait_direct_and_indirect_timeout() {
    let f = Fixture::new();
    let mut p = f.spawn("/").unwrap();
    let cv = p.ctx.sp - 256;
    assert_eq!(
        trap(&mut p, 305, &[cv, 0x1_00000100, 0, 0, 0, 0xa0, 0, 500_000]),
        60
    );
    assert_eq!(
        trap(
            &mut p,
            0,
            &[305, cv, 0x100_00000200, 0, 0, 0, 0xa0, 0, 500_000]
        ),
        60
    );
}
