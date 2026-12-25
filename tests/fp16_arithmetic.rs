//! FEAT_FP16 arithmetic executed directly by the Dynarmic JIT.

#![cfg(all(windows, target_arch = "x86_64"))]

use wsm::commpage::HostClock;
use wsm::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
use wsm::vm::{GUEST_PAGE_SIZE, PROT_EXEC, PROT_READ, PROT_WRITE, VmSpace};

const Q: u32 = 1 << 30;
const SCALAR: u32 = Q | (1 << 28);
const FZ16: u32 = 1 << 19;
const ROUND_UP: u32 = 1 << 22;
const ROUND_DOWN: u32 = 2 << 22;
const ROUND_ZERO: u32 = 3 << 22;
const DN: u32 = 1 << 25;
const IOC: u32 = 1;
const DZC: u32 = 1 << 1;
const OFC: u32 = 1 << 2;
const UFC: u32 = 1 << 3;
const IXC: u32 = 1 << 4;
const QC: u32 = 1 << 27;
const SNAN: u64 = 0x7c21_7c21_7c21_7c21;

struct Case {
    word: u32,
    regs: [(usize, [u64; 2]); 3],
    expected: [u64; 2],
    fpcr: u32,
    flags: u32,
}

fn check(cases: &[Case], initial_fpsr: u32) {
    const TEXT: u64 = 0x1_0000_0000;
    let mut vm = VmSpace::new();
    let bytes: Vec<_> = cases.iter().flat_map(|c| c.word.to_le_bytes()).collect();
    vm.map_anon_fixed(
        TEXT,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE | PROT_EXEC,
    )
    .unwrap();
    assert!(vm.write_bytes_force(TEXT, &bytes));
    vm.protect(TEXT, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC)
        .unwrap();
    let clock = HostClock::new();
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();

    for (i, case) in cases.iter().enumerate() {
        let pc = TEXT + 4 * i as u64;
        let mut ctx = ThreadContext {
            pc,
            fpcr: case.fpcr,
            fpsr: initial_fpsr,
            ..Default::default()
        };
        for (reg, value) in case.regs {
            ctx.v[reg] = value;
        }
        let rd = (case.word & 31) as usize;
        let label = format!("case {i}, insn={:#010x}, fpcr={:#x}", case.word, case.fpcr);
        let step = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(matches!(step, StepExit::Halted { .. }), "{label}: {step:?}");
        assert_eq!(ctx.pc, pc + 4, "{label}");
        assert_eq!(ctx.v[rd], case.expected, "{label}: got {:04x?}", ctx.v[rd]);
        for (reg, value) in case.regs {
            if reg != rd {
                assert_eq!(ctx.v[reg], value, "{label}: modified v{reg}");
            }
        }
        assert_eq!(ctx.fpcr, case.fpcr, "{label}");
        assert_eq!(ctx.fpsr, initial_fpsr | case.flags, "{label}");
    }
}

#[test]
fn fp16_three_same_uses_only_active_lanes() {
    // V1 = [1.5, -2, .25, 4, -1, 3, -2, 1]. The last lane of V2 is
    // signaling, so only .8H should quiet the payload and raise IOC.
    let regs = [
        (0, [0x3c00_3c00_3c00_3c00, 0xbc00_bc00_bc00_bc00]),
        (1, [0x4400_3400_c000_3e00, 0x3c00_c000_4200_bc00]),
        (2, [0x4000_b400_4200_3800, 0x7c21_c400_b800_4000]),
    ];
    let mut cases = Vec::new();
    for (word, lo, hi, flags) in [
        (0x0e42_1420, 0x4600_0000_3c00_4000, 0x7e21_c600_4100_3c00, 0), // fadd
        (0x0ec2_1420, 0x4000_3800_c500_3c00, 0x7e21_4000_4300_c200, 0), // fsub
        (0x2e42_1c23, 0x4800_ac00_c600_3a00, 0x7e21_4800_be00_c000, 0), // fmul
        (
            0x2e42_3c20,
            0x4000_bc00_b955_4200,
            0x7e21_3800_c600_b800,
            IXC,
        ), // fdiv
        (0x0e42_3420, 0x4400_3400_4200_3e00, 0x7e21_c000_4200_4000, 0), // fmax
        (0x0ec2_3420, 0x4000_b400_c000_3800, 0x7e21_c400_b800_bc00, 0), // fmin
        (0x0e42_0420, 0x4400_3400_4200_3e00, 0x7e21_c000_4200_4000, 0), // fmaxnm
        (0x0ec2_0420, 0x4000_b400_c000_3800, 0x7e21_c400_b800_bc00, 0), // fminnm
        (0x2ec2_1420, 0x4000_3800_4500_3c00, 0x7e21_4000_4300_4200, 0), // fabd
        (0x0e42_1c20, 0x4800_ac00_c600_3a00, 0x7e21_4800_be00_c000, 0), // fmulx
        (0x0e42_0c20, 0x4880_3b80_c500_3f00, 0x7e21_4700_c100_c200, 0), // fmla
        (0x0ec2_0c20, 0xc700_3c40_4700_3400, 0x7e21_c880_3800_3c00, 0), // fmls
    ] {
        for (form, upper, flags) in [(0, 0, flags), (Q, hi, flags | IOC)] {
            cases.push(Case {
                word: word | form,
                regs,
                expected: [lo, upper],
                fpcr: 0,
                flags,
            });
        }
    }
    check(&cases, QC | DZC);
}

fn splat(bits: u16, lanes: usize) -> [u64; 2] {
    let four = u64::from(bits) * 0x0001_0001_0001_0001;
    match lanes {
        1 => [u64::from(bits), 0],
        4 => [four, 0],
        8 => [four; 2],
        _ => unreachable!(),
    }
}

fn operand(bits: u16, lanes: usize) -> [u64; 2] {
    let mut value = splat(bits, lanes);
    if lanes == 1 {
        value[0] |= SNAN & !0xffff;
    }
    if lanes < 8 {
        value[1] = SNAN;
    }
    value
}

#[test]
fn fp16_indexed_uses_all_eight_elements_even_for_short_results() {
    let mut cases = Vec::new();
    // V1 aliases Vd and contains 2. V15.H[i] = i + 1, V31 stays zero.
    let m = [0x4400_4200_4000_3c00, 0x4800_4700_4600_4500];
    let twice = [
        0, 0x4000, 0x4400, 0x4600, 0x4800, 0x4900, 0x4a00, 0x4b00, 0x4c00, 0x4c80,
    ];
    for i in 0..8 {
        // H:L:M are bits 11:21:20. M belongs to the index even for odd lanes.
        let index = (((i & 4) << 9) | ((i & 3) << 20)) as u32;
        for (op, result) in [
            (0x0f0f_9021, twice[i + 1]),                               // fmul
            (0x2f0f_9021, twice[i + 1]),                               // fmulx
            (0x0f0f_1021, twice[i + 2]),                               // fmla
            (0x0f0f_5021, if i == 0 { 0 } else { twice[i] | 0x8000 }), // fmls
        ] {
            for (form, lanes) in [(SCALAR, 1), (0, 4), (Q, 8)] {
                cases.push(Case {
                    word: op | form | index,
                    regs: [(1, operand(0x4000, lanes)), (15, m), (31, [0; 2])],
                    expected: splat(result, lanes),
                    fpcr: 0,
                    flags: 0,
                });
            }
        }
    }
    check(&cases, QC | DZC);
}

#[test]
fn fp16_fused_multiply_accumulates_round_once() {
    let mut cases = Vec::new();
    // 160 * 136.25 = 21800, exactly halfway. Rounding the product to half
    // or the sum to binary32 loses the small bias from the accumulator.
    for (vector, indexed, acc, result) in [
        (0x0e42_0c20, 0x0f32_1820, 0x0a8c, 0x7553), // fmla
        (0x0ec2_0c20, 0x0f32_5820, 0x8a8c, 0xf553), // fmls
    ] {
        for (word, lanes) in [
            (vector, 4),
            (vector | Q, 8),
            (indexed, 4),
            (indexed | Q, 8),
            (indexed | SCALAR, 1),
        ] {
            cases.push(Case {
                word,
                regs: [
                    (0, operand(acc, lanes)),
                    (1, operand(0x5900, lanes)),
                    (2, splat(0x5842, 8)),
                ],
                expected: splat(result, lanes),
                fpcr: 0,
                flags: IXC,
            });
        }
    }
    check(&cases, QC | DZC);
}

#[test]
fn fp16_indexed_aliases_read_the_original_multiplier() {
    let input = [0x4000_3800_bc00_3c00, SNAN];
    let product = [0x4400_3c00_c000_4000, 0];
    let mut cases = Vec::new();
    for (word, n, m, expected) in [
        // RenderBox multiplies by lane 3 of the same register in both forms.
        (0x0f33_9060, (3, input), (0, [SNAN; 2]), product),
        (0x5f30_9001, (0, product), (1, [SNAN; 2]), [0x4800, 0]),
        // Vd = Vm. The selected high lane must survive until the read.
        (
            0x4f3f_982f,
            (1, splat(0x4000, 8)),
            (15, [SNAN, 0x4200_7c21_7c21_7c21]),
            splat(0x4600, 8),
        ),
        (
            0x7f00_9820,
            (1, operand(0x8000, 1)),
            (0, [SNAN, 0x7c00]),
            [0xc000, 0],
        ),
    ] {
        cases.push(Case {
            word,
            regs: [n, m, (31, [SNAN; 2])],
            expected,
            fpcr: 0,
            flags: 0,
        });
    }
    for (form, lanes) in [(0, 4), (Q, 8)] {
        cases.push(Case {
            word: 0x2f00_9820 | form, // fmulx v0, v1, v0.h[4]
            regs: [
                (0, [SNAN, 0x7c00]),
                (1, operand(0x8000, lanes)),
                (31, [SNAN; 2]),
            ],
            expected: splat(0xc000, lanes),
            fpcr: 0,
            flags: 0,
        });
    }
    check(&cases, QC | DZC);
}

#[test]
fn fp16_min_max_distinguish_signed_zero_and_quiet_nan() {
    // Vd aliases Vm. Each NaN occurs opposite a number, once on each side.
    let regs = [
        (0, [SNAN; 2]),
        (1, [0x4000_fe55_8000_0000, SNAN]),
        (2, [0x7e11_bc00_0000_8000, SNAN]),
    ];
    let mut cases = Vec::new();
    for (word, fpcr, lo) in [
        (0x0e42_3422, 0, 0x7e11_fe55_0000_0000), // fmax
        (0x0ec2_3422, 0, 0x7e11_fe55_8000_8000), // fmin
        (0x0e42_3422, DN, 0x7e00_7e00_0000_0000),
        (0x0ec2_3422, DN, 0x7e00_7e00_8000_8000),
        (0x0e42_0422, 0, 0x4000_bc00_0000_0000),  // fmaxnm
        (0x0ec2_0422, DN, 0x4000_bc00_8000_8000), // fminnm
    ] {
        cases.push(Case {
            word,
            regs,
            expected: [lo, 0],
            fpcr,
            flags: 0,
        });
    }
    check(&cases, QC | DZC);
}

#[test]
fn fp16_arithmetic_honors_fpcr_and_accumulates_exceptions() {
    let mut cases = Vec::new();
    // V0 starts at +1 for FMLA/S. Inactive lanes contain signaling NaNs.
    for (word, n, m, fpcr, result, flags) in [
        // Half an ulp at +1, exact cancellation, and overflow at 65520.
        (0x0e42_1420, 0x3c00, 0x1000, 0, 0x3c00, IXC),
        (0x0e42_1420, 0x3c00, 0x1000, ROUND_UP, 0x3c01, IXC),
        (0x0ec2_1420, 0x3c00, 0x3c00, ROUND_DOWN, 0x8000, 0),
        (0x0e42_1420, 0x7bff, 0x4c00, 0, 0x7c00, OFC | IXC),
        (0x2e42_1c20, 0x7bff, 0x4000, ROUND_ZERO, 0x7bff, OFC | IXC),
        // Exact subnormal output, flushed output, flushed input, and 2^-25.
        (0x2e42_1c20, 0x8400, 0x3800, 0, 0x8200, 0),
        (0x2e42_1c20, 0x8400, 0x3800, FZ16, 0x8000, UFC),
        (0x2e42_1c20, 0x8001, 0x4000, FZ16, 0x8000, 0),
        (0x2e42_3c20, 0x0001, 0x4000, 0, 0, UFC | IXC),
        (0x2e42_3c20, 0x0001, 0x4000, ROUND_UP, 1, UFC | IXC),
        (0x2e42_3c20, 0x3c00, 0x8000, 0, 0xfc00, DZC),
        (0x2e42_3c20, 0, 0, 0, 0x7e00, IOC),
        // FMULX maps zero times infinity to signed 2, unlike FMUL.
        (0x2e42_1c20, 0x8000, 0x7c00, 0, 0x7e00, IOC),
        (0x0e42_1c20, 0x8000, 0x7c00, 0, 0xc000, 0),
        (0x5e42_1c20, 0xfc00, 0x8000, 0, 0x4000, 0),
        (0x7ec2_1420, 0xc000, 0x4200, 0, 0x4500, 0), // fabd h0, h1, h2
        (0x7ec2_1420, 0xfc11, 0x4200, 0, 0x7e11, IOC),
        (0x0e42_0c20, 0x7c00, 0, 0, 0x7e00, IOC),
        (0x0ec2_0c20, 0x4000, 0x4200, 0, 0xc500, 0),
        (0x5f02_5020, 0x4000, 0x4200, 0, 0xc500, 0),
    ] {
        let lanes = if word & SCALAR == SCALAR { 1 } else { 4 };
        cases.push(Case {
            word,
            regs: [
                (0, operand(0x3c00, lanes)),
                (1, operand(n, lanes)),
                (2, operand(m, lanes)),
            ],
            expected: splat(result, lanes),
            fpcr,
            flags,
        });
    }
    // Invalid, divide-by-zero, inexact and exact lanes in one instruction.
    cases.push(Case {
        word: 0x2e42_3c20,
        regs: [
            (0, [SNAN; 2]),
            (1, [0x4000_3c00_3c00_0000, SNAN]),
            (2, [0x4000_4200_0000_0000, SNAN]),
        ],
        expected: [0x3c00_3555_7c00_7e00, 0],
        fpcr: 0,
        flags: IOC | DZC | IXC,
    });
    check(&cases, QC);
}
