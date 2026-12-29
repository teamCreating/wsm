//! Run the same release binary several times on an idle host. No timing assertions.
//! cargo test --release --test dynarmic_perf -- --ignored --nocapture
#![cfg(all(windows, target_arch = "x86_64"))]

use std::time::Instant;
use wsm::commpage::HostClock;
use wsm::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
use wsm::vm::{GUEST_PAGE_SIZE, PROT_EXEC, PROT_READ, PROT_WRITE, VmSpace};

const PC: u64 = 0x1_8000_0000;
const DATA: u64 = PC + GUEST_PAGE_SIZE;
const SVC: u32 = 0xd400_1001;

fn measure(name: &str, iterations: u64, mut run: impl FnMut()) {
    run();
    let mut samples = [0.; 11];
    for sample in &mut samples {
        let start = Instant::now();
        run();
        *sample = start.elapsed().as_secs_f64() * 1e9 / iterations as f64;
    }
    samples.sort_unstable_by(f64::total_cmp);
    eprintln!("{name}: {:.3} ns/iteration", samples[samples.len() / 2]);
}

fn run_case(name: &str, words: &[u32], count: u64) {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let rx = PROT_READ | PROT_EXEC;
    let rw = PROT_READ | PROT_WRITE;
    vm.map_anon_fixed(PC, GUEST_PAGE_SIZE, rx, rx).unwrap();
    vm.map_anon_fixed(DATA, GUEST_PAGE_SIZE, rw, rw).unwrap();
    let text: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(vm.write_bytes_force(PC, &text));
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext::default();
    measure(name, count, || {
        ctx.pc = PC;
        ctx.x[0] = count;
        ctx.x[1] = DATA;
        ctx.x[3] = 0;
        assert!(vm.write_u64(DATA, 0));
        assert_eq!(
            cpu.run_until_event(&mut vm, &clock, &mut ctx),
            StepExit::Svc(0x80)
        );
        assert_eq!(ctx.x[0], 0);
        if name == "mixed" {
            assert_eq!(ctx.x[3], count / 2);
            assert_eq!(vm.read_u64(DATA), Some(count));
        }
    });
}

#[test]
#[ignore = "release JIT throughput benchmark"]
fn warm_blocks() {
    run_case("cbnz", &[0xd100_0400, 0xb5ff_ffe0, SVC], 4_000_000);
    run_case("b.ne", &[0xf100_0400, 0x54ff_ffe1, SVC], 4_000_000);
    run_case(
        "mixed",
        &[
            0xf940_0022, // ldr x2, [x1]
            0x3600_0042, // tbz x2, #0, +8
            0x9100_0463, // add x3, x3, #1
            0x9100_0442, // add x2, x2, #1
            0xf900_0022, // str x2, [x1]
            0xd100_0400, // sub x0, x0, #1
            0xb5ff_ff40, // cbnz x0, -24
            SVC,
        ],
        1_000_000,
    );
    // A larger instruction working set, with two possible successors per site.
    let mut ring = Vec::new();
    for i in 0..1024 {
        let delta = if i == 1023 { -(i * 3 + 1) } else { 2 };
        ring.extend([
            0xd100_0400,
            0xb500_0000 | ((delta as u32 & 0x7ffff) << 5),
            SVC,
        ]);
    }
    run_case("branch-ring", &ring, 2_000_000);
}

#[test]
#[ignore = "release JIT boundary benchmark"]
fn svc_round_trip() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let rx = PROT_READ | PROT_EXEC;
    vm.map_anon_fixed(PC, GUEST_PAGE_SIZE, rx, rx).unwrap();
    assert!(vm.write_bytes_force(PC, &SVC.to_le_bytes()));
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext::default();
    measure("svc", 100_000, || {
        for _ in 0..100_000 {
            ctx.pc = PC;
            assert_eq!(
                cpu.run_until_event(&mut vm, &clock, &mut ctx),
                StepExit::Svc(0x80)
            );
            assert_eq!(ctx.pc, PC + 4);
        }
    });
}
