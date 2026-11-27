//! Fast `#![no_std]`, zero-allocation, zero-`unsafe` 32-bit SWAR Bayer unpack and fused 2×2
//! half-resolution luma / RGB565 kernels.
//!
//! Designed for ISP-less microcontrollers (such as ESP32-P4 MIPI-CSI RAW10/RAW8 cameras or
//! 32-bit RV32 / Xtensa boards) feeding Eidos `R8` detectors and `RGB565` (`FourCc::RGBP` LE /
//! `FourCc::RGBR` BE) LCD previews directly from raw Bayer rows with zero intermediate framebuffers.

use styx_format::CfaOrder;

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
}
