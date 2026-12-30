//! AArch64 NEON leaves for the H.264 encoder kernels (`crate::h264`).
//!
//! Every kernel produces bit-for-bit identical output to its scalar oracle, including exact
//! rounding and row-then-column IDCT order.

use core::arch::aarch64::*;

use crate::h264::{LEVEL_MAX, Quant4};

/// Sum of absolute differences of two 16x16 blocks.
///
/// Each `u16` lane accumulates at most `16 * 2 * 255 = 8160`, well inside `u16`.
///
/// # Safety
/// NEON must be available (AArch64 baseline); `a` and `b` must each hold at least
/// `15 * stride + 16` readable bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn sad16_neon(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    let mut acc0 = vdupq_n_u16(0);
    let mut acc1 = vdupq_n_u16(0);
    for _ in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            acc0 = vpadalq_u8(acc0, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = vpadalq_u8(acc1, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc0 = vpadalq_u8(acc0, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = vpadalq_u8(acc1, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
        }
    }
    vaddlvq_u16(vaddq_u16(acc0, acc1))
}

/// Early-exit 16x16 SAD: checks `acc >= limit` once at mid-block (after row 8).
///
/// # Safety
/// NEON must be available (AArch64 baseline); `a` and `b` must each hold at least
/// `15 * stride + 16` readable bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn sad16_limit_neon(
    mut ap: *const u8,
    a_stride: usize,
    mut bp: *const u8,
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut acc0 = vdupq_n_u16(0);
    let mut acc1 = vdupq_n_u16(0);
    for step in 0..2 {
        for _ in 0..2 {
            // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
            unsafe {
                acc0 = vpadalq_u8(acc0, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
                ap = ap.add(a_stride);
                bp = bp.add(b_stride);
                acc1 = vpadalq_u8(acc1, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
                ap = ap.add(a_stride);
                bp = bp.add(b_stride);
                acc0 = vpadalq_u8(acc0, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
                ap = ap.add(a_stride);
                bp = bp.add(b_stride);
                acc1 = vpadalq_u8(acc1, vabdq_u8(vld1q_u8(ap), vld1q_u8(bp)));
                ap = ap.add(a_stride);
                bp = bp.add(b_stride);
            }
        }
        if step == 0 {
            let s = vaddlvq_u16(vaddq_u16(acc0, acc1));
            if s >= limit {
                return s;
            }
        }
    }
    vaddlvq_u16(vaddq_u16(acc0, acc1))
}

/// Rounded-up mean `(a + b + 1) >> 1` of two 16x16 blocks into `out`.
///
/// # Safety
/// NEON must be available (AArch64 baseline); `a` and `b` must each hold at least
/// `15 * stride + 16` readable bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn avg16_neon(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    out: &mut [u8; 256],
) {
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    let mut op = out.as_mut_ptr();
    for _ in 0..16 {
        // SAFETY: caller verified 16 readable bytes per row in `a`/`b`; `out` is 256 bytes.
        unsafe {
            let va = vld1q_u8(ap);
            let vb = vld1q_u8(bp);
            vst1q_u8(op, vrhaddq_u8(va, vb));
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            op = op.add(16);
        }
    }
}

/// Fused SAD of `src` against the rounded-up mean `(a + b + 1) >> 1` of two 16x16 blocks.
///
/// # Safety
/// NEON must be available (AArch64 baseline); `src`, `a`, and `b` must each hold at least
/// `15 * stride + 16` readable bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn sad_avg16_neon(
    src: &[u8],
    src_stride: usize,
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
) -> u32 {
    let mut sp = src.as_ptr();
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    let mut acc0 = vdupq_n_u16(0);
    let mut acc1 = vdupq_n_u16(0);
    for _ in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            acc0 = vpadalq_u8(
                acc0,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = vpadalq_u8(
                acc1,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc0 = vpadalq_u8(
                acc0,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = vpadalq_u8(
                acc1,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
        }
    }
    vaddlvq_u16(vaddq_u16(acc0, acc1))
}

/// Early-exit fused SAD of `src` against `(a + b + 1) >> 1`: checks `acc >= limit` after rows 4, 8, and 12.
///
/// # Safety
/// NEON must be available (AArch64 baseline); `src`, `a`, and `b` must each hold at least
/// `15 * stride + 16` readable bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn sad_avg16_limit_neon(
    mut sp: *const u8,
    src_stride: usize,
    mut ap: *const u8,
    a_stride: usize,
    mut bp: *const u8,
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut acc0 = vdupq_n_u16(0);
    let mut acc1 = vdupq_n_u16(0);
    for step in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            acc0 = vpadalq_u8(
                acc0,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = vpadalq_u8(
                acc1,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc0 = vpadalq_u8(
                acc0,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = vpadalq_u8(
                acc1,
                vabdq_u8(vld1q_u8(sp), vrhaddq_u8(vld1q_u8(ap), vld1q_u8(bp))),
            );
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
        }
        if step < 3 {
            let s = vaddlvq_u16(vaddq_u16(acc0, acc1));
            if s >= limit {
                return s;
            }
        }
    }
    vaddlvq_u16(vaddq_u16(acc0, acc1))
}

/// Compute `p0 + p5 - 5*(p1 + p4) + 20*(p2 + p3)` for the low 8 `u8` lanes using widening adds.
#[inline]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn sixtap_u8_lo(
    p0: uint8x8_t,
    p1: uint8x8_t,
    p2: uint8x8_t,
    p3: uint8x8_t,
    p4: uint8x8_t,
    p5: uint8x8_t,
    c5: int16x8_t,
    c20: int16x8_t,
) -> int16x8_t {
    let e05 = vreinterpretq_s16_u16(vaddl_u8(p0, p5));
    let e14 = vreinterpretq_s16_u16(vaddl_u8(p1, p4));
    let e23 = vreinterpretq_s16_u16(vaddl_u8(p2, p3));
    vmlaq_s16(vmlsq_s16(e05, e14, c5), e23, c20)
}

/// Compute `p0 + p5 - 5*(p1 + p4) + 20*(p2 + p3)` for the high 8 `u8` lanes using widening adds.
#[inline]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn sixtap_u8_hi(
    p0: uint8x16_t,
    p1: uint8x16_t,
    p2: uint8x16_t,
    p3: uint8x16_t,
    p4: uint8x16_t,
    p5: uint8x16_t,
    c5: int16x8_t,
    c20: int16x8_t,
) -> int16x8_t {
    let e05 = vreinterpretq_s16_u16(vaddl_high_u8(p0, p5));
    let e14 = vreinterpretq_s16_u16(vaddl_high_u8(p1, p4));
    let e23 = vreinterpretq_s16_u16(vaddl_high_u8(p2, p3));
    vmlaq_s16(vmlsq_s16(e05, e14, c5), e23, c20)
}

/// Horizontal six-tap filter `p0 + p5 - 5*(p1 + p4) + 20*(p2 + p3)`, 16 bytes at a time plus
/// an 8-byte tail.
///
/// # Safety
/// NEON must be available (AArch64 baseline); `src.len() >= sums.len() + 5` and
/// `half.len() >= sums.len()`.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn hpel_h_neon(src: &[u8], sums: &mut [i16], half: &mut [u8]) -> usize {
    let n = sums.len();
    let c5 = vdupq_n_s16(5);
    let c20 = vdupq_n_s16(20);
    let zero8 = vdup_n_u8(0);
    let sp = src.as_ptr();
    let sum_p = sums.as_mut_ptr();
    let half_p = half.as_mut_ptr();
    let mut x = 0usize;

    while x + 16 <= n {
        // SAFETY: `x + 16 <= n` and `src.len() >= n + 5`, so `x + 21 <= src.len()`.
        // Reading 8 bytes at `x + 13` covers `[x + 13 .. x + 21)`.
        unsafe {
            let b0 = vld1q_u8(sp.add(x));
            let tail8 = vld1_u8(sp.add(x + 13));
            let hi = vcombine_u8(vext_u8::<3>(tail8, tail8), zero8);

            let p0 = b0;
            let p1 = vextq_u8::<1>(b0, hi);
            let p2 = vextq_u8::<2>(b0, hi);
            let p3 = vextq_u8::<3>(b0, hi);
            let p4 = vextq_u8::<4>(b0, hi);
            let p5 = vextq_u8::<5>(b0, hi);

            let v_lo = sixtap_u8_lo(
                vget_low_u8(p0),
                vget_low_u8(p1),
                vget_low_u8(p2),
                vget_low_u8(p3),
                vget_low_u8(p4),
                vget_low_u8(p5),
                c5,
                c20,
            );
            let v_hi = sixtap_u8_hi(p0, p1, p2, p3, p4, p5, c5, c20);
            vst1q_s16(sum_p.add(x), v_lo);
            vst1q_s16(sum_p.add(x + 8), v_hi);

            let h_lo = vqrshrun_n_s16::<5>(v_lo);
            let h_hi = vqrshrun_n_s16::<5>(v_hi);
            vst1q_u8(half_p.add(x), vcombine_u8(h_lo, h_hi));
        }
        x += 16;
    }

    if x + 8 <= n {
        // SAFETY: `x + 8 <= n` and `src.len() >= n + 5`, so `x + 13 <= src.len()`.
        unsafe {
            let b0 = vld1_u8(sp.add(x));
            let b5 = vld1_u8(sp.add(x + 5));
            let tail = vext_u8::<3>(b5, b5);

            let p0 = b0;
            let p1 = vext_u8::<1>(b0, tail);
            let p2 = vext_u8::<2>(b0, tail);
            let p3 = vext_u8::<3>(b0, tail);
            let p4 = vext_u8::<4>(b0, tail);
            let p5 = b5;

            let v = sixtap_u8_lo(p0, p1, p2, p3, p4, p5, c5, c20);
            vst1q_s16(sum_p.add(x), v);
            vst1_u8(half_p.add(x), vqrshrun_n_s16::<5>(v));
        }
        x += 8;
    }

    x
}

/// Vertical six-tap filter across 6 byte rows, 16 bytes at a time plus an 8-byte tail.
///
/// # Safety
/// NEON must be available (AArch64 baseline); each row must hold at least `out.len()` readable
/// bytes.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn hpel_v_neon(rows: [&[u8]; 6], out: &mut [u8]) -> usize {
    let n = out.len();
    let c5 = vdupq_n_s16(5);
    let c20 = vdupq_n_s16(20);
    let r0 = rows[0].as_ptr();
    let r1 = rows[1].as_ptr();
    let r2 = rows[2].as_ptr();
    let r3 = rows[3].as_ptr();
    let r4 = rows[4].as_ptr();
    let r5 = rows[5].as_ptr();
    let op = out.as_mut_ptr();
    let mut x = 0usize;

    while x + 16 <= n {
        // SAFETY: `x + 16 <= n` and every row has length `>= n`.
        unsafe {
            let p0 = vld1q_u8(r0.add(x));
            let p1 = vld1q_u8(r1.add(x));
            let p2 = vld1q_u8(r2.add(x));
            let p3 = vld1q_u8(r3.add(x));
            let p4 = vld1q_u8(r4.add(x));
            let p5 = vld1q_u8(r5.add(x));

            let v_lo = sixtap_u8_lo(
                vget_low_u8(p0),
                vget_low_u8(p1),
                vget_low_u8(p2),
                vget_low_u8(p3),
                vget_low_u8(p4),
                vget_low_u8(p5),
                c5,
                c20,
            );
            let v_hi = sixtap_u8_hi(p0, p1, p2, p3, p4, p5, c5, c20);
            let h_lo = vqrshrun_n_s16::<5>(v_lo);
            let h_hi = vqrshrun_n_s16::<5>(v_hi);
            vst1q_u8(op.add(x), vcombine_u8(h_lo, h_hi));
        }
        x += 16;
    }

    if x + 8 <= n {
        // SAFETY: `x + 8 <= n` and every row has length `>= n`.
        unsafe {
            let v = sixtap_u8_lo(
                vld1_u8(r0.add(x)),
                vld1_u8(r1.add(x)),
                vld1_u8(r2.add(x)),
                vld1_u8(r3.add(x)),
                vld1_u8(r4.add(x)),
                vld1_u8(r5.add(x)),
                c5,
                c20,
            );
            vst1_u8(op.add(x), vqrshrun_n_s16::<5>(v));
        }
        x += 8;
    }

    x
}

/// Centre six-tap filter across 6 `i16` sum rows, 16 samples per iteration (8-sample tail).
///
/// # Safety
/// NEON must be available (AArch64 baseline); each row must hold at least `out.len()` readable
/// `i16` elements.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn hpel_j_neon(rows: [&[i16]; 6], out: &mut [u8]) -> usize {
    let n = out.len();
    // Inputs lie in [-2550, 10710], so symmetric sums fit exact signed `i16` ([-5100, 21420]).
    // SAFETY: constant 4-lane array fits exactly in `int16x4_t`.
    let k = unsafe {
        const TAPS: [i16; 4] = [5, 20, 0, 0];
        vld1_s16(TAPS.as_ptr())
    };
    let r0 = rows[0].as_ptr();
    let r1 = rows[1].as_ptr();
    let r2 = rows[2].as_ptr();
    let r3 = rows[3].as_ptr();
    let r4 = rows[4].as_ptr();
    let r5 = rows[5].as_ptr();
    let op = out.as_mut_ptr();
    let mut x = 0usize;

    let filter8 = |off: usize| -> uint8x8_t {
        // SAFETY: caller guarantees `off + 8 <= n`.
        unsafe {
            let e05 = vaddq_s16(vld1q_s16(r0.add(off)), vld1q_s16(r5.add(off)));
            let e14 = vaddq_s16(vld1q_s16(r1.add(off)), vld1q_s16(r4.add(off)));
            let e23 = vaddq_s16(vld1q_s16(r2.add(off)), vld1q_s16(r3.add(off)));

            let v_lo = vmlal_lane_s16::<1>(
                vmlsl_lane_s16::<0>(vmovl_s16(vget_low_s16(e05)), vget_low_s16(e14), k),
                vget_low_s16(e23),
                k,
            );
            let v_hi = vmlal_high_lane_s16::<1>(
                vmlsl_high_lane_s16::<0>(vmovl_high_s16(e05), e14, k),
                e23,
                k,
            );

            let narrowed = vqrshrn_high_n_s32::<10>(vqrshrn_n_s32::<10>(v_lo), v_hi);
            vqmovun_s16(narrowed)
        }
    };

    while x + 16 <= n {
        // SAFETY: `x + 16 <= n` and every row has length `>= n`.
        unsafe {
            let lo = filter8(x);
            let hi = filter8(x + 8);
            vst1q_u8(op.add(x), vcombine_u8(lo, hi));
        }
        x += 16;
    }
    if x + 8 <= n {
        // SAFETY: `x + 8 <= n` and every row has length `>= n`.
        unsafe {
            vst1_u8(op.add(x), filter8(x));
        }
        x += 8;
    }

    x
}

/// Exact 4x4 `i16` transpose in each 64-bit half of four `int16x8_t` registers (2 blocks in parallel).
#[inline]
#[target_feature(enable = "neon")]
unsafe fn transpose_4x4_s16_x2(r: [int16x8_t; 4]) -> [int16x8_t; 4] {
    let a0 = vtrn1q_s16(r[0], r[1]);
    let a1 = vtrn2q_s16(r[0], r[1]);
    let a2 = vtrn1q_s16(r[2], r[3]);
    let a3 = vtrn2q_s16(r[2], r[3]);
    [
        vreinterpretq_s16_s32(vtrn1q_s32(
            vreinterpretq_s32_s16(a0),
            vreinterpretq_s32_s16(a2),
        )),
        vreinterpretq_s16_s32(vtrn1q_s32(
            vreinterpretq_s32_s16(a1),
            vreinterpretq_s32_s16(a3),
        )),
        vreinterpretq_s16_s32(vtrn2q_s32(
            vreinterpretq_s32_s16(a0),
            vreinterpretq_s32_s16(a2),
        )),
        vreinterpretq_s16_s32(vtrn2q_s32(
            vreinterpretq_s32_s16(a1),
            vreinterpretq_s32_s16(a3),
        )),
    ]
}

/// Exact 4x4 `i16` transpose across four `int16x4_t` registers.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn transpose_4x4_s16(r: [int16x4_t; 4]) -> [int16x4_t; 4] {
    let a0 = vtrn1_s16(r[0], r[1]); // [r00, r10, r02, r12]
    let a1 = vtrn2_s16(r[0], r[1]); // [r01, r11, r03, r13]
    let a2 = vtrn1_s16(r[2], r[3]); // [r20, r30, r22, r32]
    let a3 = vtrn2_s16(r[2], r[3]); // [r21, r31, r23, r33]
    [
        vreinterpret_s16_s32(vtrn1_s32(
            vreinterpret_s32_s16(a0),
            vreinterpret_s32_s16(a2),
        )),
        vreinterpret_s16_s32(vtrn1_s32(
            vreinterpret_s32_s16(a1),
            vreinterpret_s32_s16(a3),
        )),
        vreinterpret_s16_s32(vtrn2_s32(
            vreinterpret_s32_s16(a0),
            vreinterpret_s32_s16(a2),
        )),
        vreinterpret_s16_s32(vtrn2_s32(
            vreinterpret_s32_s16(a1),
            vreinterpret_s32_s16(a3),
        )),
    ]
}

/// Exact 4x4 `i32` transpose across four `int32x4_t` registers.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn transpose_4x4_s32(r: [int32x4_t; 4]) -> [int32x4_t; 4] {
    let a0 = vtrn1q_s32(r[0], r[1]); // [r00, r10, r02, r12]
    let a1 = vtrn2q_s32(r[0], r[1]); // [r01, r11, r03, r13]
    let a2 = vtrn1q_s32(r[2], r[3]); // [r20, r30, r22, r32]
    let a3 = vtrn2q_s32(r[2], r[3]); // [r21, r31, r23, r33]
    [
        vreinterpretq_s32_s64(vtrn1q_s64(
            vreinterpretq_s64_s32(a0),
            vreinterpretq_s64_s32(a2),
        )),
        vreinterpretq_s32_s64(vtrn1q_s64(
            vreinterpretq_s64_s32(a1),
            vreinterpretq_s64_s32(a3),
        )),
        vreinterpretq_s32_s64(vtrn2q_s64(
            vreinterpretq_s64_s32(a0),
            vreinterpretq_s64_s32(a2),
        )),
        vreinterpretq_s32_s64(vtrn2q_s64(
            vreinterpretq_s64_s32(a1),
            vreinterpretq_s64_s32(a3),
        )),
    ]
}

/// 4x4 H.264 residual FDCT + deadzone quantisation using NEON.
///
/// # Safety
/// NEON must be available (AArch64 baseline); caller guarantees `check_grid` passed for `src`
/// and `pred`, `dc.len() >= bw * bh`, `levels.len() >= bw * bh`, and `15 <= q.qbits <= 23`.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "neon")]
pub(crate) unsafe fn residual_quant_neon(
    src: &[u8],
    src_stride: usize,
    pred: &[u8],
    pred_stride: usize,
    (bw, bh): (usize, usize),
    q: &Quant4,
    thr: &[u16; 16],
    ac_only: bool,
    dc: &mut [i32],
    levels: &mut [[i32; 16]],
    mut masks: Option<&mut [u16]>,
) {
    let sp = src.as_ptr();
    let pp = pred.as_ptr();
    // SAFETY: `q.mf` has 16 `i32` elements.
    let (mf0, mf1, mf2, mf3) = unsafe {
        (
            vld1q_s32(q.mf.as_ptr()),
            vld1q_s32(q.mf.as_ptr().add(4)),
            vld1q_s32(q.mf.as_ptr().add(8)),
            vld1q_s32(q.mf.as_ptr().add(12)),
        )
    };
    let fv = vdupq_n_s32(q.f);
    let max_v = vdupq_n_s32(LEVEL_MAX);
    let neg_qbits = vdupq_n_s32(-(q.qbits as i32));
    let zero_s32 = vdupq_n_s32(0);
    // SAFETY: `thr` has 16 `u16` elements = two `uint16x8_t` vectors.
    let (thr0, thr1) = unsafe { (vld1q_u16(thr.as_ptr()), vld1q_u16(thr.as_ptr().add(8))) };
    // SAFETY: constant 4-lane bitmask arrays fit exactly in `uint32x4_t`.
    let (bits0, bits1, bits2, bits3) = unsafe {
        const BITS0: [u32; 4] = [1, 2, 4, 8];
        const BITS1: [u32; 4] = [16, 32, 64, 128];
        const BITS2: [u32; 4] = [256, 512, 1024, 2048];
        const BITS3: [u32; 4] = [4096, 8192, 16384, 32768];
        (
            vld1q_u32(BITS0.as_ptr()),
            vld1q_u32(BITS1.as_ptr()),
            vld1q_u32(BITS2.as_ptr()),
            vld1q_u32(BITS3.as_ptr()),
        )
    };

    let mut b = 0usize;
    for by in 0..bh {
        let sy_base = by * 4 * src_stride;
        let py_base = by * 4 * pred_stride;
        let mut bx = 0usize;
        while bx + 1 < bw {
            let sx = sy_base + bx * 4;
            let px = py_base + bx * 4;
            // SAFETY: `check_grid` ensures 8 readable bytes per row (two adjacent 4x4 blocks).
            unsafe {
                macro_rules! load_pair {
                    ($row:expr) => {{
                        let s8 = vld1_u8(sp.add(sx + $row * src_stride));
                        let p8 = vld1_u8(pp.add(px + $row * pred_stride));
                        vreinterpretq_s16_u16(vsubl_u8(s8, p8))
                    }};
                }
                let r = [load_pair!(0), load_pair!(1), load_pair!(2), load_pair!(3)];

                // Column butterfly (exact `i16`, max magnitude 9180) for 2 blocks in parallel.
                let a = vaddq_s16(r[0], r[3]);
                let bb = vaddq_s16(r[1], r[2]);
                let c = vsubq_s16(r[1], r[2]);
                let d = vsubq_s16(r[0], r[3]);
                let t = [
                    vaddq_s16(a, bb),
                    vaddq_s16(vshlq_n_s16::<1>(d), c),
                    vsubq_s16(a, bb),
                    vsubq_s16(d, vshlq_n_s16::<1>(c)),
                ];
                let u = transpose_4x4_s16_x2(t);

                // Row butterfly (transposed output).
                let a = vaddq_s16(u[0], u[3]);
                let bb = vaddq_s16(u[1], u[2]);
                let c = vsubq_s16(u[1], u[2]);
                let d = vsubq_s16(u[0], u[3]);
                let co_t = [
                    vaddq_s16(a, bb),
                    vaddq_s16(vshlq_n_s16::<1>(d), c),
                    vsubq_s16(a, bb),
                    vsubq_s16(d, vshlq_n_s16::<1>(c)),
                ];
                let co = transpose_4x4_s16_x2(co_t);
                *dc.get_unchecked_mut(b) = i32::from(vgetq_lane_s16::<0>(co[0]));
                *dc.get_unchecked_mut(b + 1) = i32::from(vgetq_lane_s16::<4>(co[0]));

                let q4 = |c16: int16x4_t, mf: int32x4_t| {
                    let v = vmovl_s16(c16);
                    let mask = vcltzq_s32(v);
                    let mag = vmlaq_s32(fv, vabsq_s32(v), mf);
                    // `neg_qbits` is in `-23..=-15`, so `vshlq_s32` shifts right arithmetically.
                    let l = vminq_s32(vshlq_s32(mag, neg_qbits), max_v);
                    vbslq_s32(mask, vnegq_s32(l), l)
                };

                // Block 0 (low 64-bit half).
                let dst0 = levels.get_unchecked_mut(b).as_mut_ptr();
                let b0_01 = vcombine_s16(vget_low_s16(co[0]), vget_low_s16(co[1]));
                let b0_23 = vcombine_s16(vget_low_s16(co[2]), vget_low_s16(co[3]));
                let z0 = vorrq_u16(
                    vqsubq_u16(vreinterpretq_u16_s16(vabsq_s16(b0_01)), thr0),
                    vqsubq_u16(vreinterpretq_u16_s16(vabsq_s16(b0_23)), thr1),
                );
                if vmaxvq_u16(z0) == 0 {
                    vst1q_s32(dst0, zero_s32);
                    vst1q_s32(dst0.add(4), zero_s32);
                    vst1q_s32(dst0.add(8), zero_s32);
                    vst1q_s32(dst0.add(12), zero_s32);
                    if let Some(m) = masks.as_deref_mut() {
                        *m.get_unchecked_mut(b) = 0;
                    }
                } else {
                    let l0a = q4(vget_low_s16(co[0]), mf0);
                    let l0b = q4(vget_low_s16(co[1]), mf1);
                    let l0c = q4(vget_low_s16(co[2]), mf2);
                    let l0d = q4(vget_low_s16(co[3]), mf3);
                    vst1q_s32(dst0, l0a);
                    vst1q_s32(dst0.add(4), l0b);
                    vst1q_s32(dst0.add(8), l0c);
                    vst1q_s32(dst0.add(12), l0d);
                    if ac_only {
                        *dst0 = 0;
                    }
                    if let Some(m) = masks.as_deref_mut() {
                        let comb0 = vorrq_u32(
                            vorrq_u32(
                                vbicq_u32(bits0, vceqq_s32(l0a, zero_s32)),
                                vbicq_u32(bits1, vceqq_s32(l0b, zero_s32)),
                            ),
                            vorrq_u32(
                                vbicq_u32(bits2, vceqq_s32(l0c, zero_s32)),
                                vbicq_u32(bits3, vceqq_s32(l0d, zero_s32)),
                            ),
                        );
                        let mask0 = vaddvq_u32(comb0) as u16;
                        *m.get_unchecked_mut(b) = if ac_only { mask0 & !1 } else { mask0 };
                    }
                }

                // Block 1 (high 64-bit half).
                let dst1 = levels.get_unchecked_mut(b + 1).as_mut_ptr();
                let b1_01 = vcombine_s16(vget_high_s16(co[0]), vget_high_s16(co[1]));
                let b1_23 = vcombine_s16(vget_high_s16(co[2]), vget_high_s16(co[3]));
                let z1 = vorrq_u16(
                    vqsubq_u16(vreinterpretq_u16_s16(vabsq_s16(b1_01)), thr0),
                    vqsubq_u16(vreinterpretq_u16_s16(vabsq_s16(b1_23)), thr1),
                );
                if vmaxvq_u16(z1) == 0 {
                    vst1q_s32(dst1, zero_s32);
                    vst1q_s32(dst1.add(4), zero_s32);
                    vst1q_s32(dst1.add(8), zero_s32);
                    vst1q_s32(dst1.add(12), zero_s32);
                    if let Some(m) = masks.as_deref_mut() {
                        *m.get_unchecked_mut(b + 1) = 0;
                    }
                } else {
                    let l1a = q4(vget_high_s16(co[0]), mf0);
                    let l1b = q4(vget_high_s16(co[1]), mf1);
                    let l1c = q4(vget_high_s16(co[2]), mf2);
                    let l1d = q4(vget_high_s16(co[3]), mf3);
                    vst1q_s32(dst1, l1a);
                    vst1q_s32(dst1.add(4), l1b);
                    vst1q_s32(dst1.add(8), l1c);
                    vst1q_s32(dst1.add(12), l1d);
                    if ac_only {
                        *dst1 = 0;
                    }
                    if let Some(m) = masks.as_deref_mut() {
                        let comb1 = vorrq_u32(
                            vorrq_u32(
                                vbicq_u32(bits0, vceqq_s32(l1a, zero_s32)),
                                vbicq_u32(bits1, vceqq_s32(l1b, zero_s32)),
                            ),
                            vorrq_u32(
                                vbicq_u32(bits2, vceqq_s32(l1c, zero_s32)),
                                vbicq_u32(bits3, vceqq_s32(l1d, zero_s32)),
                            ),
                        );
                        let mask1 = vaddvq_u32(comb1) as u16;
                        *m.get_unchecked_mut(b + 1) = if ac_only { mask1 & !1 } else { mask1 };
                    }
                }
            }
            b += 2;
            bx += 2;
        }
        if bx < bw {
            let sx = sy_base + bx * 4;
            let px = py_base + bx * 4;
            // SAFETY: `check_grid` ensures 4 readable bytes per row for all 4 rows.
            unsafe {
                macro_rules! load_row {
                    ($row:expr) => {{
                        let s4 = sp.add(sx + $row * src_stride).cast::<u32>().read_unaligned();
                        let p4 = pp
                            .add(px + $row * pred_stride)
                            .cast::<u32>()
                            .read_unaligned();
                        let sv = vreinterpret_u8_u32(vdup_n_u32(s4));
                        let pv = vreinterpret_u8_u32(vdup_n_u32(p4));
                        vreinterpret_s16_u16(vget_low_u16(vsubl_u8(sv, pv)))
                    }};
                }
                let r = [load_row!(0), load_row!(1), load_row!(2), load_row!(3)];

                // Column butterfly (exact `i16`, max magnitude 9180).
                let a = vadd_s16(r[0], r[3]);
                let bb = vadd_s16(r[1], r[2]);
                let c = vsub_s16(r[1], r[2]);
                let d = vsub_s16(r[0], r[3]);
                let t = [
                    vadd_s16(a, bb),
                    vadd_s16(vshl_n_s16::<1>(d), c),
                    vsub_s16(a, bb),
                    vsub_s16(d, vshl_n_s16::<1>(c)),
                ];
                let u = transpose_4x4_s16(t);

                // Row butterfly (transposed output).
                let a = vadd_s16(u[0], u[3]);
                let bb = vadd_s16(u[1], u[2]);
                let c = vsub_s16(u[1], u[2]);
                let d = vsub_s16(u[0], u[3]);
                let co_t = [
                    vadd_s16(a, bb),
                    vadd_s16(vshl_n_s16::<1>(d), c),
                    vsub_s16(a, bb),
                    vsub_s16(d, vshl_n_s16::<1>(c)),
                ];
                let co = transpose_4x4_s16(co_t);
                *dc.get_unchecked_mut(b) = i32::from(vget_lane_s16::<0>(co[0]));

                let q4 = |c16: int16x4_t, mf: int32x4_t| {
                    let v = vmovl_s16(c16);
                    let mask = vcltzq_s32(v);
                    let mag = vmlaq_s32(fv, vabsq_s32(v), mf);
                    // `neg_qbits` is in `-23..=-15`, so `vshlq_s32` shifts right arithmetically.
                    let l = vminq_s32(vshlq_s32(mag, neg_qbits), max_v);
                    vbslq_s32(mask, vnegq_s32(l), l)
                };

                let dst_ptr = levels.get_unchecked_mut(b).as_mut_ptr();
                let l0 = q4(co[0], mf0);
                let l1 = q4(co[1], mf1);
                let l2 = q4(co[2], mf2);
                let l3 = q4(co[3], mf3);
                vst1q_s32(dst_ptr, l0);
                vst1q_s32(dst_ptr.add(4), l1);
                vst1q_s32(dst_ptr.add(8), l2);
                vst1q_s32(dst_ptr.add(12), l3);
                if ac_only {
                    *dst_ptr = 0;
                }
                if let Some(m) = masks.as_deref_mut() {
                    let comb = vorrq_u32(
                        vorrq_u32(
                            vbicq_u32(bits0, vceqq_s32(l0, zero_s32)),
                            vbicq_u32(bits1, vceqq_s32(l1, zero_s32)),
                        ),
                        vorrq_u32(
                            vbicq_u32(bits2, vceqq_s32(l2, zero_s32)),
                            vbicq_u32(bits3, vceqq_s32(l3, zero_s32)),
                        ),
                    );
                    let mask = vaddvq_u32(comb) as u16;
                    *m.get_unchecked_mut(b) = if ac_only { mask & !1 } else { mask };
                }
            }
            b += 1;
        }
    }
}

/// 4x4 H.264 inverse transform + reconstruction using NEON.
///
/// Uses a 2-block `i16` fast path whenever two adjacent blocks have dequantised inputs bounded
/// by `|r| <= 2047` (exact, zero overflow risk since 2D IDCT gain <= 12.25 * 2047 < 32767);
/// falls back seamlessly to the `i32` path for larger coefficients or odd tails.
///
/// # Safety
/// NEON must be available (AArch64 baseline); caller guarantees `check_grid` passed for `pred`
/// and `dst`, `levels.len() >= bw * bh`, and `dc` (when `Some`) has length `>= bw * bh`.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "neon")]
pub(crate) unsafe fn recon_neon(
    levels: &[[i32; 16]],
    scale: &[i32; 16],
    dc: Option<&[i32]>,
    pred: &[u8],
    pred_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    (bw, bh): (usize, usize),
) {
    let pp = pred.as_ptr();
    let dp = dst.as_mut_ptr();
    // SAFETY: `scale` has 16 `i32` elements.
    let (sc0, sc1, sc2, sc3) = unsafe {
        (
            vld1q_s32(scale.as_ptr()),
            vld1q_s32(scale.as_ptr().add(4)),
            vld1q_s32(scale.as_ptr().add(8)),
            vld1q_s32(scale.as_ptr().add(12)),
        )
    };

    let recon_zero_block = |blk_idx: usize, px: usize, dx: usize| {
        // SAFETY: caller verified `check_grid` and `blk_idx < bw * bh`.
        unsafe {
            match dc {
                None => {
                    for row in 0..4 {
                        let v = pp
                            .add(px + row * pred_stride)
                            .cast::<u32>()
                            .read_unaligned();
                        dp.add(dx + row * dst_stride).cast::<u32>().write_unaligned(v);
                    }
                }
                Some(dcs) => {
                    let off = ((*dcs.get_unchecked(blk_idx) + 32) >> 6).clamp(-255, 255) as i16;
                    let off_v = vdupq_n_s16(off);
                    for row in 0..4 {
                        let p4 = pp
                            .add(px + row * pred_stride)
                            .cast::<u32>()
                            .read_unaligned();
                        let pv = vreinterpretq_s16_u16(vmovl_u8(vreinterpret_u8_u32(
                            vdup_n_u32(p4),
                        )));
                        let packed = vqmovun_s16(vaddq_s16(pv, off_v));
                        dp.add(dx + row * dst_stride)
                            .cast::<u32>()
                            .write_unaligned(vget_lane_u32::<0>(vreinterpret_u32_u8(packed)));
                    }
                }
            }
        }
    };

    let recon_i32_block = |blk_idx: usize,
                           lv: [int32x4_t; 4],
                           px: usize,
                           dx: usize| {
        // SAFETY: caller verified `check_grid` and `blk_idx < bw * bh`.
        unsafe {
            let mut r0 = vmulq_s32(lv[0], sc0);
            let r1 = vmulq_s32(lv[1], sc1);
            let r2 = vmulq_s32(lv[2], sc2);
            let r3 = vmulq_s32(lv[3], sc3);
            if let Some(dcs) = dc {
                r0 = vsetq_lane_s32::<0>(*dcs.get_unchecked(blk_idx), r0);
            }
            // Exact row-then-column order (`>> 1` does not commute across dimensions).
            let d_t = transpose_4x4_s32([r0, r1, r2, r3]);
            let e0 = vaddq_s32(d_t[0], d_t[2]);
            let e1 = vsubq_s32(d_t[0], d_t[2]);
            let e2 = vsubq_s32(vshrq_n_s32::<1>(d_t[1]), d_t[3]);
            let e3 = vaddq_s32(d_t[1], vshrq_n_s32::<1>(d_t[3]));
            let t_t = [
                vaddq_s32(e0, e3),
                vaddq_s32(e1, e2),
                vsubq_s32(e1, e2),
                vsubq_s32(e0, e3),
            ];
            let t = transpose_4x4_s32(t_t);

            // Column inverse butterfly + `(x + 32) >> 6`.
            let e0 = vaddq_s32(t[0], t[2]);
            let e1 = vsubq_s32(t[0], t[2]);
            let e2 = vsubq_s32(vshrq_n_s32::<1>(t[1]), t[3]);
            let e3 = vaddq_s32(t[1], vshrq_n_s32::<1>(t[3]));
            let o = [
                vrshrq_n_s32::<6>(vaddq_s32(e0, e3)),
                vrshrq_n_s32::<6>(vaddq_s32(e1, e2)),
                vrshrq_n_s32::<6>(vsubq_s32(e1, e2)),
                vrshrq_n_s32::<6>(vsubq_s32(e0, e3)),
            ];

            for (row, &rv) in o.iter().enumerate() {
                let p4 = pp
                    .add(px + row * pred_stride)
                    .cast::<u32>()
                    .read_unaligned();
                let p16 = vget_low_u16(vmovl_u8(vreinterpret_u8_u32(vdup_n_u32(p4))));
                let pv = vreinterpretq_s32_u32(vmovl_u16(p16));
                let sum = vaddq_s32(pv, rv);
                let n16 = vqmovn_s32(sum);
                let packed = vqmovun_s16(vcombine_s16(n16, n16));
                dp.add(dx + row * dst_stride)
                    .cast::<u32>()
                    .write_unaligned(vget_lane_u32::<0>(vreinterpret_u32_u8(packed)));
            }
        }
    };

    let mut b = 0usize;
    for by in 0..bh {
        let py_base = by * 4 * pred_stride;
        let dy_base = by * 4 * dst_stride;
        let mut bx = 0usize;
        while bx + 1 < bw {
            let px0 = py_base + bx * 4;
            let dx0 = dy_base + bx * 4;
            let px1 = px0 + 4;
            let dx1 = dx0 + 4;
            // SAFETY: `check_grid` ensures 8 readable/writable bytes per row for all 4 rows.
            unsafe {
                let lp0 = levels.get_unchecked(b).as_ptr();
                let lp1 = levels.get_unchecked(b + 1).as_ptr();
                let a = [
                    vld1q_s32(lp0),
                    vld1q_s32(lp0.add(4)),
                    vld1q_s32(lp0.add(8)),
                    vld1q_s32(lp0.add(12)),
                ];
                let c = [
                    vld1q_s32(lp1),
                    vld1q_s32(lp1.add(4)),
                    vld1q_s32(lp1.add(8)),
                    vld1q_s32(lp1.add(12)),
                ];
                let any_a = vorrq_s32(vorrq_s32(a[0], a[1]), vorrq_s32(a[2], a[3]));
                let any_c = vorrq_s32(vorrq_s32(c[0], c[1]), vorrq_s32(c[2], c[3]));
                let az = vmaxvq_u32(vreinterpretq_u32_s32(any_a)) == 0;
                let cz = vmaxvq_u32(vreinterpretq_u32_s32(any_c)) == 0;
                if az && cz {
                    recon_zero_block(b, px0, dx0);
                    recon_zero_block(b + 1, px1, dx1);
                } else {
                    let mut ra0 = vmulq_s32(a[0], sc0);
                    let ra1 = vmulq_s32(a[1], sc1);
                    let ra2 = vmulq_s32(a[2], sc2);
                    let ra3 = vmulq_s32(a[3], sc3);
                    let mut rc0 = vmulq_s32(c[0], sc0);
                    let rc1 = vmulq_s32(c[1], sc1);
                    let rc2 = vmulq_s32(c[2], sc2);
                    let rc3 = vmulq_s32(c[3], sc3);
                    if let Some(dcs) = dc {
                        ra0 = vsetq_lane_s32::<0>(*dcs.get_unchecked(b), ra0);
                        rc0 = vsetq_lane_s32::<0>(*dcs.get_unchecked(b + 1), rc0);
                    }
                    let abs_max = vorrq_s32(
                        vorrq_s32(
                            vorrq_s32(vabsq_s32(ra0), vabsq_s32(ra1)),
                            vorrq_s32(vabsq_s32(ra2), vabsq_s32(ra3)),
                        ),
                        vorrq_s32(
                            vorrq_s32(vabsq_s32(rc0), vabsq_s32(rc1)),
                            vorrq_s32(vabsq_s32(rc2), vabsq_s32(rc3)),
                        ),
                    );
                    if vmaxvq_u32(vreinterpretq_u32_s32(abs_max)) <= 2047 {
                        // 2-block `i16` fast path: strictly bit-exact with zero overflow.
                        let r = [
                            vcombine_s16(vmovn_s32(ra0), vmovn_s32(rc0)),
                            vcombine_s16(vmovn_s32(ra1), vmovn_s32(rc1)),
                            vcombine_s16(vmovn_s32(ra2), vmovn_s32(rc2)),
                            vcombine_s16(vmovn_s32(ra3), vmovn_s32(rc3)),
                        ];
                        let d_t = transpose_4x4_s16_x2(r);
                        let e0 = vaddq_s16(d_t[0], d_t[2]);
                        let e1 = vsubq_s16(d_t[0], d_t[2]);
                        let e2 = vsubq_s16(vshrq_n_s16::<1>(d_t[1]), d_t[3]);
                        let e3 = vaddq_s16(d_t[1], vshrq_n_s16::<1>(d_t[3]));
                        let t_t = [
                            vaddq_s16(e0, e3),
                            vaddq_s16(e1, e2),
                            vsubq_s16(e1, e2),
                            vsubq_s16(e0, e3),
                        ];
                        let t = transpose_4x4_s16_x2(t_t);
                        let e0 = vaddq_s16(t[0], t[2]);
                        let e1 = vsubq_s16(t[0], t[2]);
                        let e2 = vsubq_s16(vshrq_n_s16::<1>(t[1]), t[3]);
                        let e3 = vaddq_s16(t[1], vshrq_n_s16::<1>(t[3]));
                        let o = [
                            vrshrq_n_s16::<6>(vaddq_s16(e0, e3)),
                            vrshrq_n_s16::<6>(vaddq_s16(e1, e2)),
                            vrshrq_n_s16::<6>(vsubq_s16(e1, e2)),
                            vrshrq_n_s16::<6>(vsubq_s16(e0, e3)),
                        ];
                        for (row, &rv) in o.iter().enumerate() {
                            let p8 = vld1_u8(pp.add(px0 + row * pred_stride));
                            let pv = vreinterpretq_s16_u16(vmovl_u8(p8));
                            let packed = vqmovun_s16(vaddq_s16(pv, rv));
                            vst1_u8(dp.add(dx0 + row * dst_stride), packed);
                        }
                    } else {
                        if az {
                            recon_zero_block(b, px0, dx0);
                        } else {
                            recon_i32_block(b, a, px0, dx0);
                        }
                        if cz {
                            recon_zero_block(b + 1, px1, dx1);
                        } else {
                            recon_i32_block(b + 1, c, px1, dx1);
                        }
                    }
                }
            }
            b += 2;
            bx += 2;
        }
        if bx < bw {
            let px = py_base + bx * 4;
            let dx = dy_base + bx * 4;
            // SAFETY: `check_grid` ensures 4 readable/writable bytes per row for all 4 rows.
            unsafe {
                let lp = levels.get_unchecked(b).as_ptr();
                let lv = [
                    vld1q_s32(lp),
                    vld1q_s32(lp.add(4)),
                    vld1q_s32(lp.add(8)),
                    vld1q_s32(lp.add(12)),
                ];
                let any = vorrq_s32(vorrq_s32(lv[0], lv[1]), vorrq_s32(lv[2], lv[3]));
                if vmaxvq_u32(vreinterpretq_u32_s32(any)) == 0 {
                    recon_zero_block(b, px, dx);
                } else {
                    recon_i32_block(b, lv, px, dx);
                }
            }
            b += 1;
        }
    }
}
