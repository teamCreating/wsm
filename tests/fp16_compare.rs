#![cfg(all(windows, target_arch = "x86_64"))]

use wsm::commpage::HostClock;
use wsm::dynarmic::{DynarmicCpu, StepExit, ThreadContext};
use wsm::vm::{GUEST_PAGE_SIZE, PROT_EXEC, PROT_READ, PROT_WRITE, VmSpace};

const TEXT_BASE: u64 = 0x1_0000_0000;
const SVC_80: u32 = 0xD400_1001;

const FZ16: u32 = 1 << 19;
const FPCR_TEST: u32 = 1 << 22;
const QC: u32 = 1 << 27;
const IDC: u32 = 1 << 7;
const IXC: u32 = 1 << 4;
const UFC: u32 = 1 << 3;
const OFC: u32 = 1 << 2;
const DZC: u32 = 1 << 1;
const IOC: u32 = 1;
const FPSR_TEST: u32 = QC | IDC | IXC | UFC | OFC | DZC;
const FPSR_TEST_NO_IDC: u32 = QC | IXC | UFC | OFC | DZC;

const Q: u32 = 1 << 30;

const FCMEQ_REG: (u32, u32) = (0x0e40_2400, 0x5e40_2400);
const FCMGE_REG: (u32, u32) = (0x2e40_2400, 0x7e40_2400);
const FCMGT_REG: (u32, u32) = (0x2ec0_2400, 0x7ec0_2400);
const FACGE_REG: (u32, u32) = (0x2e40_2c00, 0x7e40_2c00);
const FACGT_REG: (u32, u32) = (0x2ec0_2c00, 0x7ec0_2c00);

const FCMEQ_ZERO: (u32, u32) = (0x0ef8_d800, 0x5ef8_d800);
const FCMGE_ZERO: (u32, u32) = (0x2ef8_c800, 0x7ef8_c800);
const FCMGT_ZERO: (u32, u32) = (0x0ef8_c800, 0x5ef8_c800);
const FCMLT_ZERO: (u32, u32) = (0x0ef8_e800, 0x5ef8_e800);
const FCMLE_ZERO: (u32, u32) = (0x2ef8_d800, 0x7ef8_d800);

const QNAN: u16 = 0x7e00;
const SNAN: u16 = 0x7c01;

#[derive(Clone, Copy, Debug)]
enum Form {
    Vector4,
    Vector8,
    Scalar,
}

impl Form {
    fn lanes(self) -> usize {
        match self {
            Self::Vector4 => 4,
            Self::Vector8 => 8,
            Self::Scalar => 1,
        }
    }
}

const FORMS: [Form; 3] = [Form::Vector4, Form::Vector8, Form::Scalar];

#[derive(Debug)]
struct Case {
    label: String,
    insn: u32,
    lhs: [u64; 2],
    rhs: [u64; 2],
    expected: [u64; 2],
    fpcr: u32,
    initial_fpsr: u32,
    expected_fpsr: u32,
}

impl Case {
    fn new(
        label: impl Into<String>,
        insn: u32,
        lhs: [u64; 2],
        rhs: [u64; 2],
        expected: [u64; 2],
    ) -> Self {
        Self {
            label: label.into(),
            insn,
            lhs,
            rhs,
            expected,
            fpcr: FPCR_TEST,
            initial_fpsr: FPSR_TEST,
            expected_fpsr: FPSR_TEST,
        }
    }

    fn fpcr(mut self, fpcr: u32) -> Self {
        self.fpcr = fpcr;
        self
    }

    fn flags(mut self, initial: u32, expected: u32) -> Self {
        self.initial_fpsr = initial;
        self.expected_fpsr = expected;
        self
    }
}

fn map_code(vm: &mut VmSpace, base: u64, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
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

fn pack_lanes(lanes: [u16; 8]) -> [u64; 2] {
    let mut low = 0u64;
    let mut high = 0u64;
    for (index, lane) in lanes.into_iter().enumerate() {
        if index < 4 {
            low |= u64::from(lane) << (index * 16);
        } else {
            high |= u64::from(lane) << ((index - 4) * 16);
        }
    }
    [low, high]
}

fn expected_mask(mask: [bool; 8], lanes: usize) -> [u64; 2] {
    let mut bits = [0u16; 8];
    for (index, bit) in bits.iter_mut().take(lanes).enumerate() {
        *bit = if mask[index] { 0xffff } else { 0 };
    }
    pack_lanes(bits)
}

fn encode_regs(base: u32, rm: u32, rn: u32, rd: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

fn form_insn(bases: (u32, u32), form: Form, rm: u32) -> u32 {
    match form {
        Form::Vector4 => encode_regs(bases.0, rm, 1, 0),
        Form::Vector8 => encode_regs(bases.0 | Q, rm, 1, 0),
        Form::Scalar => encode_regs(bases.1, rm, 1, 0),
    }
}

fn run_cases(cases: &[Case]) {
    let mut words = Vec::with_capacity(cases.len() * 2);
    for case in cases {
        words.extend_from_slice(&[case.insn, SVC_80]);
    }

    let mut vm = VmSpace::new();
    map_code(&mut vm, TEXT_BASE, &words);
    let clock = HostClock::new();
    let mut cpu = DynarmicCpu::new(&mut vm, &clock, 0).unwrap();

    for (index, case) in cases.iter().enumerate() {
        let pc = TEXT_BASE + (index as u64) * 8;
        let mut ctx = ThreadContext {
            pc,
            fpcr: case.fpcr,
            fpsr: case.initial_fpsr,
            ..Default::default()
        };
        ctx.v[0] = [u64::MAX; 2];
        ctx.v[1] = case.lhs;
        ctx.v[2] = case.rhs;

        let exit = cpu.step_one(&mut vm, &clock, &mut ctx);
        assert!(
            matches!(exit, StepExit::Halted { .. }),
            "{}: {exit:?}",
            case.label
        );
        assert_eq!(ctx.pc, pc + 4, "{}", case.label);
        assert_eq!(ctx.v[0], case.expected, "{}", case.label);
        assert_eq!(ctx.fpcr, case.fpcr, "{}", case.label);
        assert_eq!(ctx.fpsr, case.expected_fpsr, "{}", case.label);
    }
}

#[test]
fn fp16_compare_covers_all_register_and_zero_forms() {
    let lhs = pack_lanes([
        0x0000, // +0.0
        0x8000, // -0.0
        0x3c00, // +1.0
        0xbc00, // -1.0
        0x4000, // +2.0
        0xc200, // -3.0
        0x7c00, // +infinity
        0xfc00, // -infinity
    ]);
    let rhs = pack_lanes([
        0x8000, // -0.0
        0x0000, // +0.0
        0x4000, // +2.0
        0xb800, // -0.5
        0x3c00, // +1.0
        0xc200, // -3.0
        0x7c00, // +infinity
        0xfc00, // -infinity
    ]);

    let register_ops = [
        (
            "fcmeq register",
            FCMEQ_REG,
            [true, true, false, false, false, true, true, true],
        ),
        (
            "fcmge register",
            FCMGE_REG,
            [true, true, false, false, true, true, true, true],
        ),
        (
            "fcmgt register",
            FCMGT_REG,
            [false, false, false, false, true, false, false, false],
        ),
        (
            "facge register",
            FACGE_REG,
            [true, true, false, true, true, true, true, true],
        ),
        (
            "facgt register",
            FACGT_REG,
            [false, false, false, true, true, false, false, false],
        ),
    ];
    let zero_ops = [
        (
            "fcmeq zero",
            FCMEQ_ZERO,
            [true, true, false, false, false, false, false, false],
        ),
        (
            "fcmge zero",
            FCMGE_ZERO,
            [true, true, true, false, true, false, true, false],
        ),
        (
            "fcmgt zero",
            FCMGT_ZERO,
            [false, false, true, false, true, false, true, false],
        ),
        (
            "fcmlt zero",
            FCMLT_ZERO,
            [false, false, false, true, false, true, false, true],
        ),
        (
            "fcmle zero",
            FCMLE_ZERO,
            [true, true, false, true, false, true, false, true],
        ),
    ];

    let mut cases = Vec::new();
    for form in FORMS {
        for (name, bases, mask) in register_ops {
            cases.push(Case::new(
                format!("{name} {form:?}"),
                form_insn(bases, form, 2),
                lhs,
                rhs,
                expected_mask(mask, form.lanes()),
            ));
        }
        for (name, bases, mask) in zero_ops {
            cases.push(Case::new(
                format!("{name} {form:?}"),
                form_insn(bases, form, 0),
                lhs,
                rhs,
                expected_mask(mask, form.lanes()),
            ));
        }
    }
    run_cases(&cases);
}

#[test]
fn fp16_compare_does_not_evaluate_inactive_lanes() {
    let mut cases = Vec::new();
    let scalar_operand = |lane0| pack_lanes([lane0, SNAN, SNAN, SNAN, SNAN, SNAN, SNAN, SNAN]);
    let scalar_register_ops = [
        ("fcmeq scalar", FCMEQ_REG.1, 0x3c00, 0x3c00),
        ("fcmge scalar", FCMGE_REG.1, 0x4000, 0x3c00),
        ("fcmgt scalar", FCMGT_REG.1, 0x4000, 0x3c00),
        ("facge scalar", FACGE_REG.1, 0xbc00, 0x3c00),
        ("facgt scalar", FACGT_REG.1, 0xc000, 0x3c00),
    ];
    for (name, base, lhs0, rhs0) in scalar_register_ops {
        cases.push(Case::new(
            name,
            encode_regs(base, 2, 1, 0),
            scalar_operand(lhs0),
            scalar_operand(rhs0),
            expected_mask([true; 8], Form::Scalar.lanes()),
        ));
    }

    let scalar_zero_ops = [
        ("fcmeq scalar zero", FCMEQ_ZERO.1, 0x0000),
        ("fcmge scalar zero", FCMGE_ZERO.1, 0x0000),
        ("fcmgt scalar zero", FCMGT_ZERO.1, 0x3c00),
        ("fcmlt scalar zero", FCMLT_ZERO.1, 0xbc00),
        ("fcmle scalar zero", FCMLE_ZERO.1, 0x8000),
    ];
    for (name, base, lhs0) in scalar_zero_ops {
        cases.push(Case::new(
            name,
            encode_regs(base, 0, 1, 0),
            scalar_operand(lhs0),
            [0; 2],
            expected_mask([true; 8], Form::Scalar.lanes()),
        ));
    }

    let vector_lhs = pack_lanes([0x3c00, 0x3c00, 0x4000, 0xc000, SNAN, SNAN, SNAN, SNAN]);
    let vector_rhs = pack_lanes([0x3c00, 0x0000, 0x3c00, 0x3c00, SNAN, SNAN, SNAN, SNAN]);
    let vector_register_ops = [
        ("fcmeq vector4", FCMEQ_REG, [true, false, false, false]),
        ("fcmge vector4", FCMGE_REG, [true, true, true, false]),
        ("fcmgt vector4", FCMGT_REG, [false, true, true, false]),
        ("facge vector4", FACGE_REG, [true, true, true, true]),
        ("facgt vector4", FACGT_REG, [false, true, true, true]),
    ];
    for (name, bases, low_mask) in vector_register_ops {
        let mask = [
            low_mask[0],
            low_mask[1],
            low_mask[2],
            low_mask[3],
            false,
            false,
            false,
            false,
        ];
        cases.push(Case::new(
            name,
            form_insn(bases, Form::Vector4, 2),
            vector_lhs,
            vector_rhs,
            expected_mask(mask, Form::Vector4.lanes()),
        ));
    }

    let zero_lhs = pack_lanes([0x0000, 0x0000, 0x3c00, 0xbc00, SNAN, SNAN, SNAN, SNAN]);
    let vector_zero_ops = [
        ("fcmeq vector4 zero", FCMEQ_ZERO, [true, true, false, false]),
        ("fcmge vector4 zero", FCMGE_ZERO, [true, true, true, false]),
        (
            "fcmgt vector4 zero",
            FCMGT_ZERO,
            [false, false, true, false],
        ),
        (
            "fcmlt vector4 zero",
            FCMLT_ZERO,
            [false, false, false, true],
        ),
        ("fcmle vector4 zero", FCMLE_ZERO, [true, true, false, true]),
    ];
    for (name, bases, low_mask) in vector_zero_ops {
        let mask = [
            low_mask[0],
            low_mask[1],
            low_mask[2],
            low_mask[3],
            false,
            false,
            false,
            false,
        ];
        cases.push(Case::new(
            name,
            form_insn(bases, Form::Vector4, 0),
            zero_lhs,
            vector_rhs,
            expected_mask(mask, Form::Vector4.lanes()),
        ));
    }
    run_cases(&cases);
}

fn nan_operand(form: Form, nan: u16) -> [u64; 2] {
    match form {
        Form::Vector4 => pack_lanes([nan, nan, nan, nan, SNAN, SNAN, SNAN, SNAN]),
        Form::Vector8 => pack_lanes([nan; 8]),
        Form::Scalar => pack_lanes([nan, SNAN, SNAN, SNAN, SNAN, SNAN, SNAN, SNAN]),
    }
}

fn normal_operand(form: Form) -> [u64; 2] {
    match form {
        Form::Vector4 => pack_lanes([0x3c00, 0x3c00, 0x3c00, 0x3c00, SNAN, SNAN, SNAN, SNAN]),
        Form::Vector8 => pack_lanes([0x3c00; 8]),
        Form::Scalar => pack_lanes([0x3c00, SNAN, SNAN, SNAN, SNAN, SNAN, SNAN, SNAN]),
    }
}

#[test]
fn fp16_compare_nan_and_exception_flags_match_softfloat() {
    let mut cases = Vec::new();
    let register_ops = [
        ("fcmeq register", FCMEQ_REG, false),
        ("fcmge register", FCMGE_REG, true),
        ("fcmgt register", FCMGT_REG, true),
        ("facge register", FACGE_REG, true),
        ("facgt register", FACGT_REG, true),
    ];
    let zero_ops = [
        ("fcmeq zero", FCMEQ_ZERO, false),
        ("fcmge zero", FCMGE_ZERO, true),
        ("fcmgt zero", FCMGT_ZERO, true),
        ("fcmlt zero", FCMLT_ZERO, true),
        ("fcmle zero", FCMLE_ZERO, true),
    ];

    for form in FORMS {
        for (name, bases, invalid_on_qnan) in register_ops {
            let insn = form_insn(bases, form, 2);
            let normal = normal_operand(form);
            let quiet = nan_operand(form, QNAN);
            let signaling = nan_operand(form, SNAN);

            for (side, lhs, rhs, raises_invalid) in [
                ("lhs qnan", quiet, normal, invalid_on_qnan),
                ("rhs qnan", normal, quiet, invalid_on_qnan),
                ("lhs snan", signaling, normal, true),
                ("rhs snan", normal, signaling, true),
            ] {
                let expected_fpsr = if raises_invalid {
                    FPSR_TEST | IOC
                } else {
                    FPSR_TEST
                };
                cases.push(
                    Case::new(format!("{name} {form:?} {side}"), insn, lhs, rhs, [0, 0])
                        .flags(FPSR_TEST, expected_fpsr),
                );
            }
        }

        for (name, bases, invalid_on_qnan) in zero_ops {
            let insn = form_insn(bases, form, 0);
            for (kind, nan, raises_invalid) in
                [("qnan", QNAN, invalid_on_qnan), ("snan", SNAN, true)]
            {
                let expected_fpsr = if raises_invalid {
                    FPSR_TEST | IOC
                } else {
                    FPSR_TEST
                };
                cases.push(
                    Case::new(
                        format!("{name} {form:?} {kind}"),
                        insn,
                        nan_operand(form, nan),
                        [0, 0],
                        [0, 0],
                    )
                    .flags(FPSR_TEST, expected_fpsr),
                );
            }
        }
    }
    run_cases(&cases);
}

#[test]
fn fp16_compare_flushes_subnormals_with_fz16_and_preserves_fpcr() {
    let lhs = pack_lanes([
        0x0001, // +subnormal
        0x8001, // -subnormal
        0x0000, // +0.0
        0x8000, // -0.0
        0x3c00, // +1.0
        0xbc00, // -1.0
        0x0001, // +subnormal
        0x8001, // -subnormal
    ]);
    let rhs_zero = pack_lanes([0; 8]);

    let zero_ops = [
        (
            "fcmeq zero",
            FCMEQ_ZERO,
            [false, false, true, true, false, false, false, false],
            [true, true, true, true, false, false, true, true],
        ),
        (
            "fcmge zero",
            FCMGE_ZERO,
            [true, false, true, true, true, false, true, false],
            [true, true, true, true, true, false, true, true],
        ),
        (
            "fcmgt zero",
            FCMGT_ZERO,
            [true, false, false, false, true, false, true, false],
            [false, false, false, false, true, false, false, false],
        ),
        (
            "fcmlt zero",
            FCMLT_ZERO,
            [false, true, false, false, false, true, false, true],
            [false, false, false, false, false, true, false, false],
        ),
        (
            "fcmle zero",
            FCMLE_ZERO,
            [false, true, true, true, false, true, false, true],
            [true, true, true, true, false, true, true, true],
        ),
    ];
    let facade_ops = [
        (
            "facge register",
            FACGE_REG,
            [true, true, true, true, true, true, true, true],
            [true, true, true, true, true, true, true, true],
        ),
        (
            "facgt register",
            FACGT_REG,
            [true, true, false, false, true, true, true, true],
            [false, false, false, false, true, true, false, false],
        ),
    ];

    let mut cases = Vec::new();
    for flush in [false, true] {
        let fpcr = FPCR_TEST | if flush { FZ16 } else { 0 };
        for form in FORMS {
            for (name, bases, strict_mask, flushed_mask) in zero_ops {
                let mask = if flush { flushed_mask } else { strict_mask };
                cases.push(
                    Case::new(
                        format!("{name} {form:?} flush={flush}"),
                        form_insn(bases, form, 0),
                        lhs,
                        rhs_zero,
                        expected_mask(mask, form.lanes()),
                    )
                    .fpcr(fpcr)
                    .flags(FPSR_TEST_NO_IDC, FPSR_TEST_NO_IDC),
                );
            }
            for (name, bases, strict_mask, flushed_mask) in facade_ops {
                let mask = if flush { flushed_mask } else { strict_mask };
                cases.push(
                    Case::new(
                        format!("{name} {form:?} flush={flush}"),
                        form_insn(bases, form, 2),
                        lhs,
                        rhs_zero,
                        expected_mask(mask, form.lanes()),
                    )
                    .fpcr(fpcr)
                    .flags(FPSR_TEST_NO_IDC, FPSR_TEST_NO_IDC),
                );
            }
        }
    }

    let positive_zero = pack_lanes([0x0000; 8]);
    let negative_subnormal = pack_lanes([0x8001; 8]);
    for flush in [false, true] {
        let fpcr = FPCR_TEST | if flush { FZ16 } else { 0 };
        let equal_expected = if flush {
            expected_mask([true; 8], Form::Vector8.lanes())
        } else {
            [0, 0]
        };
        cases.push(
            Case::new(
                format!("fcmeq register flush rhs={flush}"),
                form_insn(FCMEQ_REG, Form::Vector8, 2),
                positive_zero,
                negative_subnormal,
                equal_expected,
            )
            .fpcr(fpcr)
            .flags(FPSR_TEST_NO_IDC, FPSR_TEST_NO_IDC),
        );

        let gt_expected = if flush {
            [0, 0]
        } else {
            expected_mask([true; 8], Form::Vector4.lanes())
        };
        cases.push(
            Case::new(
                format!("fcmgt register flush rhs={flush}"),
                form_insn(FCMGT_REG, Form::Vector4, 2),
                positive_zero,
                negative_subnormal,
                gt_expected,
            )
            .fpcr(fpcr)
            .flags(FPSR_TEST_NO_IDC, FPSR_TEST_NO_IDC),
        );
    }
    run_cases(&cases);
}
