//! Direct AArch64 FEAT_FP16 integer conversions, bypassing the runtime.

#![cfg(all(windows, target_arch = "x86_64"))]

use wsm::commpage::HostClock;
use wsm::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
use wsm::vm::{GUEST_PAGE_SIZE, PROT_EXEC, PROT_READ, PROT_WRITE, VmSpace};

const IOC: u32 = 1;
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const IXC: u32 = 1 << 4;
const FZ16: u32 = 1 << 19;
const ROUND_UP: u32 = 1 << 22;
const ROUND_DOWN: u32 = 2 << 22;
const ROUND_ZERO: u32 = 3 << 22;

#[derive(Debug)]
enum Source {
    Gpr(u64),
    Simd([u64; 2]),
}

#[derive(Debug)]
struct Case {
    insn: u32,
    source: Source,
    fpcr: u32,
    result: [u64; 2],
    flags: u32,
}

fn run(cases: &[Case]) {
    const TEXT: u64 = 0x1_0000_0000;
    let mut vm = VmSpace::new();
    let bytes: Vec<_> = cases.iter().flat_map(|c| c.insn.to_le_bytes()).collect();
    vm.map_anon_fixed(
        TEXT,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE | PROT_EXEC,
    )
    .unwrap();
    vm.write_bytes_force(TEXT, &bytes);
    vm.protect(TEXT, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC)
        .unwrap();
    let clock = HostClock::new();
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    for (index, case) in cases.iter().enumerate() {
        let pc = TEXT + index as u64 * 4;
        let rd = (case.insn & 31) as usize;
        let rn = ((case.insn >> 5) & 31) as usize;
        let mut ctx = ThreadContext {
            pc,
            sp: 0x1000, // Rn=31 must read zero, even when SP is nonzero.
            fpcr: case.fpcr,
            fpsr: DZC,
            ..Default::default()
        };
        ctx.v[rd] = [u64::MAX; 2];
        match case.source {
            Source::Gpr(value) if rn != 31 => ctx.x[rn] = value,
            Source::Gpr(_) => (),
            Source::Simd(value) => ctx.v[rn] = value,
        }
        let step = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(
            matches!(step, StepExit::Halted { .. }),
            "{step:?} {case:#x?}"
        );
        assert_eq!(ctx.pc, pc + 4, "{case:#x?}");
        assert_eq!(ctx.v[rd], case.result, "{case:#x?}");
        assert_eq!(ctx.fpcr, case.fpcr, "{case:#x?}");
        assert_eq!(ctx.fpsr, DZC | case.flags, "{case:#x?}");
    }
}

#[test]
fn gpr_to_half_obeys_width_sign_and_zero_register() {
    let cases = [
        (0x9ee3_02c0, 3, 0, 0x4200, 0), // ucvtf h0, x22 (RenderBox)
        (0x9ee3_0280, 1 << 32, 0, 0x7c00, OFC | IXC), // ucvtf h0, x20
        (0x1ee3_0100, (1 << 32) + 2049, 0, 0x6800, IXC), // ucvtf h0, w8
        (0x1ee3_001f, 2, 0, 0x4000, 0), // ucvtf h31, w0
        (0x1ee2_0020, 0xffff_ffff, 0, 0xbc00, 0), // scvtf h0, w1
        (0x1ee3_0020, 0xffff_ffff, 0, 0x7c00, OFC | IXC), // ucvtf h0, w1
        (0x9ee2_0020, 0xffff_ffff, 0, 0x7c00, OFC | IXC), // scvtf h0, x1
        (0x1ee3_0020, 65519, 0, 0x7bff, IXC),
        (0x1ee3_0020, 65520, 0, 0x7c00, OFC | IXC),
        (0x9ee2_0020, (-2049i64) as u64, ROUND_DOWN, 0xe801, IXC),
        (0x9ee2_0020, 1 << 63, ROUND_UP, 0xfbff, OFC | IXC),
        (0x9ee3_0020, u64::MAX, ROUND_ZERO, 0x7bff, OFC | IXC),
        (0x1ee2_03e0, 0, 0, 0, 0), // scvtf h0, wzr
        (0x9ee2_03e0, 0, 0, 0, 0), // scvtf h0, xzr
        (0x1ee3_03e0, 0, 0, 0, 0), // ucvtf h0, wzr
        (0x9ee3_03e0, 0, 0, 0, 0), // ucvtf h0, xzr
    ]
    .map(|(insn, value, fpcr, half, flags)| Case {
        insn,
        source: Source::Gpr(value),
        fpcr,
        result: [half, 0],
        flags,
    });
    run(&cases);
}

fn pack(lanes: &[u16]) -> [u64; 2] {
    let mut v = [0; 2];
    for (i, &lane) in lanes.iter().enumerate() {
        v[i / 4] |= u64::from(lane) << ((i % 4) * 16);
    }
    v
}

// Use the full source for all three forms. Only active lanes contribute flags.
fn forms(
    op_4h: u32,
    fpcr: u32,
    input: [u16; 8],
    output: [u16; 8],
    [h, h4, h8]: [u32; 3],
) -> [Case; 3] {
    [(0x5000_0000, 1, h), (0, 4, h4), (0x4000_0000, 8, h8)].map(|(bits, n, flags)| Case {
        insn: op_4h | bits,
        source: Source::Simd(pack(&input)),
        fpcr,
        result: pack(&output[..n]),
        flags,
    })
}

#[test]
fn simd_integer_to_half_rounds_using_fpcr() {
    let mut cases = Vec::new();
    // 2049 and 2051 are ties with opposite parity. 0xf7ff is -2049 as i16.
    for (fpcr, pos, odd, neg, max, overflow) in [
        (0, 0x6800, 0x6802, 0xe800, 0x7c00, OFC),
        (ROUND_UP, 0x6801, 0x6802, 0xe800, 0x7c00, OFC),
        (ROUND_DOWN, 0x6800, 0x6801, 0xe801, 0x7bff, 0),
        (ROUND_ZERO, 0x6800, 0x6801, 0xe800, 0x7bff, 0),
    ] {
        cases.extend(forms(
            0x0e79_d820, // scvtf
            fpcr,
            [0xffff, 1, 2, 0x8000, 2049, 2051, 0xf7ff, 0],
            [0xbc00, 0x3c00, 0x4000, 0xf800, pos, odd, neg, 0],
            [0, 0, IXC],
        ));
        cases.extend(forms(
            0x2e79_d821, // ucvtf, destination aliases source
            fpcr,
            [2049, 2051, 1, 0x8000, 0, 2, 65504, 65535],
            [pos, odd, 0x3c00, 0x7800, 0, 0x4000, 0x7bff, max],
            [IXC, IXC, IXC | overflow],
        ));
    }
    run(&cases);
}

#[test]
fn half_to_integer_uses_instruction_rounding_for_both_signs() {
    const UNSIGNED: u32 = 1 << 29;
    // +2.5, +1.5, +1.25, +1.75, then their negatives.
    let input = [
        0x4100, 0x3e00, 0x3d00, 0x3f00, 0xc100, 0xbe00, 0xbd00, 0xbf00,
    ];
    let mut cases = Vec::new();
    for (op, fpcr, positive, negative) in [
        (0x0e79_a820, ROUND_DOWN, [2, 2, 1, 2], [-2, -2, -1, -2]), // FCVTN
        (0x0e79_b820, ROUND_UP, [2, 1, 1, 1], [-3, -2, -2, -2]),   // FCVTM
        (0x0e79_c820, ROUND_DOWN, [3, 2, 1, 2], [-3, -2, -1, -2]), // FCVTA
        (0x0ef9_a820, ROUND_DOWN, [3, 2, 2, 2], [-2, -1, -1, -1]), // FCVTP
        (0x0ef9_b820, ROUND_UP, [2, 1, 1, 1], [-2, -1, -1, -1]),   // FCVTZ
    ] {
        let mut output = [0; 8];
        output[..4].copy_from_slice(&positive);
        cases.extend(forms(
            op | UNSIGNED,
            fpcr,
            input,
            output,
            [IXC, IXC, IXC | IOC],
        ));
        output[4..].copy_from_slice(&negative.map(|i| i as u16));
        cases.extend(forms(op, fpcr, input, output, [IXC; 3]));
    }
    run(&cases);
}

#[test]
fn half_to_integer_saturates_and_checks_range_after_rounding() {
    // FCVTZU(-0.25) rounds into range, so the only exception is inexact.
    let mut cases = Vec::from(forms(
        0x2ef9_b820,
        0,
        [0xb400, 0x8000, 0, 0x7bff, 0x7c00, 0xfc00, 0x7e00, 0x7c01],
        [0, 0, 0, 65504, 65535, 0, 0, 0],
        [IXC, IXC, IXC | IOC],
    ));
    cases.extend(forms(
        0x0ef9_b820, // fcvtzs: -32768 is exact, +32768 saturates
        0,
        [0xf800, 0x77ff, 0x8000, 0, 0x7800, 0xfbff, 0x7c00, 0xfc00],
        [0x8000, 32752, 0, 0, 32767, 0x8000, 32767, 0x8000],
        [0, 0, IOC],
    ));
    for nan in [0x7e11, 0xfc01] {
        cases.extend(forms(0x0e79_a820, 0, [nan; 8], [0; 8], [IOC; 3]));
    }
    // The rounded integers for -0.25 and -0.5 determine whether IOC replaces IXC.
    for (op, input, flag) in [
        (0x2ef9_b820, 0xb400, IXC), // FCVTZU
        (0x2e79_b820, 0xb400, IOC), // FCVTMU
        (0x2ef9_a820, 0xb400, IXC), // FCVTPU
        (0x2e79_a820, 0xb800, IXC), // FCVTNU
        (0x2e79_c820, 0xb800, IOC), // FCVTAU
    ] {
        cases.extend(forms(op, 0, [input; 8], [0; 8], [flag; 3]));
    }
    run(&cases);
}

#[test]
fn half_to_integer_flushes_only_subnormals_with_fz16() {
    let mut cases = Vec::new();
    for (fpcr, tiny, flags) in [(0, 1, IXC), (FZ16, 0, 0)] {
        cases.extend(forms(
            0x0ef9_a820, // fcvtps
            fpcr,
            [0x0001, 0x8001, 0x03ff, 0x83ff, 0x0400, 0x8400, 0, 0x8000],
            [tiny, 0, tiny, 0, 1, 0, 0, 0],
            [flags, flags, IXC],
        ));
    }
    run(&cases);
}
