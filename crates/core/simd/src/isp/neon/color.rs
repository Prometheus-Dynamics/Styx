//! NEON colour-domain kernels: matrix, narrowing, RGB interleave, YCbCr.

use core::arch::aarch64::*;

use crate::isp::YuvCoeffs;
use styx_format::CfaOrder;

/// # Safety
/// NEON must be available (always on AArch64); planes hold `width` samples.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn ccm(planes: [&mut [u16]; 3], m: &[i16; 9], width: usize) -> usize {
    let [r, g, b] = planes;
    let mut x = 0;
    // SAFETY: 16/8 lanes of each plane at `x` within `width`.
    unsafe {
        let (lo, hi) = (vdupq_n_s16(0), vdupq_n_s16(4095));
        let ld = |p: &[u16], i: usize| {
            vshlq_n_s16::<3>(vreinterpretq_s16_u16(vld1q_u16(p.as_ptr().add(i))))
        };
        while x + 16 <= width {
            let px0 = [ld(r, x), ld(g, x), ld(b, x)];
            let px1 = [ld(r, x + 8), ld(g, x + 8), ld(b, x + 8)];
            let r0 = ccm_out(px0, &m[0..3], lo, hi);
            let r1 = ccm_out(px1, &m[0..3], lo, hi);
            let g0 = ccm_out(px0, &m[3..6], lo, hi);
            let g1 = ccm_out(px1, &m[3..6], lo, hi);
            let b0 = ccm_out(px0, &m[6..9], lo, hi);
            let b1 = ccm_out(px1, &m[6..9], lo, hi);
            vst1q_u16(r.as_mut_ptr().add(x), r0);
            vst1q_u16(r.as_mut_ptr().add(x + 8), r1);
            vst1q_u16(g.as_mut_ptr().add(x), g0);
            vst1q_u16(g.as_mut_ptr().add(x + 8), g1);
            vst1q_u16(b.as_mut_ptr().add(x), b0);
            vst1q_u16(b.as_mut_ptr().add(x + 8), b1);
            x += 16;
        }
        while x + 8 <= width {
            let px = [ld(r, x), ld(g, x), ld(b, x)];
            let out = [
                ccm_out(px, &m[0..3], lo, hi),
                ccm_out(px, &m[3..6], lo, hi),
                ccm_out(px, &m[6..9], lo, hi),
            ];
            vst1q_u16(r.as_mut_ptr().add(x), out[0]);
            vst1q_u16(g.as_mut_ptr().add(x), out[1]);
            vst1q_u16(b.as_mut_ptr().add(x), out[2]);
            x += 8;
        }
    }
    x
}

/// One output channel: rounding doubling high-half products, saturating sums, clamped.
#[inline(always)]
unsafe fn ccm_out(px: [int16x8_t; 3], k: &[i16], lo: int16x8_t, hi: int16x8_t) -> uint16x8_t {
    // SAFETY: register-only NEON vector instructions; NEON enabled by caller.
    unsafe {
        let s = vqaddq_s16(
            vqaddq_s16(vqrdmulhq_n_s16(px[0], k[0]), vqrdmulhq_n_s16(px[1], k[1])),
            vqrdmulhq_n_s16(px[2], k[2]),
        );
        vreinterpretq_u16_s16(vminq_s16(vmaxq_s16(s, lo), hi))
    }
}

/// # Safety
/// As [`ccm`]; `src` holds `width` samples, `dst` `width` bytes.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn narrow(src: &[u16], dst: &mut [u8], width: usize) -> usize {
    let mut x = 0;
    // SAFETY: 16 samples read and 16 bytes written at `x`, `x + 16 <= width`.
    unsafe {
        while x + 16 <= width {
            let a = vqshrn_n_u16::<4>(vld1q_u16(src.as_ptr().add(x)));
            let b = vqshrn_n_u16::<4>(vld1q_u16(src.as_ptr().add(x + 8)));
            vst1q_u8(dst.as_mut_ptr().add(x), vcombine_u8(a, b));
            x += 16;
        }
    }
    x
}

/// # Safety
/// As [`ccm`]; planes hold `width` bytes, `dst` `3 * width`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn interleave_rgb(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes of each plane and 48 output bytes, `x + 16 <= width`.
    unsafe {
        while x + 16 <= width {
            let v = uint8x16x3_t(
                vld1q_u8(planes[0].as_ptr().add(x)),
                vld1q_u8(planes[1].as_ptr().add(x)),
                vld1q_u8(planes[2].as_ptr().add(x)),
            );
            vst3q_u8(dst.as_mut_ptr().add(3 * x), v);
            x += 16;
        }
    }
    x
}

/// # Safety
/// As [`ccm`]; planes and `dst` hold `width` bytes.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn rgb_to_y(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes of each plane read and written at `x`, `x + 16 <= width`.
    unsafe {
        let k = c.y.map(|k| vdup_n_u8(k as u8));
        let off = vdup_n_u8(c.y_offset as u8);
        let luma = |r: uint8x8_t, g: uint8x8_t, b: uint8x8_t| {
            let s = vmlal_u8(vmlal_u8(vmull_u8(r, k[0]), g, k[1]), b, k[2]);
            vqadd_u8(vrshrn_n_u16::<8>(s), off)
        };
        while x + 16 <= width {
            let px = planes.map(|p| vld1q_u8(p.as_ptr().add(x)));
            let lo = luma(vget_low_u8(px[0]), vget_low_u8(px[1]), vget_low_u8(px[2]));
            let hi = luma(
                vget_high_u8(px[0]),
                vget_high_u8(px[1]),
                vget_high_u8(px[2]),
            );
            vst1q_u8(dst.as_mut_ptr().add(x), vcombine_u8(lo, hi));
            x += 16;
        }
    }
    x
}

/// # Safety
/// As [`ccm`]; input rows hold `2 * width` bytes, `u` `2 * width` (interleaved) or `width`
/// bytes, `v` `width` bytes unless interleaved.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn rgb_to_uv(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    let mut i = 0;
    // SAFETY: 16 bytes of each input row at `2i`; 16 or 8 bytes written, `i + 8 <= width`.
    unsafe {
        let (ku, kv) = (ChromaTerms::new(&c.u), ChromaTerms::new(&c.v));
        while i + 8 <= width {
            let mean: [int16x8_t; 3] = core::array::from_fn(|ch| {
                let s = vpaddlq_u8(vld1q_u8(top[ch].as_ptr().add(2 * i)));
                let s = vpadalq_u8(s, vld1q_u8(bottom[ch].as_ptr().add(2 * i)));
                vreinterpretq_s16_u16(vrshrq_n_u16::<2>(s))
            });
            let (cu, cv) = (ku.apply(mean), kv.apply(mean));
            if interleaved {
                vst2_u8(u.as_mut_ptr().add(2 * i), uint8x8x2_t(cu, cv));
            } else {
                vst1_u8(u.as_mut_ptr().add(i), cu);
                vst1_u8(v.as_mut_ptr().add(i), cv);
            }
            i += 8;
        }
    }
    i
}

/// Fused 4:2:0 output for two planar 8-bit RGB rows (`rgb_to_y` for both rows + `rgb_to_uv`).
///
/// # Safety
/// NEON must be available (always on AArch64); input rows and `y0`/`y1` hold `width` bytes, and
/// `u`/`v` hold `width` (if `interleaved`) or `width / 2` bytes.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(in crate::isp) unsafe fn rgb8_pair_to_yuv420(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    let mut x = 0;
    // SAFETY: `x + 16 <= width` keeps 16-byte reads in `top`/`bottom`, 16-byte writes in `y0`/`y1`,
    // and 16 (interleaved) or 8 byte writes in `u`/`v`.
    unsafe {
        let kyq = c.y.map(|k| vdupq_n_u8(k as u8));
        let ky = kyq.map(|v| vget_low_u8(v));
        let y_off = vdup_n_u8(c.y_offset as u8);
        let (ku, kv) = (ChromaTerms::new(&c.u), ChromaTerms::new(&c.v));
        let luma = |px: [uint8x16_t; 3]| {
            let lo_s = vmlal_u8(
                vmlal_u8(
                    vmull_u8(vget_low_u8(px[0]), ky[0]),
                    vget_low_u8(px[1]),
                    ky[1],
                ),
                vget_low_u8(px[2]),
                ky[2],
            );
            let hi_s = vmlal_high_u8(
                vmlal_high_u8(vmull_high_u8(px[0], kyq[0]), px[1], kyq[1]),
                px[2],
                kyq[2],
            );
            let lo = vqadd_u8(vrshrn_n_u16::<8>(lo_s), y_off);
            let hi = vqadd_u8(vrshrn_n_u16::<8>(hi_s), y_off);
            vcombine_u8(lo, hi)
        };
        while x + 16 <= width {
            let t = [
                vld1q_u8(top[0].as_ptr().add(x)),
                vld1q_u8(top[1].as_ptr().add(x)),
                vld1q_u8(top[2].as_ptr().add(x)),
            ];
            let b = [
                vld1q_u8(bottom[0].as_ptr().add(x)),
                vld1q_u8(bottom[1].as_ptr().add(x)),
                vld1q_u8(bottom[2].as_ptr().add(x)),
            ];
            vst1q_u8(y0.as_mut_ptr().add(x), luma(t));
            vst1q_u8(y1.as_mut_ptr().add(x), luma(b));
            let mean = [
                vreinterpretq_s16_u16(vrshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(t[0]), b[0]))),
                vreinterpretq_s16_u16(vrshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(t[1]), b[1]))),
                vreinterpretq_s16_u16(vrshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(t[2]), b[2]))),
            ];
            let (cu, cv) = (ku.apply(mean), kv.apply(mean));
            if interleaved {
                vst2_u8(u.as_mut_ptr().add(x), uint8x8x2_t(cu, cv));
            } else {
                vst1_u8(u.as_mut_ptr().add(x / 2), cu);
                vst1_u8(v.as_mut_ptr().add(x / 2), cv);
            }
            x += 16;
        }
    }
    x
}

/// A row of Q7 chroma coefficients: `128 + ((k0 m0 + k1 m1 + k2 m2 + 64) >> 7)` of 2x2 means,
/// saturated to 0..255 (as [`super::super::scalar::chroma`]). (Splitting the row by sign into
/// 8-bit widening multiplies measured slower on the Cortex-A76 than these 16-bit ones.)
#[derive(Clone, Copy)]
pub(in crate::isp) struct ChromaTerms([i16; 3]);

impl ChromaTerms {
    pub(in crate::isp) fn new(k: &[i16; 3]) -> Self {
        Self(*k)
    }

    /// Eight chroma samples of the 2x2 means `m`.
    #[inline(always)]
    pub(in crate::isp) unsafe fn apply(&self, m: [int16x8_t; 3]) -> uint8x8_t {
        // SAFETY: register-only NEON vector instructions; NEON enabled by caller.
        unsafe {
            let k = &self.0;
            let s = vmlaq_n_s16(vmlaq_n_s16(vmulq_n_s16(m[0], k[0]), m[1], k[1]), m[2], k[2]);
            vqmovun_s16(vaddq_s16(vrshrq_n_s16::<7>(s), vdupq_n_s16(128)))
        }
    }
}

/// # Safety
/// As [`ccm`]; `src` holds `width` samples, `dst` `width` bytes.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn lut(
    src: &[u16],
    dst: &mut [u8],
    lut: &[u8; 4096],
    width: usize,
) -> usize {
    let mut x = 0;
    // Direct GPR reads avoid the NEON -> GPR `umov` cross-domain stall before table indexing.
    // SAFETY: 8 samples read and 8 bytes written at `x`, `x + 8 <= width`.
    unsafe {
        let sp = src.as_ptr();
        let dp = dst.as_mut_ptr();
        let at = |i: usize| -> u64 {
            let v = (*sp.add(i)).min(4095) as usize;
            u64::from(*lut.get_unchecked(v))
        };
        while x + 8 <= width {
            let w = at(x)
                | (at(x + 1) << 8)
                | (at(x + 2) << 16)
                | (at(x + 3) << 24)
                | (at(x + 4) << 32)
                | (at(x + 5) << 40)
                | (at(x + 6) << 48)
                | (at(x + 7) << 56);
            core::ptr::write_unaligned(dp.add(x).cast::<u64>(), w.to_le());
            x += 8;
        }
    }
    x
}

/// [`crate::isp::poly::PolyTone`]: the octave from the leading zeros, the position by a
/// per-lane shift, the coefficients with `tbl`; 16 pixels at a time.
///
/// # Safety
/// As [`ccm`]; `src` holds `width` samples, `dst` `width` bytes.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn poly(
    src: &[u16],
    dst: &mut [u8],
    c: &[[[i16; 8]; 2]; 3],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 16 samples read and 16 bytes written at `x`, `x + 16 <= width`; the tables are
    // two times 16 bytes each.
    unsafe {
        let [c0, c1, c2] = c.map(|t| vld1q_u8_x2(t.as_ptr().cast()));
        let (max, offset) = (vdupq_n_u16(4095), vdupq_n_u16(32));
        let (four, one_u, twenty) = (vdupq_n_u16(4), vdupq_n_u16(1), vdupq_n_u16(20));
        let one = vreinterpretq_u16_s16(vdupq_n_s16(1 << 14));
        let poly8 = |v: uint16x8_t| -> uint8x8_t {
            let v = vaddq_u16(vminq_u16(v, max), offset);
            // 15 - floor(log2 v), at least 4: the top octave takes 4096 and up.
            let lz = vmaxq_u16(vclzq_u16(v), four);
            let up = vreinterpretq_s16_u16(vsubq_u16(lz, one_u));
            let t = vsubq_u16(vshlq_u16(v, up), one);
            // Index bytes (16 half + 2 octave, + 1), octave 10 - lz, half min(t >> 13, 1).
            let half = vshlq_n_u16::<4>(vminq_u16(vshrq_n_u16::<13>(t), one_u));
            let s2 = vaddq_u16(vsubq_u16(twenty, vshlq_n_u16::<1>(lz)), half);
            let at = vreinterpretq_u8_u16(vsliq_n_u16::<8>(s2, vaddq_u16(s2, one_u)));
            let ts = vreinterpretq_s16_u16(t);
            let k = |tbl| vreinterpretq_s16_u8(vqtbl2q_u8(tbl, at));
            let inner = vqaddq_s16(k(c1), vqrdmulhq_s16(k(c2), ts));
            let y = vqaddq_s16(k(c0), vqrdmulhq_s16(inner, ts));
            // mulhrs(y, 1024) is (y + 16) >> 5: a rounding narrowing shift.
            vqrshrun_n_s16::<5>(y)
        };
        while x + 16 <= width {
            let v0 = vld1q_u16(src.as_ptr().add(x));
            let v1 = vld1q_u16(src.as_ptr().add(x + 8));
            vst1q_u8(dst.as_mut_ptr().add(x), vcombine_u8(poly8(v0), poly8(v1)));
            x += 16;
        }
    }
    x
}

#[inline]
#[target_feature(enable = "neon")]
unsafe fn quad_rgb_narrow16<const CFA: u8>(
    top: *const u16,
    bottom: *const u16,
) -> [uint8x16_t; 3] {
    // SAFETY: caller guarantees 32 `u16` samples are readable at `top` and `bottom`.
    unsafe {
        let quad8 = |off: usize| -> (uint8x8_t, uint8x8_t, uint8x8_t) {
            let t = vld2q_u16(top.add(off));
            let b = vld2q_u16(bottom.add(off));
            let (te, to, be, bo) = (t.0, t.1, b.0, b.1);
            let (rv, gv, bv) = match CFA {
                0 => (te, vrhaddq_u16(to, be), bo),
                1 => (bo, vrhaddq_u16(to, be), te),
                2 => (to, vrhaddq_u16(te, bo), be),
                _ => (be, vrhaddq_u16(te, bo), to),
            };
            (
                vqshrn_n_u16::<4>(rv),
                vqshrn_n_u16::<4>(gv),
                vqshrn_n_u16::<4>(bv),
            )
        };
        let (r_lo, g_lo, b_lo) = quad8(0);
        let (r_hi, g_hi, b_hi) = quad8(16);
        [
            vcombine_u8(r_lo, r_hi),
            vcombine_u8(g_lo, g_hi),
            vcombine_u8(b_lo, b_hi),
        ]
    }
}

#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn quad_rgb_narrow_yuv_impl<const CFA: u8, const INTERLEAVED: bool>(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> usize {
    let mut x = 0;
    // SAFETY: `x + 16 <= width` keeps 32 `u16` reads in `top0/bot0/top1/bot1`, 16 byte writes in
    // `y0/y1`, and 16 (interleaved) or 8 byte writes in `u/v`.
    unsafe {
        let kyq = c.y.map(|k| vdupq_n_u8(k as u8));
        let ky = kyq.map(|v| vget_low_u8(v));
        let y_off = vdup_n_u8(c.y_offset as u8);
        let (ku, kv) = (ChromaTerms::new(&c.u), ChromaTerms::new(&c.v));
        let luma = |px: [uint8x16_t; 3]| {
            let lo_s = vmlal_u8(
                vmlal_u8(
                    vmull_u8(vget_low_u8(px[0]), ky[0]),
                    vget_low_u8(px[1]),
                    ky[1],
                ),
                vget_low_u8(px[2]),
                ky[2],
            );
            let hi_s = vmlal_high_u8(
                vmlal_high_u8(vmull_high_u8(px[0], kyq[0]), px[1], kyq[1]),
                px[2],
                kyq[2],
            );
            let lo = vqadd_u8(vrshrn_n_u16::<8>(lo_s), y_off);
            let hi = vqadd_u8(vrshrn_n_u16::<8>(hi_s), y_off);
            vcombine_u8(lo, hi)
        };
        while x + 16 <= width {
            let rgb0 = quad_rgb_narrow16::<CFA>(top0.as_ptr().add(2 * x), bot0.as_ptr().add(2 * x));
            let rgb1 = quad_rgb_narrow16::<CFA>(top1.as_ptr().add(2 * x), bot1.as_ptr().add(2 * x));
            vst1q_u8(y0.as_mut_ptr().add(x), luma(rgb0));
            vst1q_u8(y1.as_mut_ptr().add(x), luma(rgb1));
            let mean: [int16x8_t; 3] = core::array::from_fn(|ch| {
                let s = vpaddlq_u8(rgb0[ch]);
                let s = vpadalq_u8(s, rgb1[ch]);
                vreinterpretq_s16_u16(vrshrq_n_u16::<2>(s))
            });
            let (cu, cv) = (ku.apply(mean), kv.apply(mean));
            if INTERLEAVED {
                vst2_u8(u.as_mut_ptr().add(x), uint8x8x2_t(cu, cv));
            } else {
                vst1_u8(u.as_mut_ptr().add(x / 2), cu);
                vst1_u8(v.as_mut_ptr().add(x / 2), cv);
            }
            x += 16;
        }
    }
    x
}

/// Fused half-scale 4:2:0 output for two quad rows (`quad_rgb` + `narrow` + `rgb_to_y` + `rgb_to_uv`).
///
/// # Safety
/// NEON must be available (always on AArch64); `top0`, `bot0`, `top1`, `bot1` hold `2 * width`
/// 12-bit samples, `y0` and `y1` hold `width` bytes, and `u`/`v` hold `width` (if `interleaved`)
/// or `width / 2` bytes.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(in crate::isp) unsafe fn quad_rgb_narrow_yuv(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    // SAFETY: caller guarantees NEON and slice lengths.
    unsafe {
        match (pattern, interleaved) {
            (CfaOrder::Rggb, true) => {
                quad_rgb_narrow_yuv_impl::<0, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Rggb, false) => {
                quad_rgb_narrow_yuv_impl::<0, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Bggr, true) => {
                quad_rgb_narrow_yuv_impl::<1, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Bggr, false) => {
                quad_rgb_narrow_yuv_impl::<1, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Grbg, true) => {
                quad_rgb_narrow_yuv_impl::<2, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Grbg, false) => {
                quad_rgb_narrow_yuv_impl::<2, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Gbrg, true) => {
                quad_rgb_narrow_yuv_impl::<3, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Gbrg, false) => {
                quad_rgb_narrow_yuv_impl::<3, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
        }
    }
}
