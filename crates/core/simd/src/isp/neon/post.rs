//! NEON leaves of the output picture's stages, 8 samples a step in 16-bit lanes.
//!
//! SAFETY (every leaf): NEON is always available on AArch64, and the dispatcher sized the rows
//! as each leaf reads them.

use core::arch::aarch64::*;

use super::{SimdBackend, done};
use crate::isp::post::RCP;

/// The low and high bytes of [`RCP`], as lookup tables.
const fn rcp_bytes(shift: u32) -> [u8; 16] {
    let mut t = [0u8; 16];
    let mut i = 0;
    while i < RCP.len() {
        t[i] = (RCP[i] >> shift) as u8;
        i += 1;
    }
    t
}
const RCP_LO: [u8; 16] = rcp_bytes(0);
const RCP_HI: [u8; 16] = rcp_bytes(8);

#[inline(always)]
unsafe fn widen(v: uint8x8_t) -> int16x8_t {
    // SAFETY: register-only NEON vector instruction; NEON enabled by caller.
    unsafe { vreinterpretq_s16_u16(vmovl_u8(v)) }
}

/// `(d k + 128) >> 8` in 16 bits (the result must fit).
#[inline(always)]
unsafe fn scale_q8(d: int16x8_t, k: i16) -> int16x8_t {
    // SAFETY: register-only NEON vector instructions; NEON enabled by caller.
    unsafe {
        vcombine_s16(
            vrshrn_n_s32::<8>(vmull_n_s16(vget_low_s16(d), k)),
            vrshrn_n_s32::<8>(vmull_n_s16(vget_high_s16(d), k)),
        )
    }
}

/// `((k R + k G + k B + 128) >> 8) + 128`. The sum reaches 32640 and only the rounding can pass
/// `i16`: saturating it gives 127 + 128 = 255, which the clamp would.
#[inline(always)]
unsafe fn chroma_lane(px: [int16x8_t; 3], k: [i16; 3]) -> uint8x8_t {
    // SAFETY: register-only NEON vector instructions; NEON enabled by caller.
    unsafe {
        let s = vaddq_s16(
            vaddq_s16(vmulq_n_s16(px[0], k[0]), vmulq_n_s16(px[1], k[1])),
            vmulq_n_s16(px[2], k[2]),
        );
        let c = vdupq_n_s16(128);
        vqmovun_s16(vaddq_s16(vshrq_n_s16::<8>(vqaddq_s16(s, c)), c))
    }
}

#[target_feature(enable = "neon")]
unsafe fn rgb_to_planes(
    rgb: &[u8],
    y: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 24 bytes read and 8 written per plane at `x`, `x + 8 <= width`.
    unsafe {
        let (kr, kg, kb) = (vdup_n_u8(77), vdup_n_u8(150), vdup_n_u8(29));
        while x + 8 <= width {
            let px = vld3_u8(rgb.as_ptr().add(3 * x));
            let luma = vmlal_u8(vmlal_u8(vmull_u8(px.0, kr), px.1, kg), px.2, kb);
            vst1_u8(y.as_mut_ptr().add(x), vrshrn_n_u16::<8>(luma));
            let l = [widen(px.0), widen(px.1), widen(px.2)];
            vst1_u8(cb.as_mut_ptr().add(x), chroma_lane(l, [-43, -85, 128]));
            vst1_u8(cr.as_mut_ptr().add(x), chroma_lane(l, [128, -107, -21]));
            x += 8;
        }
    }
    x
}

#[target_feature(enable = "neon")]
unsafe fn planes_to_rgb(planes: [&[u8]; 3], rgb: [&mut [u8]; 3], width: usize) -> usize {
    let [r, g, b] = rgb;
    let mut x = 0;
    // SAFETY: 8 bytes of each plane read and written at `x`, `x + 8 <= width`.
    unsafe {
        let mid = vdupq_n_s16(128);
        while x + 8 <= width {
            let y = widen(vld1_u8(planes[0].as_ptr().add(x)));
            let cb = vsubq_s16(widen(vld1_u8(planes[1].as_ptr().add(x))), mid);
            let cr = vsubq_s16(widen(vld1_u8(planes[2].as_ptr().add(x))), mid);
            // `359 = 256 + 103`, `-183 = -256 + 73`, `454 = 512 - 58` keep the products in 16 bits.
            let sr = vshrq_n_s16::<8>(vaddq_s16(vmulq_n_s16(cr, 103), mid));
            let sg = vshrq_n_s16::<8>(vaddq_s16(
                vaddq_s16(vmulq_n_s16(cb, -88), vmulq_n_s16(cr, 73)),
                mid,
            ));
            let sb = vshrq_n_s16::<8>(vaddq_s16(vmulq_n_s16(cb, -58), mid));
            let out = [
                vaddq_s16(vaddq_s16(y, cr), sr),
                vaddq_s16(vsubq_s16(y, cr), sg),
                vaddq_s16(vaddq_s16(y, vaddq_s16(cb, cb)), sb),
            ];
            vst1_u8(r.as_mut_ptr().add(x), vqmovun_s16(out[0]));
            vst1_u8(g.as_mut_ptr().add(x), vqmovun_s16(out[1]));
            vst1_u8(b.as_mut_ptr().add(x), vqmovun_s16(out[2]));
            x += 8;
        }
    }
    x
}

#[target_feature(enable = "neon")]
unsafe fn rgb_planes_to_ycbcr(
    rgb: [&[u8]; 3],
    y: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes read from each plane and written to each output plane at `x`, `x + 16 <= width`.
    unsafe {
        let (kr, kg, kb) = (vdup_n_u8(77), vdup_n_u8(150), vdup_n_u8(29));
        while x + 16 <= width {
            let r = vld1q_u8(rgb[0].as_ptr().add(x));
            let g = vld1q_u8(rgb[1].as_ptr().add(x));
            let b = vld1q_u8(rgb[2].as_ptr().add(x));
            let (rl, rh) = (vget_low_u8(r), vget_high_u8(r));
            let (gl, gh) = (vget_low_u8(g), vget_high_u8(g));
            let (bl, bh) = (vget_low_u8(b), vget_high_u8(b));
            let yl = vrshrn_n_u16::<8>(vmlal_u8(vmlal_u8(vmull_u8(rl, kr), gl, kg), bl, kb));
            let yh = vrshrn_n_u16::<8>(vmlal_u8(vmlal_u8(vmull_u8(rh, kr), gh, kg), bh, kb));
            vst1q_u8(y.as_mut_ptr().add(x), vcombine_u8(yl, yh));
            let ll = [widen(rl), widen(gl), widen(bl)];
            let lh = [widen(rh), widen(gh), widen(bh)];
            vst1q_u8(
                cb.as_mut_ptr().add(x),
                vcombine_u8(chroma_lane(ll, [-43, -85, 128]), chroma_lane(lh, [-43, -85, 128])),
            );
            vst1q_u8(
                cr.as_mut_ptr().add(x),
                vcombine_u8(
                    chroma_lane(ll, [128, -107, -21]),
                    chroma_lane(lh, [128, -107, -21]),
                ),
            );
            x += 16;
        }
        while x + 8 <= width {
            let r = vld1_u8(rgb[0].as_ptr().add(x));
            let g = vld1_u8(rgb[1].as_ptr().add(x));
            let b = vld1_u8(rgb[2].as_ptr().add(x));
            let luma = vmlal_u8(vmlal_u8(vmull_u8(r, kr), g, kg), b, kb);
            vst1_u8(y.as_mut_ptr().add(x), vrshrn_n_u16::<8>(luma));
            let l = [widen(r), widen(g), widen(b)];
            vst1_u8(cb.as_mut_ptr().add(x), chroma_lane(l, [-43, -85, 128]));
            vst1_u8(cr.as_mut_ptr().add(x), chroma_lane(l, [128, -107, -21]));
            x += 8;
        }
    }
    x
}

#[target_feature(enable = "neon")]
unsafe fn box_2x2_nv12(
    cb0: &[u8],
    cb1: &[u8],
    cr0: &[u8],
    cr1: &[u8],
    uv: &mut [u8],
    pairs: usize,
) -> usize {
    let mut i = 0;
    // SAFETY: 16 bytes read per chroma row at `2 * i`, 16 bytes written to `uv` at `2 * i`.
    unsafe {
        while i + 8 <= pairs {
            let off = 2 * i;
            let cb_sum = vaddq_u16(
                vpaddlq_u8(vld1q_u8(cb0.as_ptr().add(off))),
                vpaddlq_u8(vld1q_u8(cb1.as_ptr().add(off))),
            );
            let cr_sum = vaddq_u16(
                vpaddlq_u8(vld1q_u8(cr0.as_ptr().add(off))),
                vpaddlq_u8(vld1q_u8(cr1.as_ptr().add(off))),
            );
            let out = uint8x8x2_t(vrshrn_n_u16::<2>(cb_sum), vrshrn_n_u16::<2>(cr_sum));
            vst2_u8(uv.as_mut_ptr().add(off), out);
            i += 8;
        }
    }
    i
}

#[target_feature(enable = "neon")]
unsafe fn box_2x2_i420(row0: &[u8], row1: &[u8], dst: &mut [u8], pairs: usize) -> usize {
    let mut i = 0;
    // SAFETY: 16 bytes read per row at `2 * i`, 8 bytes written to `dst` at `i`.
    unsafe {
        while i + 8 <= pairs {
            let off = 2 * i;
            let sum = vaddq_u16(
                vpaddlq_u8(vld1q_u8(row0.as_ptr().add(off))),
                vpaddlq_u8(vld1q_u8(row1.as_ptr().add(off))),
            );
            vst1_u8(dst.as_mut_ptr().add(i), vrshrn_n_u16::<2>(sum));
            i += 8;
        }
    }
    i
}

/// Direct JFIF BT.601-full `[Y, Cb, Cr]` -> BT.709-limited `Y` (`<= 1 LSB` vs RGB round-trip).
#[target_feature(enable = "neon")]
unsafe fn bt601_to_bt709_y(planes: [&[u8]; 3], dst: &mut [u8], width: usize) -> usize {
    let mut x = 0;
    // SAFETY: 8 bytes read per plane and 8 bytes written to `dst` at `x`, `x + 8 <= width`.
    unsafe {
        let mid = vdupq_n_s16(128);
        let off = vdupq_n_s16(16);
        while x + 8 <= width {
            let y = widen(vld1_u8(planes[0].as_ptr().add(x)));
            let cb = vsubq_s16(widen(vld1_u8(planes[1].as_ptr().add(x))), mid);
            let cr = vsubq_s16(widen(vld1_u8(planes[2].as_ptr().add(x))), mid);
            let lo = vaddq_s32(
                vaddq_s32(
                    vmull_n_s16(vget_low_s16(y), 220),
                    vmull_n_s16(vget_low_s16(cb), -26),
                ),
                vmull_n_s16(vget_low_s16(cr), -46),
            );
            let hi = vaddq_s32(
                vaddq_s32(
                    vmull_n_s16(vget_high_s16(y), 220),
                    vmull_n_s16(vget_high_s16(cb), -26),
                ),
                vmull_n_s16(vget_high_s16(cr), -46),
            );
            let out = vaddq_s16(
                vcombine_s16(vrshrn_n_s32::<8>(lo), vrshrn_n_s32::<8>(hi)),
                off,
            );
            vst1_u8(dst.as_mut_ptr().add(x), vqmovun_s16(out));
            x += 8;
        }
    }
    x
}

/// Direct JFIF BT.601-full 2x2 chroma rows -> BT.709-limited NV12 (`interleaved`) or I420.
#[target_feature(enable = "neon")]
unsafe fn bt601_to_bt709_uv(
    cb: [&[u8]; 2],
    cr: [&[u8]; 2],
    out: [&mut [u8]; 2],
    pairs: usize,
    interleaved: bool,
) -> usize {
    let [cb0, cb1] = cb;
    let [cr0, cr1] = cr;
    let [u, v] = out;
    let mut i = 0;
    // SAFETY: 16 bytes read per chroma row at `2 * i`; 16 (interleaved) or 8 bytes written.
    unsafe {
        let mid = vdupq_n_s16(128);
        while i + 8 <= pairs {
            let off = 2 * i;
            let cb_sum = vaddq_u16(
                vpaddlq_u8(vld1q_u8(cb0.as_ptr().add(off))),
                vpaddlq_u8(vld1q_u8(cb1.as_ptr().add(off))),
            );
            let cr_sum = vaddq_u16(
                vpaddlq_u8(vld1q_u8(cr0.as_ptr().add(off))),
                vpaddlq_u8(vld1q_u8(cr1.as_ptr().add(off))),
            );
            let cb = vsubq_s16(vreinterpretq_s16_u16(vrshrq_n_u16::<2>(cb_sum)), mid);
            let cr = vsubq_s16(vreinterpretq_s16_u16(vrshrq_n_u16::<2>(cr_sum)), mid);
            let u_lo = vaddq_s32(
                vmull_n_s16(vget_low_s16(cb), 228),
                vmull_n_s16(vget_low_s16(cr), 25),
            );
            let u_hi = vaddq_s32(
                vmull_n_s16(vget_high_s16(cb), 228),
                vmull_n_s16(vget_high_s16(cr), 25),
            );
            let v_lo = vaddq_s32(
                vmull_n_s16(vget_low_s16(cb), 17),
                vmull_n_s16(vget_low_s16(cr), 230),
            );
            let v_hi = vaddq_s32(
                vmull_n_s16(vget_high_s16(cb), 17),
                vmull_n_s16(vget_high_s16(cr), 230),
            );
            let u_out = vqmovun_s16(vaddq_s16(
                vcombine_s16(vrshrn_n_s32::<8>(u_lo), vrshrn_n_s32::<8>(u_hi)),
                mid,
            ));
            let v_out = vqmovun_s16(vaddq_s16(
                vcombine_s16(vrshrn_n_s32::<8>(v_lo), vrshrn_n_s32::<8>(v_hi)),
                mid,
            ));
            if interleaved {
                vst2_u8(u.as_mut_ptr().add(off), uint8x8x2_t(u_out, v_out));
            } else {
                vst1_u8(u.as_mut_ptr().add(i), u_out);
                vst1_u8(v.as_mut_ptr().add(i), v_out);
            }
            i += 8;
        }
    }
    i
}

#[target_feature(enable = "neon")]
unsafe fn sigma_8(
    neighbors: [uint16x8_t; 8],
    c: uint16x8_t,
    t: uint16x8_t,
    tables: (uint8x16_t, uint8x16_t),
    s: i16,
) -> uint8x8_t {
    let (lo_table, hi_table) = tables;
    // SAFETY: register-only NEON instructions; NEON enabled by caller.
    unsafe {
        let mut sum = c;
        let mut cnt = vdupq_n_u16(1);
        for v in neighbors {
            let ok = vcleq_u16(vshlq_n_u16::<2>(vabdq_u16(v, c)), t);
            sum = vaddq_u16(sum, vandq_u16(ok, v));
            cnt = vsubq_u16(cnt, ok);
        }
        let index = vreinterpretq_u8_u16(cnt);
        let rcp = vorrq_u16(
            vreinterpretq_u16_u8(vqtbl1q_u8(lo_table, index)),
            vshlq_n_u16::<8>(vreinterpretq_u16_u8(vqtbl1q_u8(hi_table, index))),
        );
        let avg = vcombine_u16(
            vrshrn_n_u32::<16>(vmull_u16(vget_low_u16(sum), vget_low_u16(rcp))),
            vrshrn_n_u32::<16>(vmull_u16(vget_high_u16(sum), vget_high_u16(rcp))),
        );
        let cs = vreinterpretq_s16_u16(c);
        let d = vsubq_s16(vreinterpretq_s16_u16(avg), cs);
        vqmovun_s16(vaddq_s16(cs, scale_q8(d, s)))
    }
}

#[inline(always)]
unsafe fn load_thr_8(cur: &[u8], off: usize, table: &[u16; 256]) -> uint16x8_t {
    // SAFETY: `cur[off..off+8]` and `table[0..256]` are in bounds per caller.
    unsafe {
        let mut t = vdupq_n_u16(0);
        t = vsetq_lane_u16::<0>(*table.get_unchecked(*cur.get_unchecked(off) as usize), t);
        t = vsetq_lane_u16::<1>(*table.get_unchecked(*cur.get_unchecked(off + 1) as usize), t);
        t = vsetq_lane_u16::<2>(*table.get_unchecked(*cur.get_unchecked(off + 2) as usize), t);
        t = vsetq_lane_u16::<3>(*table.get_unchecked(*cur.get_unchecked(off + 3) as usize), t);
        t = vsetq_lane_u16::<4>(*table.get_unchecked(*cur.get_unchecked(off + 4) as usize), t);
        t = vsetq_lane_u16::<5>(*table.get_unchecked(*cur.get_unchecked(off + 5) as usize), t);
        t = vsetq_lane_u16::<6>(*table.get_unchecked(*cur.get_unchecked(off + 6) as usize), t);
        t = vsetq_lane_u16::<7>(*table.get_unchecked(*cur.get_unchecked(off + 7) as usize), t);
        t
    }
}

#[target_feature(enable = "neon")]
unsafe fn sigma(rows: [&[u8]; 3], dst: &mut [u8], table: &[u16; 256], s: i16) -> usize {
    let width = dst.len();
    let [up, cur, dn] = rows;
    let mut x = 0;
    // SAFETY: 16 bytes read from `x`, `x+1`, `x+2` (within `width + 2`); 16 written at `x`.
    unsafe {
        let (lo_table, hi_table) = (vld1q_u8(RCP_LO.as_ptr()), vld1q_u8(RCP_HI.as_ptr()));
        while x + 16 <= width {
            let ul16 = vld1q_u8(up.as_ptr().add(x));
            let uc16 = vld1q_u8(up.as_ptr().add(x + 1));
            let ur16 = vld1q_u8(up.as_ptr().add(x + 2));
            let cl16 = vld1q_u8(cur.as_ptr().add(x));
            let cc16 = vld1q_u8(cur.as_ptr().add(x + 1));
            let cr16 = vld1q_u8(cur.as_ptr().add(x + 2));
            let dl16 = vld1q_u8(dn.as_ptr().add(x));
            let dc16 = vld1q_u8(dn.as_ptr().add(x + 1));
            let dr16 = vld1q_u8(dn.as_ptr().add(x + 2));
            let t_lo = load_thr_8(cur, x + 1, table);
            let t_hi = load_thr_8(cur, x + 9, table);
            let out_lo = sigma_8(
                [
                    vmovl_u8(vget_low_u8(ul16)),
                    vmovl_u8(vget_low_u8(uc16)),
                    vmovl_u8(vget_low_u8(ur16)),
                    vmovl_u8(vget_low_u8(cl16)),
                    vmovl_u8(vget_low_u8(cr16)),
                    vmovl_u8(vget_low_u8(dl16)),
                    vmovl_u8(vget_low_u8(dc16)),
                    vmovl_u8(vget_low_u8(dr16)),
                ],
                vmovl_u8(vget_low_u8(cc16)),
                t_lo,
                (lo_table, hi_table),
                s,
            );
            let out_hi = sigma_8(
                [
                    vmovl_u8(vget_high_u8(ul16)),
                    vmovl_u8(vget_high_u8(uc16)),
                    vmovl_u8(vget_high_u8(ur16)),
                    vmovl_u8(vget_high_u8(cl16)),
                    vmovl_u8(vget_high_u8(cr16)),
                    vmovl_u8(vget_high_u8(dl16)),
                    vmovl_u8(vget_high_u8(dc16)),
                    vmovl_u8(vget_high_u8(dr16)),
                ],
                vmovl_u8(vget_high_u8(cc16)),
                t_hi,
                (lo_table, hi_table),
                s,
            );
            vst1q_u8(dst.as_mut_ptr().add(x), vcombine_u8(out_lo, out_hi));
            x += 16;
        }
        while x + 8 <= width {
            let t = load_thr_8(cur, x + 1, table);
            let out = sigma_8(
                [
                    vmovl_u8(vld1_u8(up.as_ptr().add(x))),
                    vmovl_u8(vld1_u8(up.as_ptr().add(x + 1))),
                    vmovl_u8(vld1_u8(up.as_ptr().add(x + 2))),
                    vmovl_u8(vld1_u8(cur.as_ptr().add(x))),
                    vmovl_u8(vld1_u8(cur.as_ptr().add(x + 2))),
                    vmovl_u8(vld1_u8(dn.as_ptr().add(x))),
                    vmovl_u8(vld1_u8(dn.as_ptr().add(x + 1))),
                    vmovl_u8(vld1_u8(dn.as_ptr().add(x + 2))),
                ],
                vmovl_u8(vld1_u8(cur.as_ptr().add(x + 1))),
                t,
                (lo_table, hi_table),
                s,
            );
            vst1_u8(dst.as_mut_ptr().add(x), out);
            x += 8;
        }
    }
    x
}

/// `(sum(x) + 2 sum(x + 1) + sum(x + 2) + 8) >> 4` of the vertical `[1 2 1]` sums at the columns
/// from `x`, and the samples of the middle row at `x + 1`.
#[inline(always)]
unsafe fn binomial(rows: [&[u8]; 3], x: usize) -> (int16x8_t, int16x8_t) {
    // SAFETY: `x + 8 <= width` and each row holds `width + 2` bytes (`x + at + 8 <= width + 2`).
    unsafe {
        let column = |at: usize| {
            let m = vld1_u8(rows[1].as_ptr().add(x + at));
            let ends = vaddl_u8(
                vld1_u8(rows[0].as_ptr().add(x + at)),
                vld1_u8(rows[2].as_ptr().add(x + at)),
            );
            (vaddw_u8(vaddw_u8(ends, m), m), m)
        };
        let (a, _) = column(0);
        let (b, c) = column(1);
        let (d, _) = column(2);
        let total = vaddq_u16(vaddq_u16(a, d), vaddq_u16(b, b));
        (vreinterpretq_s16_u16(vrshrq_n_u16::<4>(total)), widen(c))
    }
}

#[inline(always)]
unsafe fn binomial_16(rows: [&[u8]; 3], x: usize) -> (int16x8_t, int16x8_t, int16x8_t, int16x8_t) {
    // SAFETY: `x + 16 <= width` and each row holds `width + 2` bytes (`x + at + 16 <= width + 2`).
    unsafe {
        let u0 = vld1q_u8(rows[0].as_ptr().add(x));
        let u1 = vld1q_u8(rows[0].as_ptr().add(x + 1));
        let u2 = vld1q_u8(rows[0].as_ptr().add(x + 2));
        let m0 = vld1q_u8(rows[1].as_ptr().add(x));
        let m1 = vld1q_u8(rows[1].as_ptr().add(x + 1));
        let m2 = vld1q_u8(rows[1].as_ptr().add(x + 2));
        let d0 = vld1q_u8(rows[2].as_ptr().add(x));
        let d1 = vld1q_u8(rows[2].as_ptr().add(x + 1));
        let d2 = vld1q_u8(rows[2].as_ptr().add(x + 2));

        let col_lo = |u, m, d| {
            let ml = vget_low_u8(m);
            let ends = vaddl_u8(vget_low_u8(u), vget_low_u8(d));
            vaddw_u8(vaddw_u8(ends, ml), ml)
        };
        let col_hi = |u, m, d| {
            let mh = vget_high_u8(m);
            let ends = vaddl_u8(vget_high_u8(u), vget_high_u8(d));
            vaddw_u8(vaddw_u8(ends, mh), mh)
        };

        let a_lo = col_lo(u0, m0, d0);
        let b_lo = col_lo(u1, m1, d1);
        let c_lo = col_lo(u2, m2, d2);
        let tot_lo = vaddq_u16(vaddq_u16(a_lo, c_lo), vaddq_u16(b_lo, b_lo));

        let a_hi = col_hi(u0, m0, d0);
        let b_hi = col_hi(u1, m1, d1);
        let c_hi = col_hi(u2, m2, d2);
        let tot_hi = vaddq_u16(vaddq_u16(a_hi, c_hi), vaddq_u16(b_hi, b_hi));

        (
            vreinterpretq_s16_u16(vrshrq_n_u16::<4>(tot_lo)),
            widen(vget_low_u8(m1)),
            vreinterpretq_s16_u16(vrshrq_n_u16::<4>(tot_hi)),
            widen(vget_high_u8(m1)),
        )
    }
}

#[target_feature(enable = "neon")]
unsafe fn chroma(rows: [&[u8]; 3], dst: &mut [u8], t: i16, s: i16) -> usize {
    let width = dst.len();
    let mut x = 0;
    // SAFETY: as in `sigma`.
    unsafe {
        let limit = vdupq_n_s16(t);
        while x + 16 <= width {
            let (low_lo, c_lo, low_hi, c_hi) = binomial_16(rows, x);
            let d_lo = vsubq_s16(low_lo, c_lo);
            let ok_lo = vcleq_s16(vshlq_n_s16::<2>(vabsq_s16(d_lo)), limit);
            let step_lo = vandq_s16(vreinterpretq_s16_u16(ok_lo), scale_q8(d_lo, s));
            let d_hi = vsubq_s16(low_hi, c_hi);
            let ok_hi = vcleq_s16(vshlq_n_s16::<2>(vabsq_s16(d_hi)), limit);
            let step_hi = vandq_s16(vreinterpretq_s16_u16(ok_hi), scale_q8(d_hi, s));
            vst1q_u8(
                dst.as_mut_ptr().add(x),
                vcombine_u8(
                    vqmovun_s16(vaddq_s16(c_lo, step_lo)),
                    vqmovun_s16(vaddq_s16(c_hi, step_hi)),
                ),
            );
            x += 16;
        }
        while x + 8 <= width {
            let (low, c) = binomial(rows, x);
            let d = vsubq_s16(low, c);
            let ok = vcleq_s16(vshlq_n_s16::<2>(vabsq_s16(d)), limit);
            let step = vandq_s16(vreinterpretq_s16_u16(ok), scale_q8(d, s));
            vst1_u8(dst.as_mut_ptr().add(x), vqmovun_s16(vaddq_s16(c, step)));
            x += 8;
        }
    }
    x
}

#[target_feature(enable = "neon")]
unsafe fn sharpen(rows: [&[u8]; 3], dst: &mut [u8], amount: i16, thr: i16, limit: i16) -> usize {
    let width = dst.len();
    let mut x = 0;
    // SAFETY: as in `sigma`.
    unsafe {
        let (thr, hi, lo) = (vdupq_n_s16(thr), vdupq_n_s16(limit), vdupq_n_s16(-limit));
        let z = vdupq_n_s16(0);
        let apply = |blur: int16x8_t, c: int16x8_t| {
            let detail = vsubq_s16(c, blur);
            let cored = vmaxq_s16(vsubq_s16(vabsq_s16(detail), thr), z);
            let signed = vbslq_s16(vcltzq_s16(detail), vnegq_s16(cored), cored);
            let corr = vminq_s16(vmaxq_s16(scale_q8(signed, amount), lo), hi);
            vqmovun_s16(vaddq_s16(c, corr))
        };
        while x + 16 <= width {
            let (blur_lo, c_lo, blur_hi, c_hi) = binomial_16(rows, x);
            vst1q_u8(
                dst.as_mut_ptr().add(x),
                vcombine_u8(apply(blur_lo, c_lo), apply(blur_hi, c_hi)),
            );
            x += 16;
        }
        while x + 8 <= width {
            let (blur, c) = binomial(rows, x);
            vst1_u8(dst.as_mut_ptr().add(x), apply(blur, c));
            x += 8;
        }
    }
    x
}

pub(in crate::isp) fn rgb_to_planes_row(
    rgb: &[u8],
    y: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `rgb_to_planes` bounds-checks `x + 8 <= width`.
    done(unsafe { rgb_to_planes(rgb, y, cb, cr, width) })
}

pub(in crate::isp) fn rgb_planes_to_ycbcr_row(
    rgb: [&[u8]; 3],
    y: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `rgb_planes_to_ycbcr` bounds-checks `x + 8 <= width`.
    done(unsafe { rgb_planes_to_ycbcr(rgb, y, cb, cr, width) })
}

pub(in crate::isp) fn box_2x2_nv12_row(
    cb0: &[u8],
    cb1: &[u8],
    cr0: &[u8],
    cr1: &[u8],
    uv: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `box_2x2_nv12` bounds-checks `i + 8 <= pairs`.
    done(unsafe { box_2x2_nv12(cb0, cb1, cr0, cr1, uv, pairs) })
}

pub(in crate::isp) fn box_2x2_i420_row(
    row0: &[u8],
    row1: &[u8],
    dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `box_2x2_i420` bounds-checks `i + 8 <= pairs`.
    done(unsafe { box_2x2_i420(row0, row1, dst, pairs) })
}

pub(in crate::isp) fn bt601_to_bt709_y_row(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `bt601_to_bt709_y` bounds-checks `x + 8 <= width`.
    done(unsafe { bt601_to_bt709_y(planes, dst, width) })
}

#[allow(clippy::too_many_arguments)]
pub(in crate::isp) fn bt601_to_bt709_uv_row(
    cb0: &[u8],
    cb1: &[u8],
    cr0: &[u8],
    cr1: &[u8],
    u: &mut [u8],
    v: &mut [u8],
    pairs: usize,
    interleaved: bool,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `bt601_to_bt709_uv` bounds-checks `i + 8 <= pairs`.
    done(unsafe { bt601_to_bt709_uv([cb0, cb1], [cr0, cr1], [u, v], pairs, interleaved) })
}

pub(in crate::isp) fn planes_to_rgb_row(
    planes: [&[u8]; 3],
    rgb: [&mut [u8]; 3],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `planes_to_rgb` bounds-checks `x + 8 <= width`.
    done(unsafe { planes_to_rgb(planes, rgb, width) })
}

pub(in crate::isp) fn sigma_row(
    rows: [&[u8]; 3],
    dst: &mut [u8],
    table: &[u16; 256],
    s: i16,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `rows` hold `dst.len() + 2` bytes per dispatcher contract.
    done(unsafe { sigma(rows, dst, table, s) })
}

pub(in crate::isp) fn chroma_row(
    rows: [&[u8]; 3],
    dst: &mut [u8],
    t: i16,
    s: i16,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `rows` hold `dst.len() + 2` bytes per dispatcher contract.
    done(unsafe { chroma(rows, dst, t, s) })
}

pub(in crate::isp) fn sharpen_row(
    rows: [&[u8]; 3],
    dst: &mut [u8],
    amount: i16,
    thr: i16,
    limit: i16,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; `rows` hold `dst.len() + 2` bytes per dispatcher contract.
    done(unsafe { sharpen(rows, dst, amount, thr, limit) })
}
