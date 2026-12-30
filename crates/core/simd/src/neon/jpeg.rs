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

use crate::ColorLayout;
use crate::jpeg::FdctQuant;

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
/// `bias` already added. All 7 basis constants live in two `int16x4_t` registers (`k_even` and
/// `k_odd`) via indexed `smlal`/`smlsl` instructions to minimise register pressure.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn fdct_1d_widen(
    x: [int16x8_t; 8],
    bias: int32x4_t,
    k_even: int16x4_t,
    k_odd: int16x4_t,
) -> [(int32x4_t, int32x4_t); 8] {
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

    // k_even = [5793, 7568, 3135, 0]
    let y0 = (
        vmlal_lane_s16::<0>(bias, vget_low_s16(s04), k_even),
        vmlal_high_lane_s16::<0>(bias, s04, k_even),
    );
    let y4 = (
        vmlal_lane_s16::<0>(bias, vget_low_s16(d04), k_even),
        vmlal_high_lane_s16::<0>(bias, d04, k_even),
    );
    let y2 = (
        vmlal_lane_s16::<2>(
            vmlal_lane_s16::<1>(bias, vget_low_s16(eo0), k_even),
            vget_low_s16(eo1),
            k_even,
        ),
        vmlal_high_lane_s16::<2>(vmlal_high_lane_s16::<1>(bias, eo0, k_even), eo1, k_even),
    );
    let y6 = (
        vmlsl_lane_s16::<1>(
            vmlal_lane_s16::<2>(bias, vget_low_s16(eo0), k_even),
            vget_low_s16(eo1),
            k_even,
        ),
        vmlsl_high_lane_s16::<1>(vmlal_high_lane_s16::<2>(bias, eo0, k_even), eo1, k_even),
    );

    let o0_lo = vget_low_s16(o0);
    let o1_lo = vget_low_s16(o1);
    let o2_lo = vget_low_s16(o2);
    let o3_lo = vget_low_s16(o3);

    // k_odd = [8035, 6811, 4551, 1598]
    // Split each 4-term accumulate into two independent 2-term chains so Cortex-A76's dual ASIMD
    // pipelines execute them in parallel, halving the critical path latency.
    let y1 = (
        vaddq_s32(
            vmlal_lane_s16::<1>(vmull_lane_s16::<0>(o0_lo, k_odd), o1_lo, k_odd),
            vmlal_lane_s16::<3>(vmlal_lane_s16::<2>(bias, o2_lo, k_odd), o3_lo, k_odd),
        ),
        vaddq_s32(
            vmlal_high_lane_s16::<1>(vmull_high_lane_s16::<0>(o0, k_odd), o1, k_odd),
            vmlal_high_lane_s16::<3>(vmlal_high_lane_s16::<2>(bias, o2, k_odd), o3, k_odd),
        ),
    );
    let y3 = (
        vsubq_s32(
            vmlsl_lane_s16::<3>(vmlal_lane_s16::<1>(bias, o0_lo, k_odd), o1_lo, k_odd),
            vmlal_lane_s16::<2>(vmull_lane_s16::<0>(o2_lo, k_odd), o3_lo, k_odd),
        ),
        vsubq_s32(
            vmlsl_high_lane_s16::<3>(vmlal_high_lane_s16::<1>(bias, o0, k_odd), o1, k_odd),
            vmlal_high_lane_s16::<2>(vmull_high_lane_s16::<0>(o2, k_odd), o3, k_odd),
        ),
    );
    let y5 = (
        vaddq_s32(
            vmlsl_lane_s16::<0>(vmull_lane_s16::<2>(o0_lo, k_odd), o1_lo, k_odd),
            vmlal_lane_s16::<1>(vmlal_lane_s16::<3>(bias, o2_lo, k_odd), o3_lo, k_odd),
        ),
        vaddq_s32(
            vmlsl_high_lane_s16::<0>(vmull_high_lane_s16::<2>(o0, k_odd), o1, k_odd),
            vmlal_high_lane_s16::<1>(vmlal_high_lane_s16::<3>(bias, o2, k_odd), o3, k_odd),
        ),
    );
    let y7 = (
        vsubq_s32(
            vmlsl_lane_s16::<2>(vmlal_lane_s16::<3>(bias, o0_lo, k_odd), o1_lo, k_odd),
            vmlsl_lane_s16::<1>(vmull_lane_s16::<0>(o3_lo, k_odd), o2_lo, k_odd),
        ),
        vsubq_s32(
            vmlsl_high_lane_s16::<2>(vmlal_high_lane_s16::<3>(bias, o0, k_odd), o1, k_odd),
            vmlsl_high_lane_s16::<1>(vmull_high_lane_s16::<0>(o3, k_odd), o2, k_odd),
        ),
    );

    [y0, y1, y2, y3, y4, y5, y6, y7]
}

/// Packs the non-zero status of eight `int16x8_t` rows into one 64-bit natural-order bitmask
/// (`(mask >> (8 * v + u)) & 1 == 1` iff `rows[v][u] != 0`) using zero branches.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn rows_nonzero_mask(rows: &[int16x8_t; 8], weights: uint8x16_t) -> u64 {
    let pair_bits = |a: int16x8_t, b: int16x8_t| {
        let z = vmovn_high_u16(vmovn_u16(vceqzq_s16(a)), vceqzq_s16(b));
        vandq_u8(vmvnq_u8(z), weights)
    };
    let b01 = pair_bits(rows[0], rows[1]);
    let b23 = pair_bits(rows[2], rows[3]);
    let b45 = pair_bits(rows[4], rows[5]);
    let b67 = pair_bits(rows[6], rows[7]);
    let p0123 = vpaddq_u8(b01, b23);
    let p4567 = vpaddq_u8(b45, b67);
    let q = vpaddq_u8(p0123, p4567);
    let m = vpaddq_u8(q, q);
    u64::from_le(vgetq_lane_u64::<0>(vreinterpretq_u64_u8(m)))
}

/// Computes the 64-bit natural-order non-zero mask for one 8x8 `i16` block.
///
/// # Safety
/// NEON is part of the AArch64 baseline.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn nonzero_mask_64_neon(coefs: &[i16; 64]) -> u64 {
    const WEIGHTS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    let ptr = coefs.as_ptr();
    // SAFETY: `coefs` holds 64 `i16`s = eight `int16x8_t` rows; `WEIGHTS` is 16 bytes.
    unsafe {
        let weights = vld1q_u8(WEIGHTS.as_ptr());
        let rows = [
            vld1q_s16(ptr),
            vld1q_s16(ptr.add(8)),
            vld1q_s16(ptr.add(16)),
            vld1q_s16(ptr.add(24)),
            vld1q_s16(ptr.add(32)),
            vld1q_s16(ptr.add(40)),
            vld1q_s16(ptr.add(48)),
            vld1q_s16(ptr.add(56)),
        ];
        rows_nonzero_mask(&rows, weights)
    }
}

/// Branchless bit-exact `i16` reciprocal quantisation of 8 DCT coefficients via
/// `vqdmulhq_s16` (8 lanes per instruction instead of 4 in `i32`).
///
/// Handles `q == 1` directly via `q1_mask`, `q > 2050` via `recip15 == 0`, and all `q in 2..=2050`
/// bit-exactly with shift-normalized `recip15 = ceil(2^(15 + s) / q)` and `neg_shift15 = -s`.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn quant8_s16(
    f: int16x8_t,
    half: int16x8_t,
    recip15: int16x8_t,
    neg_shift15: int16x8_t,
    q1_mask: uint16x8_t,
) -> int16x8_t {
    let sign = vshrq_n_s16::<15>(f);
    let abs = vabsq_s16(f);
    let n = vaddq_s16(abs, half);
    let q = vshlq_s16(vqdmulhq_s16(n, recip15), neg_shift15);
    let mag = vbslq_s16(q1_mask, abs, q);
    vsubq_s16(veorq_s16(mag, sign), sign)
}

const ZZ_LO: [[u8; 16]; 8] = {
    let mut masks = [[0xFFu8; 16]; 8];
    let mut chunk = 0;
    while chunk < 8 {
        let mut lane = 0;
        while lane < 8 {
            let nat = crate::jpeg::ZIGZAG[8 * chunk + lane] as usize;
            if nat < 32 {
                masks[chunk][2 * lane] = (2 * nat) as u8;
                masks[chunk][2 * lane + 1] = (2 * nat + 1) as u8;
            }
            lane += 1;
        }
        chunk += 1;
    }
    masks
};

const ZZ_HI: [[u8; 16]; 8] = {
    let mut masks = [[0xFFu8; 16]; 8];
    let mut chunk = 0;
    while chunk < 8 {
        let mut lane = 0;
        while lane < 8 {
            let nat = crate::jpeg::ZIGZAG[8 * chunk + lane] as usize;
            if nat >= 32 {
                let idx = nat - 32;
                masks[chunk][2 * lane] = (2 * idx) as u8;
                masks[chunk][2 * lane + 1] = (2 * idx + 1) as u8;
            }
            lane += 1;
        }
        chunk += 1;
    }
    masks
};

const ZZ_HAS_LO: [bool; 8] = {
    let mut has = [false; 8];
    let mut chunk = 0;
    while chunk < 8 {
        let mut lane = 0;
        while lane < 8 {
            if crate::jpeg::ZIGZAG[8 * chunk + lane] < 32 {
                has[chunk] = true;
            }
            lane += 1;
        }
        chunk += 1;
    }
    has
};

const ZZ_HAS_HI: [bool; 8] = {
    let mut has = [false; 8];
    let mut chunk = 0;
    while chunk < 8 {
        let mut lane = 0;
        while lane < 8 {
            if crate::jpeg::ZIGZAG[8 * chunk + lane] >= 32 {
                has[chunk] = true;
            }
            lane += 1;
        }
        chunk += 1;
    }
    has
};

#[inline]
#[target_feature(enable = "neon")]
unsafe fn zz_chunk_neon<const CHUNK: usize>(
    lo_tbl: uint8x16x4_t,
    hi_tbl: uint8x16x4_t,
    hi_nz: bool,
) -> int16x8_t {
    // SAFETY: `ZZ_LO[CHUNK]` and `ZZ_HI[CHUNK]` are 16-byte static arrays.
    unsafe {
        let mut acc = vdupq_n_u8(0);
        if ZZ_HAS_LO[CHUNK] {
            let idx = vld1q_u8(ZZ_LO[CHUNK].as_ptr());
            acc = vqtbl4q_u8(lo_tbl, idx);
        }
        if hi_nz && ZZ_HAS_HI[CHUNK] {
            let idx = vld1q_u8(ZZ_HI[CHUNK].as_ptr());
            let part = vqtbl4q_u8(hi_tbl, idx);
            acc = if ZZ_HAS_LO[CHUNK] {
                vorrq_u8(acc, part)
            } else {
                part
            };
        }
        vreinterpretq_s16_u8(acc)
    }
}

/// Completes one 8x8 block from `r` (centered `s - 128` rows): 2D FDCT, `i16` quantisation,
/// optional zero-skipping zig-zag permutation, store, and optional non-zero bitmask.
#[inline]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn fdct_quant_finish_block<const ZIGZAG_OUT: bool>(
    mut r: [int16x8_t; 8],
    quant: &FdctQuant,
    bias_row: int32x4_t,
    bias_col: int32x4_t,
    k_even: int16x4_t,
    k_odd: int16x4_t,
    weights: uint8x16_t,
    dst_base: *mut i16,
) -> u64 {
    // SAFETY: caller guarantees `dst_base` has 64 writable `i16` entries and `quant` tables
    // hold 64 elements each.
    unsafe {
        transpose_8x8_s16(&mut r);
        let row_acc = fdct_1d_widen(r, bias_row, k_even, k_odd);
        let mut t = [r[0]; 8];
        for u in 0..8 {
            t[u] = vshrn_high_n_s32::<11>(vshrn_n_s32::<11>(row_acc[u].0), row_acc[u].1);
        }
        transpose_8x8_s16(&mut t);
        let col_acc = fdct_1d_widen(t, bias_col, k_even, k_odd);

        let half_ptr = quant.half16.as_ptr();
        let recip_ptr = quant.recip15.as_ptr();
        let shift_ptr = quant.neg_shift15.as_ptr();
        let q1_ptr = quant.q1_mask.as_ptr();
        let mut qrows = [r[0]; 8];
        for v in 0..8 {
            // `col_acc` already includes `bias_col = 1 << 16`; `vshrn_*_n_s32` requires shift in
            // `1..=16`, so split arithmetic `>> 17` as `(x >> 1) >> 16` (bit-exact `i16`).
            let f16 = vshrn_high_n_s32::<16>(
                vshrn_n_s32::<16>(vshrq_n_s32::<1>(col_acc[v].0)),
                vshrq_n_s32::<1>(col_acc[v].1),
            );
            let qr = quant8_s16(
                f16,
                vld1q_s16(half_ptr.add(8 * v)),
                vld1q_s16(recip_ptr.add(8 * v)),
                vld1q_s16(shift_ptr.add(8 * v)),
                vld1q_u16(q1_ptr.add(8 * v)),
            );
            qrows[v] = qr;
            if !ZIGZAG_OUT {
                vst1q_s16(dst_base.add(8 * v), qr);
            }
        }
        if ZIGZAG_OUT {
            let hi_or = vorrq_u64(
                vorrq_u64(
                    vreinterpretq_u64_s16(qrows[4]),
                    vreinterpretq_u64_s16(qrows[5]),
                ),
                vorrq_u64(
                    vreinterpretq_u64_s16(qrows[6]),
                    vreinterpretq_u64_s16(qrows[7]),
                ),
            );
            let hi_nz = (vgetq_lane_u64::<0>(hi_or) | vgetq_lane_u64::<1>(hi_or)) != 0;
            let lo_tbl = uint8x16x4_t(
                vreinterpretq_u8_s16(qrows[0]),
                vreinterpretq_u8_s16(qrows[1]),
                vreinterpretq_u8_s16(qrows[2]),
                vreinterpretq_u8_s16(qrows[3]),
            );
            let hi_tbl = uint8x16x4_t(
                vreinterpretq_u8_s16(qrows[4]),
                vreinterpretq_u8_s16(qrows[5]),
                vreinterpretq_u8_s16(qrows[6]),
                vreinterpretq_u8_s16(qrows[7]),
            );
            let zz = [
                zz_chunk_neon::<0>(lo_tbl, hi_tbl, hi_nz),
                zz_chunk_neon::<1>(lo_tbl, hi_tbl, hi_nz),
                zz_chunk_neon::<2>(lo_tbl, hi_tbl, hi_nz),
                zz_chunk_neon::<3>(lo_tbl, hi_tbl, hi_nz),
                zz_chunk_neon::<4>(lo_tbl, hi_tbl, hi_nz),
                zz_chunk_neon::<5>(lo_tbl, hi_tbl, hi_nz),
                zz_chunk_neon::<6>(lo_tbl, hi_tbl, hi_nz),
                zz_chunk_neon::<7>(lo_tbl, hi_tbl, hi_nz),
            ];
            for (c, &row) in zz.iter().enumerate() {
                vst1q_s16(dst_base.add(8 * c), row);
            }
            rows_nonzero_mask(&zz, weights)
        } else {
            rows_nonzero_mask(&qrows, weights)
        }
    }
}

/// Fused NV12 interleaved chroma `vld2_u8` + FDCT + `i16` quantisation + zig-zag + non-zero mask.
///
/// # Safety
/// NEON is part of AArch64 baseline; `uv.len() >= 7 * uv_stride + 16 * blocks`,
/// `out_cb/out_cr.len() >= 64 * blocks`, and `masks_cb/masks_cr.len() >= blocks`.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn fdct_quant_nv12_chroma_zigzag_neon(
    uv: &[u8],
    uv_stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out_cb: &mut [i16],
    masks_cb: &mut [u64],
    out_cr: &mut [i16],
    masks_cr: &mut [u64],
) {
    const WEIGHTS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    let k_even_arr: [i16; 4] = [5793, 7568, 3135, 0];
    let k_odd_arr: [i16; 4] = [8035, 6811, 4551, 1598];
    // SAFETY: local 4-element `i16` arrays and 16-byte `WEIGHTS`.
    let (k_even, k_odd, weights) = unsafe {
        (
            vld1_s16(k_even_arr.as_ptr()),
            vld1_s16(k_odd_arr.as_ptr()),
            vld1q_u8(WEIGHTS.as_ptr()),
        )
    };
    let c128 = vdupq_n_s16(128);
    let bias_row = vdupq_n_s32(1 << 10);
    let bias_col = vdupq_n_s32(1 << 16);
    let uv_ptr = uv.as_ptr();
    let cb_ptr = out_cb.as_mut_ptr();
    let cr_ptr = out_cr.as_mut_ptr();
    for i in 0..blocks {
        let mut r_cb = [c128; 8];
        let mut r_cr = [c128; 8];
        // SAFETY: caller asserted `uv` and output buffer lengths.
        unsafe {
            let base = uv_ptr.add(16 * i);
            for row in 0..8 {
                let pair = vld2_u8(base.add(row * uv_stride));
                r_cb[row] = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(pair.0)), c128);
                r_cr[row] = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(pair.1)), c128);
            }
            masks_cb[i] = fdct_quant_finish_block::<true>(
                r_cb,
                quant,
                bias_row,
                bias_col,
                k_even,
                k_odd,
                weights,
                cb_ptr.add(64 * i),
            );
            masks_cr[i] = fdct_quant_finish_block::<true>(
                r_cr,
                quant,
                bias_row,
                bias_col,
                k_even,
                k_odd,
                weights,
                cr_ptr.add(64 * i),
            );
        }
    }
}

/// # Safety
/// NEON is part of the AArch64 baseline; `band.len() >= 7 * stride + 8 * blocks`,
/// `out.len() >= 64 * blocks`, and `masks` (when `Some`) has at least `blocks` entries.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn fdct_quant_neon(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    masks: Option<&mut [u64]>,
) {
    // SAFETY: forwarded from caller.
    unsafe { fdct_quant_neon_inner::<false>(band, stride, blocks, quant, out, masks) };
}

/// # Safety
/// NEON is part of the AArch64 baseline; `band.len() >= 7 * stride + 8 * blocks`,
/// `out.len() >= 64 * blocks`, and `masks.len() >= blocks`.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn fdct_quant_zigzag_neon(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    masks: &mut [u64],
) {
    // SAFETY: forwarded from caller.
    unsafe { fdct_quant_neon_inner::<true>(band, stride, blocks, quant, out, Some(masks)) };
}

#[target_feature(enable = "neon")]
unsafe fn fdct_quant_neon_inner<const ZIGZAG_OUT: bool>(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    mut masks: Option<&mut [u64]>,
) {
    const WEIGHTS: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];

    let k_even_arr: [i16; 4] = [5793, 7568, 3135, 0];
    let k_odd_arr: [i16; 4] = [8035, 6811, 4551, 1598];
    // SAFETY: local 4-element `i16` arrays and 16-byte `WEIGHTS`.
    let (k_even, k_odd, weights) = unsafe {
        (
            vld1_s16(k_even_arr.as_ptr()),
            vld1_s16(k_odd_arr.as_ptr()),
            vld1q_u8(WEIGHTS.as_ptr()),
        )
    };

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
            let mask = fdct_quant_finish_block::<ZIGZAG_OUT>(
                r,
                quant,
                bias_row,
                bias_col,
                k_even,
                k_odd,
                weights,
                out_ptr.add(64 * i),
            );
            if let Some(masks) = masks.as_deref_mut() {
                masks[i] = mask;
            }
        }
    }
}

/// 16 pixels of 3 (or, with `X32`, 4) bytes at `src`, as their first three bytes.
///
/// # Safety
/// `src` holds them.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn load<const X32: bool>(src: *const u8) -> [uint8x16_t; 3] {
    // SAFETY: the caller's 16 pixels.
    unsafe {
        if X32 {
            let p = vld4q_u8(src);
            [p.0, p.1, p.2]
        } else {
            let p = vld3q_u8(src);
            [p.0, p.1, p.2]
        }
    }
}

/// The luma of 16 pixels ([`crate::jpeg::luma`]).
#[inline]
#[target_feature(enable = "neon")]
fn luma([r, g, b]: [uint8x16_t; 3]) -> uint8x16_t {
    let low = |v| vmovl_u8(vget_low_u8(v));
    let high = |v| vmovl_high_u8(v);
    let eight = |r: uint16x8_t, g: uint16x8_t, b: uint16x8_t| {
        let lo = vmull_n_u16(vget_low_u16(r), 19595);
        let lo = vmlal_n_u16(lo, vget_low_u16(g), 38470);
        let lo = vmlal_n_u16(lo, vget_low_u16(b), 7471);
        let hi = vmull_high_n_u16(r, 19595);
        let hi = vmlal_high_n_u16(hi, g, 38470);
        let hi = vmlal_high_n_u16(hi, b, 7471);
        // The narrowing rounds by 2^15 and shifts by 16.
        vmovn_u16(vrshrn_high_n_u32::<16>(vrshrn_n_u32::<16>(lo), hi))
    };
    vcombine_u8(
        eight(low(r), low(g), low(b)),
        eight(high(r), high(g), high(b)),
    )
}

/// One chroma of eight blocks from their channel sums: `(2^15 a - k1 b - k2 c + bias) >> 18`
/// ([`crate::jpeg::chroma`]).
#[inline]
#[target_feature(enable = "neon")]
fn chroma(a: int16x8_t, b: int16x8_t, k1: i16, c: int16x8_t, k2: i16) -> uint8x8_t {
    let bias = vdupq_n_s32((128 << 18) + (1 << 17) - 1);
    let lo = vshll_n_s16::<15>(vget_low_s16(a));
    let lo = vmlsl_n_s16(lo, vget_low_s16(b), k1);
    let lo = vmlsl_n_s16(lo, vget_low_s16(c), k2);
    let hi = vshll_high_n_s16::<15>(a);
    let hi = vmlsl_high_n_s16(hi, b, k1);
    let hi = vmlsl_high_n_s16(hi, c, k2);
    // The sums' high halves (a shift of 16, with the bias), then the last two bits of it.
    let v = vaddhn_high_s32(vaddhn_s32(lo, bias), hi, bias);
    vshrn_n_u16::<2>(vreinterpretq_u16_s16(v))
}

/// [`crate::jpeg::rgb_ycc420_rows`], 16 pixels a step of pixels of 4 bytes with `X32`, else 3,
/// in B, G, R order with `BGR`. Returns the pixels done.
///
/// # Safety
/// NEON must be available; the rows hold `width` pixels, and the chroma rows half as many.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "neon")]
unsafe fn rgb_ycc420_order<const X32: bool, const BGR: bool>(
    top: &[u8],
    bottom: &[u8],
    y_top: &mut [u8],
    y_bottom: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
) -> usize {
    let step = if X32 { 64 } else { 48 };
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16 of each row, and 8 of each chroma row.
        unsafe {
            let mut above = load::<X32>(top.as_ptr().add(step * i));
            let mut below = load::<X32>(bottom.as_ptr().add(step * i));
            if BGR {
                above.reverse();
                below.reverse();
            }
            vst1q_u8(y_top.as_mut_ptr().add(16 * i), luma(above));
            vst1q_u8(y_bottom.as_mut_ptr().add(16 * i), luma(below));
            let sum = |c: usize| vreinterpretq_s16_u16(vpadalq_u8(vpaddlq_u8(above[c]), below[c]));
            let (r, g, b) = (sum(0), sum(1), sum(2));
            vst1_u8(cb.as_mut_ptr().add(8 * i), chroma(b, r, 11059, g, 21709));
            vst1_u8(cr.as_mut_ptr().add(8 * i), chroma(r, g, 27439, b, 5329));
        }
    }
    width / 16 * 16
}

/// # Safety
/// As [`rgb_ycc420_order`], with pixels of `layout`.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "neon")]
pub(crate) unsafe fn rgb_ycc420(
    top: &[u8],
    bottom: &[u8],
    y_top: &mut [u8],
    y_bottom: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
    layout: ColorLayout,
) -> usize {
    // SAFETY: the caller's.
    unsafe {
        match layout {
            ColorLayout::Rgb24 => {
                rgb_ycc420_order::<false, false>(top, bottom, y_top, y_bottom, cb, cr, width)
            }
            ColorLayout::Bgr24 => {
                rgb_ycc420_order::<false, true>(top, bottom, y_top, y_bottom, cb, cr, width)
            }
            ColorLayout::Rgba32 => {
                rgb_ycc420_order::<true, false>(top, bottom, y_top, y_bottom, cb, cr, width)
            }
            ColorLayout::Bgra32 => {
                rgb_ycc420_order::<true, true>(top, bottom, y_top, y_bottom, cb, cr, width)
            }
        }
    }
}
