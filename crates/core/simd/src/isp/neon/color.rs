//! NEON colour-domain kernels: matrix, narrowing, RGB interleave, YCbCr.

use core::arch::aarch64::*;

use crate::isp::{RowKind, YuvCoeffs};
use styx_format::CfaOrder;

/// # Safety
/// NEON must be available (always on AArch64); planes hold `width` samples.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn ccm(planes: [&mut [u16]; 3], m: &[i16; 9], width: usize) -> usize {
    let [r, g, b] = planes;
    let mut x = 0;
    // SAFETY: 8 lanes of each plane at `x`, `x + 8 <= width`.
    unsafe {
        let (lo, hi) = (vdupq_n_s16(0), vdupq_n_s16(4095));
        while x + 8 <= width {
            let ld =
                |p: &[u16]| vshlq_n_s16::<3>(vreinterpretq_s16_u16(vld1q_u16(p.as_ptr().add(x))));
            let px = [ld(r), ld(g), ld(b)];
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
        let ky = c.y.map(|k| vdup_n_u8(k as u8));
        let y_off = vdup_n_u8(c.y_offset as u8);
        let (ku, kv) = (ChromaTerms::new(&c.u), ChromaTerms::new(&c.v));
        let luma = |px: [uint8x16_t; 3]| {
            let half = |r: uint8x8_t, g: uint8x8_t, b: uint8x8_t| {
                let s = vmlal_u8(vmlal_u8(vmull_u8(r, ky[0]), g, ky[1]), b, ky[2]);
                vqadd_u8(vrshrn_n_u16::<8>(s), y_off)
            };
            let lo = half(vget_low_u8(px[0]), vget_low_u8(px[1]), vget_low_u8(px[2]));
            let hi = half(
                vget_high_u8(px[0]),
                vget_high_u8(px[1]),
                vget_high_u8(px[2]),
            );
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

/// Eight table bytes for the clamped samples of `v` (four per 64-bit half), as one word.
#[inline(always)]
pub(in crate::isp) unsafe fn lut8(lut: &[u8; 4096], v: uint16x8_t) -> u64 {
    // SAFETY: `v` is clamped to `<= 4095`, so every index into `lut` (`&[u8; 4096]`) is in bounds.
    unsafe {
        let v = vminq_u16(v, vdupq_n_u16(4095));
        let (a, b) = (
            vgetq_lane_u64::<0>(vreinterpretq_u64_u16(v)),
            vgetq_lane_u64::<1>(vreinterpretq_u64_u16(v)),
        );
        let at = |w: u64, k: u32| u64::from(lut[(w >> (16 * k)) as usize & 0xFFF]) << (8 * k);
        let lo = at(a, 0) | at(a, 1) | at(a, 2) | at(a, 3);
        let hi = at(b, 0) | at(b, 1) | at(b, 2) | at(b, 3);
        lo | hi << 32
    }
}

/// Four LUT bytes from a packed little-endian `u64` of 4 `u16` samples, clamped to `<= 4095`.
#[inline(always)]
fn lut4_u64_clamped(lut: &[u8; 4096], w: u64) -> u64 {
    let idx = |k: u32| ((w >> (16 * k)) as usize & 0xFFFF).min(4095);
    u64::from(lut[idx(0)])
        | (u64::from(lut[idx(1)]) << 8)
        | (u64::from(lut[idx(2)]) << 16)
        | (u64::from(lut[idx(3)]) << 24)
}

/// Four LUT bytes from a packed little-endian `u64` of 4 `u16` samples guaranteed `<= 4095`.
#[inline(always)]
fn lut4_u64_noclamp(lut: &[u8; 4096], w: u64) -> u64 {
    let idx = |k: u32| (w >> (16 * k)) as usize & 0xFFF;
    u64::from(lut[idx(0)])
        | (u64::from(lut[idx(1)]) << 8)
        | (u64::from(lut[idx(2)]) << 16)
        | (u64::from(lut[idx(3)]) << 24)
}

/// Clamp-free 4096-entry LUT lookup when the caller guarantees every input sample is `<= 4095`.
///
/// # Safety
/// As [`lut`]; every sample in `src[..width]` must satisfy `<= 4095` (otherwise output is masked
/// to `& 0xFFF`).
#[allow(dead_code)]
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn lut_noclamp(
    src: &[u16],
    dst: &mut [u8],
    lut: &[u8; 4096],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 8 samples read and 8 bytes written at `x`, bounds checked by loop condition.
    unsafe {
        let sp = src.as_ptr();
        let dp = dst.as_mut_ptr();
        while x + 8 <= width {
            let a = u64::from_le(sp.add(x).cast::<u64>().read_unaligned());
            let b = u64::from_le(sp.add(x + 4).cast::<u64>().read_unaligned());
            let w = lut4_u64_noclamp(lut, a) | (lut4_u64_noclamp(lut, b) << 32);
            dp.add(x).cast::<u64>().write_unaligned(w.to_le());
            x += 8;
        }
    }
    x
}

/// # Safety
/// As [`ccm`]; `src` holds `width` samples, `dst` `width` bytes.
///
/// Uses direct GPR `u64` loads (`ldp` on AArch64) instead of `vld1q_u16 + vminq_u16 +
/// vgetq_lane_u64` to eliminate NEON→GPR domain-crossing stalls.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn lut(
    src: &[u16],
    dst: &mut [u8],
    lut: &[u8; 4096],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 16 (or 8) samples read and bytes written at `x`, bounds checked by loop condition.
    unsafe {
        let sp = src.as_ptr();
        let dp = dst.as_mut_ptr();
        while x + 8 <= width {
            let a = u64::from_le(sp.add(x).cast::<u64>().read_unaligned());
            let b = u64::from_le(sp.add(x + 4).cast::<u64>().read_unaligned());
            let w = lut4_u64_clamped(lut, a) | (lut4_u64_clamped(lut, b) << 32);
            dp.add(x).cast::<u64>().write_unaligned(w.to_le());
            x += 8;
        }
    }
    x
}

/// Fused full-scale bilinear demosaic + 4096-entry tone LUT + 4:2:0 YUV output for a pair of
/// rows (`r0..r3` are the four consecutive padded mosaic rows covering row 0 `[r0,r1,r2]` and
/// row 1 `[r1,r2,r3]`, each holding `width + 2` samples).
///
/// Eliminates intermediate `rgb16` and `rgb8` row buffers and separate tone/YUV passes.
///
/// # Safety
/// NEON must be available (AArch64 baseline); each of `rows` holds `width + 2` samples, `y0`/`y1`
/// hold `width` bytes, and `u`/`v` hold `width` (if `interleaved`) or `width / 2` bytes.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(in crate::isp) unsafe fn bilinear_lut_yuv420(
    rows: [&[u16]; 4],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    kind0: RowKind,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    if width < 16 {
        return 0;
    }
    let kind1 = RowKind {
        green_even: !kind0.green_even,
        x_is_red: !kind0.x_is_red,
    };
    let [r0, r1, r2, r3] = rows;
    let mut x = 0usize;
    // SAFETY: `width >= 16`, every row holds `width + 2` samples, and each loop step writes
    // 16 bytes to `y0`/`y1` and 16 (interleaved) or 8 bytes to `u`/`v`.
    unsafe {
        let mask0 = if kind0.green_even {
            vreinterpretq_u16_u32(vdupq_n_u32(0x0000_FFFF))
        } else {
            vreinterpretq_u16_u32(vdupq_n_u32(0xFFFF_0000))
        };
        let mask1 = vmvnq_u16(mask0);
        let ky = c.y.map(|k| vdup_n_u8(k as u8));
        let y_off = vdup_n_u8(c.y_offset as u8);
        let (ku, kv) = (ChromaTerms::new(&c.u), ChromaTerms::new(&c.v));
        let luma = |px: [uint8x16_t; 3]| {
            let half = |r: uint8x8_t, g: uint8x8_t, b: uint8x8_t| {
                let s = vmlal_u8(vmlal_u8(vmull_u8(r, ky[0]), g, ky[1]), b, ky[2]);
                vqadd_u8(vrshrn_n_u16::<8>(s), y_off)
            };
            let lo = half(vget_low_u8(px[0]), vget_low_u8(px[1]), vget_low_u8(px[2]));
            let hi = half(
                vget_high_u8(px[0]),
                vget_high_u8(px[1]),
                vget_high_u8(px[2]),
            );
            vcombine_u8(lo, hi)
        };
        let pack = |lo: u64, hi: u64| {
            vreinterpretq_u8_u64(vcombine_u64(vcreate_u64(lo), vcreate_u64(hi)))
        };

        let mut w0 = vld1q_u16(r0.as_ptr());
        let mut w1 = vld1q_u16(r1.as_ptr());
        let mut w2 = vld1q_u16(r2.as_ptr());
        let mut w3 = vld1q_u16(r3.as_ptr());

        while x + 16 <= width {
            // First 8 pixels (`x..x+8`).
            let n0a = vld1q_u16(r0.as_ptr().add(x + 8));
            let n1a = vld1q_u16(r1.as_ptr().add(x + 8));
            let n2a = vld1q_u16(r2.as_ptr().add(x + 8));
            let n3a = vld1q_u16(r3.as_ptr().add(x + 8));

            let (ra0, ga0, ba0) =
                super::bayer::bilinear8_row_win([w0, w1, w2], [n0a, n1a, n2a], mask0, kind0.x_is_red);
            let (ra1, ga1, ba1) =
                super::bayer::bilinear8_row_win([w1, w2, w3], [n1a, n2a, n3a], mask1, kind1.x_is_red);
            let (r0_lo, g0_lo, b0_lo) = (lut8(lut, ra0), lut8(lut, ga0), lut8(lut, ba0));
            let (r1_lo, g1_lo, b1_lo) = (lut8(lut, ra1), lut8(lut, ga1), lut8(lut, ba1));

            // Second 8 pixels (`x+8..x+16`).
            let (n0b, n1b, n2b, n3b) = if x + 24 <= width {
                (
                    vld1q_u16(r0.as_ptr().add(x + 16)),
                    vld1q_u16(r1.as_ptr().add(x + 16)),
                    vld1q_u16(r2.as_ptr().add(x + 16)),
                    vld1q_u16(r3.as_ptr().add(x + 16)),
                )
            } else {
                let tail = |row: &[u16]| -> uint16x8_t {
                    let p32 = row.as_ptr().add(x + 16).cast::<u32>().read_unaligned();
                    vreinterpretq_u16_u32(vdupq_n_u32(p32))
                };
                (tail(r0), tail(r1), tail(r2), tail(r3))
            };
            let (rb0, gb0, bb0) =
                super::bayer::bilinear8_row_win([n0a, n1a, n2a], [n0b, n1b, n2b], mask0, kind0.x_is_red);
            let (rb1, gb1, bb1) =
                super::bayer::bilinear8_row_win([n1a, n2a, n3a], [n1b, n2b, n3b], mask1, kind1.x_is_red);
            let (r0_hi, g0_hi, b0_hi) = (lut8(lut, rb0), lut8(lut, gb0), lut8(lut, bb0));
            let (r1_hi, g1_hi, b1_hi) = (lut8(lut, rb1), lut8(lut, gb1), lut8(lut, bb1));

            let rgb0 = [pack(r0_lo, r0_hi), pack(g0_lo, g0_hi), pack(b0_lo, b0_hi)];
            let rgb1 = [pack(r1_lo, r1_hi), pack(g1_lo, g1_hi), pack(b1_lo, b1_hi)];
            vst1q_u8(y0.as_mut_ptr().add(x), luma(rgb0));
            vst1q_u8(y1.as_mut_ptr().add(x), luma(rgb1));
            let mean: [int16x8_t; 3] = core::array::from_fn(|ch| {
                let s = vpaddlq_u8(rgb0[ch]);
                let s = vpadalq_u8(s, rgb1[ch]);
                vreinterpretq_s16_u16(vrshrq_n_u16::<2>(s))
            });
            let (cu, cv) = (ku.apply(mean), kv.apply(mean));
            if interleaved {
                vst2_u8(u.as_mut_ptr().add(x), uint8x8x2_t(cu, cv));
            } else {
                vst1_u8(u.as_mut_ptr().add(x / 2), cu);
                vst1_u8(v.as_mut_ptr().add(x / 2), cv);
            }
            w0 = n0b;
            w1 = n1b;
            w2 = n2b;
            w3 = n3b;
            x += 16;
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
        let one = vdupq_n_s16(1 << 14);
        while x + 16 <= width {
            let mut out = [vdup_n_u8(0); 2];
            for (j, out) in out.iter_mut().enumerate() {
                let v = vld1q_u16(src.as_ptr().add(x + 8 * j));
                let v = vaddq_u16(vminq_u16(v, max), offset);
                // 15 - floor(log2 v), at least 4: the top octave takes 4096 and up.
                let lz = vmaxq_u16(vclzq_u16(v), vdupq_n_u16(4));
                let up = vreinterpretq_s16_u16(vsubq_u16(lz, vdupq_n_u16(1)));
                let t = vsubq_u16(vshlq_u16(v, up), vreinterpretq_u16_s16(one));
                // Index bytes (16 half + 2 octave, + 1), octave 10 - lz, half min(t >> 13, 1).
                let half = vshlq_n_u16::<4>(vminq_u16(vshrq_n_u16::<13>(t), vdupq_n_u16(1)));
                let s2 = vaddq_u16(vsubq_u16(vdupq_n_u16(20), vshlq_n_u16::<1>(lz)), half);
                let at = vsliq_n_u16::<8>(s2, vaddq_u16(s2, vdupq_n_u16(1)));
                let at = vreinterpretq_u8_u16(at);
                let t = vreinterpretq_s16_u16(t);
                let k = |t| vreinterpretq_s16_u8(vqtbl2q_u8(t, at));
                let inner = vqaddq_s16(k(c1), vqrdmulhq_s16(k(c2), t));
                let y = vqaddq_s16(k(c0), vqrdmulhq_s16(inner, t));
                // mulhrs(y, 1024) is (y + 16) >> 5: a rounding narrowing shift.
                *out = vqrshrun_n_s16::<5>(y);
            }
            vst1q_u8(dst.as_mut_ptr().add(x), vcombine_u8(out[0], out[1]));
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
        let ky = c.y.map(|k| vdup_n_u8(k as u8));
        let y_off = vdup_n_u8(c.y_offset as u8);
        let (ku, kv) = (ChromaTerms::new(&c.u), ChromaTerms::new(&c.v));
        let luma = |px: [uint8x16_t; 3]| {
            let half = |r: uint8x8_t, g: uint8x8_t, b: uint8x8_t| {
                let s = vmlal_u8(vmlal_u8(vmull_u8(r, ky[0]), g, ky[1]), b, ky[2]);
                vqadd_u8(vrshrn_n_u16::<8>(s), y_off)
            };
            let lo = half(vget_low_u8(px[0]), vget_low_u8(px[1]), vget_low_u8(px[2]));
            let hi = half(
                vget_high_u8(px[0]),
                vget_high_u8(px[1]),
                vget_high_u8(px[2]),
            );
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

#[inline]
#[target_feature(enable = "neon")]
unsafe fn quad_rgb_lut16<const CFA: u8>(
    top: *const u16,
    bottom: *const u16,
    lut: &[u8; 4096],
) -> [uint8x16_t; 3] {
    // SAFETY: caller guarantees 32 `u16` samples are readable at `top` and `bottom`.
    unsafe {
        let quad8 = |off: usize| -> (u64, u64, u64) {
            let t = vld2q_u16(top.add(off));
            let b = vld2q_u16(bottom.add(off));
            let (te, to, be, bo) = (t.0, t.1, b.0, b.1);
            let (rv, gv, bv) = match CFA {
                0 => (te, vrhaddq_u16(to, be), bo),
                1 => (bo, vrhaddq_u16(to, be), te),
                2 => (to, vrhaddq_u16(te, bo), be),
                _ => (be, vrhaddq_u16(te, bo), to),
            };
            (lut8(lut, rv), lut8(lut, gv), lut8(lut, bv))
        };
        let (r0, g0, b0) = quad8(0);
        let (r1, g1, b1) = quad8(16);
        let pack = |lo: u64, hi: u64| {
            vreinterpretq_u8_u64(vcombine_u64(vcreate_u64(lo), vcreate_u64(hi)))
        };
        [pack(r0, r1), pack(g0, g1), pack(b0, b1)]
    }
}

#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn quad_rgb_lut_yuv_impl<const CFA: u8, const INTERLEAVED: bool>(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
) -> usize {
    let mut x = 0;
    // SAFETY: `x + 16 <= width` keeps 32 `u16` reads in `top0/bot0/top1/bot1`, 16 byte writes in
    // `y0/y1`, and 16 (interleaved) or 8 byte writes in `u/v`.
    unsafe {
        let ky = c.y.map(|k| vdup_n_u8(k as u8));
        let y_off = vdup_n_u8(c.y_offset as u8);
        let (ku, kv) = (ChromaTerms::new(&c.u), ChromaTerms::new(&c.v));
        let luma = |px: [uint8x16_t; 3]| {
            let half = |r: uint8x8_t, g: uint8x8_t, b: uint8x8_t| {
                let s = vmlal_u8(vmlal_u8(vmull_u8(r, ky[0]), g, ky[1]), b, ky[2]);
                vqadd_u8(vrshrn_n_u16::<8>(s), y_off)
            };
            let lo = half(vget_low_u8(px[0]), vget_low_u8(px[1]), vget_low_u8(px[2]));
            let hi = half(
                vget_high_u8(px[0]),
                vget_high_u8(px[1]),
                vget_high_u8(px[2]),
            );
            vcombine_u8(lo, hi)
        };
        while x + 16 <= width {
            let rgb0 =
                quad_rgb_lut16::<CFA>(top0.as_ptr().add(2 * x), bot0.as_ptr().add(2 * x), lut);
            let rgb1 =
                quad_rgb_lut16::<CFA>(top1.as_ptr().add(2 * x), bot1.as_ptr().add(2 * x), lut);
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

/// Fused half-scale 4:2:0 output for two quad rows with a 4096-entry tone LUT (no CCM).
///
/// # Safety
/// NEON must be available (always on AArch64); `top0`, `bot0`, `top1`, `bot1` hold `2 * width`
/// 12-bit samples, `y0` and `y1` hold `width` bytes, and `u`/`v` hold `width` (if `interleaved`)
/// or `width / 2` bytes.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(in crate::isp) unsafe fn quad_rgb_lut_yuv(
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
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    // SAFETY: caller guarantees NEON and slice lengths.
    unsafe {
        match (pattern, interleaved) {
            (CfaOrder::Rggb, true) => quad_rgb_lut_yuv_impl::<0, true>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
            (CfaOrder::Rggb, false) => quad_rgb_lut_yuv_impl::<0, false>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
            (CfaOrder::Bggr, true) => quad_rgb_lut_yuv_impl::<1, true>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
            (CfaOrder::Bggr, false) => quad_rgb_lut_yuv_impl::<1, false>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
            (CfaOrder::Grbg, true) => quad_rgb_lut_yuv_impl::<2, true>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
            (CfaOrder::Grbg, false) => quad_rgb_lut_yuv_impl::<2, false>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
            (CfaOrder::Gbrg, true) => quad_rgb_lut_yuv_impl::<3, true>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
            (CfaOrder::Gbrg, false) => quad_rgb_lut_yuv_impl::<3, false>(
                top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c,
            ),
        }
    }
}
