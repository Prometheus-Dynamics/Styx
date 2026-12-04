//! AArch64 NEON leaf for the JPEG 8x8 forward DCT and quantisation
//! ([`crate::jpeg::fdct_quant_band`]).
//!
//! Computes the exact integer arithmetic of [`crate::jpeg::fdct_quant_block`] using the even/odd
//! symmetric butterfly of [`crate::jpeg::FDCT`], widening 16x16->32 multiply-accumulates, and
//! precomputed 31-bit fixed-point reciprocals (zero integer divisions). Every intermediate
//! sample difference (`[-128, 127]`), row-pass output (`[-2897, 2897]`), and column butterfly
//! sum/difference (`[-23176, 23176]`) fits signed `i16` without overflow, so all 8 lanes travel
//! in eight `int16x8_t` registers. Output is bit-for-bit identical to the scalar oracle.

use core::arch::aarch64::*;

/// Exact 8x8 `i16` in-register transpose across eight `int16x8_t` vectors (24 NEON instructions).
#[inline]
#[target_feature(enable = "neon")]
unsafe fn transpose_8x8_s16(r: &mut [int16x8_t; 8]) {
    let a0 = vtrn1q_s16(r[0], r[1]);
    let a1 = vtrn2q_s16(r[0], r[1]);
    let a2 = vtrn1q_s16(r[2], r[3]);
    let a3 = vtrn2q_s16(r[2], r[3]);
    let a4 = vtrn1q_s16(r[4], r[5]);
    let a5 = vtrn2q_s16(r[4], r[5]);
    let a6 = vtrn1q_s16(r[6], r[7]);
    let a7 = vtrn2q_s16(r[6], r[7]);

    let b0 = vreinterpretq_s16_s32(vtrn1q_s32(
        vreinterpretq_s32_s16(a0),
        vreinterpretq_s32_s16(a2),
    ));
    let b2 = vreinterpretq_s16_s32(vtrn2q_s32(
        vreinterpretq_s32_s16(a0),
        vreinterpretq_s32_s16(a2),
    ));
    let b1 = vreinterpretq_s16_s32(vtrn1q_s32(
        vreinterpretq_s32_s16(a1),
        vreinterpretq_s32_s16(a3),
    ));
    let b3 = vreinterpretq_s16_s32(vtrn2q_s32(
        vreinterpretq_s32_s16(a1),
        vreinterpretq_s32_s16(a3),
    ));
    let b4 = vreinterpretq_s16_s32(vtrn1q_s32(
        vreinterpretq_s32_s16(a4),
        vreinterpretq_s32_s16(a6),
    ));
    let b6 = vreinterpretq_s16_s32(vtrn2q_s32(
        vreinterpretq_s32_s16(a4),
        vreinterpretq_s32_s16(a6),
    ));
    let b5 = vreinterpretq_s16_s32(vtrn1q_s32(
        vreinterpretq_s32_s16(a5),
        vreinterpretq_s32_s16(a7),
    ));
    let b7 = vreinterpretq_s16_s32(vtrn2q_s32(
        vreinterpretq_s32_s16(a5),
        vreinterpretq_s32_s16(a7),
    ));

    r[0] = vreinterpretq_s16_s64(vtrn1q_s64(
        vreinterpretq_s64_s16(b0),
        vreinterpretq_s64_s16(b4),
    ));
    r[4] = vreinterpretq_s16_s64(vtrn2q_s64(
        vreinterpretq_s64_s16(b0),
        vreinterpretq_s64_s16(b4),
    ));
    r[1] = vreinterpretq_s16_s64(vtrn1q_s64(
        vreinterpretq_s64_s16(b1),
        vreinterpretq_s64_s16(b5),
    ));
    r[5] = vreinterpretq_s16_s64(vtrn2q_s64(
        vreinterpretq_s64_s16(b1),
        vreinterpretq_s64_s16(b5),
    ));
    r[2] = vreinterpretq_s16_s64(vtrn1q_s64(
        vreinterpretq_s64_s16(b2),
        vreinterpretq_s64_s16(b6),
    ));
    r[6] = vreinterpretq_s16_s64(vtrn2q_s64(
        vreinterpretq_s64_s16(b2),
        vreinterpretq_s64_s16(b6),
    ));
    r[3] = vreinterpretq_s16_s64(vtrn1q_s64(
        vreinterpretq_s64_s16(b3),
        vreinterpretq_s64_s16(b7),
    ));
    r[7] = vreinterpretq_s16_s64(vtrn2q_s64(
        vreinterpretq_s64_s16(b3),
        vreinterpretq_s64_s16(b7),
    ));
}

/// 8-wide 1D FDCT butterfly producing eight `(lo: int32x4_t, hi: int32x4_t)` accumulators with
/// `bias` already added.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn fdct_1d_widen(x: [int16x8_t; 8], bias: int32x4_t) -> [(int32x4_t, int32x4_t); 8] {
    let e0 = vaddq_s16(x[0], x[7]);
    let e1 = vaddq_s16(x[1], x[6]);
    let e2 = vaddq_s16(x[2], x[5]);
    let e3 = vaddq_s16(x[3], x[4]);

    let o0 = vsubq_s16(x[0], x[7]);
    let o1 = vsubq_s16(x[1], x[6]);
    let o2 = vsubq_s16(x[2], x[5]);
    let o3 = vsubq_s16(x[3], x[4]);

    let ee0 = vaddq_s16(e0, e3);
    let ee1 = vaddq_s16(e1, e2);
    let eo0 = vsubq_s16(e0, e3);
    let eo1 = vsubq_s16(e1, e2);

    let s04 = vaddq_s16(ee0, ee1);
    let d04 = vsubq_s16(ee0, ee1);

    let y0 = (
        vmlal_n_s16(bias, vget_low_s16(s04), 5793),
        vmlal_high_n_s16(bias, s04, 5793),
    );
    let y4 = (
        vmlal_n_s16(bias, vget_low_s16(d04), 5793),
        vmlal_high_n_s16(bias, d04, 5793),
    );
    let y2 = (
        vmlal_n_s16(
            vmlal_n_s16(bias, vget_low_s16(eo0), 7568),
            vget_low_s16(eo1),
            3135,
        ),
        vmlal_high_n_s16(vmlal_high_n_s16(bias, eo0, 7568), eo1, 3135),
    );
    let y6 = (
        vmlsl_n_s16(
            vmlal_n_s16(bias, vget_low_s16(eo0), 3135),
            vget_low_s16(eo1),
            7568,
        ),
        vmlsl_high_n_s16(vmlal_high_n_s16(bias, eo0, 3135), eo1, 7568),
    );

    let o0_lo = vget_low_s16(o0);
    let o1_lo = vget_low_s16(o1);
    let o2_lo = vget_low_s16(o2);
    let o3_lo = vget_low_s16(o3);

    let y1 = (
        vmlal_n_s16(
            vmlal_n_s16(
                vmlal_n_s16(vmlal_n_s16(bias, o0_lo, 8035), o1_lo, 6811),
                o2_lo,
                4551,
            ),
            o3_lo,
            1598,
        ),
        vmlal_high_n_s16(
            vmlal_high_n_s16(
                vmlal_high_n_s16(vmlal_high_n_s16(bias, o0, 8035), o1, 6811),
                o2,
                4551,
            ),
            o3,
            1598,
        ),
    );
    let y3 = (
        vmlsl_n_s16(
            vmlsl_n_s16(
                vmlsl_n_s16(vmlal_n_s16(bias, o0_lo, 6811), o1_lo, 1598),
                o2_lo,
                8035,
            ),
            o3_lo,
            4551,
        ),
        vmlsl_high_n_s16(
            vmlsl_high_n_s16(
                vmlsl_high_n_s16(vmlal_high_n_s16(bias, o0, 6811), o1, 1598),
                o2,
                8035,
            ),
            o3,
            4551,
        ),
    );
    let y5 = (
        vmlal_n_s16(
            vmlal_n_s16(
                vmlsl_n_s16(vmlal_n_s16(bias, o0_lo, 4551), o1_lo, 8035),
                o2_lo,
                1598,
            ),
            o3_lo,
            6811,
        ),
        vmlal_high_n_s16(
            vmlal_high_n_s16(
                vmlsl_high_n_s16(vmlal_high_n_s16(bias, o0, 4551), o1, 8035),
                o2,
                1598,
            ),
            o3,
            6811,
        ),
    );
    let y7 = (
        vmlsl_n_s16(
            vmlal_n_s16(
                vmlsl_n_s16(vmlal_n_s16(bias, o0_lo, 1598), o1_lo, 4551),
                o2_lo,
                6811,
            ),
            o3_lo,
            8035,
        ),
        vmlsl_high_n_s16(
            vmlal_high_n_s16(
                vmlsl_high_n_s16(vmlal_high_n_s16(bias, o0, 1598), o1, 4551),
                o2,
                6811,
            ),
            o3,
            8035,
        ),
    );

    [y0, y1, y2, y3, y4, y5, y6, y7]
}

/// Branchless bit-exact reciprocal quantisation of four `i32` DCT coefficients.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn quant4(f: int32x4_t, half: uint32x4_t, recip: uint32x4_t) -> int16x4_t {
    let sign = vshrq_n_s32::<31>(f);
    let abs = vreinterpretq_u32_s32(vabsq_s32(f));
    let n = vaddq_u32(abs, half);
    let p_lo = vmull_u32(vget_low_u32(n), vget_low_u32(recip));
    let p_hi = vmull_high_u32(n, recip);
    let mag = vreinterpretq_s32_u32(vcombine_u32(
        vshrn_n_u64::<31>(p_lo),
        vshrn_n_u64::<31>(p_hi),
    ));
    vmovn_s32(vsubq_s32(veorq_s32(mag, sign), sign))
}

/// # Safety
/// NEON is part of the AArch64 baseline; `band.len() >= 7 * stride + 8 * blocks`,
/// `out.len() >= 64 * blocks`, and every entry of `quant` is non-zero.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn fdct_quant_neon(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &[u16; 64],
    out: &mut [i16],
) {
    let zero_u = vdupq_n_u32(0);
    let mut half_lo = [zero_u; 8];
    let mut half_hi = [zero_u; 8];
    let mut recip_lo = [zero_u; 8];
    let mut recip_hi = [zero_u; 8];
    let mut h_arr = [0u32; 8];
    let mut r_arr = [0u32; 8];
    for v in 0..8 {
        for u in 0..8 {
            let q = quant[v * 8 + u];
            if q <= 2050 {
                h_arr[u] = u32::from(q >> 1);
                r_arr[u] = (((1u64 << 31) + u64::from(q) - 1) / u64::from(q)) as u32;
            } else {
                h_arr[u] = 0;
                r_arr[u] = 0;
            }
        }
        // SAFETY: local 8-element `u32` arrays hold two 4-element `uint32x4_t` vectors.
        unsafe {
            half_lo[v] = vld1q_u32(h_arr.as_ptr());
            half_hi[v] = vld1q_u32(h_arr.as_ptr().add(4));
            recip_lo[v] = vld1q_u32(r_arr.as_ptr());
            recip_hi[v] = vld1q_u32(r_arr.as_ptr().add(4));
        }
    }

    let c128 = vdupq_n_s16(128);
    let bias_row = vdupq_n_s32(1 << 10);
    let bias_col = vdupq_n_s32(1 << 16);
    let band_ptr = band.as_ptr();
    let out_ptr = out.as_mut_ptr();

    for i in 0..blocks {
        let mut r = [c128; 8];
        // SAFETY: caller asserted `band.len() >= 7 * stride + 8 * blocks` and
        // `out.len() >= 64 * blocks`.
        unsafe {
            let base = band_ptr.add(8 * i);
            for (row, dst) in r.iter_mut().enumerate() {
                let bytes = vld1_u8(base.add(row * stride));
                *dst = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(bytes)), c128);
            }
            transpose_8x8_s16(&mut r);
            let row_acc = fdct_1d_widen(r, bias_row);
            let mut t = [c128; 8];
            for u in 0..8 {
                t[u] = vcombine_s16(
                    vshrn_n_s32::<11>(row_acc[u].0),
                    vshrn_n_s32::<11>(row_acc[u].1),
                );
            }
            transpose_8x8_s16(&mut t);
            let col_acc = fdct_1d_widen(t, bias_col);

            let dst_base = out_ptr.add(64 * i);
            for v in 0..8 {
                let flo = vshrq_n_s32::<17>(col_acc[v].0);
                let fhi = vshrq_n_s32::<17>(col_acc[v].1);
                let qlo = quant4(flo, half_lo[v], recip_lo[v]);
                let qhi = quant4(fhi, half_hi[v], recip_hi[v]);
                vst1q_s16(dst_base.add(8 * v), vcombine_s16(qlo, qhi));
            }
        }
    }
}
