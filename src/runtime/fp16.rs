//! Software fallback for ARMv8.2-A FEAT_FP16 Advanced SIMD instructions not
//! yet decoded by Dynarmic (e.g. RenderBox's `fcmgt v0.4h`, `fadd.4h`, etc.).
use crate::dynarmic::ThreadContext;

fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let frac = u32::from(bits & 0x3ff);
    let out = match exp {
        0 => {
            if frac == 0 {
                sign
            } else {
                let shift = frac.leading_zeros() - 21;
                let norm = (frac << shift) & 0x3ff;
                sign | ((127 - 14 - shift) << 23) | (norm << 13)
            }
        }
        0x1f => sign | (0xff << 23) | (frac << 13),
        _ => sign | ((exp + 112) << 23) | (frac << 13),
    };
    f32::from_bits(out)
}

fn f32_to_f16(val: f32) -> u16 {
    f64_to_f16(f64::from(val))
}

fn f64_to_f16(val: f64) -> u16 {
    let bits = val.to_bits();
    let sign = ((bits >> 48) & 0x8000) as u16;
    let exp = ((bits >> 52) & 0x7ff) as i32 - 1023;
    let frac = bits & ((1_u64 << 52) - 1);
    if val.is_nan() {
        return sign | 0x7e00 | (frac >> 42) as u16;
    }
    if exp > 15 {
        return sign | 0x7c00;
    }
    if exp < -25 {
        return sign;
    }
    // For normal values the hidden leading 1 contributes one exponent
    // unit. For subnormals shift it into the fraction instead.
    let significand = frac | (1_u64 << 52);
    let shift = 42 + (-14 - exp).max(0);
    let halfway = 1_u64 << (shift - 1);
    let rem = significand & ((1_u64 << shift) - 1);
    let mut rounded = (significand >> shift) as u16;
    if rem > halfway || (rem == halfway && rounded & 1 != 0) {
        rounded += 1;
    }
    sign | ((((exp + 14).max(0) as u16) << 10) + rounded)
}

fn lanes(vec: [u64; 2]) -> [u16; 8] {
    let mut out = [0u16; 8];
    for i in 0..4 {
        out[i] = (vec[0] >> (i * 16)) as u16;
        out[i + 4] = (vec[1] >> (i * 16)) as u16;
    }
    out
}

fn pack(vals: [u16; 8], count: usize) -> [u64; 2] {
    let mut lo = 0u64;
    let mut hi = 0u64;
    for (i, &v) in vals.iter().take(count.min(4)).enumerate() {
        lo |= u64::from(v) << (i * 16);
    }
    if count > 4 {
        for (i, &v) in vals[4..count].iter().enumerate() {
            hi |= u64::from(v) << (i * 16);
        }
    }
    [lo, hi]
}

fn fp_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_positive() || b.is_sign_positive() {
            0.0
        } else {
            -0.0
        }
    } else if a > b {
        a
    } else {
        b
    }
}

fn fp_min(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == 0.0 && b == 0.0 {
        if a.is_sign_negative() || b.is_sign_negative() {
            -0.0
        } else {
            0.0
        }
    } else if a < b {
        a
    } else {
        b
    }
}

fn fp_maxnm(a: f32, b: f32) -> f32 {
    if a.is_nan() {
        b
    } else if b.is_nan() {
        a
    } else {
        fp_max(a, b)
    }
}

fn fp_minnm(a: f32, b: f32) -> f32 {
    if a.is_nan() {
        b
    } else if b.is_nan() {
        a
    } else {
        fp_min(a, b)
    }
}

fn fmulx(a: f32, b: f32) -> f32 {
    if (a == 0.0 && b.is_infinite()) || (a.is_infinite() && b == 0.0) {
        if a.is_sign_negative() ^ b.is_sign_negative() {
            -2.0
        } else {
            2.0
        }
    } else {
        a * b
    }
}

// All operands are exact binary16 values. Keep the product and sum at
// binary64 precision until the one final rounding to half. A binary32
// intermediate can round to the wrong side of a binary16 midpoint.
fn fused(acc: u16, n: u16, m: u16, subtract: bool) -> u16 {
    let n = f64::from(f16_to_f32(n));
    let m = f64::from(f16_to_f32(m));
    let acc = f64::from(f16_to_f32(acc));
    f64_to_f16((if subtract { -n } else { n }).mul_add(m, acc))
}

fn mask(predicate: bool) -> u16 {
    if predicate { u16::MAX } else { 0 }
}

/// Emulate an unimplemented FEAT_FP16 instruction with round-to-nearest,
/// ties-to-even arithmetic. As with the other software FP16 operations,
/// this fallback does not model FPCR overrides or update exception flags.
pub(super) fn try_emulate(ctx: &mut ThreadContext, insn: u32) -> bool {
    let rd = (insn & 31) as usize;
    let rn = ((insn >> 5) & 31) as usize;
    let rm = ((insn >> 16) & 31) as usize;
    // SCVTF/UCVTF Hd, Wn|Xn. The general-register source may be WZR
    // or XZR, whereas Hd=31 names an ordinary SIMD register. Fix type=11
    // and all six scale bits so fixed-point conversions cannot match.
    if insn & 0x7ffe_fc00 == 0x1ee2_0000 {
        let raw = ctx.x.get(rn).copied().unwrap_or(0);
        let wide = insn >> 31 != 0;
        let unsigned = insn & (1 << 16) != 0;
        let value = match (wide, unsigned) {
            (false, false) => f64::from(raw as i32),
            (false, true) => f64::from(raw as u32),
            (true, false) => raw as i64 as f64,
            (true, true) => raw as f64,
        };
        ctx.v[rd] = [u64::from(f64_to_f16(value)), 0];
        ctx.pc = ctx.pc.wrapping_add(4);
        return true;
    }
    // Scalar encodings require Q=1. Select the width before ignoring
    // bits 30 and 28 in the matching scalar/vector operations below.
    let count = match insn >> 24 {
        0x0e | 0x2e | 0x0f | 0x2f => 4,
        0x4e | 0x6e | 0x4f | 0x6f => 8,
        0x5e | 0x7e | 0x5f | 0x7f => 1,
        _ => return false,
    };
    let vector = count > 1;
    let vn = lanes(ctx.v[rn]);
    let vd = lanes(ctx.v[rd]);
    let mut out = [0u16; 8];

    if (insn & 0x0fc0_0400) == 0x0f00_0000 {
        // Indexed half element: ... 1111 00LM mmmm opcode H0 Rn Rd.
        // M is the low bit of H:L:M, not the high bit of Rm. Even a
        // 64-bit result may use a multiplier from the upper four lanes.
        let index = (((insn >> 9) & 4) | ((insn >> 20) & 3)) as usize;
        let m = lanes(ctx.v[rm & 15])[index];
        let op = insn & 0xafc0_f400;
        for i in 0..count {
            out[i] = match op {
                0x0f00_1000 => fused(vd[i], vn[i], m, false), // FMLA
                0x0f00_5000 => fused(vd[i], vn[i], m, true),  // FMLS
                0x0f00_9000 => f32_to_f16(f16_to_f32(vn[i]) * f16_to_f32(m)),
                0x2f00_9000 => f32_to_f16(fmulx(f16_to_f32(vn[i]), f16_to_f32(m))),
                _ => return false,
            };
        }
    } else if (insn & 0x0f60_8400) == 0x0e40_0400 {
        // Three same: ... 1110 a10 Rm 0 opcode 1 Rn Rd.
        let vm = lanes(ctx.v[rm]);
        let op = insn & 0xafe0_fc00;
        for i in 0..count {
            let (x, y) = (f16_to_f32(vn[i]), f16_to_f32(vm[i]));
            out[i] = match op {
                0x0e40_0400 if vector => f32_to_f16(fp_maxnm(x, y)),
                0x0ec0_0400 if vector => f32_to_f16(fp_minnm(x, y)),
                0x0e40_0c00 if vector => fused(vd[i], vn[i], vm[i], false),
                0x0ec0_0c00 if vector => fused(vd[i], vn[i], vm[i], true),
                0x0e40_1400 if vector => f32_to_f16(x + y),
                0x0ec0_1400 if vector => f32_to_f16(x - y),
                0x0e40_1c00 => f32_to_f16(fmulx(x, y)),
                0x0e40_2400 => mask(x == y),
                0x0e40_3400 if vector => f32_to_f16(fp_max(x, y)),
                0x0ec0_3400 if vector => f32_to_f16(fp_min(x, y)),
                0x2e40_1c00 if vector => f32_to_f16(x * y),
                0x2e40_3c00 if vector => f32_to_f16(x / y),
                0x2ec0_1400 => f32_to_f16((x - y).abs()),
                0x2e40_2400 => mask(x >= y),
                0x2e40_2c00 => mask(x.abs() >= y.abs()),
                0x2ec0_2400 => mask(x > y),
                0x2ec0_2c00 => mask(x.abs() > y.abs()),
                // Pairwise results concatenate reductions of Rn then Rm.
                0x2e40_0400 | 0x2ec0_0400 | 0x2e40_1400 | 0x2e40_3400 | 0x2ec0_3400 if vector => {
                    let source = if i < count / 2 { vn } else { vm };
                    pair(op, &source, (i * 2) % count)
                }
                _ => return false,
            };
        }
    } else {
        // Two-register miscellaneous and scalar pairwise. Keep bit 15
        // set for comparisons with zero (e.g. FCMLT ... 1110 10 Rn Rd).
        let op = insn & 0xafff_fc00;
        for i in 0..count {
            let x = f16_to_f32(vn[i]);
            out[i] = match op {
                // SCVTF/UCVTF Hd, Hn and Vd.4H|8H, Vn.4H|8H.
                0x0e79_d800 => f32_to_f16(f32::from(vn[i] as i16)),
                0x2e79_d800 => f32_to_f16(f32::from(vn[i])),
                // FCVT{N,M,A,P,Z}{S,U}. Rust's saturating casts also map
                // NaN to zero, matching the integer result on invalid input.
                0x0e79_a800 => x.round_ties_even() as i16 as u16,
                0x2e79_a800 => x.round_ties_even() as u16,
                0x0e79_b800 => x.floor() as i16 as u16,
                0x2e79_b800 => x.floor() as u16,
                0x0e79_c800 => x.round() as i16 as u16,
                0x2e79_c800 => x.round() as u16,
                0x0ef9_a800 => x.ceil() as i16 as u16,
                0x2ef9_a800 => x.ceil() as u16,
                0x0ef9_b800 => x as i16 as u16,
                0x2ef9_b800 => x as u16,
                0x0ef8_c800 => mask(x > 0.0),
                0x0ef8_d800 => mask(x == 0.0),
                0x0ef8_e800 => mask(x < 0.0),
                0x2ef8_c800 => mask(x >= 0.0),
                0x2ef8_d800 => mask(x <= 0.0),
                0x0ef8_f800 if vector => vn[i] & 0x7fff, // FABS
                0x2ef8_f800 if vector => vn[i] ^ 0x8000, // FNEG
                0x2ef9_f800 if vector => f32_to_f16(x.sqrt()), // FSQRT
                0x0e30_c800 | 0x0eb0_c800 | 0x0e30_d800 | 0x0e30_f800 | 0x0eb0_f800 if !vector => {
                    pair(op, &vn, 0)
                }
                _ => return false,
            };
        }
    }
    ctx.v[rd] = pack(out, count);
    ctx.pc = ctx.pc.wrapping_add(4);
    true
}

fn pair(op: u32, src: &[u16; 8], index: usize) -> u16 {
    let x = f16_to_f32(src[index]);
    let y = f16_to_f32(src[index + 1]);
    f32_to_f16(match op {
        0x2e40_0400 | 0x0e30_c800 => fp_maxnm(x, y),
        0x2ec0_0400 | 0x0eb0_c800 => fp_minnm(x, y),
        0x2e40_1400 | 0x0e30_d800 => x + y,
        0x2e40_3400 | 0x0e30_f800 => fp_max(x, y),
        0x2ec0_3400 | 0x0eb0_f800 => fp_min(x, y),
        _ => unreachable!(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fp16_fcmgt_4h_matches_renderbox_instruction() {
        let mut ctx = ThreadContext {
            pc: 0x196e2bf64,
            ..Default::default()
        };
        // v12.4h = [0.0, 1.0, -1.0, NaN], v10.4h = [-1.0, 1.0, -2.0, 0.0]
        ctx.v[12] = pack(
            [
                f32_to_f16(0.0),
                f32_to_f16(1.0),
                f32_to_f16(-1.0),
                0x7e00,
                0,
                0,
                0,
                0,
            ],
            4,
        );
        ctx.v[10] = pack(
            [
                f32_to_f16(-1.0),
                f32_to_f16(1.0),
                f32_to_f16(-2.0),
                f32_to_f16(0.0),
                0,
                0,
                0,
                0,
            ],
            4,
        );
        ctx.v[0] = [0xdead, 0xbeef];
        // fcmgt v0.4h, v12.4h, v10.4h
        assert!(try_emulate(&mut ctx, 0x2eca_2580));
        assert_eq!(ctx.pc, 0x196e2bf68);
        assert_eq!(
            lanes(ctx.v[0]),
            [0xffff, 0x0000, 0xffff, 0x0000, 0, 0, 0, 0]
        );
    }

    #[test]
    fn fp16_arithmetic_and_zero_compare_work() {
        let mut ctx = ThreadContext {
            pc: 0x1000,
            ..Default::default()
        };
        ctx.v[1] = pack(
            [
                f32_to_f16(1.5),
                f32_to_f16(-2.0),
                f32_to_f16(0.25),
                f32_to_f16(4.0),
                0,
                0,
                0,
                0,
            ],
            4,
        );
        ctx.v[2] = pack(
            [
                f32_to_f16(0.5),
                f32_to_f16(3.0),
                f32_to_f16(-0.25),
                f32_to_f16(2.0),
                0,
                0,
                0,
                0,
            ],
            4,
        );
        // fadd v0.4h, v1.4h, v2.4h: 0000_1110_010_00010_000101_00001_00000 = 0x0e421420
        assert!(try_emulate(&mut ctx, 0x0e42_1420));
        let got: Vec<f32> = lanes(ctx.v[0])[..4]
            .iter()
            .map(|&h| f16_to_f32(h))
            .collect();
        assert_eq!(got, vec![2.0, 1.0, 0.0, 6.0]);
        assert_eq!(ctx.pc, 0x1004);

        // fmul v3.4h, v1.4h, v2.4h: 0010_1110_010_00010_000111_00001_00011 = 0x2e421c23
        assert!(try_emulate(&mut ctx, 0x2e42_1c23));
        let got: Vec<f32> = lanes(ctx.v[3])[..4]
            .iter()
            .map(|&h| f16_to_f32(h))
            .collect();
        assert_eq!(got, vec![0.75, -6.0, -0.0625, 8.0]);
    }

    #[test]
    fn indexed_fmul_uses_the_renderbox_source_lane_and_clears_upper_bits() {
        let mut ctx = ThreadContext::default();
        ctx.v[3] = pack([0x3c00, 0xbc00, 0x3800, 0x4000, 0, 0, 0, 0], 8);
        ctx.v[0] = [u64::MAX; 2];
        // fmul v0.4h, v3.4h, v3.h[3]
        assert!(try_emulate(&mut ctx, 0x0f33_9060));
        assert_eq!(
            lanes(ctx.v[0]),
            [0x4000, 0xc000, 0x3c00, 0x4400, 0, 0, 0, 0]
        );
        ctx.v[1] = [u64::MAX; 2];
        // fmul h1, h0, v0.h[3]
        assert!(try_emulate(&mut ctx, 0x5f30_9001));
        assert_eq!(ctx.v[1], [0x4800, 0]);
        assert_eq!(ctx.pc, 8);
    }

    #[test]
    fn indexed_high_lanes_can_alias_the_destination() {
        let mut ctx = ThreadContext::default();
        ctx.v[1] = pack([0x4000; 8], 8);
        ctx.v[15] = pack([0, 0, 0, 0, 0, 0, 0, 0x4200], 8);
        // fmul v15.8h, v1.8h, v15.h[7]
        assert!(try_emulate(&mut ctx, 0x4f3f_982f));
        assert_eq!(lanes(ctx.v[15]), [0x4600; 8]);
        // fmulx h0, h1, v0.h[4] with -0 * +infinity
        ctx.v[1] = [0x8000, 0];
        ctx.v[0] = [0, 0x7c00];
        assert!(try_emulate(&mut ctx, 0x7f00_9820));
        assert_eq!(ctx.v[0], [0xc000, 0]);
    }

    #[test]
    fn multiply_accumulates_round_once_and_subtract_the_product() {
        let mut ctx = ThreadContext::default();
        for word in [0x0e42_0c20, 0x4f32_1820] {
            // FMLA vector and indexed
            // Product 21800 is halfway between adjacent half values;
            // adding the tiny positive accumulator must round upward.
            ctx.v[0] = pack([0x0a8c; 8], 8);
            ctx.v[1] = pack([0x5900; 8], 8);
            ctx.v[2] = pack([0x5842; 8], 8);
            assert!(try_emulate(&mut ctx, word));
            assert_eq!(lanes(ctx.v[0])[0], 0x7553);
        }
        for word in [0x0ec2_0c20, 0x5f02_5020] {
            // FMLS vector and scalar indexed
            ctx.v[0] = pack([0x3c00; 8], 8);
            ctx.v[1] = pack([0x4000; 8], 8);
            ctx.v[2] = pack([0x4200; 8], 8);
            assert!(try_emulate(&mut ctx, word));
            assert_eq!(lanes(ctx.v[0])[0], 0xc500);
        }
    }

    #[test]
    fn zero_comparisons_and_pairwise_add_match_renderbox() {
        let mut ctx = ThreadContext::default();
        ctx.v[0] = pack([0xbc00, 0x8000, 0x3c00, 0x7e00, 0, 0, 0, 0], 4);
        assert!(try_emulate(&mut ctx, 0x0ef8_e803)); // fcmlt v3.4h, v0.4h, #0
        assert_eq!(ctx.v[3], [0xffff, 0]);
        ctx.v[4] = ctx.v[0];
        assert!(try_emulate(&mut ctx, 0x2ef8_f882)); // fneg v2.4h, v4.4h
        assert_eq!(lanes(ctx.v[2]), [0x3c00, 0, 0xbc00, 0xfe00, 0, 0, 0, 0]);
        assert!(try_emulate(&mut ctx, 0x5e30_d842)); // faddp h2, v2.2h
        assert_eq!(ctx.v[2], [0x3c00, 0]);
    }

    #[test]
    fn reserved_or_other_precision_encodings_do_not_modify_state() {
        let mut ctx = ThreadContext::default();
        ctx.v[0] = [u64::MAX; 2];
        let before = ctx.v;
        for word in [
            0x0f42_9020,
            0x4f82_9020,
            0x2f02_1020,
            0x2f02_9420,
            0x0e78_4820,
            0x5e42_0c20,
            0x5ef8_f820,
            0x5eb0_d820,
            0x1f30_9001,
        ] {
            assert!(!try_emulate(&mut ctx, word), "{word:#x}");
            assert_eq!(ctx.pc, 0);
            assert_eq!(ctx.v, before);
        }
    }

    #[test]
    fn renderbox_ucvtf_reads_x_and_w_registers_and_zeroes_upper_lanes() {
        let mut ctx = ThreadContext::default();
        ctx.v[0] = [u64::MAX; 2];
        ctx.x[22] = 3;
        assert!(try_emulate(&mut ctx, 0x9ee3_02c0)); // ucvtf h0, x22
        assert_eq!(ctx.v[0], [0x4200, 0]);
        ctx.x[20] = 1 << 32;
        assert!(try_emulate(&mut ctx, 0x9ee3_0280)); // ucvtf h0, x20
        assert_eq!(ctx.v[0], [0x7c00, 0]);
        ctx.x[8] = (1 << 32) + 2049;
        assert!(try_emulate(&mut ctx, 0x1ee3_0100)); // ucvtf h0, w8
        assert_eq!(ctx.v[0], [0x6800, 0]); // halfway rounds to even 2048
        ctx.x[0] = 1;
        assert!(try_emulate(&mut ctx, 0x1ee3_0000)); // ucvtf h0, w0
        assert_eq!(ctx.v[0], [0x3c00, 0]);
        assert_eq!(ctx.pc, 16);
    }

    #[test]
    fn scalar_integer_sources_obey_sign_and_register_width() {
        let mut ctx = ThreadContext::default();
        ctx.x[1] = u64::from(u32::MAX);
        assert!(try_emulate(&mut ctx, 0x1ee2_0020)); // scvtf h0, w1
        assert_eq!(ctx.v[0], [0xbc00, 0]);
        assert!(try_emulate(&mut ctx, 0x9ee2_0020)); // scvtf h0, x1
        assert_eq!(ctx.v[0], [0x7c00, 0]);
        ctx.sp = 8;
        assert!(try_emulate(&mut ctx, 0x9ee3_03e0)); // ucvtf h0, xzr
        assert_eq!(ctx.v[0], [0, 0]);
        ctx.x[0] = 2;
        assert!(try_emulate(&mut ctx, 0x1ee3_001f)); // ucvtf h31, w0
        assert_eq!(ctx.v[31], [0x4000, 0]);
        let before = ctx.clone();
        for word in [0x1e23_0000, 0x9e63_0000, 0x1ee7_0420, 0x1ec3_fc20] {
            assert!(!try_emulate(&mut ctx, word));
            assert_eq!(ctx, before);
        }
    }

    #[test]
    fn simd_integer_conversions_respect_lane_count_sign_and_rounding() {
        let mut ctx = ThreadContext::default();
        ctx.v[1] = pack([0xffff, 1, 2, 3, 4, 5, 6, 7], 8);
        assert!(try_emulate(&mut ctx, 0x5e79_d820)); // scvtf h0, h1
        assert_eq!(ctx.v[0], [0xbc00, 0]);
        assert!(try_emulate(&mut ctx, 0x2e79_d820)); // ucvtf v0.4h, v1.4h
        assert_eq!(
            lanes(ctx.v[0]),
            [0x7c00, 0x3c00, 0x4000, 0x4200, 0, 0, 0, 0]
        );
        assert!(try_emulate(&mut ctx, 0x4e79_d820)); // scvtf v0.8h, v1.8h
        assert_eq!(
            lanes(ctx.v[0]),
            [
                0xbc00, 0x3c00, 0x4000, 0x4200, 0x4400, 0x4500, 0x4600, 0x4700
            ]
        );
        ctx.v[1] = pack([0x4100, 0xc100, 0x7e00, 0x7c00, 0xfc00, 0, 0, 0], 8);
        assert!(try_emulate(&mut ctx, 0x4e79_a820)); // fcvtns v0.8h, v1.8h
        assert_eq!(lanes(ctx.v[0]), [2, 0xfffe, 0, 0x7fff, 0x8000, 0, 0, 0]);
        assert!(try_emulate(&mut ctx, 0x2e79_c820)); // fcvtau v0.4h, v1.4h
        assert_eq!(lanes(ctx.v[0]), [3, 0, 0, 0xffff, 0, 0, 0, 0]);
    }

    #[test]
    fn all_finite_half_values_round_trip() {
        for bits in 0..=u16::MAX {
            let value = f16_to_f32(bits);
            if value.is_finite() {
                assert_eq!(f32_to_f16(value), bits);
            }
        }
        assert_eq!(f64_to_f16(2.0_f64.powi(-25)), 0);
        assert_eq!(f64_to_f16(65520.0), 0x7c00);
    }
}
