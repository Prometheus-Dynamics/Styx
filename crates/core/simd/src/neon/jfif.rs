//! NEON rows for [`crate::jfif`]: 16 samples a step, in 32-bit sums.

use core::arch::aarch64::*;

use crate::jfif::JfifMatrix;

/// `a·x + b·y` for eight words of each.
#[inline]
#[target_feature(enable = "neon")]
fn sums(x: int16x8_t, a: i16, y: int16x8_t, b: i16) -> int32x4x2_t {
    int32x4x2_t(
        vmlal_n_s16(vmull_n_s16(vget_low_s16(x), a), vget_low_s16(y), b),
        vmlal_high_n_s16(vmull_high_n_s16(x, a), y, b),
    )
}

/// Eight 32-bit sums out of Q14, rounding half up, as words.
#[inline]
#[target_feature(enable = "neon")]
fn words(s: int32x4x2_t) -> int16x8_t {
    vqrshrn_high_n_s32::<14>(vqrshrn_n_s32::<14>(s.0), s.1)
}

/// Eight bytes less `offset`, as words.
#[inline]
#[target_feature(enable = "neon")]
fn less(v: uint8x8_t, offset: uint8x8_t) -> int16x8_t {
    vreinterpretq_s16_u16(vsubl_u8(v, offset))
}

/// # Safety
/// NEON must be available; `cb` and `cr` hold a sample for each two of `y`, or the matrix takes
/// no chroma into luma.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn luma(y: &mut [u8], cb: &[u8], cr: &[u8], m: &JfifMatrix) -> usize {
    let [k, ku, kv] = m.y;
    let (black, mid) = (vdup_n_u8(m.offset), vdup_n_u8(128));
    let with_chroma = m.luma_needs_chroma();
    let steps = y.len() / 16;
    for i in 0..steps {
        // SAFETY: 16 bytes at `16 i` of `y`, and 8 at `8 i` of each chroma row.
        unsafe {
            let at = y.as_mut_ptr().add(16 * i);
            let v = vld1q_u8(at);
            let scaled = |v: uint8x8_t| {
                let v = less(v, black);
                int32x4x2_t(vmull_n_s16(vget_low_s16(v), k), vmull_high_n_s16(v, k))
            };
            let (mut lo, mut hi) = (scaled(vget_low_u8(v)), scaled(vget_high_u8(v)));
            if with_chroma {
                let half = |row: &[u8]| less(vld1_u8(row.as_ptr().add(8 * i)), mid);
                // Each chroma sample under its two luma ones.
                let c = sums(half(cb), ku, half(cr), kv);
                let (a, b) = (vzipq_s32(c.0, c.0), vzipq_s32(c.1, c.1));
                lo = int32x4x2_t(vaddq_s32(lo.0, a.0), vaddq_s32(lo.1, a.1));
                hi = int32x4x2_t(vaddq_s32(hi.0, b.0), vaddq_s32(hi.1, b.1));
            }
            vst1q_u8(at, vqmovun_high_s16(vqmovun_s16(words(lo)), words(hi)));
        }
    }
    steps * 16
}

/// # Safety
/// NEON must be available; `cr` holds as many samples as `cb`.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn chroma(cb: &mut [u8], cr: &mut [u8], m: &JfifMatrix) -> usize {
    let mid = vdup_n_u8(128);
    let back = vdupq_n_s16(128);
    let steps = cb.len() / 16;
    for i in 0..steps {
        // SAFETY: 16 bytes at `16 i` of each row.
        unsafe {
            let (pu, pv) = (cb.as_mut_ptr().add(16 * i), cr.as_mut_ptr().add(16 * i));
            let (u, v) = (vld1q_u8(pu), vld1q_u8(pv));
            let (ul, uh) = (less(vget_low_u8(u), mid), less(vget_high_u8(u), mid));
            let (vl, vh) = (less(vget_low_u8(v), mid), less(vget_high_u8(v), mid));
            let to = |[a, b]: [i16; 2]| {
                let lo = vaddq_s16(words(sums(ul, a, vl, b)), back);
                let hi = vaddq_s16(words(sums(uh, a, vh, b)), back);
                vqmovun_high_s16(vqmovun_s16(lo), hi)
            };
            vst1q_u8(pu, to(m.cb));
            vst1q_u8(pv, to(m.cr));
        }
    }
    steps * 16
}
