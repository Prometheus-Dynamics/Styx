//! Fast `#![no_std]`, zero-allocation, zero-`unsafe` 32-bit SWAR Bayer unpack, half-resolution
//! 2×2 quad, and full-resolution sliding 2×2 luma / RGB565 kernels.
//!
//! Designed for ISP-less microcontrollers (32-bit RV32 / Xtensa boards with MIPI-CSI RAW10/RAW8
//! cameras) feeding `R8` detectors and `RGB565` (`FourCc::RGBP` LE / `FourCc::RGBR` BE) displays
//! directly from raw Bayer rows with zero intermediate framebuffers.

use core::ops::Range;

use styx_format::CfaOrder;

use super::ae_awb::{GammaCurve, GammaLut};
use crate::mcu::{
    Btc4x4, ColorGate, RgbI8NormMode, bresenham_init_u32, bresenham_step_u32, quant_affine_q8_byte,
};

/// Effective CFA order of a 2×2 window shifted vertically by 1 row (`y` odd).
#[inline(always)]
pub(crate) const fn cfa_flip_v(pattern: CfaOrder) -> CfaOrder {
    match pattern {
        CfaOrder::Rggb => CfaOrder::Gbrg,
        CfaOrder::Gbrg => CfaOrder::Rggb,
        CfaOrder::Grbg => CfaOrder::Bggr,
        CfaOrder::Bggr => CfaOrder::Grbg,
    }
}

/// Effective CFA order of a 2×2 window shifted horizontally by 1 column (`x` odd).
#[inline(always)]
pub(crate) const fn cfa_flip_h(pattern: CfaOrder) -> CfaOrder {
    match pattern {
        CfaOrder::Rggb => CfaOrder::Grbg,
        CfaOrder::Grbg => CfaOrder::Rggb,
        CfaOrder::Gbrg => CfaOrder::Bggr,
        CfaOrder::Bggr => CfaOrder::Gbrg,
    }
}

/// Applies a Q8 fixed-point gain (`256 == 1.0×`) to an 8-bit sample with rounding and saturation.
#[inline(always)]
pub(crate) const fn gain_q8_u8(sample: u8, gain_q8: u16) -> u8 {
    let scaled = (sample as u32 * gain_q8 as u32 + 128) >> 8;
    if scaled > 255 { 255 } else { scaled as u8 }
}

/// Byte-swaps both 16-bit halves of a 32-bit word (`[a0, a1, b0, b1]` ↔ `[a1, a0, b1, b0]`).
#[inline(always)]
const fn swap_u16_pair(w: u32) -> u32 {
    ((w & 0x00FF_00FF) << 8) | ((w >> 8) & 0x00FF_00FF)
}

/// Averages one 32-bit little-endian word from `top` (`[a0, a1, a2, a3]`) and `bottom`
/// (`[c0, c1, c2, c3]`) into two output bytes `[out0, out1]` in bits `0..16` (bits `16..32`
/// unspecified), bit-exact with `((t0 + t1 + b0 + b1 + 2) >> 2)`.
#[inline(always)]
const fn quad_luma_pair_u32(t: u32, b: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    const ROUND: u32 = 0x0002_0002;
    let sum = (t & MASK)
        .wrapping_add(b & MASK)
        .wrapping_add((t >> 8) & MASK)
        .wrapping_add((b >> 8) & MASK)
        .wrapping_add(ROUND);
    let avg = (sum >> 2) & MASK;
    avg | (avg >> 8)
}

/// Packs one 8-bit `(r, g, b)` pixel into 16-bit RGB565 (`[15:0] R:G:B 5:6:5`).
#[inline(always)]
const fn pack_rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | ((b as u16) >> 3)
}

/// Demosaics one 2×2 RAW8 quad `[t0, t1, b0, b1]` into one 16-bit RGB565 pixel (`R`, rounded mean
/// `G = (g1 + g2 + 1) >> 1`, `B`).
#[inline(always)]
const fn quad_rgb565_one(t0: u8, t1: u8, b0: u8, b1: u8, pattern: CfaOrder) -> u16 {
    let (r, g1, g2, b) = match pattern {
        CfaOrder::Rggb => (t0, t1, b0, b1),
        CfaOrder::Bggr => (b1, t1, b0, t0),
        CfaOrder::Grbg => (t1, t0, b1, b0),
        CfaOrder::Gbrg => (b0, t0, b1, t1),
    };
    let g = ((g1 as u16 + g2 as u16 + 1) >> 1) as u8;
    pack_rgb565(r, g, b)
}

/// Demosaics two adjacent 2×2 quads (`t = [t0, t1, t2, t3]`, `b = [b0, b1, b2, b3]`, LE `u32`)
/// into two packed RGB565 pixels in one `u32` (little-endian 16-bit halves when `BIG_ENDIAN` is
/// `false`, byte-swapped big-endian 16-bit halves when `BIG_ENDIAN` is `true`).
#[inline(always)]
const fn quad_rgb565_pair_u32<const PATTERN: u8, const BIG_ENDIAN: bool>(t: u32, b: u32) -> u32 {
    const MASK_LO: u32 = 0x00FF_00FF;
    const MASK_R5_LO: u32 = 0x00F8_00F8;
    const MASK_R5_HI: u32 = 0xF800_F800;
    const MASK_G6: u32 = 0x07E0_07E0;
    const MASK_B5: u32 = 0x001F_001F;
    const ROUND_G: u32 = 0x0001_0001;

    let (r_bits, b_bits, g_sum) = match PATTERN {
        // RGGB: R = t_even, B = b_odd, G = (t_odd + b_even + 1) >> 1
        0 => (
            (t & MASK_R5_LO) << 8,
            (b >> 11) & MASK_B5,
            ((t >> 8) & MASK_LO)
                .wrapping_add(b & MASK_LO)
                .wrapping_add(ROUND_G),
        ),
        // BGGR: R = b_odd, B = t_even, G = (t_odd + b_even + 1) >> 1
        1 => (
            b & MASK_R5_HI,
            (t >> 3) & MASK_B5,
            ((t >> 8) & MASK_LO)
                .wrapping_add(b & MASK_LO)
                .wrapping_add(ROUND_G),
        ),
        // GRBG: R = t_odd, B = b_even, G = (t_even + b_odd + 1) >> 1
        2 => (
            t & MASK_R5_HI,
            (b >> 3) & MASK_B5,
            (t & MASK_LO)
                .wrapping_add((b >> 8) & MASK_LO)
                .wrapping_add(ROUND_G),
        ),
        // GBRG: R = b_even, B = t_odd, G = (t_even + b_odd + 1) >> 1
        _ => (
            (b & MASK_R5_LO) << 8,
            (t >> 11) & MASK_B5,
            (t & MASK_LO)
                .wrapping_add((b >> 8) & MASK_LO)
                .wrapping_add(ROUND_G),
        ),
    };
    // `g_sum` holds `g1 + g2 + 1` in bits `0..9` and `16..25`; shifting left by 2 moves `g_avg`
    // bits `2..=7` directly into RGB565 green bits `5..=10` (and `21..=26`) with no carry.
    let g_bits = (g_sum << 2) & MASK_G6;
    let pair_le = r_bits | g_bits | b_bits;
    if BIG_ENDIAN {
        ((pair_le & MASK_LO) << 8) | ((pair_le >> 8) & MASK_LO)
    } else {
        pair_le
    }
}

/// Unpacks a row of MIPI CSI-2 packed RAW10 (5 bytes = 4 pixels: 4 MSB bytes followed by 1
/// packed-LSB byte) into 8-bit Bayer samples (`pixel10 >> 2`, i.e. the 4 MSB bytes of each
/// 5-byte group).
///
/// `src` must hold at least `(width / 4) * 5 + (width % 4)` bytes; `dst` at least `width` bytes.
pub fn unpack_raw10_u8_row(src: &[u8], dst: &mut [u8], width: usize) {
    let groups = width / 4;
    let src_full = &src[..groups * 5];
    let dst_full = &mut dst[..groups * 4];
    for (d, s) in dst_full
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src_full.as_chunks::<5>().0)
    {
        d.copy_from_slice(&s[..4]);
    }
    let rem = width & 3;
    if rem > 0 {
        dst[groups * 4..width].copy_from_slice(&src[groups * 5..groups * 5 + rem]);
    }
}

/// Fused 2×2 MIPI CSI-2 RAW10 → half-resolution 8-bit luma in one pass with zero intermediate
/// buffer.
///
/// Averages the top 8 bits of each 10-bit sample (`(R + G1 + G2 + B + 2) >> 2`), matching
/// [`unpack_raw10_u8_row`] followed by [`bayer8_quad_luma_row`] bit-for-bit across all four CFA
/// orders, while skipping the packed-LSB fifth byte of every 5-byte CSI-2 group.
///
/// `width` is the output width (half the source width, so each source row has `2 * width` pixels,
/// requiring at least `(width / 2) * 5 + (width & 1) * 2` bytes). `dst` must hold at least `width`
/// bytes.
pub fn raw10_quad_luma_u8_row(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) {
    let src_needed = (width / 2) * 5 + (width & 1) * 2;
    let top = &top[..src_needed];
    let bottom = &bottom[..src_needed];
    let dst = &mut dst[..width];

    // 4 output pixels = 2 CSI-2 groups (10 bytes) from each row.
    let quads = width / 4;
    let (dst_quads, _) = dst[..quads * 4].as_chunks_mut::<4>();
    let (top_ten, _) = top[..quads * 10].as_chunks::<10>();
    let (bot_ten, _) = bottom[..quads * 10].as_chunks::<10>();

    for ((d, t), b) in dst_quads.iter_mut().zip(top_ten).zip(bot_ten) {
        let (t_g0, t_g1) = t.as_chunks::<5>().0.split_at(1);
        let (b_g0, b_g1) = b.as_chunks::<5>().0.split_at(1);
        let t0 = u32::from_le_bytes(t_g0[0].as_chunks::<4>().0[0]);
        let t1 = u32::from_le_bytes(t_g1[0].as_chunks::<4>().0[0]);
        let b0 = u32::from_le_bytes(b_g0[0].as_chunks::<4>().0[0]);
        let b1 = u32::from_le_bytes(b_g1[0].as_chunks::<4>().0[0]);
        let p01 = quad_luma_pair_u32(t0, b0) & 0xFFFF;
        let p23 = quad_luma_pair_u32(t1, b1);
        *d = (p01 | (p23 << 16)).to_le_bytes();
    }

    let mut out_x = quads * 4;
    let mut src_off = quads * 10;

    // Optional single 5-byte group (2 output pixels).
    if width - out_x >= 2 {
        let t0 = u32::from_le_bytes([
            top[src_off],
            top[src_off + 1],
            top[src_off + 2],
            top[src_off + 3],
        ]);
        let b0 = u32::from_le_bytes([
            bottom[src_off],
            bottom[src_off + 1],
            bottom[src_off + 2],
            bottom[src_off + 3],
        ]);
        let pair = quad_luma_pair_u32(t0, b0);
        dst[out_x] = pair as u8;
        dst[out_x + 1] = (pair >> 8) as u8;
        out_x += 2;
        src_off += 5;
    }

    // Optional final 2×2 quad (1 output pixel).
    if out_x < width {
        let sum = top[src_off] as u16
            + top[src_off + 1] as u16
            + bottom[src_off] as u16
            + bottom[src_off + 1] as u16;
        dst[out_x] = ((sum + 2) >> 2) as u8;
    }
}

/// Fused 2×2 RAW8 Bayer → half-resolution 8-bit luma (`(R + G1 + G2 + B + 2) >> 2`), invariant
/// across all four CFA orders (`RGGB`, `BGGR`, `GRBG`, `GBRG`).
///
/// Pure `no_std`, zero allocation, zero `unsafe`, 32-bit SWAR (4 output pixels per iteration).
/// `top` and `bottom` must hold at least `2 * width` bytes; `dst` at least `width` bytes.
pub fn bayer8_quad_luma_row(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) {
    let top = &top[..width * 2];
    let bottom = &bottom[..width * 2];
    let dst = &mut dst[..width];

    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();
    let (top_octs, top_tail) = top.as_chunks::<8>();
    let (bot_octs, bot_tail) = bottom.as_chunks::<8>();

    for ((d, t), b) in dst_quads.iter_mut().zip(top_octs).zip(bot_octs) {
        let (t_lo, t_hi) = t.as_chunks::<4>().0.split_at(1);
        let (b_lo, b_hi) = b.as_chunks::<4>().0.split_at(1);
        let t0 = u32::from_le_bytes(t_lo[0]);
        let t1 = u32::from_le_bytes(t_hi[0]);
        let b0 = u32::from_le_bytes(b_lo[0]);
        let b1 = u32::from_le_bytes(b_hi[0]);
        let p01 = quad_luma_pair_u32(t0, b0) & 0xFFFF;
        let p23 = quad_luma_pair_u32(t1, b1);
        *d = (p01 | (p23 << 16)).to_le_bytes();
    }

    for ((d, t), b) in dst_tail
        .iter_mut()
        .zip(top_tail.as_chunks::<2>().0)
        .zip(bot_tail.as_chunks::<2>().0)
    {
        let sum = t[0] as u16 + t[1] as u16 + b[0] as u16 + b[1] as u16;
        *d = ((sum + 2) >> 2) as u8;
    }
}

fn bayer8_quad_rgb565_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    let top = &top[..width * 2];
    let bottom = &bottom[..width * 2];
    let dst = &mut dst[..width * 2];

    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();
    let (top_quads, top_tail) = top.as_chunks::<4>();
    let (bot_quads, bot_tail) = bottom.as_chunks::<4>();

    for ((d, t), b) in dst_pairs.iter_mut().zip(top_quads).zip(bot_quads) {
        let tw = u32::from_le_bytes(*t);
        let bw = u32::from_le_bytes(*b);
        let packed = quad_rgb565_pair_u32::<PATTERN, BIG_ENDIAN>(tw, bw);
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let px = quad_rgb565_one(top_tail[0], top_tail[1], bot_tail[0], bot_tail[1], pattern);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Fused 2×2 RAW8 Bayer → half-resolution little-endian RGB565 (`FourCc::RGBP`), 2 output pixels
/// per 32-bit SWAR iteration, zero `unsafe`.
///
/// `width` is the output width in pixels (`top`/`bottom` must hold at least `2 * width` bytes;
/// `dst` at least `2 * width` bytes).
pub fn bayer8_quad_rgb565_le_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_rgb565_row_impl::<0, false>(top, bottom, dst, width, pattern),
        CfaOrder::Bggr => bayer8_quad_rgb565_row_impl::<1, false>(top, bottom, dst, width, pattern),
        CfaOrder::Grbg => bayer8_quad_rgb565_row_impl::<2, false>(top, bottom, dst, width, pattern),
        CfaOrder::Gbrg => bayer8_quad_rgb565_row_impl::<3, false>(top, bottom, dst, width, pattern),
    }
}

/// Fused 2×2 RAW8 Bayer → half-resolution big-endian RGB565 (`FourCc::RGBR`, SPI LCD wire order),
/// 2 output pixels per 32-bit SWAR iteration, zero `unsafe`.
///
/// `width` is the output width in pixels (`top`/`bottom` must hold at least `2 * width` bytes;
/// `dst` at least `2 * width` bytes).
pub fn bayer8_quad_rgb565_be_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_rgb565_row_impl::<0, true>(top, bottom, dst, width, pattern),
        CfaOrder::Bggr => bayer8_quad_rgb565_row_impl::<1, true>(top, bottom, dst, width, pattern),
        CfaOrder::Grbg => bayer8_quad_rgb565_row_impl::<2, true>(top, bottom, dst, width, pattern),
        CfaOrder::Gbrg => bayer8_quad_rgb565_row_impl::<3, true>(top, bottom, dst, width, pattern),
    }
}

fn raw10_quad_rgb565_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    let src_needed = (width / 2) * 5 + (width & 1) * 2;
    let top = &top[..src_needed];
    let bottom = &bottom[..src_needed];
    let dst = &mut dst[..width * 2];

    let groups = width / 2;
    let (dst_pairs, dst_tail) = dst[..width * 2].as_chunks_mut::<4>();
    let (top_five, _) = top[..groups * 5].as_chunks::<5>();
    let (bot_five, _) = bottom[..groups * 5].as_chunks::<5>();

    for ((d, t), b) in dst_pairs.iter_mut().zip(top_five).zip(bot_five) {
        let tw = u32::from_le_bytes(t.as_chunks::<4>().0[0]);
        let bw = u32::from_le_bytes(b.as_chunks::<4>().0[0]);
        let packed = quad_rgb565_pair_u32::<PATTERN, BIG_ENDIAN>(tw, bw);
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let off = groups * 5;
        let px = quad_rgb565_one(
            top[off],
            top[off + 1],
            bottom[off],
            bottom[off + 1],
            pattern,
        );
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Fused 2×2 MIPI CSI-2 RAW10 → half-resolution little-endian RGB565 (`FourCc::RGBP`) in one pass
/// with zero intermediate buffer.
pub fn raw10_quad_rgb565_le_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => raw10_quad_rgb565_row_impl::<0, false>(top, bottom, dst, width, pattern),
        CfaOrder::Bggr => raw10_quad_rgb565_row_impl::<1, false>(top, bottom, dst, width, pattern),
        CfaOrder::Grbg => raw10_quad_rgb565_row_impl::<2, false>(top, bottom, dst, width, pattern),
        CfaOrder::Gbrg => raw10_quad_rgb565_row_impl::<3, false>(top, bottom, dst, width, pattern),
    }
}

/// Fused 2×2 MIPI CSI-2 RAW10 → half-resolution big-endian RGB565 (`FourCc::RGBR`, SPI LCD wire
/// order) in one pass with zero intermediate buffer.
pub fn raw10_quad_rgb565_be_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => raw10_quad_rgb565_row_impl::<0, true>(top, bottom, dst, width, pattern),
        CfaOrder::Bggr => raw10_quad_rgb565_row_impl::<1, true>(top, bottom, dst, width, pattern),
        CfaOrder::Grbg => raw10_quad_rgb565_row_impl::<2, true>(top, bottom, dst, width, pattern),
        CfaOrder::Gbrg => raw10_quad_rgb565_row_impl::<3, true>(top, bottom, dst, width, pattern),
    }
}

/// Row-band helper: 2×2 box downscale (`R8` → half-res `R8`) over output rows `y_range`.
///
/// `src` is the full read-only input frame (indexed by absolute source rows `2 * y` and `2 * y + 1`
/// with stride `src_stride`), while `dst_band` is the caller's exclusive mutable slice covering
/// only rows `y_range` (length at least `y_range.len() * dst_stride`, row `y` written at
/// `(y - y_range.start) * dst_stride`). This lets an N-core executor split `dst` via `split_at_mut`
/// / `chunks_mut` and run bands in parallel with zero `unsafe` and zero allocation.
pub fn box2_downscale_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_quad_luma_row(top, bot, out, dst_width);
    }
}

/// Row-band helper: fused 2×2 RAW8 Bayer → half-res `R8` luma over output rows `y_range`
/// (CFA-invariant across all four `CfaOrder`s). `dst_band` covers only `y_range`.
pub fn bayer8_quad_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    box2_downscale_band(src, src_stride, dst_band, dst_stride, dst_width, y_range);
}

/// Sums the 4 bytes of a little-endian `u32` word via 16-bit lane SWAR (`0..=1020`).
#[inline(always)]
const fn sum4_u8_in_u32(w: u32) -> u32 {
    let s = (w & 0x00FF_00FF) + ((w >> 8) & 0x00FF_00FF);
    (s & 0xFFFF) + (s >> 16)
}

/// Fused 4×4 RAW8 Bayer → 1 quarter-res `R8` luminance pixel `(sum_16 + 8) >> 4`.
///
/// Every 4×4 Bayer block contains exactly `4 R + 8 G + 4 B` pixels regardless of CFA order
/// (`RGGB`, `BGGR`, `GRBG`, `GBRG`), so `(sum_16 + 8) >> 4` yields exact pattern-invariant
/// `0.25·R + 0.50·G + 0.25·B` coarse luminance with zero intermediate half-res buffer.
#[inline(always)]
const fn bayer8_quarter_one_u32(w0: u32, w1: u32, w2: u32, w3: u32) -> u8 {
    const MASK: u32 = 0x00FF_00FF;
    let even = (w0 & MASK) + (w1 & MASK) + (w2 & MASK) + (w3 & MASK);
    let odd = ((w0 >> 8) & MASK) + ((w1 >> 8) & MASK) + ((w2 >> 8) & MASK) + ((w3 >> 8) & MASK);
    let pair = even + odd;
    let sum16 = (pair & 0xFFFF) + (pair >> 16);
    ((sum16 + 8) >> 4) as u8
}

/// Direct 2×2 RAW8 Bayer → half-res `R8` luminance row kernel (`(R + G1 + G2 + B + 2) >> 2`,
/// pattern-invariant across `RGGB`/`BGGR`/`GRBG`/`GBRG`, 4 output pixels per 32-bit SWAR step).
#[inline(always)]
pub fn bayer8_to_r8_half_row(top: &[u8], bottom: &[u8], dst: &mut [u8], dst_width: usize) {
    bayer8_quad_luma_row(top, bottom, dst, dst_width);
}

/// Row-band helper: direct 2×2 RAW8 Bayer → half-res `R8` luminance downscaler over half-res
/// output rows `y_range` (CFA-invariant across `RGGB`/`BGGR`/`GRBG`/`GBRG`, exact N-core band
/// parity, zero RGB565 demosaic, zero floats, zero allocation, zero `unsafe`).
#[inline(always)]
pub fn bayer8_to_r8_half_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    bayer8_quad_luma_band(src, src_stride, dst_band, dst_stride, dst_width, y_range);
}

/// Direct fused 1-pass 4×4 RAW8 Bayer → quarter-res `R8` luminance row kernel (`(sum_16 + 8) >> 4`,
/// exact `0.25·R + 0.50·G + 0.25·B` across `RGGB`/`BGGR`/`GRBG`/`GBRG`, 4 output pixels = 64 raw
/// pixels per 32-bit SWAR step, zero intermediate buffer, zero floats, zero `unsafe`).
///
/// Each of the 4 input rows must hold at least `dst_width * 4` bytes; `dst` at least `dst_width`.
pub fn bayer8_to_r8_quarter_row(rows: [&[u8]; 4], dst: &mut [u8], dst_width: usize) {
    if dst_width == 0 {
        return;
    }
    let src_bytes = dst_width * 4;
    let r0 = &rows[0][..src_bytes];
    let r1 = &rows[1][..src_bytes];
    let r2 = &rows[2][..src_bytes];
    let r3 = &rows[3][..src_bytes];
    let dst = &mut dst[..dst_width];

    // Bulk 4 output pixels (16 input bytes per row = 64 raw bytes -> one 32-bit output store).
    let (r0_q, r0_t) = r0.as_chunks::<16>();
    let (r1_q, r1_t) = r1.as_chunks::<16>();
    let (r2_q, r2_t) = r2.as_chunks::<16>();
    let (r3_q, r3_t) = r3.as_chunks::<16>();
    let (dst_q, dst_t) = dst.as_chunks_mut::<4>();

    for ((((d4, s0), s1), s2), s3) in dst_q.iter_mut().zip(r0_q).zip(r1_q).zip(r2_q).zip(r3_q) {
        let c0 = s0.as_chunks::<4>().0;
        let c1 = s1.as_chunks::<4>().0;
        let c2 = s2.as_chunks::<4>().0;
        let c3 = s3.as_chunks::<4>().0;
        let p0 = bayer8_quarter_one_u32(
            u32::from_le_bytes(c0[0]),
            u32::from_le_bytes(c1[0]),
            u32::from_le_bytes(c2[0]),
            u32::from_le_bytes(c3[0]),
        );
        let p1 = bayer8_quarter_one_u32(
            u32::from_le_bytes(c0[1]),
            u32::from_le_bytes(c1[1]),
            u32::from_le_bytes(c2[1]),
            u32::from_le_bytes(c3[1]),
        );
        let p2 = bayer8_quarter_one_u32(
            u32::from_le_bytes(c0[2]),
            u32::from_le_bytes(c1[2]),
            u32::from_le_bytes(c2[2]),
            u32::from_le_bytes(c3[2]),
        );
        let p3 = bayer8_quarter_one_u32(
            u32::from_le_bytes(c0[3]),
            u32::from_le_bytes(c1[3]),
            u32::from_le_bytes(c2[3]),
            u32::from_le_bytes(c3[3]),
        );
        *d4 = [p0, p1, p2, p3];
    }

    for ((((d, s0), s1), s2), s3) in dst_t
        .iter_mut()
        .zip(r0_t.as_chunks::<4>().0)
        .zip(r1_t.as_chunks::<4>().0)
        .zip(r2_t.as_chunks::<4>().0)
        .zip(r3_t.as_chunks::<4>().0)
    {
        let sum = sum4_u8_in_u32(u32::from_le_bytes(*s0))
            + sum4_u8_in_u32(u32::from_le_bytes(*s1))
            + sum4_u8_in_u32(u32::from_le_bytes(*s2))
            + sum4_u8_in_u32(u32::from_le_bytes(*s3));
        *d = ((sum + 8) >> 4) as u8;
    }
}

/// Row-band helper: direct fused 4×4 RAW8 Bayer → quarter-res `R8` luminance downscaler over
/// quarter-res output rows `y_range` (e.g. `1280×720 → 320×180` or `640×480 → 160×120` coarse
/// vision pyramid directly from raw CSI frames without RGB565 demosaic).
///
/// Exact N-core band split parity, CFA-invariant across `RGGB`/`BGGR`/`GRBG`/`GBRG`, zero
/// floats, zero allocation, zero `unsafe`.
pub fn bayer8_to_r8_quarter_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    if dst_width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let base = (4 * y) * src_stride;
        let rows = [
            &src[base..],
            &src[base + src_stride..],
            &src[base + 2 * src_stride..],
            &src[base + 3 * src_stride..],
        ];
        bayer8_to_r8_quarter_row(rows, &mut dst_band[(y - start) * dst_stride..], dst_width);
    }
}

/// Row-band helper: fused 2×2 RAW8 Bayer → half-res little-endian RGB565 (`FourCc::RGBP`) over
/// output rows `y_range`. `dst_band` covers only `y_range` (`dst_stride >= dst_width * 2`).
pub fn bayer8_quad_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_quad_rgb565_le_row(top, bot, out, dst_width, pattern);
    }
}

/// Row-band helper: fused 2×2 RAW8 Bayer → half-res big-endian RGB565 (`FourCc::RGBR`, SPI LCD
/// wire order) over output rows `y_range`. `dst_band` covers only `y_range`
/// (`dst_stride >= dst_width * 2`).
pub fn bayer8_quad_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_quad_rgb565_be_row(top, bot, out, dst_width, pattern);
    }
}

/// Row-band helper: fused 2×2 MIPI CSI-2 RAW10 → half-res `R8` luma over output rows `y_range`.
/// `dst_band` covers only `y_range` (`dst_stride >= dst_width`).
pub fn raw10_quad_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        raw10_quad_luma_u8_row(top, bot, out, dst_width);
    }
}

/// Row-band helper: fused 2×2 MIPI CSI-2 RAW10 → half-res little-endian RGB565 (`FourCc::RGBP`)
/// over output rows `y_range`. `dst_band` covers only `y_range` (`dst_stride >= dst_width * 2`).
pub fn raw10_quad_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        raw10_quad_rgb565_le_row(top, bot, out, dst_width, pattern);
    }
}

/// Row-band helper: fused 2×2 MIPI CSI-2 RAW10 → half-res big-endian RGB565 (`FourCc::RGBR`, SPI
/// LCD wire order) over output rows `y_range`. `dst_band` covers only `y_range`
/// (`dst_stride >= dst_width * 2`).
pub fn raw10_quad_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        raw10_quad_rgb565_be_row(top, bot, out, dst_width, pattern);
    }
}

/// Computes four full-resolution sliding 2×2 box-average luma pixels from aligned and shifted
/// 32-bit words `t0 = [t0, t1, t2, t3]`, `t1 = [t1, t2, t3, t4]`, `b0 = [b0, b1, b2, b3]`,
/// `b1 = [b1, b2, b3, b4]`. Bit-exact with `((t[x] + t[x+1] + b[x] + b[x+1] + 2) >> 2)`.
#[inline(always)]
const fn full_luma_quad_u32(t0: u32, t1: u32, b0: u32, b1: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    const ROUND: u32 = 0x0002_0002;
    let lo = (t0 & MASK)
        .wrapping_add(t1 & MASK)
        .wrapping_add(b0 & MASK)
        .wrapping_add(b1 & MASK)
        .wrapping_add(ROUND);
    let hi = ((t0 >> 8) & MASK)
        .wrapping_add((t1 >> 8) & MASK)
        .wrapping_add((b0 >> 8) & MASK)
        .wrapping_add((b1 >> 8) & MASK)
        .wrapping_add(ROUND);
    ((lo >> 2) & MASK) | (((hi >> 2) & MASK) << 8)
}

/// Full-resolution RAW8 Bayer → full-resolution `R8` luma using a sliding 2×2 box average
/// `((top[x] + top[x+1] + bottom[x] + bottom[x+1] + 2) >> 2)` (invariant across all four
/// `CfaOrder`s).
///
/// For `width >= 2`, the final column `width - 1` repeats the last complete 2×2 window
/// (`dst[width - 1] = dst[width - 2]`) so the Bayer 2×2 phase is preserved without a dark/bright
/// edge stripe. For `width == 1`, computes `((top[0] + bottom[0] + 1) >> 1)`.
///
/// Pure `#![no_std]`, zero allocation, zero `unsafe`, 32-bit SWAR (4 output pixels per iteration
/// using aligned 4-byte chunk loads). `top`, `bottom`, and `dst` must hold at least `width` bytes.
pub fn bayer8_full_luma_row(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let bottom = &bottom[..width];
    let dst = &mut dst[..width];

    if width == 1 {
        dst[0] = ((top[0] as u16 + bottom[0] as u16 + 1) >> 1) as u8;
        return;
    }

    let quads_aligned = (width / 4).saturating_sub(1);
    let done = quads_aligned * 4;
    if quads_aligned > 0 {
        let (top_chunks, _) = top.as_chunks::<4>();
        let (bot_chunks, _) = bottom.as_chunks::<4>();
        let (dst_quads, _) = dst[..done].as_chunks_mut::<4>();

        for ((((d, t_a), t_b), b_a), b_b) in dst_quads
            .iter_mut()
            .zip(top_chunks)
            .zip(&top_chunks[1..])
            .zip(bot_chunks)
            .zip(&bot_chunks[1..])
        {
            let tw0 = u32::from_le_bytes(*t_a);
            let tw_next = u32::from_le_bytes(*t_b);
            let bw0 = u32::from_le_bytes(*b_a);
            let bw_next = u32::from_le_bytes(*b_b);
            let tw1 = (tw0 >> 8) | (tw_next << 24);
            let bw1 = (bw0 >> 8) | (bw_next << 24);
            *d = full_luma_quad_u32(tw0, tw1, bw0, bw1).to_le_bytes();
        }
    }

    for x in done..width - 1 {
        let sum = top[x] as u16 + top[x + 1] as u16 + bottom[x] as u16 + bottom[x + 1] as u16;
        dst[x] = ((sum + 2) >> 2) as u8;
    }
    dst[width - 1] = dst[width - 2];
}

/// Row-band helper: full-resolution RAW8 Bayer → full-resolution `R8` luma over output rows
/// `y_range` (CFA-invariant across all four `CfaOrder`s).
///
/// `src` is the full `width × height` RAW8 frame with stride `src_stride`; `dst_band` is the
/// caller's exclusive mutable slice covering only rows `y_range` (row `y` written at
/// `(y - y_range.start) * dst_stride`). For the final row `y == height - 1` when `height >= 2`,
/// uses source rows `(height - 2, height - 1)` to preserve the 2×2 Bayer phase without a border
/// line.
pub fn bayer8_full_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_full_luma_row(top, bot, out, width);
    }
}

/// Demosaics two adjacent full-resolution pixels `(x = 2k, x = 2k + 1)` from sliding 2×2 windows
/// `[t0, t1; b0, b1]` (pattern `PATTERN`) and `[t1, t2; b1, b2]` (horizontally flipped pattern)
/// inside 32-bit LE words `t = [t0, t1, t2, t3]` and `b = [b0, b1, b2, b3]`.
#[inline(always)]
const fn full_rgb565_pair_u32<const PATTERN: u8, const BIG_ENDIAN: bool>(t: u32, b: u32) -> u32 {
    const MASK_LO: u32 = 0x00FF_00FF;
    const MASK_R5_LO: u32 = 0x00F8_00F8;
    const MASK_G6: u32 = 0x07E0_07E0;
    const MASK_B5: u32 = 0x001F_001F;
    const ROUND_G: u32 = 0x0001_0001;

    let (r_bits, b_bits, g_sum) = match PATTERN {
        // RGGB: top=[R0, G0, R1, _], bot=[G2, B0, G3, _]
        // px0=(R0, avg(G0,G2), B0), px1=(R1, avg(G0,G3), B0)
        0 => {
            let r_bits = (t & MASK_R5_LO) << 8;
            let b5 = (b >> 11) & 0x001F;
            let b_bits = b5 | (b5 << 16);
            let g1 = (t >> 8) & 0x00FF;
            let g_sum = (g1 | (g1 << 16))
                .wrapping_add(b & MASK_LO)
                .wrapping_add(ROUND_G);
            (r_bits, b_bits, g_sum)
        }
        // BGGR: top=[B0, G0, B1, _], bot=[G2, R0, G3, _]
        // px0=(R0, avg(G0,G2), B0), px1=(R0, avg(G0,G3), B1)
        1 => {
            let r5 = b & 0xF800;
            let r_bits = r5 | (r5 << 16);
            let b_bits = (t >> 3) & MASK_B5;
            let g1 = (t >> 8) & 0x00FF;
            let g_sum = (g1 | (g1 << 16))
                .wrapping_add(b & MASK_LO)
                .wrapping_add(ROUND_G);
            (r_bits, b_bits, g_sum)
        }
        // GRBG: top=[G0, R0, G1, _], bot=[B0, G2, B1, _]
        // px0=(R0, avg(G0,G2), B0), px1=(R0, avg(G1,G2), B1)
        2 => {
            let r5 = t & 0xF800;
            let r_bits = r5 | (r5 << 16);
            let b_bits = (b >> 3) & MASK_B5;
            let g2 = (b >> 8) & 0x00FF;
            let g_sum = (t & MASK_LO)
                .wrapping_add(g2 | (g2 << 16))
                .wrapping_add(ROUND_G);
            (r_bits, b_bits, g_sum)
        }
        // GBRG: top=[G0, B0, G1, _], bot=[R0, G2, R1, _]
        // px0=(R0, avg(G0,G2), B0), px1=(R1, avg(G1,G2), B0)
        _ => {
            let r_bits = (b & MASK_R5_LO) << 8;
            let b5 = (t >> 11) & 0x001F;
            let b_bits = b5 | (b5 << 16);
            let g2 = (b >> 8) & 0x00FF;
            let g_sum = (t & MASK_LO)
                .wrapping_add(g2 | (g2 << 16))
                .wrapping_add(ROUND_G);
            (r_bits, b_bits, g_sum)
        }
    };
    let g_bits = (g_sum << 2) & MASK_G6;
    let pair_le = r_bits | g_bits | b_bits;
    if BIG_ENDIAN {
        swap_u16_pair(pair_le)
    } else {
        pair_le
    }
}

fn bayer8_full_rgb565_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    row_pat: CfaOrder,
) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let bottom = &bottom[..width];
    let dst = &mut dst[..width * 2];

    if width == 1 {
        let px = quad_rgb565_one(top[0], top[0], bottom[0], bottom[0], row_pat);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst[0] = bytes[0];
        dst[1] = bytes[1];
        return;
    }

    let quads_aligned = (width / 4).saturating_sub(1);
    let done = quads_aligned * 4;
    if quads_aligned > 0 {
        let (top_chunks, _) = top.as_chunks::<4>();
        let (bot_chunks, _) = bottom.as_chunks::<4>();
        let (dst_octs, _) = dst[..done * 2].as_chunks_mut::<8>();

        for ((((d, t_a), t_b), b_a), b_b) in dst_octs
            .iter_mut()
            .zip(top_chunks)
            .zip(&top_chunks[1..])
            .zip(bot_chunks)
            .zip(&bot_chunks[1..])
        {
            let tw0 = u32::from_le_bytes(*t_a);
            let tw_next = u32::from_le_bytes(*t_b);
            let bw0 = u32::from_le_bytes(*b_a);
            let bw_next = u32::from_le_bytes(*b_b);
            let p01 = full_rgb565_pair_u32::<PATTERN, BIG_ENDIAN>(tw0, bw0);
            let tw_mid = (tw0 >> 16) | (tw_next << 16);
            let bw_mid = (bw0 >> 16) | (bw_next << 16);
            let p23 = full_rgb565_pair_u32::<PATTERN, BIG_ENDIAN>(tw_mid, bw_mid);
            let packed = (p01 as u64) | ((p23 as u64) << 32);
            *d = packed.to_le_bytes();
        }
    }

    let odd_pat = cfa_flip_h(row_pat);
    for x in done..width - 1 {
        let col_pat = if (x & 1) == 0 { row_pat } else { odd_pat };
        let px = quad_rgb565_one(top[x], top[x + 1], bottom[x], bottom[x + 1], col_pat);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst[x * 2] = bytes[0];
        dst[x * 2 + 1] = bytes[1];
    }
    // Repeat final valid 2×2 quad so the last column preserves full RGB phase.
    dst[(width - 1) * 2] = dst[(width - 2) * 2];
    dst[(width - 1) * 2 + 1] = dst[(width - 2) * 2 + 1];
}

/// Full-resolution RAW8 Bayer → full-resolution little-endian `RGB565` (`FourCc::RGBP`), 4 output
/// pixels per 32-bit SWAR iteration, zero `unsafe`.
///
/// `pattern` is the frame's top-left CFA order; set `row_odd = true` when `top` is an odd-indexed
/// source row (`y & 1 == 1`). `top` and `bottom` must hold at least `width` bytes; `dst` at least
/// `width * 2` bytes.
pub fn bayer8_full_rgb565_le_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    row_odd: bool,
) {
    let row_pat = if row_odd {
        cfa_flip_v(pattern)
    } else {
        pattern
    };
    match row_pat {
        CfaOrder::Rggb => bayer8_full_rgb565_row_impl::<0, false>(top, bottom, dst, width, row_pat),
        CfaOrder::Bggr => bayer8_full_rgb565_row_impl::<1, false>(top, bottom, dst, width, row_pat),
        CfaOrder::Grbg => bayer8_full_rgb565_row_impl::<2, false>(top, bottom, dst, width, row_pat),
        CfaOrder::Gbrg => bayer8_full_rgb565_row_impl::<3, false>(top, bottom, dst, width, row_pat),
    }
}

/// Full-resolution RAW8 Bayer → full-resolution big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire
/// order), 4 output pixels per 32-bit SWAR iteration, zero `unsafe`.
///
/// `pattern` is the frame's top-left CFA order; set `row_odd = true` when `top` is an odd-indexed
/// source row (`y & 1 == 1`). `top` and `bottom` must hold at least `width` bytes; `dst` at least
/// `width * 2` bytes.
pub fn bayer8_full_rgb565_be_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    row_odd: bool,
) {
    let row_pat = if row_odd {
        cfa_flip_v(pattern)
    } else {
        pattern
    };
    match row_pat {
        CfaOrder::Rggb => bayer8_full_rgb565_row_impl::<0, true>(top, bottom, dst, width, row_pat),
        CfaOrder::Bggr => bayer8_full_rgb565_row_impl::<1, true>(top, bottom, dst, width, row_pat),
        CfaOrder::Grbg => bayer8_full_rgb565_row_impl::<2, true>(top, bottom, dst, width, row_pat),
        CfaOrder::Gbrg => bayer8_full_rgb565_row_impl::<3, true>(top, bottom, dst, width, row_pat),
    }
}

/// Row-band helper: full-resolution RAW8 Bayer → full-resolution little-endian `RGB565`
/// (`FourCc::RGBP`) over output rows `y_range`.
///
/// `dst_band` covers only rows `y_range` (`dst_stride >= width * 2`). On the bottom row
/// `y == height - 1` when `height >= 2`, reuses source rows `(height - 2, height - 1)` so all
/// three color channels remain valid across the bottom border.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_full_rgb565_le_row(top, bot, out, width, pattern, (y0 & 1) != 0);
    }
}

/// Row-band helper: full-resolution RAW8 Bayer → full-resolution big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) over output rows `y_range`.
///
/// `dst_band` covers only rows `y_range` (`dst_stride >= width * 2`). On the bottom row
/// `y == height - 1` when `height >= 2`, reuses source rows `(height - 2, height - 1)` so all
/// three color channels remain valid across the bottom border.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_full_rgb565_be_row(top, bot, out, width, pattern, (y0 & 1) != 0);
    }
}

/// Precomputed 1536-byte stack LUT for single-pass white-balanced RAW8 Bayer → `RGB565` demosaic
/// (zero heap allocation, zero multiplies or clamps in the per-pixel loop).
///
/// Each table stores the channel's Q8-gained, clamped (`0..=255`), and pre-shifted `RGB565`
/// bitfield (`r` in bits `15..=11`, `g` in bits `10..=5`, `b` in bits `4..=0`). Build once per
/// frame from [`crate::isp::compute_gray_world_gains_q8`] and share `&Rgb565WbLut` across all
/// worker bands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgb565WbLut {
    r: [u16; 256],
    g: [u16; 256],
    b: [u16; 256],
}

impl Rgb565WbLut {
    /// Builds a white-balance LUT from Q8 channel gains `[r_gain_q8, g_gain_q8, b_gain_q8]`
    /// (`256 == 1.0×`), pure integer with zero floating point.
    pub const fn from_gains_q8(gains_q8: [u16; 3]) -> Self {
        Self::from_gains_black_level_and_lut_q8(gains_q8, 0, &GammaLut::LINEAR.table)
    }

    /// Builds a fused 1-pass white-balance + arbitrary 8-bit tone/gamma/contrast LUT
    /// (`sample -> gain_q8 -> tone_lut -> RGB565`), sharing the exact same 1536-byte stack table
    /// across all WB RAW8/RAW10 demosaic kernels with zero extra memory pass or per-pixel cost.
    pub const fn from_gains_and_lut_q8(gains_q8: [u16; 3], tone_lut: &[u8; 256]) -> Self {
        Self::from_gains_black_level_and_lut_q8(gains_q8, 0, tone_lut)
    }

    /// Builds a fused 1-pass white-balance + sRGB/gamma LUT (`sample -> gain_q8 -> gamma ->
    /// RGB565`), pure `const fn`, zero floating point, zero 64-bit division.
    pub const fn from_gains_and_gamma_q8(gains_q8: [u16; 3], curve: GammaCurve) -> Self {
        let gamma = GammaLut::from_curve(curve);
        Self::from_gains_black_level_and_lut_q8(gains_q8, 0, &gamma.table)
    }

    /// Builds a fused 1-pass sensor black-level subtraction + white-balance + 8-bit tone LUT
    /// (`sample.saturating_sub(black_level) -> gain_q8 -> tone_lut -> RGB565`), pure integer.
    pub const fn from_gains_black_level_and_lut_q8(
        gains_q8: [u16; 3],
        black_level: u8,
        tone_lut: &[u8; 256],
    ) -> Self {
        let mut r = [0u16; 256];
        let mut g = [0u16; 256];
        let mut b = [0u16; 256];
        let mut i = 0usize;
        while i < 256 {
            let s = (i as u8).saturating_sub(black_level);
            let rv = tone_lut[gain_q8_u8(s, gains_q8[0]) as usize];
            let gv = tone_lut[gain_q8_u8(s, gains_q8[1]) as usize];
            let bv = tone_lut[gain_q8_u8(s, gains_q8[2]) as usize];
            r[i] = (rv as u16 & 0xF8) << 8;
            g[i] = (gv as u16 & 0xFC) << 3;
            b[i] = (bv as u16) >> 3;
            i += 1;
        }
        Self { r, g, b }
    }

    /// Builds a fused 1-pass black-level subtraction + white-balance + sRGB/gamma LUT, pure
    /// `const fn`, zero floating point, zero 64-bit division.
    pub const fn from_gains_black_level_and_gamma_q8(
        gains_q8: [u16; 3],
        black_level: u8,
        curve: GammaCurve,
    ) -> Self {
        let gamma = GammaLut::from_curve(curve);
        Self::from_gains_black_level_and_lut_q8(gains_q8, black_level, &gamma.table)
    }

    /// Packs one 8-bit `(r, g, b)` triplet through the pre-gained LUT into one `RGB565` pixel.
    #[inline(always)]
    pub const fn pack(&self, r: u8, g: u8, b: u8) -> u16 {
        self.r[r as usize] | self.g[g as usize] | self.b[b as usize]
    }
}

#[inline(always)]
const fn quad_rgb565_wb_one(
    t0: u8,
    t1: u8,
    b0: u8,
    b1: u8,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) -> u16 {
    let (r, g1, g2, b) = match pattern {
        CfaOrder::Rggb => (t0, t1, b0, b1),
        CfaOrder::Bggr => (b1, t1, b0, t0),
        CfaOrder::Grbg => (t1, t0, b1, b0),
        CfaOrder::Gbrg => (b0, t0, b1, t1),
    };
    let g = ((g1 as u16 + g2 as u16 + 1) >> 1) as u8;
    lut.pack(r, g, b)
}

#[inline(always)]
const fn full_rgb565_wb_pair<const PATTERN: u8, const BIG_ENDIAN: bool>(
    t0: u8,
    t1: u8,
    t2: u8,
    b0: u8,
    b1: u8,
    b2: u8,
    lut: &Rgb565WbLut,
) -> u32 {
    let (p0, p1) = match PATTERN {
        // RGGB: top=[R0, G0, R1], bot=[G2, B0, G3]
        0 => {
            let b_bits = lut.b[b1 as usize];
            let g0 = ((t1 as u16 + b0 as u16 + 1) >> 1) as u8;
            let g1 = ((t1 as u16 + b2 as u16 + 1) >> 1) as u8;
            (
                (lut.r[t0 as usize] | lut.g[g0 as usize] | b_bits) as u32,
                (lut.r[t2 as usize] | lut.g[g1 as usize] | b_bits) as u32,
            )
        }
        // BGGR: top=[B0, G0, B1], bot=[G2, R0, G3]
        1 => {
            let r_bits = lut.r[b1 as usize];
            let g0 = ((t1 as u16 + b0 as u16 + 1) >> 1) as u8;
            let g1 = ((t1 as u16 + b2 as u16 + 1) >> 1) as u8;
            (
                (r_bits | lut.g[g0 as usize] | lut.b[t0 as usize]) as u32,
                (r_bits | lut.g[g1 as usize] | lut.b[t2 as usize]) as u32,
            )
        }
        // GRBG: top=[G0, R0, G1], bot=[B0, G2, B1]
        2 => {
            let r_bits = lut.r[t1 as usize];
            let g0 = ((t0 as u16 + b1 as u16 + 1) >> 1) as u8;
            let g1 = ((t2 as u16 + b1 as u16 + 1) >> 1) as u8;
            (
                (r_bits | lut.g[g0 as usize] | lut.b[b0 as usize]) as u32,
                (r_bits | lut.g[g1 as usize] | lut.b[b2 as usize]) as u32,
            )
        }
        // GBRG: top=[G0, B0, G1], bot=[R0, G2, R1]
        _ => {
            let b_bits = lut.b[t1 as usize];
            let g0 = ((t0 as u16 + b1 as u16 + 1) >> 1) as u8;
            let g1 = ((t2 as u16 + b1 as u16 + 1) >> 1) as u8;
            (
                (lut.r[b0 as usize] | lut.g[g0 as usize] | b_bits) as u32,
                (lut.r[b2 as usize] | lut.g[g1 as usize] | b_bits) as u32,
            )
        }
    };
    let pair_le = p0 | (p1 << 16);
    if BIG_ENDIAN {
        swap_u16_pair(pair_le)
    } else {
        pair_le
    }
}

fn bayer8_full_rgb565_wb_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    row_pat: CfaOrder,
    lut: &Rgb565WbLut,
) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let bottom = &bottom[..width];
    let dst = &mut dst[..width * 2];

    if width == 1 {
        let px = quad_rgb565_wb_one(top[0], top[0], bottom[0], bottom[0], row_pat, lut);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst[0] = bytes[0];
        dst[1] = bytes[1];
        return;
    }

    let quads_aligned = (width / 4).saturating_sub(1);
    let done = quads_aligned * 4;
    if quads_aligned > 0 {
        let (top_chunks, _) = top.as_chunks::<4>();
        let (bot_chunks, _) = bottom.as_chunks::<4>();
        let (dst_octs, _) = dst[..done * 2].as_chunks_mut::<8>();

        for ((((d, t_a), t_b), b_a), b_b) in dst_octs
            .iter_mut()
            .zip(top_chunks)
            .zip(&top_chunks[1..])
            .zip(bot_chunks)
            .zip(&bot_chunks[1..])
        {
            let p01 = full_rgb565_wb_pair::<PATTERN, BIG_ENDIAN>(
                t_a[0], t_a[1], t_a[2], b_a[0], b_a[1], b_a[2], lut,
            );
            let p23 = full_rgb565_wb_pair::<PATTERN, BIG_ENDIAN>(
                t_a[2], t_a[3], t_b[0], b_a[2], b_a[3], b_b[0], lut,
            );
            let packed = (p01 as u64) | ((p23 as u64) << 32);
            *d = packed.to_le_bytes();
        }
    }

    let odd_pat = cfa_flip_h(row_pat);
    for x in done..width - 1 {
        let col_pat = if (x & 1) == 0 { row_pat } else { odd_pat };
        let px = quad_rgb565_wb_one(top[x], top[x + 1], bottom[x], bottom[x + 1], col_pat, lut);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst[x * 2] = bytes[0];
        dst[x * 2 + 1] = bytes[1];
    }
    dst[(width - 1) * 2] = dst[(width - 2) * 2];
    dst[(width - 1) * 2 + 1] = dst[(width - 2) * 2 + 1];
}

/// Full-resolution RAW8 Bayer → white-balanced little-endian `RGB565` (`FourCc::RGBP`), using a
/// precomputed [`Rgb565WbLut`] (zero multiplies/clamps per pixel, zero `unsafe`).
///
/// With unity gains (`[256, 256, 256]`), output matches [`bayer8_full_rgb565_le_row`] bit-for-bit.
pub fn bayer8_full_rgb565_le_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    row_odd: bool,
    lut: &Rgb565WbLut,
) {
    let row_pat = if row_odd {
        cfa_flip_v(pattern)
    } else {
        pattern
    };
    match row_pat {
        CfaOrder::Rggb => {
            bayer8_full_rgb565_wb_row_impl::<0, false>(top, bottom, dst, width, row_pat, lut)
        }
        CfaOrder::Bggr => {
            bayer8_full_rgb565_wb_row_impl::<1, false>(top, bottom, dst, width, row_pat, lut)
        }
        CfaOrder::Grbg => {
            bayer8_full_rgb565_wb_row_impl::<2, false>(top, bottom, dst, width, row_pat, lut)
        }
        CfaOrder::Gbrg => {
            bayer8_full_rgb565_wb_row_impl::<3, false>(top, bottom, dst, width, row_pat, lut)
        }
    }
}

/// Full-resolution RAW8 Bayer → white-balanced big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire
/// order), using a precomputed [`Rgb565WbLut`] (zero multiplies/clamps per pixel, zero `unsafe`).
///
/// With unity gains (`[256, 256, 256]`), output matches [`bayer8_full_rgb565_be_row`] bit-for-bit.
pub fn bayer8_full_rgb565_be_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    row_odd: bool,
    lut: &Rgb565WbLut,
) {
    let row_pat = if row_odd {
        cfa_flip_v(pattern)
    } else {
        pattern
    };
    match row_pat {
        CfaOrder::Rggb => {
            bayer8_full_rgb565_wb_row_impl::<0, true>(top, bottom, dst, width, row_pat, lut)
        }
        CfaOrder::Bggr => {
            bayer8_full_rgb565_wb_row_impl::<1, true>(top, bottom, dst, width, row_pat, lut)
        }
        CfaOrder::Grbg => {
            bayer8_full_rgb565_wb_row_impl::<2, true>(top, bottom, dst, width, row_pat, lut)
        }
        CfaOrder::Gbrg => {
            bayer8_full_rgb565_wb_row_impl::<3, true>(top, bottom, dst, width, row_pat, lut)
        }
    }
}

/// Row-band helper: full-resolution RAW8 Bayer → white-balanced little-endian `RGB565`
/// (`FourCc::RGBP`) over output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_rgb565_le_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_full_rgb565_le_wb_row(top, bot, out, width, pattern, (y0 & 1) != 0, lut);
    }
}

/// Row-band helper: full-resolution RAW8 Bayer → white-balanced big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) over output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_rgb565_be_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_full_rgb565_be_wb_row(top, bot, out, width, pattern, (y0 & 1) != 0, lut);
    }
}

#[inline(always)]
fn bayer8_full_rgb565_le_wb_aligned_row_impl<const PATTERN: u8>(
    top: &[u32],
    bottom: &[u32],
    dst: &mut [u32],
    words: usize,
    lut: &Rgb565WbLut,
) {
    if words == 0 {
        return;
    }
    let top = &top[..words];
    let bottom = &bottom[..words];
    let dst = &mut dst[..words * 2];

    let mut t_cur = top[0];
    let mut b_cur = bottom[0];
    for i in 0..words - 1 {
        let t_next = top[i + 1];
        let b_next = bottom[i + 1];

        let t0 = (t_cur & 0xFF) as u8;
        let t1 = ((t_cur >> 8) & 0xFF) as u8;
        let t2 = ((t_cur >> 16) & 0xFF) as u8;
        let t3 = (t_cur >> 24) as u8;
        let t4 = (t_next & 0xFF) as u8;

        let b0 = (b_cur & 0xFF) as u8;
        let b1 = ((b_cur >> 8) & 0xFF) as u8;
        let b2 = ((b_cur >> 16) & 0xFF) as u8;
        let b3 = (b_cur >> 24) as u8;
        let b4 = (b_next & 0xFF) as u8;

        dst[i * 2] = full_rgb565_wb_pair::<PATTERN, false>(t0, t1, t2, b0, b1, b2, lut);
        dst[i * 2 + 1] = full_rgb565_wb_pair::<PATTERN, false>(t2, t3, t4, b2, b3, b4, lut);

        t_cur = t_next;
        b_cur = b_next;
    }

    let last = words - 1;
    let t0 = (t_cur & 0xFF) as u8;
    let t1 = ((t_cur >> 8) & 0xFF) as u8;
    let t2 = ((t_cur >> 16) & 0xFF) as u8;
    let t3 = (t_cur >> 24) as u8;
    let b0 = (b_cur & 0xFF) as u8;
    let b1 = ((b_cur >> 8) & 0xFF) as u8;
    let b2 = ((b_cur >> 16) & 0xFF) as u8;
    let b3 = (b_cur >> 24) as u8;

    dst[last * 2] = full_rgb565_wb_pair::<PATTERN, false>(t0, t1, t2, b0, b1, b2, lut);
    let p_last = quad_rgb565_wb_one_const::<PATTERN>(t2, t3, b2, b3, lut) as u32;
    dst[last * 2 + 1] = p_last | (p_last << 16);
}

/// Aligned-`u32` 2px-packed full-resolution RAW8 Bayer → white-balanced little-endian `RGB565`
/// (`FourCc::RGBP`) over output rows `y_range`, using [`Rgb565WbLut`] with **100% aligned 32-bit
/// loads and stores** (2 aligned `u32` loads + 2 aligned `u32` stores per 4 pixels — zero split
/// byte loads/stores on 32-bit MCUs, zero `unsafe`, exact N-core band split parity).
///
/// - `src`: 4-byte-packed little-endian RAW8 Bayer rows (`src_stride_u32` in `u32` words,
///   `>= width / 4`).
/// - `dst_band`: 2-pixel-packed little-endian `RGB565` output rows (`dst_stride_u32` in `u32`
///   words, `>= width / 2`).
/// - `width`: full-resolution pixel width (must be a multiple of `4`).
///
/// Output matches [`bayer8_full_rgb565_le_wb_band`] bit-for-bit across all 4 CFA orders.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_rgb565_le_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (width & 3) == 0,
        "width {width} must be a multiple of 4 for aligned u32 full-res Bayer8 demosaic"
    );
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let words = width / 4;
    let dst_words = width / 2;
    assert!(
        src_stride_u32 >= words && dst_stride_u32 >= dst_words,
        "u32 strides ({src_stride_u32}, {dst_stride_u32}) too small for width {width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (height - 1) * src_stride_u32 + words,
        "src len {} too small for {}x{} u32 stride {}",
        src.len(),
        width,
        height,
        src_stride_u32
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride_u32 + dst_words,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    let start = y_range.start;
    let odd_pat = cfa_flip_v(pattern);
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride_u32..y0 * src_stride_u32 + words];
        let bot = &src[y1 * src_stride_u32..y1 * src_stride_u32 + words];
        let out =
            &mut dst_band[(y - start) * dst_stride_u32..(y - start) * dst_stride_u32 + dst_words];
        let row_pat = if (y0 & 1) != 0 { odd_pat } else { pattern };
        match row_pat {
            CfaOrder::Rggb => {
                bayer8_full_rgb565_le_wb_aligned_row_impl::<0>(top, bot, out, words, lut)
            }
            CfaOrder::Bggr => {
                bayer8_full_rgb565_le_wb_aligned_row_impl::<1>(top, bot, out, words, lut)
            }
            CfaOrder::Grbg => {
                bayer8_full_rgb565_le_wb_aligned_row_impl::<2>(top, bot, out, words, lut)
            }
            CfaOrder::Gbrg => {
                bayer8_full_rgb565_le_wb_aligned_row_impl::<3>(top, bot, out, words, lut)
            }
        }
    }
}

#[inline(always)]
fn bayer8_full_luma_and_rgb565_le_wb_aligned_row_impl<const PATTERN: u8>(
    top: &[u32],
    bottom: &[u32],
    dst_luma: &mut [u32],
    dst_rgb: &mut [u32],
    words: usize,
    lut: &Rgb565WbLut,
) {
    if words == 0 {
        return;
    }
    let top = &top[..words];
    let bottom = &bottom[..words];
    let dst_luma = &mut dst_luma[..words];
    let dst_rgb = &mut dst_rgb[..words * 2];

    let mut t_cur = top[0];
    let mut b_cur = bottom[0];
    for i in 0..words - 1 {
        let t_next = top[i + 1];
        let b_next = bottom[i + 1];

        let t_sh = (t_cur >> 8) | (t_next << 24);
        let b_sh = (b_cur >> 8) | (b_next << 24);
        dst_luma[i] = full_luma_quad_u32(t_cur, t_sh, b_cur, b_sh);

        let t0 = (t_cur & 0xFF) as u8;
        let t1 = ((t_cur >> 8) & 0xFF) as u8;
        let t2 = ((t_cur >> 16) & 0xFF) as u8;
        let t3 = (t_cur >> 24) as u8;
        let t4 = (t_next & 0xFF) as u8;

        let b0 = (b_cur & 0xFF) as u8;
        let b1 = ((b_cur >> 8) & 0xFF) as u8;
        let b2 = ((b_cur >> 16) & 0xFF) as u8;
        let b3 = (b_cur >> 24) as u8;
        let b4 = (b_next & 0xFF) as u8;

        dst_rgb[i * 2] = full_rgb565_wb_pair::<PATTERN, false>(t0, t1, t2, b0, b1, b2, lut);
        dst_rgb[i * 2 + 1] = full_rgb565_wb_pair::<PATTERN, false>(t2, t3, t4, b2, b3, b4, lut);

        t_cur = t_next;
        b_cur = b_next;
    }

    let last = words - 1;
    let luma3 = full_luma_quad_u32(t_cur, t_cur >> 8, b_cur, b_cur >> 8);
    dst_luma[last] = (luma3 & 0x00FF_FFFF) | ((luma3 & 0x00FF_0000) << 8);

    let t0 = (t_cur & 0xFF) as u8;
    let t1 = ((t_cur >> 8) & 0xFF) as u8;
    let t2 = ((t_cur >> 16) & 0xFF) as u8;
    let t3 = (t_cur >> 24) as u8;
    let b0 = (b_cur & 0xFF) as u8;
    let b1 = ((b_cur >> 8) & 0xFF) as u8;
    let b2 = ((b_cur >> 16) & 0xFF) as u8;
    let b3 = (b_cur >> 24) as u8;

    dst_rgb[last * 2] = full_rgb565_wb_pair::<PATTERN, false>(t0, t1, t2, b0, b1, b2, lut);
    let p_last = quad_rgb565_wb_one_const::<PATTERN>(t2, t3, b2, b3, lut) as u32;
    dst_rgb[last * 2 + 1] = p_last | (p_last << 16);
}

/// Single-pass aligned-`u32` full-resolution RAW8 Bayer → BOTH full-res `R8` luma (4 px per `u32`)
/// AND white-balanced little-endian `RGB565` (2 px per `u32`) over output rows `y_range`.
///
/// Reads each source `u32` word once with **100% aligned 32-bit loads and stores** (2 aligned `lw`,
/// 1 aligned luma `sw`, and 2 aligned RGB565 `sw` per 4 pixels — zero split byte stores on 32-bit
/// MCUs, zero `unsafe`, exact N-core band split parity).
///
/// Matches [`bayer8_full_luma_band`] + [`bayer8_full_rgb565_le_wb_band`] bit-for-bit across all 4
/// CFA orders.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_rgb565_le_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (width & 3) == 0,
        "width {width} must be a multiple of 4 for aligned u32 full-res dual Bayer8 demosaic"
    );
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let words = width / 4;
    let rgb_words = width / 2;
    assert!(
        src_stride_u32 >= words && luma_stride_u32 >= words && rgb565_stride_u32 >= rgb_words,
        "u32 strides ({src_stride_u32}, {luma_stride_u32}, {rgb565_stride_u32}) too small for width {width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (height - 1) * src_stride_u32 + words,
        "src len {} too small for {}x{} u32 stride {}",
        src.len(),
        width,
        height,
        src_stride_u32
    );
    assert!(
        dst_luma_band.len() >= (rows - 1) * luma_stride_u32 + words,
        "dst_luma_band len {} too small for {} rows",
        dst_luma_band.len(),
        rows
    );
    assert!(
        dst_rgb565_band.len() >= (rows - 1) * rgb565_stride_u32 + rgb_words,
        "dst_rgb565_band len {} too small for {} rows",
        dst_rgb565_band.len(),
        rows
    );

    let start = y_range.start;
    let odd_pat = cfa_flip_v(pattern);
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride_u32..y0 * src_stride_u32 + words];
        let bot = &src[y1 * src_stride_u32..y1 * src_stride_u32 + words];
        let out_l = &mut dst_luma_band
            [(y - start) * luma_stride_u32..(y - start) * luma_stride_u32 + words];
        let out_r = &mut dst_rgb565_band
            [(y - start) * rgb565_stride_u32..(y - start) * rgb565_stride_u32 + rgb_words];
        let row_pat = if (y0 & 1) != 0 { odd_pat } else { pattern };
        match row_pat {
            CfaOrder::Rggb => bayer8_full_luma_and_rgb565_le_wb_aligned_row_impl::<0>(
                top, bot, out_l, out_r, words, lut,
            ),
            CfaOrder::Bggr => bayer8_full_luma_and_rgb565_le_wb_aligned_row_impl::<1>(
                top, bot, out_l, out_r, words, lut,
            ),
            CfaOrder::Grbg => bayer8_full_luma_and_rgb565_le_wb_aligned_row_impl::<2>(
                top, bot, out_l, out_r, words, lut,
            ),
            CfaOrder::Gbrg => bayer8_full_luma_and_rgb565_le_wb_aligned_row_impl::<3>(
                top, bot, out_l, out_r, words, lut,
            ),
        }
    }
}

#[inline(always)]
fn quarter_rgb565_wb_one_u32<const PATTERN: u8>(
    w0: u32,
    w1: u32,
    w2: u32,
    w3: u32,
    lut: &Rgb565WbLut,
) -> u32 {
    // SWAR 4x4 Bayer block reduction: exact sum of 4 samples per Bayer phase (A, B, C, D).
    let even_lo = (w0 & 0x00FF_00FF) + (w2 & 0x00FF_00FF);
    let even_hi = ((w0 >> 8) & 0x00FF_00FF) + ((w2 >> 8) & 0x00FF_00FF);
    let odd_lo = (w1 & 0x00FF_00FF) + (w3 & 0x00FF_00FF);
    let odd_hi = ((w1 >> 8) & 0x00FF_00FF) + ((w3 >> 8) & 0x00FF_00FF);

    let sa = (even_lo & 0xFFFF) + (even_lo >> 16);
    let sb = (even_hi & 0xFFFF) + (even_hi >> 16);
    let sc = (odd_lo & 0xFFFF) + (odd_lo >> 16);
    let sd = (odd_hi & 0xFFFF) + (odd_hi >> 16);

    let (r, g, b) = match PATTERN {
        0 => ((sa + 2) >> 2, (sb + sc + 4) >> 3, (sd + 2) >> 2), // RGGB
        1 => ((sd + 2) >> 2, (sb + sc + 4) >> 3, (sa + 2) >> 2), // BGGR
        2 => ((sb + 2) >> 2, (sa + sd + 4) >> 3, (sc + 2) >> 2), // GRBG
        _ => ((sc + 2) >> 2, (sa + sd + 4) >> 3, (sb + 2) >> 2), // GBRG
    };
    (lut.r[r as usize] | lut.g[g as usize] | lut.b[b as usize]) as u32
}

#[inline(always)]
fn bayer8_quarter_rgb565_wb_row_u32_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    r0: &[u32],
    r1: &[u32],
    r2: &[u32],
    r3: &[u32],
    dst: &mut [u32],
    pairs: usize,
    lut: &Rgb565WbLut,
) {
    let words = pairs * 2;
    let r0 = &r0[..words];
    let r1 = &r1[..words];
    let r2 = &r2[..words];
    let r3 = &r3[..words];
    for (i, d) in dst[..pairs].iter_mut().enumerate() {
        let k0 = i * 2;
        let k1 = k0 + 1;
        let p0 = quarter_rgb565_wb_one_u32::<PATTERN>(r0[k0], r1[k0], r2[k0], r3[k0], lut);
        let p1 = quarter_rgb565_wb_one_u32::<PATTERN>(r0[k1], r1[k1], r2[k1], r3[k1], lut);
        let pair_le = p0 | (p1 << 16);
        *d = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_quarter_rgb565_wb_band_u32_impl<const BIG_ENDIAN: bool>(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (dst_width & 1) == 0,
        "dst_width {dst_width} must be even for aligned u32 quarter-res Bayer8 demosaic"
    );
    if y_range.is_empty() || dst_width == 0 {
        return;
    }
    let pairs = dst_width / 2;
    let src_words = dst_width; // 1 u32 = 4 Bayer cols = 1 quarter-res output pixel
    assert!(
        src_stride_u32 >= src_words && dst_stride_u32 >= pairs,
        "u32 strides ({src_stride_u32}, {dst_stride_u32}) too small for dst_width {dst_width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (4 * y_range.end - 1) * src_stride_u32 + src_words,
        "src len {} too small for quarter-res y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride_u32 + pairs,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    let start = y_range.start;
    for y in y_range {
        let base = 4 * y;
        let r0 = &src[base * src_stride_u32..base * src_stride_u32 + src_words];
        let r1 = &src[(base + 1) * src_stride_u32..(base + 1) * src_stride_u32 + src_words];
        let r2 = &src[(base + 2) * src_stride_u32..(base + 2) * src_stride_u32 + src_words];
        let r3 = &src[(base + 3) * src_stride_u32..(base + 3) * src_stride_u32 + src_words];
        let out = &mut dst_band[(y - start) * dst_stride_u32..(y - start) * dst_stride_u32 + pairs];
        match pattern {
            CfaOrder::Rggb => bayer8_quarter_rgb565_wb_row_u32_impl::<0, BIG_ENDIAN>(
                r0, r1, r2, r3, out, pairs, lut,
            ),
            CfaOrder::Bggr => bayer8_quarter_rgb565_wb_row_u32_impl::<1, BIG_ENDIAN>(
                r0, r1, r2, r3, out, pairs, lut,
            ),
            CfaOrder::Grbg => bayer8_quarter_rgb565_wb_row_u32_impl::<2, BIG_ENDIAN>(
                r0, r1, r2, r3, out, pairs, lut,
            ),
            CfaOrder::Gbrg => bayer8_quarter_rgb565_wb_row_u32_impl::<3, BIG_ENDIAN>(
                r0, r1, r2, r3, out, pairs, lut,
            ),
        }
    }
}

/// Aligned-`u32` 4×4 quarter-resolution RAW8 Bayer → white-balanced little-endian `RGB565`
/// (`FourCc::RGBP`) over quarter-res output rows `y_range` (e.g. `1920×1080 → 480×270` or
/// `1280×720 → 320×180`).
///
/// Averages all 4 R, 8 G, and 4 B samples inside every 4×4 Bayer cell in pure SWAR registers and
/// emits 2 packed RGB565 pixels per aligned 32-bit store (16× fewer output writes and LUT lookups
/// than full-res demosaic, zero `sb` byte stores, zero `unsafe`, exact N-core band split parity).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quarter_rgb565_le_wb_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quarter_rgb565_wb_band_u32_impl::<false>(
        src,
        src_stride_u32,
        dst_band,
        dst_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

/// Aligned-`u32` 4×4 quarter-resolution RAW8 Bayer → white-balanced big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) over quarter-res output rows `y_range`.
///
/// Averages all 4 R, 8 G, and 4 B samples inside every 4×4 Bayer cell in pure SWAR registers and
/// emits 2 packed RGB565 pixels per aligned 32-bit store (zero `sb` byte stores, zero `unsafe`,
/// exact N-core band split parity).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quarter_rgb565_be_wb_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quarter_rgb565_wb_band_u32_impl::<true>(
        src,
        src_stride_u32,
        dst_band,
        dst_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

#[inline(always)]
fn quarter_luma_and_rgb565_wb_one_u32<const PATTERN: u8>(
    w0: u32,
    w1: u32,
    w2: u32,
    w3: u32,
    lut: &Rgb565WbLut,
) -> (u32, u32) {
    let even_lo = (w0 & 0x00FF_00FF) + (w2 & 0x00FF_00FF);
    let even_hi = ((w0 >> 8) & 0x00FF_00FF) + ((w2 >> 8) & 0x00FF_00FF);
    let odd_lo = (w1 & 0x00FF_00FF) + (w3 & 0x00FF_00FF);
    let odd_hi = ((w1 >> 8) & 0x00FF_00FF) + ((w3 >> 8) & 0x00FF_00FF);

    let sa = (even_lo & 0xFFFF) + (even_lo >> 16);
    let sb = (even_hi & 0xFFFF) + (even_hi >> 16);
    let sc = (odd_lo & 0xFFFF) + (odd_lo >> 16);
    let sd = (odd_hi & 0xFFFF) + (odd_hi >> 16);

    let luma = (sa + sb + sc + sd + 8) >> 4;
    let (r, g, b) = match PATTERN {
        0 => ((sa + 2) >> 2, (sb + sc + 4) >> 3, (sd + 2) >> 2),
        1 => ((sd + 2) >> 2, (sb + sc + 4) >> 3, (sa + 2) >> 2),
        2 => ((sb + 2) >> 2, (sa + sd + 4) >> 3, (sc + 2) >> 2),
        _ => ((sc + 2) >> 2, (sa + sd + 4) >> 3, (sb + 2) >> 2),
    };
    let rgb = (lut.r[r as usize] | lut.g[g as usize] | lut.b[b as usize]) as u32;
    (luma, rgb)
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_quarter_luma_and_rgb565_wb_row_u32_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    r0: &[u32],
    r1: &[u32],
    r2: &[u32],
    r3: &[u32],
    dst_luma: &mut [u32],
    dst_rgb: &mut [u32],
    quads: usize,
    lut: &Rgb565WbLut,
) {
    let src_words = quads * 4;
    let r0 = &r0[..src_words];
    let r1 = &r1[..src_words];
    let r2 = &r2[..src_words];
    let r3 = &r3[..src_words];
    let dst_rgb = &mut dst_rgb[..quads * 2];

    for (g, dl) in dst_luma[..quads].iter_mut().enumerate() {
        let k = g * 4;
        let (y0, p0) =
            quarter_luma_and_rgb565_wb_one_u32::<PATTERN>(r0[k], r1[k], r2[k], r3[k], lut);
        let (y1, p1) = quarter_luma_and_rgb565_wb_one_u32::<PATTERN>(
            r0[k + 1],
            r1[k + 1],
            r2[k + 1],
            r3[k + 1],
            lut,
        );
        let (y2, p2) = quarter_luma_and_rgb565_wb_one_u32::<PATTERN>(
            r0[k + 2],
            r1[k + 2],
            r2[k + 2],
            r3[k + 2],
            lut,
        );
        let (y3, p3) = quarter_luma_and_rgb565_wb_one_u32::<PATTERN>(
            r0[k + 3],
            r1[k + 3],
            r2[k + 3],
            r3[k + 3],
            lut,
        );

        *dl = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
        let mut pair0 = p0 | (p1 << 16);
        let mut pair1 = p2 | (p3 << 16);
        if BIG_ENDIAN {
            pair0 = swap_u16_pair(pair0);
            pair1 = swap_u16_pair(pair1);
        }
        let d = g * 2;
        dst_rgb[d] = pair0;
        dst_rgb[d + 1] = pair1;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_quarter_luma_and_rgb565_wb_aligned_band_impl<const BIG_ENDIAN: bool>(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (dst_width & 3) == 0,
        "dst_width {dst_width} must be a multiple of 4 for aligned u32 quarter-res dual demosaic"
    );
    if y_range.is_empty() || dst_width == 0 {
        return;
    }
    let quads = dst_width / 4;
    let pairs = dst_width / 2;
    let src_words = dst_width;
    assert!(
        src_stride_u32 >= src_words && luma_stride_u32 >= quads && rgb565_stride_u32 >= pairs,
        "u32 strides ({src_stride_u32}, {luma_stride_u32}, {rgb565_stride_u32}) too small for dst_width {dst_width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (4 * y_range.end - 1) * src_stride_u32 + src_words,
        "src len {} too small for quarter-res y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_luma_band.len() >= (rows - 1) * luma_stride_u32 + quads,
        "dst_luma_band len {} too small for {} rows",
        dst_luma_band.len(),
        rows
    );
    assert!(
        dst_rgb565_band.len() >= (rows - 1) * rgb565_stride_u32 + pairs,
        "dst_rgb565_band len {} too small for {} rows",
        dst_rgb565_band.len(),
        rows
    );

    let start = y_range.start;
    for y in y_range {
        let base = 4 * y;
        let r0 = &src[base * src_stride_u32..base * src_stride_u32 + src_words];
        let r1 = &src[(base + 1) * src_stride_u32..(base + 1) * src_stride_u32 + src_words];
        let r2 = &src[(base + 2) * src_stride_u32..(base + 2) * src_stride_u32 + src_words];
        let r3 = &src[(base + 3) * src_stride_u32..(base + 3) * src_stride_u32 + src_words];
        let out_l = &mut dst_luma_band
            [(y - start) * luma_stride_u32..(y - start) * luma_stride_u32 + quads];
        let out_r = &mut dst_rgb565_band
            [(y - start) * rgb565_stride_u32..(y - start) * rgb565_stride_u32 + pairs];
        match pattern {
            CfaOrder::Rggb => bayer8_quarter_luma_and_rgb565_wb_row_u32_impl::<0, BIG_ENDIAN>(
                r0, r1, r2, r3, out_l, out_r, quads, lut,
            ),
            CfaOrder::Bggr => bayer8_quarter_luma_and_rgb565_wb_row_u32_impl::<1, BIG_ENDIAN>(
                r0, r1, r2, r3, out_l, out_r, quads, lut,
            ),
            CfaOrder::Grbg => bayer8_quarter_luma_and_rgb565_wb_row_u32_impl::<2, BIG_ENDIAN>(
                r0, r1, r2, r3, out_l, out_r, quads, lut,
            ),
            CfaOrder::Gbrg => bayer8_quarter_luma_and_rgb565_wb_row_u32_impl::<3, BIG_ENDIAN>(
                r0, r1, r2, r3, out_l, out_r, quads, lut,
            ),
        }
    }
}

/// Single-pass aligned-`u32` 4×4 quarter-resolution RAW8 Bayer → BOTH quarter-res `R8` luma
/// (`4 px / u32`) AND white-balanced little-endian `RGB565` (`2 px / u32`) over quarter-res output
/// rows `y_range` (e.g. `1920×1080 → 480×270` or `1280×720 → 320×180`).
///
/// Reuses the 4×4 SWAR phase sums for both luma and RGB565 with **100% aligned 32-bit loads and
/// stores** (`sb = 0`, zero `unsafe`, exact N-core band split parity). Matches
/// [`bayer8_to_r8_quarter_band`] + [`bayer8_quarter_rgb565_le_wb_band`] bit-for-bit.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quarter_luma_and_rgb565_le_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quarter_luma_and_rgb565_wb_aligned_band_impl::<false>(
        src,
        src_stride_u32,
        dst_luma_band,
        luma_stride_u32,
        dst_rgb565_band,
        rgb565_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

/// Single-pass aligned-`u32` 4×4 quarter-resolution RAW8 Bayer → BOTH quarter-res `R8` luma
/// (`4 px / u32`) AND white-balanced big-endian `RGB565` (`2 px / u32`, SPI LCD wire order) over
/// quarter-res output rows `y_range` (`sb = 0`, zero `unsafe`, exact N-core band split parity).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quarter_luma_and_rgb565_be_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quarter_luma_and_rgb565_wb_aligned_band_impl::<true>(
        src,
        src_stride_u32,
        dst_luma_band,
        luma_stride_u32,
        dst_rgb565_band,
        rgb565_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

#[inline(always)]
fn bayer8_quad2x2_rgb565_wb_row_pair_u32_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u32],
    bottom: &[u32],
    dst_even: &mut [u32],
    dst_odd: &mut [u32],
    words: usize,
    lut: &Rgb565WbLut,
) {
    let top = &top[..words];
    let bottom = &bottom[..words];
    let dst_even = &mut dst_even[..words * 2];
    let dst_odd = &mut dst_odd[..words * 2];

    for i in 0..words {
        let t = top[i];
        let b = bottom[i];
        let p0 = quad_rgb565_wb_one_const::<PATTERN>(
            (t & 0xFF) as u8,
            ((t >> 8) & 0xFF) as u8,
            (b & 0xFF) as u8,
            ((b >> 8) & 0xFF) as u8,
            lut,
        ) as u32;
        let p1 = quad_rgb565_wb_one_const::<PATTERN>(
            ((t >> 16) & 0xFF) as u8,
            (t >> 24) as u8,
            ((b >> 16) & 0xFF) as u8,
            (b >> 24) as u8,
            lut,
        ) as u32;
        let mut w0 = p0 | (p0 << 16);
        let mut w1 = p1 | (p1 << 16);
        if BIG_ENDIAN {
            w0 = swap_u16_pair(w0);
            w1 = swap_u16_pair(w1);
        }
        let d0 = i * 2;
        let d1 = d0 + 1;
        dst_even[d0] = w0;
        dst_even[d1] = w1;
        dst_odd[d0] = w0;
        dst_odd[d1] = w1;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_quad2x2_rgb565_wb_aligned_band_impl<const BIG_ENDIAN: bool>(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (width & 3) == 0,
        "width {width} must be a multiple of 4 for aligned u32 2x2-replicated Bayer8 demosaic"
    );
    assert!(
        (y_range.start & 1) == 0 && (y_range.end & 1) == 0,
        "y_range {:?} must start and end on even row boundaries for 2x2 Bayer cell replication",
        y_range
    );
    if y_range.is_empty() || width == 0 {
        return;
    }
    let words = width / 4;
    let dst_words = width / 2;
    assert!(
        src_stride_u32 >= words && dst_stride_u32 >= dst_words,
        "u32 strides ({src_stride_u32}, {dst_stride_u32}) too small for width {width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (y_range.end - 1) * src_stride_u32 + words,
        "src len {} too small for y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride_u32 + dst_words,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    let start = y_range.start;
    let mut y = y_range.start;
    while y < y_range.end {
        let top = &src[y * src_stride_u32..y * src_stride_u32 + words];
        let bot = &src[(y + 1) * src_stride_u32..(y + 1) * src_stride_u32 + words];
        let out_off = (y - start) * dst_stride_u32;
        let pair_slice = &mut dst_band[out_off..out_off + dst_stride_u32 + dst_words];
        let (dst_even, dst_odd) = pair_slice.split_at_mut(dst_stride_u32);
        match pattern {
            CfaOrder::Rggb => bayer8_quad2x2_rgb565_wb_row_pair_u32_impl::<0, BIG_ENDIAN>(
                top, bot, dst_even, dst_odd, words, lut,
            ),
            CfaOrder::Bggr => bayer8_quad2x2_rgb565_wb_row_pair_u32_impl::<1, BIG_ENDIAN>(
                top, bot, dst_even, dst_odd, words, lut,
            ),
            CfaOrder::Grbg => bayer8_quad2x2_rgb565_wb_row_pair_u32_impl::<2, BIG_ENDIAN>(
                top, bot, dst_even, dst_odd, words, lut,
            ),
            CfaOrder::Gbrg => bayer8_quad2x2_rgb565_wb_row_pair_u32_impl::<3, BIG_ENDIAN>(
                top, bot, dst_even, dst_odd, words, lut,
            ),
        }
        y += 2;
    }
}

/// Aligned-`u32` 2×2-replicated full-size preview demosaic: computes 1 white-balanced LE `RGB565`
/// pixel per 2×2 RAW8 Bayer cell (**4× fewer LUT lookups than full-res demosaic**) and writes a
/// packed identical pair `px | (px << 16)` to BOTH even and odd destination rows using **100%
/// aligned 32-bit loads and stores** (`sb = 0`, zero framebuffer readback, zero `unsafe`).
///
/// - `width` must be a multiple of `4`; `y_range` specifies even-aligned full-res output rows
///   (e.g. `0..720`, or N-core split `0..360` and `360..720`).
/// - Every 2×2 output block equals the corresponding pixel from [`bayer8_half_rgb565_le_wb_band`].
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad2x2_rgb565_le_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quad2x2_rgb565_wb_aligned_band_impl::<false>(
        src,
        src_stride_u32,
        dst_band,
        dst_stride_u32,
        width,
        pattern,
        lut,
        y_range,
    );
}

/// Aligned-`u32` 2×2-replicated full-size preview demosaic into big-endian `RGB565` (SPI LCD wire
/// order), writing a packed identical pair to BOTH even and odd destination rows with **100%
/// aligned 32-bit loads and stores** (`sb = 0`, 4× fewer LUT lookups, exact N-core band parity).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad2x2_rgb565_be_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quad2x2_rgb565_wb_aligned_band_impl::<true>(
        src,
        src_stride_u32,
        dst_band,
        dst_stride_u32,
        width,
        pattern,
        lut,
        y_range,
    );
}

#[inline(always)]
fn bayer8_quad2x2_rgb565_and_half_luma_row_pair_u32_impl<
    const PATTERN: u8,
    const BIG_ENDIAN: bool,
>(
    top: &[u32],
    bottom: &[u32],
    dst_luma: &mut [u32],
    dst_even: &mut [u32],
    dst_odd: &mut [u32],
    groups: usize,
    lut: &Rgb565WbLut,
) {
    let words = groups * 2;
    let top = &top[..words];
    let bottom = &bottom[..words];
    let dst_luma = &mut dst_luma[..groups];
    let dst_even = &mut dst_even[..words * 2];
    let dst_odd = &mut dst_odd[..words * 2];

    for (g, dl) in dst_luma.iter_mut().enumerate() {
        let i0 = g * 2;
        let i1 = i0 + 1;
        let ta = top[i0];
        let tb = top[i1];
        let ba = bottom[i0];
        let bb = bottom[i1];

        let la = quad_luma_pair_u32(ta, ba) & 0xFFFF;
        let lb = quad_luma_pair_u32(tb, bb);
        *dl = la | (lb << 16);

        let p0 = quad_rgb565_wb_one_const::<PATTERN>(
            (ta & 0xFF) as u8,
            ((ta >> 8) & 0xFF) as u8,
            (ba & 0xFF) as u8,
            ((ba >> 8) & 0xFF) as u8,
            lut,
        ) as u32;
        let p1 = quad_rgb565_wb_one_const::<PATTERN>(
            ((ta >> 16) & 0xFF) as u8,
            (ta >> 24) as u8,
            ((ba >> 16) & 0xFF) as u8,
            (ba >> 24) as u8,
            lut,
        ) as u32;
        let p2 = quad_rgb565_wb_one_const::<PATTERN>(
            (tb & 0xFF) as u8,
            ((tb >> 8) & 0xFF) as u8,
            (bb & 0xFF) as u8,
            ((bb >> 8) & 0xFF) as u8,
            lut,
        ) as u32;
        let p3 = quad_rgb565_wb_one_const::<PATTERN>(
            ((tb >> 16) & 0xFF) as u8,
            (tb >> 24) as u8,
            ((bb >> 16) & 0xFF) as u8,
            (bb >> 24) as u8,
            lut,
        ) as u32;

        let mut w0 = p0 | (p0 << 16);
        let mut w1 = p1 | (p1 << 16);
        let mut w2 = p2 | (p2 << 16);
        let mut w3 = p3 | (p3 << 16);
        if BIG_ENDIAN {
            w0 = swap_u16_pair(w0);
            w1 = swap_u16_pair(w1);
            w2 = swap_u16_pair(w2);
            w3 = swap_u16_pair(w3);
        }

        let d = g * 4;
        dst_even[d] = w0;
        dst_even[d + 1] = w1;
        dst_even[d + 2] = w2;
        dst_even[d + 3] = w3;
        dst_odd[d] = w0;
        dst_odd[d + 1] = w1;
        dst_odd[d + 2] = w2;
        dst_odd[d + 3] = w3;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_quad2x2_rgb565_and_half_luma_wb_aligned_band_impl<const BIG_ENDIAN: bool>(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (width & 7) == 0,
        "width {width} must be a multiple of 8 for aligned u32 fused quad2x2 + half-luma demosaic"
    );
    assert!(
        (y_range.start & 1) == 0 && (y_range.end & 1) == 0,
        "y_range {:?} must start and end on even row boundaries",
        y_range
    );
    if y_range.is_empty() || width == 0 {
        return;
    }
    let groups = width / 8;
    let words = width / 4;
    let rgb_words = width / 2;
    assert!(
        src_stride_u32 >= words && luma_stride_u32 >= groups && rgb565_stride_u32 >= rgb_words,
        "u32 strides ({src_stride_u32}, {luma_stride_u32}, {rgb565_stride_u32}) too small for width {width}"
    );
    let rows = y_range.end - y_range.start;
    let half_rows = rows / 2;
    assert!(
        src.len() >= (y_range.end - 1) * src_stride_u32 + words,
        "src len {} too small for y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_luma_band.len() >= (half_rows - 1) * luma_stride_u32 + groups,
        "dst_luma_band len {} too small for {} half-res rows",
        dst_luma_band.len(),
        half_rows
    );
    assert!(
        dst_rgb565_band.len() >= (rows - 1) * rgb565_stride_u32 + rgb_words,
        "dst_rgb565_band len {} too small for {} full-res rows",
        dst_rgb565_band.len(),
        rows
    );

    let start = y_range.start;
    let mut y = y_range.start;
    while y < y_range.end {
        let top = &src[y * src_stride_u32..y * src_stride_u32 + words];
        let bot = &src[(y + 1) * src_stride_u32..(y + 1) * src_stride_u32 + words];
        let ly = (y - start) / 2;
        let out_l = &mut dst_luma_band[ly * luma_stride_u32..ly * luma_stride_u32 + groups];
        let rgb_off = (y - start) * rgb565_stride_u32;
        let pair_slice = &mut dst_rgb565_band[rgb_off..rgb_off + rgb565_stride_u32 + rgb_words];
        let (dst_even, dst_odd) = pair_slice.split_at_mut(rgb565_stride_u32);
        match pattern {
            CfaOrder::Rggb => {
                bayer8_quad2x2_rgb565_and_half_luma_row_pair_u32_impl::<0, BIG_ENDIAN>(
                    top, bot, out_l, dst_even, dst_odd, groups, lut,
                )
            }
            CfaOrder::Bggr => {
                bayer8_quad2x2_rgb565_and_half_luma_row_pair_u32_impl::<1, BIG_ENDIAN>(
                    top, bot, out_l, dst_even, dst_odd, groups, lut,
                )
            }
            CfaOrder::Grbg => {
                bayer8_quad2x2_rgb565_and_half_luma_row_pair_u32_impl::<2, BIG_ENDIAN>(
                    top, bot, out_l, dst_even, dst_odd, groups, lut,
                )
            }
            CfaOrder::Gbrg => {
                bayer8_quad2x2_rgb565_and_half_luma_row_pair_u32_impl::<3, BIG_ENDIAN>(
                    top, bot, out_l, dst_even, dst_odd, groups, lut,
                )
            }
        }
        y += 2;
    }
}

/// Fused single-pass aligned-`u32` RAW8 Bayer → BOTH 2×2-replicated full-viewport white-balanced
/// LE `RGB565` AND half-resolution `R8` luma (`4 px / u32`), reading the raw Bayer8 buffer ONCE
/// with **100% aligned 32-bit loads and stores** (`sb = 0`, 4× fewer LUT lookups than full-res,
/// zero framebuffer readback, zero `unsafe`, exact even-row N-core band split parity).
///
/// - `width` must be a multiple of `8`; `y_range` specifies even-aligned full-res rows (`0..h`).
/// - Output matches [`bayer8_quad2x2_rgb565_le_wb_aligned_band`] +
///   [`bayer8_half_luma_and_rgb565_le_wb_band`] luma bit-for-bit across all 4 CFA orders.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad2x2_rgb565_and_half_luma_le_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quad2x2_rgb565_and_half_luma_wb_aligned_band_impl::<false>(
        src,
        src_stride_u32,
        dst_luma_band,
        luma_stride_u32,
        dst_rgb565_band,
        rgb565_stride_u32,
        width,
        pattern,
        lut,
        y_range,
    );
}

/// Fused single-pass aligned-`u32` RAW8 Bayer → BOTH 2×2-replicated full-viewport white-balanced
/// BE `RGB565` (SPI LCD wire order) AND half-resolution `R8` luma (`4 px / u32`), reading the raw
/// Bayer8 buffer ONCE (`sb = 0`, zero `unsafe`, exact even-row N-core band split parity).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad2x2_rgb565_and_half_luma_be_wb_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_quad2x2_rgb565_and_half_luma_wb_aligned_band_impl::<true>(
        src,
        src_stride_u32,
        dst_luma_band,
        luma_stride_u32,
        dst_rgb565_band,
        rgb565_stride_u32,
        width,
        pattern,
        lut,
        y_range,
    );
}

#[inline(always)]
fn bayer8_half_rgb565_wb_row_u32_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u32],
    bottom: &[u32],
    dst: &mut [u32],
    pairs: usize,
    lut: &Rgb565WbLut,
) {
    for ((d, &t), &b) in dst[..pairs]
        .iter_mut()
        .zip(&top[..pairs])
        .zip(&bottom[..pairs])
    {
        let p0 = quad_rgb565_wb_one_const::<PATTERN>(
            (t & 0xFF) as u8,
            ((t >> 8) & 0xFF) as u8,
            (b & 0xFF) as u8,
            ((b >> 8) & 0xFF) as u8,
            lut,
        ) as u32;
        let p1 = quad_rgb565_wb_one_const::<PATTERN>(
            ((t >> 16) & 0xFF) as u8,
            (t >> 24) as u8,
            ((b >> 16) & 0xFF) as u8,
            (b >> 24) as u8,
            lut,
        ) as u32;
        let pair_le = p0 | (p1 << 16);
        *d = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_half_rgb565_wb_band_u32_impl<const BIG_ENDIAN: bool>(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (dst_width & 1) == 0,
        "dst_width {dst_width} must be even for aligned u32 half-res Bayer8 demosaic"
    );
    if y_range.is_empty() || dst_width == 0 {
        return;
    }
    let pairs = dst_width / 2;
    assert!(
        src_stride_u32 >= pairs && dst_stride_u32 >= pairs,
        "u32 strides ({src_stride_u32}, {dst_stride_u32}) smaller than dst_width / 2 ({pairs})"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (2 * y_range.end - 1) * src_stride_u32 + pairs,
        "src len {} too small for half-res y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride_u32 + pairs,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride_u32..(2 * y) * src_stride_u32 + pairs];
        let bot = &src[(2 * y + 1) * src_stride_u32..(2 * y + 1) * src_stride_u32 + pairs];
        let out = &mut dst_band[(y - start) * dst_stride_u32..(y - start) * dst_stride_u32 + pairs];
        match pattern {
            CfaOrder::Rggb => {
                bayer8_half_rgb565_wb_row_u32_impl::<0, BIG_ENDIAN>(top, bot, out, pairs, lut)
            }
            CfaOrder::Bggr => {
                bayer8_half_rgb565_wb_row_u32_impl::<1, BIG_ENDIAN>(top, bot, out, pairs, lut)
            }
            CfaOrder::Grbg => {
                bayer8_half_rgb565_wb_row_u32_impl::<2, BIG_ENDIAN>(top, bot, out, pairs, lut)
            }
            CfaOrder::Gbrg => {
                bayer8_half_rgb565_wb_row_u32_impl::<3, BIG_ENDIAN>(top, bot, out, pairs, lut)
            }
        }
    }
}

/// Aligned-`u32` 2px-SWAR half-resolution (2×2 cell → 1 pixel) RAW8 Bayer → white-balanced
/// little-endian `RGB565` (`FourCc::RGBP`) over half-res output rows `y_range`.
///
/// Performs 2 aligned 32-bit loads and 1 aligned 32-bit store per 2 output pixels (4× fewer output
/// writes and LUT lookups than full-res demosaic), zero `unsafe`, exact N-core band split parity.
/// Output matches [`bayer8_quad_rgb565_le_wb_band`] bit-for-bit.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_half_rgb565_le_wb_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_half_rgb565_wb_band_u32_impl::<false>(
        src,
        src_stride_u32,
        dst_band,
        dst_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

/// Aligned-`u32` 2px-SWAR half-resolution (2×2 cell → 1 pixel) RAW8 Bayer → white-balanced
/// big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) over half-res output rows `y_range`.
///
/// Performs 2 aligned 32-bit loads and 1 aligned 32-bit store per 2 output pixels, zero `unsafe`,
/// exact N-core band split parity. Output matches [`bayer8_quad_rgb565_be_wb_band`] bit-for-bit.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_half_rgb565_be_wb_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_half_rgb565_wb_band_u32_impl::<true>(
        src,
        src_stride_u32,
        dst_band,
        dst_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

#[inline(always)]
fn bayer8_half_luma_and_rgb565_wb_row_u32_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u32],
    bottom: &[u32],
    dst_luma: &mut [u32],
    dst_rgb: &mut [u32],
    quads: usize,
    lut: &Rgb565WbLut,
) {
    let pairs = quads * 2;
    let top = &top[..pairs];
    let bottom = &bottom[..pairs];
    let dst_luma = &mut dst_luma[..quads];
    let dst_rgb = &mut dst_rgb[..pairs];

    for (g, dl) in dst_luma.iter_mut().enumerate() {
        let i0 = g * 2;
        let i1 = i0 + 1;
        let ta = top[i0];
        let tb = top[i1];
        let ba = bottom[i0];
        let bb = bottom[i1];

        let la = quad_luma_pair_u32(ta, ba) & 0xFFFF;
        let lb = quad_luma_pair_u32(tb, bb);
        *dl = la | (lb << 16);

        let p0 = quad_rgb565_wb_one_const::<PATTERN>(
            (ta & 0xFF) as u8,
            ((ta >> 8) & 0xFF) as u8,
            (ba & 0xFF) as u8,
            ((ba >> 8) & 0xFF) as u8,
            lut,
        ) as u32;
        let p1 = quad_rgb565_wb_one_const::<PATTERN>(
            ((ta >> 16) & 0xFF) as u8,
            (ta >> 24) as u8,
            ((ba >> 16) & 0xFF) as u8,
            (ba >> 24) as u8,
            lut,
        ) as u32;
        let pair0 = p0 | (p1 << 16);

        let p2 = quad_rgb565_wb_one_const::<PATTERN>(
            (tb & 0xFF) as u8,
            ((tb >> 8) & 0xFF) as u8,
            (bb & 0xFF) as u8,
            ((bb >> 8) & 0xFF) as u8,
            lut,
        ) as u32;
        let p3 = quad_rgb565_wb_one_const::<PATTERN>(
            ((tb >> 16) & 0xFF) as u8,
            (tb >> 24) as u8,
            ((bb >> 16) & 0xFF) as u8,
            (bb >> 24) as u8,
            lut,
        ) as u32;
        let pair1 = p2 | (p3 << 16);

        if BIG_ENDIAN {
            dst_rgb[i0] = swap_u16_pair(pair0);
            dst_rgb[i1] = swap_u16_pair(pair1);
        } else {
            dst_rgb[i0] = pair0;
            dst_rgb[i1] = pair1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_half_luma_and_rgb565_wb_band_u32_impl<const BIG_ENDIAN: bool>(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        (dst_width & 3) == 0,
        "dst_width {dst_width} must be a multiple of 4 for aligned u32 half-res dual demosaic"
    );
    if y_range.is_empty() || dst_width == 0 {
        return;
    }
    let quads = dst_width / 4;
    let pairs = dst_width / 2;
    assert!(
        src_stride_u32 >= pairs && luma_stride_u32 >= quads && rgb565_stride_u32 >= pairs,
        "u32 strides ({src_stride_u32}, {luma_stride_u32}, {rgb565_stride_u32}) too small for dst_width {dst_width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (2 * y_range.end - 1) * src_stride_u32 + pairs,
        "src len {} too small for half-res y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_luma_band.len() >= (rows - 1) * luma_stride_u32 + quads,
        "dst_luma_band len {} too small for {} rows",
        dst_luma_band.len(),
        rows
    );
    assert!(
        dst_rgb565_band.len() >= (rows - 1) * rgb565_stride_u32 + pairs,
        "dst_rgb565_band len {} too small for {} rows",
        dst_rgb565_band.len(),
        rows
    );

    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride_u32..(2 * y) * src_stride_u32 + pairs];
        let bot = &src[(2 * y + 1) * src_stride_u32..(2 * y + 1) * src_stride_u32 + pairs];
        let out_l = &mut dst_luma_band
            [(y - start) * luma_stride_u32..(y - start) * luma_stride_u32 + quads];
        let out_r = &mut dst_rgb565_band
            [(y - start) * rgb565_stride_u32..(y - start) * rgb565_stride_u32 + pairs];
        match pattern {
            CfaOrder::Rggb => bayer8_half_luma_and_rgb565_wb_row_u32_impl::<0, BIG_ENDIAN>(
                top, bot, out_l, out_r, quads, lut,
            ),
            CfaOrder::Bggr => bayer8_half_luma_and_rgb565_wb_row_u32_impl::<1, BIG_ENDIAN>(
                top, bot, out_l, out_r, quads, lut,
            ),
            CfaOrder::Grbg => bayer8_half_luma_and_rgb565_wb_row_u32_impl::<2, BIG_ENDIAN>(
                top, bot, out_l, out_r, quads, lut,
            ),
            CfaOrder::Gbrg => bayer8_half_luma_and_rgb565_wb_row_u32_impl::<3, BIG_ENDIAN>(
                top, bot, out_l, out_r, quads, lut,
            ),
        }
    }
}

/// Single-pass aligned-`u32` 2px-SWAR half-resolution RAW8 Bayer → BOTH half-res `R8` luma (4 px
/// per `u32`) AND white-balanced little-endian `RGB565` (2 px per `u32`) over output rows `y_range`.
///
/// Performs 4 aligned `u32` loads + 1 aligned luma `u32` store + 2 aligned RGB565 `u32` stores per
/// 4 output pixels, zero `unsafe`, exact N-core band split parity. Matches
/// [`bayer8_quad_luma_and_rgb565_le_wb_band`] bit-for-bit.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_half_luma_and_rgb565_le_wb_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_half_luma_and_rgb565_wb_band_u32_impl::<false>(
        src,
        src_stride_u32,
        dst_luma_band,
        luma_stride_u32,
        dst_rgb565_band,
        rgb565_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

/// Single-pass aligned-`u32` 2px-SWAR half-resolution RAW8 Bayer → BOTH half-res `R8` luma (4 px
/// per `u32`) AND white-balanced big-endian `RGB565` (2 px per `u32`, SPI LCD wire order) over
/// output rows `y_range`.
///
/// Performs 4 aligned `u32` loads + 1 aligned luma `u32` store + 2 aligned RGB565 `u32` stores per
/// 4 output pixels, zero `unsafe`, exact N-core band split parity. Matches
/// [`bayer8_quad_luma_and_rgb565_be_wb_band`] bit-for-bit.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_half_luma_and_rgb565_be_wb_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_luma_band: &mut [u32],
    luma_stride_u32: usize,
    dst_rgb565_band: &mut [u32],
    rgb565_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_half_luma_and_rgb565_wb_band_u32_impl::<true>(
        src,
        src_stride_u32,
        dst_luma_band,
        luma_stride_u32,
        dst_rgb565_band,
        rgb565_stride_u32,
        dst_width,
        pattern,
        lut,
        y_range,
    );
}

#[allow(clippy::too_many_arguments)]
fn bayer8_crop_rgb565_wb_band_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    crop_x: usize,
    crop_y: usize,
    roi_width: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    let x0 = crop_x & !1;
    let y0 = crop_y & !1;
    let eff_w = roi_width.min(src_width.saturating_sub(x0));
    let max_roi_h = src_height.saturating_sub(y0);
    assert!(
        y_range.end <= max_roi_h,
        "y_range end {} exceeds cropped ROI height {}",
        y_range.end,
        max_roi_h
    );
    if y_range.is_empty() || eff_w == 0 || src_height == 0 {
        return;
    }
    let has_right_neighbor = x0 + eff_w < src_width;
    let start = y_range.start;
    for ry in y_range {
        let sy = y0 + ry;
        let (sy0, sy1) = if sy + 1 < src_height {
            (sy, sy + 1)
        } else if src_height >= 2 {
            (src_height - 2, src_height - 1)
        } else {
            (0, 0)
        };
        let top = &src[sy0 * src_stride + x0..];
        let bot = &src[sy1 * src_stride + x0..];
        let out = &mut dst_band[(ry - start) * dst_stride..];
        let row_odd = (sy0 & 1) != 0;
        if BIG_ENDIAN {
            bayer8_full_rgb565_be_wb_row(top, bot, out, eff_w, pattern, row_odd, lut);
        } else {
            bayer8_full_rgb565_le_wb_row(top, bot, out, eff_w, pattern, row_odd, lut);
        }
        // When the ROI sits strictly left of the full frame's right edge, demosaic the rightmost
        // ROI column with its real neighbor `top[eff_w]`/`bot[eff_w]` so interior ROI crops match
        // full-frame demosaic bit-for-bit.
        if has_right_neighbor {
            let row_pat = if row_odd {
                cfa_flip_v(pattern)
            } else {
                pattern
            };
            let last = eff_w - 1;
            let col_pat = if (last & 1) != 0 {
                cfa_flip_h(row_pat)
            } else {
                row_pat
            };
            let px = quad_rgb565_wb_one(top[last], top[eff_w], bot[last], bot[eff_w], col_pat, lut);
            let bytes = if BIG_ENDIAN {
                px.to_be_bytes()
            } else {
                px.to_le_bytes()
            };
            out[last * 2] = bytes[0];
            out[last * 2 + 1] = bytes[1];
        }
    }
}

/// Row-band helper: even-aligned ROI crop + fused WB/gamma demosaic directly from a larger
/// `src_width × src_height` RAW8 Bayer frame into little-endian `RGB565` (`FourCc::RGBP`),
/// over ROI-local output rows `y_range` (`0..roi_height`).
///
/// Aligns `(crop_x, crop_y)` down to even CFA coordinates (`x0 = crop_x & !1`, `y0 = crop_y & !1`)
/// and uses real right/bottom source neighbors whenever available, so output is bit-identical to
/// cropping a full-frame [`bayer8_full_rgb565_le_wb_band`] demosaic without touching unused
/// borders. Exact N-core band split parity, zero floats, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_crop_rgb565_le_wb_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    crop_x: usize,
    crop_y: usize,
    roi_width: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_crop_rgb565_wb_band_impl::<false>(
        src, src_stride, src_width, src_height, crop_x, crop_y, roi_width, dst_band, dst_stride,
        pattern, lut, y_range,
    );
}

/// Row-band helper: even-aligned ROI crop + fused WB/gamma demosaic directly from a larger
/// `src_width × src_height` RAW8 Bayer frame into big-endian `RGB565` (`FourCc::RGBR`, SPI LCD
/// wire order), over ROI-local output rows `y_range` (`0..roi_height`).
///
/// Bit-identical to cropping a full-frame [`bayer8_full_rgb565_be_wb_band`] demosaic without
/// demosaicing unused borders. Exact N-core band split parity, zero floats, zero allocation, zero
/// `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_crop_rgb565_be_wb_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    crop_x: usize,
    crop_y: usize,
    roi_width: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    bayer8_crop_rgb565_wb_band_impl::<true>(
        src, src_stride, src_width, src_height, crop_x, crop_y, roi_width, dst_band, dst_stride,
        pattern, lut, y_range,
    );
}

/// Row-band helper: even-aligned ROI crop directly from a larger `src_width × src_height` RAW8
/// Bayer frame into full-resolution `R8` luma (CFA-invariant across all four `CfaOrder`s), over
/// ROI-local output rows `y_range` (`0..roi_height`).
///
/// Aligns `(crop_x, crop_y)` down to even CFA coordinates (`x0 = crop_x & !1`, `y0 = crop_y & !1`)
/// and uses real right/bottom source neighbors whenever available, so output is bit-identical to
/// cropping a full-frame [`bayer8_full_luma_band`] demosaic without touching unused borders (ideal
/// for cropping an AprilTag/ArUco or CV ROI directly from a 720p/1080p CSI frame).
///
/// Exact N-core band split parity, zero floats, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_crop_r8_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    crop_x: usize,
    crop_y: usize,
    roi_width: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    let x0 = crop_x & !1;
    let y0 = crop_y & !1;
    let eff_w = roi_width.min(src_width.saturating_sub(x0));
    let max_roi_h = src_height.saturating_sub(y0);
    assert!(
        y_range.end <= max_roi_h,
        "y_range end {} exceeds cropped ROI height {}",
        y_range.end,
        max_roi_h
    );
    if y_range.is_empty() || eff_w == 0 || src_height == 0 {
        return;
    }
    let has_right_neighbor = x0 + eff_w < src_width;
    let start = y_range.start;
    for ry in y_range {
        let sy = y0 + ry;
        let (sy0, sy1) = if sy + 1 < src_height {
            (sy, sy + 1)
        } else if src_height >= 2 {
            (src_height - 2, src_height - 1)
        } else {
            (0, 0)
        };
        let top = &src[sy0 * src_stride + x0..];
        let bot = &src[sy1 * src_stride + x0..];
        let out = &mut dst_band[(ry - start) * dst_stride..];
        bayer8_full_luma_row(top, bot, out, eff_w);
        // When the ROI sits strictly left of the full frame's right edge, demosaic the rightmost
        // ROI column with its real neighbor `top[eff_w]`/`bot[eff_w]` so interior ROI crops match
        // full-frame `bayer8_full_luma_band` bit-for-bit.
        if has_right_neighbor {
            let last = eff_w - 1;
            let sum = top[last] as u16 + top[eff_w] as u16 + bot[last] as u16 + bot[eff_w] as u16;
            out[last] = ((sum + 2) >> 2) as u8;
        }
    }
}

/// Fused 2×2 quad luma + RGB565 for two adjacent quads in `t = [t0, t1, t2, t3]` and
/// `b = [b0, b1, b2, b3]`, sharing byte-lane splits and green-channel sums.
///
/// Returns `(luma_pair_u16_in_lo, rgb565_pair_u32)`, bit-exact with calling
/// [`quad_luma_pair_u32`] and [`quad_rgb565_pair_u32`] separately while reading `t` and `b` once.
#[inline(always)]
const fn quad_luma_and_rgb565_pair_u32<const PATTERN: u8, const BIG_ENDIAN: bool>(
    t: u32,
    b: u32,
) -> (u32, u32) {
    const MASK_LO: u32 = 0x00FF_00FF;
    const MASK_R5_LO: u32 = 0x00F8_00F8;
    const MASK_R5_HI: u32 = 0xF800_F800;
    const MASK_G6: u32 = 0x07E0_07E0;
    const MASK_B5: u32 = 0x001F_001F;
    const ROUND_1: u32 = 0x0001_0001;

    let t_lo = t & MASK_LO;
    let t_hi = (t >> 8) & MASK_LO;
    let b_lo = b & MASK_LO;
    let b_hi = (b >> 8) & MASK_LO;

    let (r_bits, b_bits, g_sum, rb_sum) = match PATTERN {
        // RGGB: R = t_lo, B = b_hi, G = t_hi + b_lo
        0 => (
            (t & MASK_R5_LO) << 8,
            (b >> 11) & MASK_B5,
            t_hi.wrapping_add(b_lo).wrapping_add(ROUND_1),
            t_lo.wrapping_add(b_hi),
        ),
        // BGGR: R = b_hi, B = t_lo, G = t_hi + b_lo
        1 => (
            b & MASK_R5_HI,
            (t >> 3) & MASK_B5,
            t_hi.wrapping_add(b_lo).wrapping_add(ROUND_1),
            t_lo.wrapping_add(b_hi),
        ),
        // GRBG: R = t_hi, B = b_lo, G = t_lo + b_hi
        2 => (
            t & MASK_R5_HI,
            (b >> 3) & MASK_B5,
            t_lo.wrapping_add(b_hi).wrapping_add(ROUND_1),
            t_hi.wrapping_add(b_lo),
        ),
        // GBRG: R = b_lo, B = t_hi, G = t_lo + b_hi
        _ => (
            (b & MASK_R5_LO) << 8,
            (t >> 11) & MASK_B5,
            t_lo.wrapping_add(b_hi).wrapping_add(ROUND_1),
            t_hi.wrapping_add(b_lo),
        ),
    };

    // `g_sum` already includes `+ 1` per lane, so `g_sum + rb_sum + 1 == t_lo + t_hi + b_lo + b_hi + 2`.
    let luma_sum = g_sum.wrapping_add(rb_sum).wrapping_add(ROUND_1);
    let luma_avg = (luma_sum >> 2) & MASK_LO;
    let luma_pair = luma_avg | (luma_avg >> 8);

    let g_bits = (g_sum << 2) & MASK_G6;
    let pair_le = r_bits | g_bits | b_bits;
    let rgb_pair = if BIG_ENDIAN {
        swap_u16_pair(pair_le)
    } else {
        pair_le
    };
    (luma_pair, rgb_pair)
}

fn bayer8_quad_luma_and_rgb565_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    let top = &top[..width * 2];
    let bottom = &bottom[..width * 2];
    let dst_luma = &mut dst_luma[..width];
    let dst_rgb = &mut dst_rgb[..width * 2];

    let (luma_pairs, luma_tail) = dst_luma.as_chunks_mut::<2>();
    let (rgb_pairs, rgb_tail) = dst_rgb.as_chunks_mut::<4>();
    let (top_quads, top_tail) = top.as_chunks::<4>();
    let (bot_quads, bot_tail) = bottom.as_chunks::<4>();

    for (((dl, dr), t), b) in luma_pairs
        .iter_mut()
        .zip(rgb_pairs)
        .zip(top_quads)
        .zip(bot_quads)
    {
        let tw = u32::from_le_bytes(*t);
        let bw = u32::from_le_bytes(*b);
        let (l01, r01) = quad_luma_and_rgb565_pair_u32::<PATTERN, BIG_ENDIAN>(tw, bw);
        *dl = (l01 as u16).to_le_bytes();
        *dr = r01.to_le_bytes();
    }

    if !luma_tail.is_empty() {
        let sum = top_tail[0] as u16 + top_tail[1] as u16 + bot_tail[0] as u16 + bot_tail[1] as u16;
        luma_tail[0] = ((sum + 2) >> 2) as u8;
        let px = quad_rgb565_one(top_tail[0], top_tail[1], bot_tail[0], bot_tail[1], pattern);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        rgb_tail[0] = bytes[0];
        rgb_tail[1] = bytes[1];
    }
}

/// Single-pass fused 2×2 RAW8 Bayer → BOTH half-resolution `R8` luma AND half-resolution
/// little-endian `RGB565` (`FourCc::RGBP`), reading source rows once (halves memory reads).
///
/// Bit-exact with calling [`bayer8_quad_luma_row`] and [`bayer8_quad_rgb565_le_row`] separately.
/// `width` is the output width (`top` and `bottom` hold at least `2 * width` bytes; `dst_luma` at
/// least `width` bytes; `dst_rgb` at least `2 * width` bytes). Zero `unsafe`, zero allocation.
pub fn bayer8_quad_luma_and_rgb565_le_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_luma_and_rgb565_row_impl::<0, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Bggr => bayer8_quad_luma_and_rgb565_row_impl::<1, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Grbg => bayer8_quad_luma_and_rgb565_row_impl::<2, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Gbrg => bayer8_quad_luma_and_rgb565_row_impl::<3, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
    }
}

/// Single-pass fused 2×2 RAW8 Bayer → BOTH half-resolution `R8` luma AND half-resolution
/// big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order), reading source rows once.
///
/// Bit-exact with calling [`bayer8_quad_luma_row`] and [`bayer8_quad_rgb565_be_row`] separately.
pub fn bayer8_quad_luma_and_rgb565_be_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_luma_and_rgb565_row_impl::<0, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Bggr => bayer8_quad_luma_and_rgb565_row_impl::<1, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Grbg => bayer8_quad_luma_and_rgb565_row_impl::<2, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Gbrg => bayer8_quad_luma_and_rgb565_row_impl::<3, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
    }
}

/// Row-band helper: single-pass fused 2×2 RAW8 Bayer → BOTH half-res `R8` luma AND half-res
/// little-endian `RGB565` (`FourCc::RGBP`) over half-res output rows `y_range`.
///
/// `dst_luma_band` and `dst_rgb_band` cover only rows `y_range` so N-core workers can split both
/// output buffers via `split_at_mut` with zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad_luma_and_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out_l = &mut dst_luma_band[(y - start) * dst_luma_stride..];
        let out_r = &mut dst_rgb_band[(y - start) * dst_rgb_stride..];
        bayer8_quad_luma_and_rgb565_le_row(top, bot, out_l, out_r, dst_width, pattern);
    }
}

/// Row-band helper: single-pass fused 2×2 RAW8 Bayer → BOTH half-res `R8` luma AND half-res
/// big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) over half-res output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad_luma_and_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out_l = &mut dst_luma_band[(y - start) * dst_luma_stride..];
        let out_r = &mut dst_rgb_band[(y - start) * dst_rgb_stride..];
        bayer8_quad_luma_and_rgb565_be_row(top, bot, out_l, out_r, dst_width, pattern);
    }
}

fn bayer8_full_luma_and_half_rgb565_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    if width == 0 {
        return;
    }
    let half_w = width / 2;
    let top = &top[..width];
    let bottom = &bottom[..width];
    let dst_luma = &mut dst_luma[..width];
    let dst_rgb = &mut dst_rgb[..half_w * 2];

    if width == 1 {
        dst_luma[0] = ((top[0] as u16 + bottom[0] as u16 + 1) >> 1) as u8;
        return;
    }

    let quads_aligned = (width / 4).saturating_sub(1);
    let done = quads_aligned * 4;
    if quads_aligned > 0 {
        let (top_chunks, _) = top.as_chunks::<4>();
        let (bot_chunks, _) = bottom.as_chunks::<4>();
        let (luma_quads, _) = dst_luma[..done].as_chunks_mut::<4>();
        let (rgb_pairs, _) = dst_rgb[..done].as_chunks_mut::<4>();

        for (((((dl, dr), t_a), t_b), b_a), b_b) in luma_quads
            .iter_mut()
            .zip(rgb_pairs)
            .zip(top_chunks)
            .zip(&top_chunks[1..])
            .zip(bot_chunks)
            .zip(&bot_chunks[1..])
        {
            let tw0 = u32::from_le_bytes(*t_a);
            let tw_next = u32::from_le_bytes(*t_b);
            let bw0 = u32::from_le_bytes(*b_a);
            let bw_next = u32::from_le_bytes(*b_b);
            let tw1 = (tw0 >> 8) | (tw_next << 24);
            let bw1 = (bw0 >> 8) | (bw_next << 24);
            *dl = full_luma_quad_u32(tw0, tw1, bw0, bw1).to_le_bytes();
            *dr = quad_rgb565_pair_u32::<PATTERN, BIG_ENDIAN>(tw0, bw0).to_le_bytes();
        }
    }

    for x in done..width - 1 {
        let sum = top[x] as u16 + top[x + 1] as u16 + bottom[x] as u16 + bottom[x + 1] as u16;
        dst_luma[x] = ((sum + 2) >> 2) as u8;
    }
    dst_luma[width - 1] = dst_luma[width - 2];

    for qx in (done / 2)..half_w {
        let x = qx * 2;
        let px = quad_rgb565_one(top[x], top[x + 1], bottom[x], bottom[x + 1], pattern);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_rgb[qx * 2] = bytes[0];
        dst_rgb[qx * 2 + 1] = bytes[1];
    }
}

/// Single-pass fused RAW8 Bayer row pair → BOTH full-resolution `R8` luma (`width` bytes) AND
/// half-resolution little-endian `RGB565` (`FourCc::RGBP`, `(width / 2) * 2` bytes), reading
/// `top` and `bottom` once via aligned 32-bit SWAR loads.
///
/// Bit-exact with calling [`bayer8_full_luma_row`] and [`bayer8_quad_rgb565_le_row`] separately.
pub fn bayer8_full_luma_and_half_rgb565_le_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_full_luma_and_half_rgb565_row_impl::<0, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Bggr => bayer8_full_luma_and_half_rgb565_row_impl::<1, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Grbg => bayer8_full_luma_and_half_rgb565_row_impl::<2, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Gbrg => bayer8_full_luma_and_half_rgb565_row_impl::<3, false>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
    }
}

/// Single-pass fused RAW8 Bayer row pair → BOTH full-resolution `R8` luma (`width` bytes) AND
/// half-resolution big-endian `RGB565` (`FourCc::RGBR`, `(width / 2) * 2` bytes), reading
/// `top` and `bottom` once via aligned 32-bit SWAR loads.
///
/// Bit-exact with calling [`bayer8_full_luma_row`] and [`bayer8_quad_rgb565_be_row`] separately.
pub fn bayer8_full_luma_and_half_rgb565_be_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_full_luma_and_half_rgb565_row_impl::<0, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Bggr => bayer8_full_luma_and_half_rgb565_row_impl::<1, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Grbg => bayer8_full_luma_and_half_rgb565_row_impl::<2, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
        CfaOrder::Gbrg => bayer8_full_luma_and_half_rgb565_row_impl::<3, true>(
            top, bottom, dst_luma, dst_rgb, width, pattern,
        ),
    }
}

/// Row-band helper: single-pass RAW8 Bayer (`width × height`) → BOTH full-resolution `R8` luma
/// (`2 * quad_y_range.len()` rows) AND half-resolution little-endian `RGB565` (`FourCc::RGBP`,
/// `quad_y_range.len()` rows) over quad-row band `quad_y_range` (`0..height / 2`).
///
/// Each quad row `qy` produces:
/// - full-res luma row `2 * qy` and half-res RGB565 row `qy` in a single fused pass over source
///   rows `(2 * qy, 2 * qy + 1)`
/// - full-res luma row `2 * qy + 1` from `(2 * qy + 1, 2 * qy + 2)` (or copies row `2 * qy` on
///   the bottom row `2 * qy + 1 == height - 1` to preserve Bayer phase).
///
/// `dst_luma_band` covers only full-res rows `2 * quad_y_range.start .. 2 * quad_y_range.end`
/// (`dst_luma_stride >= width`); `dst_rgb_band` covers only half-res rows `quad_y_range`
/// (`dst_rgb_stride >= (width / 2) * 2`). Zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_half_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    quad_y_range: Range<usize>,
) {
    assert!(
        quad_y_range.end * 2 <= height,
        "quad_y_range end {} * 2 exceeds height {}",
        quad_y_range.end,
        height
    );
    if quad_y_range.is_empty() || width == 0 {
        return;
    }
    let start = quad_y_range.start;
    for qy in quad_y_range {
        let y_even = 2 * qy;
        let y_odd = y_even + 1;
        let rel_q = qy - start;
        let row0 = &src[y_even * src_stride..];
        let row1 = &src[y_odd * src_stride..];

        let (luma_pair_slice, _) =
            dst_luma_band[(2 * rel_q) * dst_luma_stride..].split_at_mut(dst_luma_stride + width);
        let (out_luma_even, out_luma_odd) = luma_pair_slice.split_at_mut(dst_luma_stride);
        let out_rgb = &mut dst_rgb_band[rel_q * dst_rgb_stride..];

        bayer8_full_luma_and_half_rgb565_le_row(row0, row1, out_luma_even, out_rgb, width, pattern);
        if y_odd + 1 < height {
            let row2 = &src[(y_odd + 1) * src_stride..];
            bayer8_full_luma_row(row1, row2, out_luma_odd, width);
        } else {
            out_luma_odd[..width].copy_from_slice(&out_luma_even[..width]);
        }
    }
}

/// Row-band helper: single-pass RAW8 Bayer (`width × height`) → BOTH full-resolution `R8` luma
/// (`2 * quad_y_range.len()` rows) AND half-resolution big-endian `RGB565` (`FourCc::RGBR`,
/// `quad_y_range.len()` rows) over quad-row band `quad_y_range` (`0..height / 2`).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_half_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    quad_y_range: Range<usize>,
) {
    assert!(
        quad_y_range.end * 2 <= height,
        "quad_y_range end {} * 2 exceeds height {}",
        quad_y_range.end,
        height
    );
    if quad_y_range.is_empty() || width == 0 {
        return;
    }
    let start = quad_y_range.start;
    for qy in quad_y_range {
        let y_even = 2 * qy;
        let y_odd = y_even + 1;
        let rel_q = qy - start;
        let row0 = &src[y_even * src_stride..];
        let row1 = &src[y_odd * src_stride..];

        let (luma_pair_slice, _) =
            dst_luma_band[(2 * rel_q) * dst_luma_stride..].split_at_mut(dst_luma_stride + width);
        let (out_luma_even, out_luma_odd) = luma_pair_slice.split_at_mut(dst_luma_stride);
        let out_rgb = &mut dst_rgb_band[rel_q * dst_rgb_stride..];

        bayer8_full_luma_and_half_rgb565_be_row(row0, row1, out_luma_even, out_rgb, width, pattern);
        if y_odd + 1 < height {
            let row2 = &src[(y_odd + 1) * src_stride..];
            bayer8_full_luma_row(row1, row2, out_luma_odd, width);
        } else {
            out_luma_odd[..width].copy_from_slice(&out_luma_even[..width]);
        }
    }
}

/// Const-specialized single-quad WB-LUT RGB565 pack (zero multiplies/clamps, zero branches).
#[inline(always)]
const fn quad_rgb565_wb_one_const<const PATTERN: u8>(
    t0: u8,
    t1: u8,
    b0: u8,
    b1: u8,
    lut: &Rgb565WbLut,
) -> u16 {
    let (r, g1, g2, b) = match PATTERN {
        0 => (t0, t1, b0, b1), // RGGB
        1 => (b1, t1, b0, t0), // BGGR
        2 => (t1, t0, b1, b0), // GRBG
        _ => (b0, t0, b1, t1), // GBRG
    };
    let g = ((g1 as u16 + g2 as u16 + 1) >> 1) as u8;
    lut.pack(r, g, b)
}

fn bayer8_quad_luma_and_rgb565_wb_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    lut: &Rgb565WbLut,
) {
    let top = &top[..width * 2];
    let bottom = &bottom[..width * 2];
    let dst_luma = &mut dst_luma[..width];
    let dst_rgb = &mut dst_rgb[..width * 2];

    let (luma_pairs, luma_tail) = dst_luma.as_chunks_mut::<2>();
    let (rgb_pairs, rgb_tail) = dst_rgb.as_chunks_mut::<4>();
    let (top_quads, top_tail) = top.as_chunks::<4>();
    let (bot_quads, bot_tail) = bottom.as_chunks::<4>();

    for (((dl, dr), t), b) in luma_pairs
        .iter_mut()
        .zip(rgb_pairs)
        .zip(top_quads)
        .zip(bot_quads)
    {
        let tw = u32::from_le_bytes(*t);
        let bw = u32::from_le_bytes(*b);
        *dl = (quad_luma_pair_u32(tw, bw) as u16).to_le_bytes();

        let p0 = quad_rgb565_wb_one_const::<PATTERN>(t[0], t[1], b[0], b[1], lut) as u32;
        let p1 = quad_rgb565_wb_one_const::<PATTERN>(t[2], t[3], b[2], b[3], lut) as u32;
        let pair_le = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *dr = packed.to_le_bytes();
    }

    if !luma_tail.is_empty() {
        let sum = top_tail[0] as u16 + top_tail[1] as u16 + bot_tail[0] as u16 + bot_tail[1] as u16;
        luma_tail[0] = ((sum + 2) >> 2) as u8;
        let px = quad_rgb565_wb_one_const::<PATTERN>(
            top_tail[0],
            top_tail[1],
            bot_tail[0],
            bot_tail[1],
            lut,
        );
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        rgb_tail[0] = bytes[0];
        rgb_tail[1] = bytes[1];
    }
}

/// Single-pass fused 2×2 RAW8 Bayer → BOTH half-res `R8` luma AND white-balanced little-endian
/// `RGB565` (`FourCc::RGBP`), reading source rows once with [`Rgb565WbLut`].
///
/// With unity gains (`[256, 256, 256]`), output matches [`bayer8_quad_luma_and_rgb565_le_row`]
/// bit-for-bit. Zero `unsafe`, zero allocation.
pub fn bayer8_quad_luma_and_rgb565_le_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_luma_and_rgb565_wb_row_impl::<0, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Bggr => bayer8_quad_luma_and_rgb565_wb_row_impl::<1, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Grbg => bayer8_quad_luma_and_rgb565_wb_row_impl::<2, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Gbrg => bayer8_quad_luma_and_rgb565_wb_row_impl::<3, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
    }
}

/// Single-pass fused 2×2 RAW8 Bayer → BOTH half-res `R8` luma AND white-balanced big-endian
/// `RGB565` (`FourCc::RGBR`, SPI LCD wire order), reading source rows once with [`Rgb565WbLut`].
///
/// With unity gains (`[256, 256, 256]`), output matches [`bayer8_quad_luma_and_rgb565_be_row`]
/// bit-for-bit. Zero `unsafe`, zero allocation.
pub fn bayer8_quad_luma_and_rgb565_be_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_luma_and_rgb565_wb_row_impl::<0, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Bggr => bayer8_quad_luma_and_rgb565_wb_row_impl::<1, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Grbg => bayer8_quad_luma_and_rgb565_wb_row_impl::<2, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Gbrg => bayer8_quad_luma_and_rgb565_wb_row_impl::<3, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
    }
}

/// Row-band helper: single-pass fused 2×2 RAW8 Bayer → BOTH half-res `R8` luma AND white-balanced
/// little-endian `RGB565` (`FourCc::RGBP`) over half-res output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad_luma_and_rgb565_le_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out_l = &mut dst_luma_band[(y - start) * dst_luma_stride..];
        let out_r = &mut dst_rgb_band[(y - start) * dst_rgb_stride..];
        bayer8_quad_luma_and_rgb565_le_wb_row(top, bot, out_l, out_r, dst_width, pattern, lut);
    }
}

/// Row-band helper: single-pass fused 2×2 RAW8 Bayer → BOTH half-res `R8` luma AND white-balanced
/// big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) over half-res output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad_luma_and_rgb565_be_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out_l = &mut dst_luma_band[(y - start) * dst_luma_stride..];
        let out_r = &mut dst_rgb_band[(y - start) * dst_rgb_stride..];
        bayer8_quad_luma_and_rgb565_be_wb_row(top, bot, out_l, out_r, dst_width, pattern, lut);
    }
}

fn bayer8_full_luma_and_half_rgb565_wb_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    lut: &Rgb565WbLut,
) {
    if width == 0 {
        return;
    }
    let half_w = width / 2;
    let top = &top[..width];
    let bottom = &bottom[..width];
    let dst_luma = &mut dst_luma[..width];
    let dst_rgb = &mut dst_rgb[..half_w * 2];

    if width == 1 {
        dst_luma[0] = ((top[0] as u16 + bottom[0] as u16 + 1) >> 1) as u8;
        return;
    }

    let quads_aligned = (width / 4).saturating_sub(1);
    let done = quads_aligned * 4;
    if quads_aligned > 0 {
        let (top_chunks, _) = top.as_chunks::<4>();
        let (bot_chunks, _) = bottom.as_chunks::<4>();
        let (luma_quads, _) = dst_luma[..done].as_chunks_mut::<4>();
        let (rgb_pairs, _) = dst_rgb[..done].as_chunks_mut::<4>();

        for (((((dl, dr), t_a), t_b), b_a), b_b) in luma_quads
            .iter_mut()
            .zip(rgb_pairs)
            .zip(top_chunks)
            .zip(&top_chunks[1..])
            .zip(bot_chunks)
            .zip(&bot_chunks[1..])
        {
            let tw0 = u32::from_le_bytes(*t_a);
            let tw_next = u32::from_le_bytes(*t_b);
            let bw0 = u32::from_le_bytes(*b_a);
            let bw_next = u32::from_le_bytes(*b_b);
            let tw1 = (tw0 >> 8) | (tw_next << 24);
            let bw1 = (bw0 >> 8) | (bw_next << 24);
            *dl = full_luma_quad_u32(tw0, tw1, bw0, bw1).to_le_bytes();

            let p0 =
                quad_rgb565_wb_one_const::<PATTERN>(t_a[0], t_a[1], b_a[0], b_a[1], lut) as u32;
            let p1 =
                quad_rgb565_wb_one_const::<PATTERN>(t_a[2], t_a[3], b_a[2], b_a[3], lut) as u32;
            let pair_le = p0 | (p1 << 16);
            let packed = if BIG_ENDIAN {
                swap_u16_pair(pair_le)
            } else {
                pair_le
            };
            *dr = packed.to_le_bytes();
        }
    }

    for x in done..width - 1 {
        let sum = top[x] as u16 + top[x + 1] as u16 + bottom[x] as u16 + bottom[x + 1] as u16;
        dst_luma[x] = ((sum + 2) >> 2) as u8;
    }
    dst_luma[width - 1] = dst_luma[width - 2];

    for qx in (done / 2)..half_w {
        let x = qx * 2;
        let px =
            quad_rgb565_wb_one_const::<PATTERN>(top[x], top[x + 1], bottom[x], bottom[x + 1], lut);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_rgb[qx * 2] = bytes[0];
        dst_rgb[qx * 2 + 1] = bytes[1];
    }
}

/// Single-pass fused RAW8 Bayer row pair → BOTH full-res `R8` luma (`width` bytes) AND
/// white-balanced half-res little-endian `RGB565` (`FourCc::RGBP`, `(width / 2) * 2` bytes),
/// reading `top` and `bottom` once. Unity gains (`[256, 256, 256]`) match
/// [`bayer8_full_luma_and_half_rgb565_le_row`] bit-for-bit.
pub fn bayer8_full_luma_and_half_rgb565_le_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_full_luma_and_half_rgb565_wb_row_impl::<0, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Bggr => bayer8_full_luma_and_half_rgb565_wb_row_impl::<1, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Grbg => bayer8_full_luma_and_half_rgb565_wb_row_impl::<2, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Gbrg => bayer8_full_luma_and_half_rgb565_wb_row_impl::<3, false>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
    }
}

/// Single-pass fused RAW8 Bayer row pair → BOTH full-res `R8` luma (`width` bytes) AND
/// white-balanced half-res big-endian `RGB565` (`FourCc::RGBR`, `(width / 2) * 2` bytes),
/// reading `top` and `bottom` once. Unity gains (`[256, 256, 256]`) match
/// [`bayer8_full_luma_and_half_rgb565_be_row`] bit-for-bit.
pub fn bayer8_full_luma_and_half_rgb565_be_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_full_luma_and_half_rgb565_wb_row_impl::<0, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Bggr => bayer8_full_luma_and_half_rgb565_wb_row_impl::<1, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Grbg => bayer8_full_luma_and_half_rgb565_wb_row_impl::<2, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
        CfaOrder::Gbrg => bayer8_full_luma_and_half_rgb565_wb_row_impl::<3, true>(
            top, bottom, dst_luma, dst_rgb, width, lut,
        ),
    }
}

/// Row-band helper: single-pass RAW8 Bayer (`width × height`) → BOTH full-res `R8` luma
/// (`2 * quad_y_range.len()` rows) AND white-balanced half-res little-endian `RGB565`
/// (`FourCc::RGBP`, `quad_y_range.len()` rows) over quad-row band `quad_y_range` (`0..height / 2`).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_half_rgb565_le_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    quad_y_range: Range<usize>,
) {
    assert!(
        quad_y_range.end * 2 <= height,
        "quad_y_range end {} * 2 exceeds height {}",
        quad_y_range.end,
        height
    );
    if quad_y_range.is_empty() || width == 0 {
        return;
    }
    let start = quad_y_range.start;
    for qy in quad_y_range {
        let y_even = 2 * qy;
        let y_odd = y_even + 1;
        let rel_q = qy - start;
        let row0 = &src[y_even * src_stride..];
        let row1 = &src[y_odd * src_stride..];

        let (luma_pair_slice, _) =
            dst_luma_band[(2 * rel_q) * dst_luma_stride..].split_at_mut(dst_luma_stride + width);
        let (out_luma_even, out_luma_odd) = luma_pair_slice.split_at_mut(dst_luma_stride);
        let out_rgb = &mut dst_rgb_band[rel_q * dst_rgb_stride..];

        bayer8_full_luma_and_half_rgb565_le_wb_row(
            row0,
            row1,
            out_luma_even,
            out_rgb,
            width,
            pattern,
            lut,
        );
        if y_odd + 1 < height {
            let row2 = &src[(y_odd + 1) * src_stride..];
            bayer8_full_luma_row(row1, row2, out_luma_odd, width);
        } else {
            out_luma_odd[..width].copy_from_slice(&out_luma_even[..width]);
        }
    }
}

/// Row-band helper: single-pass RAW8 Bayer (`width × height`) → BOTH full-res `R8` luma
/// (`2 * quad_y_range.len()` rows) AND white-balanced half-res big-endian `RGB565`
/// (`FourCc::RGBR`, `quad_y_range.len()` rows) over quad-row band `quad_y_range` (`0..height / 2`).
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_half_rgb565_be_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    quad_y_range: Range<usize>,
) {
    assert!(
        quad_y_range.end * 2 <= height,
        "quad_y_range end {} * 2 exceeds height {}",
        quad_y_range.end,
        height
    );
    if quad_y_range.is_empty() || width == 0 {
        return;
    }
    let start = quad_y_range.start;
    for qy in quad_y_range {
        let y_even = 2 * qy;
        let y_odd = y_even + 1;
        let rel_q = qy - start;
        let row0 = &src[y_even * src_stride..];
        let row1 = &src[y_odd * src_stride..];

        let (luma_pair_slice, _) =
            dst_luma_band[(2 * rel_q) * dst_luma_stride..].split_at_mut(dst_luma_stride + width);
        let (out_luma_even, out_luma_odd) = luma_pair_slice.split_at_mut(dst_luma_stride);
        let out_rgb = &mut dst_rgb_band[rel_q * dst_rgb_stride..];

        bayer8_full_luma_and_half_rgb565_be_wb_row(
            row0,
            row1,
            out_luma_even,
            out_rgb,
            width,
            pattern,
            lut,
        );
        if y_odd + 1 < height {
            let row2 = &src[(y_odd + 1) * src_stride..];
            bayer8_full_luma_row(row1, row2, out_luma_odd, width);
        } else {
            out_luma_odd[..width].copy_from_slice(&out_luma_even[..width]);
        }
    }
}

/// Single-pass L1-hot RAW8 Bayer row pair → BOTH full-resolution `R8` luma (`width` bytes) AND
/// full-resolution WB+gamma little-endian `RGB565` (`FourCc::RGBP`, `width * 2` bytes).
///
/// Keeps `(top, bottom)` strictly L1-resident across both tight register-clean SWAR passes
/// (1.28 KB @ 640px, 2.56 KB @ 1280px), avoiding PSRAM re-fetches and RV32 register spills.
/// Bit-exact with calling [`bayer8_full_luma_row`] and [`bayer8_full_rgb565_le_wb_row`]
/// separately. Zero floats, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_rgb565_le_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    row_odd: bool,
    lut: &Rgb565WbLut,
) {
    bayer8_full_luma_row(top, bottom, dst_luma, width);
    bayer8_full_rgb565_le_wb_row(top, bottom, dst_rgb, width, pattern, row_odd, lut);
}

/// Single-pass L1-hot RAW8 Bayer row pair → BOTH full-resolution `R8` luma (`width` bytes) AND
/// full-resolution WB+gamma big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order, `width * 2`
/// bytes).
///
/// Keeps `(top, bottom)` strictly L1-resident across both tight register-clean SWAR passes,
/// avoiding PSRAM re-fetches and RV32 register spills. Bit-exact with calling
/// [`bayer8_full_luma_row`] and [`bayer8_full_rgb565_be_wb_row`] separately. Zero floats, zero
/// allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_rgb565_be_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst_luma: &mut [u8],
    dst_rgb: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    row_odd: bool,
    lut: &Rgb565WbLut,
) {
    bayer8_full_luma_row(top, bottom, dst_luma, width);
    bayer8_full_rgb565_be_wb_row(top, bottom, dst_rgb, width, pattern, row_odd, lut);
}

/// Row-band helper: single-pass fused RAW8 Bayer (`width × height`) → BOTH full-resolution `R8`
/// luma AND full-resolution WB+gamma little-endian `RGB565` (`FourCc::RGBP`) over rows `y_range`.
///
/// Bit-exact with [`bayer8_full_luma_band`] + [`bayer8_full_rgb565_le_wb_band`] in a single
/// L1-hot source pass, with exact N-core band split parity. Zero floats, zero allocation, zero
/// `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_rgb565_le_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out_luma = &mut dst_luma_band[(y - start) * dst_luma_stride..];
        let out_rgb = &mut dst_rgb_band[(y - start) * dst_rgb_stride..];
        bayer8_full_luma_and_rgb565_le_wb_row(
            top,
            bot,
            out_luma,
            out_rgb,
            width,
            pattern,
            (y0 & 1) != 0,
            lut,
        );
    }
}

/// Row-band helper: single-pass fused RAW8 Bayer (`width × height`) → BOTH full-resolution `R8`
/// luma AND full-resolution WB+gamma big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order)
/// over rows `y_range`.
///
/// Bit-exact with [`bayer8_full_luma_band`] + [`bayer8_full_rgb565_be_wb_band`] in a single
/// L1-hot source pass, with exact N-core band split parity. Zero floats, zero allocation, zero
/// `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_full_luma_and_rgb565_be_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_luma_band: &mut [u8],
    dst_luma_stride: usize,
    dst_rgb_band: &mut [u8],
    dst_rgb_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out_luma = &mut dst_luma_band[(y - start) * dst_luma_stride..];
        let out_rgb = &mut dst_rgb_band[(y - start) * dst_rgb_stride..];
        bayer8_full_luma_and_rgb565_be_wb_row(
            top,
            bot,
            out_luma,
            out_rgb,
            width,
            pattern,
            (y0 & 1) != 0,
            lut,
        );
    }
}

/// Packs 4 half-resolution (`2×2` Bayer quad) luma samples from `8` bytes of `top` and `8` bytes
/// of `bot` into one little-endian `u32` word `[l0, l1, l2, l3]`.
#[inline(always)]
const fn half_luma_quad_word(t8: [u8; 8], b8: [u8; 8]) -> u32 {
    let t0 = u32::from_le_bytes([t8[0], t8[1], t8[2], t8[3]]);
    let b0 = u32::from_le_bytes([b8[0], b8[1], b8[2], b8[3]]);
    let t1 = u32::from_le_bytes([t8[4], t8[5], t8[6], t8[7]]);
    let b1 = u32::from_le_bytes([b8[4], b8[5], b8[6], b8[7]]);
    let l01 = quad_luma_pair_u32(t0, b0) & 0xFFFF;
    let l23 = quad_luma_pair_u32(t1, b1) & 0xFFFF;
    l01 | (l23 << 16)
}

/// Fused single-pass RAW8 Bayer (`out_width * 2 × out_height * 2`) → half-resolution `Btc4x4`
/// compressed luma (`out_width × out_height`, `4` bytes per 4×4 luma block = 2 bpp, e.g.
/// `640×480` RAW8 → `320×240` in `19.2 KB`) over block rows `block_y_range` with **zero
/// intermediate `R8` buffer**.
///
/// Bit-exact with [`bayer8_to_r8_half_band`] followed by [`crate::mcu::encode_r8_btc4x4_band`],
/// CFA-invariant across all four `CfaOrder`s, with exact N-core band split parity. Zero floats,
/// zero division, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_to_btc4x4_half_band(
    src: &[u8],
    src_stride: usize,
    out_width: usize,
    out_height: usize,
    dst_band: &mut [u8],
    dst_block_stride: usize,
    block_y_range: Range<usize>,
) {
    if out_width == 0 || out_height == 0 || block_y_range.is_empty() {
        return;
    }
    let total_by = Btc4x4::blocks_y(out_height);
    assert!(
        block_y_range.end <= total_by,
        "block_y_range end {} exceeds blocks_y {}",
        block_y_range.end,
        total_by
    );
    let full_bx = out_width / 4;
    let rem_w = out_width & 3;
    let max_ly = out_height - 1;
    let max_lx = out_width - 1;
    let start_by = block_y_range.start;

    for by in block_y_range {
        let ly0 = (by * 4).min(max_ly);
        let ly1 = (by * 4 + 1).min(max_ly);
        let ly2 = (by * 4 + 2).min(max_ly);
        let ly3 = (by * 4 + 3).min(max_ly);

        let raw_w = out_width * 2;
        let t0 = &src[(ly0 * 2) * src_stride..(ly0 * 2) * src_stride + raw_w];
        let b0 = &src[(ly0 * 2 + 1) * src_stride..(ly0 * 2 + 1) * src_stride + raw_w];
        let t1 = &src[(ly1 * 2) * src_stride..(ly1 * 2) * src_stride + raw_w];
        let b1 = &src[(ly1 * 2 + 1) * src_stride..(ly1 * 2 + 1) * src_stride + raw_w];
        let t2 = &src[(ly2 * 2) * src_stride..(ly2 * 2) * src_stride + raw_w];
        let b2 = &src[(ly2 * 2 + 1) * src_stride..(ly2 * 2 + 1) * src_stride + raw_w];
        let t3 = &src[(ly3 * 2) * src_stride..(ly3 * 2) * src_stride + raw_w];
        let b3 = &src[(ly3 * 2 + 1) * src_stride..(ly3 * 2 + 1) * src_stride + raw_w];

        let out_row = &mut dst_band[(by - start_by) * dst_block_stride..];
        let bulk_raw = full_bx * 8;
        let (t0c, _) = t0[..bulk_raw].as_chunks::<8>();
        let (b0c, _) = b0[..bulk_raw].as_chunks::<8>();
        let (t1c, _) = t1[..bulk_raw].as_chunks::<8>();
        let (b1c, _) = b1[..bulk_raw].as_chunks::<8>();
        let (t2c, _) = t2[..bulk_raw].as_chunks::<8>();
        let (b2c, _) = b2[..bulk_raw].as_chunks::<8>();
        let (t3c, _) = t3[..bulk_raw].as_chunks::<8>();
        let (b3c, _) = b3[..bulk_raw].as_chunks::<8>();
        let (dout, _) = out_row[..full_bx * 4].as_chunks_mut::<4>();

        for (bx, d) in dout.iter_mut().enumerate() {
            let w0 = half_luma_quad_word(t0c[bx], b0c[bx]);
            let w1 = half_luma_quad_word(t1c[bx], b1c[bx]);
            let w2 = half_luma_quad_word(t2c[bx], b2c[bx]);
            let w3 = half_luma_quad_word(t3c[bx], b3c[bx]);
            *d = Btc4x4::encode_words(w0, w1, w2, w3);
        }

        if rem_w != 0 {
            let lx_base = full_bx * 4;
            let cell = |tr: &[u8], br: &[u8], lx: usize| -> u8 {
                let rx = lx.min(max_lx) * 2;
                let s = tr[rx] as u16 + tr[rx + 1] as u16 + br[rx] as u16 + br[rx + 1] as u16;
                ((s + 2) >> 2) as u8
            };
            let row_word = |tr: &[u8], br: &[u8]| -> u32 {
                u32::from_le_bytes([
                    cell(tr, br, lx_base),
                    cell(tr, br, lx_base + 1),
                    cell(tr, br, lx_base + 2),
                    cell(tr, br, lx_base + 3),
                ])
            };
            let blk = Btc4x4::encode_words(
                row_word(t0, b0),
                row_word(t1, b1),
                row_word(t2, b2),
                row_word(t3, b3),
            );
            let off = full_bx * 4;
            out_row[off..off + 4].copy_from_slice(&blk);
        }
    }
}

/// Packs 4 quarter-resolution (`4×4` Bayer box average) luma samples from `16` bytes across 4
/// consecutive raw rows into one little-endian `u32` word `[l0, l1, l2, l3]`.
#[inline(always)]
fn quarter_luma_quad_word(r0: &[u8; 16], r1: &[u8; 16], r2: &[u8; 16], r3: &[u8; 16]) -> u32 {
    let c0 = r0.as_chunks::<4>().0;
    let c1 = r1.as_chunks::<4>().0;
    let c2 = r2.as_chunks::<4>().0;
    let c3 = r3.as_chunks::<4>().0;
    let p0 = bayer8_quarter_one_u32(
        u32::from_le_bytes(c0[0]),
        u32::from_le_bytes(c1[0]),
        u32::from_le_bytes(c2[0]),
        u32::from_le_bytes(c3[0]),
    );
    let p1 = bayer8_quarter_one_u32(
        u32::from_le_bytes(c0[1]),
        u32::from_le_bytes(c1[1]),
        u32::from_le_bytes(c2[1]),
        u32::from_le_bytes(c3[1]),
    );
    let p2 = bayer8_quarter_one_u32(
        u32::from_le_bytes(c0[2]),
        u32::from_le_bytes(c1[2]),
        u32::from_le_bytes(c2[2]),
        u32::from_le_bytes(c3[2]),
    );
    let p3 = bayer8_quarter_one_u32(
        u32::from_le_bytes(c0[3]),
        u32::from_le_bytes(c1[3]),
        u32::from_le_bytes(c2[3]),
        u32::from_le_bytes(c3[3]),
    );
    u32::from_le_bytes([p0, p1, p2, p3])
}

/// Fused single-pass RAW8 Bayer (`out_width * 4 × out_height * 4`) → quarter-resolution `Btc4x4`
/// compressed luma (`out_width × out_height`, `4` bytes per 4×4 luma block = 2 bpp, e.g.
/// `640×480` RAW8 → `160×120` in `4.8 KB`) over block rows `block_y_range` with **zero
/// intermediate `R8` buffer**.
///
/// Bit-exact with [`bayer8_to_r8_quarter_band`] followed by
/// [`crate::mcu::encode_r8_btc4x4_band`], CFA-invariant across all four `CfaOrder`s, with exact
/// N-core band split parity. Zero floats, zero division, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_to_btc4x4_quarter_band(
    src: &[u8],
    src_stride: usize,
    out_width: usize,
    out_height: usize,
    dst_band: &mut [u8],
    dst_block_stride: usize,
    block_y_range: Range<usize>,
) {
    if out_width == 0 || out_height == 0 || block_y_range.is_empty() {
        return;
    }
    let total_by = Btc4x4::blocks_y(out_height);
    assert!(
        block_y_range.end <= total_by,
        "block_y_range end {} exceeds blocks_y {}",
        block_y_range.end,
        total_by
    );
    let full_bx = out_width / 4;
    let rem_w = out_width & 3;
    let max_ly = out_height - 1;
    let max_lx = out_width - 1;
    let start_by = block_y_range.start;
    let raw_w = out_width * 4;
    let bulk_raw = full_bx * 16;

    for by in block_y_range {
        let lys = [
            (by * 4).min(max_ly),
            (by * 4 + 1).min(max_ly),
            (by * 4 + 2).min(max_ly),
            (by * 4 + 3).min(max_ly),
        ];

        let row_quad = |ly: usize| -> [&[u8]; 4] {
            let y0 = ly * 4;
            [
                &src[y0 * src_stride..y0 * src_stride + raw_w],
                &src[(y0 + 1) * src_stride..(y0 + 1) * src_stride + raw_w],
                &src[(y0 + 2) * src_stride..(y0 + 2) * src_stride + raw_w],
                &src[(y0 + 3) * src_stride..(y0 + 3) * src_stride + raw_w],
            ]
        };

        let rq = [
            row_quad(lys[0]),
            row_quad(lys[1]),
            row_quad(lys[2]),
            row_quad(lys[3]),
        ];

        let out_row = &mut dst_band[(by - start_by) * dst_block_stride..];
        let (dout, _) = out_row[..full_bx * 4].as_chunks_mut::<4>();

        for (bx, d) in dout.iter_mut().enumerate() {
            let mut words = [0u32; 4];
            for (wi, q) in words.iter_mut().zip(&rq) {
                let c0 = q[0][..bulk_raw].as_chunks::<16>().0;
                let c1 = q[1][..bulk_raw].as_chunks::<16>().0;
                let c2 = q[2][..bulk_raw].as_chunks::<16>().0;
                let c3 = q[3][..bulk_raw].as_chunks::<16>().0;
                *wi = quarter_luma_quad_word(&c0[bx], &c1[bx], &c2[bx], &c3[bx]);
            }
            *d = Btc4x4::encode_words(words[0], words[1], words[2], words[3]);
        }

        if rem_w != 0 {
            let lx_base = full_bx * 4;
            let cell = |q: &[&[u8]; 4], lx: usize| -> u8 {
                let rx = lx.min(max_lx) * 4;
                bayer8_quarter_one_u32(
                    u32::from_le_bytes([q[0][rx], q[0][rx + 1], q[0][rx + 2], q[0][rx + 3]]),
                    u32::from_le_bytes([q[1][rx], q[1][rx + 1], q[1][rx + 2], q[1][rx + 3]]),
                    u32::from_le_bytes([q[2][rx], q[2][rx + 1], q[2][rx + 2], q[2][rx + 3]]),
                    u32::from_le_bytes([q[3][rx], q[3][rx + 1], q[3][rx + 2], q[3][rx + 3]]),
                )
            };
            let mut words = [0u32; 4];
            for (wi, q) in words.iter_mut().zip(&rq) {
                *wi = u32::from_le_bytes([
                    cell(q, lx_base),
                    cell(q, lx_base + 1),
                    cell(q, lx_base + 2),
                    cell(q, lx_base + 3),
                ]);
            }
            let blk = Btc4x4::encode_words(words[0], words[1], words[2], words[3]);
            let off = full_bx * 4;
            out_row[off..off + 4].copy_from_slice(&blk);
        }
    }
}

/// Single-pass full-resolution MIPI CSI-2 packed RAW10 → full-resolution `R8` luma using a sliding
/// 2×2 box average over the top 8 bits of each 10-bit sample (`(a + b + c + d + 2) >> 2`),
/// skipping the packed-LSB fifth byte with zero intermediate unpacked buffer.
///
/// Bit-exact with [`unpack_raw10_u8_row`] followed by [`bayer8_full_luma_row`] across all four
/// `CfaOrder`s. `top` and `bottom` must hold at least `((width - 1) / 4) * 5 + ((width - 1) & 3) + 1`
/// bytes (typically `(width / 4) * 5 + (width & 3)` or `raw10_bytes(width)`); `dst` at least
/// `width` bytes. Pure `#![no_std]`, zero `unsafe`, zero allocation.
pub fn raw10_full_luma_row(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) {
    if width == 0 {
        return;
    }
    let src_needed = ((width - 1) / 4) * 5 + ((width - 1) & 3) + 1;
    let top = &top[..src_needed];
    let bottom = &bottom[..src_needed];
    let dst = &mut dst[..width];

    if width == 1 {
        dst[0] = ((top[0] as u16 + bottom[0] as u16 + 1) >> 1) as u8;
        return;
    }

    // Process 2 CSI-2 groups (10 bytes -> 8 output pixels) per iteration so the group-0->group-1
    // boundary byte (`t_a[5]`) is already loaded inside `t_a`.
    let pairs_aligned = (width / 8).min(top.len() / 10).saturating_sub(1);
    let mut done = pairs_aligned * 8;
    if pairs_aligned > 0 {
        let (top_ten, _) = top.as_chunks::<10>();
        let (bot_ten, _) = bottom.as_chunks::<10>();
        let (dst_octs, _) = dst[..done].as_chunks_mut::<8>();

        for ((((d, t_a), t_b), b_a), b_b) in dst_octs
            .iter_mut()
            .zip(top_ten)
            .zip(&top_ten[1..])
            .zip(bot_ten)
            .zip(&bot_ten[1..])
        {
            let (t_g0, t_g1) = t_a.as_chunks::<5>().0.split_at(1);
            let (b_g0, b_g1) = b_a.as_chunks::<5>().0.split_at(1);
            let t0 = u32::from_le_bytes(t_g0[0].as_chunks::<4>().0[0]);
            let t1 = u32::from_le_bytes(t_g1[0].as_chunks::<4>().0[0]);
            let b0 = u32::from_le_bytes(b_g0[0].as_chunks::<4>().0[0]);
            let b1 = u32::from_le_bytes(b_g1[0].as_chunks::<4>().0[0]);
            let q0 = full_luma_quad_u32(t0, (t0 >> 8) | (t1 << 24), b0, (b0 >> 8) | (b1 << 24));
            let q1 = full_luma_quad_u32(
                t1,
                (t1 >> 8) | ((t_b[0] as u32) << 24),
                b1,
                (b1 >> 8) | ((b_b[0] as u32) << 24),
            );
            *d = ((q0 as u64) | ((q1 as u64) << 32)).to_le_bytes();
        }
    }

    // Optional single remaining 5-byte group (4 output pixels) if followed by at least 1 byte.
    let next_group_off = (done / 4) * 5;
    if done + 4 < width && next_group_off + 5 < top.len() {
        let t0 = u32::from_le_bytes([
            top[next_group_off],
            top[next_group_off + 1],
            top[next_group_off + 2],
            top[next_group_off + 3],
        ]);
        let b0 = u32::from_le_bytes([
            bottom[next_group_off],
            bottom[next_group_off + 1],
            bottom[next_group_off + 2],
            bottom[next_group_off + 3],
        ]);
        let q = full_luma_quad_u32(
            t0,
            (t0 >> 8) | ((top[next_group_off + 5] as u32) << 24),
            b0,
            (b0 >> 8) | ((bottom[next_group_off + 5] as u32) << 24),
        );
        dst[done..done + 4].copy_from_slice(&q.to_le_bytes());
        done += 4;
    }

    for (i, d) in dst[done..width - 1].iter_mut().enumerate() {
        let x = done + i;
        let o0 = (x / 4) * 5 + (x & 3);
        let o1 = ((x + 1) / 4) * 5 + ((x + 1) & 3);
        let sum = top[o0] as u16 + top[o1] as u16 + bottom[o0] as u16 + bottom[o1] as u16;
        *d = ((sum + 2) >> 2) as u8;
    }
    dst[width - 1] = dst[width - 2];
}

/// Row-band helper: single-pass full-resolution MIPI CSI-2 RAW10 → full-resolution `R8` luma over
/// output rows `y_range` (CFA-invariant, zero intermediate buffer).
///
/// `dst_band` covers only rows `y_range` (`dst_stride >= width`). On `y == height - 1` when
/// `height >= 2`, uses source rows `(height - 2, height - 1)` to preserve Bayer phase.
pub fn raw10_full_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if y_range.is_empty() || width == 0 || height == 0 {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        let (y0, y1) = if y + 1 < height {
            (y, y + 1)
        } else if height >= 2 {
            (height - 2, height - 1)
        } else {
            (0, 0)
        };
        let top = &src[y0 * src_stride..];
        let bot = &src[y1 * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        raw10_full_luma_row(top, bot, out, width);
    }
}

fn bayer8_quad_rgb565_wb_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    lut: &Rgb565WbLut,
) {
    let top = &top[..width * 2];
    let bottom = &bottom[..width * 2];
    let dst = &mut dst[..width * 2];

    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();
    let (top_quads, top_tail) = top.as_chunks::<4>();
    let (bot_quads, bot_tail) = bottom.as_chunks::<4>();

    for ((d, t), b) in dst_pairs.iter_mut().zip(top_quads).zip(bot_quads) {
        let p0 = quad_rgb565_wb_one_const::<PATTERN>(t[0], t[1], b[0], b[1], lut) as u32;
        let p1 = quad_rgb565_wb_one_const::<PATTERN>(t[2], t[3], b[2], b[3], lut) as u32;
        let pair_le = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let px = quad_rgb565_wb_one_const::<PATTERN>(
            top_tail[0],
            top_tail[1],
            bot_tail[0],
            bot_tail[1],
            lut,
        );
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Fused 2×2 RAW8 Bayer → white-balanced half-resolution little-endian `RGB565` (`FourCc::RGBP`),
/// 2 output pixels per `u32` store using [`Rgb565WbLut`], zero `unsafe`.
///
/// With unity gains (`[256, 256, 256]`), matches [`bayer8_quad_rgb565_le_row`] bit-for-bit.
pub fn bayer8_quad_rgb565_le_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_rgb565_wb_row_impl::<0, false>(top, bottom, dst, width, lut),
        CfaOrder::Bggr => bayer8_quad_rgb565_wb_row_impl::<1, false>(top, bottom, dst, width, lut),
        CfaOrder::Grbg => bayer8_quad_rgb565_wb_row_impl::<2, false>(top, bottom, dst, width, lut),
        CfaOrder::Gbrg => bayer8_quad_rgb565_wb_row_impl::<3, false>(top, bottom, dst, width, lut),
    }
}

/// Fused 2×2 RAW8 Bayer → white-balanced half-resolution big-endian `RGB565` (`FourCc::RGBR`, SPI
/// LCD wire order), 2 output pixels per `u32` store using [`Rgb565WbLut`], zero `unsafe`.
///
/// With unity gains (`[256, 256, 256]`), matches [`bayer8_quad_rgb565_be_row`] bit-for-bit.
pub fn bayer8_quad_rgb565_be_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_quad_rgb565_wb_row_impl::<0, true>(top, bottom, dst, width, lut),
        CfaOrder::Bggr => bayer8_quad_rgb565_wb_row_impl::<1, true>(top, bottom, dst, width, lut),
        CfaOrder::Grbg => bayer8_quad_rgb565_wb_row_impl::<2, true>(top, bottom, dst, width, lut),
        CfaOrder::Gbrg => bayer8_quad_rgb565_wb_row_impl::<3, true>(top, bottom, dst, width, lut),
    }
}

/// Row-band helper: fused 2×2 RAW8 Bayer → white-balanced half-res little-endian `RGB565`
/// (`FourCc::RGBP`) over half-res output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad_rgb565_le_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_quad_rgb565_le_wb_row(top, bot, out, dst_width, pattern, lut);
    }
}

/// Row-band helper: fused 2×2 RAW8 Bayer → white-balanced half-res big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) over half-res output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_quad_rgb565_be_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        bayer8_quad_rgb565_be_wb_row(top, bot, out, dst_width, pattern, lut);
    }
}

fn raw10_quad_rgb565_wb_row_impl<const PATTERN: u8, const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    lut: &Rgb565WbLut,
) {
    let src_needed = (width / 2) * 5 + (width & 1) * 2;
    let top = &top[..src_needed];
    let bottom = &bottom[..src_needed];
    let dst = &mut dst[..width * 2];

    let groups = width / 2;
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();
    let (top_five, _) = top[..groups * 5].as_chunks::<5>();
    let (bot_five, _) = bottom[..groups * 5].as_chunks::<5>();

    for ((d, t), b) in dst_pairs.iter_mut().zip(top_five).zip(bot_five) {
        let p0 = quad_rgb565_wb_one_const::<PATTERN>(t[0], t[1], b[0], b[1], lut) as u32;
        let p1 = quad_rgb565_wb_one_const::<PATTERN>(t[2], t[3], b[2], b[3], lut) as u32;
        let pair_le = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let off = groups * 5;
        let px = quad_rgb565_wb_one_const::<PATTERN>(
            top[off],
            top[off + 1],
            bottom[off],
            bottom[off + 1],
            lut,
        );
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Fused 2×2 MIPI CSI-2 packed RAW10 → white-balanced half-resolution little-endian `RGB565`
/// (`FourCc::RGBP`) in one pass with zero intermediate buffer using [`Rgb565WbLut`].
///
/// With unity gains (`[256, 256, 256]`), matches [`raw10_quad_rgb565_le_row`] bit-for-bit.
pub fn raw10_quad_rgb565_le_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => raw10_quad_rgb565_wb_row_impl::<0, false>(top, bottom, dst, width, lut),
        CfaOrder::Bggr => raw10_quad_rgb565_wb_row_impl::<1, false>(top, bottom, dst, width, lut),
        CfaOrder::Grbg => raw10_quad_rgb565_wb_row_impl::<2, false>(top, bottom, dst, width, lut),
        CfaOrder::Gbrg => raw10_quad_rgb565_wb_row_impl::<3, false>(top, bottom, dst, width, lut),
    }
}

/// Fused 2×2 MIPI CSI-2 packed RAW10 → white-balanced half-resolution big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) in one pass with zero intermediate buffer.
///
/// With unity gains (`[256, 256, 256]`), matches [`raw10_quad_rgb565_be_row`] bit-for-bit.
pub fn raw10_quad_rgb565_be_wb_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
) {
    match pattern {
        CfaOrder::Rggb => raw10_quad_rgb565_wb_row_impl::<0, true>(top, bottom, dst, width, lut),
        CfaOrder::Bggr => raw10_quad_rgb565_wb_row_impl::<1, true>(top, bottom, dst, width, lut),
        CfaOrder::Grbg => raw10_quad_rgb565_wb_row_impl::<2, true>(top, bottom, dst, width, lut),
        CfaOrder::Gbrg => raw10_quad_rgb565_wb_row_impl::<3, true>(top, bottom, dst, width, lut),
    }
}

/// Row-band helper: fused 2×2 MIPI CSI-2 RAW10 → white-balanced half-res little-endian `RGB565`
/// (`FourCc::RGBP`) over half-res output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn raw10_quad_rgb565_le_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        raw10_quad_rgb565_le_wb_row(top, bot, out, dst_width, pattern, lut);
    }
}

/// Row-band helper: fused 2×2 MIPI CSI-2 RAW10 → white-balanced half-res big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) over half-res output rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn raw10_quad_rgb565_be_wb_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    pattern: CfaOrder,
    lut: &Rgb565WbLut,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        let out = &mut dst_band[(y - start) * dst_stride..];
        raw10_quad_rgb565_be_wb_row(top, bot, out, dst_width, pattern, lut);
    }
}

/// 8-bar full-range synthetic test pattern palette `[White, Yellow, Cyan, Green, Magenta, Red,
/// Blue, Black]` used by [`fill_bayer8_bars_row`] / [`fill_bayer8_bars_band`].
const BAYER8_BARS_RGB: [[u8; 3]; 8] = [
    [255, 255, 255],
    [255, 255, 0],
    [0, 255, 255],
    [0, 255, 0],
    [255, 0, 255],
    [255, 0, 0],
    [0, 0, 255],
    [0, 0, 0],
];

/// Returns `[even_col_sample, odd_col_sample]` for an `(r, g, b)` bar color on row `row_y` under
/// CFA mosaic `pattern`.
#[inline(always)]
const fn cfa_row_pair(rgb: [u8; 3], pattern: CfaOrder, odd_row: bool) -> [u8; 2] {
    let (r, g, b) = (rgb[0], rgb[1], rgb[2]);
    match (pattern, odd_row) {
        (CfaOrder::Rggb, false) | (CfaOrder::Gbrg, true) => [r, g],
        (CfaOrder::Rggb, true) | (CfaOrder::Gbrg, false) => [g, b],
        (CfaOrder::Bggr, false) | (CfaOrder::Grbg, true) => [b, g],
        (CfaOrder::Bggr, true) | (CfaOrder::Grbg, false) => [g, r],
    }
}

#[inline(always)]
fn fill_bayer_span_swar(span: &mut [u8], even_odd: [u8; 2], start_odd: bool) {
    let [a, b] = if start_odd {
        [even_odd[1], even_odd[0]]
    } else {
        even_odd
    };
    let oct = [a, b, a, b, a, b, a, b];
    let (octs, rest) = span.as_chunks_mut::<8>();
    for d in octs {
        *d = oct;
    }
    let quad = [a, b, a, b];
    let (quads, tail) = rest.as_chunks_mut::<4>();
    for d in quads {
        *d = quad;
    }
    for (i, d) in tail.iter_mut().enumerate() {
        *d = if (i & 1) == 0 { a } else { b };
    }
}

/// Generates one synthetic 8-bar `RAW8` Bayer test-pattern row (`[White, Yellow, Cyan, Green,
/// Magenta, Red, Blue, Black]`) for CFA mosaic `pattern` at frame row index `row_y`, using 32-bit
/// / 64-bit SWAR pattern fills (zero division, zero floats, zero `unsafe`).
pub fn fill_bayer8_bars_row(dst: &mut [u8], width: usize, pattern: CfaOrder, row_y: usize) {
    if width == 0 {
        return;
    }
    let dst = &mut dst[..width];
    let odd_row = (row_y & 1) != 0;
    for (bar, &rgb) in BAYER8_BARS_RGB.iter().enumerate() {
        let x0 = (bar * width) >> 3;
        let x1 = ((bar + 1) * width) >> 3;
        if x0 < x1 {
            let pair = cfa_row_pair(rgb, pattern, odd_row);
            fill_bayer_span_swar(&mut dst[x0..x1], pair, (x0 & 1) != 0);
        }
    }
}

/// Row-band helper: generates a synthetic 8-bar `RAW8` Bayer test-pattern band (`[White, Yellow,
/// Cyan, Green, Magenta, Red, Blue, Black]`) over frame rows `y_range` for any `CfaOrder`
/// (`Rggb`, `Bggr`, `Grbg`, `Gbrg`), so any MCU or host can self-test ISP demosaic, AE/AWB, and
/// gamma pipelines with zero external assets.
///
/// `dst_band` covers only rows `y_range` (row `y` written at `(y - y_range.start) * dst_stride`)
/// with exact N-core split parity. Zero floats, zero division, zero `unsafe`, zero allocation.
pub fn fill_bayer8_bars_band(
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        fill_bayer8_bars_row(&mut dst_band[(y - start) * dst_stride..], width, pattern, y);
    }
}

#[inline(always)]
fn build_wb_u8_lut(gain_q8: u16) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let g = gain_q8 as u32;
    let mut i = 0usize;
    while i < 256 {
        let v = ((i as u32) * g + 128) >> 8;
        lut[i] = if v > 255 { 255 } else { v as u8 };
        i += 1;
    }
    lut
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer_cell_matches_gate<const PATTERN: u8>(
    tl: u8,
    tr: u8,
    bl: u8,
    br: u8,
    r_lut: &[u8; 256],
    g_lut: &[u8; 256],
    b_lut: &[u8; 256],
    gate: ColorGate,
) -> bool {
    let (r_raw, g0, g1, b_raw) = match PATTERN {
        0 => (tl, tr, bl, br), // Rggb
        1 => (br, tr, bl, tl), // Bggr
        2 => (tr, tl, br, bl), // Grbg
        _ => (bl, tl, br, tr), // Gbrg
    };
    let g_avg = ((g0 as usize) + (g1 as usize)) >> 1;
    gate.matches_rgb8(r_lut[r_raw as usize], g_lut[g_avg], b_lut[b_raw as usize])
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_half_color_mask_wb_row_u32_impl<const PATTERN: u8>(
    top: &[u32],
    bot: &[u32],
    dst: &mut [u32],
    out_words: usize,
    r_lut: &[u8; 256],
    g_lut: &[u8; 256],
    b_lut: &[u8; 256],
    gate: ColorGate,
) {
    for (wx, d) in dst[..out_words].iter_mut().enumerate() {
        let ti = wx * 2;
        let t0 = top[ti];
        let b0 = bot[ti];
        let t1 = top[ti + 1];
        let b1 = bot[ti + 1];

        let m0 = if bayer_cell_matches_gate::<PATTERN>(
            (t0 & 0xFF) as u8,
            ((t0 >> 8) & 0xFF) as u8,
            (b0 & 0xFF) as u8,
            ((b0 >> 8) & 0xFF) as u8,
            r_lut,
            g_lut,
            b_lut,
            gate,
        ) {
            0x0000_00FFu32
        } else {
            0
        };
        let m1 = if bayer_cell_matches_gate::<PATTERN>(
            ((t0 >> 16) & 0xFF) as u8,
            (t0 >> 24) as u8,
            ((b0 >> 16) & 0xFF) as u8,
            (b0 >> 24) as u8,
            r_lut,
            g_lut,
            b_lut,
            gate,
        ) {
            0x0000_FF00u32
        } else {
            0
        };
        let m2 = if bayer_cell_matches_gate::<PATTERN>(
            (t1 & 0xFF) as u8,
            ((t1 >> 8) & 0xFF) as u8,
            (b1 & 0xFF) as u8,
            ((b1 >> 8) & 0xFF) as u8,
            r_lut,
            g_lut,
            b_lut,
            gate,
        ) {
            0x00FF_0000u32
        } else {
            0
        };
        let m3 = if bayer_cell_matches_gate::<PATTERN>(
            ((t1 >> 16) & 0xFF) as u8,
            (t1 >> 24) as u8,
            ((b1 >> 16) & 0xFF) as u8,
            (b1 >> 24) as u8,
            r_lut,
            g_lut,
            b_lut,
            gate,
        ) {
            0xFF00_0000u32
        } else {
            0
        };
        *d = m0 | m1 | m2 | m3;
    }
}

/// Aligned-`u32` half-resolution (2×2 cell → 1 mask byte) RAW8 Bayer (`Rggb`/`Bggr`/`Grbg`/`Gbrg`)
/// → white-balanced binary `R8` (`0x00`/`0xFF`) color-target mask over half-res output rows
/// `y_range`, with **zero intermediate RGB buffer** and **exact N-core band split parity**.
///
/// Precomputes three 256-byte WB gain tables on the stack (768 B total) from `gains_q8`
/// (`[r_gain_q8, g_gain_q8, b_gain_q8]`, `256 == 1.0×`), reads 4 aligned `u32` words (two 2-row
/// Bayer quads) per 4 output pixels, evaluates [`ColorGate::matches_rgb8`], and writes 1 aligned
/// `u32` (`sb = 0` on RV32) ready to feed directly into [`crate::mcu::r8_erode_3x3_band`],
/// [`crate::mcu::r8_dilate_3x3_band`], and [`crate::mcu::r8_find_blobs`].
///
/// Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_half_color_mask_wb_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    dst_width: usize,
    pattern: CfaOrder,
    gains_q8: [u16; 3],
    gate: ColorGate,
    y_range: Range<usize>,
) {
    assert!(
        (dst_width & 3) == 0,
        "dst_width {dst_width} must be a multiple of 4 for aligned u32 half-res Bayer8 color mask"
    );
    if y_range.is_empty() || dst_width == 0 {
        return;
    }
    let out_words = dst_width / 4;
    let in_words = dst_width / 2;
    assert!(
        src_stride_u32 >= in_words && dst_stride_u32 >= out_words,
        "u32 strides ({src_stride_u32}, {dst_stride_u32}) smaller than ({in_words}, {out_words})"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (2 * y_range.end - 1) * src_stride_u32 + in_words,
        "src len {} too small for half-res y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride_u32 + out_words,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    let r_lut = build_wb_u8_lut(gains_q8[0]);
    let g_lut = build_wb_u8_lut(gains_q8[1]);
    let b_lut = build_wb_u8_lut(gains_q8[2]);
    let start = y_range.start;

    for y in y_range {
        let top = &src[(2 * y) * src_stride_u32..(2 * y) * src_stride_u32 + in_words];
        let bot = &src[(2 * y + 1) * src_stride_u32..(2 * y + 1) * src_stride_u32 + in_words];
        let out =
            &mut dst_band[(y - start) * dst_stride_u32..(y - start) * dst_stride_u32 + out_words];
        match pattern {
            CfaOrder::Rggb => bayer8_half_color_mask_wb_row_u32_impl::<0>(
                top, bot, out, out_words, &r_lut, &g_lut, &b_lut, gate,
            ),
            CfaOrder::Bggr => bayer8_half_color_mask_wb_row_u32_impl::<1>(
                top, bot, out, out_words, &r_lut, &g_lut, &b_lut, gate,
            ),
            CfaOrder::Grbg => bayer8_half_color_mask_wb_row_u32_impl::<2>(
                top, bot, out, out_words, &r_lut, &g_lut, &b_lut, gate,
            ),
            CfaOrder::Gbrg => bayer8_half_color_mask_wb_row_u32_impl::<3>(
                top, bot, out, out_words, &r_lut, &g_lut, &b_lut, gate,
            ),
        }
    }
}

/// Overflow-proof pure-32-bit `round(num * scale / den)` clamped to `[min_out, max_out]` (zero
/// `u64` division on RV32).
#[inline(always)]
const fn ratio_scaled_u32(
    mut num: u32,
    mut den: u32,
    scale_shift: u32,
    min_out: u16,
    max_out: u16,
    default_out: u16,
) -> u16 {
    if num == 0 || den == 0 {
        return default_out;
    }
    let limit = u32::MAX >> (scale_shift + 1);
    while num > limit {
        num >>= 1;
        den >>= 1;
    }
    if den == 0 {
        return max_out;
    }
    let q = ((num << scale_shift) + (den >> 1)) / den;
    if q < min_out as u32 {
        min_out
    } else if q > max_out as u32 {
        max_out
    } else {
        q as u16
    }
}

/// Pure-32-bit single-pass raw Bayer8 3A (AE + AWB + Autofocus) statistics produced by
/// [`bayer8_3a_stats_band`].
///
/// All accumulators are `u32` (overflow-free without 64-bit math) and combine associatively across
/// N-core `cell_y_range` bands via [`Self::merge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bayer3aStats {
    /// Number of 2×2 Bayer cells accumulated.
    pub cell_count: u32,
    /// Sum of 8-bit luma `(R + 2*G + B) >> 2` across all sampled cells.
    pub luma_sum: u32,
    /// Center-weighted luma sum (`2×` weight inside the central 50%×50% ROI, `1×` outside).
    pub weighted_luma_sum: u32,
    /// Sum of AE weights corresponding to [`Self::weighted_luma_sum`].
    pub weight_sum: u32,
    /// Count of sampled cells with luma `<= shadow_clip_max`.
    pub shadow_clipped: u32,
    /// Count of sampled cells with `max(R, G, B) >= highlight_clip_min`.
    pub highlight_clipped: u32,
    /// Sum of 8-bit R samples across all sampled cells (for gray-world AWB).
    pub r_sum: u32,
    /// Sum of 8-bit averaged G samples (`(G0 + G1) >> 1`) across all sampled cells.
    pub g_sum: u32,
    /// Sum of 8-bit B samples across all sampled cells (for gray-world AWB).
    pub b_sum: u32,
    /// 32-bin luma histogram (`luma >> 3`, covering `0..=255` in 8-level bins).
    pub hist: [u32; 32],
    /// Brenner horizontal + vertical focus-sharpness gradient score (saturated `u32`, peaks at
    /// optimal lens focus for voice-coil autofocus sweeps).
    pub focus_score: u32,
    /// Number of Brenner gradient samples accumulated into [`Self::focus_score`].
    pub focus_samples: u32,
}

impl Bayer3aStats {
    /// Empty zeroed 3A statistics accumulator.
    pub const EMPTY: Self = Self {
        cell_count: 0,
        luma_sum: 0,
        weighted_luma_sum: 0,
        weight_sum: 0,
        shadow_clipped: 0,
        highlight_clipped: 0,
        r_sum: 0,
        g_sum: 0,
        b_sum: 0,
        hist: [0u32; 32],
        focus_score: 0,
        focus_samples: 0,
    };

    /// Associatively merges two [`Bayer3aStats`] bands into a single combined frame statistic.
    #[inline]
    pub const fn merge(&self, other: &Self) -> Self {
        let mut hist = [0u32; 32];
        let mut i = 0usize;
        while i < 32 {
            hist[i] = self.hist[i].saturating_add(other.hist[i]);
            i += 1;
        }
        Self {
            cell_count: self.cell_count.saturating_add(other.cell_count),
            luma_sum: self.luma_sum.saturating_add(other.luma_sum),
            weighted_luma_sum: self
                .weighted_luma_sum
                .saturating_add(other.weighted_luma_sum),
            weight_sum: self.weight_sum.saturating_add(other.weight_sum),
            shadow_clipped: self.shadow_clipped.saturating_add(other.shadow_clipped),
            highlight_clipped: self
                .highlight_clipped
                .saturating_add(other.highlight_clipped),
            r_sum: self.r_sum.saturating_add(other.r_sum),
            g_sum: self.g_sum.saturating_add(other.g_sum),
            b_sum: self.b_sum.saturating_add(other.b_sum),
            hist,
            focus_score: self.focus_score.saturating_add(other.focus_score),
            focus_samples: self.focus_samples.saturating_add(other.focus_samples),
        }
    }

    /// Pure-32-bit unweighted mean luma (`0..=255`).
    #[inline(always)]
    pub const fn mean_luma(&self) -> u8 {
        if self.cell_count == 0 {
            return 0;
        }
        let m = self.luma_sum.saturating_add(self.cell_count >> 1) / self.cell_count;
        if m > 255 { 255 } else { m as u8 }
    }

    /// Pure-32-bit center-weighted mean luma (`0..=255`) for AE control loops.
    #[inline(always)]
    pub const fn weighted_mean_luma(&self) -> u8 {
        if self.weight_sum == 0 {
            return 0;
        }
        let m = self.weighted_luma_sum.saturating_add(self.weight_sum >> 1) / self.weight_sum;
        if m > 255 { 255 } else { m as u8 }
    }

    /// Pure-32-bit mean Brenner focus sharpness per gradient sample (scale-invariant across ROI
    /// sizes and cell strides).
    #[inline(always)]
    pub const fn mean_focus_score(&self) -> u32 {
        match self.focus_score.checked_div(self.focus_samples) {
            Some(v) => v,
            None => 0,
        }
    }

    /// Derives pure-32-bit gray-world Q8 white-balance gains `[r_gain_q8, g_gain_q8, b_gain_q8]`
    /// (`g_gain_q8 == 256` = 1.0× reference, `r` and `b` clamped to `[128, max_gain_q8.max(256)]`)
    /// without 64-bit division.
    #[inline(always)]
    pub const fn gray_world_gains_q8(&self, max_gain_q8: u16) -> [u16; 3] {
        let cap = if max_gain_q8 < 256 { 256 } else { max_gain_q8 };
        let r_gain = ratio_scaled_u32(self.g_sum, self.r_sum, 8, 128, cap, 256);
        let b_gain = ratio_scaled_u32(self.g_sum, self.b_sum, 8, 128, cap, 256);
        [r_gain, 256, b_gain]
    }
}

impl Default for Bayer3aStats {
    #[inline(always)]
    fn default() -> Self {
        Self::EMPTY
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_3a_stats_band_impl<const PATTERN: u8>(
    src: &[u8],
    src_stride: usize,
    half_w: usize,
    half_h: usize,
    step: usize,
    shadow_clip_max: u8,
    highlight_clip_min: u8,
    cell_y_range: Range<usize>,
) -> Bayer3aStats {
    let mut stats = Bayer3aStats::EMPTY;
    let roi_x0 = half_w / 4;
    let roi_x1 = (3 * half_w) / 4;
    let roi_y0 = half_h / 4;
    let roi_y1 = (3 * half_h) / 4;
    let shadow_u = shadow_clip_max as u32;
    let hi_u = highlight_clip_min as u32;

    for cy in cell_y_range {
        if cy % step != 0 {
            continue;
        }
        let top = &src[(2 * cy) * src_stride..(2 * cy) * src_stride + half_w * 2];
        let bot = &src[(2 * cy + 1) * src_stride..(2 * cy + 1) * src_stride + half_w * 2];
        let has_v_brenner = cy + 2 * step < half_h;
        let (vtop, vbot) = if has_v_brenner {
            let vy = cy + 2 * step;
            (
                &src[(2 * vy) * src_stride..(2 * vy) * src_stride + half_w * 2],
                &src[(2 * vy + 1) * src_stride..(2 * vy + 1) * src_stride + half_w * 2],
            )
        } else {
            (top, bot)
        };
        let in_roi_y = cy >= roi_y0 && cy < roi_y1;

        let mut g_prev2 = 0u32;
        let mut g_prev1 = 0u32;
        let mut col_idx = 0usize;
        let mut cx = 0usize;
        while cx < half_w {
            let x2 = cx * 2;
            let tl = top[x2] as u32;
            let tr = top[x2 + 1] as u32;
            let bl = bot[x2] as u32;
            let br = bot[x2 + 1] as u32;

            let (r, g0, g1, b) = match PATTERN {
                0 => (tl, tr, bl, br), // Rggb
                1 => (br, tr, bl, tl), // Bggr
                2 => (tr, tl, br, bl), // Grbg
                _ => (bl, tl, br, tr), // Gbrg
            };
            let g = (g0 + g1) >> 1;
            let luma = (r + (g << 1) + b) >> 2;

            stats.cell_count += 1;
            stats.luma_sum += luma;
            let w = if in_roi_y && cx >= roi_x0 && cx < roi_x1 {
                2u32
            } else {
                1u32
            };
            stats.weighted_luma_sum += luma * w;
            stats.weight_sum += w;

            if luma <= shadow_u {
                stats.shadow_clipped += 1;
            }
            if r >= hi_u || g >= hi_u || b >= hi_u {
                stats.highlight_clipped += 1;
            }
            stats.r_sum += r;
            stats.g_sum += g;
            stats.b_sum += b;
            stats.hist[(luma >> 3) as usize] += 1;

            // Horizontal 2-step Brenner sharpness on averaged green (zero extra loads).
            if col_idx >= 2 {
                let dg = g.abs_diff(g_prev2);
                stats.focus_score = stats.focus_score.saturating_add((dg * dg) >> 4);
                stats.focus_samples += 1;
            }
            g_prev2 = g_prev1;
            g_prev1 = g;

            // Vertical 2-step Brenner sharpness on averaged green (band-split invariant).
            if has_v_brenner {
                let (vg0, vg1) = match PATTERN {
                    0 | 1 => (vtop[x2 + 1] as u32, vbot[x2] as u32),
                    _ => (vtop[x2] as u32, vbot[x2 + 1] as u32),
                };
                let vg = (vg0 + vg1) >> 1;
                let dg = vg.abs_diff(g);
                stats.focus_score = stats.focus_score.saturating_add((dg * dg) >> 4);
                stats.focus_samples += 1;
            }

            col_idx += 1;
            cx += step;
        }
    }

    stats
}

/// Single-pass raw Bayer8 3A metering (AE + AWB + Brenner autofocus sharpness) over half-resolution
/// 2×2 cell rows `cell_y_range`, supporting all four CFA orders (`Rggb`, `Bggr`, `Grbg`, `Gbrg`)
/// and **exact N-core band split parity** via [`Bayer3aStats::merge`].
///
/// - `step_cells`: sampling stride in 2×2 Bayer cells (`1` = every cell, `2` = every 2nd cell in
///   X and Y; rows are sampled when `cy % step == 0` so arbitrary `cell_y_range` splits merge
///   bit-for-bit identically to a single full-frame pass).
/// - Computes unweighted and center-weighted luma sums, shadow/highlight clipped counts, a 32-bin
///   luma histogram (directly renderable via [`crate::mcu::draw_exposure_histogram_rgb565`]),
///   gray-world R/G/B sums, and horizontal + vertical Brenner focus sharpness.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit math, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_3a_stats_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    pattern: CfaOrder,
    step_cells: usize,
    shadow_clip_max: u8,
    highlight_clip_min: u8,
    cell_y_range: Range<usize>,
) -> Bayer3aStats {
    let half_w = src_width / 2;
    let half_h = src_height / 2;
    assert!(
        cell_y_range.end <= half_h,
        "cell_y_range end {} exceeds half_height {}",
        cell_y_range.end,
        half_h
    );
    if half_w == 0 || half_h == 0 || cell_y_range.is_empty() {
        return Bayer3aStats::EMPTY;
    }
    assert!(
        src_stride >= half_w * 2,
        "src_stride {src_stride} smaller than usable Bayer width {}",
        half_w * 2
    );
    assert!(
        src.len() >= (2 * half_h - 1) * src_stride + half_w * 2,
        "src len {} too small for {}x{} stride {}",
        src.len(),
        src_width,
        src_height,
        src_stride
    );
    let step = step_cells.max(1);
    match pattern {
        CfaOrder::Rggb => bayer8_3a_stats_band_impl::<0>(
            src,
            src_stride,
            half_w,
            half_h,
            step,
            shadow_clip_max,
            highlight_clip_min,
            cell_y_range,
        ),
        CfaOrder::Bggr => bayer8_3a_stats_band_impl::<1>(
            src,
            src_stride,
            half_w,
            half_h,
            step,
            shadow_clip_max,
            highlight_clip_min,
            cell_y_range,
        ),
        CfaOrder::Grbg => bayer8_3a_stats_band_impl::<2>(
            src,
            src_stride,
            half_w,
            half_h,
            step,
            shadow_clip_max,
            highlight_clip_min,
            cell_y_range,
        ),
        CfaOrder::Gbrg => bayer8_3a_stats_band_impl::<3>(
            src,
            src_stride,
            half_w,
            half_h,
            step,
            shadow_clip_max,
            highlight_clip_min,
            cell_y_range,
        ),
    }
}

#[inline(always)]
const fn fix_spike_4n(c: u8, n0: u8, n1: u8, n2: u8, n3: u8, thresh: u16) -> (u8, bool) {
    let min01 = if n0 <= n1 { n0 } else { n1 };
    let max01 = if n0 >= n1 { n0 } else { n1 };
    let min23 = if n2 <= n3 { n2 } else { n3 };
    let max23 = if n2 >= n3 { n2 } else { n3 };
    let n_min = (if min01 <= min23 { min01 } else { min23 }) as u16;
    let n_max = (if max01 >= max23 { max01 } else { max23 }) as u16;
    let cu = c as u16;
    if cu > n_max + thresh || cu + thresh < n_min {
        let sum = (n0 as u16) + (n1 as u16) + (n2 as u16) + (n3 as u16);
        let med = ((sum - n_min - n_max + 1) >> 1) as u8;
        (med, true)
    } else {
        (c, false)
    }
}

/// Edge-preserving same-CFA hot- & dead-pixel suppressor for raw Bayer8 (`Rggb`, `Bggr`, `Grbg`,
/// `Gbrg`) over frame rows `y_range`, with **exact N-core band split parity**.
///
/// For each pixel `(x, y)`:
/// - On green sites (`Gr`/`Gb`), inspects the 4 closest diagonal same-CFA green neighbors
///   `(x ± 1, y ± 1)` (distance `sqrt(2)`).
/// - On red/blue sites (`R`/`B`), inspects the 4 cardinal same-CFA neighbors `(x ± 2, y)` and
///   `(x, y ± 2)`.
/// - Replaces `c` with the exact 4-neighbor median only when `c > max(neighbors) + spike_thresh`
///   (isolated hot defect) or `c + spike_thresh < min(neighbors)` (isolated dead defect), leaving
///   real high-contrast edges and corners untouched.
///
/// Returns the count of suppressed defect pixels in `y_range` (associatively summable across
/// N-core bands). Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero
/// `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_hot_pixel_fix_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    spike_thresh: u8,
    y_range: Range<usize>,
) -> u32 {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if width == 0 || height == 0 || y_range.is_empty() {
        return 0;
    }
    assert!(
        src_stride >= width && dst_stride >= width,
        "strides ({src_stride}, {dst_stride}) smaller than width {width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (height - 1) * src_stride + width
            && dst_band.len() >= (rows - 1) * dst_stride + width,
        "buffer lengths too small for {width}x{height} y_range {:?}",
        y_range
    );

    let y_start = y_range.start;
    // Green pixels satisfy `(x ^ y) & 1 == green_xor`: 1 for Rggb/Bggr, 0 for Grbg/Gbrg.
    let green_xor = match pattern {
        CfaOrder::Rggb | CfaOrder::Bggr => 1usize,
        CfaOrder::Grbg | CfaOrder::Gbrg => 0usize,
    };
    let thresh = spike_thresh as u16;
    let mut fixed = 0u32;

    for y in y_range {
        let r_cur = &src[y * src_stride..y * src_stride + width];
        let drow = &mut dst_band[(y - y_start) * dst_stride..(y - y_start) * dst_stride + width];

        // If the image is smaller than 3x3, copy row directly (no 4-neighbor same-CFA ring).
        if width < 3 || height < 3 {
            drow.copy_from_slice(r_cur);
            continue;
        }

        let y_m2 = if y >= 2 { y - 2 } else { y + 2 };
        let y_p2 = if y + 2 < height { y + 2 } else { y - 2 };
        let y_m1 = if y >= 1 { y - 1 } else { 1 };
        let y_p1 = if y + 1 < height { y + 1 } else { height - 2 };

        let rm2 = &src[y_m2 * src_stride..y_m2 * src_stride + width];
        let rp2 = &src[y_p2 * src_stride..y_p2 * src_stride + width];
        let rm1 = &src[y_m1 * src_stride..y_m1 * src_stride + width];
        let rp1 = &src[y_p1 * src_stride..y_p1 * src_stride + width];

        let green_parity_x = (y & 1) ^ green_xor;

        // Left border (x = 0, 1).
        for x in 0..2usize {
            let c = r_cur[x];
            let (out_px, hit) = if (x & 1) == green_parity_x {
                let xm1 = if x >= 1 { x - 1 } else { 1 };
                let xp1 = x + 1;
                fix_spike_4n(c, rm1[xm1], rm1[xp1], rp1[xm1], rp1[xp1], thresh)
            } else {
                let xp2 = if x + 2 < width { x + 2 } else { x };
                fix_spike_4n(c, r_cur[xp2], r_cur[xp2], rm2[x], rp2[x], thresh)
            };
            drow[x] = out_px;
            if hit {
                fixed += 1;
            }
        }

        // Fast branchless-parity interior (x = 2..width-2), stepping by pairs (G/RB or RB/G).
        let int_end = width - 2;
        for x in 2..int_end {
            let c = r_cur[x];
            let (out_px, hit) = if (x & 1) == green_parity_x {
                fix_spike_4n(c, rm1[x - 1], rm1[x + 1], rp1[x - 1], rp1[x + 1], thresh)
            } else {
                fix_spike_4n(c, r_cur[x - 2], r_cur[x + 2], rm2[x], rp2[x], thresh)
            };
            drow[x] = out_px;
            if hit {
                fixed += 1;
            }
        }

        // Right border (x = width-2, width-1).
        for x in int_end.max(2)..width {
            let c = r_cur[x];
            let (out_px, hit) = if (x & 1) == green_parity_x {
                let xm1 = x - 1;
                let xp1 = if x + 1 < width { x + 1 } else { x - 1 };
                fix_spike_4n(c, rm1[xm1], rm1[xp1], rp1[xm1], rp1[xp1], thresh)
            } else {
                let xm2 = x - 2;
                fix_spike_4n(c, r_cur[xm2], r_cur[xm2], rm2[x], rp2[x], thresh)
            };
            drow[x] = out_px;
            if hit {
                fixed += 1;
            }
        }
    }

    fixed
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bayer8_resize_to_rgb_i8_wb_impl<const CFA: u8>(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    wb_gains_q8: [u16; 3],
    dst_band: &mut [i8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    mode: RgbI8NormMode,
    dst_y_range: Range<usize>,
) {
    assert!(
        (src_w & 1) == 0 && (src_h & 1) == 0,
        "Bayer8 src dimensions ({src_w}x{src_h}) must be even"
    );
    assert!(
        dst_y_range.end <= dst_h,
        "dst_y_range {:?} exceeds dst_h {dst_h}",
        dst_y_range
    );
    if dst_w == 0 || dst_h == 0 || dst_y_range.is_empty() {
        return;
    }
    assert!(
        src_w > 0 && src_h > 0,
        "Bayer8 src dimensions ({src_w}x{src_h}) must be non-zero"
    );
    let dst_row_elems = dst_w * 3;
    assert!(
        src_stride >= src_w && dst_stride >= dst_row_elems,
        "strides ({src_stride}, {dst_stride}) too small for ({src_w}, {dst_row_elems})"
    );
    let rows = dst_y_range.end - dst_y_range.start;
    assert!(
        src.len() >= (src_h - 1) * src_stride + src_w
            && dst_band.len() >= (rows - 1) * dst_stride + dst_row_elems,
        "buffer lengths too small for {src_w}x{src_h} -> {dst_w}x{dst_h} dst_y_range {:?}",
        dst_y_range
    );

    // Precompute 3 compact 256-byte LUTs fusing Q8 white-balance gain + i8 quantization:
    // zero multiplies, zero clamps, and zero intermediate RGB buffers in the inner pixel loop.
    let (means, scales) = match mode {
        RgbI8NormMode::Symmetric => ([128i32; 3], [256i32; 3]),
        RgbI8NormMode::AffineQ8 { mean, scale_q8 } => (
            [mean[0] as i32, mean[1] as i32, mean[2] as i32],
            [scale_q8[0] as i32, scale_q8[1] as i32, scale_q8[2] as i32],
        ),
    };
    let mut r_lut = [0i8; 256];
    let mut g_lut = [0i8; 256];
    let mut b_lut = [0i8; 256];
    for i in 0..256usize {
        let s = i as u8;
        let rw = gain_q8_u8(s, wb_gains_q8[0]) as u32;
        let gw = gain_q8_u8(s, wb_gains_q8[1]) as u32;
        let bw = gain_q8_u8(s, wb_gains_q8[2]) as u32;
        r_lut[i] = quant_affine_q8_byte(rw, means[0], scales[0]) as i8;
        g_lut[i] = quant_affine_q8_byte(gw, means[1], scales[1]) as i8;
        b_lut[i] = quant_affine_q8_byte(bw, means[2], scales[2]) as i8;
    }

    let cell_w = (src_w / 2) as u32;
    let cell_h = (src_h / 2) as u32;

    let den_x = dst_w as u32;
    let q_x = cell_w / den_x;
    let r_x = cell_w - q_x * den_x;

    let den_y = dst_h as u32;
    let q_y = cell_h / den_y;
    let r_y = cell_h - q_y * den_y;

    let y_start = dst_y_range.start;
    let (mut sy_cell, mut err_y) = bresenham_init_u32(y_start as u32, q_y, r_y, den_y);
    let mut has_prev = false;
    let mut prev_sy_cell = 0u32;

    for y in dst_y_range {
        let out_y = y - y_start;
        if has_prev && sy_cell == prev_sy_cell {
            let prev_off = (out_y - 1) * dst_stride;
            let cur_off = out_y * dst_stride;
            let (head, tail) = dst_band.split_at_mut(cur_off);
            let prev_row = &head[prev_off..prev_off + dst_row_elems];
            let cur_row = &mut tail[..dst_row_elems];
            cur_row.copy_from_slice(prev_row);
        } else {
            let sy0 = (sy_cell as usize) << 1;
            let top = &src[sy0 * src_stride..sy0 * src_stride + src_w];
            let bot = &src[(sy0 + 1) * src_stride..(sy0 + 1) * src_stride + src_w];
            let drow = &mut dst_band[out_y * dst_stride..out_y * dst_stride + dst_row_elems];
            let (d_pix, _) = drow.as_chunks_mut::<3>();

            let mut sx_cell = 0u32;
            let mut err_x = 0u32;
            for dst_rgb in d_pix {
                let x2 = (sx_cell as usize) << 1;
                let t0 = top[x2] as usize;
                let t1 = top[x2 + 1] as usize;
                let b0 = bot[x2] as usize;
                let b1 = bot[x2 + 1] as usize;
                let (r_raw, g1, g2, b_raw) = match CFA {
                    0 => (t0, t1, b0, b1), // Rggb
                    1 => (b1, t1, b0, t0), // Bggr
                    2 => (t1, t0, b1, b0), // Grbg
                    _ => (b0, t0, b1, t1), // Gbrg
                };
                let g_raw = (g1 + g2 + 1) >> 1;
                *dst_rgb = [r_lut[r_raw], g_lut[g_raw], b_lut[b_raw]];
                (sx_cell, err_x) = bresenham_step_u32(sx_cell, err_x, q_x, r_x, den_x);
            }
            has_prev = true;
            prev_sy_cell = sy_cell;
        }
        (sy_cell, err_y) = bresenham_step_u32(sy_cell, err_y, q_y, r_y, den_y);
    }
}

/// Fused single-pass direct raw `Bayer8` (`RGGB`/`BGGR`/`GRBG`/`GBRG`) 2×2-cell demosaic +
/// Q8 white-balance + arbitrary-ratio Bresenham resize → packed `dst_w × dst_h × 3` quantized `i8`
/// inference tensor over output rows `dst_y_range`, with **zero intermediate `RGB565`/`RGB888`
/// buffer** and **exact N-core band split parity**.
///
/// Uses three stack-resident 256-byte channel LUTs fusing `wb_gains_q8` (`[r, g, b]`,
/// `256 == 1.0×`) and [`RgbI8NormMode`] (`Symmetric` or per-channel `AffineQ8`), with zero
/// per-pixel division, zero floats, zero 64-bit math, zero heap allocation, and zero `unsafe`.
/// `src_w` and `src_h` must be even; `dst_w` and `dst_h` may be any dimensions.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_resize_to_rgb_i8_wb_band(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    pattern: CfaOrder,
    wb_gains_q8: [u16; 3],
    dst_band: &mut [i8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    mode: RgbI8NormMode,
    dst_y_range: Range<usize>,
) {
    match pattern {
        CfaOrder::Rggb => bayer8_resize_to_rgb_i8_wb_impl::<0>(
            src,
            src_stride,
            src_w,
            src_h,
            wb_gains_q8,
            dst_band,
            dst_stride,
            dst_w,
            dst_h,
            mode,
            dst_y_range,
        ),
        CfaOrder::Bggr => bayer8_resize_to_rgb_i8_wb_impl::<1>(
            src,
            src_stride,
            src_w,
            src_h,
            wb_gains_q8,
            dst_band,
            dst_stride,
            dst_w,
            dst_h,
            mode,
            dst_y_range,
        ),
        CfaOrder::Grbg => bayer8_resize_to_rgb_i8_wb_impl::<2>(
            src,
            src_stride,
            src_w,
            src_h,
            wb_gains_q8,
            dst_band,
            dst_stride,
            dst_w,
            dst_h,
            mode,
            dst_y_range,
        ),
        CfaOrder::Gbrg => bayer8_resize_to_rgb_i8_wb_impl::<3>(
            src,
            src_stride,
            src_w,
            src_h,
            wb_gains_q8,
            dst_band,
            dst_stride,
            dst_w,
            dst_h,
            mode,
            dst_y_range,
        ),
    }
}

/// Pure-integer radial lens-shading / vignette correction model evaluated per 2×2 Bayer cell:
/// `gain_q8(r²) = (256 + ((k2_q8 * r2_q8 + 128) >> 8) + ((k4_q8 * r4_q8 + 128) >> 8)).clamp(256, max_gain_q8)`
/// where `r² = ((x - cx)² + (y - cy)²) / R_max²` in Q8 (`256 == 1.0` at the farthest corner).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VignetteModelQ8 {
    /// Optical center X in full-resolution Bayer pixels.
    pub cx: i16,
    /// Optical center Y in full-resolution Bayer pixels.
    pub cy: i16,
    /// Quadratic radial gain term in Q8 (`256 == +1.0×` at corner `r = 1.0`).
    pub k2_q8: u16,
    /// Quartic radial gain term in Q8 (`256 == +1.0×` at corner `r = 1.0`).
    pub k4_q8: u16,
    /// Maximum clamped gain in Q8 (`256 == 1.0×`, e.g. `768 == 3.0×`, `1024 == 4.0×`).
    pub max_gain_q8: u16,
}

impl VignetteModelQ8 {
    /// Unity (no-op) radial gain model centered at `(width / 2, height / 2)`.
    #[inline(always)]
    pub const fn identity(width: usize, height: usize) -> Self {
        Self {
            cx: (width / 2) as i16,
            cy: (height / 2) as i16,
            k2_q8: 0,
            k4_q8: 0,
            max_gain_q8: 256,
        }
    }
}

#[inline(always)]
const fn scale_byte_q8_u32(b: u32, gain_q8: u32) -> u32 {
    let v = (b * gain_q8 + 128) >> 8;
    if v > 255 { 255 } else { v }
}

#[inline(always)]
const fn vignette_eval_gain_q8(
    dx_abs: u32,
    dy_abs: u32,
    r_shift: u32,
    inv_rmax2_q28: u32,
    k2: u32,
    k4: u32,
    max_gain: u32,
) -> u32 {
    let dxs = dx_abs >> r_shift;
    let dys = dy_abs >> r_shift;
    let r_sq_s = dxs * dxs + dys * dys;
    let r2_q8 = (r_sq_s.saturating_mul(inv_rmax2_q28) + (1u32 << 19)) >> 20;
    let r2_clamped = if r2_q8 > 256 { 256 } else { r2_q8 };
    let r4_q8 = (r2_clamped * r2_clamped + 128) >> 8;
    let g = 256u32 + ((k2 * r2_clamped + 128) >> 8) + ((k4 * r4_q8 + 128) >> 8);
    if g > max_gain { max_gain } else { g }
}

/// Pure-32-bit radial lens-shading / vignette correction on raw `Bayer8` images over 2×2 cell rows
/// `cell_y_range` (`0..height / 2`), with **`sb = 0` aligned-`u32` stores** and **exact N-core
/// band split parity**.
///
/// Applies the exact same Q8 radial gain `(1 + k2*r² + k4*r⁴)` uniformly to all four CFA pixels
/// `(R, Gr, Gb, B)` of each 2×2 Bayer cell — preserving exact chromaticity / color ratios while
/// recovering dim wide-angle lens corners — with zero per-pixel division, zero floats, zero 64-bit
/// math, zero heap allocation, and zero `unsafe`.
///
/// `width` must be a multiple of 4 (`src_stride_u32 >= width / 4`, `dst_stride_u32 >= width / 4`),
/// `height` must be even, and `dst_band` holds `2 * (cell_y_range.end - cell_y_range.start)` full
/// Bayer rows starting at `cell_y_range.start * 2`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_vignette_gain_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    width: usize,
    height: usize,
    model: VignetteModelQ8,
    cell_y_range: Range<usize>,
) {
    assert!(
        (width & 3) == 0 && (height & 1) == 0,
        "Bayer8 dimensions ({width}x{height}) must have width%4==0 and height%2==0"
    );
    let cell_h = height / 2;
    assert!(
        cell_y_range.end <= cell_h,
        "cell_y_range {:?} exceeds height/2 ({cell_h})",
        cell_y_range
    );
    if width == 0 || height == 0 || cell_y_range.is_empty() {
        return;
    }
    let words = width / 4;
    let out_rows = (cell_y_range.end - cell_y_range.start) * 2;
    assert!(
        src_stride_u32 >= words && dst_stride_u32 >= words,
        "u32 strides ({src_stride_u32}, {dst_stride_u32}) smaller than width/4 ({words})"
    );
    assert!(
        src.len() >= (height - 1) * src_stride_u32 + words
            && dst_band.len() >= (out_rows - 1) * dst_stride_u32 + words,
        "buffer lengths too small for {width}x{height} cell_y_range {:?}",
        cell_y_range
    );

    let cx = model.cx as i32;
    let cy = model.cy as i32;
    let dx_max = cx
        .unsigned_abs()
        .max(((width as i32) - 1 - cx).unsigned_abs());
    let dy_max = cy
        .unsigned_abs()
        .max(((height as i32) - 1 - cy).unsigned_abs());

    // Choose dynamic right-shift so shifted r_max^2 <= 65_535 (zero u32 overflow in reciprocal).
    let mut r_shift = 0u32;
    while r_shift < 15 {
        let dxs = dx_max >> r_shift;
        let dys = dy_max >> r_shift;
        if dxs
            .saturating_mul(dxs)
            .saturating_add(dys.saturating_mul(dys))
            <= 65_535
        {
            break;
        }
        r_shift += 1;
    }
    let r_max_sq_s =
        (dx_max >> r_shift) * (dx_max >> r_shift) + (dy_max >> r_shift) * (dy_max >> r_shift);
    let inv_rmax2_q28 = ((1u32 << 28) + (r_max_sq_s >> 1))
        .checked_div(r_max_sq_s)
        .unwrap_or_default();

    let k2 = model.k2_q8 as u32;
    let k4 = model.k4_q8 as u32;
    let max_gain = (model.max_gain_q8 as u32).max(256);
    let cy_start = cell_y_range.start;

    for cell_y in cell_y_range {
        let sy0 = cell_y * 2;
        let dy0 = (cell_y - cy_start) * 2;
        let dy_abs = ((sy0 as i32 + 1) - cy).unsigned_abs();

        let s_top = &src[sy0 * src_stride_u32..sy0 * src_stride_u32 + words];
        let s_bot = &src[(sy0 + 1) * src_stride_u32..(sy0 + 1) * src_stride_u32 + words];

        let (d_top, rest) = dst_band[dy0 * dst_stride_u32..].split_at_mut(dst_stride_u32);
        let d_top = &mut d_top[..words];
        let d_bot = &mut rest[..words];

        for wx in 0..words {
            let x_c0 = (wx * 4 + 1) as i32;
            let x_c1 = x_c0 + 2;
            let g0 = vignette_eval_gain_q8(
                (x_c0 - cx).unsigned_abs(),
                dy_abs,
                r_shift,
                inv_rmax2_q28,
                k2,
                k4,
                max_gain,
            );
            let g1 = vignette_eval_gain_q8(
                (x_c1 - cx).unsigned_abs(),
                dy_abs,
                r_shift,
                inv_rmax2_q28,
                k2,
                k4,
                max_gain,
            );

            let tw = s_top[wx];
            let bw = s_bot[wx];
            let t0 = scale_byte_q8_u32(tw & 0xFF, g0);
            let t1 = scale_byte_q8_u32((tw >> 8) & 0xFF, g0);
            let t2 = scale_byte_q8_u32((tw >> 16) & 0xFF, g1);
            let t3 = scale_byte_q8_u32(tw >> 24, g1);
            d_top[wx] = t0 | (t1 << 8) | (t2 << 16) | (t3 << 24);

            let b0 = scale_byte_q8_u32(bw & 0xFF, g0);
            let b1 = scale_byte_q8_u32((bw >> 8) & 0xFF, g0);
            let b2 = scale_byte_q8_u32((bw >> 16) & 0xFF, g1);
            let b3 = scale_byte_q8_u32(bw >> 24, g1);
            d_bot[wx] = b0 | (b1 << 8) | (b2 << 16) | (b3 << 24);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    const PATTERNS: [CfaOrder; 4] = [
        CfaOrder::Rggb,
        CfaOrder::Bggr,
        CfaOrder::Grbg,
        CfaOrder::Gbrg,
    ];

    fn pack_raw10(samples10: &[u16]) -> std::vec::Vec<u8> {
        let mut out = std::vec::Vec::with_capacity(samples10.len().div_ceil(4) * 5);
        for chunk in samples10.chunks(4) {
            let mut lsb = 0u8;
            for (i, &s) in chunk.iter().enumerate() {
                out.push((s >> 2) as u8);
                lsb |= ((s & 3) as u8) << (2 * i);
            }
            out.resize(out.len() + (4 - chunk.len()), 0);
            out.push(lsb);
        }
        out
    }

    fn naive_bayer8_quad_luma(top: &[u8], bot: &[u8], width: usize) -> std::vec::Vec<u8> {
        (0..width)
            .map(|i| {
                let s = top[2 * i] as u16
                    + top[2 * i + 1] as u16
                    + bot[2 * i] as u16
                    + bot[2 * i + 1] as u16;
                ((s + 2) >> 2) as u8
            })
            .collect()
    }

    fn naive_bayer8_quad_rgb565(
        top: &[u8],
        bot: &[u8],
        width: usize,
        pattern: CfaOrder,
        big_endian: bool,
    ) -> std::vec::Vec<u8> {
        let mut out = std::vec::Vec::with_capacity(width * 2);
        for i in 0..width {
            let px = quad_rgb565_one(
                top[2 * i],
                top[2 * i + 1],
                bot[2 * i],
                bot[2 * i + 1],
                pattern,
            );
            let bytes = if big_endian {
                px.to_be_bytes()
            } else {
                px.to_le_bytes()
            };
            out.extend_from_slice(&bytes);
        }
        out
    }

    #[test]
    fn raw10_unpack_u8_matches_shift_reference() {
        for width in [0, 1, 2, 3, 4, 5, 7, 8, 13, 64, 172, 320] {
            let samples: std::vec::Vec<u16> = (0..width)
                .map(|i| ((i * 197 + 13) & 0x3FF) as u16)
                .collect();
            let packed = pack_raw10(&samples);
            let expected: std::vec::Vec<u8> = samples.iter().map(|&s| (s >> 2) as u8).collect();
            let mut got = vec![0xAA; width];
            unpack_raw10_u8_row(&packed, &mut got, width);
            assert_eq!(got, expected, "width={width}");
        }
    }

    #[test]
    fn raw10_and_bayer8_quad_luma_match_naive_oracle() {
        for width in [0, 1, 2, 3, 4, 5, 6, 7, 8, 15, 16, 17, 63, 64, 172, 320] {
            let top10: std::vec::Vec<u16> = (0..width * 2)
                .map(|i| ((i * 251 + 7) & 0x3FF) as u16)
                .collect();
            let bot10: std::vec::Vec<u16> = (0..width * 2)
                .map(|i| ((i * 313 + 91) & 0x3FF) as u16)
                .collect();
            let top_packed = pack_raw10(&top10);
            let bot_packed = pack_raw10(&bot10);
            let top8: std::vec::Vec<u8> = top10.iter().map(|&s| (s >> 2) as u8).collect();
            let bot8: std::vec::Vec<u8> = bot10.iter().map(|&s| (s >> 2) as u8).collect();

            let want = naive_bayer8_quad_luma(&top8, &bot8, width);

            let mut got_r8 = vec![0x55; width];
            bayer8_quad_luma_row(&top8, &bot8, &mut got_r8, width);
            assert_eq!(got_r8, want, "bayer8 quad luma width={width}");

            let mut got_raw10 = vec![0x55; width];
            raw10_quad_luma_u8_row(&top_packed, &bot_packed, &mut got_raw10, width);
            assert_eq!(got_raw10, want, "raw10 quad luma width={width}");
        }

        // Rounding extremes (0, 1, 2, 254, 255).
        let top8 = [0, 0, 1, 0, 1, 1, 2, 0, 255, 255, 254, 255, 255, 0, 0, 255];
        let bot8 = [0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 254, 255, 255, 0, 255, 0];
        let mut got = [0u8; 8];
        bayer8_quad_luma_row(&top8, &bot8, &mut got, 8);
        assert_eq!(got, [0, 0, 1, 1, 255, 255, 128, 128]);
    }

    #[test]
    fn bayer8_and_raw10_quad_rgb565_all_patterns_match_naive_oracle() {
        for pattern in PATTERNS {
            for width in [0, 1, 2, 3, 4, 5, 7, 8, 15, 64, 172] {
                let top10: std::vec::Vec<u16> = (0..width * 2)
                    .map(|i| ((i * 193 + 29) & 0x3FF) as u16)
                    .collect();
                let bot10: std::vec::Vec<u16> = (0..width * 2)
                    .map(|i| ((i * 277 + 113) & 0x3FF) as u16)
                    .collect();
                let top_packed = pack_raw10(&top10);
                let bot_packed = pack_raw10(&bot10);
                let top8: std::vec::Vec<u8> = top10.iter().map(|&s| (s >> 2) as u8).collect();
                let bot8: std::vec::Vec<u8> = bot10.iter().map(|&s| (s >> 2) as u8).collect();

                let want_le = naive_bayer8_quad_rgb565(&top8, &bot8, width, pattern, false);
                let want_be = naive_bayer8_quad_rgb565(&top8, &bot8, width, pattern, true);

                let mut got_le = vec![0xEE; width * 2];
                let mut got_be = vec![0xEE; width * 2];
                bayer8_quad_rgb565_le_row(&top8, &bot8, &mut got_le, width, pattern);
                bayer8_quad_rgb565_be_row(&top8, &bot8, &mut got_be, width, pattern);
                assert_eq!(got_le, want_le, "bayer8 LE {pattern:?} width={width}");
                assert_eq!(got_be, want_be, "bayer8 BE {pattern:?} width={width}");

                let mut got_r10_le = vec![0xEE; width * 2];
                let mut got_r10_be = vec![0xEE; width * 2];
                raw10_quad_rgb565_le_row(&top_packed, &bot_packed, &mut got_r10_le, width, pattern);
                raw10_quad_rgb565_be_row(&top_packed, &bot_packed, &mut got_r10_be, width, pattern);
                assert_eq!(got_r10_le, want_le, "raw10 LE {pattern:?} width={width}");
                assert_eq!(got_r10_be, want_be, "raw10 BE {pattern:?} width={width}");
            }
        }

        // Pure channel spot checks: R=255,G=0,B=0 -> 0xF800; R=0,G=255,B=0 -> 0x07E0; R=0,G=0,B=255 -> 0x001F.
        // RGGB quad 0 = pure red, quad 1 = pure green, quad 2 = pure blue, quad 3 = white.
        let top = [255, 0, 0, 255, 0, 0, 255, 255];
        let bot = [0, 0, 255, 0, 0, 255, 255, 255];
        let mut le = [0u8; 8];
        let mut be = [0u8; 8];
        bayer8_quad_rgb565_le_row(&top, &bot, &mut le, 4, CfaOrder::Rggb);
        bayer8_quad_rgb565_be_row(&top, &bot, &mut be, 4, CfaOrder::Rggb);
        assert_eq!(le, [0x00, 0xF8, 0xE0, 0x07, 0x1F, 0x00, 0xFF, 0xFF]);
        assert_eq!(be, [0xF8, 0x00, 0x07, 0xE0, 0x00, 0x1F, 0xFF, 0xFF]);
    }

    #[test]
    fn row_band_helpers_match_whole_frame_when_split_across_bands_with_stride() {
        let src_w = 34usize;
        let dst_w = src_w / 2; // 17 (odd width to exercise tails too)
        let dst_h = 15usize;
        let src_h = dst_h * 2;
        let raw8_stride = src_w + 6; // padded stride
        let raw10_stride = src_w.div_ceil(4) * 5 + 3;
        let luma_stride = dst_w + 5;
        let rgb_stride = dst_w * 2 + 4;

        let mut raw8 = vec![0u8; raw8_stride * src_h];
        let mut raw10 = vec![0u8; raw10_stride * src_h];
        for y in 0..src_h {
            let row10: std::vec::Vec<u16> = (0..src_w)
                .map(|x| ((y * 131 + x * 47 + 19) & 0x3FF) as u16)
                .collect();
            let packed = pack_raw10(&row10);
            raw10[y * raw10_stride..y * raw10_stride + packed.len()].copy_from_slice(&packed);
            for (x, &s) in row10.iter().enumerate() {
                raw8[y * raw8_stride + x] = (s >> 2) as u8;
            }
        }

        // Split across 3 uneven bands (0..4, 4..11, 11..15) via split_at_mut (safe N-core pattern).
        let splits = [0usize, 4, 11, dst_h];

        // 1. box2_downscale_band & bayer8_quad_luma_band
        let mut full_luma = vec![0xCC; luma_stride * dst_h];
        box2_downscale_band(
            &raw8,
            raw8_stride,
            &mut full_luma,
            luma_stride,
            dst_w,
            0..dst_h,
        );
        let mut split_luma = vec![0xCC; luma_stride * dst_h];
        {
            let (b0, rest) = split_luma.split_at_mut(splits[1] * luma_stride);
            let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * luma_stride);
            bayer8_quad_luma_band(
                &raw8,
                raw8_stride,
                b0,
                luma_stride,
                dst_w,
                splits[0]..splits[1],
            );
            bayer8_quad_luma_band(
                &raw8,
                raw8_stride,
                b1,
                luma_stride,
                dst_w,
                splits[1]..splits[2],
            );
            bayer8_quad_luma_band(
                &raw8,
                raw8_stride,
                b2,
                luma_stride,
                dst_w,
                splits[2]..splits[3],
            );
        }
        assert_eq!(split_luma, full_luma);

        // 2. raw10_quad_luma_band matches bayer8_quad_luma_band
        let mut raw10_luma = vec![0xCC; luma_stride * dst_h];
        {
            let (b0, rest) = raw10_luma.split_at_mut(splits[1] * luma_stride);
            let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * luma_stride);
            raw10_quad_luma_band(
                &raw10,
                raw10_stride,
                b0,
                luma_stride,
                dst_w,
                splits[0]..splits[1],
            );
            raw10_quad_luma_band(
                &raw10,
                raw10_stride,
                b1,
                luma_stride,
                dst_w,
                splits[1]..splits[2],
            );
            raw10_quad_luma_band(
                &raw10,
                raw10_stride,
                b2,
                luma_stride,
                dst_w,
                splits[2]..splits[3],
            );
        }
        assert_eq!(raw10_luma, full_luma);

        // 3. RGB565 LE & BE bands (both RAW8 and RAW10, all 4 patterns).
        for pattern in PATTERNS {
            let mut full_le = vec![0xDD; rgb_stride * dst_h];
            let mut full_be = vec![0xDD; rgb_stride * dst_h];
            bayer8_quad_rgb565_le_band(
                &raw8,
                raw8_stride,
                &mut full_le,
                rgb_stride,
                dst_w,
                pattern,
                0..dst_h,
            );
            bayer8_quad_rgb565_be_band(
                &raw8,
                raw8_stride,
                &mut full_be,
                rgb_stride,
                dst_w,
                pattern,
                0..dst_h,
            );

            let mut split_le = vec![0xDD; rgb_stride * dst_h];
            let mut split_be = vec![0xDD; rgb_stride * dst_h];
            let mut r10_le = vec![0xDD; rgb_stride * dst_h];
            let mut r10_be = vec![0xDD; rgb_stride * dst_h];

            for ((band_dst, f), (r10_dst, r10_f)) in [
                (
                    (
                        &mut split_le,
                        bayer8_quad_rgb565_le_band
                            as fn(&[u8], usize, &mut [u8], usize, usize, CfaOrder, Range<usize>),
                    ),
                    (
                        &mut r10_le,
                        raw10_quad_rgb565_le_band
                            as fn(&[u8], usize, &mut [u8], usize, usize, CfaOrder, Range<usize>),
                    ),
                ),
                (
                    (
                        &mut split_be,
                        bayer8_quad_rgb565_be_band
                            as fn(&[u8], usize, &mut [u8], usize, usize, CfaOrder, Range<usize>),
                    ),
                    (
                        &mut r10_be,
                        raw10_quad_rgb565_be_band
                            as fn(&[u8], usize, &mut [u8], usize, usize, CfaOrder, Range<usize>),
                    ),
                ),
            ] {
                let (b0, rest) = band_dst.split_at_mut(splits[1] * rgb_stride);
                let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * rgb_stride);
                f(
                    &raw8,
                    raw8_stride,
                    b0,
                    rgb_stride,
                    dst_w,
                    pattern,
                    splits[0]..splits[1],
                );
                f(
                    &raw8,
                    raw8_stride,
                    b1,
                    rgb_stride,
                    dst_w,
                    pattern,
                    splits[1]..splits[2],
                );
                f(
                    &raw8,
                    raw8_stride,
                    b2,
                    rgb_stride,
                    dst_w,
                    pattern,
                    splits[2]..splits[3],
                );

                let (r0, rrest) = r10_dst.split_at_mut(splits[1] * rgb_stride);
                let (r1, r2) = rrest.split_at_mut((splits[2] - splits[1]) * rgb_stride);
                r10_f(
                    &raw10,
                    raw10_stride,
                    r0,
                    rgb_stride,
                    dst_w,
                    pattern,
                    splits[0]..splits[1],
                );
                r10_f(
                    &raw10,
                    raw10_stride,
                    r1,
                    rgb_stride,
                    dst_w,
                    pattern,
                    splits[1]..splits[2],
                );
                r10_f(
                    &raw10,
                    raw10_stride,
                    r2,
                    rgb_stride,
                    dst_w,
                    pattern,
                    splits[2]..splits[3],
                );
            }

            assert_eq!(split_le, full_le, "bayer8 LE band {pattern:?}");
            assert_eq!(split_be, full_be, "bayer8 BE band {pattern:?}");
            assert_eq!(r10_le, full_le, "raw10 LE band {pattern:?}");
            assert_eq!(r10_be, full_be, "raw10 BE band {pattern:?}");
        }
    }

    fn naive_bayer8_full_luma(top: &[u8], bot: &[u8], width: usize) -> std::vec::Vec<u8> {
        if width == 0 {
            return std::vec::Vec::new();
        }
        if width == 1 {
            return vec![((top[0] as u16 + bot[0] as u16 + 1) >> 1) as u8];
        }
        let mut out = std::vec::Vec::with_capacity(width);
        for x in 0..width - 1 {
            let s = top[x] as u16 + top[x + 1] as u16 + bot[x] as u16 + bot[x + 1] as u16;
            out.push(((s + 2) >> 2) as u8);
        }
        out.push(out[width - 2]);
        out
    }

    fn naive_bayer8_full_rgb565(
        top: &[u8],
        bot: &[u8],
        width: usize,
        pattern: CfaOrder,
        row_odd: bool,
        gains_q8: Option<[u16; 3]>,
        big_endian: bool,
    ) -> std::vec::Vec<u8> {
        if width == 0 {
            return std::vec::Vec::new();
        }
        let row_pat = if row_odd {
            cfa_flip_v(pattern)
        } else {
            pattern
        };
        let apply_px = |t0: u8, t1: u8, b0: u8, b1: u8, pat: CfaOrder| -> [u8; 2] {
            let (mut r, g1, g2, mut b) = match pat {
                CfaOrder::Rggb => (t0, t1, b0, b1),
                CfaOrder::Bggr => (b1, t1, b0, t0),
                CfaOrder::Grbg => (t1, t0, b1, b0),
                CfaOrder::Gbrg => (b0, t0, b1, t1),
            };
            let mut g = ((g1 as u16 + g2 as u16 + 1) >> 1) as u8;
            if let Some([rg, gg, bg]) = gains_q8 {
                r = gain_q8_u8(r, rg);
                g = gain_q8_u8(g, gg);
                b = gain_q8_u8(b, bg);
            }
            let px = pack_rgb565(r, g, b);
            if big_endian {
                px.to_be_bytes()
            } else {
                px.to_le_bytes()
            }
        };
        if width == 1 {
            return apply_px(top[0], top[0], bot[0], bot[0], row_pat).to_vec();
        }
        let mut out = std::vec::Vec::with_capacity(width * 2);
        for x in 0..width - 1 {
            let pat = if (x & 1) == 0 {
                row_pat
            } else {
                cfa_flip_h(row_pat)
            };
            out.extend_from_slice(&apply_px(top[x], top[x + 1], bot[x], bot[x + 1], pat));
        }
        let last0 = out[(width - 2) * 2];
        let last1 = out[(width - 2) * 2 + 1];
        out.push(last0);
        out.push(last1);
        out
    }

    #[test]
    fn bayer8_full_luma_row_matches_naive_oracle() {
        for width in [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 15, 16, 17, 63, 64, 173, 640,
        ] {
            let top: std::vec::Vec<u8> = (0..width).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
            let bot: std::vec::Vec<u8> =
                (0..width).map(|i| ((i * 137 + 91) & 0xFF) as u8).collect();
            let want = naive_bayer8_full_luma(&top, &bot, width);
            let mut got = vec![0xA5; width];
            bayer8_full_luma_row(&top, &bot, &mut got, width);
            assert_eq!(got, want, "full luma width={width}");
        }
    }

    #[test]
    fn bayer8_full_rgb565_and_wb_rows_match_naive_oracle_all_patterns() {
        let gains = [384u16, 224, 320]; // R=1.5x, G=0.875x, B=1.25x
        let wb_lut = Rgb565WbLut::from_gains_q8(gains);
        let unity_lut = Rgb565WbLut::from_gains_q8([256, 256, 256]);

        for pattern in PATTERNS {
            for row_odd in [false, true] {
                for width in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 15, 16, 17, 63, 64, 173] {
                    let top: std::vec::Vec<u8> =
                        (0..width).map(|i| ((i * 193 + 29) & 0xFF) as u8).collect();
                    let bot: std::vec::Vec<u8> =
                        (0..width).map(|i| ((i * 251 + 113) & 0xFF) as u8).collect();

                    let want_le =
                        naive_bayer8_full_rgb565(&top, &bot, width, pattern, row_odd, None, false);
                    let want_be =
                        naive_bayer8_full_rgb565(&top, &bot, width, pattern, row_odd, None, true);
                    let want_wb_le = naive_bayer8_full_rgb565(
                        &top,
                        &bot,
                        width,
                        pattern,
                        row_odd,
                        Some(gains),
                        false,
                    );
                    let want_wb_be = naive_bayer8_full_rgb565(
                        &top,
                        &bot,
                        width,
                        pattern,
                        row_odd,
                        Some(gains),
                        true,
                    );

                    let mut got_le = vec![0xEE; width * 2];
                    let mut got_be = vec![0xEE; width * 2];
                    bayer8_full_rgb565_le_row(&top, &bot, &mut got_le, width, pattern, row_odd);
                    bayer8_full_rgb565_be_row(&top, &bot, &mut got_be, width, pattern, row_odd);
                    assert_eq!(
                        got_le, want_le,
                        "full LE {pattern:?} odd={row_odd} w={width}"
                    );
                    assert_eq!(
                        got_be, want_be,
                        "full BE {pattern:?} odd={row_odd} w={width}"
                    );

                    // Unity WB LUT must be bit-exact with non-WB kernels.
                    let mut got_u_le = vec![0xEE; width * 2];
                    let mut got_u_be = vec![0xEE; width * 2];
                    bayer8_full_rgb565_le_wb_row(
                        &top,
                        &bot,
                        &mut got_u_le,
                        width,
                        pattern,
                        row_odd,
                        &unity_lut,
                    );
                    bayer8_full_rgb565_be_wb_row(
                        &top,
                        &bot,
                        &mut got_u_be,
                        width,
                        pattern,
                        row_odd,
                        &unity_lut,
                    );
                    assert_eq!(
                        got_u_le, want_le,
                        "unity WB LE {pattern:?} odd={row_odd} w={width}"
                    );
                    assert_eq!(
                        got_u_be, want_be,
                        "unity WB BE {pattern:?} odd={row_odd} w={width}"
                    );

                    let mut got_wb_le = vec![0xEE; width * 2];
                    let mut got_wb_be = vec![0xEE; width * 2];
                    bayer8_full_rgb565_le_wb_row(
                        &top,
                        &bot,
                        &mut got_wb_le,
                        width,
                        pattern,
                        row_odd,
                        &wb_lut,
                    );
                    bayer8_full_rgb565_be_wb_row(
                        &top,
                        &bot,
                        &mut got_wb_be,
                        width,
                        pattern,
                        row_odd,
                        &wb_lut,
                    );
                    assert_eq!(
                        got_wb_le, want_wb_le,
                        "WB LE {pattern:?} odd={row_odd} w={width}"
                    );
                    assert_eq!(
                        got_wb_be, want_wb_be,
                        "WB BE {pattern:?} odd={row_odd} w={width}"
                    );
                }
            }
        }
    }

    #[test]
    fn bayer8_full_bands_preserve_uniform_color_on_borders_and_match_split_bands() {
        let gains = [300u16, 256, 400];
        let wb_lut = Rgb565WbLut::from_gains_q8(gains);

        // 1. Uniform solid RGB color across an entire Bayer frame must produce uniform luma and
        //    uniform RGB565 on EVERY pixel including the right column and bottom row.
        for pattern in PATTERNS {
            let (w, h) = (19usize, 13usize); // odd width & height
            let (r_val, g_val, b_val) = (200u8, 80u8, 40u8);
            let mut raw = vec![0u8; w * h];
            for y in 0..h {
                let row_pat = if (y & 1) == 0 {
                    pattern
                } else {
                    cfa_flip_v(pattern)
                };
                for x in 0..w {
                    let col_pat = if (x & 1) == 0 {
                        row_pat
                    } else {
                        cfa_flip_h(row_pat)
                    };
                    raw[y * w + x] = match col_pat {
                        CfaOrder::Rggb => r_val,
                        CfaOrder::Bggr => b_val,
                        CfaOrder::Grbg | CfaOrder::Gbrg => g_val,
                    };
                }
            }

            let mut luma = vec![0u8; w * h];
            bayer8_full_luma_band(&raw, w, &mut luma, w, w, h, 0..h);
            let want_luma = ((r_val as u16 + g_val as u16 * 2 + b_val as u16 + 2) >> 2) as u8;
            assert!(
                luma.iter().all(|&p| p == want_luma),
                "uniform luma border failed for {pattern:?}"
            );

            let mut rgb_le = vec![0u8; w * h * 2];
            bayer8_full_rgb565_le_band(&raw, w, &mut rgb_le, w * 2, w, h, pattern, 0..h);
            let want_px = pack_rgb565(r_val, g_val, b_val).to_le_bytes();
            for &chunk in rgb_le.as_chunks::<2>().0 {
                assert_eq!(
                    chunk, want_px,
                    "uniform RGB565 border failed for {pattern:?}"
                );
            }
        }

        // 2. Multi-band split_at_mut parity with padded strides & odd split points.
        let (w, h) = (35usize, 19usize);
        let raw_stride = w + 7;
        let luma_stride = w + 5;
        let rgb_stride = w * 2 + 6;
        let mut raw = vec![0x77u8; raw_stride * h];
        for y in 0..h {
            for x in 0..w {
                raw[y * raw_stride + x] = ((y * 53 + x * 29 + 11) & 0xFF) as u8;
            }
        }
        let splits = [0usize, 5, 12, h]; // odd start & odd end

        let mut full_luma = vec![0xCC; luma_stride * h];
        bayer8_full_luma_band(&raw, raw_stride, &mut full_luma, luma_stride, w, h, 0..h);
        let mut split_luma = vec![0xCC; luma_stride * h];
        {
            let (b0, rest) = split_luma.split_at_mut(splits[1] * luma_stride);
            let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * luma_stride);
            bayer8_full_luma_band(
                &raw,
                raw_stride,
                b0,
                luma_stride,
                w,
                h,
                splits[0]..splits[1],
            );
            bayer8_full_luma_band(
                &raw,
                raw_stride,
                b1,
                luma_stride,
                w,
                h,
                splits[1]..splits[2],
            );
            bayer8_full_luma_band(
                &raw,
                raw_stride,
                b2,
                luma_stride,
                w,
                h,
                splits[2]..splits[3],
            );
        }
        assert_eq!(split_luma, full_luma);

        for pattern in PATTERNS {
            let mut full_le = vec![0xDD; rgb_stride * h];
            let mut full_be = vec![0xDD; rgb_stride * h];
            let mut full_wb_le = vec![0xDD; rgb_stride * h];
            let mut full_wb_be = vec![0xDD; rgb_stride * h];
            bayer8_full_rgb565_le_band(
                &raw,
                raw_stride,
                &mut full_le,
                rgb_stride,
                w,
                h,
                pattern,
                0..h,
            );
            bayer8_full_rgb565_be_band(
                &raw,
                raw_stride,
                &mut full_be,
                rgb_stride,
                w,
                h,
                pattern,
                0..h,
            );
            bayer8_full_rgb565_le_wb_band(
                &raw,
                raw_stride,
                &mut full_wb_le,
                rgb_stride,
                w,
                h,
                pattern,
                &wb_lut,
                0..h,
            );
            bayer8_full_rgb565_be_wb_band(
                &raw,
                raw_stride,
                &mut full_wb_be,
                rgb_stride,
                w,
                h,
                pattern,
                &wb_lut,
                0..h,
            );

            let mut split_le = vec![0xDD; rgb_stride * h];
            let mut split_be = vec![0xDD; rgb_stride * h];
            let mut split_wb_le = vec![0xDD; rgb_stride * h];
            let mut split_wb_be = vec![0xDD; rgb_stride * h];
            {
                let (b0, rest) = split_le.split_at_mut(splits[1] * rgb_stride);
                let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * rgb_stride);
                bayer8_full_rgb565_le_band(
                    &raw,
                    raw_stride,
                    b0,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    splits[0]..splits[1],
                );
                bayer8_full_rgb565_le_band(
                    &raw,
                    raw_stride,
                    b1,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    splits[1]..splits[2],
                );
                bayer8_full_rgb565_le_band(
                    &raw,
                    raw_stride,
                    b2,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    splits[2]..splits[3],
                );
            }
            {
                let (b0, rest) = split_be.split_at_mut(splits[1] * rgb_stride);
                let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * rgb_stride);
                bayer8_full_rgb565_be_band(
                    &raw,
                    raw_stride,
                    b0,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    splits[0]..splits[1],
                );
                bayer8_full_rgb565_be_band(
                    &raw,
                    raw_stride,
                    b1,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    splits[1]..splits[2],
                );
                bayer8_full_rgb565_be_band(
                    &raw,
                    raw_stride,
                    b2,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    splits[2]..splits[3],
                );
            }
            {
                let (b0, rest) = split_wb_le.split_at_mut(splits[1] * rgb_stride);
                let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * rgb_stride);
                bayer8_full_rgb565_le_wb_band(
                    &raw,
                    raw_stride,
                    b0,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    &wb_lut,
                    splits[0]..splits[1],
                );
                bayer8_full_rgb565_le_wb_band(
                    &raw,
                    raw_stride,
                    b1,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    &wb_lut,
                    splits[1]..splits[2],
                );
                bayer8_full_rgb565_le_wb_band(
                    &raw,
                    raw_stride,
                    b2,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    &wb_lut,
                    splits[2]..splits[3],
                );
            }
            {
                let (b0, rest) = split_wb_be.split_at_mut(splits[1] * rgb_stride);
                let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * rgb_stride);
                bayer8_full_rgb565_be_wb_band(
                    &raw,
                    raw_stride,
                    b0,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    &wb_lut,
                    splits[0]..splits[1],
                );
                bayer8_full_rgb565_be_wb_band(
                    &raw,
                    raw_stride,
                    b1,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    &wb_lut,
                    splits[1]..splits[2],
                );
                bayer8_full_rgb565_be_wb_band(
                    &raw,
                    raw_stride,
                    b2,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    &wb_lut,
                    splits[2]..splits[3],
                );
            }

            assert_eq!(split_le, full_le, "full LE band {pattern:?}");
            assert_eq!(split_be, full_be, "full BE band {pattern:?}");
            assert_eq!(split_wb_le, full_wb_le, "full WB LE band {pattern:?}");
            assert_eq!(split_wb_be, full_wb_be, "full WB BE band {pattern:?}");
        }
    }

    #[test]
    fn bayer8_dual_output_rows_match_separate_kernels_bit_for_bit() {
        for pattern in PATTERNS {
            // 1. Quad luma + quad RGB565 LE/BE.
            for dst_w in [0, 1, 2, 3, 4, 5, 7, 8, 15, 16, 17, 64, 173] {
                let top: std::vec::Vec<u8> = (0..dst_w * 2)
                    .map(|i| ((i * 193 + 29) & 0xFF) as u8)
                    .collect();
                let bot: std::vec::Vec<u8> = (0..dst_w * 2)
                    .map(|i| ((i * 251 + 113) & 0xFF) as u8)
                    .collect();

                let mut want_luma = vec![0x55; dst_w];
                let mut want_le = vec![0xEE; dst_w * 2];
                let mut want_be = vec![0xEE; dst_w * 2];
                bayer8_quad_luma_row(&top, &bot, &mut want_luma, dst_w);
                bayer8_quad_rgb565_le_row(&top, &bot, &mut want_le, dst_w, pattern);
                bayer8_quad_rgb565_be_row(&top, &bot, &mut want_be, dst_w, pattern);

                let mut got_luma_le = vec![0x55; dst_w];
                let mut got_rgb_le = vec![0xEE; dst_w * 2];
                bayer8_quad_luma_and_rgb565_le_row(
                    &top,
                    &bot,
                    &mut got_luma_le,
                    &mut got_rgb_le,
                    dst_w,
                    pattern,
                );
                assert_eq!(
                    got_luma_le, want_luma,
                    "quad dual LE luma {pattern:?} w={dst_w}"
                );
                assert_eq!(
                    got_rgb_le, want_le,
                    "quad dual LE rgb {pattern:?} w={dst_w}"
                );

                let mut got_luma_be = vec![0x55; dst_w];
                let mut got_rgb_be = vec![0xEE; dst_w * 2];
                bayer8_quad_luma_and_rgb565_be_row(
                    &top,
                    &bot,
                    &mut got_luma_be,
                    &mut got_rgb_be,
                    dst_w,
                    pattern,
                );
                assert_eq!(
                    got_luma_be, want_luma,
                    "quad dual BE luma {pattern:?} w={dst_w}"
                );
                assert_eq!(
                    got_rgb_be, want_be,
                    "quad dual BE rgb {pattern:?} w={dst_w}"
                );
            }

            // 2. Full luma + half RGB565 LE/BE.
            for width in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 15, 16, 17, 63, 64, 173] {
                let half_w = width / 2;
                let top: std::vec::Vec<u8> =
                    (0..width).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
                let bot: std::vec::Vec<u8> =
                    (0..width).map(|i| ((i * 197 + 83) & 0xFF) as u8).collect();

                let mut want_luma = vec![0x55; width];
                let mut want_le = vec![0xEE; half_w * 2];
                let mut want_be = vec![0xEE; half_w * 2];
                bayer8_full_luma_row(&top, &bot, &mut want_luma, width);
                bayer8_quad_rgb565_le_row(&top, &bot, &mut want_le, half_w, pattern);
                bayer8_quad_rgb565_be_row(&top, &bot, &mut want_be, half_w, pattern);

                let mut got_luma_le = vec![0x55; width];
                let mut got_rgb_le = vec![0xEE; half_w * 2];
                bayer8_full_luma_and_half_rgb565_le_row(
                    &top,
                    &bot,
                    &mut got_luma_le,
                    &mut got_rgb_le,
                    width,
                    pattern,
                );
                assert_eq!(
                    got_luma_le, want_luma,
                    "full+half LE luma {pattern:?} w={width}"
                );
                assert_eq!(
                    got_rgb_le, want_le,
                    "full+half LE rgb {pattern:?} w={width}"
                );

                let mut got_luma_be = vec![0x55; width];
                let mut got_rgb_be = vec![0xEE; half_w * 2];
                bayer8_full_luma_and_half_rgb565_be_row(
                    &top,
                    &bot,
                    &mut got_luma_be,
                    &mut got_rgb_be,
                    width,
                    pattern,
                );
                assert_eq!(
                    got_luma_be, want_luma,
                    "full+half BE luma {pattern:?} w={width}"
                );
                assert_eq!(
                    got_rgb_be, want_be,
                    "full+half BE rgb {pattern:?} w={width}"
                );
            }
        }
    }

    #[test]
    fn bayer8_dual_output_bands_match_separate_bands_across_split_bands() {
        let w = 35usize; // odd width to exercise tails
        let h = 22usize; // even height (11 quad rows)
        let half_w = w / 2;
        let half_h = h / 2;
        let raw_stride = w + 7;
        let full_luma_stride = w + 5;
        let half_luma_stride = half_w + 3;
        let rgb_stride = half_w * 2 + 6;

        let mut raw = vec![0x77u8; raw_stride * h];
        for y in 0..h {
            for x in 0..w {
                raw[y * raw_stride + x] = ((y * 61 + x * 37 + 13) & 0xFF) as u8;
            }
        }
        let q_splits = [0usize, 3, 7, half_h];

        let mut want_half_luma = vec![0xCC; half_luma_stride * half_h];
        bayer8_quad_luma_band(
            &raw,
            raw_stride,
            &mut want_half_luma,
            half_luma_stride,
            half_w,
            0..half_h,
        );
        let mut want_full_luma = vec![0xCC; full_luma_stride * h];
        bayer8_full_luma_band(
            &raw,
            raw_stride,
            &mut want_full_luma,
            full_luma_stride,
            w,
            h,
            0..h,
        );

        for pattern in PATTERNS {
            let mut want_rgb_le = vec![0xDD; rgb_stride * half_h];
            let mut want_rgb_be = vec![0xDD; rgb_stride * half_h];
            bayer8_quad_rgb565_le_band(
                &raw,
                raw_stride,
                &mut want_rgb_le,
                rgb_stride,
                half_w,
                pattern,
                0..half_h,
            );
            bayer8_quad_rgb565_be_band(
                &raw,
                raw_stride,
                &mut want_rgb_be,
                rgb_stride,
                half_w,
                pattern,
                0..half_h,
            );

            // Quad dual-output LE & BE across 3 split bands.
            for (is_be, want_rgb) in [(false, &want_rgb_le), (true, &want_rgb_be)] {
                let mut got_luma = vec![0xCC; half_luma_stride * half_h];
                let mut got_rgb = vec![0xDD; rgb_stride * half_h];
                let (l0, lrest) = got_luma.split_at_mut(q_splits[1] * half_luma_stride);
                let (l1, l2) = lrest.split_at_mut((q_splits[2] - q_splits[1]) * half_luma_stride);
                let (r0, rrest) = got_rgb.split_at_mut(q_splits[1] * rgb_stride);
                let (r1, r2) = rrest.split_at_mut((q_splits[2] - q_splits[1]) * rgb_stride);
                let f = if is_be {
                    bayer8_quad_luma_and_rgb565_be_band
                } else {
                    bayer8_quad_luma_and_rgb565_le_band
                };
                f(
                    &raw,
                    raw_stride,
                    l0,
                    half_luma_stride,
                    r0,
                    rgb_stride,
                    half_w,
                    pattern,
                    q_splits[0]..q_splits[1],
                );
                f(
                    &raw,
                    raw_stride,
                    l1,
                    half_luma_stride,
                    r1,
                    rgb_stride,
                    half_w,
                    pattern,
                    q_splits[1]..q_splits[2],
                );
                f(
                    &raw,
                    raw_stride,
                    l2,
                    half_luma_stride,
                    r2,
                    rgb_stride,
                    half_w,
                    pattern,
                    q_splits[2]..q_splits[3],
                );
                assert_eq!(
                    got_luma, want_half_luma,
                    "quad dual band luma be={is_be} {pattern:?}"
                );
                assert_eq!(
                    &got_rgb, want_rgb,
                    "quad dual band rgb be={is_be} {pattern:?}"
                );
            }

            // Full luma + half RGB565 LE & BE across 3 split bands.
            for (is_be, want_rgb) in [(false, &want_rgb_le), (true, &want_rgb_be)] {
                let mut got_luma = vec![0xCC; full_luma_stride * h];
                let mut got_rgb = vec![0xDD; rgb_stride * half_h];
                let (l0, lrest) = got_luma.split_at_mut((2 * q_splits[1]) * full_luma_stride);
                let (l1, l2) =
                    lrest.split_at_mut((2 * (q_splits[2] - q_splits[1])) * full_luma_stride);
                let (r0, rrest) = got_rgb.split_at_mut(q_splits[1] * rgb_stride);
                let (r1, r2) = rrest.split_at_mut((q_splits[2] - q_splits[1]) * rgb_stride);
                let f = if is_be {
                    bayer8_full_luma_and_half_rgb565_be_band
                } else {
                    bayer8_full_luma_and_half_rgb565_le_band
                };
                f(
                    &raw,
                    raw_stride,
                    l0,
                    full_luma_stride,
                    r0,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    q_splits[0]..q_splits[1],
                );
                f(
                    &raw,
                    raw_stride,
                    l1,
                    full_luma_stride,
                    r1,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    q_splits[1]..q_splits[2],
                );
                f(
                    &raw,
                    raw_stride,
                    l2,
                    full_luma_stride,
                    r2,
                    rgb_stride,
                    w,
                    h,
                    pattern,
                    q_splits[2]..q_splits[3],
                );
                assert_eq!(
                    got_luma, want_full_luma,
                    "full+half band luma be={is_be} {pattern:?}"
                );
                assert_eq!(
                    &got_rgb, want_rgb,
                    "full+half band rgb be={is_be} {pattern:?}"
                );
            }
        }
    }

    #[test]
    fn bayer8_dual_output_wb_rows_and_bands_match_unity_and_oracle() {
        let unity = Rgb565WbLut::from_gains_q8([256, 256, 256]);
        let gains = [360u16, 220, 310];
        let wb = Rgb565WbLut::from_gains_q8(gains);

        for pattern in PATTERNS {
            // 1. Quad dual-output WB row: unity bit-exact with non-WB, gained bit-exact with oracle.
            for dst_w in [0usize, 1, 2, 3, 4, 5, 7, 8, 15, 64, 173] {
                let top: std::vec::Vec<u8> = (0..dst_w * 2)
                    .map(|i| ((i * 193 + 29) & 0xFF) as u8)
                    .collect();
                let bot: std::vec::Vec<u8> = (0..dst_w * 2)
                    .map(|i| ((i * 251 + 113) & 0xFF) as u8)
                    .collect();

                let mut ref_l = vec![0x55; dst_w];
                let mut ref_le = vec![0xEE; dst_w * 2];
                let mut ref_be = vec![0xEE; dst_w * 2];
                bayer8_quad_luma_and_rgb565_le_row(
                    &top,
                    &bot,
                    &mut ref_l,
                    &mut ref_le,
                    dst_w,
                    pattern,
                );
                bayer8_quad_luma_and_rgb565_be_row(
                    &top,
                    &bot,
                    &mut ref_l,
                    &mut ref_be,
                    dst_w,
                    pattern,
                );

                let mut u_l = vec![0x55; dst_w];
                let mut u_le = vec![0xEE; dst_w * 2];
                let mut u_be = vec![0xEE; dst_w * 2];
                bayer8_quad_luma_and_rgb565_le_wb_row(
                    &top, &bot, &mut u_l, &mut u_le, dst_w, pattern, &unity,
                );
                assert_eq!(u_l, ref_l);
                assert_eq!(u_le, ref_le);
                bayer8_quad_luma_and_rgb565_be_wb_row(
                    &top, &bot, &mut u_l, &mut u_be, dst_w, pattern, &unity,
                );
                assert_eq!(u_l, ref_l);
                assert_eq!(u_be, ref_be);

                let mut want_wb_le = std::vec::Vec::with_capacity(dst_w * 2);
                let mut want_wb_be = std::vec::Vec::with_capacity(dst_w * 2);
                for q in 0..dst_w {
                    let px = quad_rgb565_wb_one(
                        top[2 * q],
                        top[2 * q + 1],
                        bot[2 * q],
                        bot[2 * q + 1],
                        pattern,
                        &wb,
                    );
                    want_wb_le.extend_from_slice(&px.to_le_bytes());
                    want_wb_be.extend_from_slice(&px.to_be_bytes());
                }
                let mut g_l = vec![0x55; dst_w];
                let mut g_le = vec![0xEE; dst_w * 2];
                let mut g_be = vec![0xEE; dst_w * 2];
                bayer8_quad_luma_and_rgb565_le_wb_row(
                    &top, &bot, &mut g_l, &mut g_le, dst_w, pattern, &wb,
                );
                assert_eq!(g_l, ref_l);
                assert_eq!(g_le, want_wb_le);
                bayer8_quad_luma_and_rgb565_be_wb_row(
                    &top, &bot, &mut g_l, &mut g_be, dst_w, pattern, &wb,
                );
                assert_eq!(g_l, ref_l);
                assert_eq!(g_be, want_wb_be);
            }

            // 2. Full luma + half WB RGB565 row: unity bit-exact with non-WB, gained bit-exact with oracle.
            for width in [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 64, 173] {
                let half_w = width / 2;
                let top: std::vec::Vec<u8> =
                    (0..width).map(|i| ((i * 131 + 17) & 0xFF) as u8).collect();
                let bot: std::vec::Vec<u8> =
                    (0..width).map(|i| ((i * 197 + 83) & 0xFF) as u8).collect();

                let mut ref_l = vec![0x55; width];
                let mut ref_le = vec![0xEE; half_w * 2];
                let mut ref_be = vec![0xEE; half_w * 2];
                bayer8_full_luma_and_half_rgb565_le_row(
                    &top,
                    &bot,
                    &mut ref_l,
                    &mut ref_le,
                    width,
                    pattern,
                );
                bayer8_full_luma_and_half_rgb565_be_row(
                    &top,
                    &bot,
                    &mut ref_l,
                    &mut ref_be,
                    width,
                    pattern,
                );

                let mut u_l = vec![0x55; width];
                let mut u_le = vec![0xEE; half_w * 2];
                let mut u_be = vec![0xEE; half_w * 2];
                bayer8_full_luma_and_half_rgb565_le_wb_row(
                    &top, &bot, &mut u_l, &mut u_le, width, pattern, &unity,
                );
                assert_eq!(u_l, ref_l);
                assert_eq!(u_le, ref_le);
                bayer8_full_luma_and_half_rgb565_be_wb_row(
                    &top, &bot, &mut u_l, &mut u_be, width, pattern, &unity,
                );
                assert_eq!(u_l, ref_l);
                assert_eq!(u_be, ref_be);

                let mut want_wb_le = vec![0xEE; half_w * 2];
                let mut want_wb_be = vec![0xEE; half_w * 2];
                let mut tmp_l = vec![0u8; half_w];
                bayer8_quad_luma_and_rgb565_le_wb_row(
                    &top,
                    &bot,
                    &mut tmp_l,
                    &mut want_wb_le,
                    half_w,
                    pattern,
                    &wb,
                );
                bayer8_quad_luma_and_rgb565_be_wb_row(
                    &top,
                    &bot,
                    &mut tmp_l,
                    &mut want_wb_be,
                    half_w,
                    pattern,
                    &wb,
                );

                let mut g_l = vec![0x55; width];
                let mut g_le = vec![0xEE; half_w * 2];
                let mut g_be = vec![0xEE; half_w * 2];
                bayer8_full_luma_and_half_rgb565_le_wb_row(
                    &top, &bot, &mut g_l, &mut g_le, width, pattern, &wb,
                );
                assert_eq!(g_l, ref_l);
                assert_eq!(g_le, want_wb_le);
                bayer8_full_luma_and_half_rgb565_be_wb_row(
                    &top, &bot, &mut g_l, &mut g_be, width, pattern, &wb,
                );
                assert_eq!(g_l, ref_l);
                assert_eq!(g_be, want_wb_be);
            }
        }

        // 3. Band split parity for all 4 WB dual-output band helpers.
        let (w, h) = (35usize, 22usize);
        let (half_w, half_h) = (w / 2, h / 2);
        let (raw_s, fl_s, hl_s, rgb_s) = (w + 7, w + 5, half_w + 3, half_w * 2 + 6);
        let mut raw = vec![0x77; raw_s * h];
        for y in 0..h {
            for x in 0..w {
                raw[y * raw_s + x] = ((y * 61 + x * 37 + 13) & 0xFF) as u8;
            }
        }
        let qs = [0usize, 3, 7, half_h];
        for pattern in PATTERNS {
            for is_be in [false, true] {
                let mut ql_full = vec![0xCC; hl_s * half_h];
                let mut qr_full = vec![0xDD; rgb_s * half_h];
                let mut ql_split = vec![0xCC; hl_s * half_h];
                let mut qr_split = vec![0xDD; rgb_s * half_h];
                let f_q = if is_be {
                    bayer8_quad_luma_and_rgb565_be_wb_band
                } else {
                    bayer8_quad_luma_and_rgb565_le_wb_band
                };
                f_q(
                    &raw,
                    raw_s,
                    &mut ql_full,
                    hl_s,
                    &mut qr_full,
                    rgb_s,
                    half_w,
                    pattern,
                    &wb,
                    0..half_h,
                );
                let (l0, lr) = ql_split.split_at_mut(qs[1] * hl_s);
                let (l1, l2) = lr.split_at_mut((qs[2] - qs[1]) * hl_s);
                let (r0, rr) = qr_split.split_at_mut(qs[1] * rgb_s);
                let (r1, r2) = rr.split_at_mut((qs[2] - qs[1]) * rgb_s);
                f_q(
                    &raw,
                    raw_s,
                    l0,
                    hl_s,
                    r0,
                    rgb_s,
                    half_w,
                    pattern,
                    &wb,
                    qs[0]..qs[1],
                );
                f_q(
                    &raw,
                    raw_s,
                    l1,
                    hl_s,
                    r1,
                    rgb_s,
                    half_w,
                    pattern,
                    &wb,
                    qs[1]..qs[2],
                );
                f_q(
                    &raw,
                    raw_s,
                    l2,
                    hl_s,
                    r2,
                    rgb_s,
                    half_w,
                    pattern,
                    &wb,
                    qs[2]..qs[3],
                );
                assert_eq!(ql_split, ql_full);
                assert_eq!(qr_split, qr_full);

                let mut fl_full = vec![0xCC; fl_s * h];
                let mut fr_full = vec![0xDD; rgb_s * half_h];
                let mut fl_split = vec![0xCC; fl_s * h];
                let mut fr_split = vec![0xDD; rgb_s * half_h];
                let f_fh = if is_be {
                    bayer8_full_luma_and_half_rgb565_be_wb_band
                } else {
                    bayer8_full_luma_and_half_rgb565_le_wb_band
                };
                f_fh(
                    &raw,
                    raw_s,
                    &mut fl_full,
                    fl_s,
                    &mut fr_full,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &wb,
                    0..half_h,
                );
                let (l0, lr) = fl_split.split_at_mut(2 * qs[1] * fl_s);
                let (l1, l2) = lr.split_at_mut(2 * (qs[2] - qs[1]) * fl_s);
                let (r0, rr) = fr_split.split_at_mut(qs[1] * rgb_s);
                let (r1, r2) = rr.split_at_mut((qs[2] - qs[1]) * rgb_s);
                f_fh(
                    &raw,
                    raw_s,
                    l0,
                    fl_s,
                    r0,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &wb,
                    qs[0]..qs[1],
                );
                f_fh(
                    &raw,
                    raw_s,
                    l1,
                    fl_s,
                    r1,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &wb,
                    qs[1]..qs[2],
                );
                f_fh(
                    &raw,
                    raw_s,
                    l2,
                    fl_s,
                    r2,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &wb,
                    qs[2]..qs[3],
                );
                assert_eq!(fl_split, fl_full);
                assert_eq!(fr_split, fr_full);
                assert_eq!(fr_full, qr_full);
            }
        }
    }

    #[test]
    fn raw10_full_luma_row_and_band_match_unpack_then_bayer8_full_luma() {
        for width in [
            0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 12, 13, 16, 17, 63, 64, 173,
        ] {
            let top10: std::vec::Vec<u16> =
                (0..width).map(|i| ((i * 251 + 7) & 0x3FF) as u16).collect();
            let bot10: std::vec::Vec<u16> = (0..width)
                .map(|i| ((i * 313 + 91) & 0x3FF) as u16)
                .collect();
            let top_p = pack_raw10(&top10);
            let bot_p = pack_raw10(&bot10);
            let mut top8 = vec![0u8; width];
            let mut bot8 = vec![0u8; width];
            unpack_raw10_u8_row(&top_p, &mut top8, width);
            unpack_raw10_u8_row(&bot_p, &mut bot8, width);

            let mut want = vec![0x55; width];
            bayer8_full_luma_row(&top8, &bot8, &mut want, width);

            let mut got = vec![0x55; width];
            raw10_full_luma_row(&top_p, &bot_p, &mut got, width);
            assert_eq!(got, want, "raw10_full_luma_row width={width}");
        }

        // Band test with odd width, odd height, padded strides, and odd split points.
        let (w, h) = (37usize, 19usize);
        let raw10_stride = w.div_ceil(4) * 5 + 5;
        let raw8_stride = w + 3;
        let luma_stride = w + 7;
        let mut raw10 = vec![0xAA; raw10_stride * h];
        let mut raw8 = vec![0xAA; raw8_stride * h];
        for y in 0..h {
            let row10: std::vec::Vec<u16> = (0..w)
                .map(|x| ((y * 131 + x * 47 + 19) & 0x3FF) as u16)
                .collect();
            let packed = pack_raw10(&row10);
            raw10[y * raw10_stride..y * raw10_stride + packed.len()].copy_from_slice(&packed);
            for (x, &s) in row10.iter().enumerate() {
                raw8[y * raw8_stride + x] = (s >> 2) as u8;
            }
        }

        let mut want = vec![0xCC; luma_stride * h];
        bayer8_full_luma_band(&raw8, raw8_stride, &mut want, luma_stride, w, h, 0..h);

        let mut got = vec![0xCC; luma_stride * h];
        let (b0, rest) = got.split_at_mut(5 * luma_stride);
        let (b1, b2) = rest.split_at_mut(7 * luma_stride);
        raw10_full_luma_band(&raw10, raw10_stride, b0, luma_stride, w, h, 0..5);
        raw10_full_luma_band(&raw10, raw10_stride, b1, luma_stride, w, h, 5..12);
        raw10_full_luma_band(&raw10, raw10_stride, b2, luma_stride, w, h, 12..h);
        assert_eq!(got, want);
    }

    #[test]
    fn bayer8_and_raw10_quad_rgb565_wb_match_unity_and_oracle_across_bands() {
        let unity = Rgb565WbLut::from_gains_q8([256, 256, 256]);
        let wb = Rgb565WbLut::from_gains_q8([350, 230, 310]);

        for pattern in PATTERNS {
            for width in [0usize, 1, 2, 3, 4, 5, 7, 8, 15, 64, 173] {
                let top10: std::vec::Vec<u16> = (0..width * 2)
                    .map(|i| ((i * 193 + 29) & 0x3FF) as u16)
                    .collect();
                let bot10: std::vec::Vec<u16> = (0..width * 2)
                    .map(|i| ((i * 277 + 113) & 0x3FF) as u16)
                    .collect();
                let top_p = pack_raw10(&top10);
                let bot_p = pack_raw10(&bot10);
                let top8: std::vec::Vec<u8> = top10.iter().map(|&s| (s >> 2) as u8).collect();
                let bot8: std::vec::Vec<u8> = bot10.iter().map(|&s| (s >> 2) as u8).collect();

                // 1. Unity WB must be bit-exact with non-WB for both Bayer8 and RAW10.
                let mut ref_le = vec![0xEE; width * 2];
                let mut ref_be = vec![0xEE; width * 2];
                bayer8_quad_rgb565_le_row(&top8, &bot8, &mut ref_le, width, pattern);
                bayer8_quad_rgb565_be_row(&top8, &bot8, &mut ref_be, width, pattern);

                let mut u_le = vec![0xEE; width * 2];
                let mut u_be = vec![0xEE; width * 2];
                bayer8_quad_rgb565_le_wb_row(&top8, &bot8, &mut u_le, width, pattern, &unity);
                bayer8_quad_rgb565_be_wb_row(&top8, &bot8, &mut u_be, width, pattern, &unity);
                assert_eq!(u_le, ref_le);
                assert_eq!(u_be, ref_be);

                raw10_quad_rgb565_le_wb_row(&top_p, &bot_p, &mut u_le, width, pattern, &unity);
                raw10_quad_rgb565_be_wb_row(&top_p, &bot_p, &mut u_be, width, pattern, &unity);
                assert_eq!(u_le, ref_le);
                assert_eq!(u_be, ref_be);

                // 2. Gained WB matches scalar oracle for both Bayer8 and RAW10.
                let mut want_le = std::vec::Vec::with_capacity(width * 2);
                let mut want_be = std::vec::Vec::with_capacity(width * 2);
                for q in 0..width {
                    let px = quad_rgb565_wb_one(
                        top8[2 * q],
                        top8[2 * q + 1],
                        bot8[2 * q],
                        bot8[2 * q + 1],
                        pattern,
                        &wb,
                    );
                    want_le.extend_from_slice(&px.to_le_bytes());
                    want_be.extend_from_slice(&px.to_be_bytes());
                }
                let mut g_le = vec![0xEE; width * 2];
                let mut g_be = vec![0xEE; width * 2];
                bayer8_quad_rgb565_le_wb_row(&top8, &bot8, &mut g_le, width, pattern, &wb);
                bayer8_quad_rgb565_be_wb_row(&top8, &bot8, &mut g_be, width, pattern, &wb);
                assert_eq!(g_le, want_le);
                assert_eq!(g_be, want_be);

                raw10_quad_rgb565_le_wb_row(&top_p, &bot_p, &mut g_le, width, pattern, &wb);
                raw10_quad_rgb565_be_wb_row(&top_p, &bot_p, &mut g_be, width, pattern, &wb);
                assert_eq!(g_le, want_le);
                assert_eq!(g_be, want_be);
            }
        }

        // 3. Multi-band split parity for Bayer8 & RAW10 quad WB bands.
        let (dst_w, dst_h) = (17usize, 15usize);
        let (src_w, src_h) = (dst_w * 2, dst_h * 2);
        let raw8_s = src_w + 6;
        let raw10_s = src_w.div_ceil(4) * 5 + 3;
        let rgb_s = dst_w * 2 + 4;
        let mut raw8 = vec![0u8; raw8_s * src_h];
        let mut raw10 = vec![0u8; raw10_s * src_h];
        for y in 0..src_h {
            let row10: std::vec::Vec<u16> = (0..src_w)
                .map(|x| ((y * 131 + x * 47 + 19) & 0x3FF) as u16)
                .collect();
            let packed = pack_raw10(&row10);
            raw10[y * raw10_s..y * raw10_s + packed.len()].copy_from_slice(&packed);
            for (x, &s) in row10.iter().enumerate() {
                raw8[y * raw8_s + x] = (s >> 2) as u8;
            }
        }
        let splits = [0usize, 4, 11, dst_h];
        for pattern in PATTERNS {
            for is_be in [false, true] {
                let f8 = if is_be {
                    bayer8_quad_rgb565_be_wb_band
                } else {
                    bayer8_quad_rgb565_le_wb_band
                };
                let f10 = if is_be {
                    raw10_quad_rgb565_be_wb_band
                } else {
                    raw10_quad_rgb565_le_wb_band
                };
                let mut full8 = vec![0xDD; rgb_s * dst_h];
                f8(
                    &raw8,
                    raw8_s,
                    &mut full8,
                    rgb_s,
                    dst_w,
                    pattern,
                    &wb,
                    0..dst_h,
                );

                let mut sp8 = vec![0xDD; rgb_s * dst_h];
                let (b0, r) = sp8.split_at_mut(splits[1] * rgb_s);
                let (b1, b2) = r.split_at_mut((splits[2] - splits[1]) * rgb_s);
                f8(
                    &raw8,
                    raw8_s,
                    b0,
                    rgb_s,
                    dst_w,
                    pattern,
                    &wb,
                    splits[0]..splits[1],
                );
                f8(
                    &raw8,
                    raw8_s,
                    b1,
                    rgb_s,
                    dst_w,
                    pattern,
                    &wb,
                    splits[1]..splits[2],
                );
                f8(
                    &raw8,
                    raw8_s,
                    b2,
                    rgb_s,
                    dst_w,
                    pattern,
                    &wb,
                    splits[2]..splits[3],
                );
                assert_eq!(sp8, full8);

                let mut sp10 = vec![0xDD; rgb_s * dst_h];
                let (b0, r) = sp10.split_at_mut(splits[1] * rgb_s);
                let (b1, b2) = r.split_at_mut((splits[2] - splits[1]) * rgb_s);
                f10(
                    &raw10,
                    raw10_s,
                    b0,
                    rgb_s,
                    dst_w,
                    pattern,
                    &wb,
                    splits[0]..splits[1],
                );
                f10(
                    &raw10,
                    raw10_s,
                    b1,
                    rgb_s,
                    dst_w,
                    pattern,
                    &wb,
                    splits[1]..splits[2],
                );
                f10(
                    &raw10,
                    raw10_s,
                    b2,
                    rgb_s,
                    dst_w,
                    pattern,
                    &wb,
                    splits[2]..splits[3],
                );
                assert_eq!(sp10, full8);
            }
        }
    }

    #[test]
    fn fused_wb_gamma_and_black_level_lut_matches_per_pixel_oracle() {
        let gains = [340u16, 256, 390];
        let black_level = 16u8;
        let wb_srgb =
            Rgb565WbLut::from_gains_black_level_and_gamma_q8(gains, black_level, GammaCurve::Srgb);
        let wb_linear = Rgb565WbLut::from_gains_and_gamma_q8(gains, GammaCurve::Linear);
        assert_eq!(wb_linear, Rgb565WbLut::from_gains_q8(gains));

        let dst_w = 19usize;
        let dst_h = 11usize;
        let src_w = dst_w * 2;
        let src_h = dst_h * 2;
        let raw_s = src_w + 5;
        let rgb_s = dst_w * 2 + 4;
        let raw: std::vec::Vec<u8> = (0..raw_s * src_h)
            .map(|i| ((i * 37 + 19) & 0xFF) as u8)
            .collect();

        for pattern in PATTERNS {
            let mut got_le = vec![0xAAu8; rgb_s * dst_h];
            let mut got_be = vec![0xAAu8; rgb_s * dst_h];
            bayer8_quad_rgb565_le_wb_band(
                &raw,
                raw_s,
                &mut got_le,
                rgb_s,
                dst_w,
                pattern,
                &wb_srgb,
                0..dst_h,
            );
            bayer8_quad_rgb565_be_wb_band(
                &raw,
                raw_s,
                &mut got_be,
                rgb_s,
                dst_w,
                pattern,
                &wb_srgb,
                0..dst_h,
            );

            for y in 0..dst_h {
                for x in 0..dst_w {
                    let t0 = raw[(2 * y) * raw_s + 2 * x];
                    let t1 = raw[(2 * y) * raw_s + 2 * x + 1];
                    let b0 = raw[(2 * y + 1) * raw_s + 2 * x];
                    let b1 = raw[(2 * y + 1) * raw_s + 2 * x + 1];
                    let (r, g1, g2, b) = match pattern {
                        CfaOrder::Rggb => (t0, t1, b0, b1),
                        CfaOrder::Bggr => (b1, t1, b0, t0),
                        CfaOrder::Grbg => (t1, t0, b1, b0),
                        CfaOrder::Gbrg => (b0, t0, b1, t1),
                    };
                    let g = ((g1 as u16 + g2 as u16 + 1) >> 1) as u8;
                    let map = |s: u8, gain: u16| -> u8 {
                        let sub = s.saturating_sub(black_level);
                        GammaLut::SRGB.apply(gain_q8_u8(sub, gain))
                    };
                    let want = pack_rgb565(map(r, gains[0]), map(g, gains[1]), map(b, gains[2]));
                    let off = y * rgb_s + x * 2;
                    assert_eq!([got_le[off], got_le[off + 1]], want.to_le_bytes());
                    assert_eq!([got_be[off], got_be[off + 1]], want.to_be_bytes());
                }
            }
        }
    }

    #[test]
    fn fill_bayer8_bars_demosaics_to_exact_8_colors_for_all_cfa_orders_and_splits() {
        let w = 64usize;
        let h = 16usize;
        let raw_s = w + 4;
        let dst_w = w / 2;
        let dst_h = h / 2;
        let rgb_s = dst_w * 2 + 4;

        for pattern in PATTERNS {
            let mut raw = vec![0xAAu8; raw_s * h];
            fill_bayer8_bars_band(&mut raw, raw_s, w, pattern, 0..h);

            // 3-way odd-boundary split parity.
            let mut raw_sp = vec![0xAAu8; raw_s * h];
            {
                let (b0, rest) = raw_sp.split_at_mut(3 * raw_s);
                let (b1, b2) = rest.split_at_mut(6 * raw_s);
                fill_bayer8_bars_band(b0, raw_s, w, pattern, 0..3);
                fill_bayer8_bars_band(b1, raw_s, w, pattern, 3..9);
                fill_bayer8_bars_band(b2, raw_s, w, pattern, 9..h);
            }
            assert_eq!(raw_sp, raw, "split parity failed for {pattern:?}");

            // Demosaic through bayer8_quad_rgb565_le_band: every bar (width 8 px raw = 4 px half)
            // must demosaic to the EXACT expected primary/secondary RGB565 color!
            let mut rgb = vec![0u8; rgb_s * dst_h];
            bayer8_quad_rgb565_le_band(&raw, raw_s, &mut rgb, rgb_s, dst_w, pattern, 0..dst_h);
            for y in 0..dst_h {
                for (bar, &[r, g, b]) in BAYER8_BARS_RGB.iter().enumerate() {
                    let want = pack_rgb565(r, g, b).to_le_bytes();
                    for dx in 0..4 {
                        let x = bar * 4 + dx;
                        let off = y * rgb_s + x * 2;
                        assert_eq!(
                            [rgb[off], rgb[off + 1]],
                            want,
                            "bar {bar} mismatch for {pattern:?} at ({x},{y})"
                        );
                    }
                }
            }
        }

        // Odd/unaligned width safety (width=27 -> bars have odd start columns).
        let mut odd_raw = vec![0u8; 27 * 4];
        fill_bayer8_bars_band(&mut odd_raw, 27, 27, CfaOrder::Grbg, 0..4);
    }

    #[test]
    fn bayer8_crop_rgb565_le_and_be_wb_match_full_frame_crop_and_splits() {
        let (w, h) = (24usize, 18usize);
        let src_s = w + 4;
        let mut raw = vec![0u8; src_s * h];
        for y in 0..h {
            for x in 0..w {
                raw[y * src_s + x] = ((x * 23 + y * 41 + (x ^ y) * 11) & 255) as u8;
            }
        }
        let lut = Rgb565WbLut::from_gains_black_level_and_gamma_q8(
            [320, 256, 384],
            8,
            crate::isp::GammaCurve::Srgb,
        );

        let rois = [
            (4usize, 6usize, 13usize, 9usize), // interior odd width/height
            (5, 7, 13, 9),                     // odd crop_x/crop_y align down to (4, 6)
            (12, 0, 12, 18),                   // flush with right & bottom borders
            (0, 10, 1, 8),                     // 1-px wide ROI
            (10, 8, 10, 10),                   // flush with bottom border
        ];

        for pattern in [
            CfaOrder::Rggb,
            CfaOrder::Bggr,
            CfaOrder::Grbg,
            CfaOrder::Gbrg,
        ] {
            let full_s = w * 2 + 6;
            let mut full_le = vec![0u8; full_s * h];
            let mut full_be = vec![0u8; full_s * h];
            bayer8_full_rgb565_le_wb_band(
                &raw,
                src_s,
                &mut full_le,
                full_s,
                w,
                h,
                pattern,
                &lut,
                0..h,
            );
            bayer8_full_rgb565_be_wb_band(
                &raw,
                src_s,
                &mut full_be,
                full_s,
                w,
                h,
                pattern,
                &lut,
                0..h,
            );

            for &(cx, cy, rw, rh) in &rois {
                let x0 = cx & !1;
                let y0 = cy & !1;
                let roi_s = rw * 2 + 4;
                let mut crop_le = vec![0xA5u8; roi_s * rh];
                let mut crop_be = vec![0xA5u8; roi_s * rh];
                let mut split_le = vec![0xA5u8; roi_s * rh];

                bayer8_crop_rgb565_le_wb_band(
                    &raw,
                    src_s,
                    w,
                    h,
                    cx,
                    cy,
                    rw,
                    &mut crop_le,
                    roi_s,
                    pattern,
                    &lut,
                    0..rh,
                );
                bayer8_crop_rgb565_be_wb_band(
                    &raw,
                    src_s,
                    w,
                    h,
                    cx,
                    cy,
                    rw,
                    &mut crop_be,
                    roi_s,
                    pattern,
                    &lut,
                    0..rh,
                );

                // Split-band parity across arbitrary ROI row partitions.
                let mid = rh / 2;
                for r in [0..mid, mid..rh] {
                    if !r.is_empty() {
                        let off = r.start * roi_s;
                        bayer8_crop_rgb565_le_wb_band(
                            &raw,
                            src_s,
                            w,
                            h,
                            cx,
                            cy,
                            rw,
                            &mut split_le[off..],
                            roi_s,
                            pattern,
                            &lut,
                            r,
                        );
                    }
                }
                assert_eq!(
                    crop_le, split_le,
                    "crop split mismatch {pattern:?} {cx},{cy}"
                );

                for ry in 0..rh {
                    let sy = y0 + ry;
                    let f_off = sy * full_s + x0 * 2;
                    let r_off = ry * roi_s;
                    assert_eq!(
                        &crop_le[r_off..r_off + rw * 2],
                        &full_le[f_off..f_off + rw * 2],
                        "crop LE mismatch {pattern:?} roi=({cx},{cy},{rw},{rh}) ry={ry}"
                    );
                    assert_eq!(
                        &crop_be[r_off..r_off + rw * 2],
                        &full_be[f_off..f_off + rw * 2],
                        "crop BE mismatch {pattern:?} roi=({cx},{cy},{rw},{rh}) ry={ry}"
                    );
                }
            }
        }
    }

    #[test]
    fn bayer8_to_r8_half_and_quarter_match_oracle_and_splits() {
        for q_w in [1usize, 2, 3, 4, 5, 7, 9] {
            for q_h in [1usize, 2, 3, 5] {
                let raw_w = q_w * 4;
                let raw_h = q_h * 4;
                let half_w = q_w * 2;
                let half_h = q_h * 2;
                let raw_s = raw_w + 5;
                let half_s = half_w + 3;
                let q_s = q_w + 4;

                let mut raw = vec![0u8; raw_s * raw_h];
                for y in 0..raw_h {
                    for x in 0..raw_w {
                        raw[y * raw_s + x] = ((x * 37 + y * 59 + (x ^ y) * 13) & 255) as u8;
                    }
                }

                // Half-res oracle: (t0 + t1 + b0 + b1 + 2) >> 2
                let mut oracle_h = vec![0x99u8; half_s * half_h];
                for y in 0..half_h {
                    for x in 0..half_w {
                        let s = raw[(2 * y) * raw_s + 2 * x] as u32
                            + raw[(2 * y) * raw_s + 2 * x + 1] as u32
                            + raw[(2 * y + 1) * raw_s + 2 * x] as u32
                            + raw[(2 * y + 1) * raw_s + 2 * x + 1] as u32;
                        oracle_h[y * half_s + x] = ((s + 2) >> 2) as u8;
                    }
                }
                let mut got_h = vec![0x99u8; half_s * half_h];
                let mut split_h = vec![0x99u8; half_s * half_h];
                bayer8_to_r8_half_band(&raw, raw_s, &mut got_h, half_s, half_w, 0..half_h);
                let mh = half_h / 2;
                for r in [0..mh, mh..half_h] {
                    if !r.is_empty() {
                        let off = r.start * half_s;
                        bayer8_to_r8_half_band(&raw, raw_s, &mut split_h[off..], half_s, half_w, r);
                    }
                }
                assert_eq!(got_h, oracle_h, "half mismatch {raw_w}x{raw_h}");
                assert_eq!(got_h, split_h, "half split mismatch {raw_w}x{raw_h}");

                // Quarter-res oracle: exact 4x4 (sum_16 + 8) >> 4
                let mut oracle_q = vec![0x77u8; q_s * q_h];
                for y in 0..q_h {
                    for x in 0..q_w {
                        let mut s = 0u32;
                        for dy in 0..4 {
                            for dx in 0..4 {
                                s += raw[(4 * y + dy) * raw_s + (4 * x + dx)] as u32;
                            }
                        }
                        oracle_q[y * q_s + x] = ((s + 8) >> 4) as u8;
                    }
                }
                let mut got_q = vec![0x77u8; q_s * q_h];
                let mut split_q = vec![0x77u8; q_s * q_h];
                bayer8_to_r8_quarter_band(&raw, raw_s, &mut got_q, q_s, q_w, 0..q_h);
                let mq = q_h / 2;
                for r in [0..mq, mq..q_h] {
                    if !r.is_empty() {
                        let off = r.start * q_s;
                        bayer8_to_r8_quarter_band(&raw, raw_s, &mut split_q[off..], q_s, q_w, r);
                    }
                }
                assert_eq!(got_q, oracle_q, "quarter mismatch {raw_w}x{raw_h}");
                assert_eq!(got_q, split_q, "quarter split mismatch {raw_w}x{raw_h}");
            }
        }
    }

    #[test]
    fn bayer8_crop_r8_band_matches_full_frame_crop_and_splits() {
        let (fw, fh) = (36usize, 26usize);
        let raw_s = fw + 5;
        let full_s = fw + 3;
        let mut raw = vec![0u8; raw_s * fh];
        for y in 0..fh {
            for x in 0..fw {
                raw[y * raw_s + x] = ((x * 41 + y * 67 + (x ^ y) * 19) & 255) as u8;
            }
        }

        let mut full = vec![0xA5u8; full_s * fh];
        bayer8_full_luma_band(&raw, raw_s, &mut full, full_s, fw, fh, 0..fh);

        for &(cx, cy, rw, rh) in &[
            (0usize, 0usize, 17usize, 13usize), // top-left interior
            (7, 5, 19, 11),                     // odd crop coords (aligned down to 6, 4)
            (18, 12, 18, 14),                   // hits right & bottom frame borders
            (4, 2, 1, 9),                       // 1-px wide interior strip
            (34, 24, 2, 2),                     // bottom-right 2x2 corner
        ] {
            let x0 = cx & !1;
            let y0 = cy & !1;
            let roi_s = rw + 4;
            let mut crop = vec![0x5Au8; roi_s * rh];
            let mut split = vec![0x5Au8; roi_s * rh];

            bayer8_crop_r8_band(&raw, raw_s, fw, fh, cx, cy, rw, &mut crop, roi_s, 0..rh);
            let mid = rh / 2;
            for r in [0..mid, mid..rh] {
                if !r.is_empty() {
                    let off = r.start * roi_s;
                    bayer8_crop_r8_band(
                        &raw,
                        raw_s,
                        fw,
                        fh,
                        cx,
                        cy,
                        rw,
                        &mut split[off..],
                        roi_s,
                        r,
                    );
                }
            }
            assert_eq!(
                crop, split,
                "bayer8_crop_r8 split mismatch ({cx},{cy},{rw},{rh})"
            );

            for ry in 0..rh {
                let sy = y0 + ry;
                assert_eq!(
                    &crop[ry * roi_s..ry * roi_s + rw],
                    &full[sy * full_s + x0..sy * full_s + x0 + rw],
                    "bayer8_crop_r8 mismatch ({cx},{cy},{rw},{rh}) ry={ry}"
                );
                assert!(
                    crop[ry * roi_s + rw..(ry + 1) * roi_s]
                        .iter()
                        .all(|&b| b == 0x5A)
                );
            }
        }
    }

    #[test]
    fn bayer8_full_luma_and_rgb565_wb_matches_separate_kernels_and_splits() {
        let lut =
            Rgb565WbLut::from_gains_black_level_and_gamma_q8([332, 256, 412], 8, GammaCurve::Srgb);

        for pattern in [
            CfaOrder::Rggb,
            CfaOrder::Bggr,
            CfaOrder::Grbg,
            CfaOrder::Gbrg,
        ] {
            for &(w, h) in &[(1usize, 1usize), (2, 2), (5, 7), (16, 12), (21, 15)] {
                let raw_s = w + 5;
                let luma_s = w + 3;
                let rgb_s = w * 2 + 4;
                let mut raw = vec![0u8; raw_s * h];
                for y in 0..h {
                    for x in 0..w {
                        raw[y * raw_s + x] = ((x * 53 + y * 89 + (x ^ y) * 17) & 255) as u8;
                    }
                }

                let mut want_luma = vec![0xAAu8; luma_s * h];
                let mut want_le = vec![0xBBu8; rgb_s * h];
                let mut want_be = vec![0xCCu8; rgb_s * h];
                bayer8_full_luma_band(&raw, raw_s, &mut want_luma, luma_s, w, h, 0..h);
                bayer8_full_rgb565_le_wb_band(
                    &raw,
                    raw_s,
                    &mut want_le,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &lut,
                    0..h,
                );
                bayer8_full_rgb565_be_wb_band(
                    &raw,
                    raw_s,
                    &mut want_be,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &lut,
                    0..h,
                );

                let mut got_luma_le = vec![0xAAu8; luma_s * h];
                let mut got_le = vec![0xBBu8; rgb_s * h];
                bayer8_full_luma_and_rgb565_le_wb_band(
                    &raw,
                    raw_s,
                    &mut got_luma_le,
                    luma_s,
                    &mut got_le,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &lut,
                    0..h,
                );
                assert_eq!(got_luma_le, want_luma, "fused LE luma {pattern:?} {w}x{h}");
                assert_eq!(got_le, want_le, "fused LE rgb {pattern:?} {w}x{h}");

                let mut got_luma_be = vec![0xAAu8; luma_s * h];
                let mut got_be = vec![0xCCu8; rgb_s * h];
                bayer8_full_luma_and_rgb565_be_wb_band(
                    &raw,
                    raw_s,
                    &mut got_luma_be,
                    luma_s,
                    &mut got_be,
                    rgb_s,
                    w,
                    h,
                    pattern,
                    &lut,
                    0..h,
                );
                assert_eq!(got_luma_be, want_luma, "fused BE luma {pattern:?} {w}x{h}");
                assert_eq!(got_be, want_be, "fused BE rgb {pattern:?} {w}x{h}");

                // 3-way N-core band split parity on odd split points.
                if h >= 7 {
                    let (s1, s2) = (2usize, h / 2 + 1);
                    let mut sp_l = vec![0xAAu8; luma_s * h];
                    let mut sp_r = vec![0xBBu8; rgb_s * h];
                    let (l0, lrest) = sp_l.split_at_mut(s1 * luma_s);
                    let (l1, l2) = lrest.split_at_mut((s2 - s1) * luma_s);
                    let (r0, rrest) = sp_r.split_at_mut(s1 * rgb_s);
                    let (r1, r2) = rrest.split_at_mut((s2 - s1) * rgb_s);
                    bayer8_full_luma_and_rgb565_le_wb_band(
                        &raw,
                        raw_s,
                        l0,
                        luma_s,
                        r0,
                        rgb_s,
                        w,
                        h,
                        pattern,
                        &lut,
                        0..s1,
                    );
                    bayer8_full_luma_and_rgb565_le_wb_band(
                        &raw,
                        raw_s,
                        l1,
                        luma_s,
                        r1,
                        rgb_s,
                        w,
                        h,
                        pattern,
                        &lut,
                        s1..s2,
                    );
                    bayer8_full_luma_and_rgb565_le_wb_band(
                        &raw,
                        raw_s,
                        l2,
                        luma_s,
                        r2,
                        rgb_s,
                        w,
                        h,
                        pattern,
                        &lut,
                        s2..h,
                    );
                    assert_eq!(sp_l, want_luma);
                    assert_eq!(sp_r, want_le);
                }
            }
        }
    }

    #[test]
    fn bayer8_to_btc4x4_half_and_quarter_match_two_pass_and_splits() {
        for &(out_w, out_h) in &[(1usize, 1usize), (3, 5), (8, 8), (13, 9), (16, 12)] {
            let bx = Btc4x4::blocks_x(out_w);
            let by = Btc4x4::blocks_y(out_h);
            let blk_s = bx * 4 + 4;

            // --- Half-res: 2x2 Bayer -> 1 luma -> 4x4 Btc4x4 ---
            let raw_hw = out_w * 2;
            let raw_hh = out_h * 2;
            let raw_hs = raw_hw + 5;
            let mut raw_h = vec![0u8; raw_hs * raw_hh];
            for y in 0..raw_hh {
                for x in 0..raw_hw {
                    raw_h[y * raw_hs + x] = ((x * 43 + y * 71 + (x ^ y) * 11) & 255) as u8;
                }
            }
            let mut tmp_r8_h = vec![0u8; out_w * out_h];
            bayer8_to_r8_half_band(&raw_h, raw_hs, &mut tmp_r8_h, out_w, out_w, 0..out_h);
            let mut want_h = vec![0x99u8; blk_s * by];
            crate::mcu::encode_r8_btc4x4_band(
                &tmp_r8_h,
                out_w,
                out_w,
                out_h,
                &mut want_h,
                blk_s,
                0..by,
            );

            let mut got_h = vec![0x99u8; blk_s * by];
            bayer8_to_btc4x4_half_band(&raw_h, raw_hs, out_w, out_h, &mut got_h, blk_s, 0..by);
            assert_eq!(got_h, want_h, "bayer8_to_btc4x4_half {out_w}x{out_h}");

            if by >= 3 {
                let mut sp_h = vec![0x99u8; blk_s * by];
                let (b0, rest) = sp_h.split_at_mut(blk_s);
                let (b1, b2) = rest.split_at_mut(blk_s);
                bayer8_to_btc4x4_half_band(&raw_h, raw_hs, out_w, out_h, b0, blk_s, 0..1);
                bayer8_to_btc4x4_half_band(&raw_h, raw_hs, out_w, out_h, b1, blk_s, 1..2);
                bayer8_to_btc4x4_half_band(&raw_h, raw_hs, out_w, out_h, b2, blk_s, 2..by);
                assert_eq!(sp_h, want_h, "bayer8_to_btc4x4_half split {out_w}x{out_h}");
            }

            // --- Quarter-res: 4x4 Bayer -> 1 luma -> 4x4 Btc4x4 ---
            let raw_qw = out_w * 4;
            let raw_qh = out_h * 4;
            let raw_qs = raw_qw + 7;
            let mut raw_q = vec![0u8; raw_qs * raw_qh];
            for y in 0..raw_qh {
                for x in 0..raw_qw {
                    raw_q[y * raw_qs + x] = ((x * 29 + y * 53 + (x ^ y) * 19) & 255) as u8;
                }
            }
            let mut tmp_r8_q = vec![0u8; out_w * out_h];
            bayer8_to_r8_quarter_band(&raw_q, raw_qs, &mut tmp_r8_q, out_w, out_w, 0..out_h);
            let mut want_q = vec![0x77u8; blk_s * by];
            crate::mcu::encode_r8_btc4x4_band(
                &tmp_r8_q,
                out_w,
                out_w,
                out_h,
                &mut want_q,
                blk_s,
                0..by,
            );

            let mut got_q = vec![0x77u8; blk_s * by];
            bayer8_to_btc4x4_quarter_band(&raw_q, raw_qs, out_w, out_h, &mut got_q, blk_s, 0..by);
            assert_eq!(got_q, want_q, "bayer8_to_btc4x4_quarter {out_w}x{out_h}");

            if by >= 3 {
                let mut sp_q = vec![0x77u8; blk_s * by];
                let (b0, rest) = sp_q.split_at_mut(blk_s);
                let (b1, b2) = rest.split_at_mut(blk_s);
                bayer8_to_btc4x4_quarter_band(&raw_q, raw_qs, out_w, out_h, b0, blk_s, 0..1);
                bayer8_to_btc4x4_quarter_band(&raw_q, raw_qs, out_w, out_h, b1, blk_s, 1..2);
                bayer8_to_btc4x4_quarter_band(&raw_q, raw_qs, out_w, out_h, b2, blk_s, 2..by);
                assert_eq!(
                    sp_q, want_q,
                    "bayer8_to_btc4x4_quarter split {out_w}x{out_h}"
                );
            }
        }
    }

    #[test]
    fn bayer8_aligned_u32_half_and_full_wb_match_byte_oracles_and_splits() {
        let gamma = crate::isp::ae_awb::build_srgb_lut_u8();
        let lut = Rgb565WbLut::from_gains_black_level_and_lut_q8([312, 256, 368], 4, &gamma);
        let u32_to_le_bytes = |slice: &[u32]| -> std::vec::Vec<u8> {
            let mut out = std::vec::Vec::with_capacity(slice.len() * 4);
            for &w in slice {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        // Full-res 68x26 (multiple of 4), half-res 34x13 (even) & 32x12 (multiple of 4).
        let (fw, fh) = (64usize, 24usize);
        let src_s_u32 = fw / 4 + 3;
        let src_s_b = src_s_u32 * 4;
        let mut src_u32 = vec![0u32; src_s_u32 * fh];
        for y in 0..fh {
            for w_idx in 0..fw / 4 {
                let x = w_idx * 4;
                let b0 = ((x * 29 + y * 53 + 7) & 255) as u8;
                let b1 = (((x + 1) * 29 + y * 53 + 11) & 255) as u8;
                let b2 = (((x + 2) * 29 + y * 53 + 19) & 255) as u8;
                let b3 = (((x + 3) * 29 + y * 53 + 23) & 255) as u8;
                src_u32[y * src_s_u32 + w_idx] = u32::from_le_bytes([b0, b1, b2, b3]);
            }
        }
        let src_b = u32_to_le_bytes(&src_u32);

        for pattern in [
            CfaOrder::Rggb,
            CfaOrder::Bggr,
            CfaOrder::Grbg,
            CfaOrder::Gbrg,
        ] {
            // 1. Full-res aligned u32 LE vs byte oracle + 3-way split.
            let dst_fs_u32 = fw / 2 + 2;
            let dst_fs_b = dst_fs_u32 * 4;
            let mut want_full = vec![0x55u8; dst_fs_b * fh];
            bayer8_full_rgb565_le_wb_band(
                &src_b,
                src_s_b,
                &mut want_full,
                dst_fs_b,
                fw,
                fh,
                pattern,
                &lut,
                0..fh,
            );

            let mut got_full = vec![0x5555_5555u32; dst_fs_u32 * fh];
            bayer8_full_rgb565_le_wb_aligned_band(
                &src_u32,
                src_s_u32,
                &mut got_full,
                dst_fs_u32,
                fw,
                fh,
                pattern,
                &lut,
                0..fh,
            );
            assert_eq!(
                u32_to_le_bytes(&got_full),
                want_full,
                "full aligned mismatch {pattern:?}"
            );

            let mut split_full = vec![0x5555_5555u32; dst_fs_u32 * fh];
            {
                let (b0, rest) = split_full.split_at_mut(7 * dst_fs_u32);
                let (b1, b2) = rest.split_at_mut(9 * dst_fs_u32);
                bayer8_full_rgb565_le_wb_aligned_band(
                    &src_u32,
                    src_s_u32,
                    b0,
                    dst_fs_u32,
                    fw,
                    fh,
                    pattern,
                    &lut,
                    0..7,
                );
                bayer8_full_rgb565_le_wb_aligned_band(
                    &src_u32,
                    src_s_u32,
                    b1,
                    dst_fs_u32,
                    fw,
                    fh,
                    pattern,
                    &lut,
                    7..16,
                );
                bayer8_full_rgb565_le_wb_aligned_band(
                    &src_u32,
                    src_s_u32,
                    b2,
                    dst_fs_u32,
                    fw,
                    fh,
                    pattern,
                    &lut,
                    16..fh,
                );
            }
            assert_eq!(split_full, got_full, "full aligned split {pattern:?}");

            // 2. Half-res aligned u32 LE & BE vs byte quad oracle + 3-way split.
            let (hw, hh) = (fw / 2, fh / 2);
            let dst_hs_u32 = hw / 2 + 2;
            let dst_hs_b = dst_hs_u32 * 4;
            let mut want_le = vec![0x33u8; dst_hs_b * hh];
            let mut want_be = vec![0x33u8; dst_hs_b * hh];
            bayer8_quad_rgb565_le_wb_band(
                &src_b,
                src_s_b,
                &mut want_le,
                dst_hs_b,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            bayer8_quad_rgb565_be_wb_band(
                &src_b,
                src_s_b,
                &mut want_be,
                dst_hs_b,
                hw,
                pattern,
                &lut,
                0..hh,
            );

            let mut got_le = vec![0x3333_3333u32; dst_hs_u32 * hh];
            let mut got_be = vec![0x3333_3333u32; dst_hs_u32 * hh];
            bayer8_half_rgb565_le_wb_band(
                &src_u32,
                src_s_u32,
                &mut got_le,
                dst_hs_u32,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            bayer8_half_rgb565_be_wb_band(
                &src_u32,
                src_s_u32,
                &mut got_be,
                dst_hs_u32,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            assert_eq!(
                u32_to_le_bytes(&got_le),
                want_le,
                "half LE mismatch {pattern:?}"
            );
            assert_eq!(
                u32_to_le_bytes(&got_be),
                want_be,
                "half BE mismatch {pattern:?}"
            );

            // 3. Half-res dual luma + RGB565 aligned u32 LE & BE vs byte oracle + split.
            let luma_s_u32 = hw / 4 + 1;
            let luma_s_b = luma_s_u32 * 4;
            let mut want_l = vec![0x77u8; luma_s_b * hh];
            let mut want_r_le = vec![0x77u8; dst_hs_b * hh];
            let mut want_r_be = vec![0x77u8; dst_hs_b * hh];
            bayer8_quad_luma_and_rgb565_le_wb_band(
                &src_b,
                src_s_b,
                &mut want_l,
                luma_s_b,
                &mut want_r_le,
                dst_hs_b,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            let mut want_l2 = vec![0x77u8; luma_s_b * hh];
            bayer8_quad_luma_and_rgb565_be_wb_band(
                &src_b,
                src_s_b,
                &mut want_l2,
                luma_s_b,
                &mut want_r_be,
                dst_hs_b,
                hw,
                pattern,
                &lut,
                0..hh,
            );

            let mut got_l = vec![0x7777_7777u32; luma_s_u32 * hh];
            let mut got_r_le = vec![0x7777_7777u32; dst_hs_u32 * hh];
            let mut got_l_be = vec![0x7777_7777u32; luma_s_u32 * hh];
            let mut got_r_be = vec![0x7777_7777u32; dst_hs_u32 * hh];
            bayer8_half_luma_and_rgb565_le_wb_band(
                &src_u32,
                src_s_u32,
                &mut got_l,
                luma_s_u32,
                &mut got_r_le,
                dst_hs_u32,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            bayer8_half_luma_and_rgb565_be_wb_band(
                &src_u32,
                src_s_u32,
                &mut got_l_be,
                luma_s_u32,
                &mut got_r_be,
                dst_hs_u32,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            assert_eq!(
                u32_to_le_bytes(&got_l),
                want_l,
                "half dual luma LE {pattern:?}"
            );
            assert_eq!(
                u32_to_le_bytes(&got_r_le),
                want_r_le,
                "half dual rgb LE {pattern:?}"
            );
            assert_eq!(
                u32_to_le_bytes(&got_l_be),
                want_l2,
                "half dual luma BE {pattern:?}"
            );
            assert_eq!(
                u32_to_le_bytes(&got_r_be),
                want_r_be,
                "half dual rgb BE {pattern:?}"
            );

            // 3-way split parity on half dual LE.
            let mut sp_l = vec![0x7777_7777u32; luma_s_u32 * hh];
            let mut sp_r = vec![0x7777_7777u32; dst_hs_u32 * hh];
            {
                let (l0, lr) = sp_l.split_at_mut(4 * luma_s_u32);
                let (l1, l2) = lr.split_at_mut(4 * luma_s_u32);
                let (r0, rr) = sp_r.split_at_mut(4 * dst_hs_u32);
                let (r1, r2) = rr.split_at_mut(4 * dst_hs_u32);
                bayer8_half_luma_and_rgb565_le_wb_band(
                    &src_u32,
                    src_s_u32,
                    l0,
                    luma_s_u32,
                    r0,
                    dst_hs_u32,
                    hw,
                    pattern,
                    &lut,
                    0..4,
                );
                bayer8_half_luma_and_rgb565_le_wb_band(
                    &src_u32,
                    src_s_u32,
                    l1,
                    luma_s_u32,
                    r1,
                    dst_hs_u32,
                    hw,
                    pattern,
                    &lut,
                    4..8,
                );
                bayer8_half_luma_and_rgb565_le_wb_band(
                    &src_u32,
                    src_s_u32,
                    l2,
                    luma_s_u32,
                    r2,
                    dst_hs_u32,
                    hw,
                    pattern,
                    &lut,
                    8..hh,
                );
            }
            assert_eq!(sp_l, got_l);
            assert_eq!(sp_r, got_r_le);
        }
    }

    #[test]
    fn bayer8_aligned_u32_quarter_and_full_dual_wb_match_oracles_and_splits() {
        let gamma = crate::isp::ae_awb::build_srgb_lut_u8();
        let lut = Rgb565WbLut::from_gains_black_level_and_lut_q8([304, 256, 352], 6, &gamma);
        let u32_to_le_bytes = |slice: &[u32]| -> std::vec::Vec<u8> {
            let mut out = std::vec::Vec::with_capacity(slice.len() * 4);
            for &w in slice {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        let (fw, fh) = (64usize, 36usize); // quarter = 16x9
        let src_s_u32 = fw / 4 + 2;
        let src_s_b = src_s_u32 * 4;
        let mut src_u32 = vec![0u32; src_s_u32 * fh];
        for y in 0..fh {
            for wi in 0..fw / 4 {
                let x = wi * 4;
                let px = |xx: usize| ((xx * 31 + y * 57 + (xx ^ y) * 13) & 255) as u8;
                src_u32[y * src_s_u32 + wi] =
                    u32::from_le_bytes([px(x), px(x + 1), px(x + 2), px(x + 3)]);
            }
        }
        let src_b = u32_to_le_bytes(&src_u32);

        for pattern in [
            CfaOrder::Rggb,
            CfaOrder::Bggr,
            CfaOrder::Grbg,
            CfaOrder::Gbrg,
        ] {
            // 1. Full-res aligned u32 dual luma + RGB565 LE vs separate byte-slice oracles + 3-way split.
            let ls_u32 = fw / 4 + 1;
            let ls_b = ls_u32 * 4;
            let rs_u32 = fw / 2 + 3;
            let rs_b = rs_u32 * 4;
            let mut want_l = vec![0x44u8; ls_b * fh];
            let mut want_r = vec![0x66u8; rs_b * fh];
            bayer8_full_luma_band(&src_b, src_s_b, &mut want_l, ls_b, fw, fh, 0..fh);
            bayer8_full_rgb565_le_wb_band(
                &src_b,
                src_s_b,
                &mut want_r,
                rs_b,
                fw,
                fh,
                pattern,
                &lut,
                0..fh,
            );

            let mut got_l = vec![0x4444_4444u32; ls_u32 * fh];
            let mut got_r = vec![0x6666_6666u32; rs_u32 * fh];
            bayer8_full_luma_and_rgb565_le_wb_aligned_band(
                &src_u32,
                src_s_u32,
                &mut got_l,
                ls_u32,
                &mut got_r,
                rs_u32,
                fw,
                fh,
                pattern,
                &lut,
                0..fh,
            );
            assert_eq!(
                u32_to_le_bytes(&got_l),
                want_l,
                "full dual luma {pattern:?}"
            );
            assert_eq!(u32_to_le_bytes(&got_r), want_r, "full dual rgb {pattern:?}");

            let mut sp_l = vec![0x4444_4444u32; ls_u32 * fh];
            let mut sp_r = vec![0x6666_6666u32; rs_u32 * fh];
            {
                let (l0, lr) = sp_l.split_at_mut(11 * ls_u32);
                let (l1, l2) = lr.split_at_mut(13 * ls_u32);
                let (r0, rr) = sp_r.split_at_mut(11 * rs_u32);
                let (r1, r2) = rr.split_at_mut(13 * rs_u32);
                bayer8_full_luma_and_rgb565_le_wb_aligned_band(
                    &src_u32,
                    src_s_u32,
                    l0,
                    ls_u32,
                    r0,
                    rs_u32,
                    fw,
                    fh,
                    pattern,
                    &lut,
                    0..11,
                );
                bayer8_full_luma_and_rgb565_le_wb_aligned_band(
                    &src_u32,
                    src_s_u32,
                    l1,
                    ls_u32,
                    r1,
                    rs_u32,
                    fw,
                    fh,
                    pattern,
                    &lut,
                    11..24,
                );
                bayer8_full_luma_and_rgb565_le_wb_aligned_band(
                    &src_u32,
                    src_s_u32,
                    l2,
                    ls_u32,
                    r2,
                    rs_u32,
                    fw,
                    fh,
                    pattern,
                    &lut,
                    24..fh,
                );
            }
            assert_eq!(sp_l, got_l);
            assert_eq!(sp_r, got_r);

            // 2. Quarter-res aligned u32 LE & BE vs naive 4x4 box-average oracle + 3-way split.
            let (qw, qh) = (fw / 4, fh / 4);
            let qs_u32 = qw / 2 + 2;
            let qs_b = qs_u32 * 4;
            let mut want_q_le = vec![0x22u8; qs_b * qh];
            let mut want_q_be = vec![0x22u8; qs_b * qh];
            for qy in 0..qh {
                for qx in 0..qw {
                    let (mut sa, mut sb, mut sc, mut sd) = (0u32, 0u32, 0u32, 0u32);
                    for dy in 0..2 {
                        let y0 = (4 * qy + 2 * dy) * src_s_b + 4 * qx;
                        let y1 = (4 * qy + 2 * dy + 1) * src_s_b + 4 * qx;
                        for dx in 0..2 {
                            sa += src_b[y0 + 2 * dx] as u32;
                            sb += src_b[y0 + 2 * dx + 1] as u32;
                            sc += src_b[y1 + 2 * dx] as u32;
                            sd += src_b[y1 + 2 * dx + 1] as u32;
                        }
                    }
                    let (r, g, b) = match pattern {
                        CfaOrder::Rggb => ((sa + 2) >> 2, (sb + sc + 4) >> 3, (sd + 2) >> 2),
                        CfaOrder::Bggr => ((sd + 2) >> 2, (sb + sc + 4) >> 3, (sa + 2) >> 2),
                        CfaOrder::Grbg => ((sb + 2) >> 2, (sa + sd + 4) >> 3, (sc + 2) >> 2),
                        CfaOrder::Gbrg => ((sc + 2) >> 2, (sa + sd + 4) >> 3, (sb + 2) >> 2),
                    };
                    let px = lut.r[r as usize] | lut.g[g as usize] | lut.b[b as usize];
                    want_q_le[qy * qs_b + qx * 2..qy * qs_b + qx * 2 + 2]
                        .copy_from_slice(&px.to_le_bytes());
                    want_q_be[qy * qs_b + qx * 2..qy * qs_b + qx * 2 + 2]
                        .copy_from_slice(&px.to_be_bytes());
                }
            }

            let mut got_q_le = vec![0x2222_2222u32; qs_u32 * qh];
            let mut got_q_be = vec![0x2222_2222u32; qs_u32 * qh];
            bayer8_quarter_rgb565_le_wb_band(
                &src_u32,
                src_s_u32,
                &mut got_q_le,
                qs_u32,
                qw,
                pattern,
                &lut,
                0..qh,
            );
            bayer8_quarter_rgb565_be_wb_band(
                &src_u32,
                src_s_u32,
                &mut got_q_be,
                qs_u32,
                qw,
                pattern,
                &lut,
                0..qh,
            );
            assert_eq!(
                u32_to_le_bytes(&got_q_le),
                want_q_le,
                "quarter LE {pattern:?}"
            );
            assert_eq!(
                u32_to_le_bytes(&got_q_be),
                want_q_be,
                "quarter BE {pattern:?}"
            );

            let mut sp_q = vec![0x2222_2222u32; qs_u32 * qh];
            {
                let (b0, rest) = sp_q.split_at_mut(3 * qs_u32);
                let (b1, b2) = rest.split_at_mut(3 * qs_u32);
                bayer8_quarter_rgb565_le_wb_band(
                    &src_u32,
                    src_s_u32,
                    b0,
                    qs_u32,
                    qw,
                    pattern,
                    &lut,
                    0..3,
                );
                bayer8_quarter_rgb565_le_wb_band(
                    &src_u32,
                    src_s_u32,
                    b1,
                    qs_u32,
                    qw,
                    pattern,
                    &lut,
                    3..6,
                );
                bayer8_quarter_rgb565_le_wb_band(
                    &src_u32,
                    src_s_u32,
                    b2,
                    qs_u32,
                    qw,
                    pattern,
                    &lut,
                    6..qh,
                );
            }
            assert_eq!(sp_q, got_q_le);
        }
    }

    #[test]
    fn bayer8_quad2x2_rgb565_aligned_matches_half_replication_and_splits() {
        let gamma = crate::isp::ae_awb::build_srgb_lut_u8();
        let lut = Rgb565WbLut::from_gains_black_level_and_lut_q8([296, 256, 344], 4, &gamma);
        let (w, h) = (64usize, 24usize);
        let src_s = w / 4 + 2;
        let dst_s = w / 2 + 3;
        let mut src = vec![0u32; src_s * h];
        for y in 0..h {
            for wi in 0..w / 4 {
                let x = wi * 4;
                let px = |xx: usize| ((xx * 37 + y * 53 + (xx ^ y) * 11) & 255) as u8;
                src[y * src_s + wi] = u32::from_le_bytes([px(x), px(x + 1), px(x + 2), px(x + 3)]);
            }
        }

        for pattern in [
            CfaOrder::Rggb,
            CfaOrder::Bggr,
            CfaOrder::Grbg,
            CfaOrder::Gbrg,
        ] {
            let (hw, hh) = (w / 2, h / 2);
            let mut half_le = vec![0u32; (hw / 2) * hh];
            let mut half_be = vec![0u32; (hw / 2) * hh];
            bayer8_half_rgb565_le_wb_band(
                &src,
                src_s,
                &mut half_le,
                hw / 2,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            bayer8_half_rgb565_be_wb_band(
                &src,
                src_s,
                &mut half_be,
                hw / 2,
                hw,
                pattern,
                &lut,
                0..hh,
            );

            let mut got_le = vec![0x5555_5555u32; dst_s * h];
            let mut got_be = vec![0x5555_5555u32; dst_s * h];
            bayer8_quad2x2_rgb565_le_wb_aligned_band(
                &src,
                src_s,
                &mut got_le,
                dst_s,
                w,
                pattern,
                &lut,
                0..h,
            );
            bayer8_quad2x2_rgb565_be_wb_aligned_band(
                &src,
                src_s,
                &mut got_be,
                dst_s,
                w,
                pattern,
                &lut,
                0..h,
            );

            // Every 2x2 output block matches the replicated half-res pixel for LE and BE.
            for cy in 0..hh {
                let y_e = cy * 2;
                let y_o = y_e + 1;
                assert_eq!(
                    &got_le[y_e * dst_s..y_e * dst_s + w / 2],
                    &got_le[y_o * dst_s..y_o * dst_s + w / 2],
                    "LE even/odd row mismatch {pattern:?}"
                );
                assert_eq!(
                    &got_be[y_e * dst_s..y_e * dst_s + w / 2],
                    &got_be[y_o * dst_s..y_o * dst_s + w / 2],
                    "BE even/odd row mismatch {pattern:?}"
                );
                for cx_pair in 0..hw / 2 {
                    let hle = half_le[cy * (hw / 2) + cx_pair];
                    let p0_le = hle & 0xFFFF;
                    let p1_le = hle >> 16;
                    assert_eq!(got_le[y_e * dst_s + cx_pair * 2], p0_le | (p0_le << 16));
                    assert_eq!(got_le[y_e * dst_s + cx_pair * 2 + 1], p1_le | (p1_le << 16));

                    let hbe = half_be[cy * (hw / 2) + cx_pair];
                    let p0_be = hbe & 0xFFFF;
                    let p1_be = hbe >> 16;
                    assert_eq!(got_be[y_e * dst_s + cx_pair * 2], p0_be | (p0_be << 16));
                    assert_eq!(got_be[y_e * dst_s + cx_pair * 2 + 1], p1_be | (p1_be << 16));
                }
            }

            // 3-way even-row N-core band split parity.
            let mut sp = vec![0x5555_5555u32; dst_s * h];
            {
                let (b0, rest) = sp.split_at_mut(6 * dst_s);
                let (b1, b2) = rest.split_at_mut(10 * dst_s);
                bayer8_quad2x2_rgb565_le_wb_aligned_band(
                    &src,
                    src_s,
                    b0,
                    dst_s,
                    w,
                    pattern,
                    &lut,
                    0..6,
                );
                bayer8_quad2x2_rgb565_le_wb_aligned_band(
                    &src,
                    src_s,
                    b1,
                    dst_s,
                    w,
                    pattern,
                    &lut,
                    6..16,
                );
                bayer8_quad2x2_rgb565_le_wb_aligned_band(
                    &src,
                    src_s,
                    b2,
                    dst_s,
                    w,
                    pattern,
                    &lut,
                    16..h,
                );
            }
            assert_eq!(sp, got_le);
        }
    }

    #[test]
    fn bayer8_quad2x2_and_half_luma_aligned_matches_separate_kernels_and_splits() {
        let gamma = crate::isp::ae_awb::build_srgb_lut_u8();
        let lut = Rgb565WbLut::from_gains_black_level_and_lut_q8([308, 256, 360], 5, &gamma);
        let (w, h) = (64usize, 24usize);
        let (hw, hh) = (w / 2, h / 2);
        let src_s = w / 4 + 2;
        let luma_s = hw / 4 + 1;
        let rgb_s = w / 2 + 3;
        let mut src = vec![0u32; src_s * h];
        for y in 0..h {
            for wi in 0..w / 4 {
                let x = wi * 4;
                let px = |xx: usize| ((xx * 41 + y * 59 + (xx ^ y) * 17) & 255) as u8;
                src[y * src_s + wi] = u32::from_le_bytes([px(x), px(x + 1), px(x + 2), px(x + 3)]);
            }
        }

        for pattern in [
            CfaOrder::Rggb,
            CfaOrder::Bggr,
            CfaOrder::Grbg,
            CfaOrder::Gbrg,
        ] {
            let mut want_l = vec![0x3333_3333u32; luma_s * hh];
            let mut tmp_half_rgb = vec![0u32; (hw / 2) * hh];
            bayer8_half_luma_and_rgb565_le_wb_band(
                &src,
                src_s,
                &mut want_l,
                luma_s,
                &mut tmp_half_rgb,
                hw / 2,
                hw,
                pattern,
                &lut,
                0..hh,
            );
            let mut want_rgb_le = vec![0x5555_5555u32; rgb_s * h];
            let mut want_rgb_be = vec![0x5555_5555u32; rgb_s * h];
            bayer8_quad2x2_rgb565_le_wb_aligned_band(
                &src,
                src_s,
                &mut want_rgb_le,
                rgb_s,
                w,
                pattern,
                &lut,
                0..h,
            );
            bayer8_quad2x2_rgb565_be_wb_aligned_band(
                &src,
                src_s,
                &mut want_rgb_be,
                rgb_s,
                w,
                pattern,
                &lut,
                0..h,
            );

            let mut got_l_le = vec![0x3333_3333u32; luma_s * hh];
            let mut got_rgb_le = vec![0x5555_5555u32; rgb_s * h];
            let mut got_l_be = vec![0x3333_3333u32; luma_s * hh];
            let mut got_rgb_be = vec![0x5555_5555u32; rgb_s * h];
            bayer8_quad2x2_rgb565_and_half_luma_le_wb_aligned_band(
                &src,
                src_s,
                &mut got_l_le,
                luma_s,
                &mut got_rgb_le,
                rgb_s,
                w,
                pattern,
                &lut,
                0..h,
            );
            bayer8_quad2x2_rgb565_and_half_luma_be_wb_aligned_band(
                &src,
                src_s,
                &mut got_l_be,
                luma_s,
                &mut got_rgb_be,
                rgb_s,
                w,
                pattern,
                &lut,
                0..h,
            );
            assert_eq!(got_l_le, want_l, "fused half luma LE {pattern:?}");
            assert_eq!(got_rgb_le, want_rgb_le, "fused quad2x2 rgb LE {pattern:?}");
            assert_eq!(got_l_be, want_l, "fused half luma BE {pattern:?}");
            assert_eq!(got_rgb_be, want_rgb_be, "fused quad2x2 rgb BE {pattern:?}");

            // Exact 3-way even-row N-core band split parity.
            let mut sp_l = vec![0x3333_3333u32; luma_s * hh];
            let mut sp_r = vec![0x5555_5555u32; rgb_s * h];
            {
                let (l0, lr) = sp_l.split_at_mut(3 * luma_s);
                let (l1, l2) = lr.split_at_mut(5 * luma_s);
                let (r0, rr) = sp_r.split_at_mut(6 * rgb_s);
                let (r1, r2) = rr.split_at_mut(10 * rgb_s);
                bayer8_quad2x2_rgb565_and_half_luma_le_wb_aligned_band(
                    &src,
                    src_s,
                    l0,
                    luma_s,
                    r0,
                    rgb_s,
                    w,
                    pattern,
                    &lut,
                    0..6,
                );
                bayer8_quad2x2_rgb565_and_half_luma_le_wb_aligned_band(
                    &src,
                    src_s,
                    l1,
                    luma_s,
                    r1,
                    rgb_s,
                    w,
                    pattern,
                    &lut,
                    6..16,
                );
                bayer8_quad2x2_rgb565_and_half_luma_le_wb_aligned_band(
                    &src,
                    src_s,
                    l2,
                    luma_s,
                    r2,
                    rgb_s,
                    w,
                    pattern,
                    &lut,
                    16..h,
                );
            }
            assert_eq!(sp_l, got_l_le);
            assert_eq!(sp_r, got_rgb_le);
        }
    }

    #[test]
    fn bayer8_quarter_luma_and_rgb565_aligned_matches_separate_and_splits() {
        let gamma = crate::isp::ae_awb::build_srgb_lut_u8();
        let lut = Rgb565WbLut::from_gains_black_level_and_lut_q8([300, 256, 356], 4, &gamma);
        let u32_to_le_bytes = |slice: &[u32]| -> std::vec::Vec<u8> {
            let mut out = std::vec::Vec::with_capacity(slice.len() * 4);
            for &w in slice {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        let (fw, fh) = (64usize, 36usize); // quarter = 16x9
        let (qw, qh) = (fw / 4, fh / 4);
        let src_s = fw / 4 + 2;
        let luma_s = qw / 4 + 1;
        let rgb_s = qw / 2 + 2;
        let mut src = vec![0u32; src_s * fh];
        for y in 0..fh {
            for wi in 0..fw / 4 {
                let x = wi * 4;
                let px = |xx: usize| ((xx * 29 + y * 61 + (xx ^ y) * 19) & 255) as u8;
                src[y * src_s + wi] = u32::from_le_bytes([px(x), px(x + 1), px(x + 2), px(x + 3)]);
            }
        }
        let src_b = u32_to_le_bytes(&src);
        let mut want_l_b = vec![0x44u8; (luma_s * 4) * qh];
        bayer8_to_r8_quarter_band(&src_b, src_s * 4, &mut want_l_b, luma_s * 4, qw, 0..qh);

        for pattern in [
            CfaOrder::Rggb,
            CfaOrder::Bggr,
            CfaOrder::Grbg,
            CfaOrder::Gbrg,
        ] {
            let mut want_r_le = vec![0x5555_5555u32; rgb_s * qh];
            let mut want_r_be = vec![0x5555_5555u32; rgb_s * qh];
            bayer8_quarter_rgb565_le_wb_band(
                &src,
                src_s,
                &mut want_r_le,
                rgb_s,
                qw,
                pattern,
                &lut,
                0..qh,
            );
            bayer8_quarter_rgb565_be_wb_band(
                &src,
                src_s,
                &mut want_r_be,
                rgb_s,
                qw,
                pattern,
                &lut,
                0..qh,
            );

            let mut got_l_le = vec![0x4444_4444u32; luma_s * qh];
            let mut got_r_le = vec![0x5555_5555u32; rgb_s * qh];
            let mut got_l_be = vec![0x4444_4444u32; luma_s * qh];
            let mut got_r_be = vec![0x5555_5555u32; rgb_s * qh];
            bayer8_quarter_luma_and_rgb565_le_wb_aligned_band(
                &src,
                src_s,
                &mut got_l_le,
                luma_s,
                &mut got_r_le,
                rgb_s,
                qw,
                pattern,
                &lut,
                0..qh,
            );
            bayer8_quarter_luma_and_rgb565_be_wb_aligned_band(
                &src,
                src_s,
                &mut got_l_be,
                luma_s,
                &mut got_r_be,
                rgb_s,
                qw,
                pattern,
                &lut,
                0..qh,
            );
            assert_eq!(
                u32_to_le_bytes(&got_l_le),
                want_l_b,
                "quarter dual luma LE {pattern:?}"
            );
            assert_eq!(got_r_le, want_r_le, "quarter dual rgb LE {pattern:?}");
            assert_eq!(
                u32_to_le_bytes(&got_l_be),
                want_l_b,
                "quarter dual luma BE {pattern:?}"
            );
            assert_eq!(got_r_be, want_r_be, "quarter dual rgb BE {pattern:?}");

            // Exact 3-way N-core band split parity.
            let mut sp_l = vec![0x4444_4444u32; luma_s * qh];
            let mut sp_r = vec![0x5555_5555u32; rgb_s * qh];
            {
                let (l0, lr) = sp_l.split_at_mut(3 * luma_s);
                let (l1, l2) = lr.split_at_mut(3 * luma_s);
                let (r0, rr) = sp_r.split_at_mut(3 * rgb_s);
                let (r1, r2) = rr.split_at_mut(3 * rgb_s);
                bayer8_quarter_luma_and_rgb565_le_wb_aligned_band(
                    &src,
                    src_s,
                    l0,
                    luma_s,
                    r0,
                    rgb_s,
                    qw,
                    pattern,
                    &lut,
                    0..3,
                );
                bayer8_quarter_luma_and_rgb565_le_wb_aligned_band(
                    &src,
                    src_s,
                    l1,
                    luma_s,
                    r1,
                    rgb_s,
                    qw,
                    pattern,
                    &lut,
                    3..6,
                );
                bayer8_quarter_luma_and_rgb565_le_wb_aligned_band(
                    &src,
                    src_s,
                    l2,
                    luma_s,
                    r2,
                    rgb_s,
                    qw,
                    pattern,
                    &lut,
                    6..qh,
                );
            }
            assert_eq!(sp_l, got_l_le);
            assert_eq!(sp_r, got_r_le);
        }
    }

    #[test]
    fn bayer8_half_color_mask_wb_matches_naive_oracle_all_cfa_and_splits() {
        use crate::mcu::{
            Blob, BlobConnectivity, r8_dilate_3x3_band, r8_erode_3x3_band, r8_find_blobs,
        };

        let (dst_w, dst_h) = (24usize, 14usize);
        let (src_w, src_h) = (dst_w * 2, dst_h * 2);
        let src_s = src_w / 4 + 2;
        let dst_s = dst_w / 4 + 1;
        let gains_q8 = [320u16, 256, 288];
        let gate = ColorGate::red();

        for pattern in PATTERNS {
            // Generate a Bayer frame with a red block + 1-px noise speckle + random background.
            let mut raw = vec![0u8; src_h * src_w];
            let mut state = 0x9E37_79B9u32 ^ (pattern as u32);
            for y in 0..src_h {
                for x in 0..src_w {
                    state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                    let hx = x / 2;
                    let hy = y / 2;
                    let (r, g, b) = if (6..12).contains(&hx) && (4..10).contains(&hy) {
                        (185u8, 22u8, 20u8) // after R gain 320/256 -> ~231 -> strong red target
                    } else if hx == 2 && hy == 2 {
                        (190u8, 15u8, 15u8) // isolated 1-px speckle
                    } else {
                        let v = ((state >> 24) & 0x7F) as u8;
                        (v, v, v) // desaturated background
                    };
                    let px = match (pattern, y & 1, x & 1) {
                        (CfaOrder::Rggb, 0, 0)
                        | (CfaOrder::Bggr, 1, 1)
                        | (CfaOrder::Grbg, 0, 1)
                        | (CfaOrder::Gbrg, 1, 0) => r,
                        (CfaOrder::Rggb, 1, 1)
                        | (CfaOrder::Bggr, 0, 0)
                        | (CfaOrder::Grbg, 1, 0)
                        | (CfaOrder::Gbrg, 0, 1) => b,
                        _ => g,
                    };
                    raw[y * src_w + x] = px;
                }
            }

            let mut src_u32 = vec![0u32; src_h * src_s];
            for y in 0..src_h {
                for wx in 0..(src_w / 4) {
                    let b = &raw[y * src_w + wx * 4..y * src_w + wx * 4 + 4];
                    src_u32[y * src_s + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
            }

            let mut got = vec![0x5555_5555u32; dst_h * dst_s];
            bayer8_half_color_mask_wb_band(
                &src_u32,
                src_s,
                &mut got,
                dst_s,
                dst_w,
                pattern,
                gains_q8,
                gate,
                0..dst_h,
            );

            // Independent naive byte oracle.
            let apply_gain =
                |v: u8, g: u16| -> u8 { (((v as u32) * (g as u32) + 128) >> 8).min(255) as u8 };
            for hy in 0..dst_h {
                for hx in 0..dst_w {
                    let tl = raw[(2 * hy) * src_w + (2 * hx)];
                    let tr = raw[(2 * hy) * src_w + (2 * hx + 1)];
                    let bl = raw[(2 * hy + 1) * src_w + (2 * hx)];
                    let br = raw[(2 * hy + 1) * src_w + (2 * hx + 1)];
                    let (r0, g0, g1, b0) = match pattern {
                        CfaOrder::Rggb => (tl, tr, bl, br),
                        CfaOrder::Bggr => (br, tr, bl, tl),
                        CfaOrder::Grbg => (tr, tl, br, bl),
                        CfaOrder::Gbrg => (bl, tl, br, tr),
                    };
                    let r8 = apply_gain(r0, gains_q8[0]);
                    let g8 = apply_gain(((g0 as u16 + g1 as u16) >> 1) as u8, gains_q8[1]);
                    let b8 = apply_gain(b0, gains_q8[2]);
                    let want = if gate.matches_rgb8(r8, g8, b8) {
                        0xFFu8
                    } else {
                        0x00u8
                    };
                    let got_b = got[hy * dst_s + (hx / 4)].to_le_bytes()[hx & 3];
                    assert_eq!(got_b, want, "pattern={pattern:?} ({hx},{hy})");
                }
            }

            // 3-band split parity.
            let mut split = vec![0x5555_5555u32; dst_h * dst_s];
            for band in [0..4, 4..10, 10..dst_h] {
                bayer8_half_color_mask_wb_band(
                    &src_u32,
                    src_s,
                    &mut split[band.start * dst_s..],
                    dst_s,
                    dst_w,
                    pattern,
                    gains_q8,
                    gate,
                    band,
                );
            }
            assert_eq!(split, got);

            // End-to-end robotics pipeline: Bayer8 -> color mask -> SWAR erode -> SWAR dilate -> r8_find_blobs.
            let mut eroded = vec![0u32; dst_h * dst_s];
            let mut opened = vec![0u32; dst_h * dst_s];
            r8_erode_3x3_band(&got, dst_s, &mut eroded, dst_s, dst_w, dst_h, 0..dst_h);
            r8_dilate_3x3_band(&eroded, dst_s, &mut opened, dst_s, dst_w, dst_h, 0..dst_h);
            let mut mask_u8 = vec![0u8; dst_h * dst_w];
            for y in 0..dst_h {
                for wx in 0..(dst_w / 4) {
                    let b = opened[y * dst_s + wx].to_le_bytes();
                    mask_u8[y * dst_w + wx * 4..y * dst_w + wx * 4 + 4].copy_from_slice(&b);
                }
            }
            let mut blobs = [Blob::default(); 8];
            let count = r8_find_blobs(
                &mask_u8,
                dst_w,
                dst_w,
                dst_h,
                1,
                4,
                BlobConnectivity::Four,
                &mut blobs,
            );
            assert_eq!(
                count, 1,
                "speckle should be removed leaving 1 clean target blob"
            );
            assert_eq!(blobs[0].area, 36);
            assert_eq!(
                (blobs[0].x0, blobs[0].y0, blobs[0].x1, blobs[0].y1),
                (6, 4, 11, 9)
            );
        }
    }

    #[test]
    fn bayer8_3a_stats_band_all_cfa_wb_focus_and_merge_parity() {
        let (src_w, src_h) = (64usize, 48usize);
        let (half_w, half_h) = (src_w / 2, src_h / 2);
        let stride = src_w + 6;

        for pattern in PATTERNS {
            // 1. Tinted uniform-ish scene + shadow/highlight regions -> exact oracle + WB + merge.
            let mut raw = vec![0u8; src_h * stride];
            for y in 0..src_h {
                for x in 0..src_w {
                    let hx = x / 2;
                    let hy = y / 2;
                    let (r, g, b) = if hx < 4 {
                        (4u8, 4u8, 4u8) // shadow clipped
                    } else if hx >= half_w - 4 {
                        (252u8, 240u8, 230u8) // highlight clipped
                    } else {
                        // Green-heavy scene (R=64, G=128, B=96) -> r_gain ~ 512, b_gain ~ 341
                        let stripe = if ((hx + hy) & 1) == 0 { 20u8 } else { 0u8 };
                        (64 + stripe, 128 + stripe, 96 + stripe)
                    };
                    raw[y * stride + x] = match (pattern, y & 1, x & 1) {
                        (CfaOrder::Rggb, 0, 0)
                        | (CfaOrder::Bggr, 1, 1)
                        | (CfaOrder::Grbg, 0, 1)
                        | (CfaOrder::Gbrg, 1, 0) => r,
                        (CfaOrder::Rggb, 1, 1)
                        | (CfaOrder::Bggr, 0, 0)
                        | (CfaOrder::Grbg, 1, 0)
                        | (CfaOrder::Gbrg, 0, 1) => b,
                        _ => g,
                    };
                }
            }

            for &step in &[1usize, 2, 3] {
                let full = bayer8_3a_stats_band(
                    &raw,
                    stride,
                    src_w,
                    src_h,
                    pattern,
                    step,
                    8,
                    250,
                    0..half_h,
                );
                let s0 =
                    bayer8_3a_stats_band(&raw, stride, src_w, src_h, pattern, step, 8, 250, 0..7);
                let s1 =
                    bayer8_3a_stats_band(&raw, stride, src_w, src_h, pattern, step, 8, 250, 7..17);
                let s2 = bayer8_3a_stats_band(
                    &raw,
                    stride,
                    src_w,
                    src_h,
                    pattern,
                    step,
                    8,
                    250,
                    17..half_h,
                );
                assert_eq!(
                    s0.merge(&s1).merge(&s2),
                    full,
                    "merge parity failed pattern={pattern:?} step={step}"
                );
                assert_eq!(full.hist.iter().sum::<u32>(), full.cell_count);
                assert!(full.shadow_clipped > 0 && full.highlight_clipped > 0);
                let [rg, gg, bg] = full.gray_world_gains_q8(1024);
                assert_eq!(gg, 256);
                assert!(
                    rg > bg && bg > 256,
                    "expected rg > bg > 256, got {rg}, {bg}"
                );
            }

            // 2. Focus sharpness: sharp high-contrast edge beats blurred low-contrast edge.
            let mut sharp = vec![0u8; src_h * src_w];
            let mut blurry = vec![0u8; src_h * src_w];
            for y in 0..src_h {
                for x in 0..src_w {
                    let hx = x / 2;
                    let hy = y / 2;
                    sharp[y * src_w + x] = if ((hx / 2) ^ (hy / 2)) & 1 == 0 {
                        220
                    } else {
                        30
                    };
                    blurry[y * src_w + x] = if ((hx / 2) ^ (hy / 2)) & 1 == 0 {
                        135
                    } else {
                        115
                    };
                }
            }
            let st_sharp =
                bayer8_3a_stats_band(&sharp, src_w, src_w, src_h, pattern, 1, 8, 250, 0..half_h);
            let st_blur =
                bayer8_3a_stats_band(&blurry, src_w, src_w, src_h, pattern, 1, 8, 250, 0..half_h);
            assert!(
                st_sharp.mean_focus_score() > st_blur.mean_focus_score() * 20,
                "sharp={} blur={}",
                st_sharp.mean_focus_score(),
                st_blur.mean_focus_score()
            );
        }
    }

    #[test]
    fn bayer8_hot_pixel_fix_removes_defects_preserves_edges_and_splits() {
        let (w, h) = (32usize, 24usize);
        let src_s = w + 4;
        let dst_s = w + 3;

        for pattern in PATTERNS {
            // Sharp vertical step edge (left half 40, right half 200) — must stay 100% untouched!
            let mut clean = vec![0u8; h * src_s];
            for y in 0..h {
                for x in 0..w {
                    clean[y * src_s + x] = if x < w / 2 { 40 } else { 200 };
                }
            }
            let mut clean_out = vec![0u8; h * dst_s];
            let fixed_clean = bayer8_hot_pixel_fix_band(
                &clean,
                src_s,
                &mut clean_out,
                dst_s,
                w,
                h,
                pattern,
                32,
                0..h,
            );
            assert_eq!(fixed_clean, 0, "clean step edge must not be altered");
            for y in 0..h {
                assert_eq!(
                    &clean_out[y * dst_s..y * dst_s + w],
                    &clean[y * src_s..y * src_s + w]
                );
            }

            // Inject 2 hot pixels (1 on R/B site, 1 on G site) + 2 dead pixels (1 on R/B, 1 on G).
            let mut noisy = clean.clone();
            noisy[6 * src_s + 6] = 255; // hot on (even, even)
            noisy[8 * src_s + 7] = 252; // hot on (odd, even)
            noisy[10 * src_s + 22] = 0; // dead on (even, even)
            noisy[12 * src_s + 23] = 2; // dead on (odd, even)

            let mut fixed_out = vec![0xAAu8; h * dst_s];
            let fixed_cnt = bayer8_hot_pixel_fix_band(
                &noisy,
                src_s,
                &mut fixed_out,
                dst_s,
                w,
                h,
                pattern,
                32,
                0..h,
            );
            assert_eq!(fixed_cnt, 4, "pattern={pattern:?}");
            // All 4 defects restored to exact background (40 on left, 200 on right) and step edge intact!
            for y in 0..h {
                assert_eq!(
                    &fixed_out[y * dst_s..y * dst_s + w],
                    &clean[y * src_s..y * src_s + w],
                    "pattern={pattern:?} row={y}"
                );
            }

            // 3-band N-core split parity.
            let mut split_out = vec![0xAAu8; h * dst_s];
            let c0 = bayer8_hot_pixel_fix_band(
                &noisy,
                src_s,
                &mut split_out,
                dst_s,
                w,
                h,
                pattern,
                32,
                0..7,
            );
            let c1 = bayer8_hot_pixel_fix_band(
                &noisy,
                src_s,
                &mut split_out[7 * dst_s..],
                dst_s,
                w,
                h,
                pattern,
                32,
                7..15,
            );
            let c2 = bayer8_hot_pixel_fix_band(
                &noisy,
                src_s,
                &mut split_out[15 * dst_s..],
                dst_s,
                w,
                h,
                pattern,
                32,
                15..h,
            );
            assert_eq!(c0 + c1 + c2, fixed_cnt);
            assert_eq!(split_out, fixed_out);
        }
    }

    #[test]
    fn bayer8_resize_to_rgb_i8_wb_band_matches_oracle_all_cfa_modes_and_splits() {
        let modes = [
            RgbI8NormMode::Symmetric,
            RgbI8NormMode::AffineQ8 {
                mean: [123, 117, 104],
                scale_q8: [320, 290, 270],
            },
        ];
        let gains = [330u16, 256u16, 390u16];

        for &(sw, sh, dw, dh) in &[
            (32usize, 24usize, 16usize, 12usize), // exact 2x2 half-res
            (64, 48, 21, 17),                     // arbitrary downscale, odd dst_w
            (24, 16, 20, 22),                     // upscale with row reuse
        ] {
            let s_stride = sw + 5;
            let d_stride = dw * 3 + 4;
            let mut src = vec![0xEEu8; sh * s_stride];
            for y in 0..sh {
                for x in 0..sw {
                    src[y * s_stride + x] = ((x * 29 + y * 43 + ((x ^ y) * 5)) & 0xFF) as u8;
                }
            }

            for pattern in PATTERNS {
                for mode in modes {
                    let mut dst = vec![0x55i8; dh * d_stride];
                    bayer8_resize_to_rgb_i8_wb_band(
                        &src,
                        s_stride,
                        sw,
                        sh,
                        pattern,
                        gains,
                        &mut dst,
                        d_stride,
                        dw,
                        dh,
                        mode,
                        0..dh,
                    );

                    let cell_w = sw / 2;
                    let cell_h = sh / 2;
                    let (means, scales) = match mode {
                        RgbI8NormMode::Symmetric => ([128i32; 3], [256i32; 3]),
                        RgbI8NormMode::AffineQ8 { mean, scale_q8 } => (
                            [mean[0] as i32, mean[1] as i32, mean[2] as i32],
                            [scale_q8[0] as i32, scale_q8[1] as i32, scale_q8[2] as i32],
                        ),
                    };

                    for dy in 0..dh {
                        let sy_cell = (dy * cell_h) / dh;
                        let sy0 = sy_cell * 2;
                        for dx in 0..dw {
                            let sx_cell = (dx * cell_w) / dw;
                            let sx0 = sx_cell * 2;
                            let t0 = src[sy0 * s_stride + sx0];
                            let t1 = src[sy0 * s_stride + sx0 + 1];
                            let b0 = src[(sy0 + 1) * s_stride + sx0];
                            let b1 = src[(sy0 + 1) * s_stride + sx0 + 1];
                            let (r0, g1, g2, b_0) = match pattern {
                                CfaOrder::Rggb => (t0, t1, b0, b1),
                                CfaOrder::Bggr => (b1, t1, b0, t0),
                                CfaOrder::Grbg => (t1, t0, b1, b0),
                                CfaOrder::Gbrg => (b0, t0, b1, t1),
                            };
                            let g0 = ((g1 as u16 + g2 as u16 + 1) >> 1) as u8;
                            let rgb = [
                                gain_q8_u8(r0, gains[0]) as i32,
                                gain_q8_u8(g0, gains[1]) as i32,
                                gain_q8_u8(b_0, gains[2]) as i32,
                            ];
                            let base = dy * d_stride + dx * 3;
                            for c in 0..3 {
                                let want =
                                    (((rgb[c] - means[c]) * scales[c]) >> 8).clamp(-128, 127) as i8;
                                assert_eq!(
                                    dst[base + c],
                                    want,
                                    "bayer8->i8 mismatch cfa={pattern:?} mode={mode:?} at ({dx},{dy}) c={c}"
                                );
                            }
                        }
                        for p in (dw * 3)..d_stride {
                            assert_eq!(dst[dy * d_stride + p], 0x55i8);
                        }
                    }

                    // Exact N-core split parity.
                    for splits in [2usize, 3, 5] {
                        let mut sp = vec![0x55i8; dh * d_stride];
                        for k in 0..splits {
                            let y0 = (k * dh) / splits;
                            let y1 = ((k + 1) * dh) / splits;
                            bayer8_resize_to_rgb_i8_wb_band(
                                &src,
                                s_stride,
                                sw,
                                sh,
                                pattern,
                                gains,
                                &mut sp[y0 * d_stride..],
                                d_stride,
                                dw,
                                dh,
                                mode,
                                y0..y1,
                            );
                        }
                        assert_eq!(sp, dst, "split={splits} mismatch cfa={pattern:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn bayer8_vignette_gain_band_preserves_center_recovers_corners_keeps_cfa_ratio_and_splits() {
        let (w, h) = (64usize, 48usize);
        let words = w / 4;
        let s_stride = words + 2;
        let d_stride = words + 3;

        // Uniform Bayer pattern where every 2x2 cell has distinct CFA values (R=40, Gr=60, Gb=60, B=80).
        let mut src = vec![0xAAAA_AAAAu32; h * s_stride];
        for cy in 0..(h / 2) {
            for wx in 0..words {
                src[(cy * 2) * s_stride + wx] = u32::from_le_bytes([40, 60, 40, 60]);
                src[(cy * 2 + 1) * s_stride + wx] = u32::from_le_bytes([60, 80, 60, 80]);
            }
        }

        // 1. Identity model must be bit-for-bit no-op.
        let mut id_out = vec![0x5555_5555u32; h * d_stride];
        bayer8_vignette_gain_band(
            &src,
            s_stride,
            &mut id_out,
            d_stride,
            w,
            h,
            VignetteModelQ8::identity(w, h),
            0..(h / 2),
        );
        for y in 0..h {
            assert_eq!(
                &id_out[y * d_stride..y * d_stride + words],
                &src[y * s_stride..y * s_stride + words]
            );
            for p in words..d_stride {
                assert_eq!(id_out[y * d_stride + p], 0x5555_5555);
            }
        }

        // 2. Strong radial lens-shading boost (+1.0x k2, +0.5x k4, max 2.5x).
        let model = VignetteModelQ8 {
            cx: (w / 2) as i16,
            cy: (h / 2) as i16,
            k2_q8: 256,
            k4_q8: 128,
            max_gain_q8: 640,
        };
        let mut out = vec![0x5555_5555u32; h * d_stride];
        bayer8_vignette_gain_band(&src, s_stride, &mut out, d_stride, w, h, model, 0..(h / 2));

        // Center cell (cx=32, cy=24) must have ~1.0x gain (values unchanged: 40, 60, 60, 80).
        let c_top = out[24 * d_stride + 8].to_le_bytes();
        let c_bot = out[25 * d_stride + 8].to_le_bytes();
        assert!((c_top[0] as i32 - 40).abs() <= 1);
        assert!((c_top[1] as i32 - 60).abs() <= 1);
        assert!((c_bot[0] as i32 - 60).abs() <= 1);
        assert!((c_bot[1] as i32 - 80).abs() <= 1);

        // Corner cell (0, 0) must be strongly boosted (~2.3x..2.5x) while keeping B/R == 2.0 and Gr == Gb!
        let k_top = out[0].to_le_bytes();
        let k_bot = out[d_stride].to_le_bytes();
        assert!(k_top[0] >= 90 && k_top[0] <= 104, "corner R={}", k_top[0]);
        assert_eq!(k_top[1], k_bot[0], "Gr != Gb in corner cell!");
        assert!(
            (k_bot[1] as i32 - 2 * k_top[0] as i32).abs() <= 1,
            "B/R ratio drifted!"
        );

        // Radial monotonicity along center row from center (x=32) to left edge (x=0).
        let mut prev = 0u8;
        for cell_x in (0..(w / 4)).rev() {
            let v = out[24 * d_stride + (cell_x / 2)].to_le_bytes()[(cell_x & 1) * 2];
            assert!(v >= prev, "radial gain not monotone at cell_x={cell_x}");
            prev = v;
        }

        // Exact N-core cell_y_range split parity.
        for splits in [2usize, 3, 5] {
            let mut sp = vec![0x5555_5555u32; h * d_stride];
            let cell_h = h / 2;
            for k in 0..splits {
                let c0 = (k * cell_h) / splits;
                let c1 = ((k + 1) * cell_h) / splits;
                bayer8_vignette_gain_band(
                    &src,
                    s_stride,
                    &mut sp[(c0 * 2) * d_stride..],
                    d_stride,
                    w,
                    h,
                    model,
                    c0..c1,
                );
            }
            assert_eq!(sp, out, "split={splits} mismatch");
        }
    }
}
