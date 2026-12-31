//! Phase 2 verification suite for unified 16 KiB `VmSpace` and `x86sim/dynarmic` backend.

#![cfg(all(windows, target_arch = "x86_64"))]

use wsm::commpage::{COMMPAGE_RO_BASE, HostClock};
use wsm::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
use wsm::loader::map_commpage;
use wsm::vm::{GUEST_PAGE_SIZE, PROT_EXEC, PROT_READ, PROT_WRITE, VmSpace};
use wsm::{Engine, Machine, Memory};

const SVC_80: u32 = 0xD400_1001; // svc #0x80

fn map_code(vm: &mut VmSpace, base: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    vm.map_anon_fixed(
        base,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE | PROT_EXEC,
    )
    .unwrap();
    vm.write_bytes_force(base, &bytes);
    vm.protect(base, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC)
        .unwrap();
}

#[test]
fn dynarmic_frintts_javascriptcore_scalar_and_flags() {
    const DZC: u32 = 1 << 1;
    const IXC: u32 = 1 << 4;
    const IOC: u32 = 1;
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0x1e68_401f, // frint32z d31, d0 emitted by JavaScriptCore
            SVC_80,
            0x1e69_c01f, // frint64x d31, d0
            SVC_80,
            0x1e68_c01f, // frint32x d31, d0
            SVC_80,
            0x1e69_401f, // frint64z d31, d0
            SVC_80,
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let min32 = f64::from(i32::MIN);
    let min64 = i64::MIN as f64;
    for (offset, mode, input, expected, flags) in [
        (0, 1, -0.25f64, -0.0f64, IXC),
        (0, 1, 2147483647.75, 2147483647.0, IXC),
        (0, 0, -min32, min32, IOC),
        (0, 0, min32, min32, 0),
        (0, 0, f64::NAN, min32, IOC),
        (8, 0, 2.5, 2.0, IXC),
        (8, 1, 2.1, 3.0, IXC),
        (8, 2, -2.1, -3.0, IXC),
        (8, 3, -2.9, -2.0, IXC),
        (8, 0, -min32, -min32, 0),
        (8, 0, -min64, min64, IOC),
        (8, 0, f64::INFINITY, min64, IOC),
        (8, 0, min64, min64, 0),
        // Invalid rounding suppresses IXC for that lane. A result exactly
        // equal to the signed minimum is still valid.
        (16, 0, 2147483647.5, min32, IOC),
        (16, 2, min32 - 0.25, min32, IOC),
        (16, 0, min32 - 0.5, min32, IXC),
        (16, 1, f64::from_bits(1), 1.0, IXC),
        (24, 2, -2.75, -2.0, IXC),
        (24, 2, -0.0, -0.0, 0),
        (24, 0, f64::NEG_INFINITY, min64, IOC),
    ] {
        let mut ctx = ThreadContext {
            pc: text + offset,
            fpcr: mode << 22,
            fpsr: DZC,
            ..Default::default()
        };
        ctx.v[0] = [input.to_bits(), u64::MAX];
        ctx.v[31] = [u64::MAX; 2];
        let mut block = ctx.clone();
        let exit = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(matches!(exit, StepExit::Halted { .. }), "{exit:?}");
        assert_eq!(ctx.pc, text + offset + 4);
        assert_eq!(ctx.v[31], [expected.to_bits(), 0]);
        assert_eq!(ctx.fpsr, DZC | flags);
        assert_eq!(ctx.fpcr, mode << 22);
        assert_eq!(
            cpu.run_until_event(&mut vm, &clock, &mut block),
            StepExit::Svc(0x80)
        );
        assert_eq!(block.v[31], ctx.v[31]);
        assert_eq!(block.fpsr, ctx.fpsr);
    }
}

#[test]
fn dynarmic_frintts_single_precision_block_and_guest_fpsr() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0x1e28_c001, // frint32x s1, s0
            0x1e29_4002, // frint64z s2, s0
            0x1e29_c003, // frint64x s3, s0
            0x1e28_4004, // frint32z s4, s0
            0x0e21_f808, // frint64z v8.2s, v0.2s
            0xd53b_4423, // mrs x3, fpsr
            0x0e21_e805, // frint32z v5.2s, v0.2s
            0xd53b_4424, // mrs x4, fpsr
            0xd51b_443f, // msr fpsr, xzr
            0x6e21_f806, // frint64x v6.4s, v0.4s
            0x6e21_e807, // frint32x v7.4s, v0.4s
            0xd53b_4425, // mrs x5, fpsr
            SVC_80,
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        pc: text,
        fpcr: (1 << 24) | (1 << 22), // FZ, round toward +infinity
        fpsr: 2,                     // DZC
        v: [[u64::MAX; 2]; 32],
        ..Default::default()
    };
    // 2.5, 2^31, signaling NaN, negative subnormal
    let input = [0x4f00_0000_4020_0000, 0x8000_0001_7f80_0001];
    ctx.v[0] = input;
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
    assert_eq!(ctx.v[0], input);
    assert_eq!(ctx.v[1], [0x4040_0000, 0]);
    assert_eq!(ctx.v[2], [0x4000_0000, 0]);
    assert_eq!(ctx.v[3], ctx.v[1]);
    assert_eq!(ctx.v[4], ctx.v[2]);
    assert_eq!(ctx.v[8], [0x4f00_0000_4000_0000, 0]);
    assert_eq!(ctx.v[5], [0xcf00_0000_4000_0000, 0]);
    assert_eq!(ctx.v[6], [0x4f00_0000_4040_0000, 0x8000_0000_df00_0000]);
    assert_eq!(ctx.v[7], [0xcf00_0000_4040_0000, 0x8000_0000_cf00_0000]);
    assert_eq!(ctx.x[3], 0x12); // inactive lanes cannot set IOC or IDC
    assert_eq!(ctx.x[4], 0x13); // FRINT32Z rejects 2^31
    assert_eq!(ctx.x[5], 0x91); // MSR cleared DZC before the full vectors
    assert_eq!(ctx.fpsr, 0x91);
}

#[test]
fn dynarmic_frintts_vector_in_place_and_reserved_encoding() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0x6e21_e800, // frint32x v0.4s, v0.4s
            0x0e21_f800, // frint64z v0.2s, v0.2s
            0x6e61_f800, // frint64x v0.2d, v0.2d
            0x0e61_e800, // reserved 1D encoding
            0x1ee8_4000, // reserved scalar half precision
            0x1ea9_c000, // reserved scalar type 10
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        pc: text,
        fpcr: 1 << 24,
        ..Default::default()
    };
    // -subnormal, 1.5, +Inf, -2.5
    ctx.v[0] = [0x3fc0_0000_8000_0001, 0xc020_0000_7f80_0000];
    cpu.step_one(&mut vm, &clock, &mut ctx);
    assert_eq!(ctx.v[0], [0x4000_0000_8000_0000, 0xc000_0000_cf00_0000]);
    assert_eq!(ctx.fpsr, 0x91); // IDC | IXC | IOC
    cpu.step_one(&mut vm, &clock, &mut ctx);
    assert_eq!(ctx.v[0], [0x4000_0000_8000_0000, 0]);
    ctx.v[0] = [3.5f64.to_bits(), (-4.5f64).to_bits()];
    cpu.step_one(&mut vm, &clock, &mut ctx);
    assert_eq!(ctx.v[0], [4.0f64.to_bits(), (-4.0f64).to_bits()]);
    for offset in [12, 16, 20] {
        ctx.pc = text + offset;
        let exit = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(matches!(exit, StepExit::UndefinedInsn { pc, .. } if pc == text + offset));
    }
}

#[test]
fn dynarmic_fcmgt_fp16_respects_active_lanes_fpcr_and_fpsr() {
    const FZ16: u32 = 1 << 19;
    const IOC: u32 = 1;
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0x2eca_2580, // fcmgt v0.4h, v12.4h, v10.4h, used by RenderBox
            SVC_80,
            0x6eca_2580, // fcmgt v0.8h, v12.8h, v10.8h
            SVC_80,
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();

    for (offset, fpcr, upper_result, fpsr) in [
        (0, 0, 0, 0),
        (8, 0, 0x0000_ffff_0000_ffff, IOC),
        (8, FZ16, 0x0000_ffff_0000_0000, IOC),
    ] {
        let mut ctx = ThreadContext {
            fpcr,
            pc: text + offset,
            ..Default::default()
        };
        ctx.v[0] = [u64::MAX; 2];
        // Low lanes exercise signed zero and negative numbers. High lanes
        // exercise a positive subnormal, a quiet NaN and both infinities.
        ctx.v[12] = [0x8000_bc00_3c00_0000, 0xfc00_7c00_7e00_0001];
        ctx.v[10] = [0x0000_c000_3c00_bc00, 0xfbff_7bff_0000_0000];
        let expected = [0x0000_ffff_0000_ffff, upper_result];
        let mut block_ctx = ctx.clone();

        // Single stepping isolates the exception flags set by FCMGT itself.
        let step = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(matches!(step, StepExit::Halted { .. }), "{step:?}");
        assert_eq!(ctx.pc, text + offset + 4);
        assert_eq!(ctx.v[0], expected);
        assert_eq!(ctx.fpsr, fpsr, "offset={offset} fpcr={fpcr:#x}");

        assert_eq!(
            cpu.run_until_event(&mut vm, &clock, &mut block_ctx),
            StepExit::Svc(0x80)
        );
        assert_eq!(block_ctx.v[0], expected);
        assert_eq!(block_ctx.fpsr & IOC, fpsr, "offset={offset} fpcr={fpcr:#x}");
    }
}

#[test]
fn dynarmic_fcmgt_fp16_preserves_flags_and_handles_rhs_nan() {
    const FZ16: u32 = 1 << 19;
    const IOC: u32 = 1;
    const DZC: u32 = 1 << 1;
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    // The destination aliases the right operand. The high lanes must be ignored.
    map_code(&mut vm, text, &[0x2eca_258a]); // fcmgt v10.4h, v12.4h, v10.4h
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    // One NaN at a time so neither form can hide a missing invalid flag.
    // Lanes 0 and 2 compare zero with negative subnormals.
    for (rhs, fpcr, expected, flags) in [
        (0x0000_83ff_0000_8001, 0, 0x0000_ffff_0000_ffff, DZC),
        (0x0000_83ff_7c01_8001, 0, 0x0000_ffff_0000_ffff, DZC | IOC),
        (0x7e00_83ff_0000_8001, FZ16, 0, DZC | IOC),
    ] {
        let mut ctx = ThreadContext {
            pc: text,
            fpcr,
            fpsr: DZC,
            ..Default::default()
        };
        ctx.v[10] = [rhs, u64::MAX];
        let step = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(matches!(step, StepExit::Halted { .. }), "{step:?}");
        assert_eq!(ctx.pc, text + 4);
        assert_eq!(ctx.v[10], [expected, 0]);
        assert_eq!(ctx.fpsr, flags, "rhs={rhs:#x}");
    }
}

#[test]
fn dynarmic_fp16_vector_sign_operations_preserve_payload_and_flags() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0x0ef8_f820, // fabs v0.4h, v1.4h
            0x6ef8_f821, // fneg v1.8h, v1.8h
            SVC_80,
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        pc: text,
        fpcr: (1 << 25) | (1 << 19), // DN and FZ16
        fpsr: 1 << 1,                // DZC
        ..Default::default()
    };
    ctx.v[0] = [u64::MAX; 2];
    ctx.v[1] = [0xfc01_8000_8001_3c00, 0x7e02_7c00_0000_bc00];

    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
    assert_eq!(ctx.v[0], [0x7c01_0000_0001_3c00, 0]);
    assert_eq!(ctx.v[1], [0x7c01_0000_0001_bc00, 0xfe02_fc00_8000_3c00]);
    assert_eq!(ctx.fpsr, 1 << 1);
}

#[test]
fn dynarmic_fp16_vector_sqrt_obeys_fpcr_and_keeps_inactive_lanes_clear() {
    const IOC: u32 = 1;
    const DZC: u32 = 1 << 1;
    const IXC: u32 = 1 << 4;
    const FZ16: u32 = 1 << 19;
    const ROUND_UP: u32 = 1 << 22;
    const DN: u32 = 1 << 25;
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0x2ef9_f800, // fsqrt v0.4h, v0.4h
            0xd53b_4420, // mrs x0, fpsr
            SVC_80,
            0x6ef9_f800, // fsqrt v0.8h, v0.8h
            0xd53b_4420, // mrs x0, fpsr
            SVC_80,
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    for (offset, fpcr, result, flags) in [
        (0, 0, [0x8000_0c00_3da8_4000, 0], IXC),
        (0, ROUND_UP | FZ16, [0x8000_0000_3da9_4000, 0], IXC),
        (
            12,
            0,
            [0x8000_0c00_3da8_4000, 0x7e11_fe01_7e00_7c00],
            IOC | IXC,
        ),
        (
            12,
            DN,
            [0x8000_0c00_3da8_4000, 0x7e00_7e00_7e00_7c00],
            IOC | IXC,
        ),
    ] {
        let mut ctx = ThreadContext {
            pc: text + offset,
            fpcr,
            fpsr: DZC,
            ..Default::default()
        };
        ctx.v[0] = [0x8000_0001_4000_4400, 0x7e11_fc01_bc00_7c00];
        let mut block_ctx = ctx.clone();

        let step = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(matches!(step, StepExit::Halted { .. }), "{step:?}");
        assert_eq!(ctx.pc, text + offset + 4);
        assert_eq!(ctx.v[0], result);
        assert_eq!(ctx.fpsr, DZC | flags);

        assert_eq!(
            cpu.run_until_event(&mut vm, &clock, &mut block_ctx),
            StepExit::Svc(0x80)
        );
        assert_eq!(block_ctx.v[0], result);
        assert_eq!(block_ctx.x[0], u64::from(DZC | flags));
        assert_eq!(block_ctx.fpsr, DZC | flags);
    }
}

#[test]
fn dynarmic_fp16_pairwise_reduces_each_source_in_lane_order() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    // Each fixture gives the vector and scalar encodings, followed by
    // the adjacent-pair results for the two vector operands.
    let cases = [
        (
            0x2e42_1421,
            0x5e30_d821,
            [0x3c00, 0x4400, 0xc500, 0],
            [0x4500, 0x4200, 0x7e55, 0x7e21],
        ), // faddp
        (
            0x2e42_3421,
            0x5e30_f821,
            [0x4000, 0x4200, 0xc000, 0],
            [0x4400, 0x4500, 0x7e55, 0x7e21],
        ), // fmaxp
        (
            0x2ec2_3421,
            0x5eb0_f821,
            [0xbc00, 0x3c00, 0xc200, 0x8000],
            [0x3c00, 0xc000, 0x7e55, 0x7e21],
        ), // fminp
        (
            0x2e42_0421,
            0x5e30_c821,
            [0x4000, 0x4200, 0xc000, 0],
            [0x4400, 0x4500, 0x3c00, 0x7e21],
        ), // fmaxnmp
        (
            0x2ec2_0421,
            0x5eb0_c821,
            [0xbc00, 0x3c00, 0xc200, 0x8000],
            [0x3c00, 0xc000, 0x3c00, 0x7e21],
        ), // fminnmp
    ];
    let words: Vec<u32> = cases
        .iter()
        .flat_map(|&(vector, scalar, _, _)| {
            [vector, SVC_80, vector | (1 << 30), SVC_80, scalar, SVC_80]
        })
        .collect();
    map_code(&mut vm, text, &words);
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let pack = |lanes: [u16; 4]| {
        lanes
            .into_iter()
            .enumerate()
            .fold(0, |value, (lane, bits)| {
                value | (u64::from(bits) << (16 * lane))
            })
    };
    for (i, &(vector, _, n, m)) in cases.iter().enumerate() {
        for (offset, expected, fpsr) in [
            (0, [pack([n[0], n[1], m[0], m[1]]), 0], 0),
            (8, [pack(n), pack(m)], 1), // IOC from the last lane of Vm
            (16, [u64::from(n[0]), 0], 0),
        ] {
            let mut ctx = ThreadContext {
                pc: text + i as u64 * 24 + offset,
                ..Default::default()
            };
            // Vd aliases Vn in every form.
            ctx.v[1] = [0x4200_3c00_bc00_4000, 0x8000_0000_c200_c000];
            ctx.v[2] = [0xc000_4500_3c00_4400, 0xbc00_7c21_3c00_7e55];
            assert_eq!(
                cpu.run_until_event(&mut vm, &clock, &mut ctx),
                StepExit::Svc(0x80),
                "family={vector:#010x}, offset={offset}"
            );
            assert_eq!(ctx.v[1], expected, "family={vector:#010x}, offset={offset}");
            assert_eq!(ctx.fpsr, fpsr, "family={vector:#010x}, offset={offset}");
        }
    }
}

#[test]
fn authenticated_return_checks_the_signed_link_register() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            SVC_80,
            0xd503_237f, // pacibsp
            0xd65f_0fff, // retab
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        pc: text + 4,
        sp: wsm::vm::MAIN_STACK_TOP,
        ..Default::default()
    };
    ctx.x[30] = text;
    let step = cpu.step_one(&mut vm, &clock, &mut ctx);
    assert!(matches!(step, StepExit::Halted { .. }), "{step:?}");
    assert_eq!(ctx.pc, text + 8);
    assert_ne!(ctx.x[30], text);

    let mut invalid = ctx.clone();
    invalid.x[30] ^= 1 << 48;
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut invalid),
        StepExit::UndefinedInsn {
            pc: text + 8,
            code: wsm_dynarmic_sys::EXC_POINTER_AUTHENTICATION_FAILURE,
        }
    );
    assert_eq!(invalid.pc, text + 8);

    drop(cpu);
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
}

#[test]
fn authenticated_indirect_call_checks_the_target_before_linking() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0xdac1_0130, // pacia x16, x9
            0xdac1_1130, // autia x16, x9
            0xdac1_0130, // pacia x16, x9
            0xd73f_0a09, // blraa x16, x9
            SVC_80,
            0xd503_233f, // paciasp
            0xd65f_0bff, // retaa
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        pc: text,
        sp: wsm::vm::MAIN_STACK_TOP,
        ..Default::default()
    };
    ctx.x[9] = 42;
    ctx.x[16] = text + 20;
    ctx.x[30] = text;
    let mut unsigned = ctx.clone();
    unsigned.pc = text + 12;
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut unsigned),
        StepExit::UndefinedInsn {
            pc: text + 12,
            code: wsm_dynarmic_sys::EXC_POINTER_AUTHENTICATION_FAILURE,
        }
    );
    assert_eq!(unsigned.x[30], text);
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
}

#[test]
fn authenticated_data_preserves_negative_sentinels_and_top_byte_tags() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(
        &mut vm,
        text,
        &[
            0xdac1_0a11, // pacda x17, x16
            0xaa11_03e0, // mov x0, x17
            0xdac1_47e0, // xpacd x0
            0xdac1_1a11, // autda x17, x16
            SVC_80,
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    for pointer in [
        u64::MAX,
        u64::MAX - 1,
        0x42ff_ffff_ffff_fffe,
        0xab00_0001_0000_0000,
    ] {
        let mut ctx = ThreadContext {
            pc: text,
            ..Default::default()
        };
        ctx.x[16] = 0x6ae1_0000_0000_1000;
        ctx.x[17] = pointer;
        assert_eq!(
            cpu.run_until_event(&mut vm, &clock, &mut ctx),
            StepExit::Svc(0x80)
        );
        assert_eq!(ctx.x[0], pointer);
        assert_eq!(ctx.x[17], pointer);
    }
}

#[test]
fn authenticated_load_verifies_the_data_pointer() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    let data = text + GUEST_PAGE_SIZE;
    map_code(
        &mut vm,
        text,
        &[
            0xdac1_0a30, // pacda x16, x17
            0xdac1_1a30, // autda x16, x17
            0xdac1_2be0, // pacdza x0
            0xf820_2406, // ldraa x6, [x0, #16]
            0xdac1_0a30, // pacda x16, x17
            0xdac1_47f0, // xpacd x16
            SVC_80,
        ],
    );
    vm.map_anon_fixed(
        data,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();
    assert!(vm.write_u64(data + 16, 42));

    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        pc: text,
        ..Default::default()
    };
    let tagged = 0xab00_0000_0000_0000 | data;
    ctx.x[0] = tagged;
    ctx.x[16] = tagged;
    ctx.x[17] = 99;
    let mut unsigned = ctx.clone();
    unsigned.pc = text + 12;
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut unsigned),
        StepExit::UndefinedInsn {
            pc: text + 12,
            code: wsm_dynarmic_sys::EXC_POINTER_AUTHENTICATION_FAILURE,
        }
    );
    assert_eq!(unsigned.x[6], 0);
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
    assert_eq!(ctx.x[6], 42);
    assert_eq!(ctx.x[16], tagged);
}

#[test]
fn dynarmic_reads_and_writes_reserved_device_pages() {
    use wsm::vm::{AlignedPage16K, PROT_NONE};
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let text = 0x1_0000_0000;
    map_code(&mut vm, text, &[0xf940_0020, 0xf900_0422, SVC_80]); // ldr x0,[x1]; str x2,[x1,#8]
    let page = AlignedPage16K::from_slice(&42u64.to_le_bytes());
    let base = vm.map_anon(0, GUEST_PAGE_SIZE, PROT_NONE, false).unwrap();
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    // SAFETY: the guest has exclusive access to the allocation during execution.
    unsafe {
        vm.map_device_fixed(
            page.clone(),
            page.as_mut_ptr(),
            GUEST_PAGE_SIZE as usize,
            base,
            GUEST_PAGE_SIZE,
            0,
        )
        .unwrap();
    }
    let mut ctx = ThreadContext {
        pc: text,
        ..Default::default()
    };
    ctx.x[1] = base;
    ctx.x[2] = 1234;
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
    assert_eq!(ctx.x[0], 42);
    assert_eq!(page.as_slice()[8..16], 1234u64.to_le_bytes());
}

#[test]
fn three_backends_agree_on_registers_flags_memory_and_svc() {
    let text_base = 0x1_0000_0000u64;
    let data_base = 0x1_0002_0000u64;
    let words = [
        // x1 = data_base (0x1_0002_0000) using MOVZ + ADD (imm, lsl #12): 0x20 << 12 = 0x20000
        0xD2C0_0021, // movz x1, #0x1, lsl #32
        0x9140_8021, // add  x1, x1, #0x20, lsl #12
        // x2 = 10, x3 = 0
        0xD280_0142, // movz x2, #10
        0xD280_0003, // movz x3, #0
        // loop: x3 += 3; x2 -= 1; b.ne loop
        0x9100_0C63, // add x3, x3, #3
        0xF100_0442, // subs x2, x2, #1
        0x54FF_FFC1, // b.ne -8
        // str x3, [x1]
        0xF900_0023, // str x3, [x1]
        // ldr x4, [x1]
        0xF940_0024, // ldr x4, [x1]
        // exit(0)
        0xD280_0000, // movz x0, #0
        0xD280_0030, // movz x16, #1
        SVC_80,
    ];

    let run = |engine: Engine| -> Machine {
        let mem = Memory::new(data_base, 16384);
        let mut m = Machine::new(text_base, &words, mem).unwrap();
        assert_eq!(m.run(engine, 10_000).unwrap(), Some(0));
        m
    };

    let interp = run(Engine::Interpreter);
    let jit = run(Engine::Jit);
    let dynarmic = run(Engine::Dynarmic);

    assert_eq!(interp.cpu.x[3], 30);
    assert_eq!(interp.cpu.x[4], 30);
    assert_eq!(jit.cpu, interp.cpu);
    assert_eq!(jit.memory, interp.memory);
    assert_eq!(dynarmic.cpu, interp.cpu);
    assert_eq!(dynarmic.memory, interp.memory);
}

#[test]
fn dynarmic_lse_atomics_ldapr_pauth_fjcvtzs_tls_and_cntvct() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();

    let code_base = 0x1_0004_0000u64;
    let data_base = 0x1_0008_0000u64;
    let func_addr = code_base + 0x100;

    vm.map_anon_fixed(
        data_base,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();
    vm.write_u64(data_base, 100);
    vm.write_u64(data_base + 16, 0xDEAD_BEEF_CAFE_BABE);

    // Main code at code_base:
    let main_words = [
        // 1. Sign and authenticate LR using the same stack modifier.
        0xD503_233F, // paciasp
        0xD503_23BF, // autiasp
        // 2. XPACI X10 returns the canonical instruction address.
        0xDAC1_43EA, // xpaci x10
        // 3. PACGA X11, X12, X13
        0x9ACD_318B, // pacga x11, x12, x13
        0x9ACD_3197, // pacga x23, x12, x13
        // 4. LSE CASAL X1, X2, [X0] (expected X1=100, desired X2=250 at [data_base])
        0xC8E1_FC02, // casal x1, x2, [x0]
        // 5. LSE LDADDAL X3, X4, [X0] (add X3=5 -> returns old 250 in X4, mem becomes 255)
        0xF8E3_0004, // ldaddal x3, x4, [x0]
        // 6. ARMv8.3 LDAPR X5, [X0] (load-acquire RCpc -> 255)
        0xF8BF_C005, // ldapr x5, [x0]
        // 7. Authenticate the signed data address and read the doubleword.
        0xAA00_03F2, // mov x18, x0
        0xDAC1_2BF2, // pacdza x18
        0xF820_2646, // ldraa x6, [x18, #16]
        // 8. Inline MRS X7, TPIDRRO_EL0 and MRS X8, TPIDR_EL0
        0xD53B_D067, // mrs x7, tpidrro_el0
        0xD53B_D048, // mrs x8, tpidr_el0
        // 9. MSR TPIDR_EL0, X9
        0xD51B_D049, // msr tpidr_el0, x9
        // 10. MRS X14, CNTVCT_EL0 (24 MHz QPC monotonic clock)
        0xD53B_E04E, // mrs x14, cntvct_el0
        // 11. FJCVTZS W15, D0 (D0 = 42.0 -> W15 = 42, Z = 1)
        0x1E7E_000F, // fjcvtzs w15, d0
        // Capture NZCV in X16 via MRS X16, NZCV
        0xD53B_4210, // mrs x16, nzcv
        // 12. BLRAA X19, X20 (call func_addr which does RETAA)
        0xDAC1_0293, // pacia x19, x20
        0xD73F_0A74, // blraa x19, x20
        // 13. SVC #0x80 to finish
        SVC_80,
        0xD503_201F,
        0xD503_201F,
        0xD503_201F,
        0xD503_201F,
        0xD503_201F,
    ];

    // The callee signs its incoming return address before returning.
    let callee_words: [u32; 3] = [
        0xD503_233F, // paciasp
        0xD282_4695, // movz x21, #0x1234
        0xD65F_0BFF, // retaa
    ];

    vm.map_anon_fixed(
        code_base,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE | PROT_EXEC,
    )
    .unwrap();
    let main_bytes: Vec<u8> = main_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let callee_bytes: Vec<u8> = callee_words.iter().flat_map(|w| w.to_le_bytes()).collect();
    vm.write_bytes_force(code_base, &main_bytes);
    vm.write_bytes_force(func_addr, &callee_bytes);
    vm.protect(code_base, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC)
        .unwrap();

    let mut ctx = ThreadContext::default();
    ctx.pc = code_base;
    ctx.sp = data_base + 0x2000;
    ctx.x[0] = data_base;
    ctx.x[1] = 100;
    ctx.x[2] = 250;
    ctx.x[3] = 5;
    ctx.x[9] = 0xCAFE_0000_0000_1234;
    ctx.x[10] = 0xAB4D_0001_0004_0000; // XPACI, lower address range (bit 55 clear)
    ctx.x[12] = 0x1111_2222_3333_4444;
    ctx.x[13] = 0x5555_6666_7777_8888;
    ctx.x[19] = func_addr;
    ctx.x[20] = 0;
    ctx.v[0] = [42.0f64.to_bits(), 0];
    ctx.tpidrro_el0 = 0x1_5000_0000;
    ctx.tpidr_el0 = 0x1_6000_0000;

    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let exit = cpu.run_until_event(&mut vm, &clock, &mut ctx);
    assert_eq!(exit, StepExit::Svc(0x80));

    assert_eq!(
        ctx.x[10], 0x0000_0001_0004_0000,
        "XPACI strips the code PAC"
    );
    assert_eq!(ctx.x[11] & 0xFFFF_FFFF, 0, "PACGA clears low 32 bits");
    assert_eq!(ctx.x[11], ctx.x[23], "PACGA reproduces the keyed code");
    assert_eq!(ctx.x[1], 100, "CASAL returns old value 100");
    assert_eq!(ctx.x[4], 250, "LDADDAL returns old value 250");
    assert_eq!(ctx.x[5], 255, "LDAPR reads updated value 255");
    assert_eq!(vm.read_u64(data_base), Some(255));
    assert_eq!(ctx.x[6], 0xDEAD_BEEF_CAFE_BABE, "LDRAA loads at +16");
    assert_eq!(ctx.x[7], 0x1_5000_0000, "inline MRS TPIDRRO_EL0");
    assert_eq!(ctx.x[8], 0x1_6000_0000, "inline MRS TPIDR_EL0");
    assert_eq!(ctx.tpidr_el0, 0xCAFE_0000_0000_1234, "inline MSR TPIDR_EL0");
    assert!(
        ctx.x[14] > 0,
        "CNTVCT_EL0 returns non-zero 24 MHz QPC ticks"
    );
    assert_eq!(ctx.x[15], 42, "FJCVTZS converts 42.0 -> 42");
    assert_eq!(
        ctx.x[16] & 0xF000_0000,
        0x4000_0000,
        "FJCVTZS sets Z=1 for exact int32"
    );
    assert_eq!(ctx.x[21], 0x1234, "BLRAA + RETAA roundtrip");
}

#[test]
fn darwin_tagged_data_pointers_ignore_only_the_top_byte() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let code = 0x1_0000_0000;
    let data = 0x1_004a_4000;
    let ptr = data + 0x2d70;
    vm.map_anon_fixed(
        data,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();
    map_code(
        &mut vm,
        code,
        &[
            0x2900_4c08, // stp w8, w19, [x0]
            0xf940_0022, // ldr x2, [x1]
            0xf940_0064, // ldr x4, [x3]
            SVC_80,
        ],
    );
    let mut ctx = ThreadContext {
        pc: code,
        ..Default::default()
    };
    ctx.x[0] = 0x8000_0000_0000_0000 | ptr;
    ctx.x[1] = 0xab00_0000_0000_0000 | ptr;
    ctx.x[3] = 0xab01_0000_0000_0000 | ptr;
    ctx.x[8] = 0x1122_3344;
    ctx.x[19] = 0x5566_7788;
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    match cpu.run_until_event(&mut vm, &clock, &mut ctx) {
        StepExit::MemFault { pc, fault } => {
            assert_eq!(pc, code + 8);
            assert_eq!(fault.addr, 0x0001_0000_0000_0000 | ptr);
            assert!(!fault.is_write);
        }
        other => panic!("expected address fault with bit 48 set, got {other:?}"),
    }
    assert_eq!(ctx.x[0], 0x8000_0000_0000_0000 | ptr);
    assert_eq!(ctx.x[2], 0x5566_7788_1122_3344);
    assert_eq!(vm.read_u64(ptr), Some(ctx.x[2]));
}

#[test]
fn inline_read_only_pages_reject_stores_and_observe_protection_changes() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let code = 0x1_0000_0000;
    let data = 0x1_0000_4000;
    vm.map_anon_fixed(
        data,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();
    assert!(vm.write_u64(data, 42));
    vm.protect(data, GUEST_PAGE_SIZE, PROT_READ).unwrap();
    map_code(
        &mut vm,
        code,
        &[
            0xf940_0001, // ldr x1, [x0]
            0xf940_0002, // ldr x2, [x0]
            0xf900_0003, // str x3, [x0]
        ],
    );
    let mut ctx = ThreadContext {
        pc: code,
        ..Default::default()
    };
    ctx.x[0] = data;
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let step = cpu.run_until_event(&mut vm, &clock, &mut ctx);
    assert!(
        matches!(step, StepExit::MemFault { pc, fault } if pc == code + 8 && fault.is_write && fault.addr == data),
        "{step:?}"
    );
    assert_eq!((ctx.x[1], ctx.x[2], vm.read_u64(data)), (42, 42, Some(42)));

    vm.protect(data, GUEST_PAGE_SIZE, 0).unwrap();
    ctx.pc = code;
    assert!(matches!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::MemFault { pc, fault } if pc == code && !fault.is_write && fault.addr == data
    ));
}

#[test]
fn forwarded_registers_are_precise_on_memory_and_authentication_faults() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    let pc = 0x1_0000_0000;
    let data = pc + GUEST_PAGE_SIZE;
    let rw = PROT_READ | PROT_WRITE;
    vm.map_anon_fixed(data, GUEST_PAGE_SIZE, rw, rw).unwrap();
    map_code(
        &mut vm,
        pc,
        &[
            0x5280_00e1, // mov w1, #7
            0xf940_001f, // ldr xzr, [x0] must still fault
            0x9100_0821, // add x1, x1, #2
            0xd503_23ff, // autibsp
            0x9100_1021, // add x1, x1, #4
            SVC_80,
            0xd503_237f, // pacibsp
            SVC_80,
        ],
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        sp: wsm::vm::MAIN_STACK_TOP,
        pc: pc + 24,
        ..Default::default()
    };
    ctx.x[30] = pc;
    assert_eq!(cpu.run_until_event(&mut vm, &clock, &mut ctx), StepExit::Svc(0x80));
    let signed = ctx.x[30];
    ctx.pc = pc;
    ctx.x[1] = u64::MAX;
    assert!(matches!(cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::MemFault { pc: at, .. } if at == pc + 4));
    assert_eq!(ctx.x[1], 7);
    ctx.pc = pc;
    ctx.x[0] = data;
    ctx.x[30] = signed ^ (1 << 48);
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::UndefinedInsn {
            pc: pc + 12,
            code: wsm_dynarmic_sys::EXC_POINTER_AUTHENTICATION_FAILURE,
        }
    );
    assert_eq!(ctx.x[1], 9);
    ctx.pc = pc;
    ctx.x[30] = signed;
    assert_eq!(cpu.run_until_event(&mut vm, &clock, &mut ctx), StepExit::Svc(0x80));
    assert_eq!((ctx.x[1], ctx.x[30]), (13, pc));
}

#[test]
fn precise_pagezero_and_commpage_ro_write_faults_preserve_prior_stores() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();
    map_commpage(&mut vm, &clock).unwrap();

    let code_base = 0x1_0010_0000u64;
    let data_base = 0x1_0012_0000u64;
    vm.map_anon_fixed(
        data_base,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();

    // 1. Store sentinel to data_base, then attempt illegal write to RO Commpage at PC = code_base + 4
    let words = [
        0xF900_0001, // str x1, [x0]     (PC = code_base + 0, succeeds)
        0xF900_0041, // str x1, [x2]     (PC = code_base + 4, faults on RO Commpage!)
        SVC_80,
    ];
    map_code(&mut vm, code_base, &words);

    let mut ctx = ThreadContext::default();
    ctx.pc = code_base;
    ctx.x[0] = data_base;
    ctx.x[1] = 0x1122_3344_5566_7788;
    ctx.x[2] = COMMPAGE_RO_BASE + 0x10;

    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let exit = cpu.run_until_event(&mut vm, &clock, &mut ctx);
    match exit {
        StepExit::MemFault { pc, fault } => {
            assert_eq!(pc, code_base + 4, "precise fault PC on Commpage write");
            assert_eq!(fault.addr, COMMPAGE_RO_BASE + 0x10);
            assert!(fault.is_write);
        }
        other => panic!("expected MemFault on RO Commpage write, got {other:?}"),
    }
    assert_eq!(
        vm.read_u64(data_base),
        Some(0x1122_3344_5566_7788),
        "prior store before fault must not be lost"
    );

    // 2. Reading from __PAGEZERO (0x1000) must also fault with exact PC
    ctx.pc = code_base;
    ctx.x[2] = 0x1000;
    let words2 = [
        0xF940_0043, // ldr x3, [x2]     (PC = code_base + 0, faults on __PAGEZERO)
        SVC_80,
    ];
    map_code(&mut vm, code_base, &words2);
    let exit2 = cpu.run_until_event(&mut vm, &clock, &mut ctx);
    match exit2 {
        StepExit::MemFault { pc, fault } => {
            assert_eq!(pc, code_base);
            assert_eq!(fault.addr, 0x1000);
            assert!(!fault.is_write);
        }
        other => panic!("expected MemFault on __PAGEZERO read, got {other:?}"),
    }
}

#[test]
fn vm_16k_split_shared_alias_icache_invalidation_and_cow() {
    let mut vm = VmSpace::new();
    let clock = HostClock::new();

    // 1. Allocate 64 KiB (4 x 16 KiB pages), then replace only page #1 (offset +0x4000) via MAP_FIXED
    let base = 0x1_0020_0000u64;
    vm.map_anon_fixed(
        base,
        64 * 1024,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();
    vm.write_u64(base + 0x0000, 0xAAAA);
    vm.write_u64(base + 0x4000, 0xBBBB);
    vm.write_u64(base + 0x8000, 0xCCCC);
    vm.map_anon_fixed(
        base + 0x4000,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
    )
    .unwrap();
    assert_eq!(vm.read_u64(base + 0x0000), Some(0xAAAA));
    assert_eq!(vm.read_u64(base + 0x4000), Some(0));
    assert_eq!(vm.read_u64(base + 0x8000), Some(0xCCCC));

    // 2. Shared dual-view alias (RW view at rw_va, RX view at rx_va) + InvalidateCacheRange
    let rw_va = 0x1_0024_0000u64;
    let rx_va = 0x1_0028_0000u64;
    vm.map_anon_fixed(
        rw_va,
        GUEST_PAGE_SIZE,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE | PROT_EXEC,
    )
    .unwrap();
    vm.map_shared_alias(rw_va, rx_va, GUEST_PAGE_SIZE, PROT_READ | PROT_EXEC)
        .unwrap();

    // Write `movz x0, #1; svc #0x80` through rw_va and execute at rx_va
    let prog1: [u32; 2] = [0xD280_0020, SVC_80];
    vm.guest_write_bytes(
        rw_va,
        &prog1
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>(),
    );
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext::default();
    ctx.pc = rx_va;
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
    assert_eq!(ctx.x[0], 1);

    // Patch through the RW view and have the guest invalidate the RX view.
    let prog2: [u32; 2] = [0xD280_0040, SVC_80];
    vm.guest_write_bytes(
        rw_va,
        &prog2
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<_>>(),
    );
    let flush = 0x1_002c_0000;
    map_code(&mut vm, flush, &[0xd50b_7520, 0xd61f_0000]); // ic ivau, x0 / br x0
    ctx.x[0] = rx_va;
    ctx.pc = flush;
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
    assert_eq!(ctx.x[0], 2);

    // 3. Logical COW page split: writing to a COW page creates a private copy and updates data
    let cow_va = 0x1_0030_0000u64;
    let init_bytes = vec![0x5Au8; GUEST_PAGE_SIZE as usize];
    vm.map_bytes_fixed(
        cow_va,
        GUEST_PAGE_SIZE,
        &init_bytes,
        PROT_READ | PROT_WRITE,
        PROT_READ | PROT_WRITE,
        true,
    )
    .unwrap();
    assert_eq!(vm.read_u32(cow_va), Some(0x5A5A_5A5A));
    assert!(vm.write_u32(cow_va, 0x1234_5678));
    assert_eq!(vm.read_u32(cow_va), Some(0x1234_5678));
    assert_eq!(vm.read_u32(cow_va + 4), Some(0x5A5A_5A5A));
}

#[test]
fn dynarmic_honors_instruction_budget_with_code_and_data_in_one_page() {
    let text = 0x1_0000_0000;
    let data = text + 0x1000;
    let words = [0xf900_0020, 0xd280_0030, SVC_80]; // str x0,[x1] / mov x16,#1 / exit
    for engine in [Engine::Interpreter, Engine::Dynarmic] {
        let mut m = Machine::new(text, &words, Memory::new(data, 8)).unwrap();
        m.cpu.x[0] = 7;
        m.cpu.x[1] = data;
        assert_eq!(m.run(engine, 1), Ok(None));
        assert_eq!(m.cpu.pc, text + 4);
        assert_eq!(m.memory.read(data, 8), Some(7u64.to_le_bytes().as_slice()));
        assert_eq!(m.run(engine, 1), Ok(None));
        assert_eq!(m.cpu.pc, text + 8);
        assert_eq!(m.run(engine, 1), Ok(Some(7)));
    }
}

#[test]
fn commpage_matches_xnu_layout_and_clock_advances_without_svc() {
    use wsm::commpage::COMMPAGE_RW_BASE as rw;
    let clock = HostClock::new();
    let mut vm = VmSpace::new();
    map_commpage(&mut vm, &clock).unwrap();
    let mut page = [0u8; 0x4000];
    assert!(vm.read_bytes(rw, &mut page));
    assert_eq!(page[0x025], 14);
    assert_eq!(page[0x02f], 1);
    assert_eq!(page[0x037], 14);
    assert_eq!(vm.read_u32(COMMPAGE_RO_BASE + 0x037).unwrap() & 255, 14);
    assert_eq!(vm.read_u32(rw + 0x080), Some(0x1b58_8bb3));
    assert_eq!(page[0x092], 0);
    assert_eq!(vm.read_u64(rw + 0x098), Some(0));
    assert_eq!(vm.read_u64(rw + 0x0a0), Some(clock.boot_time_usec()));
    assert_eq!(page[0x0c8], 1);
    let caps = vm.read_u64(rw + 0x010).unwrap();
    assert_eq!(vm.read_u32(rw + 0x020), Some(caps as u32));
    assert_eq!((caps >> 16) & 0xff, 1);
    for bit in [5, 25, 48, 50] {
        assert_ne!(caps & (1 << bit), 0);
    }
    let text = 0x1_0000_0000;
    map_code(&mut vm, text, &[0xf940_0020, SVC_80]); // ldr x0, [x1]
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();
    let mut ctx = ThreadContext {
        pc: text,
        ..Default::default()
    };
    ctx.x[1] = rw + 0xc0;
    let before = clock.now_ticks_24mhz();
    assert_eq!(
        cpu.run_until_event(&mut vm, &clock, &mut ctx),
        StepExit::Svc(0x80)
    );
    assert!((before..=clock.now_ticks_24mhz()).contains(&ctx.x[0]));
}
