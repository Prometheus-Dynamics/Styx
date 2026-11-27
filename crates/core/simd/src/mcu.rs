//! Fast `#![no_std]`, zero-allocation, zero-`unsafe` 32-bit SWAR row and band kernels for MCU
//! camera and LCD preview formats:
//!
//! - Packed 4:2:2 `YUYV` / `UYVY` → `R8` luma (4 px/step SWAR)
//! - Packed 4:2:2 `YUYV` / `UYVY` → `RGB565` LE (`FourCc::RGBP`) / BE (`FourCc::RGBR`), fixed-point
//!   integer BT.601 matching [`crate::scalar::YuvMatrix::BT601_FULL`] with zero floating point
//! - `R8` grayscale → `RGB565` LE/BE grayscale (4 px/step SWAR) and 256-entry LUT colorize
//!   (2 px/step `u32` writes, e.g. Sobel/depth heatmaps)
//! - `RGB565` LE ↔ BE 32-bit SWAR byte-swap (out-of-place and in-place)
//!
//! All row-band helpers take `y_range: Range<usize>` with an exclusive mutable `dst_band` slice
//! covering only rows `y_range`, so any N-core band executor can parallelize across cores with
//! `split_at_mut` and zero `unsafe`.

use core::ops::Range;

pub use crate::font8x8::{FONT_8X8_ASCII, glyph_8x8};

/// Packs one 8-bit `(r, g, b)` pixel into 16-bit RGB565 (`[15:0] R:G:B 5:6:5`).
#[inline(always)]
const fn pack_rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | ((b as u16) >> 3)
}

/// Byte-swaps both 16-bit halves of a 32-bit word (`[a0, a1, b0, b1]` ↔ `[a1, a0, b1, b0]`).
#[inline(always)]
const fn swap_u16_pair(w: u32) -> u32 {
    ((w & 0x00FF_00FF) << 8) | ((w >> 8) & 0x00FF_00FF)
}

/// Packs two 8-bit grayscale samples stored in the low 16 bits of `w` (`[g0, g1]`) into two
/// RGB565 pixels in one `u32` (LE halves when `BIG_ENDIAN` is `false`, byte-swapped BE halves
/// when `BIG_ENDIAN` is `true`).
#[inline(always)]
const fn gray8_pair_rgb565_u32<const BIG_ENDIAN: bool>(w: u16) -> u32 {
    let g = (w as u32 & 0x00FF) | ((w as u32 & 0xFF00) << 8);
    let pair_le = ((g & 0x00F8_00F8) << 8) | ((g & 0x00FC_00FC) << 3) | ((g >> 3) & 0x001F_001F);
    if BIG_ENDIAN {
        swap_u16_pair(pair_le)
    } else {
        pair_le
    }
}

/// Fixed-point full-range BT.601 (`YuvMatrix::BT601_FULL`) chroma deltas for one `(u, v)` pair:
/// `r = clamp(y + dr, 0, 255)`, `g = clamp(y + dg, 0, 255)`, `b = clamp(y + db, 0, 255)`.
///
/// Exact identity: because `256 * y` has zero low 8 bits, `((256 * y + 128 + k) >> 8)` equals
/// `y + ((128 + k) >> 8)` for all `y` and `k`.
#[inline(always)]
const fn bt601_chroma_deltas(u: u8, v: u8) -> (i32, i32, i32) {
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    let dr = (359 * e + 128) >> 8;
    let dg = (128 - 88 * d - 183 * e) >> 8;
    let db = (454 * d + 128) >> 8;
    (dr, dg, db)
}

#[inline(always)]
fn bt601_rgb565_one(y: u8, dr: i32, dg: i32, db: i32) -> u16 {
    let yi = y as i32;
    let r = (yi + dr).clamp(0, 255) as u8;
    let g = (yi + dg).clamp(0, 255) as u8;
    let b = (yi + db).clamp(0, 255) as u8;
    pack_rgb565(r, g, b)
}

fn yuv422_to_luma_row_impl<const UYVY: bool>(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width * 2];
    let dst = &mut dst[..width];

    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();
    let (src_octs, src_tail) = src.as_chunks::<8>();

    for (d, s) in dst_quads.iter_mut().zip(src_octs) {
        let (s_lo, s_hi) = s.as_chunks::<4>().0.split_at(1);
        let w0 = u32::from_le_bytes(s_lo[0]);
        let w1 = u32::from_le_bytes(s_hi[0]);
        let (y01, y23) = if UYVY {
            ((w0 >> 8) & 0x00FF_00FF, (w1 >> 8) & 0x00FF_00FF)
        } else {
            (w0 & 0x00FF_00FF, w1 & 0x00FF_00FF)
        };
        let p01 = (y01 | (y01 >> 8)) & 0xFFFF;
        let p23 = y23 | (y23 >> 8);
        *d = (p01 | (p23 << 16)).to_le_bytes();
    }

    let y_off = usize::from(UYVY);
    for (d, s) in dst_tail.iter_mut().zip(src_tail.as_chunks::<2>().0) {
        *d = s[y_off];
    }
}

/// Packed `YUYV` (`Y0 U Y1 V`) → `R8` luma extraction, 4 pixels per 32-bit SWAR step, zero
/// `unsafe`. `src` must hold at least `width * 2` bytes; `dst` at least `width` bytes.
pub fn yuyv_to_luma_row(src: &[u8], dst: &mut [u8], width: usize) {
    yuv422_to_luma_row_impl::<false>(src, dst, width);
}

/// Packed `UYVY` (`U Y0 V Y1`) → `R8` luma extraction, 4 pixels per 32-bit SWAR step, zero
/// `unsafe`. `src` must hold at least `width * 2` bytes; `dst` at least `width` bytes.
pub fn uyvy_to_luma_row(src: &[u8], dst: &mut [u8], width: usize) {
    yuv422_to_luma_row_impl::<true>(src, dst, width);
}

fn yuv422_to_rgb565_row_impl<const UYVY: bool, const BIG_ENDIAN: bool>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    let pairs = width / 2;
    let src_needed = width.div_ceil(2) * 4;
    let src = &src[..src_needed];
    let dst = &mut dst[..width * 2];

    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();
    let (src_macros, _) = src[..pairs * 4].as_chunks::<4>();

    for (d, m) in dst_pairs.iter_mut().zip(src_macros) {
        let (y0, u, y1, v) = if UYVY {
            (m[1], m[0], m[3], m[2])
        } else {
            (m[0], m[1], m[2], m[3])
        };
        let (dr, dg, db) = bt601_chroma_deltas(u, v);
        let p0 = bt601_rgb565_one(y0, dr, dg, db);
        let p1 = bt601_rgb565_one(y1, dr, dg, db);
        let pair_le = (p0 as u32) | ((p1 as u32) << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let m = &src[pairs * 4..pairs * 4 + 4];
        let (y0, u, v) = if UYVY {
            (m[1], m[0], m[2])
        } else {
            (m[0], m[1], m[3])
        };
        let (dr, dg, db) = bt601_chroma_deltas(u, v);
        let p0 = bt601_rgb565_one(y0, dr, dg, db);
        let bytes = if BIG_ENDIAN {
            p0.to_be_bytes()
        } else {
            p0.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Packed `YUYV` → little-endian `RGB565` (`FourCc::RGBP`), fixed-point integer BT.601 (zero
/// floats, 2 pixels per `u32` store, zero `unsafe`).
///
/// `src` must hold at least `width.div_ceil(2) * 4` bytes; `dst` at least `width * 2` bytes.
pub fn yuyv_to_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize) {
    yuv422_to_rgb565_row_impl::<false, false>(src, dst, width);
}

/// Packed `YUYV` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order), fixed-point integer
/// BT.601 (zero floats, 2 pixels per `u32` store, zero `unsafe`).
pub fn yuyv_to_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize) {
    yuv422_to_rgb565_row_impl::<false, true>(src, dst, width);
}

/// Packed `UYVY` → little-endian `RGB565` (`FourCc::RGBP`), fixed-point integer BT.601 (zero
/// floats, 2 pixels per `u32` store, zero `unsafe`).
pub fn uyvy_to_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize) {
    yuv422_to_rgb565_row_impl::<true, false>(src, dst, width);
}

/// Packed `UYVY` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order), fixed-point integer
/// BT.601 (zero floats, 2 pixels per `u32` store, zero `unsafe`).
pub fn uyvy_to_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize) {
    yuv422_to_rgb565_row_impl::<true, true>(src, dst, width);
}

fn gray8_to_rgb565_row_impl<const BIG_ENDIAN: bool>(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width];
    let dst = &mut dst[..width * 2];

    let (src_pairs, src_tail) = src.as_chunks::<2>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_pairs.iter_mut().zip(src_pairs) {
        *d = gray8_pair_rgb565_u32::<BIG_ENDIAN>(u16::from_le_bytes(*s)).to_le_bytes();
    }

    if let Some(&g) = src_tail.first() {
        let px = pack_rgb565(g, g, g);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// `R8` grayscale → little-endian `RGB565` (`FourCc::RGBP`), 4 pixels per SWAR step, zero `unsafe`.
pub fn gray8_to_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize) {
    gray8_to_rgb565_row_impl::<false>(src, dst, width);
}

/// `R8` grayscale → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order), 4 pixels per SWAR
/// step, zero `unsafe`.
pub fn gray8_to_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize) {
    gray8_to_rgb565_row_impl::<true>(src, dst, width);
}

fn gray8_lut_rgb565_row_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    lut: &[u16; 256],
) {
    let src = &src[..width];
    let dst = &mut dst[..width * 2];

    // Bulk 4 pixels per step: one 32-bit R8 load -> two 32-bit RGB565 stores.
    let (src_quads, src_rem) = src.as_chunks::<4>();
    let (dst_octs, dst_rem) = dst.as_chunks_mut::<8>();

    for (d8, s4) in dst_octs.iter_mut().zip(src_quads) {
        let p0 = lut[s4[0] as usize] as u32;
        let p1 = lut[s4[1] as usize] as u32;
        let p2 = lut[s4[2] as usize] as u32;
        let p3 = lut[s4[3] as usize] as u32;
        let pair01 = p0 | (p1 << 16);
        let pair23 = p2 | (p3 << 16);
        let (w0, w1) = if BIG_ENDIAN {
            (swap_u16_pair(pair01), swap_u16_pair(pair23))
        } else {
            (pair01, pair23)
        };
        let q = d8.as_chunks_mut::<4>().0;
        q[0] = w0.to_le_bytes();
        q[1] = w1.to_le_bytes();
    }

    let (dst_px, _) = dst_rem.as_chunks_mut::<2>();
    for (d, &g) in dst_px.iter_mut().zip(src_rem) {
        let px = lut[g as usize];
        *d = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
    }
}

/// `R8` → little-endian `RGB565` (`FourCc::RGBP`) via a 256-entry RGB565 LUT (4 pixels per
/// unrolled SWAR step, zero `unsafe`). Useful for thermal/motion/gradient false-color maps.
pub fn gray8_lut_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize, lut: &[u16; 256]) {
    gray8_lut_rgb565_row_impl::<false>(src, dst, width, lut);
}

/// `R8` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) via a 256-entry standard
/// host-order RGB565 LUT (4 pixels per unrolled SWAR step, zero `unsafe`).
pub fn gray8_lut_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize, lut: &[u16; 256]) {
    gray8_lut_rgb565_row_impl::<true>(src, dst, width, lut);
}

/// Builds a 256-entry host-order `RGB565` false-color colormap LUT from piecewise-linear RGB
/// control stops `(position_u8, [r, g, b])` (sorted ascending in `position_u8`), pure integer
/// `const fn`, zero floats, zero 64-bit division.
pub const fn build_rgb565_colormap_lut<const STOPS: usize>(
    stops: &[(u8, [u8; 3]); STOPS],
) -> [u16; 256] {
    let mut lut = [0u16; 256];
    if STOPS == 0 {
        return lut;
    }
    let mut i = 0usize;
    while i < 256 {
        let pos = i as u8;
        let rgb = if pos <= stops[0].0 || STOPS == 1 {
            stops[0].1
        } else if pos >= stops[STOPS - 1].0 {
            stops[STOPS - 1].1
        } else {
            let mut seg = 0usize;
            while seg + 1 < STOPS && pos > stops[seg + 1].0 {
                seg += 1;
            }
            let (p0, c0) = stops[seg];
            let (p1, c1) = stops[seg + 1];
            let span = (p1 - p0) as u32;
            let t = (pos - p0) as u32;
            if span == 0 {
                c1
            } else {
                const fn lerp_u8(a: u8, b: u8, t: u32, span: u32) -> u8 {
                    let a32 = a as u32;
                    let b32 = b as u32;
                    let half = span >> 1;
                    if b32 >= a32 {
                        (a32 + ((b32 - a32) * t + half) / span) as u8
                    } else {
                        (a32 - ((a32 - b32) * t + half) / span) as u8
                    }
                }
                [
                    lerp_u8(c0[0], c1[0], t, span),
                    lerp_u8(c0[1], c1[1], t, span),
                    lerp_u8(c0[2], c1[2], t, span),
                ]
            }
        };
        lut[i] = pack_rgb565(rgb[0], rgb[1], rgb[2]);
        i += 1;
    }
    lut
}

/// Precomputed 256-entry thermal / ironbow `RGB565` false-color colormap LUT (Black → Indigo →
/// Crimson → Orange → Yellow → White), ready for [`r8_to_rgb565_le_colormap_band`] and
/// [`r8_to_rgb565_be_colormap_band`].
pub const COLORMAP_HEATMAP_RGB565: [u16; 256] = build_rgb565_colormap_lut(&[
    (0, [0, 0, 0]),
    (52, [40, 0, 96]),
    (112, [196, 24, 32]),
    (176, [255, 140, 0]),
    (224, [255, 236, 64]),
    (255, [255, 255, 255]),
]);

/// Precomputed 256-entry perceptually uniform Viridis-like `RGB565` colormap LUT (Deep Purple →
/// Indigo → Teal → Green → Yellow).
pub const COLORMAP_VIRIDIS_RGB565: [u16; 256] = build_rgb565_colormap_lut(&[
    (0, [68, 1, 84]),
    (64, [59, 82, 139]),
    (128, [33, 145, 140]),
    (192, [94, 201, 98]),
    (255, [253, 231, 37]),
]);

/// Precomputed 256-entry high-contrast Turbo-like `RGB565` colormap LUT (Navy → Blue → Cyan →
/// Lime → Orange → Red), ideal for depth/motion/gradient visualization.
pub const COLORMAP_TURBO_RGB565: [u16; 256] = build_rgb565_colormap_lut(&[
    (0, [48, 18, 59]),
    (52, [62, 155, 254]),
    (104, [24, 221, 194]),
    (156, [164, 252, 60]),
    (208, [251, 126, 33]),
    (255, [122, 4, 3]),
]);

/// `R8` → little-endian `RGB565` (`FourCc::RGBP`) false-color colormap row (4 pixels per unrolled
/// SWAR step, zero `unsafe`).
#[inline(always)]
pub fn r8_to_rgb565_le_colormap_row(src: &[u8], dst: &mut [u8], width: usize, lut: &[u16; 256]) {
    gray8_lut_rgb565_le_row(src, dst, width, lut);
}

/// `R8` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) false-color colormap row.
#[inline(always)]
pub fn r8_to_rgb565_be_colormap_row(src: &[u8], dst: &mut [u8], width: usize, lut: &[u16; 256]) {
    gray8_lut_rgb565_be_row(src, dst, width, lut);
}

/// Row-band helper: `R8` → little-endian `RGB565` false-color colormap over rows `y_range`, exact
/// N-core split parity. `dst_band` covers only rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn r8_to_rgb565_le_colormap_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    lut: &[u16; 256],
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        r8_to_rgb565_le_colormap_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            lut,
        );
    }
}

/// Row-band helper: `R8` → big-endian `RGB565` (`FourCc::RGBR`) false-color colormap over rows
/// `y_range`, exact N-core split parity.
#[allow(clippy::too_many_arguments)]
pub fn r8_to_rgb565_be_colormap_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    lut: &[u16; 256],
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        r8_to_rgb565_be_colormap_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            lut,
        );
    }
}

/// Byte-swaps every entry of a 256-entry RGB565 LUT at compile time (so callers that pre-swap a
/// `static` LUT can use [`gray8_lut_rgb565_le_row`] directly for big-endian SPI output).
pub const fn swap_rgb565_lut(lut: &[u16; 256]) -> [u16; 256] {
    let mut out = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        out[i] = lut[i].swap_bytes();
        i += 1;
    }
    out
}

/// Fast 32-bit SWAR `RGB565` endian swap (`RGBP` ↔ `RGBR`), 4 pixels (8 bytes) per step, zero
/// `unsafe`. `width` is in pixels (`src` and `dst` must hold at least `width * 2` bytes).
pub fn rgb565_swap_endian_row(src: &[u8], dst: &mut [u8], width: usize) {
    let bytes = width * 2;
    let src = &src[..bytes];
    let dst = &mut dst[..bytes];

    let (src_octs, src_tail) = src.as_chunks::<8>();
    let (dst_octs, dst_tail) = dst.as_chunks_mut::<8>();

    for (d, s) in dst_octs.iter_mut().zip(src_octs) {
        let (s_lo, s_hi) = s.as_chunks::<4>().0.split_at(1);
        let w0 = swap_u16_pair(u32::from_le_bytes(s_lo[0])).to_le_bytes();
        let w1 = swap_u16_pair(u32::from_le_bytes(s_hi[0])).to_le_bytes();
        d[0..4].copy_from_slice(&w0);
        d[4..8].copy_from_slice(&w1);
    }

    for (d, s) in dst_tail
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(src_tail.as_chunks::<2>().0)
    {
        d[0] = s[1];
        d[1] = s[0];
    }
}

/// In-place 32-bit SWAR `RGB565` endian swap (`RGBP` ↔ `RGBR`), 4 pixels (8 bytes) per step, zero
/// `unsafe`. `width` is in pixels (`buf` must hold at least `width * 2` bytes).
pub fn rgb565_swap_endian_in_place(buf: &mut [u8], width: usize) {
    let buf = &mut buf[..width * 2];
    let (octs, tail) = buf.as_chunks_mut::<8>();

    for chunk in octs {
        let (lo, hi) = chunk.as_chunks_mut::<4>().0.split_at_mut(1);
        lo[0] = swap_u16_pair(u32::from_le_bytes(lo[0])).to_le_bytes();
        hi[0] = swap_u16_pair(u32::from_le_bytes(hi[0])).to_le_bytes();
    }

    for px in tail.as_chunks_mut::<2>().0 {
        px.swap(0, 1);
    }
}

/// Row-band helper: `YUYV` → `R8` luma over rows `y_range` (`dst_band` covers only `y_range`).
pub fn yuyv_to_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        yuyv_to_luma_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `UYVY` → `R8` luma over rows `y_range` (`dst_band` covers only `y_range`).
pub fn uyvy_to_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        uyvy_to_luma_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `YUYV` → `RGB565` LE over rows `y_range` (`dst_band` covers only `y_range`).
pub fn yuyv_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        yuyv_to_rgb565_le_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `YUYV` → `RGB565` BE over rows `y_range` (`dst_band` covers only `y_range`).
pub fn yuyv_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        yuyv_to_rgb565_be_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `UYVY` → `RGB565` LE over rows `y_range` (`dst_band` covers only `y_range`).
pub fn uyvy_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        uyvy_to_rgb565_le_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `UYVY` → `RGB565` BE over rows `y_range` (`dst_band` covers only `y_range`).
pub fn uyvy_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        uyvy_to_rgb565_be_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `R8` → `RGB565` LE over rows `y_range` (`dst_band` covers only `y_range`).
pub fn gray8_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        gray8_to_rgb565_le_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `R8` → `RGB565` BE over rows `y_range` (`dst_band` covers only `y_range`).
pub fn gray8_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        gray8_to_rgb565_be_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `R8` → `RGB565` LE LUT colorize over rows `y_range`.
pub fn gray8_lut_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    lut: &[u16; 256],
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        gray8_lut_rgb565_le_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            lut,
        );
    }
}

/// Row-band helper: `R8` → `RGB565` BE LUT colorize over rows `y_range`.
pub fn gray8_lut_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    lut: &[u16; 256],
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        gray8_lut_rgb565_be_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            lut,
        );
    }
}

/// Row-band helper: `RGB565` LE ↔ BE endian swap over rows `y_range`.
pub fn rgb565_swap_endian_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb565_swap_endian_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: in-place 32-bit SWAR `RGB565` LE ↔ BE byte-swap over rows `y_range`
/// (`buf_band` covers only rows `y_range`, row `y` at `(y - y_range.start) * stride`), with exact
/// N-core split parity. Zero allocation, zero `unsafe`.
pub fn rgb565_swap_endian_in_place_band(
    buf_band: &mut [u8],
    stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        rgb565_swap_endian_in_place(&mut buf_band[(y - start) * stride..], width);
    }
}

/// 2× horizontal integer nearest upscale of an `R8` row (`src_width` → `src_width * 2` bytes),
/// 2 input bytes → 4 output bytes per 32-bit SWAR step, zero `unsafe`.
pub fn upscale2x_r8_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    let src = &src[..src_width];
    let dst = &mut dst[..src_width * 2];

    let (src_pairs, src_tail) = src.as_chunks::<2>();
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_quads.iter_mut().zip(src_pairs) {
        let w = u16::from_le_bytes(*s) as u32;
        let lo = w & 0x00FF;
        let hi = w & 0xFF00;
        let out = lo | (lo << 8) | (hi << 8) | (hi << 16);
        *d = out.to_le_bytes();
    }

    if let Some(&v) = src_tail.first() {
        dst_tail[0] = v;
        dst_tail[1] = v;
    }
}

/// 4× horizontal integer nearest upscale of an `R8` row (`src_width` → `src_width * 4` bytes),
/// 1 input byte → 4 output bytes via `u32` SWAR splat, zero `unsafe`.
pub fn upscale4x_r8_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    let src = &src[..src_width];
    let dst = &mut dst[..src_width * 4];

    for (d, &v) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
        *d = (u32::from(v) * 0x0101_0101).to_le_bytes();
    }
}

fn upscale2x_r8_to_rgb565_row_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    dst: &mut [u8],
    src_width: usize,
) {
    let src = &src[..src_width];
    let dst = &mut dst[..src_width * 4];

    for (d, &g) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
        let px = pack_rgb565(g, g, g);
        let word = if BIG_ENDIAN {
            px.swap_bytes() as u32
        } else {
            px as u32
        };
        *d = (word | (word << 16)).to_le_bytes();
    }
}

/// 2× horizontal integer nearest upscale `R8` → little-endian `RGB565` (`FourCc::RGBP`),
/// `src_width` input bytes → `src_width * 4` output bytes, 1 `u32` store per input pixel.
pub fn upscale2x_r8_to_rgb565_le_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    upscale2x_r8_to_rgb565_row_impl::<false>(src, dst, src_width);
}

/// 2× horizontal integer nearest upscale `R8` → big-endian `RGB565` (`FourCc::RGBR`),
/// `src_width` input bytes → `src_width * 4` output bytes, 1 `u32` store per input pixel.
pub fn upscale2x_r8_to_rgb565_be_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    upscale2x_r8_to_rgb565_row_impl::<true>(src, dst, src_width);
}

fn upscale4x_r8_to_rgb565_row_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    dst: &mut [u8],
    src_width: usize,
) {
    let src = &src[..src_width];
    let dst = &mut dst[..src_width * 8];

    for (d, &g) in dst.as_chunks_mut::<8>().0.iter_mut().zip(src) {
        let px = pack_rgb565(g, g, g);
        let word = if BIG_ENDIAN {
            px.swap_bytes() as u32
        } else {
            px as u32
        };
        let pair = (word | (word << 16)).to_le_bytes();
        d[0..4].copy_from_slice(&pair);
        d[4..8].copy_from_slice(&pair);
    }
}

/// 4× horizontal integer nearest upscale `R8` → little-endian `RGB565` (`FourCc::RGBP`),
/// `src_width` input bytes → `src_width * 8` output bytes, zero `unsafe`.
pub fn upscale4x_r8_to_rgb565_le_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    upscale4x_r8_to_rgb565_row_impl::<false>(src, dst, src_width);
}

/// 4× horizontal integer nearest upscale `R8` → big-endian `RGB565` (`FourCc::RGBR`),
/// `src_width` input bytes → `src_width * 8` output bytes, zero `unsafe`.
pub fn upscale4x_r8_to_rgb565_be_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    upscale4x_r8_to_rgb565_row_impl::<true>(src, dst, src_width);
}

/// 2× horizontal integer nearest upscale `RGB565` → `RGB565` (endian-agnostic: works on both
/// `RGBP` LE and `RGBR` BE). `src_width` is in input pixels (`src_width * 2` → `src_width * 4`
/// bytes), 2 input pixels → 4 output pixels per 32-bit SWAR step, zero `unsafe`.
pub fn upscale2x_rgb565_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    let src = &src[..src_width * 2];
    let dst = &mut dst[..src_width * 4];

    let (src_pairs, src_tail) = src.as_chunks::<4>();
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<8>();

    for (d, s) in dst_quads.iter_mut().zip(src_pairs) {
        let w = u32::from_le_bytes(*s);
        let lo = w & 0x0000_FFFF;
        let hi = w & 0xFFFF_0000;
        let p0 = (lo | (lo << 16)).to_le_bytes();
        let p1 = (hi | (hi >> 16)).to_le_bytes();
        d[0..4].copy_from_slice(&p0);
        d[4..8].copy_from_slice(&p1);
    }

    if !src_tail.is_empty() {
        let p = u16::from_le_bytes([src_tail[0], src_tail[1]]) as u32;
        dst_tail[..4].copy_from_slice(&(p | (p << 16)).to_le_bytes());
    }
}

/// 4× horizontal integer nearest upscale `RGB565` → `RGB565` (endian-agnostic: works on both
/// `RGBP` LE and `RGBR` BE). `src_width` is in input pixels (`src_width * 2` → `src_width * 8`
/// bytes), zero `unsafe`.
pub fn upscale4x_rgb565_row(src: &[u8], dst: &mut [u8], src_width: usize) {
    let src = &src[..src_width * 2];
    let dst = &mut dst[..src_width * 8];

    for (d, s) in dst
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<2>().0)
    {
        let p = u16::from_le_bytes(*s) as u32;
        let pair = (p | (p << 16)).to_le_bytes();
        d[0..4].copy_from_slice(&pair);
        d[4..8].copy_from_slice(&pair);
    }
}

/// Generic vertical-repeating row-band upscale driver: computes each distinct source row once
/// into `dst_band` and reuses it via `copy_within` for adjacent repeated output rows in `y_range`.
#[allow(clippy::too_many_arguments)]
fn upscale_band_driver<const SHIFT: usize>(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    dst_row_bytes: usize,
    y_range: Range<usize>,
    row_fn: impl Fn(&[u8], &mut [u8], usize),
) {
    let start = y_range.start;
    let mut last_sy: Option<usize> = None;
    let mut last_dst_off = 0usize;

    for y in y_range {
        let sy = y >> SHIFT;
        let dst_off = (y - start) * dst_stride;
        if last_sy == Some(sy) {
            dst_band.copy_within(last_dst_off..last_dst_off + dst_row_bytes, dst_off);
        } else {
            row_fn(&src[sy * src_stride..], &mut dst_band[dst_off..], src_width);
            last_sy = Some(sy);
            last_dst_off = dst_off;
        }
    }
}

/// Row-band helper: 2× nearest upscale `R8` → `R8` over **output** rows `y_range` (`dst_band`
/// covers only `y_range`, `dst_stride >= src_width * 2`).
pub fn upscale2x_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<1>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 2,
        y_range,
        upscale2x_r8_row,
    );
}

/// Row-band helper: 4× nearest upscale `R8` → `R8` over **output** rows `y_range` (`dst_band`
/// covers only `y_range`, `dst_stride >= src_width * 4`).
pub fn upscale4x_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<2>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 4,
        y_range,
        upscale4x_r8_row,
    );
}

/// Row-band helper: 2× nearest upscale `R8` → `RGB565` LE over **output** rows `y_range`.
pub fn upscale2x_r8_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<1>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 4,
        y_range,
        upscale2x_r8_to_rgb565_le_row,
    );
}

/// Row-band helper: 2× nearest upscale `R8` → `RGB565` BE over **output** rows `y_range`.
pub fn upscale2x_r8_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<1>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 4,
        y_range,
        upscale2x_r8_to_rgb565_be_row,
    );
}

/// Row-band helper: 4× nearest upscale `R8` → `RGB565` LE over **output** rows `y_range`.
pub fn upscale4x_r8_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<2>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 8,
        y_range,
        upscale4x_r8_to_rgb565_le_row,
    );
}

/// Row-band helper: 4× nearest upscale `R8` → `RGB565` BE over **output** rows `y_range`.
pub fn upscale4x_r8_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<2>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 8,
        y_range,
        upscale4x_r8_to_rgb565_be_row,
    );
}

/// Row-band helper: 2× nearest upscale `RGB565` → `RGB565` (endian-agnostic) over **output** rows
/// `y_range`.
pub fn upscale2x_rgb565_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<1>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 4,
        y_range,
        upscale2x_rgb565_row,
    );
}

/// Row-band helper: 4× nearest upscale `RGB565` → `RGB565` (endian-agnostic) over **output** rows
/// `y_range`.
pub fn upscale4x_rgb565_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    src_width: usize,
    y_range: Range<usize>,
) {
    upscale_band_driver::<2>(
        src,
        src_stride,
        dst_band,
        dst_stride,
        src_width,
        src_width * 8,
        y_range,
        upscale4x_rgb565_row,
    );
}

/// Writes `tile[0..tile_h][0..tile_w]` sequentially into `dst_band` starting at `(dx0, dy0 - start)`
/// using 32-bit paired writes for full pairs.
#[inline(always)]
fn flush_rgb565_tile(
    tile: &[[u16; 8]; 8],
    tile_w: usize,
    tile_h: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dx0: usize,
    local_dy0: usize,
) {
    let pairs = tile_w / 2;
    let has_tail = (tile_w & 1) != 0;
    for r in 0..tile_h {
        let row = &tile[r];
        let dst_row = &mut dst_band[(local_dy0 + r) * dst_stride + dx0 * 2..];
        let (dst_pairs, _) = dst_row[..pairs * 4].as_chunks_mut::<4>();
        for (p, d) in dst_pairs.iter_mut().enumerate() {
            let w = (row[p * 2] as u32) | ((row[p * 2 + 1] as u32) << 16);
            *d = w.to_le_bytes();
        }
        if has_tail {
            let bytes = row[tile_w - 1].to_le_bytes();
            let off = pairs * 4;
            dst_row[off] = bytes[0];
            dst_row[off + 1] = bytes[1];
        }
    }
}

/// Cache-tiled (8×8 stack tile = 128 B, zero heap, zero `unsafe`) 90° clockwise `RGB565` rotation
/// over **output** rows `y_range` (`0..src_w`).
///
/// Maps source `(sx, sy)` of a `src_w × src_h` image (`src_stride >= src_w * 2`) to destination
/// `(dx, dy) = (src_h - 1 - sy, sx)` in an output image of dimensions `src_h × src_w`
/// (`dst_stride >= src_h * 2`). `dst_band` covers only rows `y_range` (`y_range.end <= src_w`),
/// so N cores can rotate horizontal bands of the output in parallel via `split_at_mut`.
/// Works identically for `RGBP` (LE) and `RGBR` (BE).
#[allow(clippy::too_many_arguments)]
pub fn rotate90_cw_rgb565_band(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if src_w == 0 || src_h == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let end = y_range.end;
    let mut tile = [[0u16; 8]; 8];

    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8); // spans sx in dy0 .. dy0 + tile_h
        let mut dx0 = 0;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            // dx = src_h - 1 - sy  =>  sy = src_h - 1 - (dx0 + c)
            // Read each source row `sy` sequentially across `sx = dy0 .. dy0 + tile_h`.
            #[allow(clippy::needless_range_loop)]
            for c in 0..tile_w {
                let sy = src_h - 1 - (dx0 + c);
                let src_row = &src[sy * src_stride + dy0 * 2..];
                for (r, px) in src_row[..tile_h * 2].as_chunks::<2>().0.iter().enumerate() {
                    tile[r][c] = u16::from_le_bytes(*px);
                }
            }
            flush_rgb565_tile(
                &tile,
                tile_w,
                tile_h,
                dst_band,
                dst_stride,
                dx0,
                dy0 - start,
            );
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame cache-tiled 90° clockwise `RGB565` rotation (`src_w × src_h` → `src_h × src_w`),
/// zero heap, zero `unsafe`.
pub fn rotate90_cw_rgb565(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    rotate90_cw_rgb565_band(src, src_w, src_h, src_stride, dst, dst_stride, 0..src_w);
}

/// Cache-tiled (8×8 stack tile = 128 B, zero heap, zero `unsafe`) 270° clockwise (90° CCW)
/// `RGB565` rotation over **output** rows `y_range` (`0..src_w`).
///
/// Maps source `(sx, sy)` of a `src_w × src_h` image (`src_stride >= src_w * 2`) to destination
/// `(dx, dy) = (sy, src_w - 1 - sx)` in an output image of dimensions `src_h × src_w`
/// (`dst_stride >= src_h * 2`). `dst_band` covers only rows `y_range` (`y_range.end <= src_w`).
/// Works identically for `RGBP` (LE) and `RGBR` (BE).
#[allow(clippy::too_many_arguments)]
pub fn rotate270_ccw_rgb565_band(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if src_w == 0 || src_h == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let end = y_range.end;
    let mut tile = [[0u16; 8]; 8];

    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        // dy = src_w - 1 - sx  =>  sx ranges from sx_lo = src_w - (dy0 + tile_h) to sx_lo + tile_h
        let sx_lo = src_w - (dy0 + tile_h);
        let mut dx0 = 0;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            // dx = sy = dx0 + c; read each source row sequentially across sx_lo .. sx_lo + tile_h.
            #[allow(clippy::needless_range_loop)]
            for c in 0..tile_w {
                let sy = dx0 + c;
                let src_row = &src[sy * src_stride + sx_lo * 2..];
                for (k, px) in src_row[..tile_h * 2].as_chunks::<2>().0.iter().enumerate() {
                    let r = tile_h - 1 - k;
                    tile[r][c] = u16::from_le_bytes(*px);
                }
            }
            flush_rgb565_tile(
                &tile,
                tile_w,
                tile_h,
                dst_band,
                dst_stride,
                dx0,
                dy0 - start,
            );
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame cache-tiled 270° clockwise (90° CCW) `RGB565` rotation (`src_w × src_h` →
/// `src_h × src_w`), zero heap, zero `unsafe`.
pub fn rotate270_ccw_rgb565(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    rotate270_ccw_rgb565_band(src, src_w, src_h, src_stride, dst, dst_stride, 0..src_w);
}

fn rgb888_to_rgb565_row_impl<const BIG_ENDIAN: bool>(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width * 3];
    let dst = &mut dst[..width * 2];

    let (src_pairs, src_tail) = src.as_chunks::<6>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_pairs.iter_mut().zip(src_pairs) {
        let r = (s[0] as u32) | ((s[3] as u32) << 16);
        let g = (s[1] as u32) | ((s[4] as u32) << 16);
        let b = (s[2] as u32) | ((s[5] as u32) << 16);
        let pair_le =
            ((r & 0x00F8_00F8) << 8) | ((g & 0x00FC_00FC) << 3) | ((b >> 3) & 0x001F_001F);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let px = pack_rgb565(src_tail[0], src_tail[1], src_tail[2]);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// `RGB888` (`RG24` / `RGB3`) → little-endian `RGB565` (`FourCc::RGBP`), 2 pixels per 32-bit SWAR
/// step, zero `unsafe`.
pub fn rgb888_to_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb888_to_rgb565_row_impl::<false>(src, dst, width);
}

/// `RGB888` (`RG24` / `RGB3`) → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD order), 2 pixels per
/// 32-bit SWAR step, zero `unsafe`.
pub fn rgb888_to_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb888_to_rgb565_row_impl::<true>(src, dst, width);
}

#[inline(always)]
const fn pack_rgba_u32_to_rgb565(w: u32) -> u32 {
    // `[R, G, B, A]` in LE `u32`: R in bits 0..8, G in 8..16, B in 16..24.
    ((w & 0x0000_00F8) << 8) | ((w & 0x0000_FC00) >> 5) | ((w & 0x00F8_0000) >> 19)
}

fn rgba8888_to_rgb565_row_impl<const BIG_ENDIAN: bool>(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width * 4];
    let dst = &mut dst[..width * 2];

    let (src_pairs, src_tail) = src.as_chunks::<8>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_pairs.iter_mut().zip(src_pairs) {
        let (s_lo, s_hi) = s.as_chunks::<4>().0.split_at(1);
        let p0 = pack_rgba_u32_to_rgb565(u32::from_le_bytes(s_lo[0]));
        let p1 = pack_rgba_u32_to_rgb565(u32::from_le_bytes(s_hi[0]));
        let pair_le = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let px = pack_rgb565(src_tail[0], src_tail[1], src_tail[2]);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// `RGBA8888` (`RGBA` / `XB24`) → little-endian `RGB565` (`FourCc::RGBP`), 2 pixels per 32-bit
/// SWAR step, zero `unsafe`.
pub fn rgba8888_to_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgba8888_to_rgb565_row_impl::<false>(src, dst, width);
}

/// `RGBA8888` (`RGBA` / `XB24`) → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD order), 2 pixels
/// per 32-bit SWAR step, zero `unsafe`.
pub fn rgba8888_to_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgba8888_to_rgb565_row_impl::<true>(src, dst, width);
}

/// Row-band helper: `RGB888` → `RGB565` LE over rows `y_range`.
pub fn rgb888_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb888_to_rgb565_le_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `RGB888` → `RGB565` BE over rows `y_range`.
pub fn rgb888_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb888_to_rgb565_be_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `RGBA8888` → `RGB565` LE over rows `y_range`.
pub fn rgba8888_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgba8888_to_rgb565_le_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: `RGBA8888` → `RGB565` BE over rows `y_range`.
pub fn rgba8888_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgba8888_to_rgb565_be_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Encodes an 8-bit `(r, g, b)` color as a 2-byte little-endian `RGB565` pixel (`FourCc::RGBP`).
#[inline(always)]
pub const fn rgb565_le(r: u8, g: u8, b: u8) -> [u8; 2] {
    pack_rgb565(r, g, b).to_le_bytes()
}

/// Encodes an 8-bit `(r, g, b)` color as a 2-byte big-endian `RGB565` pixel (`FourCc::RGBR`,
/// SPI LCD wire order).
#[inline(always)]
pub const fn rgb565_be(r: u8, g: u8, b: u8) -> [u8; 2] {
    pack_rgb565(r, g, b).to_be_bytes()
}

/// Fills a contiguous `RGB565` pixel span (`span.len()` even) using 32-bit aligned SWAR stores
/// (2 pixels per 32-bit store, unrolled 4 pixels per iteration), zero `unsafe`.
///
/// Set `odd_start = true` when the span starts at an odd pixel column (2-byte aligned offset) so
/// one leading pixel is written before entering the 4-byte-aligned bulk loop.
#[inline(always)]
fn fill_span_rgb565(mut span: &mut [u8], color: [u8; 2], odd_start: bool) {
    if span.len() < 2 {
        return;
    }
    if odd_start {
        span[0] = color[0];
        span[1] = color[1];
        span = &mut span[2..];
    }
    let quad = [
        color[0], color[1], color[0], color[1], color[0], color[1], color[0], color[1],
    ];
    let (octs, rest) = span.as_chunks_mut::<8>();
    for d in octs {
        *d = quad;
    }
    let pair = [color[0], color[1], color[0], color[1]];
    let (quads, tail) = rest.as_chunks_mut::<4>();
    for d in quads {
        *d = pair;
    }
    if tail.len() >= 2 {
        tail[0] = color[0];
        tail[1] = color[1];
    }
}

/// Fills an axis-aligned rectangle `(x, y, w, h)` in an `RGB565` framebuffer (`fb_width ×
/// fb_height`, row stride `stride` bytes) with wire-order pixel `color` (see [`rgb565_le`] /
/// [`rgb565_be`]).
///
/// Clips cleanly against `(fb_width, fb_height)` (no-op if empty or off-screen). Uses 32-bit
/// aligned SWAR fills (2 pixels per 32-bit store) with a single contiguous fill when covering the
/// full tight-strided framebuffer width. Zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn fill_rect_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: [u8; 2],
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }

    if x == 0 && x_end == fb_width && stride == fb_width * 2 {
        fill_span_rgb565(&mut dst[y * stride..y_end * stride], color, false);
        return;
    }

    let x_byte = x * 2;
    let x_end_byte = x_end * 2;
    let odd_start = (x & 1) != 0;
    let end_byte = (y_end - 1) * stride + x_end_byte;
    for row in dst[y * stride..end_byte].chunks_mut(stride) {
        fill_span_rgb565(&mut row[x_byte..x_end_byte], color, odd_start);
    }
}

/// Draws a horizontal `RGB565` line starting at `(x, y)` of length `len` pixels, clipped to
/// `(fb_width, fb_height)`, using 32-bit aligned SWAR stores. Zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn draw_hline_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    len: usize,
    color: [u8; 2],
) {
    if y >= fb_height {
        return;
    }
    let x_end = x.saturating_add(len).min(fb_width);
    if x >= x_end {
        return;
    }
    let row_off = y * stride;
    fill_span_rgb565(
        &mut dst[row_off + x * 2..row_off + x_end * 2],
        color,
        (x & 1) != 0,
    );
}

/// Draws a vertical `RGB565` line starting at `(x, y)` of length `len` pixels, clipped to
/// `(fb_width, fb_height)`, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn draw_vline_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    len: usize,
    color: [u8; 2],
) {
    if x >= fb_width {
        return;
    }
    let y_end = y.saturating_add(len).min(fb_height);
    if y >= y_end {
        return;
    }
    let x_byte = x * 2;
    let end_byte = (y_end - 1) * stride + x_byte + 2;
    for row in dst[y * stride..end_byte].chunks_mut(stride) {
        row[x_byte] = color[0];
        row[x_byte + 1] = color[1];
    }
}

/// Draws a rectangle outline `(x, y, w, h)` with stroke width `thickness` pixels inside an
/// `RGB565` framebuffer, clipped cleanly to `(fb_width, fb_height)` with zero corner overdraw.
#[allow(clippy::too_many_arguments)]
pub fn draw_rect_outline_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    thickness: usize,
    color: [u8; 2],
) {
    if thickness == 0 || w == 0 || h == 0 {
        return;
    }
    if thickness.saturating_mul(2) >= w || thickness.saturating_mul(2) >= h {
        fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, w, h, color);
        return;
    }
    // Top & bottom bars span full width.
    fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, w, thickness, color);
    if let Some(bot_y) = y.checked_add(h - thickness) {
        fill_rect_rgb565(
            dst, stride, fb_width, fb_height, x, bot_y, w, thickness, color,
        );
    }
    // Left & right bars cover only interior rows (zero corner overdraw).
    let inner_h = h - 2 * thickness;
    if let Some(inner_y) = y.checked_add(thickness) {
        fill_rect_rgb565(
            dst, stride, fb_width, fb_height, x, inner_y, thickness, inner_h, color,
        );
        if let Some(right_x) = x.checked_add(w - thickness) {
            fill_rect_rgb565(
                dst, stride, fb_width, fb_height, right_x, inner_y, thickness, inner_h, color,
            );
        }
    }
}

/// Copies a `w × h` `RGB565` rectangle from `src` (row stride `src_stride` bytes) into `dst`
/// (`fb_width × fb_height`, row stride `dst_stride` bytes) at `(dst_x, dst_y)`, clipped cleanly to
/// `(fb_width, fb_height)`.
///
/// To blit from a non-zero source origin `(src_x, src_y)`, slice `src` at
/// `&src[src_y * src_stride + src_x * 2..]`. Works identically for `RGBP` (LE) and `RGBR` (BE).
#[allow(clippy::too_many_arguments)]
pub fn blit_rgb565_rect(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    fb_width: usize,
    fb_height: usize,
    dst_x: usize,
    dst_y: usize,
    w: usize,
    h: usize,
) {
    let x_end = dst_x.saturating_add(w).min(fb_width);
    let y_end = dst_y.saturating_add(h).min(fb_height);
    if dst_x >= x_end || dst_y >= y_end {
        return;
    }
    let copy_w = x_end - dst_x;
    let copy_h = y_end - dst_y;
    let copy_bytes = copy_w * 2;

    if dst_x == 0 && copy_w == fb_width && src_stride == dst_stride && dst_stride == copy_bytes {
        let total = copy_h * dst_stride;
        dst[dst_y * dst_stride..dst_y * dst_stride + total].copy_from_slice(&src[..total]);
        return;
    }

    let dx_byte = dst_x * 2;
    for ry in 0..copy_h {
        let s = &src[ry * src_stride..ry * src_stride + copy_bytes];
        let d_off = (dst_y + ry) * dst_stride + dx_byte;
        dst[d_off..d_off + copy_bytes].copy_from_slice(s);
    }
}

/// Writes one opaque glyph row at `scale == 1` (unclipped, `dst_row.len() == glyph_w * 2`) using a
/// 4-entry branchless 2-bit-per-store LUT (`u32` stores).
#[inline(always)]
fn blit_glyph_row_opaque_s1(
    glyph_row: &[u8],
    glyph_w: usize,
    dst_row: &mut [u8],
    fg: [u8; 2],
    bg: [u8; 2],
) {
    let pair_lut: [[u8; 4]; 4] = [
        [bg[0], bg[1], bg[0], bg[1]],
        [bg[0], bg[1], fg[0], fg[1]],
        [fg[0], fg[1], bg[0], bg[1]],
        [fg[0], fg[1], fg[0], fg[1]],
    ];
    let full_bytes = glyph_w / 8;
    let (dst_16, dst_rem) = dst_row.as_chunks_mut::<16>();
    for (d16, &b) in dst_16.iter_mut().zip(&glyph_row[..full_bytes]) {
        let quads = d16.as_chunks_mut::<4>().0;
        quads[0] = pair_lut[((b >> 6) & 3) as usize];
        quads[1] = pair_lut[((b >> 4) & 3) as usize];
        quads[2] = pair_lut[((b >> 2) & 3) as usize];
        quads[3] = pair_lut[(b & 3) as usize];
    }
    let rem = glyph_w & 7;
    if rem > 0 {
        let b = glyph_row[full_bytes];
        let (rem_quads, rem_tail) = dst_rem.as_chunks_mut::<4>();
        for (p, q) in rem_quads.iter_mut().enumerate() {
            *q = pair_lut[((b >> (6 - 2 * p)) & 3) as usize];
        }
        if rem_tail.len() >= 2 {
            let px = if (b & (0x80 >> (rem - 1))) != 0 {
                fg
            } else {
                bg
            };
            rem_tail[0] = px[0];
            rem_tail[1] = px[1];
        }
    }
}

/// Writes one opaque glyph row at `scale == N` (`N` in `{2, 3, 4}`, unclipped,
/// `dst_row.len() == glyph_w * N * 2`) with branchless `[u8; N*2]` stores.
#[inline(always)]
fn blit_glyph_row_opaque_scaled<const CHUNK_BYTES: usize>(
    glyph_row: &[u8],
    glyph_w: usize,
    dst_row: &mut [u8],
    lut: &[[u8; CHUNK_BYTES]; 2],
) {
    let (chunks, _) = dst_row.as_chunks_mut::<CHUNK_BYTES>();
    let (full_8, tail) = chunks.as_chunks_mut::<8>();
    let full_bytes = glyph_w / 8;
    for (d8, &b) in full_8.iter_mut().zip(&glyph_row[..full_bytes]) {
        d8[0] = lut[((b >> 7) & 1) as usize];
        d8[1] = lut[((b >> 6) & 1) as usize];
        d8[2] = lut[((b >> 5) & 1) as usize];
        d8[3] = lut[((b >> 4) & 1) as usize];
        d8[4] = lut[((b >> 3) & 1) as usize];
        d8[5] = lut[((b >> 2) & 1) as usize];
        d8[6] = lut[((b >> 1) & 1) as usize];
        d8[7] = lut[(b & 1) as usize];
    }
    if !tail.is_empty() {
        let b = glyph_row[full_bytes];
        for (i, d) in tail.iter_mut().enumerate() {
            *d = lut[((b >> (7 - i)) & 1) as usize];
        }
    }
}

/// Blits a 1-bpp monochrome bitmap glyph (MSB-first within each byte, row-major with
/// `glyph_stride = glyph_w.div_ceil(8)` bytes per row) into an `RGB565` framebuffer at
/// `(dst_x, dst_y)` with integer scale (`scale = 1, 2, 3, 4` fast paths; supports any
/// `scale >= 1`, no-op when `scale == 0`).
///
/// - Set bits (`1`) draw `fg`; clear bits (`0`) draw `bg` when `bg` is `Some(bg)` (opaque, fastest
///   for updating live HUD readouts without pre-clearing) or remain untouched when `bg` is `None`
///   (transparent overlay).
/// - Clips the glyph bounding box up front against `(fb_width, fb_height)` so the hot interior
///   loop has zero per-pixel bounds checks. Opaque `scale > 1` decodes each glyph row once and
///   replicates vertical scanlines via `copy_from_slice`. Zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn blit_1bpp_glyph_rgb565(
    glyph: &[u8],
    glyph_w: usize,
    glyph_h: usize,
    dst: &mut [u8],
    dst_stride: usize,
    fb_width: usize,
    fb_height: usize,
    dst_x: usize,
    dst_y: usize,
    scale: usize,
    fg: [u8; 2],
    bg: Option<[u8; 2]>,
) {
    if glyph_w == 0 || glyph_h == 0 || scale == 0 || dst_x >= fb_width || dst_y >= fb_height {
        return;
    }

    let glyph_stride = glyph_w.div_ceil(8);
    let scaled_w = glyph_w.saturating_mul(scale);
    let scaled_h = glyph_h.saturating_mul(scale);
    let vis_w = scaled_w.min(fb_width - dst_x);
    let vis_h = scaled_h.min(fb_height - dst_y);
    let vis_glyph_rows = vis_h.div_ceil(scale);
    let x_byte = dst_x * 2;
    let vis_bytes = vis_w * 2;

    if let Some(bg) = bg {
        // Fast unclipped horizontal path (branchless LUT + scanline copy).
        if vis_w == scaled_w {
            let lut2: [[u8; 4]; 2] = [[bg[0], bg[1], bg[0], bg[1]], [fg[0], fg[1], fg[0], fg[1]]];
            let lut3: [[u8; 6]; 2] = [
                [bg[0], bg[1], bg[0], bg[1], bg[0], bg[1]],
                [fg[0], fg[1], fg[0], fg[1], fg[0], fg[1]],
            ];
            let lut4: [[u8; 8]; 2] = [
                [bg[0], bg[1], bg[0], bg[1], bg[0], bg[1], bg[0], bg[1]],
                [fg[0], fg[1], fg[0], fg[1], fg[0], fg[1], fg[0], fg[1]],
            ];

            for gy in 0..vis_glyph_rows {
                let y0 = dst_y + gy * scale;
                let rep_rows = scale.min(dst_y + vis_h - y0);
                let g_row = &glyph[gy * glyph_stride..gy * glyph_stride + glyph_stride];

                let (row0, tail) = if rep_rows > 1 {
                    let (head, tail) = dst.split_at_mut((y0 + 1) * dst_stride);
                    (
                        &mut head[y0 * dst_stride + x_byte..y0 * dst_stride + x_byte + vis_bytes],
                        tail,
                    )
                } else {
                    (
                        &mut dst[y0 * dst_stride + x_byte..y0 * dst_stride + x_byte + vis_bytes],
                        &mut [][..],
                    )
                };
                match scale {
                    1 => blit_glyph_row_opaque_s1(g_row, glyph_w, row0, fg, bg),
                    2 => blit_glyph_row_opaque_scaled::<4>(g_row, glyph_w, row0, &lut2),
                    3 => blit_glyph_row_opaque_scaled::<6>(g_row, glyph_w, row0, &lut3),
                    4 => blit_glyph_row_opaque_scaled::<8>(g_row, glyph_w, row0, &lut4),
                    _ => {
                        for gx in 0..glyph_w {
                            let set = (g_row[gx >> 3] & (0x80 >> (gx & 7))) != 0;
                            let px = if set { fg } else { bg };
                            let off = gx * scale * 2;
                            fill_span_rgb565(
                                &mut row0[off..off + scale * 2],
                                px,
                                ((dst_x + gx * scale) & 1) != 0,
                            );
                        }
                    }
                }
                for r in 1..rep_rows {
                    let dst_off = (r - 1) * dst_stride + x_byte;
                    tail[dst_off..dst_off + vis_bytes].copy_from_slice(row0);
                }
            }
            return;
        }

        // Right-edge clipped opaque path: decode clipped `vis_w` pixels once per glyph row, then
        // copy scanlines.
        for gy in 0..vis_glyph_rows {
            let y0 = dst_y + gy * scale;
            let rep_rows = scale.min(dst_y + vis_h - y0);
            let g_row = &glyph[gy * glyph_stride..gy * glyph_stride + glyph_stride];

            let (row0, tail) = if rep_rows > 1 {
                let (head, tail) = dst.split_at_mut((y0 + 1) * dst_stride);
                (
                    &mut head[y0 * dst_stride + x_byte..y0 * dst_stride + x_byte + vis_bytes],
                    tail,
                )
            } else {
                (
                    &mut dst[y0 * dst_stride + x_byte..y0 * dst_stride + x_byte + vis_bytes],
                    &mut [][..],
                )
            };
            let mut sx = 0usize;
            for gx in 0..glyph_w {
                if sx >= vis_w {
                    break;
                }
                let set = (g_row[gx >> 3] & (0x80 >> (gx & 7))) != 0;
                let px = if set { fg } else { bg };
                let run = scale.min(vis_w - sx);
                for k in 0..run {
                    let o = (sx + k) * 2;
                    row0[o] = px[0];
                    row0[o + 1] = px[1];
                }
                sx += run;
            }
            for r in 1..rep_rows {
                let dst_off = (r - 1) * dst_stride + x_byte;
                tail[dst_off..dst_off + vis_bytes].copy_from_slice(row0);
            }
        }
    } else {
        // Transparent overlay (`bg == None`): skip zero bytes in one check and write contiguous
        // `scale`-pixel runs for set bits.
        let fg2 = [fg[0], fg[1], fg[0], fg[1]];
        let fg3 = [fg[0], fg[1], fg[0], fg[1], fg[0], fg[1]];
        let fg4 = [fg[0], fg[1], fg[0], fg[1], fg[0], fg[1], fg[0], fg[1]];

        for gy in 0..vis_glyph_rows {
            let y0 = dst_y + gy * scale;
            let rep_rows = scale.min(dst_y + vis_h - y0);
            let g_row = &glyph[gy * glyph_stride..gy * glyph_stride + glyph_stride];

            for (bx, &byte) in g_row.iter().enumerate() {
                if byte == 0 {
                    continue;
                }
                let gx_base = bx * 8;
                let bits_in_byte = (glyph_w - gx_base).min(8);
                for bit in 0..bits_in_byte {
                    if (byte & (0x80 >> bit)) == 0 {
                        continue;
                    }
                    let sx = (gx_base + bit) * scale;
                    if sx >= vis_w {
                        break;
                    }
                    let run = scale.min(vis_w - sx);
                    let off_x = x_byte + sx * 2;
                    for r in 0..rep_rows {
                        let o = (y0 + r) * dst_stride + off_x;
                        match run {
                            1 => {
                                dst[o] = fg[0];
                                dst[o + 1] = fg[1];
                            }
                            2 => dst[o..o + 4].copy_from_slice(&fg2),
                            3 => dst[o..o + 6].copy_from_slice(&fg3),
                            4 => dst[o..o + 8].copy_from_slice(&fg4),
                            _ => fill_span_rgb565(
                                &mut dst[o..o + run * 2],
                                fg,
                                ((dst_x + sx) & 1) != 0,
                            ),
                        }
                    }
                }
            }
        }
    }
}

/// Measures the `(width_px, height_px)` bounding box of `text` rendered with [`FONT_8X8_ASCII`] at
/// integer scale `scale` (supporting multi-line `\n` strings; `\r` is ignored).
///
/// Returns `(0, 0)` when `text` is empty or `scale == 0`. Pure `const fn`, zero allocation.
pub const fn measure_text_px(text: &str, scale: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    if bytes.is_empty() || scale == 0 {
        return (0, 0);
    }
    let mut max_cols = 0usize;
    let mut cur_cols = 0usize;
    let mut lines = 1usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            if cur_cols > max_cols {
                max_cols = cur_cols;
            }
            cur_cols = 0;
            lines += 1;
        } else if b != b'\r' && (b & 0xC0) != 0x80 {
            cur_cols += 1;
        }
        i += 1;
    }
    if cur_cols > max_cols {
        max_cols = cur_cols;
    }
    let cell = 8usize.saturating_mul(scale);
    (max_cols.saturating_mul(cell), lines.saturating_mul(cell))
}

/// Draws ASCII/UTF-8 text into an `RGB565` framebuffer (`fb_width × fb_height`, stride `stride`
/// bytes) at `(x, y)` using the built-in 768-byte [`FONT_8X8_ASCII`] bitmap font and
/// [`blit_1bpp_glyph_rgb565`] (`scale = 1, 2, 3, 4` fast paths; opaque `Some(bg)` or transparent
/// `None`).
///
/// Supports multi-line `\n` (ignoring `\r`), maps non-printable/non-ASCII characters to the `0x7F`
/// box glyph, and stops early when clipped past `fb_width` or `fb_height`. Zero `unsafe`, zero
/// allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_text_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    text: &str,
    scale: usize,
    fg: [u8; 2],
    bg: Option<[u8; 2]>,
) {
    if text.is_empty() || scale == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    let cell = 8usize.saturating_mul(scale);
    let mut cur_x = x;
    let mut cur_y = y;

    for ch in text.chars() {
        if ch == '\n' {
            cur_x = x;
            cur_y = cur_y.saturating_add(cell);
            if cur_y >= fb_height {
                break;
            }
            continue;
        }
        if ch == '\r' {
            continue;
        }
        if cur_x < fb_width {
            let code = if ch.is_ascii() { ch as u8 } else { 0x7F };
            let glyph = glyph_8x8(code);
            blit_1bpp_glyph_rgb565(
                glyph, 8, 8, dst, stride, fb_width, fb_height, cur_x, cur_y, scale, fg, bg,
            );
            cur_x = cur_x.saturating_add(cell);
        }
    }
}

/// Overflow-safe `(a * b) / den` using pure 32-bit `divu` (zero `__divdi3`/`__udivti3`).
/// Exact for all coordinates within `[-32767, 32767]`; scales down gracefully for extreme `i32`.
#[inline(always)]
const fn mul_div_i64_32bit(a: i64, b: i64, den: i64) -> i64 {
    if a == 0 || b == 0 || den == 0 {
        return 0;
    }
    let neg = (a < 0) ^ (b < 0) ^ (den < 0);
    let mut ua = a.unsigned_abs();
    let mut ub = b.unsigned_abs();
    let mut ud = den.unsigned_abs();
    while (ua > 0xFFFF || ub > 0xFFFF) && ud > 1 {
        if ua >= ub {
            ua >>= 1;
        } else {
            ub >>= 1;
        }
        ud >>= 1;
    }
    let q = if ud <= 1 {
        ua.saturating_mul(ub)
    } else if ua <= 0xFFFF && ub <= 0xFFFF && ud <= u32::MAX as u64 {
        ((ua as u32 * ub as u32) / ud as u32) as u64
    } else {
        // Only reachable when |den| was tiny and |a*b| huge; saturate safely.
        u32::MAX as u64
    };
    if neg { -(q as i64) } else { q as i64 }
}

/// Cohen-Sutherland integer line clipping to `[0, fb_width - 1] × [0, fb_height - 1]`.
/// Overflow-safe for all `i32` endpoints, zero floating point, zero 64-bit/128-bit division.
fn clip_line_i32(
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    fb_width: usize,
    fb_height: usize,
) -> Option<(usize, usize, usize, usize)> {
    if fb_width == 0 || fb_height == 0 {
        return None;
    }
    const LEFT: u8 = 1;
    const RIGHT: u8 = 2;
    const TOP: u8 = 4;
    const BOTTOM: u8 = 8;

    let x_max = fb_width as i64 - 1;
    let y_max = fb_height as i64 - 1;

    let outcode = |x: i64, y: i64| -> u8 {
        let mut c = 0u8;
        if x < 0 {
            c |= LEFT;
        } else if x > x_max {
            c |= RIGHT;
        }
        if y < 0 {
            c |= TOP;
        } else if y > y_max {
            c |= BOTTOM;
        }
        c
    };

    let mut ax = x0 as i64;
    let mut ay = y0 as i64;
    let mut bx = x1 as i64;
    let mut by = y1 as i64;
    let mut c0 = outcode(ax, ay);
    let mut c1 = outcode(bx, by);

    for _ in 0..8 {
        if (c0 | c1) == 0 {
            return Some((ax as usize, ay as usize, bx as usize, by as usize));
        }
        if (c0 & c1) != 0 {
            return None;
        }
        let out = if c0 != 0 { c0 } else { c1 };
        let dx = bx - ax;
        let dy = by - ay;
        let (nx, ny) = if (out & TOP) != 0 {
            (ax + mul_div_i64_32bit(dx, -ay, dy), 0)
        } else if (out & BOTTOM) != 0 {
            (ax + mul_div_i64_32bit(dx, y_max - ay, dy), y_max)
        } else if (out & RIGHT) != 0 {
            (x_max, ay + mul_div_i64_32bit(dy, x_max - ax, dx))
        } else {
            (0, ay + mul_div_i64_32bit(dy, -ax, dx))
        };
        if out == c0 {
            ax = nx;
            ay = ny;
            c0 = outcode(ax, ay);
        } else {
            bx = nx;
            by = ny;
            c1 = outcode(bx, by);
        }
    }
    None
}

/// Pre-clipped integer Bresenham line in an `RGB565` framebuffer (`fb_width × fb_height`, stride
/// `stride` bytes) with endian-agnostic wire pixel `color`.
///
/// Accepts signed `i32` endpoints (safe for partially off-screen overlays), delegates axis-aligned
/// lines to [`draw_hline_rgb565`] / [`draw_vline_rgb565`], and runs a bounds-check-free inner loop
/// on the clipped segment. Zero floats, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_line_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: [u8; 2],
) {
    let Some((cx0, cy0, cx1, cy1)) = clip_line_i32(x0, y0, x1, y1, fb_width, fb_height) else {
        return;
    };
    if cy0 == cy1 {
        let (lo, hi) = if cx0 <= cx1 { (cx0, cx1) } else { (cx1, cx0) };
        draw_hline_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            lo,
            cy0,
            hi - lo + 1,
            color,
        );
        return;
    }
    if cx0 == cx1 {
        let (lo, hi) = if cy0 <= cy1 { (cy0, cy1) } else { (cy1, cy0) };
        draw_vline_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            cx0,
            lo,
            hi - lo + 1,
            color,
        );
        return;
    }

    let dx = cx0.abs_diff(cx1) as i32;
    let dy = -(cy0.abs_diff(cy1) as i32);
    let sx: isize = if cx0 < cx1 { 1 } else { -1 };
    let sy: isize = if cy0 < cy1 { 1 } else { -1 };
    let mut err = dx + dy;
    let mut x = cx0 as isize;
    let mut y = cy0 as isize;
    let tx = cx1 as isize;
    let ty = cy1 as isize;

    loop {
        let off = (y as usize) * stride + (x as usize) * 2;
        dst[off] = color[0];
        dst[off + 1] = color[1];
        if x == tx && y == ty {
            break;
        }
        let e2 = err * 2;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

/// Pre-clipped integer thick line (`thickness` pixels, optimized for `1..=5`, no-op for `0`) in an
/// `RGB565` framebuffer. Uses [`fill_rect_rgb565`] for axis-aligned strokes and gap-free parallel
/// pre-clipped Bresenham strokes perpendicular to the dominant axis for diagonals.
#[allow(clippy::too_many_arguments)]
pub fn draw_thick_line_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: usize,
    color: [u8; 2],
) {
    if thickness == 0 || fb_width == 0 || fb_height == 0 {
        return;
    }
    if thickness == 1 {
        draw_line_rgb565(dst, stride, fb_width, fb_height, x0, y0, x1, y1, color);
        return;
    }

    let t = thickness.min(i32::MAX as usize) as i32;
    let half_lo = -((t - 1) / 2);
    let half_hi = t / 2;

    if y0 == y1 {
        let x_lo = (x0.min(x1) as i64).max(0);
        let x_hi = (x0.max(x1) as i64).min(fb_width as i64 - 1);
        let y_lo = (y0 as i64 + half_lo as i64).max(0);
        let y_hi = (y0 as i64 + half_hi as i64).min(fb_height as i64 - 1);
        if x_lo <= x_hi && y_lo <= y_hi {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x_lo as usize,
                y_lo as usize,
                (x_hi - x_lo + 1) as usize,
                (y_hi - y_lo + 1) as usize,
                color,
            );
        }
        return;
    }
    if x0 == x1 {
        let x_lo = (x0 as i64 + half_lo as i64).max(0);
        let x_hi = (x0 as i64 + half_hi as i64).min(fb_width as i64 - 1);
        let y_lo = (y0.min(y1) as i64).max(0);
        let y_hi = (y0.max(y1) as i64).min(fb_height as i64 - 1);
        if x_lo <= x_hi && y_lo <= y_hi {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x_lo as usize,
                y_lo as usize,
                (x_hi - x_lo + 1) as usize,
                (y_hi - y_lo + 1) as usize,
                color,
            );
        }
        return;
    }

    let dx = (x1 as i64 - x0 as i64).unsigned_abs();
    let dy = (y1 as i64 - y0 as i64).unsigned_abs();
    if dx >= dy {
        for off in half_lo..=half_hi {
            draw_line_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x0,
                y0.saturating_add(off),
                x1,
                y1.saturating_add(off),
                color,
            );
        }
    } else {
        for off in half_lo..=half_hi {
            draw_line_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x0.saturating_add(off),
                y0,
                x1.saturating_add(off),
                y1,
                color,
            );
        }
    }
}

/// Draws a closed 4-corner quadrilateral outline (e.g., rotated fiducial/marker overlay) with
/// stroke width `thickness` pixels, gracefully clipping off-screen corners.
#[allow(clippy::too_many_arguments)]
pub fn draw_quad_outline_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    corners: [(i32, i32); 4],
    thickness: usize,
    color: [u8; 2],
) {
    for i in 0..4 {
        let (x0, y0) = corners[i];
        let (x1, y1) = corners[(i + 1) & 3];
        draw_thick_line_rgb565(
            dst, stride, fb_width, fb_height, x0, y0, x1, y1, thickness, color,
        );
    }
}

/// Exact bit-by-bit restoring integer square root (zero divisions, zero `__udivdi3`).
#[inline(always)]
const fn isqrt_u64_nodiv(n: u64) -> u32 {
    if n == 0 {
        return 0;
    }
    let shift = (63 - n.leading_zeros()) & !1;
    let mut bit = 1u64 << shift;
    let mut rem = n;
    let mut res = 0u64;
    while bit != 0 {
        if rem >= res + bit {
            rem -= res + bit;
            res = (res >> 1) + bit;
        } else {
            res >>= 1;
        }
        bit >>= 2;
    }
    res as u32
}

/// Draws a solid filled disc of radius `radius` centered at `(cx, cy)` (`dx² + dy² <= r²`) using
/// pre-clipped horizontal 32-bit SWAR spans (zero pixel overdraw, zero floats, zero `unsafe`).
#[allow(clippy::too_many_arguments)]
pub fn draw_filled_disc_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    cx: i32,
    cy: i32,
    radius: usize,
    color: [u8; 2],
) {
    if fb_width == 0 || fb_height == 0 {
        return;
    }
    let cx64 = cx as i64;
    let cy64 = cy as i64;
    let r64 = radius as i64;
    let w_max = fb_width as i64 - 1;
    let h_max = fb_height as i64 - 1;

    if cx64 + r64 < 0 || cx64 - r64 > w_max || cy64 + r64 < 0 || cy64 - r64 > h_max {
        return;
    }

    if radius == 0 {
        let off = (cy64 as usize) * stride + (cx64 as usize) * 2;
        dst[off] = color[0];
        dst[off + 1] = color[1];
        return;
    }

    let y_min = (cy64 - r64).max(0);
    let y_max = (cy64 + r64).min(h_max);
    let r2 = (radius as u64).saturating_mul(radius as u64);

    for y in y_min..=y_max {
        let dy = (y - cy64).unsigned_abs();
        let dx_max = isqrt_u64_nodiv(r2.saturating_sub(dy * dy)) as i64;
        let x0 = (cx64 - dx_max).max(0);
        let x1 = (cx64 + dx_max).min(w_max);
        if x0 <= x1 {
            let x0_u = x0 as usize;
            let row_off = (y as usize) * stride;
            fill_span_rgb565(
                &mut dst[row_off + x0_u * 2..row_off + (x1 as usize + 1) * 2],
                color,
                (x0_u & 1) != 0,
            );
        }
    }
}

/// Draws a framed horizontal HUD progress bar `(x, y, w, h)` with 1-pixel `border_color`,
/// filled portion `fill_color` proportional to `value / max_value` (clamped to `0..=max_value`,
/// empty when `max_value == 0`), and remaining interior `track_color`. Zero floats, zero overdraw,
/// 32-bit SWAR fills.
#[allow(clippy::too_many_arguments)]
pub fn draw_progress_bar_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    value: u32,
    max_value: u32,
    border_color: [u8; 2],
    fill_color: [u8; 2],
    track_color: [u8; 2],
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    draw_rect_outline_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        1,
        border_color,
    );
    if w <= 2 || h <= 2 {
        return;
    }
    let inner_w = w - 2;
    let inner_h = h - 2;
    let fill_w = scale_u32_to_range(value, 0, max_value, inner_w as u32) as usize;
    if fill_w > 0 {
        fill_rect_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x + 1,
            y + 1,
            fill_w,
            inner_h,
            fill_color,
        );
    }
    let rem_w = inner_w - fill_w;
    if rem_w > 0 {
        fill_rect_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x + 1 + fill_w,
            y + 1,
            rem_w,
            inner_h,
            track_color,
        );
    }
}

/// Sums 16 bytes across four 32-bit words (`w0..w3`, one 4-pixel word per row) into one rounded
/// 4×4 box-averaged `R8` pixel `((sum + 8) >> 4)`.
#[inline(always)]
const fn box4_luma_one_u32(w0: u32, w1: u32, w2: u32, w3: u32) -> u8 {
    const MASK: u32 = 0x00FF_00FF;
    let s = (w0 & MASK)
        .wrapping_add((w0 >> 8) & MASK)
        .wrapping_add(w1 & MASK)
        .wrapping_add((w1 >> 8) & MASK)
        .wrapping_add(w2 & MASK)
        .wrapping_add((w2 >> 8) & MASK)
        .wrapping_add(w3 & MASK)
        .wrapping_add((w3 >> 8) & MASK);
    (((s & 0xFFFF) + (s >> 16) + 8) >> 4) as u8
}

/// Single-pass fused 4×4 box-average downscale (`R8` → quarter-res `R8`), 16 input pixels (four
/// aligned 32-bit loads) per output pixel, zero intermediate buffer, zero `unsafe`.
///
/// `rows` holds four consecutive source rows of at least `4 * dst_width` bytes each; `dst` holds
/// at least `dst_width` bytes. Bit-exact with `((sum_16_pixels + 8) >> 4)`.
pub fn box4_luma_row(rows: [&[u8]; 4], dst: &mut [u8], dst_width: usize) {
    let src_bytes = dst_width * 4;
    let r0 = &rows[0][..src_bytes];
    let r1 = &rows[1][..src_bytes];
    let r2 = &rows[2][..src_bytes];
    let r3 = &rows[3][..src_bytes];
    let dst = &mut dst[..dst_width];

    for ((((d, s0), s1), s2), s3) in dst
        .iter_mut()
        .zip(r0.as_chunks::<4>().0)
        .zip(r1.as_chunks::<4>().0)
        .zip(r2.as_chunks::<4>().0)
        .zip(r3.as_chunks::<4>().0)
    {
        *d = box4_luma_one_u32(
            u32::from_le_bytes(*s0),
            u32::from_le_bytes(*s1),
            u32::from_le_bytes(*s2),
            u32::from_le_bytes(*s3),
        );
    }
}

/// Row-band helper: single-pass fused 4×4 box-average downscale (`R8` → quarter-res `R8`, e.g.
/// `1920×1080 → 480×270` or `1280×720 → 320×180`) over quarter-res output rows `y_range`.
///
/// `dst_band` covers only rows `y_range` (row `y` written at `(y - y_range.start) * dst_stride`).
pub fn box4_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let base = (4 * y) * src_stride;
        let rows = [
            &src[base..],
            &src[base + src_stride..],
            &src[base + 2 * src_stride..],
            &src[base + 3 * src_stride..],
        ];
        box4_luma_row(rows, &mut dst_band[(y - start) * dst_stride..], dst_width);
    }
}

/// Exact channel-safe floor average `(a + b) >> 1` for two packed LE `RGB565` pixels in `u32`
/// (`0xF7DE_F7DE` masks out R/G/B LSBs before shifting so channels never bleed).
#[inline(always)]
const fn avg2_floor_rgb565_u32(a: u32, b: u32) -> u32 {
    const MASK_NO_LSB: u32 = 0xF7DE_F7DE;
    (a & b).wrapping_add(((a ^ b) & MASK_NO_LSB) >> 1)
}

/// Exact channel-safe rounded average `(a + b + 1) >> 1` for two packed LE `RGB565` pixels in
/// `u32` (never borrows across channels; paired with [`avg2_floor_rgb565_u32`] for unbiased 2×2
/// downscaling).
#[inline(always)]
const fn avg2_ceil_rgb565_u32(a: u32, b: u32) -> u32 {
    const MASK_NO_LSB: u32 = 0xF7DE_F7DE;
    (a | b).wrapping_sub(((a ^ b) & MASK_NO_LSB) >> 1)
}

#[inline(always)]
const fn box2_rgb565_one(t0: u16, t1: u16, b0: u16, b1: u16) -> u16 {
    let v0 = avg2_floor_rgb565_u32(t0 as u32, b0 as u32);
    let v1 = avg2_floor_rgb565_u32(t1 as u32, b1 as u32);
    avg2_ceil_rgb565_u32(v0, v1) as u16
}

fn box2_rgb565_row_impl<const BIG_ENDIAN: bool>(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    dst_width: usize,
) {
    let top = &top[..dst_width * 4];
    let bottom = &bottom[..dst_width * 4];
    let dst = &mut dst[..dst_width * 2];

    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();
    let (top_octs, top_tail) = top.as_chunks::<8>();
    let (bot_octs, bot_tail) = bottom.as_chunks::<8>();

    for ((d, t), b) in dst_pairs.iter_mut().zip(top_octs).zip(bot_octs) {
        let tc = t.as_chunks::<4>().0;
        let bc = b.as_chunks::<4>().0;
        let (t0, t1, b0, b1) = if BIG_ENDIAN {
            (
                swap_u16_pair(u32::from_le_bytes(tc[0])),
                swap_u16_pair(u32::from_le_bytes(tc[1])),
                swap_u16_pair(u32::from_le_bytes(bc[0])),
                swap_u16_pair(u32::from_le_bytes(bc[1])),
            )
        } else {
            (
                u32::from_le_bytes(tc[0]),
                u32::from_le_bytes(tc[1]),
                u32::from_le_bytes(bc[0]),
                u32::from_le_bytes(bc[1]),
            )
        };
        let v01 = avg2_floor_rgb565_u32(t0, b0);
        let v23 = avg2_floor_rgb565_u32(t1, b1);
        let evens = (v01 & 0xFFFF) | (v23 << 16);
        let odds = (v01 >> 16) | (v23 & 0xFFFF_0000);
        let out_le = avg2_ceil_rgb565_u32(evens, odds);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(out_le)
        } else {
            out_le
        };
        *d = packed.to_le_bytes();
    }

    if !dst_tail.is_empty() {
        let tc = top_tail.as_chunks::<2>().0;
        let bc = bot_tail.as_chunks::<2>().0;
        let px = if BIG_ENDIAN {
            box2_rgb565_one(
                u16::from_be_bytes(tc[0]),
                u16::from_be_bytes(tc[1]),
                u16::from_be_bytes(bc[0]),
                u16::from_be_bytes(bc[1]),
            )
            .to_be_bytes()
        } else {
            box2_rgb565_one(
                u16::from_le_bytes(tc[0]),
                u16::from_le_bytes(tc[1]),
                u16::from_le_bytes(bc[0]),
                u16::from_le_bytes(bc[1]),
            )
            .to_le_bytes()
        };
        dst_tail[0] = px[0];
        dst_tail[1] = px[1];
    }
}

/// 2×2 SWAR `RGB565` little-endian (`FourCc::RGBP`) average downscale using masked bit-parallel
/// channel averaging (zero unpack-to-u8 overhead, 2 output pixels per 32-bit SWAR iteration,
/// zero `unsafe`).
///
/// Per channel (`R5`, `G6`, `B5`), computes `(((t0 + b0) >> 1) + ((t1 + b1) >> 1) + 1) >> 1`
/// (unbiased, lossless on uniform colors). `top` and `bottom` hold at least `dst_width * 4` bytes;
/// `dst` at least `dst_width * 2` bytes.
pub fn box2_rgb565_le_row(top: &[u8], bottom: &[u8], dst: &mut [u8], dst_width: usize) {
    box2_rgb565_row_impl::<false>(top, bottom, dst, dst_width);
}

/// 2×2 SWAR `RGB565` big-endian (`FourCc::RGBR`, SPI LCD wire order) average downscale using
/// masked bit-parallel channel averaging (2 output pixels per 32-bit SWAR iteration, zero `unsafe`).
pub fn box2_rgb565_be_row(top: &[u8], bottom: &[u8], dst: &mut [u8], dst_width: usize) {
    box2_rgb565_row_impl::<true>(top, bottom, dst, dst_width);
}

/// Row-band helper: 2×2 SWAR `RGB565` LE (`FourCc::RGBP`) average downscale over half-res output
/// rows `y_range`. `dst_band` covers only rows `y_range` (`dst_stride >= dst_width * 2`).
pub fn box2_rgb565_le_band(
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
        box2_rgb565_le_row(
            top,
            bot,
            &mut dst_band[(y - start) * dst_stride..],
            dst_width,
        );
    }
}

/// Row-band helper: 2×2 SWAR `RGB565` BE (`FourCc::RGBR`) average downscale over half-res output
/// rows `y_range`. `dst_band` covers only rows `y_range` (`dst_stride >= dst_width * 2`).
pub fn box2_rgb565_be_band(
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
        box2_rgb565_be_row(
            top,
            bot,
            &mut dst_band[(y - start) * dst_stride..],
            dst_width,
        );
    }
}

/// Alias for [`box2_rgb565_le_row`]: 2×2 bit-masked SWAR `RGB565` LE average downscale row
/// (zero unpack-to-RGB888, 2 output pixels per 32-bit SWAR step, zero `unsafe`).
#[inline(always)]
pub fn box_downscale_rgb565_le_2x_row(top: &[u8], bottom: &[u8], dst: &mut [u8], dst_width: usize) {
    box2_rgb565_le_row(top, bottom, dst, dst_width);
}

/// Alias for [`box2_rgb565_be_row`]: 2×2 bit-masked SWAR `RGB565` BE average downscale row.
#[inline(always)]
pub fn box_downscale_rgb565_be_2x_row(top: &[u8], bottom: &[u8], dst: &mut [u8], dst_width: usize) {
    box2_rgb565_be_row(top, bottom, dst, dst_width);
}

/// Alias for [`box2_rgb565_le_band`]: 2×2 bit-masked SWAR `RGB565` LE average downscale band
/// with exact N-core split parity.
#[inline(always)]
pub fn box_downscale_rgb565_le_2x_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    box2_rgb565_le_band(src, src_stride, dst_band, dst_stride, dst_width, y_range);
}

/// Alias for [`box2_rgb565_be_band`]: 2×2 bit-masked SWAR `RGB565` BE average downscale band
/// with exact N-core split parity.
#[inline(always)]
pub fn box_downscale_rgb565_be_2x_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    y_range: Range<usize>,
) {
    box2_rgb565_be_band(src, src_stride, dst_band, dst_stride, dst_width, y_range);
}

/// Computes the 16.16 fixed-point DDA `(init_q16, step_q16)` for mapping `0..dst_len` onto
/// `0..src_len` with centered nearest sampling (`init_q16 = step_q16 >> 1`), using pure 32-bit
/// division (zero `__udivdi3`, zero floats).
///
/// For any `1 <= src_len <= 65535` and `1 <= dst_len <= 65535`, every sample index
/// `(init_q16 + i * step_q16) >> 16` is provably `< src_len`.
#[inline(always)]
const fn dda_q16_params(src_len: usize, dst_len: usize) -> (u32, u32) {
    debug_assert!(src_len > 0 && dst_len > 0);
    debug_assert!(src_len <= 65535 && dst_len <= 65535);
    let step = ((src_len as u32) << 16) / (dst_len as u32);
    (step >> 1, step)
}

/// Fixed-point 16.16 DDA horizontal resize row kernel for `RGB565` (endian-agnostic: works for
/// both `FourCc::RGBP` LE and `FourCc::RGBR` BE), packing 2 output pixels per 32-bit store, zero
/// floats, zero `unsafe`.
pub fn blit_scale_rgb565_row(
    src_row: &[u8],
    src_w: usize,
    dst_row: &mut [u8],
    dst_w: usize,
    x_init_q16: u32,
    x_step_q16: u32,
) {
    if src_w == 0 || dst_w == 0 {
        return;
    }
    let (src_px, _) = src_row[..src_w * 2].as_chunks::<2>();
    let (dst_pairs, dst_tail) = dst_row[..dst_w * 2].as_chunks_mut::<4>();
    let mut x_acc = x_init_q16;

    for d in dst_pairs {
        let p0 = src_px[(x_acc >> 16) as usize];
        x_acc = x_acc.wrapping_add(x_step_q16);
        let p1 = src_px[(x_acc >> 16) as usize];
        x_acc = x_acc.wrapping_add(x_step_q16);
        *d = [p0[0], p0[1], p1[0], p1[1]];
    }
    if dst_tail.len() >= 2 {
        let p = src_px[(x_acc >> 16) as usize];
        dst_tail[0] = p[0];
        dst_tail[1] = p[1];
    }
}

/// Row-band helper: fixed-point 16.16 DDA arbitrary-ratio `RGB565` resize/crop-blitter over
/// **output** rows `y_range` (`0..dst_h`), with a `copy_from_slice` row-duplication fast path
/// whenever consecutive output rows map to the same source row.
///
/// - To crop from source `(src_x, src_y)`, pass `&src[src_y * src_stride + src_x * 2..]` with
///   `src_w = crop_w, src_h = crop_h`.
/// - To write into a destination viewport at `(dst_x, dst_y)`, pass
///   `&mut dst_band[(dst_y_rel) * dst_stride + dst_x * 2..]` with `dst_w = vp_w, dst_h = vp_h`.
/// - `dst_band` covers only output rows `y_range` (row `y` at `(y - y_range.start) * dst_stride`).
///   Works identically for `RGBP` (LE) and `RGBR` (BE). Zero float, zero `unsafe`, zero alloc.
#[allow(clippy::too_many_arguments)]
pub fn blit_scale_rgb565_band(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= dst_h,
        "y_range end {} exceeds dst_h {}",
        y_range.end,
        dst_h
    );
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || y_range.is_empty() {
        return;
    }
    assert!(src_w <= 65535 && src_h <= 65535 && dst_w <= 65535 && dst_h <= 65535);
    let (x_init, x_step) = dda_q16_params(src_w, dst_w);
    let (y_init, y_step) = dda_q16_params(src_h, dst_h);
    let start = y_range.start;
    let row_bytes = dst_w * 2;
    let mut prev_sy: Option<usize> = None;

    for dy in y_range {
        let rel = dy - start;
        let sy = (y_init.wrapping_add((dy as u32).wrapping_mul(y_step)) >> 16) as usize;
        if prev_sy == Some(sy) && rel > 0 {
            let (prev_part, cur_part) = dst_band.split_at_mut(rel * dst_stride);
            let prev_off = (rel - 1) * dst_stride;
            cur_part[..row_bytes].copy_from_slice(&prev_part[prev_off..prev_off + row_bytes]);
        } else {
            let s_row = &src[sy * src_stride..];
            let d_row = &mut dst_band[rel * dst_stride..];
            blit_scale_rgb565_row(s_row, src_w, d_row, dst_w, x_init, x_step);
            prev_sy = Some(sy);
        }
    }
}

fn blit_scale_r8_to_rgb565_row_impl<const BIG_ENDIAN: bool>(
    src_row: &[u8],
    src_w: usize,
    dst_row: &mut [u8],
    dst_w: usize,
    x_init_q16: u32,
    x_step_q16: u32,
) {
    if src_w == 0 || dst_w == 0 {
        return;
    }
    let src_px = &src_row[..src_w];
    let (dst_pairs, dst_tail) = dst_row[..dst_w * 2].as_chunks_mut::<4>();
    let mut x_acc = x_init_q16;

    for d in dst_pairs {
        let g0 = src_px[(x_acc >> 16) as usize] as u16;
        x_acc = x_acc.wrapping_add(x_step_q16);
        let g1 = src_px[(x_acc >> 16) as usize] as u16;
        x_acc = x_acc.wrapping_add(x_step_q16);
        *d = gray8_pair_rgb565_u32::<BIG_ENDIAN>(g0 | (g1 << 8)).to_le_bytes();
    }
    if dst_tail.len() >= 2 {
        let g = src_px[(x_acc >> 16) as usize];
        let px = pack_rgb565(g, g, g);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Fixed-point 16.16 DDA horizontal resize row kernel: `R8` grayscale → little-endian `RGB565`
/// (`FourCc::RGBP`), 2 pixels per 32-bit SWAR store, zero floats, zero `unsafe`.
pub fn blit_scale_r8_to_rgb565_le_row(
    src_row: &[u8],
    src_w: usize,
    dst_row: &mut [u8],
    dst_w: usize,
    x_init_q16: u32,
    x_step_q16: u32,
) {
    blit_scale_r8_to_rgb565_row_impl::<false>(
        src_row, src_w, dst_row, dst_w, x_init_q16, x_step_q16,
    );
}

/// Fixed-point 16.16 DDA horizontal resize row kernel: `R8` grayscale → big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order), 2 pixels per 32-bit SWAR store, zero floats, zero `unsafe`.
pub fn blit_scale_r8_to_rgb565_be_row(
    src_row: &[u8],
    src_w: usize,
    dst_row: &mut [u8],
    dst_w: usize,
    x_init_q16: u32,
    x_step_q16: u32,
) {
    blit_scale_r8_to_rgb565_row_impl::<true>(
        src_row, src_w, dst_row, dst_w, x_init_q16, x_step_q16,
    );
}

#[allow(clippy::too_many_arguments)]
fn blit_scale_r8_to_rgb565_band_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= dst_h,
        "y_range end {} exceeds dst_h {}",
        y_range.end,
        dst_h
    );
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || y_range.is_empty() {
        return;
    }
    assert!(src_w <= 65535 && src_h <= 65535 && dst_w <= 65535 && dst_h <= 65535);
    let (x_init, x_step) = dda_q16_params(src_w, dst_w);
    let (y_init, y_step) = dda_q16_params(src_h, dst_h);
    let start = y_range.start;
    let row_bytes = dst_w * 2;
    let mut prev_sy: Option<usize> = None;

    for dy in y_range {
        let rel = dy - start;
        let sy = (y_init.wrapping_add((dy as u32).wrapping_mul(y_step)) >> 16) as usize;
        if prev_sy == Some(sy) && rel > 0 {
            let (prev_part, cur_part) = dst_band.split_at_mut(rel * dst_stride);
            let prev_off = (rel - 1) * dst_stride;
            cur_part[..row_bytes].copy_from_slice(&prev_part[prev_off..prev_off + row_bytes]);
        } else {
            let s_row = &src[sy * src_stride..];
            let d_row = &mut dst_band[rel * dst_stride..];
            blit_scale_r8_to_rgb565_row_impl::<BIG_ENDIAN>(
                s_row, src_w, d_row, dst_w, x_init, x_step,
            );
            prev_sy = Some(sy);
        }
    }
}

/// Row-band helper: fixed-point 16.16 DDA arbitrary-ratio `R8` → little-endian `RGB565`
/// (`FourCc::RGBP`) resize/crop-blitter over **output** rows `y_range`, with row-duplication fast
/// path when `src_y` repeats. Zero float, zero `unsafe`, zero alloc.
#[allow(clippy::too_many_arguments)]
pub fn blit_scale_r8_to_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    y_range: Range<usize>,
) {
    blit_scale_r8_to_rgb565_band_impl::<false>(
        src, src_stride, src_w, src_h, dst_band, dst_stride, dst_w, dst_h, y_range,
    );
}

/// Row-band helper: fixed-point 16.16 DDA arbitrary-ratio `R8` → big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) resize/crop-blitter over **output** rows `y_range`, with
/// row-duplication fast path when `src_y` repeats. Zero float, zero `unsafe`, zero alloc.
#[allow(clippy::too_many_arguments)]
pub fn blit_scale_r8_to_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    y_range: Range<usize>,
) {
    blit_scale_r8_to_rgb565_band_impl::<true>(
        src, src_stride, src_w, src_h, dst_band, dst_stride, dst_w, dst_h, y_range,
    );
}

/// Styling options for [`draw_sparkline_rgb565`] (endian-agnostic `[u8; 2]` wire pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparklineStyle {
    pub border: [u8; 2],
    pub bg: [u8; 2],
    pub line: [u8; 2],
    /// Optional vertical area fill beneath the sparkline curve.
    pub fill: Option<[u8; 2]>,
    /// Optional dashed horizontal reference line at `(target_value, color)` (e.g. target
    /// frame-time budget in microseconds).
    pub reference: Option<(u32, [u8; 2])>,
}

/// Maps `val` clamped to `[min_val, max_val]` linearly into `0..=max_out` using pure 32-bit
/// division (zero floats, zero 64-bit `__udivdi3`).
#[inline(always)]
const fn scale_u32_to_range(val: u32, min_val: u32, max_val: u32, max_out: u32) -> u32 {
    if max_val <= min_val || max_out == 0 {
        return 0;
    }
    let clamped = if val < min_val {
        min_val
    } else if val > max_val {
        max_val
    } else {
        val
    };
    let mut num = clamped - min_val;
    let mut den = max_val - min_val;
    // Keep `num * max_out` within u32 (exact for all spans up to 131_071 on screens <= 32767 px).
    while den > 0x0001_FFFF && max_out > 1 {
        num >>= 1;
        den >>= 1;
    }
    if den == 0 {
        return 0;
    }
    num.saturating_mul(max_out) / den
}

/// One scrolling data series for [`draw_multi_sparkline_rgb565`] (supports circular ring buffers
/// via `head`, zero copy, zero allocation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparklineSeries<'a> {
    pub samples: &'a [u32],
    /// Index of the oldest sample in the ring buffer (`0` for chronological slices).
    pub head: usize,
    pub line: [u8; 2],
    /// Optional area fill beneath this series (drawn before the reference line and all curve
    /// strokes so overlaid series stay crisp and readable).
    pub fill: Option<[u8; 2]>,
}

impl<'a> SparklineSeries<'a> {
    #[inline(always)]
    pub const fn new(samples: &'a [u32], head: usize, line: [u8; 2]) -> Self {
        Self {
            samples,
            head,
            line,
            fill: None,
        }
    }

    #[inline(always)]
    pub const fn with_fill(mut self, fill: [u8; 2]) -> Self {
        self.fill = Some(fill);
        self
    }
}

/// Shared frame, background, and reference-line styling for [`draw_multi_sparkline_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MultiSparklineStyle {
    pub border: [u8; 2],
    pub bg: [u8; 2],
    /// Optional 4px dashed horizontal target-budget reference line at `(target_value, color)`.
    pub reference: Option<(u32, [u8; 2])>,
}

/// Draws a framed scrolling telemetry sparkline chart `(x, y, w, h)` overlaying `N` series
/// (`series`, each supporting an in-place circular ring buffer via `head`) on a shared `[min_val,
/// max_val]` Y axis.
///
/// Rendering layers (back to front):
/// 1. 1px `style.border` and interior `style.bg`
/// 2. Optional per-series area `fill`s in slice order
/// 3. Optional 4px-on / 4px-off dashed horizontal `style.reference` line
/// 4. Crisp pre-clipped per-series `line` traces in slice order
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_multi_sparkline_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    series: &[SparklineSeries<'_>],
    min_val: u32,
    max_val: u32,
    style: MultiSparklineStyle,
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    draw_rect_outline_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        1,
        style.border,
    );
    if w <= 2 || h <= 2 {
        return;
    }

    let ix = x + 1;
    let iy = y + 1;
    let iw = w - 2;
    let ih = h - 2;
    fill_rect_rgb565(dst, stride, fb_width, fb_height, ix, iy, iw, ih, style.bg);

    let y_bot = iy + ih - 1;
    let max_y_off = (ih - 1) as u32;
    let sample_y = |v: u32| -> usize {
        let scaled = scale_u32_to_range(v, min_val, max_val, max_y_off) as usize;
        y_bot - scaled
    };

    // 1. Optional area fills beneath curves (drawn before reference line and all curve strokes).
    for s in series {
        let Some(fill_col) = s.fill else {
            continue;
        };
        let n = s.samples.len();
        if n == 0 {
            continue;
        }
        let head_mod = s.head % n;
        let sample_at = |idx: usize| -> u32 {
            let pos = head_mod + idx;
            s.samples[if pos >= n { pos - n } else { pos }]
        };
        if n == 1 {
            let py = sample_y(sample_at(0));
            draw_vline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                ix,
                py,
                y_bot - py + 1,
                fill_col,
            );
        } else if iw >= 2 {
            let max_col = iw - 1;
            if n <= iw {
                let mut prev_x = ix;
                let mut prev_y = sample_y(sample_at(0));
                draw_vline_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    prev_x,
                    prev_y,
                    y_bot - prev_y + 1,
                    fill_col,
                );
                for i in 1..n {
                    let cur_x = ix + (((i as u32) * (max_col as u32)) / ((n - 1) as u32)) as usize;
                    let cur_y = sample_y(sample_at(i));
                    let span_x = cur_x.saturating_sub(prev_x);
                    if span_x == 0 {
                        draw_vline_rgb565(
                            dst,
                            stride,
                            fb_width,
                            fb_height,
                            cur_x,
                            cur_y,
                            y_bot - cur_y + 1,
                            fill_col,
                        );
                    } else {
                        for step in 1..=span_x {
                            let cx = prev_x + step;
                            let cy = if cur_y >= prev_y {
                                prev_y
                                    + (((cur_y - prev_y) as u32 * step as u32) / span_x as u32)
                                        as usize
                            } else {
                                prev_y
                                    - (((prev_y - cur_y) as u32 * step as u32) / span_x as u32)
                                        as usize
                            };
                            draw_vline_rgb565(
                                dst,
                                stride,
                                fb_width,
                                fb_height,
                                cx,
                                cy,
                                y_bot - cy + 1,
                                fill_col,
                            );
                        }
                    }
                    prev_x = cur_x;
                    prev_y = cur_y;
                }
            } else {
                for col in 0..iw {
                    let idx = (((col as u32) * ((n - 1) as u32)) / (max_col as u32)) as usize;
                    let cy = sample_y(sample_at(idx));
                    draw_vline_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        ix + col,
                        cy,
                        y_bot - cy + 1,
                        fill_col,
                    );
                }
            }
        } else {
            let cy = sample_y(sample_at(n - 1));
            draw_vline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                ix,
                cy,
                y_bot - cy + 1,
                fill_col,
            );
        }
    }

    // 2. Optional dashed horizontal target-budget reference line (4px on, 4px off).
    if let Some((ref_val, ref_col)) = style.reference
        && ref_val >= min_val
        && ref_val <= max_val
    {
        let ref_y = sample_y(ref_val);
        let mut dx = 0usize;
        while dx < iw {
            let dash_len = 4usize.min(iw - dx);
            draw_hline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                ix + dx,
                ref_y,
                dash_len,
                ref_col,
            );
            dx += 8;
        }
    }

    // 3. Crisp sparkline curve strokes on top in series order.
    for s in series {
        let n = s.samples.len();
        if n == 0 {
            continue;
        }
        let head_mod = s.head % n;
        let sample_at = |idx: usize| -> u32 {
            let pos = head_mod + idx;
            s.samples[if pos >= n { pos - n } else { pos }]
        };
        if n == 1 {
            let py = sample_y(sample_at(0));
            draw_hline_rgb565(dst, stride, fb_width, fb_height, ix, py, 1, s.line);
        } else if iw >= 2 {
            let max_col = iw - 1;
            if n <= iw {
                let mut prev_x = ix as i32;
                let mut prev_y = sample_y(sample_at(0)) as i32;
                for i in 1..n {
                    let cur_x =
                        (ix + (((i as u32) * (max_col as u32)) / ((n - 1) as u32)) as usize) as i32;
                    let cur_y = sample_y(sample_at(i)) as i32;
                    draw_line_rgb565(
                        dst, stride, fb_width, fb_height, prev_x, prev_y, cur_x, cur_y, s.line,
                    );
                    prev_x = cur_x;
                    prev_y = cur_y;
                }
            } else {
                let mut prev_x = ix as i32;
                let mut prev_y = sample_y(sample_at(0)) as i32;
                for col in 1..iw {
                    let idx = (((col as u32) * ((n - 1) as u32)) / (max_col as u32)) as usize;
                    let cur_x = (ix + col) as i32;
                    let cur_y = sample_y(sample_at(idx)) as i32;
                    draw_line_rgb565(
                        dst, stride, fb_width, fb_height, prev_x, prev_y, cur_x, cur_y, s.line,
                    );
                    prev_x = cur_x;
                    prev_y = cur_y;
                }
            }
        } else {
            let py = sample_y(sample_at(n - 1));
            draw_hline_rgb565(dst, stride, fb_width, fb_height, ix, py, 1, s.line);
        }
    }
}

/// Draws a framed scrolling telemetry sparkline chart `(x, y, w, h)` from a circular ring buffer
/// of `u32` samples (`samples`, oldest sample at `head % samples.len()`, newest at
/// `(head + samples.len() - 1) % samples.len()`).
///
/// Delegates to [`draw_multi_sparkline_rgb565`] with a single series.
#[allow(clippy::too_many_arguments)]
pub fn draw_sparkline_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    samples: &[u32],
    head: usize,
    min_val: u32,
    max_val: u32,
    style: SparklineStyle,
) {
    let single = [SparklineSeries {
        samples,
        head,
        line: style.line,
        fill: style.fill,
    }];
    draw_multi_sparkline_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        &single,
        min_val,
        max_val,
        MultiSparklineStyle {
            border: style.border,
            bg: style.bg,
            reference: style.reference,
        },
    );
}

/// Symmetric midpoint-circle horizontal inset for corner row `py in 0..r` of a rounded rectangle
/// with corner radius `r >= 1`: pixel `(px, py)` is inside iff
/// `(r - px)^2 + (r - py)^2 <= r^2 + r - 1` (algebraically symmetric in `px` and `py`, zero
/// floats, zero divisions).
#[inline(always)]
const fn rounded_corner_inset(r: usize, py: usize) -> usize {
    let r64 = r as u64;
    let oy = (r - py) as u64;
    let thresh = r64 * r64 + r64 - 1;
    let dx = isqrt_u64_nodiv(thresh.saturating_sub(oy * oy)) as usize;
    r.saturating_sub(dx)
}

/// Fills a rounded rectangle `(x, y, w, h)` with corner radius `radius` in an `RGB565`
/// framebuffer using pure-integer symmetric midpoint corners and 32-bit SWAR horizontal spans
/// (zero overdraw, zero floats, zero divisions, zero `unsafe`, zero allocation).
///
/// Automatically clamps `radius` to `min((w - 1) / 2, (h - 1) / 2)` and delegates `radius == 0`
/// directly to [`fill_rect_rgb565`].
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    radius: usize,
    color: [u8; 2],
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    let r = radius.min((w - 1) / 2).min((h - 1) / 2);
    if r == 0 {
        fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, w, h, color);
        return;
    }

    // Top and bottom rounded corner rows (zero overdraw, symmetric).
    for py in 0..r {
        let inset = rounded_corner_inset(r, py);
        let span = w - 2 * inset;
        draw_hline_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x + inset,
            y + py,
            span,
            color,
        );
        if let Some(bot_y) = y.checked_add(h - 1 - py) {
            draw_hline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x + inset,
                bot_y,
                span,
                color,
            );
        }
    }

    // Middle rectangular body in one SWAR rect fill.
    let mid_h = h - 2 * r;
    if mid_h > 0
        && let Some(mid_y) = y.checked_add(r)
    {
        fill_rect_rgb565(dst, stride, fb_width, fb_height, x, mid_y, w, mid_h, color);
    }
}

/// Draws a 1-pixel crisp rounded rectangle outline `(x, y, w, h)` with corner radius `radius` in
/// an `RGB565` framebuffer, matching the exact outer boundary of [`fill_rounded_rect_rgb565`]
/// with 4-way symmetry, gap-free corner arcs, and zero overdraw.
///
/// Pure integer (`isqrt_u64_nodiv`), zero floats, zero divisions, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_rounded_rect_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    radius: usize,
    color: [u8; 2],
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    let r = radius.min((w - 1) / 2).min((h - 1) / 2);
    if r == 0 {
        draw_rect_outline_rgb565(dst, stride, fb_width, fb_height, x, y, w, h, 1, color);
        return;
    }

    // Top and bottom horizontal straight bars (`py == 0`).
    let mut prev_inset = rounded_corner_inset(r, 0);
    let top_span = w - 2 * prev_inset;
    draw_hline_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x + prev_inset,
        y,
        top_span,
        color,
    );
    if let Some(bot_y) = y.checked_add(h - 1) {
        draw_hline_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x + prev_inset,
            bot_y,
            top_span,
            color,
        );
    }

    // Corner arc rows `py in 1..r` (4-way symmetric, 8-connected step spans, zero overdraw).
    for py in 1..r {
        let cur = rounded_corner_inset(r, py);
        let span = prev_inset.saturating_sub(cur).max(1);
        let left_end = cur + span;
        let right_start = (w - cur - span).max(left_end);
        let right_span = (w - cur).saturating_sub(right_start);

        let top_y = y + py;
        draw_hline_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x + cur,
            top_y,
            span,
            color,
        );
        if right_span > 0 {
            draw_hline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x + right_start,
                top_y,
                right_span,
                color,
            );
        }
        if let Some(bot_y) = y.checked_add(h - 1 - py) {
            draw_hline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x + cur,
                bot_y,
                span,
                color,
            );
            if right_span > 0 {
                draw_hline_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    x + right_start,
                    bot_y,
                    right_span,
                    color,
                );
            }
        }
        prev_inset = cur;
    }

    // Left and right vertical straight edges for middle rows `y + r .. y + h - r`.
    let mid_h = h - 2 * r;
    if mid_h > 0
        && let Some(mid_y) = y.checked_add(r)
    {
        draw_vline_rgb565(dst, stride, fb_width, fb_height, x, mid_y, mid_h, color);
        if let Some(right_x) = x.checked_add(w - 1) {
            draw_vline_rgb565(
                dst, stride, fb_width, fb_height, right_x, mid_y, mid_h, color,
            );
        }
    }
}

/// Translucent SWAR rounded rectangle blend `(x, y, w, h)` with corner radius `radius` and wire
/// byte order `order`, using zero-overdraw bit-parallel RGB565 blending (2 px/`u32`).
#[allow(clippy::too_many_arguments)]
pub fn blend_rounded_rect_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    radius: usize,
    color: [u8; 2],
    alpha: BlendAlpha,
    order: Rgb565Order,
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    let blend = |dst: &mut [u8], bx: usize, by: usize, bw: usize, bh: usize| match order {
        Rgb565Order::Le => blend_rect_rgb565_le(
            dst, stride, fb_width, fb_height, bx, by, bw, bh, color, alpha,
        ),
        Rgb565Order::Be => blend_rect_rgb565_be(
            dst, stride, fb_width, fb_height, bx, by, bw, bh, color, alpha,
        ),
    };
    let r = radius.min((w - 1) / 2).min((h - 1) / 2);
    if r == 0 {
        blend(dst, x, y, w, h);
        return;
    }
    for py in 0..r {
        let inset = rounded_corner_inset(r, py);
        let span = w - 2 * inset;
        blend(dst, x + inset, y + py, span, 1);
        if let Some(bot_y) = y.checked_add(h - 1 - py) {
            blend(dst, x + inset, bot_y, span, 1);
        }
    }
    let mid_h = h - 2 * r;
    if mid_h > 0
        && let Some(mid_y) = y.checked_add(r)
    {
        blend(dst, x, mid_y, w, mid_h);
    }
}

/// Backdrop fill mode for [`draw_pill_badge_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PillFill {
    /// Opaque solid rounded pill (`fill_rounded_rect_rgb565`).
    Solid([u8; 2]),
    /// Translucent SWAR-blended rounded pill over live video (`blend_rounded_rect_rgb565`).
    Translucent {
        color: [u8; 2],
        alpha: BlendAlpha,
        order: Rgb565Order,
    },
}

/// Styling options for [`draw_pill_badge_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PillBadgeStyle {
    pub fill: PillFill,
    /// Optional 1-pixel rounded outline matching the pill contour.
    pub border: Option<[u8; 2]>,
    /// Foreground text color (rendered transparent over the pill backdrop).
    pub fg: [u8; 2],
    /// Integer text scale (`1` = 8×8, `2` = 16×16, ...).
    pub scale: usize,
    /// Horizontal padding on each side of the text when auto-sizing (`w == 0`).
    pub pad_x: usize,
    /// Vertical padding above and below the text when auto-sizing (`h == 0`).
    pub pad_y: usize,
}

impl PillBadgeStyle {
    /// Convenience constructor for an opaque solid pill badge with proportional padding.
    #[inline(always)]
    pub const fn solid(bg: [u8; 2], border: Option<[u8; 2]>, fg: [u8; 2], scale: usize) -> Self {
        let s = if scale == 0 { 1 } else { scale };
        Self {
            fill: PillFill::Solid(bg),
            border,
            fg,
            scale,
            pad_x: 6 * s,
            pad_y: 3 * s,
        }
    }

    /// Convenience constructor for a translucent SWAR pill badge over live camera frames.
    #[inline(always)]
    pub const fn translucent(
        color: [u8; 2],
        alpha: BlendAlpha,
        order: Rgb565Order,
        border: Option<[u8; 2]>,
        fg: [u8; 2],
        scale: usize,
    ) -> Self {
        let s = if scale == 0 { 1 } else { scale };
        Self {
            fill: PillFill::Translucent {
                color,
                alpha,
                order,
            },
            border,
            fg,
            scale,
            pad_x: 6 * s,
            pad_y: 3 * s,
        }
    }
}

/// Draws a compact rounded pill badge (solid or translucent SWAR backdrop + optional 1px rounded
/// outline + centered [`FONT_8X8_ASCII`] text, e.g. `"LIVE"`, `"16H5"`, `"1080P@30 PASS"`).
///
/// - Pass `w == 0` and/or `h == 0` to auto-size tightly around `text` using `style.pad_x` /
///   `style.pad_y`, or pass explicit `(w, h)` to center `text` inside a fixed-size pill.
/// - Returns the computed `(pill_w, pill_h)` in pixels so adjacent badges can be laid out cleanly.
/// - Pure integer, zero floats, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_badge_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    text: &str,
    style: PillBadgeStyle,
) -> (usize, usize) {
    let (tw, th) = measure_text_px(text, style.scale);
    let pill_w = if w > 0 {
        w
    } else {
        tw.saturating_add(style.pad_x.saturating_mul(2))
    };
    let pill_h = if h > 0 {
        h
    } else {
        th.saturating_add(style.pad_y.saturating_mul(2))
    };
    if pill_w == 0 || pill_h == 0 || x >= fb_width || y >= fb_height {
        return (pill_w, pill_h);
    }

    let radius = (pill_h / 2).min(pill_w / 2);
    match style.fill {
        PillFill::Solid(bg) => {
            fill_rounded_rect_rgb565(
                dst, stride, fb_width, fb_height, x, y, pill_w, pill_h, radius, bg,
            );
        }
        PillFill::Translucent {
            color,
            alpha,
            order,
        } => {
            blend_rounded_rect_rgb565(
                dst, stride, fb_width, fb_height, x, y, pill_w, pill_h, radius, color, alpha, order,
            );
        }
    }
    if let Some(border_col) = style.border {
        draw_rounded_rect_rgb565(
            dst, stride, fb_width, fb_height, x, y, pill_w, pill_h, radius, border_col,
        );
    }
    if !text.is_empty() && style.scale > 0 {
        let tx = x.saturating_add(pill_w.saturating_sub(tw) / 2);
        let ty = y.saturating_add(pill_h.saturating_sub(th) / 2);
        draw_text_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            tx,
            ty,
            text,
            style.scale,
            style.fg,
            None,
        );
    }
    (pill_w, pill_h)
}

/// Draws a target reticle / crosshair centered at signed `(cx, cy)` with outer arm extent
/// `arm_len`, inner aperture `gap` (`0` = solid intersecting cross with zero center overdraw;
/// `> 0` = 4 disjoint open-aperture arms), stroke `thickness` (`>= 1`), and optional center marker
/// (`center_dot`), clipped cleanly to `(fb_width, fb_height)`.
///
/// Pure integer, zero floats, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_crosshair_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    cx: i32,
    cy: i32,
    arm_len: usize,
    gap: usize,
    thickness: usize,
    center_dot: bool,
    color: [u8; 2],
) {
    if thickness == 0 || fb_width == 0 || fb_height == 0 {
        return;
    }
    let arm = arm_len.min(i32::MAX as usize) as i32;
    let g = gap.min(i32::MAX as usize) as i32;

    if g == 0 {
        draw_thick_line_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            cx.saturating_sub(arm),
            cy,
            cx.saturating_add(arm),
            cy,
            thickness,
            color,
        );
        let t = thickness.min(i32::MAX as usize) as i32;
        let half_lo = (t - 1) / 2;
        let half_hi = t / 2;
        if arm > half_lo {
            draw_thick_line_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                cx,
                cy.saturating_sub(arm),
                cx,
                cy.saturating_sub(half_lo + 1),
                thickness,
                color,
            );
        }
        if arm > half_hi {
            draw_thick_line_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                cx,
                cy.saturating_add(half_hi + 1),
                cx,
                cy.saturating_add(arm),
                thickness,
                color,
            );
        }
        return;
    }

    if g <= arm {
        draw_thick_line_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            cx.saturating_sub(arm),
            cy,
            cx.saturating_sub(g),
            cy,
            thickness,
            color,
        );
        draw_thick_line_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            cx.saturating_add(g),
            cy,
            cx.saturating_add(arm),
            cy,
            thickness,
            color,
        );
        draw_thick_line_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            cx,
            cy.saturating_sub(arm),
            cx,
            cy.saturating_sub(g),
            thickness,
            color,
        );
        draw_thick_line_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            cx,
            cy.saturating_add(g),
            cx,
            cy.saturating_add(arm),
            thickness,
            color,
        );
    }

    if center_dot {
        let dot_r = thickness / 2;
        draw_filled_disc_rgb565(dst, stride, fb_width, fb_height, cx, cy, dot_r, color);
    }
}

/// Visualization mode for [`r8_threshold_to_rgb565_row`] and [`r8_threshold_to_rgb565_band`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThresholdMode {
    /// Two-color opaque binary mask: `r8 >= threshold` writes `fg`, `< threshold` writes `bg`.
    Binary { fg: [u8; 2], bg: [u8; 2] },
    /// Translucent SWAR overlay on top of existing `RGB565` pixels: `r8 >= threshold` blends
    /// `color` at `alpha` (in wire `order`), while `< threshold` leaves `dst` untouched.
    Overlay {
        color: [u8; 2],
        alpha: BlendAlpha,
        order: Rgb565Order,
    },
}

fn r8_threshold_overlay_row_impl<const BIG_ENDIAN: bool, const ALPHA: u8>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    threshold: u8,
    color: [u8; 2],
) {
    let src = &src[..width];
    let dst = &mut dst[..width * 2];
    let fg_u16 = if BIG_ENDIAN {
        u16::from_be_bytes(color)
    } else {
        u16::from_le_bytes(color)
    };
    let fg_pair = (fg_u16 as u32) | ((fg_u16 as u32) << 16);

    let (src_pairs, src_tail) = src.as_chunks::<2>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_pairs.iter_mut().zip(src_pairs) {
        let b0 = s[0] >= threshold;
        let b1 = s[1] >= threshold;
        if !b0 && !b1 {
            continue;
        }
        if b0 && b1 {
            let raw = u32::from_le_bytes(*d);
            let bg_le = if BIG_ENDIAN { swap_u16_pair(raw) } else { raw };
            let out_le = blend_pair_rgb565_u32::<ALPHA>(bg_le, fg_pair);
            let out = if BIG_ENDIAN {
                swap_u16_pair(out_le)
            } else {
                out_le
            };
            *d = out.to_le_bytes();
        } else if b0 {
            let bg = if BIG_ENDIAN {
                u16::from_be_bytes([d[0], d[1]])
            } else {
                u16::from_le_bytes([d[0], d[1]])
            };
            let blended = blend_pair_rgb565_u32::<ALPHA>(bg as u32, fg_u16 as u32) as u16;
            let bytes = if BIG_ENDIAN {
                blended.to_be_bytes()
            } else {
                blended.to_le_bytes()
            };
            d[0] = bytes[0];
            d[1] = bytes[1];
        } else {
            let bg = if BIG_ENDIAN {
                u16::from_be_bytes([d[2], d[3]])
            } else {
                u16::from_le_bytes([d[2], d[3]])
            };
            let blended = blend_pair_rgb565_u32::<ALPHA>(bg as u32, fg_u16 as u32) as u16;
            let bytes = if BIG_ENDIAN {
                blended.to_be_bytes()
            } else {
                blended.to_le_bytes()
            };
            d[2] = bytes[0];
            d[3] = bytes[1];
        }
    }

    if let Some(&last_s) = src_tail.first()
        && last_s >= threshold
    {
        let bg = if BIG_ENDIAN {
            u16::from_be_bytes([dst_tail[0], dst_tail[1]])
        } else {
            u16::from_le_bytes([dst_tail[0], dst_tail[1]])
        };
        let blended = blend_pair_rgb565_u32::<ALPHA>(bg as u32, fg_u16 as u32) as u16;
        let bytes = if BIG_ENDIAN {
            blended.to_be_bytes()
        } else {
            blended.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Renders one `R8` row thresholded at `src[x] >= threshold` into an `RGB565` row as either a
/// branchless 2-color binary mask (`ThresholdMode::Binary`, 4 pixels per step via 4-entry pair
/// LUT) or a translucent SWAR overlay (`ThresholdMode::Overlay`, skipping background pairs with
/// zero writes). Pure `#![no_std]`, zero floats, zero `unsafe`, zero allocation.
pub fn r8_threshold_to_rgb565_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    threshold: u8,
    mode: ThresholdMode,
) {
    if width == 0 {
        return;
    }
    match mode {
        ThresholdMode::Binary { fg, bg } => {
            let pair_lut: [[u8; 4]; 4] = [
                [bg[0], bg[1], bg[0], bg[1]],
                [bg[0], bg[1], fg[0], fg[1]],
                [fg[0], fg[1], bg[0], bg[1]],
                [fg[0], fg[1], fg[0], fg[1]],
            ];
            let src = &src[..width];
            let dst = &mut dst[..width * 2];
            let (src_quads, src_rem) = src.as_chunks::<4>();
            let (dst_octs, dst_rem) = dst.as_chunks_mut::<8>();

            for (d8, s4) in dst_octs.iter_mut().zip(src_quads) {
                let m01 = (usize::from(s4[0] >= threshold) << 1) | usize::from(s4[1] >= threshold);
                let m23 = (usize::from(s4[2] >= threshold) << 1) | usize::from(s4[3] >= threshold);
                let q = d8.as_chunks_mut::<4>().0;
                q[0] = pair_lut[m01];
                q[1] = pair_lut[m23];
            }

            let (dst_px, _) = dst_rem.as_chunks_mut::<2>();
            for (d, &s) in dst_px.iter_mut().zip(src_rem) {
                *d = if s >= threshold { fg } else { bg };
            }
        }
        ThresholdMode::Overlay {
            color,
            alpha,
            order,
        } => match (order, alpha) {
            (Rgb565Order::Le, BlendAlpha::Quarter) => {
                r8_threshold_overlay_row_impl::<false, 0>(src, dst, width, threshold, color)
            }
            (Rgb565Order::Le, BlendAlpha::Half) => {
                r8_threshold_overlay_row_impl::<false, 1>(src, dst, width, threshold, color)
            }
            (Rgb565Order::Le, BlendAlpha::ThreeQuarters) => {
                r8_threshold_overlay_row_impl::<false, 2>(src, dst, width, threshold, color)
            }
            (Rgb565Order::Be, BlendAlpha::Quarter) => {
                r8_threshold_overlay_row_impl::<true, 0>(src, dst, width, threshold, color)
            }
            (Rgb565Order::Be, BlendAlpha::Half) => {
                r8_threshold_overlay_row_impl::<true, 1>(src, dst, width, threshold, color)
            }
            (Rgb565Order::Be, BlendAlpha::ThreeQuarters) => {
                r8_threshold_overlay_row_impl::<true, 2>(src, dst, width, threshold, color)
            }
        },
    }
}

/// Row-band helper: renders `R8 >= threshold` into an `RGB565` band (`ThresholdMode::Binary` or
/// `ThresholdMode::Overlay`) over rows `y_range` with exact N-core split parity. `dst_band` covers
/// only rows `y_range` (row `y` at `(y - y_range.start) * dst_stride`).
#[allow(clippy::too_many_arguments)]
pub fn r8_threshold_to_rgb565_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    threshold: u8,
    mode: ThresholdMode,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        r8_threshold_to_rgb565_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            threshold,
            mode,
        );
    }
}

/// Fixed-point 16.16 DDA horizontal resize row kernel for `R8` grayscale (`src_w -> dst_w`),
/// packing 4 output pixels per 32-bit store, zero floats, zero `unsafe`.
pub fn crop_scale_r8_row(
    src_row: &[u8],
    src_w: usize,
    dst_row: &mut [u8],
    dst_w: usize,
    x_init_q16: u32,
    x_step_q16: u32,
) {
    if src_w == 0 || dst_w == 0 {
        return;
    }
    let src_px = &src_row[..src_w];
    let (dst_quads, dst_tail) = dst_row[..dst_w].as_chunks_mut::<4>();
    let mut x_acc = x_init_q16;

    for d in dst_quads {
        let p0 = src_px[(x_acc >> 16) as usize];
        x_acc = x_acc.wrapping_add(x_step_q16);
        let p1 = src_px[(x_acc >> 16) as usize];
        x_acc = x_acc.wrapping_add(x_step_q16);
        let p2 = src_px[(x_acc >> 16) as usize];
        x_acc = x_acc.wrapping_add(x_step_q16);
        let p3 = src_px[(x_acc >> 16) as usize];
        x_acc = x_acc.wrapping_add(x_step_q16);
        *d = [p0, p1, p2, p3];
    }
    for d in dst_tail {
        *d = src_px[(x_acc >> 16) as usize];
        x_acc = x_acc.wrapping_add(x_step_q16);
    }
}

/// Row-band helper: 16.16 fixed-point DDA crop + zoom of an arbitrary [`CanvasRect`] `roi` from an
/// `R8` source (`src_w × src_h`, stride `src_stride`) into output `dst_w × dst_h` over **output**
/// rows `y_range`, with `copy_from_slice` row-duplication fast path on vertical zoom-in.
///
/// Clips `roi` cleanly against `(src_w, src_h)` (no-op if empty). Pure 32-bit integer arithmetic,
/// zero floats, zero 64-bit division, zero `unsafe`, zero allocation, exact N-core split parity.
#[allow(clippy::too_many_arguments)]
pub fn crop_scale_r8_band(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    roi: CanvasRect,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= dst_h,
        "y_range end {} exceeds dst_h {}",
        y_range.end,
        dst_h
    );
    let rx0 = roi.x.min(src_w);
    let ry0 = roi.y.min(src_h);
    let rx1 = roi.right().min(src_w);
    let ry1 = roi.bottom().min(src_h);
    let crop_w = rx1.saturating_sub(rx0);
    let crop_h = ry1.saturating_sub(ry0);
    if crop_w == 0 || crop_h == 0 || dst_w == 0 || dst_h == 0 || y_range.is_empty() {
        return;
    }
    assert!(crop_w <= 65535 && crop_h <= 65535 && dst_w <= 65535 && dst_h <= 65535);

    let (x_init, x_step) = dda_q16_params(crop_w, dst_w);
    let (y_init, y_step) = dda_q16_params(crop_h, dst_h);
    let start = y_range.start;
    let mut prev_sy: Option<usize> = None;

    for dy in y_range {
        let rel = dy - start;
        let sy = ry0 + (y_init.wrapping_add((dy as u32).wrapping_mul(y_step)) >> 16) as usize;
        if prev_sy == Some(sy) && rel > 0 {
            let (prev_part, cur_part) = dst_band.split_at_mut(rel * dst_stride);
            let prev_off = (rel - 1) * dst_stride;
            cur_part[..dst_w].copy_from_slice(&prev_part[prev_off..prev_off + dst_w]);
        } else {
            let s_row = &src[sy * src_stride + rx0..];
            let d_row = &mut dst_band[rel * dst_stride..];
            crop_scale_r8_row(s_row, crop_w, d_row, dst_w, x_init, x_step);
            prev_sy = Some(sy);
        }
    }
}

/// Row-band helper: 16.16 fixed-point DDA crop + zoom of an arbitrary [`CanvasRect`] `roi` from an
/// `RGB565` source (`src_w × src_h`, endian-agnostic for `RGBP` LE & `RGBR` BE) into output
/// `dst_w × dst_h` over **output** rows `y_range`, with `copy_from_slice` row-duplication fast
/// path and 2-pixel 32-bit SWAR stores.
///
/// Clips `roi` cleanly against `(src_w, src_h)` (no-op if empty). Zero floats, zero 64-bit
/// division, zero `unsafe`, zero allocation, exact N-core split parity.
#[allow(clippy::too_many_arguments)]
pub fn crop_scale_rgb565_band(
    src: &[u8],
    src_stride: usize,
    src_w: usize,
    src_h: usize,
    roi: CanvasRect,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= dst_h,
        "y_range end {} exceeds dst_h {}",
        y_range.end,
        dst_h
    );
    let rx0 = roi.x.min(src_w);
    let ry0 = roi.y.min(src_h);
    let rx1 = roi.right().min(src_w);
    let ry1 = roi.bottom().min(src_h);
    let crop_w = rx1.saturating_sub(rx0);
    let crop_h = ry1.saturating_sub(ry0);
    if crop_w == 0 || crop_h == 0 || dst_w == 0 || dst_h == 0 || y_range.is_empty() {
        return;
    }
    let src_roi = &src[ry0 * src_stride + rx0 * 2..];
    blit_scale_rgb565_band(
        src_roi, src_stride, crop_w, crop_h, dst_band, dst_stride, dst_w, dst_h, y_range,
    );
}

/// Styling options for composite fiducial overlays via [`draw_tag_overlay_rgb565`] and
/// [`Rgb565Canvas::tag_overlay`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TagOverlayStyle {
    /// Quad border stroke color and thickness (pixels, `>= 1`).
    pub quad_color: [u8; 2],
    pub quad_thickness: usize,
    /// Optional corner marker disc color and radius (drawn at all 4 corners).
    pub corner_color: Option<[u8; 2]>,
    pub corner_radius: usize,
    /// Optional distinct accent color for corner `0` (orientation indicator).
    pub corner0_color: Option<[u8; 2]>,
    /// Optional center reticle crosshair `(arm_len, gap, thickness, color)`.
    pub crosshair: Option<(usize, usize, usize, [u8; 2])>,
    /// Label pill badge styling (skipped when `label` is empty).
    pub badge: PillBadgeStyle,
}

impl TagOverlayStyle {
    /// High-contrast default fiducial overlay palette for `order` and text `scale`: bright green
    /// quad outline, cyan corner-0 orientation disc + white corners, amber center crosshair, and a
    /// translucent dark pill badge with white text.
    pub const fn default_for_order(order: Rgb565Order, scale: usize) -> Self {
        let s = if scale == 0 { 1 } else { scale };
        let green = order.rgb(32, 232, 96);
        let cyan = order.rgb(0, 224, 255);
        let amber = order.rgb(255, 192, 0);
        let white = order.rgb(255, 255, 255);
        let dark = order.rgb(12, 16, 24);
        Self {
            quad_color: green,
            quad_thickness: if s > 1 { 3 } else { 2 },
            corner_color: Some(white),
            corner_radius: if s > 1 { 4 } else { 3 },
            corner0_color: Some(cyan),
            crosshair: Some((6 * s, 2 * s, 1, amber)),
            badge: PillBadgeStyle::translucent(
                dark,
                BlendAlpha::ThreeQuarters,
                order,
                Some(green),
                white,
                s,
            ),
        }
    }
}

/// Draws a composite fiducial detection overlay on an `RGB565` framebuffer:
/// 1. Thick pre-clipped 4-corner quad outline (`draw_quad_outline_rgb565`)
/// 2. 4 corner marker discs (with optional distinct corner-0 orientation highlight)
/// 3. Optional center reticle crosshair at the integer quad centroid (`(sum + 2) >> 2`)
/// 4. Translucent/solid rounded pill badge for `label`, automatically positioned above (or below
///    if near the top edge) and clamped completely inside `(fb_width, fb_height)`
///
/// Pure integer, zero floats, zero 64-bit division, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_tag_overlay_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    corners: [(i32, i32); 4],
    label: &str,
    style: TagOverlayStyle,
) {
    if fb_width == 0 || fb_height == 0 {
        return;
    }

    // 1. Quad outline.
    draw_quad_outline_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        corners,
        style.quad_thickness,
        style.quad_color,
    );

    // 2. Corner marker discs (with optional orientation accent on corner 0).
    for (i, &(x, y)) in corners.iter().enumerate() {
        let col = if i == 0 {
            style.corner0_color.or(style.corner_color)
        } else {
            style.corner_color
        };
        if let Some(c) = col {
            draw_filled_disc_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x,
                y,
                style.corner_radius,
                c,
            );
        }
    }

    // 3. Centroid and optional center crosshair.
    let cx64 =
        (corners[0].0 as i64 + corners[1].0 as i64 + corners[2].0 as i64 + corners[3].0 as i64 + 2)
            >> 2;
    let cy64 =
        (corners[0].1 as i64 + corners[1].1 as i64 + corners[2].1 as i64 + corners[3].1 as i64 + 2)
            >> 2;
    let cx = cx64.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let cy = cy64.clamp(i32::MIN as i64, i32::MAX as i64) as i32;

    if let Some((arm_len, gap, thickness, color)) = style.crosshair {
        draw_crosshair_rgb565(
            dst, stride, fb_width, fb_height, cx, cy, arm_len, gap, thickness, true, color,
        );
    }

    // 4. Smartly clamped label pill badge (above quad if room, else below, clamped inside canvas).
    if !label.is_empty() && style.badge.scale > 0 {
        let (tw, th) = measure_text_px(label, style.badge.scale);
        let pill_w = tw.saturating_add(style.badge.pad_x.saturating_mul(2));
        let pill_h = th.saturating_add(style.badge.pad_y.saturating_mul(2));
        if pill_w > 0 && pill_h > 0 {
            let mut min_y = corners[0].1 as i64;
            let mut max_y = corners[0].1 as i64;
            for &(_, y) in &corners[1..] {
                let y64 = y as i64;
                if y64 < min_y {
                    min_y = y64;
                }
                if y64 > max_y {
                    max_y = y64;
                }
            }
            let max_bx = fb_width.saturating_sub(pill_w) as i64;
            let max_by = fb_height.saturating_sub(pill_h) as i64;
            let bx = (cx64 - (pill_w as i64) / 2).clamp(0, max_bx) as usize;
            let above_y = min_y - pill_h as i64 - 4;
            let by_raw = if above_y >= 0 { above_y } else { max_y + 4 };
            let by = by_raw.clamp(0, max_by) as usize;
            draw_pill_badge_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                bx,
                by,
                pill_w,
                pill_h,
                label,
                style.badge,
            );
        }
    }
}

/// Pure-integer scanline triangle fill (SWAR horizontal spans, pre-clipped to
/// `[0..fb_width, 0..fb_height]`, zero floats, zero 64-bit division, zero `unsafe`).
#[allow(clippy::too_many_arguments)]
fn fill_triangle_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    p0: (i64, i64),
    p1: (i64, i64),
    p2: (i64, i64),
    color: [u8; 2],
) {
    if fb_width == 0 || fb_height == 0 {
        return;
    }
    let mut v = [p0, p1, p2];
    if v[1].1 < v[0].1 {
        v.swap(0, 1);
    }
    if v[2].1 < v[1].1 {
        v.swap(1, 2);
    }
    if v[1].1 < v[0].1 {
        v.swap(0, 1);
    }
    let (v0, v1, v2) = (v[0], v[1], v[2]);
    let w_max = fb_width as i64 - 1;
    let h_max = fb_height as i64 - 1;
    if v2.1 < 0 || v0.1 > h_max {
        return;
    }

    let draw_scan = |dst: &mut [u8], y: i64, xa: i64, xb: i64| {
        if y < 0 || y > h_max {
            return;
        }
        let lo = xa.min(xb).max(0);
        let hi = xa.max(xb).min(w_max);
        if lo <= hi {
            let x0 = lo as usize;
            let row_off = (y as usize) * stride;
            fill_span_rgb565(
                &mut dst[row_off + x0 * 2..row_off + (hi as usize + 1) * 2],
                color,
                (x0 & 1) != 0,
            );
        }
    };

    let dy_total = v2.1 - v0.1;
    if dy_total == 0 {
        let min_x = v0.0.min(v1.0).min(v2.0);
        let max_x = v0.0.max(v1.0).max(v2.0);
        draw_scan(dst, v0.1, min_x, max_x);
        return;
    }

    let y_start = v0.1.max(0);
    let y_end = v2.1.min(h_max);
    let dy_top = v1.1 - v0.1;
    let dy_bot = v2.1 - v1.1;

    for y in y_start..=y_end {
        let x_long = v0.0 + mul_div_i64_32bit(v2.0 - v0.0, y - v0.1, dy_total);
        let x_short = if y < v1.1 && dy_top > 0 {
            v0.0 + mul_div_i64_32bit(v1.0 - v0.0, y - v0.1, dy_top)
        } else if dy_bot > 0 {
            v1.0 + mul_div_i64_32bit(v2.0 - v1.0, y - v1.1, dy_bot)
        } else {
            v1.0
        };
        draw_scan(dst, y, x_long, x_short);
    }
}

/// Draws a pre-clipped pure-integer arrow from signed `(x0, y0)` to `(x1, y1)` with shaft stroke
/// `thickness` (`>= 1`) and a filled triangular arrowhead of length `head_len` pixels.
///
/// Uses division-free [`isqrt_u64_nodiv`] and 32-bit [`mul_div_i64_32bit`] for direction vectors
/// and scanline arrowhead rasterization — zero floats, zero 64-bit division, zero `unsafe`, zero
/// allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_arrow_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: usize,
    head_len: usize,
    color: [u8; 2],
) {
    if thickness == 0 || fb_width == 0 || fb_height == 0 {
        return;
    }
    let dx = x1 as i64 - x0 as i64;
    let dy = y1 as i64 - y0 as i64;
    let ax = dx.unsigned_abs();
    let ay = dy.unsigned_abs();
    let len = isqrt_u64_nodiv(ax.saturating_mul(ax).saturating_add(ay.saturating_mul(ay)));
    if len == 0 || head_len == 0 {
        draw_thick_line_rgb565(
            dst, stride, fb_width, fb_height, x0, y0, x1, y1, thickness, color,
        );
        return;
    }

    let len64 = len as i64;
    let hl = (head_len as u32).min(len) as i64;
    // Half-width of arrowhead base (~0.5 * head_len, at least half shaft thickness + 1).
    let min_hw = ((thickness / 2) + 1) as i64;
    let hw = ((hl + 1) / 2).max(min_hw);

    let bx = x1 as i64 - mul_div_i64_32bit(dx, hl, len64);
    let by = y1 as i64 - mul_div_i64_32bit(dy, hl, len64);
    let px = mul_div_i64_32bit(-dy, hw, len64);
    let py = mul_div_i64_32bit(dx, hw, len64);

    let tip = (x1 as i64, y1 as i64);
    let left = (bx + px, by + py);
    let right = (bx - px, by - py);

    // Shaft stops at arrowhead base so thick strokes never protrude past the tip.
    let bx_i32 = bx.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let by_i32 = by.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    if len > hl as u32 {
        draw_thick_line_rgb565(
            dst, stride, fb_width, fb_height, x0, y0, bx_i32, by_i32, thickness, color,
        );
    }

    // Filled triangular arrowhead + crisp barb edges so tip pixels never drop.
    fill_triangle_rgb565(dst, stride, fb_width, fb_height, tip, left, right, color);
    let lx = left.0.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let ly = left.1.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let rx = right.0.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let ry = right.1.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    draw_line_rgb565(dst, stride, fb_width, fb_height, x1, y1, lx, ly, color);
    draw_line_rgb565(dst, stride, fb_width, fb_height, x1, y1, rx, ry, color);
}

/// Styling options for 6-DOF projected coordinate triad overlays via [`draw_axes_2d_rgb565`] and
/// [`Rgb565Canvas::axes_2d`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Axes2dStyle {
    pub x_color: [u8; 2],
    pub y_color: [u8; 2],
    pub z_color: [u8; 2],
    /// Optional origin pivot disc color.
    pub origin_color: Option<[u8; 2]>,
    /// Axis shaft thickness (`>= 1`).
    pub thickness: usize,
    /// Arrowhead length in pixels (`0` for plain lines).
    pub head_len: usize,
    /// Draws `"X"`, `"Y"`, `"Z"` glyphs beside each on-screen axis tip when `true`.
    pub show_labels: bool,
    /// Integer scale for `"X"`, `"Y"`, `"Z"` labels (`1` = 8×8).
    pub label_scale: usize,
}

impl Axes2dStyle {
    /// Standard RGB triad palette (`+X` red, `+Y` green, `+Z` blue, white origin dot) for `order`
    /// and label `scale`.
    pub const fn default_for_order(order: Rgb565Order, scale: usize) -> Self {
        let s = if scale == 0 { 1 } else { scale };
        Self {
            x_color: order.rgb(255, 64, 64),
            y_color: order.rgb(48, 240, 96),
            z_color: order.rgb(64, 160, 255),
            origin_color: Some(order.rgb(255, 255, 255)),
            thickness: if s > 1 { 3 } else { 2 },
            head_len: 6 * s,
            show_labels: true,
            label_scale: s,
        }
    }
}

/// Draws a projected 2D RGB coordinate triad (`+X`, `+Y`, `+Z` arrows + optional origin dot and
/// `"X"`/`"Y"`/`"Z"` tip labels) for 6-DOF fiducial/pose visualization, cleanly clipped to
/// `(fb_width, fb_height)`. Pure integer, zero floats, zero 64-bit division, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn draw_axes_2d_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    origin: (i32, i32),
    x_tip: (i32, i32),
    y_tip: (i32, i32),
    z_tip: (i32, i32),
    style: Axes2dStyle,
) {
    if fb_width == 0 || fb_height == 0 {
        return;
    }
    let axes = [
        (x_tip, style.x_color, "X"),
        (y_tip, style.y_color, "Y"),
        (z_tip, style.z_color, "Z"),
    ];
    for &(tip, color, _) in &axes {
        draw_arrow_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            origin.0,
            origin.1,
            tip.0,
            tip.1,
            style.thickness,
            style.head_len,
            color,
        );
    }
    if let Some(oc) = style.origin_color {
        let r = (style.thickness / 2) + 1;
        draw_filled_disc_rgb565(dst, stride, fb_width, fb_height, origin.0, origin.1, r, oc);
    }
    if style.show_labels && style.label_scale > 0 {
        let cell = 8usize.saturating_mul(style.label_scale) as i64;
        let max_lx = fb_width.saturating_sub(cell as usize) as i64;
        let max_ly = fb_height.saturating_sub(cell as usize) as i64;
        for &(tip, color, tag) in &axes {
            if tip.0 < 0 || tip.1 < 0 || tip.0 >= fb_width as i32 || tip.1 >= fb_height as i32 {
                continue;
            }
            let off_x = if tip.0 >= origin.0 { 3i64 } else { -(cell + 3) };
            let off_y = if tip.1 >= origin.1 { 3i64 } else { -(cell + 3) };
            let lx = (tip.0 as i64 + off_x).clamp(0, max_lx) as usize;
            let ly = (tip.1 as i64 + off_y).clamp(0, max_ly) as usize;
            draw_text_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                lx,
                ly,
                tag,
                style.label_scale,
                color,
                None,
            );
        }
    }
}

/// 32-bit SWAR `RGB888` (`[R, G, B]` packed) → full-range BT.601 `R8` luma
/// (`(77 * R + 150 * G + 29 * B + 128) >> 8`), 4 output pixels per 32-bit store, zero floats,
/// zero `unsafe`.
pub fn rgb888_to_r8_row(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width * 3];
    let dst = &mut dst[..width];

    let (src_quads, src_tail) = src.as_chunks::<12>();
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_quads.iter_mut().zip(src_quads) {
        let r01 = (s[0] as u32) | ((s[3] as u32) << 16);
        let g01 = (s[1] as u32) | ((s[4] as u32) << 16);
        let b01 = (s[2] as u32) | ((s[5] as u32) << 16);
        let y01 = r01
            .wrapping_mul(77)
            .wrapping_add(g01.wrapping_mul(150))
            .wrapping_add(b01.wrapping_mul(29))
            .wrapping_add(0x0080_0080);

        let r23 = (s[6] as u32) | ((s[9] as u32) << 16);
        let g23 = (s[7] as u32) | ((s[10] as u32) << 16);
        let b23 = (s[8] as u32) | ((s[11] as u32) << 16);
        let y23 = r23
            .wrapping_mul(77)
            .wrapping_add(g23.wrapping_mul(150))
            .wrapping_add(b23.wrapping_mul(29))
            .wrapping_add(0x0080_0080);

        *d = [
            (y01 >> 8) as u8,
            (y01 >> 24) as u8,
            (y23 >> 8) as u8,
            (y23 >> 24) as u8,
        ];
    }

    for (d, s) in dst_tail.iter_mut().zip(src_tail.as_chunks::<3>().0) {
        let y = (s[0] as u32 * 77 + s[1] as u32 * 150 + s[2] as u32 * 29 + 128) >> 8;
        *d = y as u8;
    }
}

/// Row-band helper: 32-bit SWAR `RGB888` → full-range BT.601 `R8` luma over rows `y_range`, exact
/// N-core split parity. `dst_band` covers only rows `y_range`.
pub fn rgb888_to_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb888_to_r8_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

fn rgb565_to_rgb888_row_impl<const BIG_ENDIAN: bool>(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width * 2];
    let dst = &mut dst[..width * 3];

    let (src_pairs, src_tail) = src.as_chunks::<4>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<6>();

    for (d, s) in dst_pairs.iter_mut().zip(src_pairs) {
        let raw = u32::from_le_bytes(*s);
        let w = if BIG_ENDIAN { swap_u16_pair(raw) } else { raw };
        let r_hi = (w >> 8) & 0x00F8_00F8;
        let r = r_hi | (r_hi >> 5);
        let g_hi = (w >> 3) & 0x00FC_00FC;
        let g = g_hi | (g_hi >> 6);
        let b_hi = (w << 3) & 0x00F8_00F8;
        let b = b_hi | (b_hi >> 5);
        *d = [
            r as u8,
            g as u8,
            b as u8,
            (r >> 16) as u8,
            (g >> 16) as u8,
            (b >> 16) as u8,
        ];
    }

    if dst_tail.len() >= 3 {
        let px = if BIG_ENDIAN {
            u16::from_be_bytes([src_tail[0], src_tail[1]])
        } else {
            u16::from_le_bytes([src_tail[0], src_tail[1]])
        };
        let r5 = ((px >> 11) & 0x1F) as u8;
        let g6 = ((px >> 5) & 0x3F) as u8;
        let b5 = (px & 0x1F) as u8;
        dst_tail[0] = (r5 << 3) | (r5 >> 2);
        dst_tail[1] = (g6 << 2) | (g6 >> 4);
        dst_tail[2] = (b5 << 3) | (b5 >> 2);
    }
}

/// 32-bit SWAR little-endian `RGB565` (`FourCc::RGBP`) → `RGB888` (`[R, G, B]`), 2 pixels per
/// `u32` load with exact bit-replicated 5→8 / 6→8 channel expansion (`0 → 0`, `max → 255`), zero
/// `unsafe`.
pub fn rgb565_le_to_rgb888_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb565_to_rgb888_row_impl::<false>(src, dst, width);
}

/// 32-bit SWAR big-endian `RGB565` (`FourCc::RGBR`, SPI LCD order) → `RGB888` (`[R, G, B]`), 2
/// pixels per `u32` load with exact bit-replicated 5→8 / 6→8 expansion, zero `unsafe`.
pub fn rgb565_be_to_rgb888_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb565_to_rgb888_row_impl::<true>(src, dst, width);
}

/// Row-band helper: little-endian `RGB565` → `RGB888` over rows `y_range`, exact N-core split
/// parity.
pub fn rgb565_le_to_rgb888_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb565_le_to_rgb888_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: big-endian `RGB565` → `RGB888` over rows `y_range`, exact N-core split parity.
pub fn rgb565_be_to_rgb888_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb565_be_to_rgb888_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Standard 4×4 ordered Bayer dither threshold matrix (`0..=15`).
const BAYER_4X4: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

#[inline(always)]
const fn pack_rgb565_dither_one(r: u8, g: u8, b: u8, d5: u8, d6: u8) -> u16 {
    let rq = r.saturating_add(d5) as u16;
    let gq = g.saturating_add(d6) as u16;
    let bq = b.saturating_add(d5) as u16;
    ((rq & 0xF8) << 8) | ((gq & 0xFC) << 3) | (bq >> 3)
}

fn rgb888_to_rgb565_dither_row_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    row_y: usize,
) {
    if width == 0 {
        return;
    }
    let src = &src[..width * 3];
    let dst = &mut dst[..width * 2];

    // Hoist the 4-column Bayer row offsets into registers (repeats every 4 pixels).
    let brow = BAYER_4X4[row_y & 3];
    let (d5_0, d6_0) = (brow[0] >> 1, brow[0] >> 2);
    let (d5_1, d6_1) = (brow[1] >> 1, brow[1] >> 2);
    let (d5_2, d6_2) = (brow[2] >> 1, brow[2] >> 2);
    let (d5_3, d6_3) = (brow[3] >> 1, brow[3] >> 2);

    let (src_quads, src_tail) = src.as_chunks::<12>();
    let (dst_octs, dst_tail) = dst.as_chunks_mut::<8>();

    for (d8, s12) in dst_octs.iter_mut().zip(src_quads) {
        let p0 = pack_rgb565_dither_one(s12[0], s12[1], s12[2], d5_0, d6_0) as u32;
        let p1 = pack_rgb565_dither_one(s12[3], s12[4], s12[5], d5_1, d6_1) as u32;
        let p2 = pack_rgb565_dither_one(s12[6], s12[7], s12[8], d5_2, d6_2) as u32;
        let p3 = pack_rgb565_dither_one(s12[9], s12[10], s12[11], d5_3, d6_3) as u32;

        let pair01 = p0 | (p1 << 16);
        let pair23 = p2 | (p3 << 16);
        let (w0, w1) = if BIG_ENDIAN {
            (swap_u16_pair(pair01), swap_u16_pair(pair23))
        } else {
            (pair01, pair23)
        };
        let q = d8.as_chunks_mut::<4>().0;
        q[0] = w0.to_le_bytes();
        q[1] = w1.to_le_bytes();
    }

    let (dst_px, _) = dst_tail.as_chunks_mut::<2>();
    for (i, (d, s)) in dst_px
        .iter_mut()
        .zip(src_tail.as_chunks::<3>().0)
        .enumerate()
    {
        let bv = brow[i];
        let px = pack_rgb565_dither_one(s[0], s[1], s[2], bv >> 1, bv >> 2);
        *d = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
    }
}

/// 4×4 ordered Bayer-dithered `RGB888` → little-endian `RGB565` (`FourCc::RGBP`), 4 pixels per
/// unrolled 32-bit SWAR step, eliminating 5-6-5 gradient banding with pure integer bit-ops
/// (0 noise at pure black/white, unbiased across all intermediate tones, zero `unsafe`).
pub fn rgb888_to_rgb565_le_dither_row(src: &[u8], dst: &mut [u8], width: usize, row_y: usize) {
    rgb888_to_rgb565_dither_row_impl::<false>(src, dst, width, row_y);
}

/// 4×4 ordered Bayer-dithered `RGB888` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order),
/// 4 pixels per unrolled 32-bit SWAR step, zero `unsafe`.
pub fn rgb888_to_rgb565_be_dither_row(src: &[u8], dst: &mut [u8], width: usize, row_y: usize) {
    rgb888_to_rgb565_dither_row_impl::<true>(src, dst, width, row_y);
}

/// Row-band helper: 4×4 ordered Bayer-dithered `RGB888` → little-endian `RGB565` over frame rows
/// `y_range`, with exact N-core split parity (`dst_band` covers only rows `y_range`).
pub fn rgb888_to_rgb565_le_dither_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb888_to_rgb565_le_dither_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            y,
        );
    }
}

/// Row-band helper: 4×4 ordered Bayer-dithered `RGB888` → big-endian `RGB565` (`FourCc::RGBR`)
/// over frame rows `y_range`, with exact N-core split parity.
pub fn rgb888_to_rgb565_be_dither_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb888_to_rgb565_be_dither_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            y,
        );
    }
}

fn rgba8888_to_rgb565_dither_row_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    row_y: usize,
) {
    if width == 0 {
        return;
    }
    let src = &src[..width * 4];
    let dst = &mut dst[..width * 2];

    let brow = BAYER_4X4[row_y & 3];
    let (d5_0, d6_0) = (brow[0] >> 1, brow[0] >> 2);
    let (d5_1, d6_1) = (brow[1] >> 1, brow[1] >> 2);
    let (d5_2, d6_2) = (brow[2] >> 1, brow[2] >> 2);
    let (d5_3, d6_3) = (brow[3] >> 1, brow[3] >> 2);

    let (src_quads, src_tail) = src.as_chunks::<16>();
    let (dst_octs, dst_tail) = dst.as_chunks_mut::<8>();

    for (d8, s16) in dst_octs.iter_mut().zip(src_quads) {
        let p0 = pack_rgb565_dither_one(s16[0], s16[1], s16[2], d5_0, d6_0) as u32;
        let p1 = pack_rgb565_dither_one(s16[4], s16[5], s16[6], d5_1, d6_1) as u32;
        let p2 = pack_rgb565_dither_one(s16[8], s16[9], s16[10], d5_2, d6_2) as u32;
        let p3 = pack_rgb565_dither_one(s16[12], s16[13], s16[14], d5_3, d6_3) as u32;

        let pair01 = p0 | (p1 << 16);
        let pair23 = p2 | (p3 << 16);
        let (w0, w1) = if BIG_ENDIAN {
            (swap_u16_pair(pair01), swap_u16_pair(pair23))
        } else {
            (pair01, pair23)
        };
        let q = d8.as_chunks_mut::<4>().0;
        q[0] = w0.to_le_bytes();
        q[1] = w1.to_le_bytes();
    }

    let (dst_px, _) = dst_tail.as_chunks_mut::<2>();
    for (i, (d, s)) in dst_px
        .iter_mut()
        .zip(src_tail.as_chunks::<4>().0)
        .enumerate()
    {
        let bv = brow[i];
        let px = pack_rgb565_dither_one(s[0], s[1], s[2], bv >> 1, bv >> 2);
        *d = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
    }
}

/// 4×4 ordered Bayer-dithered `RGBA8888` (`RGBA`/`XB24`) → little-endian `RGB565` (`FourCc::RGBP`),
/// 4 pixels per unrolled 32-bit SWAR step, zero `unsafe`.
pub fn rgba8888_to_rgb565_le_dither_row(src: &[u8], dst: &mut [u8], width: usize, row_y: usize) {
    rgba8888_to_rgb565_dither_row_impl::<false>(src, dst, width, row_y);
}

/// 4×4 ordered Bayer-dithered `RGBA8888` (`RGBA`/`XB24`) → big-endian `RGB565` (`FourCc::RGBR`,
/// SPI LCD wire order), 4 pixels per unrolled 32-bit SWAR step, zero `unsafe`.
pub fn rgba8888_to_rgb565_be_dither_row(src: &[u8], dst: &mut [u8], width: usize, row_y: usize) {
    rgba8888_to_rgb565_dither_row_impl::<true>(src, dst, width, row_y);
}

/// Row-band helper: 4×4 ordered Bayer-dithered `RGBA8888` → little-endian `RGB565` over frame rows
/// `y_range`, exact N-core split parity.
pub fn rgba8888_to_rgb565_le_dither_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgba8888_to_rgb565_le_dither_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            y,
        );
    }
}

/// Row-band helper: 4×4 ordered Bayer-dithered `RGBA8888` → big-endian `RGB565` (`FourCc::RGBR`)
/// over frame rows `y_range`, exact N-core split parity.
pub fn rgba8888_to_rgb565_be_dither_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgba8888_to_rgb565_be_dither_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            y,
        );
    }
}

fn yuv422_to_rgb565_and_r8_row_impl<const UYVY: bool, const BIG_ENDIAN: bool>(
    src: &[u8],
    dst_rgb565: &mut [u8],
    dst_r8: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let src_needed = width.div_ceil(2) * 4;
    let src = &src[..src_needed];
    let dst_rgb565 = &mut dst_rgb565[..width * 2];
    let dst_r8 = &mut dst_r8[..width];

    // Unrolled 4 pixels (2 YUV422 macropixels = 8 source bytes) -> two u32 RGB565 stores + one u32
    // R8 luma store, zero extra read pass.
    let quads = width / 4;
    let (src_octs, _) = src[..quads * 8].as_chunks::<8>();
    let (rgb_octs, _) = dst_rgb565[..quads * 8].as_chunks_mut::<8>();
    let (r8_quads, _) = dst_r8[..quads * 4].as_chunks_mut::<4>();

    for ((d_rgb, d_y), s) in rgb_octs.iter_mut().zip(r8_quads).zip(src_octs) {
        let (y0, u0, y1, v0, y2, u1, y3, v1) = if UYVY {
            (s[1], s[0], s[3], s[2], s[5], s[4], s[7], s[6])
        } else {
            (s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7])
        };
        *d_y = [y0, y1, y2, y3];

        let (dr0, dg0, db0) = bt601_chroma_deltas(u0, v0);
        let p0 = bt601_rgb565_one(y0, dr0, dg0, db0) as u32;
        let p1 = bt601_rgb565_one(y1, dr0, dg0, db0) as u32;
        let pair01 = p0 | (p1 << 16);

        let (dr1, dg1, db1) = bt601_chroma_deltas(u1, v1);
        let p2 = bt601_rgb565_one(y2, dr1, dg1, db1) as u32;
        let p3 = bt601_rgb565_one(y3, dr1, dg1, db1) as u32;
        let pair23 = p2 | (p3 << 16);

        let (w0, w1) = if BIG_ENDIAN {
            (swap_u16_pair(pair01), swap_u16_pair(pair23))
        } else {
            (pair01, pair23)
        };
        let q = d_rgb.as_chunks_mut::<4>().0;
        q[0] = w0.to_le_bytes();
        q[1] = w1.to_le_bytes();
    }

    let mut x = quads * 4;
    let mut soff = quads * 8;
    if width - x >= 2 {
        let (y0, u, y1, v) = if UYVY {
            (src[soff + 1], src[soff], src[soff + 3], src[soff + 2])
        } else {
            (src[soff], src[soff + 1], src[soff + 2], src[soff + 3])
        };
        dst_r8[x] = y0;
        dst_r8[x + 1] = y1;
        let (dr, dg, db) = bt601_chroma_deltas(u, v);
        let p0 = bt601_rgb565_one(y0, dr, dg, db) as u32;
        let p1 = bt601_rgb565_one(y1, dr, dg, db) as u32;
        let pair = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair)
        } else {
            pair
        };
        dst_rgb565[x * 2..x * 2 + 4].copy_from_slice(&packed.to_le_bytes());
        x += 2;
        soff += 4;
    }
    if x < width {
        let (y0, u, v) = if UYVY {
            (src[soff + 1], src[soff], src[soff + 2])
        } else {
            (src[soff], src[soff + 1], src[soff + 3])
        };
        dst_r8[x] = y0;
        let (dr, dg, db) = bt601_chroma_deltas(u, v);
        let p0 = bt601_rgb565_one(y0, dr, dg, db);
        let bytes = if BIG_ENDIAN {
            p0.to_be_bytes()
        } else {
            p0.to_le_bytes()
        };
        dst_rgb565[x * 2] = bytes[0];
        dst_rgb565[x * 2 + 1] = bytes[1];
    }
}

/// Fused 1-pass dual-output `YUYV` → little-endian `RGB565` (`FourCc::RGBP`) + `R8` luma row,
/// bit-exact with running [`yuyv_to_rgb565_le_row`] and [`yuyv_to_luma_row`] separately while
/// reading the source YUYV buffer only once. Pure integer, zero floats, zero `unsafe`.
pub fn yuyv_to_rgb565_le_and_r8_row(
    src: &[u8],
    dst_rgb565: &mut [u8],
    dst_r8: &mut [u8],
    width: usize,
) {
    yuv422_to_rgb565_and_r8_row_impl::<false, false>(src, dst_rgb565, dst_r8, width);
}

/// Fused 1-pass dual-output `YUYV` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD order) + `R8`
/// luma row, bit-exact with separate passes, zero extra source read, zero `unsafe`.
pub fn yuyv_to_rgb565_be_and_r8_row(
    src: &[u8],
    dst_rgb565: &mut [u8],
    dst_r8: &mut [u8],
    width: usize,
) {
    yuv422_to_rgb565_and_r8_row_impl::<false, true>(src, dst_rgb565, dst_r8, width);
}

/// Fused 1-pass dual-output `UYVY` → little-endian `RGB565` (`FourCc::RGBP`) + `R8` luma row,
/// bit-exact with running [`uyvy_to_rgb565_le_row`] and [`uyvy_to_luma_row`] separately while
/// reading the source UYVY buffer only once. Pure integer, zero floats, zero `unsafe`.
pub fn uyvy_to_rgb565_le_and_r8_row(
    src: &[u8],
    dst_rgb565: &mut [u8],
    dst_r8: &mut [u8],
    width: usize,
) {
    yuv422_to_rgb565_and_r8_row_impl::<true, false>(src, dst_rgb565, dst_r8, width);
}

/// Fused 1-pass dual-output `UYVY` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD order) + `R8`
/// luma row, bit-exact with separate passes, zero extra source read, zero `unsafe`.
pub fn uyvy_to_rgb565_be_and_r8_row(
    src: &[u8],
    dst_rgb565: &mut [u8],
    dst_r8: &mut [u8],
    width: usize,
) {
    yuv422_to_rgb565_and_r8_row_impl::<true, true>(src, dst_rgb565, dst_r8, width);
}

/// Row-band helper: fused 1-pass dual-output `YUYV` → little-endian `RGB565` + `R8` luma over
/// rows `y_range`, exact N-core split parity. Both destination bands cover only rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn yuyv_to_rgb565_le_and_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_rgb565_band: &mut [u8],
    dst_rgb565_stride: usize,
    dst_r8_band: &mut [u8],
    dst_r8_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let rel = y - start;
        yuyv_to_rgb565_le_and_r8_row(
            &src[y * src_stride..],
            &mut dst_rgb565_band[rel * dst_rgb565_stride..],
            &mut dst_r8_band[rel * dst_r8_stride..],
            width,
        );
    }
}

/// Row-band helper: fused 1-pass dual-output `YUYV` → big-endian `RGB565` (`FourCc::RGBR`) + `R8`
/// luma over rows `y_range`, exact N-core split parity.
#[allow(clippy::too_many_arguments)]
pub fn yuyv_to_rgb565_be_and_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_rgb565_band: &mut [u8],
    dst_rgb565_stride: usize,
    dst_r8_band: &mut [u8],
    dst_r8_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let rel = y - start;
        yuyv_to_rgb565_be_and_r8_row(
            &src[y * src_stride..],
            &mut dst_rgb565_band[rel * dst_rgb565_stride..],
            &mut dst_r8_band[rel * dst_r8_stride..],
            width,
        );
    }
}

/// Row-band helper: fused 1-pass dual-output `UYVY` → little-endian `RGB565` + `R8` luma over
/// rows `y_range`, exact N-core split parity. Both destination bands cover only rows `y_range`.
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_rgb565_le_and_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_rgb565_band: &mut [u8],
    dst_rgb565_stride: usize,
    dst_r8_band: &mut [u8],
    dst_r8_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let rel = y - start;
        uyvy_to_rgb565_le_and_r8_row(
            &src[y * src_stride..],
            &mut dst_rgb565_band[rel * dst_rgb565_stride..],
            &mut dst_r8_band[rel * dst_r8_stride..],
            width,
        );
    }
}

/// Row-band helper: fused 1-pass dual-output `UYVY` → big-endian `RGB565` (`FourCc::RGBR`) + `R8`
/// luma over rows `y_range`, exact N-core split parity.
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_rgb565_be_and_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_rgb565_band: &mut [u8],
    dst_rgb565_stride: usize,
    dst_r8_band: &mut [u8],
    dst_r8_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let rel = y - start;
        uyvy_to_rgb565_be_and_r8_row(
            &src[y * src_stride..],
            &mut dst_rgb565_band[rel * dst_rgb565_stride..],
            &mut dst_r8_band[rel * dst_r8_stride..],
            width,
        );
    }
}

/// Styling options for chart gridlines rendered by [`draw_grid_rgb565`] and
/// [`Rgb565Canvas::grid`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridStyle {
    pub color: [u8; 2],
    /// Number of horizontal divisions (draws `h_divisions - 1` evenly spaced interior horizontal
    /// gridlines; `<= 1` draws none).
    pub h_divisions: usize,
    /// Number of vertical divisions (draws `v_divisions - 1` evenly spaced interior vertical
    /// gridlines; `<= 1` draws none).
    pub v_divisions: usize,
    /// Lit dash/dot length in pixels (`1` = dotted, `2..=4` = dashed, `0` = no-op).
    pub dash_on: usize,
    /// Gap length in pixels between dashes (`0` = solid continuous gridlines).
    pub dash_off: usize,
}

impl GridStyle {
    /// Subtle dotted gridline preset (`1px` on, `2px` off).
    #[inline(always)]
    pub const fn dotted(color: [u8; 2], h_divisions: usize, v_divisions: usize) -> Self {
        Self {
            color,
            h_divisions,
            v_divisions,
            dash_on: 1,
            dash_off: 2,
        }
    }

    /// Clean dashed gridline preset (`3px` on, `3px` off).
    #[inline(always)]
    pub const fn dashed(color: [u8; 2], h_divisions: usize, v_divisions: usize) -> Self {
        Self {
            color,
            h_divisions,
            v_divisions,
            dash_on: 3,
            dash_off: 3,
        }
    }
}

/// Draws pre-clipped dotted, dashed, or solid interior horizontal and vertical chart gridlines
/// inside rectangle `(x, y, w, h)` for sparklines, histograms, and bar charts.
///
/// Pure 32-bit integer arithmetic (`scale_u32_to_range`), zero floats, zero 64-bit division,
/// zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_grid_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    style: GridStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end || style.dash_on == 0 {
        return;
    }
    let vis_w = x_end - x;
    let vis_h = y_end - y;
    let period = style.dash_on.saturating_add(style.dash_off);

    // Interior horizontal gridlines.
    if style.h_divisions > 1 {
        let div = style.h_divisions as u32;
        let h32 = h as u32;
        for i in 1..style.h_divisions {
            let gy = y.saturating_add(scale_u32_to_range(i as u32, 0, div, h32) as usize);
            if gy >= y_end {
                break;
            }
            if style.dash_off == 0 {
                draw_hline_rgb565(dst, stride, fb_width, fb_height, x, gy, vis_w, style.color);
            } else if style.dash_on == 1 {
                let row_off = gy * stride;
                let mut dx = 0usize;
                while dx < vis_w {
                    let o = row_off + (x + dx) * 2;
                    dst[o] = style.color[0];
                    dst[o + 1] = style.color[1];
                    dx = dx.saturating_add(period);
                }
            } else {
                let mut dx = 0usize;
                while dx < vis_w {
                    let len = style.dash_on.min(vis_w - dx);
                    draw_hline_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        x + dx,
                        gy,
                        len,
                        style.color,
                    );
                    dx = dx.saturating_add(period);
                }
            }
        }
    }

    // Interior vertical gridlines.
    if style.v_divisions > 1 {
        let div = style.v_divisions as u32;
        let w32 = w as u32;
        for i in 1..style.v_divisions {
            let gx = x.saturating_add(scale_u32_to_range(i as u32, 0, div, w32) as usize);
            if gx >= x_end {
                break;
            }
            if style.dash_off == 0 {
                draw_vline_rgb565(dst, stride, fb_width, fb_height, gx, y, vis_h, style.color);
            } else if style.dash_on == 1 {
                let x_byte = gx * 2;
                let mut dy = 0usize;
                while dy < vis_h {
                    let o = (y + dy) * stride + x_byte;
                    dst[o] = style.color[0];
                    dst[o + 1] = style.color[1];
                    dy = dy.saturating_add(period);
                }
            } else {
                let mut dy = 0usize;
                while dy < vis_h {
                    let len = style.dash_on.min(vis_h - dy);
                    draw_vline_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        gx,
                        y + dy,
                        len,
                        style.color,
                    );
                    dy = dy.saturating_add(period);
                }
            }
        }
    }
}

/// Styling options for key-value telemetry rows rendered by [`draw_kv_row_rgb565`] and
/// [`Rgb565Canvas::kv_row`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KvRowStyle {
    /// Optional row background fill (cleared before drawing label and value).
    pub bg: Option<[u8; 2]>,
    pub label_fg: [u8; 2],
    pub value_fg: [u8; 2],
    /// Integer scale for both label and value text (`1` = 8×8, `2` = 16×16).
    pub scale: usize,
    /// Horizontal inner padding on left and right edges of the row rect.
    pub pad_x: usize,
}

impl KvRowStyle {
    /// Clean dashboard default palette (muted slate label, crisp white value) for `order` and
    /// `scale`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order, scale: usize) -> Self {
        let s = if scale == 0 { 1 } else { scale };
        Self {
            bg: None,
            label_fg: order.rgb(160, 176, 196),
            value_fg: order.rgb(255, 255, 255),
            scale: s,
            pad_x: 2 * s,
        }
    }
}

/// Draws a unified-dashboard key-value row inside `(x, y, w, h)`: left-aligned `label` and
/// right-aligned `value`, vertically centered and strictly clipped inside the row rectangle
/// (long labels never collide with or overwrite the right-aligned value).
///
/// Pure integer, zero floats, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_kv_row_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    label: &str,
    value: &str,
    style: KvRowStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }
    if let Some(bg) = style.bg {
        fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, w, h, bg);
    }
    if style.scale == 0 {
        return;
    }

    let inner_x = x.saturating_add(style.pad_x);
    let inner_x_end = x.saturating_add(w.saturating_sub(style.pad_x)).min(x_end);
    if inner_x >= inner_x_end {
        return;
    }
    let inner_w = inner_x_end - inner_x;

    let (vw, vh) = measure_text_px(value, style.scale);
    let (_, lh) = measure_text_px(label, style.scale);
    let val_x = if vw <= inner_w {
        inner_x_end - vw
    } else {
        inner_x
    };

    if !label.is_empty() {
        let label_limit_x = if value.is_empty() {
            inner_x_end
        } else {
            val_x.saturating_sub(2)
        };
        if inner_x < label_limit_x {
            let ly = y.saturating_add(h.saturating_sub(lh) / 2);
            draw_text_rgb565(
                dst,
                stride,
                label_limit_x,
                y_end,
                inner_x,
                ly,
                label,
                style.scale,
                style.label_fg,
                None,
            );
        }
    }

    if !value.is_empty() {
        let vy = y.saturating_add(h.saturating_sub(vh) / 2);
        draw_text_rgb565(
            dst,
            stride,
            inner_x_end,
            y_end,
            val_x,
            vy,
            value,
            style.scale,
            style.value_fg,
            None,
        );
    }
}

/// Styling options for 1-line dashboard meter rows rendered by [`draw_meter_row_rgb565`] and
/// [`Rgb565Canvas::meter_row`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeterRowStyle {
    /// Optional row background fill.
    pub bg: Option<[u8; 2]>,
    pub label_fg: [u8; 2],
    pub value_fg: [u8; 2],
    pub border: [u8; 2],
    /// Default bar fill color when below `warn_threshold` / `crit_threshold`.
    pub fill: [u8; 2],
    pub track: [u8; 2],
    /// Optional warning threshold `(threshold_value, color)` applied when `value >= threshold`.
    pub warn_threshold: Option<(u32, [u8; 2])>,
    /// Optional critical threshold `(threshold_value, color)` taking precedence over warning.
    pub crit_threshold: Option<(u32, [u8; 2])>,
    /// Integer text scale (`1` = 8×8, `2` = 16×16).
    pub scale: usize,
    /// Reserved pixel width for `label` (`0` = auto-measure from `label`). Pass a fixed width
    /// across stacked rows so all horizontal bars align cleanly.
    pub label_w: usize,
    /// Reserved pixel width for `value_text` (`0` = auto-measure from `value_text`).
    pub value_w: usize,
    /// Pixel gap between label, bar, and value columns.
    pub col_gap: usize,
}

impl MeterRowStyle {
    /// Crisp dashboard default palette (green fill, slate track, white value) for `order` and
    /// `scale`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order, scale: usize) -> Self {
        let s = if scale == 0 { 1 } else { scale };
        Self {
            bg: None,
            label_fg: order.rgb(160, 176, 196),
            value_fg: order.rgb(255, 255, 255),
            border: order.rgb(88, 102, 120),
            fill: order.rgb(32, 224, 112),
            track: order.rgb(24, 30, 40),
            warn_threshold: None,
            crit_threshold: None,
            scale: s,
            label_w: 0,
            value_w: 0,
            col_gap: 4 * s,
        }
    }
}

/// Draws a 1-line dashboard telemetry meter row inside `(x, y, w, h)`:
/// `[ left label | proportional horizontal progress bar w/ threshold coloring | right value text ]`
///
/// - Automatically switches bar color to `crit_threshold` or `warn_threshold` when `value` meets
///   or exceeds the threshold.
/// - Zero floats, zero 64-bit division, zero `unsafe`, zero allocation, cleanly clipped to the row
///   and framebuffer bounds.
#[allow(clippy::too_many_arguments)]
pub fn draw_meter_row_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    label: &str,
    value: u32,
    max_value: u32,
    value_text: &str,
    style: MeterRowStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }
    if let Some(bg) = style.bg {
        fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, w, h, bg);
    }

    let (lw_meas, lh) = measure_text_px(label, style.scale);
    let (vw_meas, vh) = measure_text_px(value_text, style.scale);
    let label_col = if style.label_w > 0 {
        style.label_w
    } else {
        lw_meas
    };
    let value_col = if style.value_w > 0 {
        style.value_w
    } else {
        vw_meas
    };

    // 1. Left-aligned label.
    if !label.is_empty() && style.scale > 0 && label_col > 0 {
        let clip_x = x.saturating_add(label_col).min(x_end);
        let ly = y.saturating_add(h.saturating_sub(lh) / 2);
        draw_text_rgb565(
            dst,
            stride,
            clip_x,
            y_end,
            x,
            ly,
            label,
            style.scale,
            style.label_fg,
            None,
        );
    }

    // 2. Right-aligned value text.
    let val_start = x.saturating_add(w.saturating_sub(value_col));
    if !value_text.is_empty() && style.scale > 0 && value_col > 0 {
        let vx = if vw_meas <= value_col {
            x.saturating_add(w).saturating_sub(vw_meas)
        } else {
            val_start
        };
        let vy = y.saturating_add(h.saturating_sub(vh) / 2);
        draw_text_rgb565(
            dst,
            stride,
            x_end,
            y_end,
            vx,
            vy,
            value_text,
            style.scale,
            style.value_fg,
            None,
        );
    }

    // 3. Proportional middle bar with optional warn/crit threshold coloring.
    let bar_x = if label_col > 0 {
        x.saturating_add(label_col).saturating_add(style.col_gap)
    } else {
        x
    };
    let bar_right = if value_col > 0 {
        val_start.saturating_sub(style.col_gap)
    } else {
        x.saturating_add(w)
    };
    if bar_right > bar_x {
        let bar_w = bar_right - bar_x;
        let text_h = lh.max(vh).max(6);
        let bar_h = h.min(text_h);
        let bar_y = y.saturating_add(h.saturating_sub(bar_h) / 2);

        let mut bar_fill = style.fill;
        if let Some((wt, wc)) = style.warn_threshold
            && value >= wt
        {
            bar_fill = wc;
        }
        if let Some((ct, cc)) = style.crit_threshold
            && value >= ct
        {
            bar_fill = cc;
        }

        draw_progress_bar_rgb565(
            dst,
            stride,
            x_end,
            y_end,
            bar_x,
            bar_y,
            bar_w,
            bar_h,
            value,
            max_value,
            style.border,
            bar_fill,
            style.track,
        );
    }
}

/// Styling options for responsive dashboard card containers rendered by [`draw_card_rgb565`] and
/// [`Rgb565Canvas::card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardStyle {
    /// Card body background fill.
    pub bg: [u8; 2],
    /// 1-pixel crisp rounded outer border.
    pub border: [u8; 2],
    /// Optional top title-strip backdrop fill (follows top rounded corners cleanly).
    pub header_bg: Option<[u8; 2]>,
    /// Optional 1-pixel horizontal divider line between the title strip and card body.
    pub divider: Option<[u8; 2]>,
    /// Title text color.
    pub title_fg: [u8; 2],
    /// Corner radius in pixels (automatically clamped to card dimensions).
    pub radius: usize,
    /// Integer scale for the title text (`1` = 8×8, `2` = 16×16).
    pub title_scale: usize,
    /// Inner content padding in pixels.
    pub pad: usize,
}

impl CardStyle {
    /// Sleek dark-slate dashboard card preset for `order` and `scale`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order, scale: usize) -> Self {
        let s = if scale == 0 { 1 } else { scale };
        Self {
            bg: order.rgb(18, 24, 34),
            border: order.rgb(64, 82, 108),
            header_bg: Some(order.rgb(26, 36, 52)),
            divider: Some(order.rgb(52, 68, 92)),
            title_fg: order.rgb(228, 236, 248),
            radius: 5 * s,
            title_scale: s,
            pad: 5 * s,
        }
    }
}

/// Draws a responsive rounded HUD card container `(x, y, w, h)` with rounded fill, 1px rounded
/// border, top title strip (`title`), optional right-aligned status pill (`status`), and optional
/// header divider line, returning the inner content [`CanvasRect`] ready for
/// [`Rgb565Canvas::sub_canvas`].
///
/// Pure integer, zero floats, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_card_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    title: &str,
    status: Option<(&str, PillBadgeStyle)>,
    style: CardStyle,
) -> CanvasRect {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return CanvasRect::new(x, y, 0, 0);
    }

    let r = style.radius.min((w - 1) / 2).min((h - 1) / 2);
    fill_rounded_rect_rgb565(dst, stride, fb_width, fb_height, x, y, w, h, r, style.bg);

    let th = if !title.is_empty() && style.title_scale > 0 {
        measure_text_px(title, style.title_scale).1
    } else {
        0
    };
    let (sw, sh) = if let Some((st, sb)) = status {
        let (tw, sth) = measure_text_px(st, sb.scale);
        (
            tw.saturating_add(sb.pad_x.saturating_mul(2)),
            sth.saturating_add(sb.pad_y.saturating_mul(2)),
        )
    } else {
        (0, 0)
    };

    let pad_h = style.pad.max(2);
    let header_h = if th == 0 && sh == 0 {
        0
    } else {
        th.max(sh)
            .saturating_add(pad_h)
            .max(r + 2)
            .min(h.saturating_sub(2))
    };

    // Optional tinted header strip clipped strictly inside the top rounded contour.
    if header_h > 0
        && let Some(hbg) = style.header_bg
    {
        let top_cap = r.min(header_h);
        for py in 0..top_cap {
            let inset = rounded_corner_inset(r, py);
            draw_hline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x + inset,
                y + py,
                w - 2 * inset,
                hbg,
            );
        }
        if header_h > top_cap {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                x,
                y + top_cap,
                w,
                header_h - top_cap,
                hbg,
            );
        }
    }

    // Optional horizontal divider separating header from body.
    let mut has_divider = false;
    if header_h > 0
        && header_h < h.saturating_sub(1)
        && let Some(div_col) = style.divider
    {
        draw_hline_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x + 1,
            y + header_h,
            w.saturating_sub(2),
            div_col,
        );
        has_divider = true;
    }

    // 1px rounded outer border drawn cleanly on top of body and header strip.
    draw_rounded_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        r,
        style.border,
    );

    // Header contents: right-aligned optional status pill + left-aligned clipped title.
    if header_h > 0 {
        let hx = x.saturating_add(pad_h);
        let hx_end = x.saturating_add(w.saturating_sub(pad_h)).min(x_end);
        let hy_end = y.saturating_add(header_h).min(y_end);

        let mut title_clip_x = hx_end;
        if let Some((st, sb)) = status
            && sw > 0
            && sh > 0
            && hx < hx_end
        {
            let px = hx_end.saturating_sub(sw).max(hx);
            let py = y.saturating_add(header_h.saturating_sub(sh) / 2);
            draw_pill_badge_rgb565(dst, stride, hx_end, hy_end, px, py, sw, sh, st, sb);
            title_clip_x = px.saturating_sub(4);
        }

        if !title.is_empty() && style.title_scale > 0 && hx < title_clip_x {
            let ty = y.saturating_add(header_h.saturating_sub(th) / 2);
            draw_text_rgb565(
                dst,
                stride,
                title_clip_x,
                hy_end,
                hx,
                ty,
                title,
                style.title_scale,
                style.title_fg,
                None,
            );
        }
    }

    // Return exact inner content rectangle strictly inside the 1px border & below the header.
    let inset_x = style.pad.max(1);
    let top_off = if header_h > 0 {
        header_h
            .saturating_add(usize::from(has_divider))
            .saturating_add(style.pad.max(1))
    } else {
        style.pad.max(1)
    };
    let bot_off = style.pad.max(1);
    let cw = w.saturating_sub(inset_x.saturating_mul(2));
    let ch = h.saturating_sub(top_off.saturating_add(bot_off));
    CanvasRect::new(x.saturating_add(inset_x), y.saturating_add(top_off), cw, ch)
}

#[inline(always)]
fn blit_colorkey_pair(s: &[u8; 4], d: &mut [u8; 4], diff: u32) {
    if diff == 0 {
        return;
    }
    let p0_nz = (diff & 0xFFFF) != 0;
    let p1_nz = (diff >> 16) != 0;
    if p0_nz && p1_nz {
        *d = *s;
    } else if p0_nz {
        d[0] = s[0];
        d[1] = s[1];
    } else {
        d[2] = s[2];
        d[3] = s[3];
    }
}

/// SWAR transparent color-key `RGB565` row blitter (4 pixels per step fast-skip / 2 pixels per
/// 32-bit write, zero destination reads, zero `unsafe`).
///
/// Copies every pixel in `src[..width * 2]` whose 2-byte value != `key` into `dst[..width * 2]`.
/// Endianness-agnostic: works identically for LE (`RGBP`) and BE (`RGBR`) buffers.
pub fn blit_rgb565_colorkey_row(src: &[u8], dst: &mut [u8], width: usize, key: [u8; 2]) {
    if width == 0 {
        return;
    }
    let bytes = width * 2;
    let src = &src[..bytes];
    let dst = &mut dst[..bytes];
    let key_pair = u32::from_le_bytes([key[0], key[1], key[0], key[1]]);

    let (src_octs, src_rem) = src.as_chunks::<8>();
    let (dst_octs, dst_rem) = dst.as_chunks_mut::<8>();
    for (d8, s8) in dst_octs.iter_mut().zip(src_octs) {
        let sq = s8.as_chunks::<4>().0;
        let d0 = u32::from_le_bytes(sq[0]) ^ key_pair;
        let d1 = u32::from_le_bytes(sq[1]) ^ key_pair;
        if (d0 | d1) == 0 {
            continue;
        }
        let dq = d8.as_chunks_mut::<4>().0;
        blit_colorkey_pair(&sq[0], &mut dq[0], d0);
        blit_colorkey_pair(&sq[1], &mut dq[1], d1);
    }

    let (src_pairs, src_tail) = src_rem.as_chunks::<4>();
    let (dst_pairs, dst_tail) = dst_rem.as_chunks_mut::<4>();
    for (d4, s4) in dst_pairs.iter_mut().zip(src_pairs) {
        let diff = u32::from_le_bytes(*s4) ^ key_pair;
        blit_colorkey_pair(s4, d4, diff);
    }

    if src_tail.len() >= 2 && (src_tail[0] != key[0] || src_tail[1] != key[1]) {
        dst_tail[0] = src_tail[0];
        dst_tail[1] = src_tail[1];
    }
}

/// Row-band helper: SWAR transparent color-key `RGB565` sprite/icon blitter over rows `y_range`
/// with exact N-core split parity.
///
/// `src` is the full sprite buffer (`src_stride >= width * 2`); `dst_band` starts at the target
/// origin for `y_range.start` (row `y` at `(y - y_range.start) * dst_stride`, requiring only
/// `(y_range.len() - 1) * dst_stride + width * 2` bytes). Endianness-agnostic.
#[allow(clippy::too_many_arguments)]
pub fn blit_rgb565_colorkey_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    key: [u8; 2],
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        blit_rgb565_colorkey_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            key,
        );
    }
}

/// Clipped SWAR transparent color-key `RGB565` sprite/icon blitter into a framebuffer at
/// `(dst_x, dst_y)`, clipped cleanly to `(fb_width, fb_height)`. Endianness-agnostic.
#[allow(clippy::too_many_arguments)]
pub fn blit_rgb565_colorkey_rect(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    fb_width: usize,
    fb_height: usize,
    dst_x: usize,
    dst_y: usize,
    w: usize,
    h: usize,
    key: [u8; 2],
) {
    let x_end = dst_x.saturating_add(w).min(fb_width);
    let y_end = dst_y.saturating_add(h).min(fb_height);
    if dst_x >= x_end || dst_y >= y_end {
        return;
    }
    let copy_w = x_end - dst_x;
    let copy_h = y_end - dst_y;
    let dx_byte = dst_x * 2;
    blit_rgb565_colorkey_band(
        src,
        src_stride,
        &mut dst[dst_y * dst_stride + dx_byte..],
        dst_stride,
        copy_w,
        key,
        0..copy_h,
    );
}

#[inline(always)]
fn blend_one_rgb565<const BIG_ENDIAN: bool, const ALPHA: u8>(
    src_px: [u8; 2],
    dst_px: [u8; 2],
) -> [u8; 2] {
    let fg = if BIG_ENDIAN {
        u16::from_be_bytes(src_px)
    } else {
        u16::from_le_bytes(src_px)
    };
    let bg = if BIG_ENDIAN {
        u16::from_be_bytes(dst_px)
    } else {
        u16::from_le_bytes(dst_px)
    };
    let out = blend_pair_rgb565_u32::<ALPHA>(bg as u32, fg as u32) as u16;
    if BIG_ENDIAN {
        out.to_be_bytes()
    } else {
        out.to_le_bytes()
    }
}

#[inline(always)]
fn blend_pair_bytes_rgb565<const BIG_ENDIAN: bool, const ALPHA: u8>(s: &[u8; 4], d: &mut [u8; 4]) {
    let s_raw = u32::from_le_bytes(*s);
    let d_raw = u32::from_le_bytes(*d);
    let fg_le = if BIG_ENDIAN {
        swap_u16_pair(s_raw)
    } else {
        s_raw
    };
    let bg_le = if BIG_ENDIAN {
        swap_u16_pair(d_raw)
    } else {
        d_raw
    };
    let out_le = blend_pair_rgb565_u32::<ALPHA>(bg_le, fg_le);
    let out = if BIG_ENDIAN {
        swap_u16_pair(out_le)
    } else {
        out_le
    };
    *d = out.to_le_bytes();
}

fn blit_rgb565_alpha_row_solid_impl<const BIG_ENDIAN: bool, const ALPHA: u8>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let bytes = width * 2;
    let src = &src[..bytes];
    let dst = &mut dst[..bytes];

    // 4 pixels per step: two 32-bit SWAR channel-masked RGB565 blends.
    let (src_octs, src_rem) = src.as_chunks::<8>();
    let (dst_octs, dst_rem) = dst.as_chunks_mut::<8>();
    for (d8, s8) in dst_octs.iter_mut().zip(src_octs) {
        let sq = s8.as_chunks::<4>().0;
        let dq = d8.as_chunks_mut::<4>().0;
        blend_pair_bytes_rgb565::<BIG_ENDIAN, ALPHA>(&sq[0], &mut dq[0]);
        blend_pair_bytes_rgb565::<BIG_ENDIAN, ALPHA>(&sq[1], &mut dq[1]);
    }

    let (src_pairs, src_tail) = src_rem.as_chunks::<4>();
    let (dst_pairs, dst_tail) = dst_rem.as_chunks_mut::<4>();
    for (d4, s4) in dst_pairs.iter_mut().zip(src_pairs) {
        blend_pair_bytes_rgb565::<BIG_ENDIAN, ALPHA>(s4, d4);
    }

    if src_tail.len() >= 2 {
        let out = blend_one_rgb565::<BIG_ENDIAN, ALPHA>(
            [src_tail[0], src_tail[1]],
            [dst_tail[0], dst_tail[1]],
        );
        dst_tail[0] = out[0];
        dst_tail[1] = out[1];
    }
}

#[inline(always)]
fn blend_key_pair_rgb565<const BIG_ENDIAN: bool, const ALPHA: u8>(
    s: &[u8; 4],
    d: &mut [u8; 4],
    diff: u32,
) {
    if diff == 0 {
        return;
    }
    let p0_nz = (diff & 0xFFFF) != 0;
    let p1_nz = (diff >> 16) != 0;
    if p0_nz && p1_nz {
        blend_pair_bytes_rgb565::<BIG_ENDIAN, ALPHA>(s, d);
    } else if p0_nz {
        let out = blend_one_rgb565::<BIG_ENDIAN, ALPHA>([s[0], s[1]], [d[0], d[1]]);
        d[0] = out[0];
        d[1] = out[1];
    } else {
        let out = blend_one_rgb565::<BIG_ENDIAN, ALPHA>([s[2], s[3]], [d[2], d[3]]);
        d[2] = out[0];
        d[3] = out[1];
    }
}

fn blit_rgb565_alpha_row_key_impl<const BIG_ENDIAN: bool, const ALPHA: u8>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    key: [u8; 2],
) {
    if width == 0 {
        return;
    }
    let bytes = width * 2;
    let src = &src[..bytes];
    let dst = &mut dst[..bytes];
    let key_pair = u32::from_le_bytes([key[0], key[1], key[0], key[1]]);

    let (src_octs, src_rem) = src.as_chunks::<8>();
    let (dst_octs, dst_rem) = dst.as_chunks_mut::<8>();
    for (d8, s8) in dst_octs.iter_mut().zip(src_octs) {
        let sq = s8.as_chunks::<4>().0;
        let d0 = u32::from_le_bytes(sq[0]) ^ key_pair;
        let d1 = u32::from_le_bytes(sq[1]) ^ key_pair;
        if (d0 | d1) == 0 {
            continue;
        }
        let dq = d8.as_chunks_mut::<4>().0;
        blend_key_pair_rgb565::<BIG_ENDIAN, ALPHA>(&sq[0], &mut dq[0], d0);
        blend_key_pair_rgb565::<BIG_ENDIAN, ALPHA>(&sq[1], &mut dq[1], d1);
    }

    let (src_pairs, src_tail) = src_rem.as_chunks::<4>();
    let (dst_pairs, dst_tail) = dst_rem.as_chunks_mut::<4>();
    for (d4, s4) in dst_pairs.iter_mut().zip(src_pairs) {
        let diff = u32::from_le_bytes(*s4) ^ key_pair;
        blend_key_pair_rgb565::<BIG_ENDIAN, ALPHA>(s4, d4, diff);
    }

    if src_tail.len() >= 2 && (src_tail[0] != key[0] || src_tail[1] != key[1]) {
        let out = blend_one_rgb565::<BIG_ENDIAN, ALPHA>(
            [src_tail[0], src_tail[1]],
            [dst_tail[0], dst_tail[1]],
        );
        dst_tail[0] = out[0];
        dst_tail[1] = out[1];
    }
}

/// Bit-parallel SWAR translucent (`25%` / `50%` / `75%`) `RGB565` sprite/icon row blitter
/// (4 pixels per step, zero unpack-to-`u8`, zero multiplies, zero `unsafe`).
///
/// When `key` is `Some(k)`, source pixels matching `k` are skipped (zero destination reads/writes
/// for transparent spans); when `key` is `None`, all `width` pixels are blended branchlessly.
pub fn blit_rgb565_alpha_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    alpha: BlendAlpha,
    order: Rgb565Order,
    key: Option<[u8; 2]>,
) {
    match (key, order, alpha) {
        (None, Rgb565Order::Le, BlendAlpha::Quarter) => {
            blit_rgb565_alpha_row_solid_impl::<false, 0>(src, dst, width)
        }
        (None, Rgb565Order::Le, BlendAlpha::Half) => {
            blit_rgb565_alpha_row_solid_impl::<false, 1>(src, dst, width)
        }
        (None, Rgb565Order::Le, BlendAlpha::ThreeQuarters) => {
            blit_rgb565_alpha_row_solid_impl::<false, 2>(src, dst, width)
        }
        (None, Rgb565Order::Be, BlendAlpha::Quarter) => {
            blit_rgb565_alpha_row_solid_impl::<true, 0>(src, dst, width)
        }
        (None, Rgb565Order::Be, BlendAlpha::Half) => {
            blit_rgb565_alpha_row_solid_impl::<true, 1>(src, dst, width)
        }
        (None, Rgb565Order::Be, BlendAlpha::ThreeQuarters) => {
            blit_rgb565_alpha_row_solid_impl::<true, 2>(src, dst, width)
        }
        (Some(k), Rgb565Order::Le, BlendAlpha::Quarter) => {
            blit_rgb565_alpha_row_key_impl::<false, 0>(src, dst, width, k)
        }
        (Some(k), Rgb565Order::Le, BlendAlpha::Half) => {
            blit_rgb565_alpha_row_key_impl::<false, 1>(src, dst, width, k)
        }
        (Some(k), Rgb565Order::Le, BlendAlpha::ThreeQuarters) => {
            blit_rgb565_alpha_row_key_impl::<false, 2>(src, dst, width, k)
        }
        (Some(k), Rgb565Order::Be, BlendAlpha::Quarter) => {
            blit_rgb565_alpha_row_key_impl::<true, 0>(src, dst, width, k)
        }
        (Some(k), Rgb565Order::Be, BlendAlpha::Half) => {
            blit_rgb565_alpha_row_key_impl::<true, 1>(src, dst, width, k)
        }
        (Some(k), Rgb565Order::Be, BlendAlpha::ThreeQuarters) => {
            blit_rgb565_alpha_row_key_impl::<true, 2>(src, dst, width, k)
        }
    }
}

/// Row-band helper: bit-parallel SWAR translucent (`25%` / `50%` / `75%`) `RGB565` sprite/icon
/// blitter over rows `y_range` with optional transparent `key` and exact N-core split parity.
///
/// `src` is the full sprite buffer (`src_stride >= width * 2`); `dst_band` starts at the target
/// origin for `y_range.start` (row `y` at `(y - y_range.start) * dst_stride`).
#[allow(clippy::too_many_arguments)]
pub fn blit_rgb565_alpha_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    alpha: BlendAlpha,
    order: Rgb565Order,
    key: Option<[u8; 2]>,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        blit_rgb565_alpha_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            alpha,
            order,
            key,
        );
    }
}

/// Clipped bit-parallel SWAR translucent (`25%` / `50%` / `75%`) `RGB565` sprite/icon blitter
/// with optional transparent `key`, clipped cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn blit_rgb565_alpha_rect(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    fb_width: usize,
    fb_height: usize,
    dst_x: usize,
    dst_y: usize,
    w: usize,
    h: usize,
    alpha: BlendAlpha,
    order: Rgb565Order,
    key: Option<[u8; 2]>,
) {
    let x_end = dst_x.saturating_add(w).min(fb_width);
    let y_end = dst_y.saturating_add(h).min(fb_height);
    if dst_x >= x_end || dst_y >= y_end {
        return;
    }
    let copy_w = x_end - dst_x;
    let copy_h = y_end - dst_y;
    let dx_byte = dst_x * 2;
    blit_rgb565_alpha_band(
        src,
        src_stride,
        &mut dst[dst_y * dst_stride + dx_byte..],
        dst_stride,
        copy_w,
        alpha,
        order,
        key,
        0..copy_h,
    );
}

/// Exact lane-wise floor average `(a + b) >> 1` for four `u8` pixels packed in a `u32`.
#[inline(always)]
const fn avg2_floor_u8x4(a: u32, b: u32) -> u32 {
    (a & b).wrapping_add(((a ^ b) & 0xFEFE_FEFE) >> 1)
}

/// Exact lane-wise rounded average `(a + b + 1) >> 1` for four `u8` pixels packed in a `u32`.
#[inline(always)]
const fn avg2_ceil_u8x4(a: u32, b: u32) -> u32 {
    (a | b).wrapping_sub(((a ^ b) & 0xFEFE_FEFE) >> 1)
}

/// Bit-exact lane-wise `(3 * a + b + 2) >> 2` for four `u8` pixels packed in a `u32` (zero unpack,
/// zero multiplies, zero cross-lane carry across all `65,536` `(a, b)` byte pairs).
#[inline(always)]
const fn blend_3_1_u8x4(a: u32, b: u32) -> u32 {
    avg2_ceil_u8x4(a, avg2_floor_u8x4(a, b))
}

#[inline(always)]
const fn blend_3_1_u8(a: u8, b: u8) -> u8 {
    ((3 * a as u16 + b as u16 + 2) >> 2) as u8
}

#[inline(always)]
fn expand_4_to_8_bilinear_r8(v_cur: u32, v_prev: u8, v_next: u8, dst8: &mut [u8; 8]) {
    let v_left = (v_cur << 8) | (v_prev as u32);
    let v_right = (v_cur >> 8) | ((v_next as u32) << 24);
    let even = blend_3_1_u8x4(v_cur, v_left);
    let odd = blend_3_1_u8x4(v_cur, v_right);
    let out0 = (even & 0x0000_00FF)
        | ((odd << 8) & 0x0000_FF00)
        | ((even << 8) & 0x00FF_0000)
        | ((odd << 16) & 0xFF00_0000);
    let out1 = ((even >> 16) & 0x0000_00FF)
        | ((odd >> 8) & 0x0000_FF00)
        | ((even >> 8) & 0x00FF_0000)
        | (odd & 0xFF00_0000);
    let q = dst8.as_chunks_mut::<4>().0;
    q[0] = out0.to_le_bytes();
    q[1] = out1.to_le_bytes();
}

/// Smooth 2× integer bilinear `R8` upscaler for one output row (4 input pixels → 8 output pixels
/// per 32-bit SWAR step, zero scratch buffer, zero floats, zero multiplies, zero `unsafe`).
///
/// Uses pixel-center aligned `(3/4, 1/4)` separable bilinear taps: vertically blends `major_row`
/// (weight `3/4`) with `minor_row` (weight `1/4`), then horizontally expands each pixel `x` into
/// `(3/4 * v[x] + 1/4 * v[x-1], 3/4 * v[x] + 1/4 * v[x+1])` with edge clamping.
///
/// `major_row` and `minor_row` must hold at least `src_width` bytes; `dst` at least
/// `src_width * 2` bytes.
pub fn bilinear_upscale_2x_r8_row(
    major_row: &[u8],
    minor_row: &[u8],
    dst: &mut [u8],
    src_width: usize,
) {
    if src_width == 0 {
        return;
    }
    let major = &major_row[..src_width];
    let minor = &minor_row[..src_width];
    let dst = &mut dst[..src_width * 2];

    if src_width == 1 {
        let v0 = blend_3_1_u8(major[0], minor[0]);
        dst[0] = v0;
        dst[1] = v0;
        return;
    }

    let (maj_quads, maj_rem) = major.as_chunks::<4>();
    let (min_quads, min_rem) = minor.as_chunks::<4>();
    let (dst_octs, dst_rem) = dst.as_chunks_mut::<8>();

    if maj_quads.is_empty() {
        let mut cur = blend_3_1_u8(major[0], minor[0]);
        let mut prev = cur;
        for x in 0..src_width {
            let next = if x + 1 < src_width {
                blend_3_1_u8(major[x + 1], minor[x + 1])
            } else {
                cur
            };
            dst[2 * x] = blend_3_1_u8(cur, prev);
            dst[2 * x + 1] = blend_3_1_u8(cur, next);
            prev = cur;
            cur = next;
        }
        return;
    }

    let mut v_cur = blend_3_1_u8x4(
        u32::from_le_bytes(maj_quads[0]),
        u32::from_le_bytes(min_quads[0]),
    );
    let mut v_prev = (v_cur & 0xFF) as u8;
    let last_quad = maj_quads.len() - 1;

    for i in 0..last_quad {
        let v_nxt = blend_3_1_u8x4(
            u32::from_le_bytes(maj_quads[i + 1]),
            u32::from_le_bytes(min_quads[i + 1]),
        );
        expand_4_to_8_bilinear_r8(v_cur, v_prev, (v_nxt & 0xFF) as u8, &mut dst_octs[i]);
        v_prev = (v_cur >> 24) as u8;
        v_cur = v_nxt;
    }

    if maj_rem.is_empty() {
        let v_last = (v_cur >> 24) as u8;
        expand_4_to_8_bilinear_r8(v_cur, v_prev, v_last, &mut dst_octs[last_quad]);
    } else {
        let mut cur = blend_3_1_u8(maj_rem[0], min_rem[0]);
        expand_4_to_8_bilinear_r8(v_cur, v_prev, cur, &mut dst_octs[last_quad]);
        let mut prev = (v_cur >> 24) as u8;
        let rem_len = maj_rem.len();
        for k in 0..rem_len {
            let next = if k + 1 < rem_len {
                blend_3_1_u8(maj_rem[k + 1], min_rem[k + 1])
            } else {
                cur
            };
            dst_rem[2 * k] = blend_3_1_u8(cur, prev);
            dst_rem[2 * k + 1] = blend_3_1_u8(cur, next);
            prev = cur;
            cur = next;
        }
    }
}

/// Row-band helper: smooth 2× integer bilinear `R8` upscaler (`src_width × src_height` →
/// `(2 * src_width) × (2 * src_height)`) over output rows `y_range` with exact N-core split
/// parity, zero floats, zero heap allocation, and zero `unsafe`.
///
/// `dst_band` covers only output rows `y_range` (row `dy` at `(dy - y_range.start) * dst_stride`,
/// `dst_stride >= src_width * 2`). Any partition of `0..(2 * src_height)` produces bit-identical
/// results to a full-frame pass.
#[allow(clippy::too_many_arguments)]
pub fn bilinear_upscale_2x_r8_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if src_width == 0 || src_height == 0 || y_range.is_empty() {
        return;
    }
    let max_sy = src_height - 1;
    let start = y_range.start;
    for dy in y_range {
        let sy = (dy >> 1).min(max_sy);
        let minor_sy = if (dy & 1) == 0 {
            sy.saturating_sub(1)
        } else {
            (sy + 1).min(max_sy)
        };
        let major_row = &src[sy * src_stride..];
        let minor_row = &src[minor_sy * src_stride..];
        bilinear_upscale_2x_r8_row(
            major_row,
            minor_row,
            &mut dst_band[(dy - start) * dst_stride..],
            src_width,
        );
    }
}

/// Styling options for [`draw_big_digits_rgb565`] and [`Rgb565Canvas::big_digits`] — a pure-integer,
/// zero-allocation, zero-ROM-font scalable 7-segment / bold-block big-KPI digit renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BigDigitStyle {
    /// Active (lit) segment foreground color (`RGB565` in framebuffer byte order).
    pub fg: [u8; 2],
    /// Optional dim/inactive ("ghost") 7-segment color for digits `'0'..='9'` (`None` = omit
    /// inactive segments for crisp transparent HUD readouts over video or card backgrounds).
    pub ghost_fg: Option<[u8; 2]>,
    /// Optional solid background fill behind the rendered string bounding box (`None` = transparent).
    pub bg: Option<[u8; 2]>,
    /// Full digit cell width in pixels (clamped internally to `>= 5`).
    pub digit_w: usize,
    /// Full digit cell height in pixels (clamped internally to `>= 9`).
    pub digit_h: usize,
    /// Segment stroke thickness in pixels (`0` = auto-derived from `digit_w`/`digit_h`).
    pub stroke: usize,
    /// Horizontal gap between adjacent glyphs in pixels (`0` = auto-derived from `stroke`).
    pub gap: usize,
    /// `true` = classic 45°-mitered 7-segment chamfered bars; `false` = bold rectangular block bars.
    pub chamfer: bool,
}

impl BigDigitStyle {
    /// Derives a clean chamfered 7-segment style from target `digit_h` (e.g. `24`–`120` px) and
    /// foreground color `fg`.
    #[inline(always)]
    pub const fn from_height(digit_h: usize, fg: [u8; 2]) -> Self {
        let h = if digit_h < 9 { 9 } else { digit_h };
        let w = (h * 5) / 9;
        Self {
            fg,
            ghost_fg: None,
            bg: None,
            digit_w: if w < 5 { 5 } else { w },
            digit_h: h,
            stroke: 0,
            gap: 0,
            chamfer: true,
        }
    }

    /// Derives a bold rectangular block-segment style (`chamfer: false`) from `digit_h` and `fg`.
    #[inline(always)]
    pub const fn bold_block(digit_h: usize, fg: [u8; 2]) -> Self {
        let mut s = Self::from_height(digit_h, fg);
        s.chamfer = false;
        s
    }

    /// High-contrast white-on-transparent default style for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order, digit_h: usize) -> Self {
        Self::from_height(digit_h, order.rgb(248, 252, 255))
    }
}

#[derive(Clone, Copy)]
struct BigDigitMetrics {
    w: usize,
    h: usize,
    t: usize,
    gap: usize,
    mid_y: usize,
    sep: usize,
}

#[inline(always)]
const fn resolve_big_digit_metrics(style: BigDigitStyle) -> BigDigitMetrics {
    let w = if style.digit_w < 5 { 5 } else { style.digit_w };
    let h = if style.digit_h < 9 { 9 } else { style.digit_h };
    let auto_t = {
        let a = w / 4;
        let b = h / 7;
        let m = if a < b { a } else { b };
        if m < 2 { 2 } else { m }
    };
    let raw_t = if style.stroke == 0 {
        auto_t
    } else {
        style.stroke
    };
    let max_tw = (w - 1) / 2;
    let max_th = (h - 1) / 3;
    let max_t = if max_tw < max_th { max_tw } else { max_th };
    let t = if raw_t > max_t {
        if max_t == 0 { 1 } else { max_t }
    } else {
        raw_t
    };
    let gap = if style.gap == 0 {
        if t < 2 { 2 } else { t }
    } else {
        style.gap
    };
    let mid_y = (h - t) / 2;
    let sep = if t >= 3 { 1 } else { 0 };
    BigDigitMetrics {
        w,
        h,
        t,
        gap,
        mid_y,
        sep,
    }
}

/// 7-segment bitmasks: bit0=A(top), bit1=B(top-R), bit2=C(bot-R), bit3=D(bot), bit4=E(bot-L),
/// bit5=F(top-L), bit6=G(mid).
const SEG7_DIGITS: [u8; 10] = [
    0x3F, // 0: A B C D E F
    0x06, // 1: B C
    0x5B, // 2: A B D E G
    0x4F, // 3: A B C D G
    0x66, // 4: B C F G
    0x6D, // 5: A C D F G
    0x7D, // 6: A C D E F G
    0x07, // 7: A B C
    0x7F, // 8: A B C D E F G
    0x6F, // 9: A B C D F G
];

#[inline(always)]
const fn big_digit_glyph_width(ch: char, m: BigDigitMetrics) -> Option<usize> {
    match ch {
        '0'..='9' | '-' | '+' | '%' | 'C' | 'c' | 'F' | 'f' => Some(m.w),
        '.' | ':' => Some(m.t),
        '\u{00B0}' => {
            let dw = (m.w * 2) / 5;
            let min_dw = if m.t * 2 > 3 { m.t * 2 } else { 3 };
            Some(if dw > min_dw { dw } else { min_dw })
        }
        ' ' => {
            let sw = m.w / 2;
            Some(if sw > m.t { sw } else { m.t })
        }
        _ => None,
    }
}

/// Returns `(width, height)` in pixels of `text` rendered with [`draw_big_digits_rgb565`] and
/// `style` (pure integer, zero allocation). Useful for right-aligning or centering big KPI
/// numbers inside HUD cards.
pub fn measure_big_digits_rgb565(text: &str, style: BigDigitStyle) -> (usize, usize) {
    let m = resolve_big_digit_metrics(style);
    let mut total_w = 0usize;
    let mut count = 0usize;
    for ch in text.chars() {
        if let Some(gw) = big_digit_glyph_width(ch, m) {
            if count > 0 {
                total_w = total_w.saturating_add(m.gap);
            }
            total_w = total_w.saturating_add(gw);
            count += 1;
        }
    }
    if count == 0 { (0, 0) } else { (total_w, m.h) }
}

#[allow(clippy::too_many_arguments)]
fn draw_seg7_mask_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    gx: usize,
    gy: usize,
    m: BigDigitMetrics,
    mask: u8,
    chamfer: bool,
    color: [u8; 2],
) {
    if mask == 0 {
        return;
    }
    let (w, h, t, mid_y, sep) = (m.w, m.h, m.t, m.mid_y, m.sep);
    if !chamfer {
        // Bold rectangular block segments with solid joined corners.
        if (mask & 0x01) != 0 {
            fill_rect_rgb565(dst, stride, fb_width, fb_height, gx, gy, w, t, color);
        }
        if (mask & 0x02) != 0 {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                gx + w - t,
                gy,
                t,
                mid_y + t,
                color,
            );
        }
        if (mask & 0x04) != 0 {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                gx + w - t,
                gy + mid_y,
                t,
                h - mid_y,
                color,
            );
        }
        if (mask & 0x08) != 0 {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                gx,
                gy + h - t,
                w,
                t,
                color,
            );
        }
        if (mask & 0x10) != 0 {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                gx,
                gy + mid_y,
                t,
                h - mid_y,
                color,
            );
        }
        if (mask & 0x20) != 0 {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                gx,
                gy,
                t,
                mid_y + t,
                color,
            );
        }
        if (mask & 0x40) != 0 {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                gx,
                gy + mid_y,
                w,
                t,
                color,
            );
        }
        return;
    }

    // Classic 45°-mitered 7-segment geometry (zero overlap between adjacent segments).
    // A: top horizontal
    if (mask & 0x01) != 0 {
        for r in 0..t {
            let inset = r + sep;
            let span = w.saturating_sub(inset * 2);
            if span > 0 {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    gx + inset,
                    gy + r,
                    span,
                    1,
                    color,
                );
            }
        }
    }
    // D: bottom horizontal
    if (mask & 0x08) != 0 {
        let base_y = gy + h - t;
        for r in 0..t {
            let inset = (t - 1 - r) + sep;
            let span = w.saturating_sub(inset * 2);
            if span > 0 {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    gx + inset,
                    base_y + r,
                    span,
                    1,
                    color,
                );
            }
        }
    }
    // G: middle hexagonal horizontal
    if (mask & 0x40) != 0 {
        let half_t = t / 2;
        for r in 0..t {
            let edge = r.min(t - 1 - r);
            let inset = sep + half_t.saturating_sub(edge);
            let span = w.saturating_sub(inset * 2);
            if span > 0 {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    gx + inset,
                    gy + mid_y + r,
                    span,
                    1,
                    color,
                );
            }
        }
    }
    // Upper verticals: F (left) and B (right)
    let up_end_base = gy + mid_y + t / 2;
    if (mask & 0x20) != 0 {
        for c in 0..t {
            let y0 = gy + sep + c;
            let y1 = up_end_base.saturating_sub(c);
            if y0 < y1 {
                draw_vline_rgb565(dst, stride, fb_width, fb_height, gx + c, y0, y1 - y0, color);
            }
        }
    }
    if (mask & 0x02) != 0 {
        for c in 0..t {
            let d = t - 1 - c;
            let y0 = gy + sep + d;
            let y1 = up_end_base.saturating_sub(d);
            if y0 < y1 {
                draw_vline_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    gx + w - t + c,
                    y0,
                    y1 - y0,
                    color,
                );
            }
        }
    }
    // Lower verticals: E (left) and C (right)
    let lo_start_base = gy + mid_y + t.div_ceil(2);
    let lo_end_base = gy + h - sep;
    if (mask & 0x10) != 0 {
        for c in 0..t {
            let y0 = lo_start_base + c;
            let y1 = lo_end_base.saturating_sub(c);
            if y0 < y1 {
                draw_vline_rgb565(dst, stride, fb_width, fb_height, gx + c, y0, y1 - y0, color);
            }
        }
    }
    if (mask & 0x04) != 0 {
        for c in 0..t {
            let d = t - 1 - c;
            let y0 = lo_start_base + d;
            let y1 = lo_end_base.saturating_sub(d);
            if y0 < y1 {
                draw_vline_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    gx + w - t + c,
                    y0,
                    y1 - y0,
                    color,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_hollow_box_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    size: usize,
    thick: usize,
    color: [u8; 2],
) {
    if size == 0 {
        return;
    }
    if size <= thick * 2 {
        fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, size, size, color);
        return;
    }
    fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, size, thick, color);
    fill_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y + size - thick,
        size,
        thick,
        color,
    );
    let inner_h = size - thick * 2;
    fill_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y + thick,
        thick,
        inner_h,
        color,
    );
    fill_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x + size - thick,
        y + thick,
        thick,
        inner_h,
        color,
    );
}

/// Renders crisp scalable pure-integer 7-segment / bold-block big-KPI digits (`'0'..='9'`,
/// `'.'`, `'-'`, `'+'`, `'%'`, `'C'`, `'F'`, `'°'`, `':'`, `' '`) into an `RGB565` framebuffer
/// (endianness-agnostic, zero bitmap font ROM, zero floats, zero heap allocation, zero `unsafe`).
///
/// Designed for large high-contrast FPS, latency, battery, and temperature readouts on compact
/// `172×320` up to `800×1280` dashboards. Returns the rendered `(width, height)` in pixels and
/// clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_big_digits_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    text: &str,
    style: BigDigitStyle,
) -> (usize, usize) {
    let (total_w, total_h) = measure_big_digits_rgb565(text, style);
    if total_w == 0 || total_h == 0 {
        return (0, 0);
    }
    if let Some(bg) = style.bg {
        fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, total_w, total_h, bg);
    }
    let m = resolve_big_digit_metrics(style);
    let mut cx = x;

    for ch in text.chars() {
        let Some(gw) = big_digit_glyph_width(ch, m) else {
            continue;
        };
        match ch {
            '0'..='9' => {
                let mask = SEG7_DIGITS[(ch as u8 - b'0') as usize];
                if let Some(ghost) = style.ghost_fg {
                    draw_seg7_mask_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        cx,
                        y,
                        m,
                        0x7F & !mask,
                        style.chamfer,
                        ghost,
                    );
                }
                draw_seg7_mask_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    cx,
                    y,
                    m,
                    mask,
                    style.chamfer,
                    style.fg,
                );
            }
            '-' => {
                draw_seg7_mask_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    cx,
                    y,
                    m,
                    0x40,
                    style.chamfer,
                    style.fg,
                );
            }
            '+' => {
                draw_seg7_mask_rgb565(
                    dst, stride, fb_width, fb_height, cx, y, m, 0x40, false, style.fg,
                );
                let arm_h = m.w.min(m.h);
                let vy = y + (m.h - arm_h) / 2;
                let vx = cx + (m.w - m.t) / 2;
                fill_rect_rgb565(
                    dst, stride, fb_width, fb_height, vx, vy, m.t, arm_h, style.fg,
                );
            }
            'C' | 'c' => {
                draw_seg7_mask_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    cx,
                    y,
                    m,
                    0x39,
                    style.chamfer,
                    style.fg,
                );
            }
            'F' | 'f' => {
                draw_seg7_mask_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    cx,
                    y,
                    m,
                    0x71,
                    style.chamfer,
                    style.fg,
                );
            }
            '.' => {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    cx,
                    y + m.h - m.t,
                    m.t,
                    m.t,
                    style.fg,
                );
            }
            ':' => {
                let top_y = y + (m.h / 3).saturating_sub(m.t / 2);
                let bot_y = y + ((m.h * 2) / 3).saturating_sub(m.t / 2);
                fill_rect_rgb565(
                    dst, stride, fb_width, fb_height, cx, top_y, m.t, m.t, style.fg,
                );
                fill_rect_rgb565(
                    dst, stride, fb_width, fb_height, cx, bot_y, m.t, m.t, style.fg,
                );
            }
            '\u{00B0}' => {
                let ring_t = (m.t / 2).max(1);
                draw_hollow_box_rgb565(
                    dst, stride, fb_width, fb_height, cx, y, gw, ring_t, style.fg,
                );
            }
            '%' => {
                let ring_s = ((m.w * 2) / 5).max(m.t).min(m.h / 3);
                let ring_t = (m.t / 2).max(1);
                draw_hollow_box_rgb565(
                    dst, stride, fb_width, fb_height, cx, y, ring_s, ring_t, style.fg,
                );
                draw_hollow_box_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    cx + m.w - ring_s,
                    y + m.h - ring_s,
                    ring_s,
                    ring_t,
                    style.fg,
                );
                let x_span = m.w.saturating_sub(m.t);
                let y_den = (m.h - 1).max(1);
                for ry in 0..m.h {
                    let sx = cx + ((m.h - 1 - ry) * x_span) / y_den;
                    fill_rect_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        sx,
                        y + ry,
                        m.t,
                        1,
                        style.fg,
                    );
                }
            }
            ' ' => {}
            _ => {}
        }
        cx = cx.saturating_add(gw).saturating_add(m.gap);
    }

    (total_w, total_h)
}

/// Exact channel-isolated `(3 * a + b + 2) >> 2` for two packed LE `RGB565` pixels in `u32`
/// (zero unpack-to-RGB888, zero multiplies, bit-exact on all `R5:G6:B5` channel values).
#[inline(always)]
const fn blend_3_1_rgb565_u32(a: u32, b: u32) -> u32 {
    avg2_ceil_rgb565_u32(a, avg2_floor_rgb565_u32(a, b))
}

#[inline(always)]
fn expand_2_to_4_bilinear_rgb565<const BIG_ENDIAN: bool>(
    v_cur: u32,
    v_prev: u16,
    v_next: u16,
    dst8: &mut [u8; 8],
) {
    let v_left = (v_cur << 16) | (v_prev as u32);
    let v_right = (v_cur >> 16) | ((v_next as u32) << 16);
    let even = blend_3_1_rgb565_u32(v_cur, v_left);
    let odd = blend_3_1_rgb565_u32(v_cur, v_right);
    let out0_le = (even & 0x0000_FFFF) | (odd << 16);
    let out1_le = (even >> 16) | (odd & 0xFFFF_0000);
    let (w0, w1) = if BIG_ENDIAN {
        (swap_u16_pair(out0_le), swap_u16_pair(out1_le))
    } else {
        (out0_le, out1_le)
    };
    let q = dst8.as_chunks_mut::<4>().0;
    q[0] = w0.to_le_bytes();
    q[1] = w1.to_le_bytes();
}

#[inline(always)]
fn load_rgb565_pair_le<const BIG_ENDIAN: bool>(bytes: &[u8; 4]) -> u32 {
    let raw = u32::from_le_bytes(*bytes);
    if BIG_ENDIAN { swap_u16_pair(raw) } else { raw }
}

#[inline(always)]
fn load_rgb565_one_le<const BIG_ENDIAN: bool>(b0: u8, b1: u8) -> u16 {
    if BIG_ENDIAN {
        u16::from_be_bytes([b0, b1])
    } else {
        u16::from_le_bytes([b0, b1])
    }
}

fn bilinear_upscale_2x_rgb565_row_impl<const BIG_ENDIAN: bool>(
    major_row: &[u8],
    minor_row: &[u8],
    dst: &mut [u8],
    src_width: usize,
) {
    if src_width == 0 {
        return;
    }
    let major = &major_row[..src_width * 2];
    let minor = &minor_row[..src_width * 2];
    let dst = &mut dst[..src_width * 4];

    if src_width == 1 {
        let a = load_rgb565_one_le::<BIG_ENDIAN>(major[0], major[1]) as u32;
        let b = load_rgb565_one_le::<BIG_ENDIAN>(minor[0], minor[1]) as u32;
        let v0 = blend_3_1_rgb565_u32(a, b) & 0xFFFF;
        let pair_le = v0 | (v0 << 16);
        let out = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        dst[..4].copy_from_slice(&out.to_le_bytes());
        return;
    }

    let (maj_pairs, maj_rem) = major.as_chunks::<4>();
    let (min_pairs, min_rem) = minor.as_chunks::<4>();
    let (dst_octs, dst_rem) = dst.as_chunks_mut::<8>();

    let mut v_cur = blend_3_1_rgb565_u32(
        load_rgb565_pair_le::<BIG_ENDIAN>(&maj_pairs[0]),
        load_rgb565_pair_le::<BIG_ENDIAN>(&min_pairs[0]),
    );
    let mut v_prev = (v_cur & 0xFFFF) as u16;
    let last_pair = maj_pairs.len() - 1;

    for i in 0..last_pair {
        let v_nxt = blend_3_1_rgb565_u32(
            load_rgb565_pair_le::<BIG_ENDIAN>(&maj_pairs[i + 1]),
            load_rgb565_pair_le::<BIG_ENDIAN>(&min_pairs[i + 1]),
        );
        expand_2_to_4_bilinear_rgb565::<BIG_ENDIAN>(
            v_cur,
            v_prev,
            (v_nxt & 0xFFFF) as u16,
            &mut dst_octs[i],
        );
        v_prev = (v_cur >> 16) as u16;
        v_cur = v_nxt;
    }

    if maj_rem.is_empty() {
        let v_last = (v_cur >> 16) as u16;
        expand_2_to_4_bilinear_rgb565::<BIG_ENDIAN>(
            v_cur,
            v_prev,
            v_last,
            &mut dst_octs[last_pair],
        );
    } else {
        let a = load_rgb565_one_le::<BIG_ENDIAN>(maj_rem[0], maj_rem[1]) as u32;
        let b = load_rgb565_one_le::<BIG_ENDIAN>(min_rem[0], min_rem[1]) as u32;
        let v_tail = (blend_3_1_rgb565_u32(a, b) & 0xFFFF) as u16;
        expand_2_to_4_bilinear_rgb565::<BIG_ENDIAN>(
            v_cur,
            v_prev,
            v_tail,
            &mut dst_octs[last_pair],
        );
        let tail_prev = (v_cur >> 16) as u16;
        let e = blend_3_1_rgb565_u32(v_tail as u32, tail_prev as u32) & 0xFFFF;
        let pair_le = e | ((v_tail as u32) << 16);
        let out = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        dst_rem[..4].copy_from_slice(&out.to_le_bytes());
    }
}

/// Smooth 2× bit-masked SWAR little-endian `RGB565` (`FourCc::RGBP`) bilinear upscaler for one
/// output row (2 input pixels → 4 output pixels per 32-bit SWAR step, zero unpack-to-`RGB888`,
/// zero multiplies, zero floats, zero `unsafe`).
///
/// `major_row` (weight `3/4`) and `minor_row` (weight `1/4`) must hold at least `src_width * 2`
/// bytes; `dst` at least `src_width * 4` bytes.
pub fn bilinear_upscale_2x_rgb565_le_row(
    major_row: &[u8],
    minor_row: &[u8],
    dst: &mut [u8],
    src_width: usize,
) {
    bilinear_upscale_2x_rgb565_row_impl::<false>(major_row, minor_row, dst, src_width);
}

/// Smooth 2× bit-masked SWAR big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) bilinear
/// upscaler for one output row (zero unpack-to-`RGB888`, zero floats, zero `unsafe`).
pub fn bilinear_upscale_2x_rgb565_be_row(
    major_row: &[u8],
    minor_row: &[u8],
    dst: &mut [u8],
    src_width: usize,
) {
    bilinear_upscale_2x_rgb565_row_impl::<true>(major_row, minor_row, dst, src_width);
}

#[allow(clippy::too_many_arguments)]
fn bilinear_upscale_2x_rgb565_band_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if src_width == 0 || src_height == 0 || y_range.is_empty() {
        return;
    }
    let max_sy = src_height - 1;
    let start = y_range.start;
    for dy in y_range {
        let sy = (dy >> 1).min(max_sy);
        let minor_sy = if (dy & 1) == 0 {
            sy.saturating_sub(1)
        } else {
            (sy + 1).min(max_sy)
        };
        bilinear_upscale_2x_rgb565_row_impl::<BIG_ENDIAN>(
            &src[sy * src_stride..],
            &src[minor_sy * src_stride..],
            &mut dst_band[(dy - start) * dst_stride..],
            src_width,
        );
    }
}

/// Row-band helper: smooth 2× bit-masked SWAR little-endian `RGB565` (`FourCc::RGBP`) bilinear
/// upscaler over output rows `y_range` (`0..(2 * src_height)`) with exact N-core split parity,
/// zero floats, zero unpack-to-`RGB888`, and zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bilinear_upscale_2x_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    bilinear_upscale_2x_rgb565_band_impl::<false>(
        src, src_stride, src_width, src_height, dst_band, dst_stride, y_range,
    );
}

/// Row-band helper: smooth 2× bit-masked SWAR big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire
/// order) bilinear upscaler over output rows `y_range` (`0..(2 * src_height)`) with exact N-core
/// split parity, zero floats, zero unpack-to-`RGB888`, and zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bilinear_upscale_2x_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    bilinear_upscale_2x_rgb565_band_impl::<true>(
        src, src_stride, src_width, src_height, dst_band, dst_stride, y_range,
    );
}

/// Exact division-free Porter-Duff source-over composite of one straight-alpha `RGBA8888` pixel
/// `[r_s, g_s, b_s, a]` (`1 <= a <= 254`) over an `RGB565` destination pixel using RB-pair SWAR
/// `(x + 128 + ((x + 128) >> 8)) >> 8` (bit-exact round-to-nearest `/ 255`, zero div, zero float).
#[inline(always)]
fn porter_duff_over_one_rgb565<const BIG_ENDIAN: bool>(
    r_s: u8,
    g_s: u8,
    b_s: u8,
    a: u8,
    dst_px: &mut [u8],
) {
    let bg = load_rgb565_one_le::<BIG_ENDIAN>(dst_px[0], dst_px[1]) as u32;
    let r5 = (bg >> 11) & 0x1F;
    let g6 = (bg >> 5) & 0x3F;
    let b5 = bg & 0x1F;
    let r_d = (r5 << 3) | (r5 >> 2);
    let g_d = (g6 << 2) | (g6 >> 4);
    let b_d = (b5 << 3) | (b5 >> 2);

    let a32 = a as u32;
    let inv_a = 255 - a32;

    // RB-pair SWAR: max lane = 255 * 255 + 128 + 254 = 65407 <= 65535 (zero cross-lane carry).
    let src_rb = ((r_s as u32) << 16) | (b_s as u32);
    let dst_rb = (r_d << 16) | b_d;
    let t_rb = src_rb * a32 + dst_rb * inv_a;
    let x_rb = t_rb + 0x0080_0080;
    let rb_out = (x_rb + ((x_rb >> 8) & 0x00FF_00FF)) >> 8;

    let t_g = (g_s as u32) * a32 + g_d * inv_a;
    let x_g = t_g + 128;
    let g_out = (x_g + (x_g >> 8)) >> 8;

    let packed =
        (((rb_out & 0x00F8_0000) >> 8) | ((g_out & 0xFC) << 3) | ((rb_out & 0xF8) >> 3)) as u16;
    let bytes = if BIG_ENDIAN {
        packed.to_be_bytes()
    } else {
        packed.to_le_bytes()
    };
    dst_px[0] = bytes[0];
    dst_px[1] = bytes[1];
}

#[inline(always)]
fn rgba_over_one_rgb565<const BIG_ENDIAN: bool>(s: &[u8], d: &mut [u8]) {
    let a = s[3];
    if a == 0 {
        return;
    }
    if a == 255 {
        let px = pack_rgb565(s[0], s[1], s[2]);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        d[0] = bytes[0];
        d[1] = bytes[1];
        return;
    }
    porter_duff_over_one_rgb565::<BIG_ENDIAN>(s[0], s[1], s[2], a, d);
}

fn rgba8888_alpha_over_rgb565_row_impl<const BIG_ENDIAN: bool>(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let src = &src[..width * 4];
    let dst = &mut dst[..width * 2];

    let (src_pairs, src_tail) = src.as_chunks::<8>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for (d4, s8) in dst_pairs.iter_mut().zip(src_pairs) {
        let a0 = s8[3];
        let a1 = s8[7];
        if (a0 | a1) == 0 {
            continue;
        }
        if (a0 & a1) == 255 {
            let p0 = pack_rgb565(s8[0], s8[1], s8[2]) as u32;
            let p1 = pack_rgb565(s8[4], s8[5], s8[6]) as u32;
            let pair_le = p0 | (p1 << 16);
            let out = if BIG_ENDIAN {
                swap_u16_pair(pair_le)
            } else {
                pair_le
            };
            *d4 = out.to_le_bytes();
            continue;
        }
        rgba_over_one_rgb565::<BIG_ENDIAN>(&s8[0..4], &mut d4[0..2]);
        rgba_over_one_rgb565::<BIG_ENDIAN>(&s8[4..8], &mut d4[2..4]);
    }

    if src_tail.len() >= 4 {
        rgba_over_one_rgb565::<BIG_ENDIAN>(src_tail, dst_tail);
    }
}

/// True 8-bit Porter-Duff source-over compositing of straight-alpha `RGBA8888` sprites/overlays
/// onto little-endian `RGB565` (`FourCc::RGBP`), with 2-pixel `alpha == 0` fast-skip,
/// `alpha == 255` opaque `u32` store fast path, RB-pair SWAR exact round-to-nearest `/ 255`,
/// zero floats, zero divisions, and zero `unsafe`.
///
/// `src` must hold at least `width * 4` bytes; `dst` at least `width * 2` bytes.
pub fn rgba8888_alpha_over_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgba8888_alpha_over_rgb565_row_impl::<false>(src, dst, width);
}

/// True 8-bit Porter-Duff source-over compositing of straight-alpha `RGBA8888` sprites/overlays
/// onto big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order), with `alpha == 0` fast-skip,
/// `alpha == 255` opaque fast path, zero floats, zero divisions, and zero `unsafe`.
pub fn rgba8888_alpha_over_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgba8888_alpha_over_rgb565_row_impl::<true>(src, dst, width);
}

/// Row-band helper: true 8-bit Porter-Duff `RGBA8888` source-over compositing onto little-endian
/// `RGB565` (`FourCc::RGBP`) over rows `y_range` with exact N-core split parity.
///
/// `src` is the full `RGBA8888` sprite buffer (`src_stride >= width * 4`); `dst_band` starts at
/// the destination origin for `y_range.start` (row `y` at `(y - y_range.start) * dst_stride`).
#[allow(clippy::too_many_arguments)]
pub fn rgba8888_alpha_over_rgb565_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        rgba8888_alpha_over_rgb565_row_impl::<false>(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: true 8-bit Porter-Duff `RGBA8888` source-over compositing onto big-endian
/// `RGB565` (`FourCc::RGBR`, SPI LCD wire order) over rows `y_range` with exact N-core split
/// parity.
#[allow(clippy::too_many_arguments)]
pub fn rgba8888_alpha_over_rgb565_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    for y in y_range {
        rgba8888_alpha_over_rgb565_row_impl::<true>(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// First-octant `round(atan(i / 128) * 1800 / pi)` in tenths of a degree (`0..=450`), 258 bytes.
const ATAN_OCTANT_TENTHS: [u16; 129] = [
    0, 4, 9, 13, 18, 22, 27, 31, 36, 40, 45, 49, 54, 58, 62, 67, 71, 76, 80, 84, 89, 93, 98, 102,
    106, 111, 115, 119, 123, 128, 132, 136, 140, 145, 149, 153, 157, 161, 165, 169, 174, 178, 182,
    186, 190, 194, 198, 202, 206, 209, 213, 217, 221, 225, 229, 233, 236, 240, 244, 247, 251, 255,
    258, 262, 266, 269, 273, 276, 280, 283, 287, 290, 294, 297, 300, 304, 307, 310, 314, 317, 320,
    323, 326, 330, 333, 336, 339, 342, 345, 348, 351, 354, 357, 360, 363, 366, 369, 372, 374, 377,
    380, 383, 386, 388, 391, 394, 396, 399, 402, 404, 407, 409, 412, 414, 417, 419, 422, 424, 427,
    429, 432, 434, 436, 439, 441, 443, 445, 448, 450,
];

/// First-quadrant `round(sin(deg * pi / 180) * 32767)` for `deg in 0..=90`, 182 bytes.
const SIN_Q15_DEG: [i16; 91] = [
    0, 572, 1144, 1715, 2286, 2856, 3425, 3993, 4560, 5126, 5690, 6252, 6813, 7371, 7927, 8481,
    9032, 9580, 10126, 10668, 11207, 11743, 12275, 12803, 13328, 13848, 14364, 14876, 15383, 15886,
    16383, 16876, 17364, 17846, 18323, 18794, 19260, 19720, 20173, 20621, 21062, 21497, 21925,
    22347, 22762, 23170, 23571, 23964, 24351, 24730, 25101, 25465, 25821, 26169, 26509, 26841,
    27165, 27481, 27788, 28087, 28377, 28659, 28932, 29196, 29451, 29697, 29934, 30162, 30381,
    30591, 30791, 30982, 31163, 31335, 31498, 31650, 31794, 31927, 32051, 32165, 32269, 32364,
    32448, 32523, 32587, 32642, 32687, 32722, 32747, 32762, 32767,
];

/// Pure 32-bit integer square root (`floor(sqrt(n))`), zero divisions, zero `u64`.
#[inline(always)]
const fn isqrt_u32(n: u32) -> u32 {
    let mut res = 0u32;
    let mut bit = 1u32 << 30;
    let mut rem = n;
    while bit > rem {
        bit >>= 2;
    }
    while bit != 0 {
        if rem >= res + bit {
            rem -= res + bit;
            res = (res >> 1) + bit;
        } else {
            res >>= 1;
        }
        bit >>= 2;
    }
    res
}

/// Pure 32-bit integer octant `atan2` in clockwise tenths of a degree (`0..3600`, where
/// `+x` right = `0`, `+y` down = `900`, `-x` left = `1800`, `-y` up = `2700`), `< 0.05°` max error.
#[inline(always)]
const fn atan2_tenths_cw(dx: i32, dy: i32) -> u32 {
    let ax = dx.unsigned_abs();
    let ay = dy.unsigned_abs();
    if ax == 0 && ay == 0 {
        return 0;
    }
    let (major, minor) = if ax >= ay { (ax, ay) } else { (ay, ax) };
    let q = (minor * 1024) / major;
    let idx = (q >> 3) as usize;
    let frac = q & 7;
    let a = if idx >= 128 {
        450
    } else {
        let a0 = ATAN_OCTANT_TENTHS[idx] as u32;
        let a1 = ATAN_OCTANT_TENTHS[idx + 1] as u32;
        a0 + (((a1 - a0) * frac + 4) >> 3)
    };
    match (dx >= 0, dy >= 0, ax >= ay) {
        (true, true, true) => a,
        (true, true, false) => 900 - a,
        (false, true, false) => 900 + a,
        (false, true, true) => 1800 - a,
        (false, false, true) => 1800 + a,
        (false, false, false) => 2700 - a,
        (true, false, false) => 2700 + a,
        (true, false, true) => {
            if a == 0 {
                0
            } else {
                3600 - a
            }
        }
    }
}

#[inline(always)]
const fn sin_q15_first_quad(tenths_0_to_900: u32) -> i32 {
    if tenths_0_to_900 >= 900 {
        return 32767;
    }
    let deg = (tenths_0_to_900 / 10) as usize;
    let rem = (tenths_0_to_900 % 10) as i32;
    let s0 = SIN_Q15_DEG[deg] as i32;
    let s1 = SIN_Q15_DEG[deg + 1] as i32;
    s0 + ((s1 - s0) * rem + 5) / 10
}

/// Pure integer Q15 `(cos, sin)` for clockwise screen angle `ang_tenths` (`0..3600`).
#[inline(always)]
const fn cos_sin_tenths_q15(ang_tenths: u32) -> (i32, i32) {
    let a = ang_tenths % 3600;
    if a < 900 {
        (sin_q15_first_quad(900 - a), sin_q15_first_quad(a))
    } else if a < 1800 {
        let b = a - 900;
        (-sin_q15_first_quad(b), sin_q15_first_quad(900 - b))
    } else if a < 2700 {
        let b = a - 1800;
        (-sin_q15_first_quad(900 - b), -sin_q15_first_quad(b))
    } else {
        let b = a - 2700;
        (sin_q15_first_quad(b), -sin_q15_first_quad(900 - b))
    }
}

/// Overflow-safe pure 32-bit proportional scaling `round(val * sweep / max_val)` (zero `u64` div).
#[inline(always)]
const fn scale_u32_tenths(mut val: u32, mut max_val: u32, sweep: u32) -> u32 {
    if max_val == 0 {
        return 0;
    }
    if val >= max_val {
        return sweep;
    }
    while max_val > 1_000_000 {
        val >>= 1;
        max_val >>= 1;
    }
    (val * sweep + (max_val >> 1)) / max_val
}

/// Arc sweep geometry for [`draw_radial_gauge_rgb565`] and [`Rgb565Canvas::radial_gauge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GaugeSweep {
    /// 180° top semicircle arch (9 o'clock → 12 o'clock → 3 o'clock).
    Semicircle180,
    /// 270° instrument arc dial (7:30 → 12 o'clock → 4:30, with open bottom readout cutout).
    Arc270,
}

/// Styling options for [`draw_radial_gauge_rgb565`] and [`Rgb565Canvas::radial_gauge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadialGaugeStyle {
    /// 180° semicircle or 270° instrument arc dial.
    pub sweep: GaugeSweep,
    /// Ring thickness in pixels (`0` = auto-derived `max(4, radius / 5)`).
    pub thickness: usize,
    /// Inactive background track color (`RGB565` in framebuffer byte order).
    pub track_bg: [u8; 2],
    /// Normal active arc color below warning/critical thresholds.
    pub active_fg: [u8; 2],
    /// Optional warning zone `(threshold_value, color)`.
    pub warn: Option<(u32, [u8; 2])>,
    /// Optional critical zone `(threshold_value, color)`.
    pub crit: Option<(u32, [u8; 2])>,
    /// When `true`, renders a crisp thin outer zone band along the inactive track for `warn`/`crit`.
    pub show_zones_on_track: bool,
    /// Optional needle color (`Some(color)` draws a pointer needle + center pivot hub).
    pub needle: Option<[u8; 2]>,
    /// Needle stroke thickness in pixels (`0` = auto-derived `max(2, thickness / 4)`).
    pub needle_width: usize,
    /// Center KPI value color.
    pub value_fg: [u8; 2],
    /// Height in pixels for center big-KPI digits when `use_big_digits` is `true` (`0` = auto-fit).
    pub value_height: usize,
    /// `true` = render `center_value` with [`draw_big_digits_rgb565`]; `false` = 8×8 text font.
    pub use_big_digits: bool,
    /// Secondary caption / unit text color (8×8 font).
    pub caption_fg: [u8; 2],
}

impl RadialGaugeStyle {
    /// Clean high-contrast default radial gauge style for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order, sweep: GaugeSweep) -> Self {
        Self {
            sweep,
            thickness: 0,
            track_bg: order.rgb(34, 42, 54),
            active_fg: order.rgb(56, 208, 136),
            warn: None,
            crit: None,
            show_zones_on_track: true,
            needle: None,
            needle_width: 0,
            value_fg: order.rgb(248, 252, 255),
            value_height: 0,
            use_big_digits: true,
            caption_fg: order.rgb(160, 176, 196),
        }
    }
}

/// Pure-integer, zero-allocation, zero-float, zero-`unsafe` radial gauge widget for `RGB565`
/// framebuffers (180° semicircle or 270° instrument arc dial).
///
/// Uses tight annular span scanning (zero overdraw, zero interior waste, zero holes) with integer
/// octant-LUT `atan2` and Q15 `sin`/`cos` trig:
/// - Draws inactive background track + optional outer warning/critical zone markers
/// - Draws colored active arc (`active_fg` / `warn` / `crit`) proportional to `value / max_value`
/// - Draws optional pointer needle + center pivot hub
/// - Draws optional centered KPI readout (`center_value`, rendered via scalable
///   [`draw_big_digits_rgb565`] or 8×8 text) and optional `caption` (e.g. `"FPS"`, `"°C"`, `"CPU"`)
///
/// Endianness-agnostic (pass `RGB565` colors matching the framebuffer order); clips cleanly to
/// `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_radial_gauge_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    cx: i32,
    cy: i32,
    radius: usize,
    value: u32,
    max_value: u32,
    center_value: Option<&str>,
    caption: Option<&str>,
    style: RadialGaugeStyle,
) {
    if fb_width == 0 || fb_height == 0 || radius < 4 {
        return;
    }
    let r_out = radius.min(4096) as i32;
    let thick = (if style.thickness == 0 {
        (radius / 5).max(4)
    } else {
        style.thickness
    })
    .clamp(1, radius) as i32;
    let r_in = (r_out - thick).max(0);
    let r_out_sq = (r_out as u32) * (r_out as u32);
    let r_in_sq = (r_in as u32) * (r_in as u32);

    let zone_rim = (thick / 4).max(2).min(thick);
    let r_zone = (r_out - zone_rim).max(r_in);
    let r_zone_sq = (r_zone as u32) * (r_zone as u32);

    let (start_ang, sweep_ang, y_max_rel) = match style.sweep {
        GaugeSweep::Semicircle180 => (1800u32, 1800u32, 0i32),
        GaugeSweep::Arc270 => (1350u32, 2700u32, r_out),
    };
    let rel_offset = 3600u32 - start_ang;
    let has_active = value > 0 && max_value > 0;
    let active_ang = if has_active {
        scale_u32_tenths(value, max_value, sweep_ang)
    } else {
        0
    };
    let warn_zone = style
        .warn
        .map(|(thr, col)| (scale_u32_tenths(thr, max_value, sweep_ang), col));
    let crit_zone = style
        .crit
        .map(|(thr, col)| (scale_u32_tenths(thr, max_value, sweep_ang), col));

    let y_start = (cy - r_out).max(0);
    let y_end = (cy + y_max_rel).min(fb_height as i32 - 1);

    for y in y_start..=y_end {
        let dy = y - cy;
        let dy_sq = (dy as u32).wrapping_mul(dy as u32);
        if dy_sq > r_out_sq {
            continue;
        }
        let dx_out = isqrt_u32(r_out_sq - dy_sq) as i32;
        let spans: [(i32, i32); 2] = if dy_sq < r_in_sq {
            let dx_in = isqrt_u32(r_in_sq - 1 - dy_sq) as i32 + 1;
            [(-dx_out, -dx_in), (dx_in, dx_out)]
        } else {
            [(-dx_out, dx_out), (1, 0)]
        };

        let row_off = (y as usize) * stride;
        for &(sx0, sx1) in &spans {
            if sx0 > sx1 {
                continue;
            }
            let x0 = (cx + sx0).max(0);
            let x1 = (cx + sx1).min(fb_width as i32 - 1);
            if x0 > x1 {
                continue;
            }
            for x in x0..=x1 {
                let dx = x - cx;
                let ang = atan2_tenths_cw(dx, dy);
                let rel = (ang + rel_offset) % 3600;
                if rel > sweep_ang {
                    continue;
                }
                let color = if has_active && rel <= active_ang {
                    if let Some((ca, ccol)) = crit_zone
                        && rel >= ca
                    {
                        ccol
                    } else if let Some((wa, wcol)) = warn_zone
                        && rel >= wa
                    {
                        wcol
                    } else {
                        style.active_fg
                    }
                } else if style.show_zones_on_track {
                    let r2 = (dx as u32).wrapping_mul(dx as u32) + dy_sq;
                    if r2 >= r_zone_sq {
                        if let Some((ca, ccol)) = crit_zone
                            && rel >= ca
                        {
                            ccol
                        } else if let Some((wa, wcol)) = warn_zone
                            && rel >= wa
                        {
                            wcol
                        } else {
                            style.track_bg
                        }
                    } else {
                        style.track_bg
                    }
                } else {
                    style.track_bg
                };
                let off = row_off + (x as usize) * 2;
                dst[off] = color[0];
                dst[off + 1] = color[1];
            }
        }
    }

    // Optional dial needle + center pivot hub.
    let hub_r = if let Some(needle_col) = style.needle {
        let needle_ang = (start_ang + active_ang) % 3600;
        let (cos_q15, sin_q15) = cos_sin_tenths_q15(needle_ang);
        let tip_len = (r_out - thick / 3).max(2);
        let tail_len = (r_in / 5).min(8);
        let x1 = cx + (tip_len * cos_q15) / 32768;
        let y1 = cy + (tip_len * sin_q15) / 32768;
        let x0 = cx - (tail_len * cos_q15) / 32768;
        let y0 = cy - (tail_len * sin_q15) / 32768;
        let nw = if style.needle_width == 0 {
            ((thick as usize) / 4).max(2)
        } else {
            style.needle_width
        };
        draw_thick_line_rgb565(
            dst, stride, fb_width, fb_height, x0, y0, x1, y1, nw, needle_col,
        );
        let hr = (nw + 2).min((r_in as usize).max(2));
        draw_filled_disc_rgb565(dst, stride, fb_width, fb_height, cx, cy, hr, needle_col);
        hr as i32
    } else {
        0
    };

    // Optional center KPI readout and secondary caption.
    if center_value.is_none() && caption.is_none() {
        return;
    }
    let inner_d = (r_in.max(0) as usize) * 2;
    let cap_scale = if inner_d >= 160 { 2 } else { 1 };
    let (cap_w, cap_h) = match caption {
        Some(c) if !c.is_empty() => measure_text_px(c, cap_scale),
        _ => (0, 0),
    };

    let (val_w, val_h, big_style_opt, text_scale) = match center_value {
        Some(v) if !v.is_empty() => {
            if style.use_big_digits {
                let target_h = if style.value_height > 0 {
                    style.value_height
                } else {
                    let base_h = match style.sweep {
                        GaugeSweep::Semicircle180 => (r_in.max(0) as usize * 2) / 5,
                        GaugeSweep::Arc270 => (r_in.max(0) as usize * 3) / 5,
                    };
                    base_h.clamp(12, 64)
                };
                // Shrink digit height smoothly if the text would overflow the inner opening.
                let max_text_w = ((r_in.max(0) as usize) * 7) / 4;
                let mut h_try = target_h.max(9);
                let mut bst = BigDigitStyle::from_height(h_try, style.value_fg);
                let mut dims = measure_big_digits_rgb565(v, bst);
                while max_text_w > 0 && dims.0 > max_text_w && h_try > 9 {
                    h_try = ((h_try * 3) / 4).max(9);
                    bst = BigDigitStyle::from_height(h_try, style.value_fg);
                    dims = measure_big_digits_rgb565(v, bst);
                }
                (dims.0, dims.1, Some(bst), 1usize)
            } else {
                let mut sc = if style.value_height >= 24 {
                    3
                } else if style.value_height >= 16 || inner_d >= 96 {
                    2
                } else {
                    1
                };
                let max_text_w = ((r_in.max(0) as usize) * 7) / 4;
                let mut dims = measure_text_px(v, sc);
                while sc > 1 && max_text_w > 0 && dims.0 > max_text_w {
                    sc -= 1;
                    dims = measure_text_px(v, sc);
                }
                (dims.0, dims.1, None, sc)
            }
        }
        _ => (0, 0, None, 1),
    };

    let gap_y = if val_h > 0 && cap_h > 0 { 4 } else { 0 };
    let block_h = val_h + gap_y + cap_h;
    let block_top: i32 = match (style.sweep, style.needle.is_some()) {
        (GaugeSweep::Arc270, true) => cy + hub_r + 4,
        (GaugeSweep::Arc270, false) => cy - (block_h as i32) / 2,
        (GaugeSweep::Semicircle180, true) => cy - hub_r - (block_h as i32) - 4,
        (GaugeSweep::Semicircle180, false) => cy - (block_h as i32) - 2,
    };

    if let Some(v) = center_value
        && val_w > 0
        && val_h > 0
    {
        let vx = cx - (val_w as i32) / 2;
        if vx >= 0 && block_top >= 0 {
            if let Some(bst) = big_style_opt {
                draw_big_digits_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    vx as usize,
                    block_top as usize,
                    v,
                    bst,
                );
            } else {
                draw_text_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    vx as usize,
                    block_top as usize,
                    v,
                    text_scale,
                    style.value_fg,
                    None,
                );
            }
        }
    }

    if let Some(c) = caption
        && cap_w > 0
        && cap_h > 0
    {
        let cap_x = cx - (cap_w as i32) / 2;
        let cap_y = block_top + (val_h + gap_y) as i32;
        if cap_x >= 0 && cap_y >= 0 {
            draw_text_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                cap_x as usize,
                cap_y as usize,
                c,
                cap_scale,
                style.caption_fg,
                None,
            );
        }
    }
}

/// Computes `(|Gx| + |Gy|) >> 2` (clamped to `0..=255`, where a full-contrast `0 → 255` step edge
/// produces `255`) from separable vertical `[1, 2, 1]` sums `(s_l, s_r)` and biased `[-1, 0, +1]`
/// diffs `(d_l, d_m, d_r)`.
#[inline(always)]
const fn sobel_mag_from_cols(s_l: u32, s_r: u32, d_l: u32, d_m: u32, d_r: u32) -> u8 {
    let gx = (s_r as i32) - (s_l as i32);
    let gy = (d_l + (d_m << 1) + d_r) as i32 - 1024;
    let mag = (gx.unsigned_abs() + gy.unsigned_abs()) >> 2;
    if mag > 255 { 255 } else { mag as u8 }
}

/// Separable 3×3 integer Sobel edge magnitude row kernel (`((|Gx| + |Gy|) >> 2).min(255)`) on `R8`
/// luma, using 32-bit SWAR vertical `[1, 2, 1]` / `[-1, 0, +1]` column steps (4 pixels per step,
/// clamped borders, zero line buffer, zero floats, zero `unsafe`).
pub fn sobel_mag_r8_row(top: &[u8], mid: &[u8], bot: &[u8], dst: &mut [u8], width: usize) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let mid = &mid[..width];
    let bot = &bot[..width];
    let dst = &mut dst[..width];

    #[inline(always)]
    const fn col_sd(t: u8, m: u8, b: u8) -> (u32, u32) {
        (
            t as u32 + ((m as u32) << 1) + b as u32,
            (b as u32 + 256) - t as u32,
        )
    }

    if width == 1 {
        let (s0, d0) = col_sd(top[0], mid[0], bot[0]);
        dst[0] = sobel_mag_from_cols(s0, s0, d0, d0, d0);
        return;
    }

    let (mut s0, mut d0) = col_sd(top[0], mid[0], bot[0]);
    let (mut s1, mut d1) = col_sd(top[1], mid[1], bot[1]);
    dst[0] = sobel_mag_from_cols(s0, s1, d0, d0, d1);

    const MASK: u32 = 0x00FF_00FF;
    const BIAS: u32 = 0x0100_0100;
    let rem_in = width - 2;
    let bulk_quads = rem_in / 4;
    let bulk_in_end = 2 + bulk_quads * 4;

    let (t_quads, _) = top[2..bulk_in_end].as_chunks::<4>();
    let (m_quads, _) = mid[2..bulk_in_end].as_chunks::<4>();
    let (b_quads, _) = bot[2..bulk_in_end].as_chunks::<4>();
    let (d_quads, _) = dst[1..1 + bulk_quads * 4].as_chunks_mut::<4>();

    for (((out, t), m), b) in d_quads.iter_mut().zip(t_quads).zip(m_quads).zip(b_quads) {
        let tw = u32::from_le_bytes(*t);
        let mw = u32::from_le_bytes(*m);
        let bw = u32::from_le_bytes(*b);

        let te = tw & MASK;
        let me = mw & MASK;
        let be = bw & MASK;
        let to = (tw >> 8) & MASK;
        let mo = (mw >> 8) & MASK;
        let bo = (bw >> 8) & MASK;

        let se = te + (me << 1) + be;
        let so = to + (mo << 1) + bo;
        let de = (be + BIAS) - te;
        let d_o = (bo + BIAS) - to;

        let s2 = se & 0xFFFF;
        let s3 = so & 0xFFFF;
        let s4 = se >> 16;
        let s5 = so >> 16;

        let d2 = de & 0xFFFF;
        let d3 = d_o & 0xFFFF;
        let d4 = de >> 16;
        let d5 = d_o >> 16;

        let o0 = sobel_mag_from_cols(s0, s2, d0, d1, d2);
        let o1 = sobel_mag_from_cols(s1, s3, d1, d2, d3);
        let o2 = sobel_mag_from_cols(s2, s4, d2, d3, d4);
        let o3 = sobel_mag_from_cols(s3, s5, d3, d4, d5);
        *out = [o0, o1, o2, o3];

        s0 = s4;
        s1 = s5;
        d0 = d4;
        d1 = d5;
    }

    for x in bulk_in_end..width {
        let (s2, d2) = col_sd(top[x], mid[x], bot[x]);
        dst[x - 1] = sobel_mag_from_cols(s0, s2, d0, d1, d2);
        s0 = s1;
        s1 = s2;
        d0 = d1;
        d1 = d2;
    }

    dst[width - 1] = sobel_mag_from_cols(s0, s1, d0, d1, d1);
}

/// Row-band helper: separable 3×3 integer Sobel edge magnitude (`((|Gx| + |Gy|) >> 2).min(255)`)
/// on `R8` luma over rows `y_range` with clamped borders and exact N-core split parity.
///
/// `dst_band` covers only rows `y_range` (row `y` at `(y - y_range.start) * dst_stride`).
#[allow(clippy::too_many_arguments)]
pub fn sobel_mag_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let max_y = height - 1;
    let start = y_range.start;
    for y in y_range {
        let y_top = y.saturating_sub(1);
        let y_mid = y.min(max_y);
        let y_bot = (y + 1).min(max_y);
        sobel_mag_r8_row(
            &src[y_top * src_stride..],
            &src[y_mid * src_stride..],
            &src[y_bot * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Single-pass 3×3 SWAR focus-peaking row kernel: computes integer Sobel edge magnitude
/// `((|Gx| + |Gy|) >> 2).min(255)` from three `R8` luma rows in registers and paints `highlight`
/// directly onto `dst_rgb565` wherever `mag >= threshold`.
///
/// Non-edge 4-pixel spans perform zero destination reads and zero destination writes.
/// Endianness-agnostic (works identically for LE `RGBP` and BE `RGBR`). Zero floats, zero alloc,
/// zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn focus_peaking_rgb565_row(
    top: &[u8],
    mid: &[u8],
    bot: &[u8],
    dst_rgb565: &mut [u8],
    width: usize,
    threshold: u8,
    highlight: [u8; 2],
) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let mid = &mid[..width];
    let bot = &bot[..width];
    let dst = &mut dst_rgb565[..width * 2];

    #[inline(always)]
    const fn col_sd(t: u8, m: u8, b: u8) -> (u32, u32) {
        (
            t as u32 + ((m as u32) << 1) + b as u32,
            (b as u32 + 256) - t as u32,
        )
    }

    if width == 1 {
        let (s0, d0) = col_sd(top[0], mid[0], bot[0]);
        if sobel_mag_from_cols(s0, s0, d0, d0, d0) >= threshold {
            dst[0] = highlight[0];
            dst[1] = highlight[1];
        }
        return;
    }

    let (mut s0, mut d0) = col_sd(top[0], mid[0], bot[0]);
    let (mut s1, mut d1) = col_sd(top[1], mid[1], bot[1]);
    if sobel_mag_from_cols(s0, s1, d0, d0, d1) >= threshold {
        dst[0] = highlight[0];
        dst[1] = highlight[1];
    }

    const MASK: u32 = 0x00FF_00FF;
    const BIAS: u32 = 0x0100_0100;
    let rem_in = width - 2;
    let bulk_quads = rem_in / 4;
    let bulk_in_end = 2 + bulk_quads * 4;

    let (t_quads, _) = top[2..bulk_in_end].as_chunks::<4>();
    let (m_quads, _) = mid[2..bulk_in_end].as_chunks::<4>();
    let (b_quads, _) = bot[2..bulk_in_end].as_chunks::<4>();
    let (d_octs, _) = dst[2..2 + bulk_quads * 8].as_chunks_mut::<8>();

    for (((out8, t), m), b) in d_octs.iter_mut().zip(t_quads).zip(m_quads).zip(b_quads) {
        let tw = u32::from_le_bytes(*t);
        let mw = u32::from_le_bytes(*m);
        let bw = u32::from_le_bytes(*b);

        let te = tw & MASK;
        let me = mw & MASK;
        let be = bw & MASK;
        let to = (tw >> 8) & MASK;
        let mo = (mw >> 8) & MASK;
        let bo = (bw >> 8) & MASK;

        let se = te + (me << 1) + be;
        let so = to + (mo << 1) + bo;
        let de = (be + BIAS) - te;
        let d_o = (bo + BIAS) - to;

        let s2 = se & 0xFFFF;
        let s3 = so & 0xFFFF;
        let s4 = se >> 16;
        let s5 = so >> 16;

        let d2 = de & 0xFFFF;
        let d3 = d_o & 0xFFFF;
        let d4 = de >> 16;
        let d5 = d_o >> 16;

        let m0 = sobel_mag_from_cols(s0, s2, d0, d1, d2);
        let m1 = sobel_mag_from_cols(s1, s3, d1, d2, d3);
        let m2 = sobel_mag_from_cols(s2, s4, d2, d3, d4);
        let m3 = sobel_mag_from_cols(s3, s5, d3, d4, d5);

        if m0 >= threshold || m1 >= threshold || m2 >= threshold || m3 >= threshold {
            if m0 >= threshold {
                out8[0] = highlight[0];
                out8[1] = highlight[1];
            }
            if m1 >= threshold {
                out8[2] = highlight[0];
                out8[3] = highlight[1];
            }
            if m2 >= threshold {
                out8[4] = highlight[0];
                out8[5] = highlight[1];
            }
            if m3 >= threshold {
                out8[6] = highlight[0];
                out8[7] = highlight[1];
            }
        }

        s0 = s4;
        s1 = s5;
        d0 = d4;
        d1 = d5;
    }

    for x in bulk_in_end..width {
        let (s2, d2) = col_sd(top[x], mid[x], bot[x]);
        if sobel_mag_from_cols(s0, s2, d0, d1, d2) >= threshold {
            let off = (x - 1) * 2;
            dst[off] = highlight[0];
            dst[off + 1] = highlight[1];
        }
        s0 = s1;
        s1 = s2;
        d0 = d1;
        d1 = d2;
    }

    if sobel_mag_from_cols(s0, s1, d0, d1, d1) >= threshold {
        let off = (width - 1) * 2;
        dst[off] = highlight[0];
        dst[off + 1] = highlight[1];
    }
}

/// Row-band helper: live camera focus-peaking overlay directly onto an `RGB565` preview band from
/// an `R8` luma plane over rows `y_range` with exact N-core split parity.
///
/// Zero intermediate Sobel buffer, zero floats, zero allocation, zero `unsafe`, endianness-agnostic.
#[allow(clippy::too_many_arguments)]
pub fn focus_peaking_rgb565_band(
    luma: &[u8],
    luma_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    threshold: u8,
    highlight: [u8; 2],
    y_range: Range<usize>,
) {
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let max_y = height - 1;
    let start = y_range.start;
    for y in y_range {
        let y_top = y.saturating_sub(1);
        let y_mid = y.min(max_y);
        let y_bot = (y + 1).min(max_y);
        focus_peaking_rgb565_row(
            &luma[y_top * luma_stride..],
            &luma[y_mid * luma_stride..],
            &luma[y_bot * luma_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            threshold,
            highlight,
        );
    }
}

/// Pure-integer Tenengrad (`Gx^2 + Gy^2`) & L1 Sobel sharpness summary accumulated by
/// [`focus_sharpness_r8_band`].
///
/// Band workers accumulate independent [`FocusSharpness`] summaries and combine them bit-exactly
/// with [`FocusSharpness::merge`] (exact associative/commutative N-core reduction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusSharpness {
    /// Sum of squared Sobel gradients `Gx^2 + Gy^2` (Tenengrad energy) over all ROI pixels.
    pub energy_sum: u64,
    /// Sum of L1 Sobel gradient magnitudes `|Gx| + |Gy|` over all ROI pixels.
    pub grad_sum: u64,
    /// Peak normalized Sobel magnitude `((|Gx| + |Gy|) >> 2).min(255)` observed in the ROI.
    pub max_mag: u8,
    /// Number of ROI pixels accumulated.
    pub pixel_count: u32,
}

impl Default for FocusSharpness {
    fn default() -> Self {
        Self::empty()
    }
}

impl FocusSharpness {
    /// Identity element for [`Self::merge`].
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            energy_sum: 0,
            grad_sum: 0,
            max_mag: 0,
            pixel_count: 0,
        }
    }

    /// Returns `true` when zero pixels were accumulated.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.pixel_count == 0
    }

    /// Merges `other` into `self` in place (exact N-core band reduction).
    #[inline(always)]
    pub fn merge(&mut self, other: &Self) {
        *self = self.merged(*other);
    }

    /// Returns the exact associative combination of `self` and `other`.
    #[inline(always)]
    pub const fn merged(self, other: Self) -> Self {
        Self {
            energy_sum: self.energy_sum.saturating_add(other.energy_sum),
            grad_sum: self.grad_sum.saturating_add(other.grad_sum),
            max_mag: if self.max_mag >= other.max_mag {
                self.max_mag
            } else {
                other.max_mag
            },
            pixel_count: self.pixel_count.saturating_add(other.pixel_count),
        }
    }

    /// Mean Tenengrad gradient energy `Gx^2 + Gy^2` per pixel (`0..=2_080_800`), computed using
    /// pure 32-bit shift-and-divide (zero `__udivdi3`, zero floats).
    #[inline(always)]
    pub const fn mean_energy(&self) -> u32 {
        if self.pixel_count == 0 {
            return 0;
        }
        let mut num = self.energy_sum;
        let mut den = self.pixel_count;
        while num > u32::MAX as u64 && den > 1 {
            num >>= 1;
            den >>= 1;
        }
        if num > u32::MAX as u64 {
            return u32::MAX;
        }
        (num as u32) / den
    }

    /// Mean normalized Sobel magnitude `((|Gx| + |Gy|) >> 2)` per pixel (`0..=510`), computed
    /// using pure 32-bit shift-and-divide (zero `__udivdi3`, zero floats).
    #[inline(always)]
    pub const fn mean_mag(&self) -> u32 {
        if self.pixel_count == 0 {
            return 0;
        }
        let mut num = self.grad_sum >> 2;
        let mut den = self.pixel_count;
        while num > u32::MAX as u64 && den > 1 {
            num >>= 1;
            den >>= 1;
        }
        if num > u32::MAX as u64 {
            return u32::MAX;
        }
        (num as u32) / den
    }
}

#[inline(always)]
const fn sobel_energy_grad(s_l: u32, s_r: u32, d_l: u32, d_m: u32, d_r: u32) -> (u32, u32, u8) {
    let gx = (s_r as i32) - (s_l as i32);
    let gy = (d_l + (d_m << 1) + d_r) as i32 - 1024;
    let ax = gx.unsigned_abs();
    let ay = gy.unsigned_abs();
    let e = ax * ax + ay * ay;
    let g = ax + ay;
    let m = g >> 2;
    (e, g, if m > 255 { 255 } else { m as u8 })
}

/// Pure-integer Tenengrad (`Gx^2 + Gy^2`) & L1 Sobel sharpness score over an `R8` luma ROI
/// (`x_range` × `y_range`, clamped cleanly to `0..width` × `0..height`) with 4-pixel 32-bit SWAR
/// column sums and exact N-core associative reduction via [`FocusSharpness::merge`].
///
/// Uses clamped-edge 3×3 Sobel gradients matching [`sobel_mag_r8_band`]. Partitioning `y_range`
/// at any split points and merging produces bit-identical results. Zero floats, zero 64-bit
/// division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn focus_sharpness_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    x_range: Range<usize>,
    y_range: Range<usize>,
) -> FocusSharpness {
    if width == 0 || height == 0 {
        return FocusSharpness::empty();
    }
    let x0 = x_range.start.min(width);
    let x1 = x_range.end.min(width);
    let y0 = y_range.start.min(height);
    let y1 = y_range.end.min(height);
    if x0 >= x1 || y0 >= y1 {
        return FocusSharpness::empty();
    }

    #[inline(always)]
    const fn col_sd(t: u8, m: u8, b: u8) -> (u32, u32) {
        (
            t as u32 + ((m as u32) << 1) + b as u32,
            (b as u32 + 256) - t as u32,
        )
    }

    let max_x = width - 1;
    let max_y = height - 1;
    let mut energy_sum = 0u64;
    let mut grad_sum = 0u64;
    let mut max_mag = 0u8;
    let mut pixel_count = 0u32;

    const MASK: u32 = 0x00FF_00FF;
    const BIAS: u32 = 0x0100_0100;

    for y in y0..y1 {
        let top = &src[y.saturating_sub(1) * src_stride..][..width];
        let mid = &src[y * src_stride..][..width];
        let bot = &src[(y + 1).min(max_y) * src_stride..][..width];

        let mut s_prev = col_sd(
            top[x0.saturating_sub(1)],
            mid[x0.saturating_sub(1)],
            bot[x0.saturating_sub(1)],
        );
        let mut s_cur = col_sd(top[x0], mid[x0], bot[x0]);

        // Bulk 4-pixel interior SWAR loop where x + 1 is strictly inside `0..width`.
        let bulk_end_x = x1.min(max_x);
        let bulk_count = bulk_end_x.saturating_sub(x0);
        let bulk_quads = bulk_count / 4;
        let bulk_stop = x0 + bulk_quads * 4;

        let (t_quads, _) = top[x0 + 1..bulk_stop + 1].as_chunks::<4>();
        let (m_quads, _) = mid[x0 + 1..bulk_stop + 1].as_chunks::<4>();
        let (b_quads, _) = bot[x0 + 1..bulk_stop + 1].as_chunks::<4>();

        for ((t, m), b) in t_quads.iter().zip(m_quads).zip(b_quads) {
            let tw = u32::from_le_bytes(*t);
            let mw = u32::from_le_bytes(*m);
            let bw = u32::from_le_bytes(*b);

            let te = tw & MASK;
            let me = mw & MASK;
            let be = bw & MASK;
            let to = (tw >> 8) & MASK;
            let mo = (mw >> 8) & MASK;
            let bo = (bw >> 8) & MASK;

            let se = te + (me << 1) + be;
            let so = to + (mo << 1) + bo;
            let de = (be + BIAS) - te;
            let d_o = (bo + BIAS) - to;

            let c0 = (se & 0xFFFF, de & 0xFFFF);
            let c1 = (so & 0xFFFF, d_o & 0xFFFF);
            let c2 = (se >> 16, de >> 16);
            let c3 = (so >> 16, d_o >> 16);

            let (e0, g0, m0) = sobel_energy_grad(s_prev.0, c0.0, s_prev.1, s_cur.1, c0.1);
            let (e1, g1, m1) = sobel_energy_grad(s_cur.0, c1.0, s_cur.1, c0.1, c1.1);
            let (e2, g2, m2) = sobel_energy_grad(c0.0, c2.0, c0.1, c1.1, c2.1);
            let (e3, g3, m3) = sobel_energy_grad(c1.0, c3.0, c1.1, c2.1, c3.1);

            energy_sum += (e0 + e1 + e2 + e3) as u64;
            grad_sum += (g0 + g1 + g2 + g3) as u64;
            let mm = m0.max(m1).max(m2).max(m3);
            if mm > max_mag {
                max_mag = mm;
            }

            s_prev = c2;
            s_cur = c3;
        }

        for x in bulk_stop..x1 {
            let xr = (x + 1).min(max_x);
            let s_next = col_sd(top[xr], mid[xr], bot[xr]);
            let (e, g, m) = sobel_energy_grad(s_prev.0, s_next.0, s_prev.1, s_cur.1, s_next.1);
            energy_sum += e as u64;
            grad_sum += g as u64;
            if m > max_mag {
                max_mag = m;
            }
            s_prev = s_cur;
            s_cur = s_next;
        }

        pixel_count = pixel_count.saturating_add((x1 - x0) as u32);
    }

    FocusSharpness {
        energy_sum,
        grad_sum,
        max_mag,
        pixel_count,
    }
}

/// Styling options for [`draw_horizon_rgb565`] and [`Rgb565Canvas::horizon`] — a pure-integer
/// artificial-horizon / IMU attitude indicator widget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HorizonStyle {
    /// Upper sky fill color (`RGB565` in framebuffer byte order).
    pub sky_bg: [u8; 2],
    /// Lower ground fill color (`RGB565` in framebuffer byte order).
    pub ground_bg: [u8; 2],
    /// Horizon dividing line color.
    pub horizon_fg: [u8; 2],
    /// Rotated pitch ladder rung color (`±5°`..`±30°`).
    pub ladder_fg: [u8; 2],
    /// Fixed center aircraft / level reticle color.
    pub reticle_fg: [u8; 2],
    /// Optional 1-pixel contrast outline behind the fixed reticle (`None` = no outline).
    pub reticle_outline: Option<[u8; 2]>,
    /// Optional 1-pixel outer bezel/frame border (`None` = borderless).
    pub border: Option<[u8; 2]>,
    /// Half-height pitch range in degrees (clamped to `15..=90`, default `45` → `±45°`).
    pub pitch_range_deg: u16,
    /// When `true`, renders rotated pitch ladder rungs at `5°` intervals.
    pub show_pitch_ladder: bool,
    /// When `true`, clips the horizon dial to an inscribed circle (for round instrument dials).
    pub circular: bool,
}

impl HorizonStyle {
    /// Aviation-style blue-sky / warm-earth / amber-reticle default palette for `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            sky_bg: order.rgb(28, 108, 196),
            ground_bg: order.rgb(124, 76, 36),
            horizon_fg: order.rgb(248, 252, 255),
            ladder_fg: order.rgb(224, 236, 248),
            reticle_fg: order.rgb(252, 212, 32),
            reticle_outline: Some(order.rgb(12, 16, 24)),
            border: Some(order.rgb(180, 192, 208)),
            pitch_range_deg: 45,
            show_pitch_ladder: true,
            circular: false,
        }
    }
}

/// Pure-integer, zero-allocation, zero-float, zero-`unsafe` IMU artificial-horizon / attitude
/// widget for `RGB565` framebuffers.
///
/// Takes `roll_cdeg` and `pitch_cdeg` in hundredths of a degree (positive `roll_cdeg` = banking
/// right, positive `pitch_cdeg` = nose up, matching fixed-point complementary IMU filters).
/// Uses our Q15 `sin`/`cos` LUT + analytical per-scanline sky/ground SWAR span splitting (at most
/// 2 SWAR row fills per scanline, zero per-pixel trig), rotated pitch ladder rungs (`±5°..±30°`),
/// fixed center aircraft reticle, and optional inscribed circular bezel mask.
///
/// Endianness-agnostic; clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_horizon_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    roll_cdeg: i32,
    pitch_cdeg: i32,
    style: HorizonStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }
    let ww = x_end - x;
    let wh = y_end - y;
    let cx_rel = (ww / 2) as i32;
    let cy_rel = (wh / 2) as i32;
    let cx = x as i32 + cx_rel;
    let cy = y as i32 + cy_rel;

    // Positive roll_cdeg (bank right) rotates the horizon counter-clockwise on screen.
    let roll_tenths = (-roll_cdeg).div_euclid(10).rem_euclid(3600) as u32;
    let (tx, ty) = cos_sin_tenths_q15(roll_tenths);
    // Ground-side normal (clockwise 90° from horizon tangent t): (0, +32767) at roll = 0.
    let nx = -ty;
    let ny = tx;

    let pitch_span_deg = (style.pitch_range_deg.clamp(15, 90)) as i32;
    let half_h = (wh / 2).clamp(1, 1024) as i32;
    let pitch_clamped = pitch_cdeg.clamp(-9000, 9000);
    // 1/128-pixel sub-pixel pitch shift in Q15 (pure 32-bit, zero i64 division).
    let pitch_q7 = (pitch_clamped * half_h * 128) / (pitch_span_deg * 100);
    let pitch_q15 = pitch_q7 << 8;

    let min_dim = ww.min(wh);
    let rad = (min_dim / 2) as i32;
    let rad_sq = (rad as u32) * (rad as u32);

    // 1. Sky/ground split fill via analytical per-scanline crossing + 32-bit SWAR row fills.
    for py in y..y_end {
        let dy = py as i32 - cy;
        let (row_x0, row_x1) = if style.circular {
            let dy_sq = (dy as u32).wrapping_mul(dy as u32);
            if dy_sq > rad_sq {
                continue;
            }
            let dx_max = isqrt_u32(rad_sq - dy_sq) as i32;
            let lx = (cx - dx_max).max(x as i32);
            let rx = (cx + dx_max).min(x_end as i32 - 1);
            if lx > rx {
                continue;
            }
            (lx, rx)
        } else {
            (x as i32, x_end as i32 - 1)
        };

        let dx_lo = row_x0 - cx;
        let dx_hi = row_x1 - cx;
        let c = dy.saturating_mul(ny).saturating_sub(pitch_q15);

        if nx == 0 {
            let col = if c < 0 { style.sky_bg } else { style.ground_bg };
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                row_x0 as usize,
                py,
                (row_x1 - row_x0 + 1) as usize,
                1,
                col,
            );
        } else if nx > 0 {
            let sky_end_dx = c.saturating_neg().saturating_sub(1).div_euclid(nx);
            if sky_end_dx >= dx_hi {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    row_x0 as usize,
                    py,
                    (row_x1 - row_x0 + 1) as usize,
                    1,
                    style.sky_bg,
                );
            } else if sky_end_dx < dx_lo {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    row_x0 as usize,
                    py,
                    (row_x1 - row_x0 + 1) as usize,
                    1,
                    style.ground_bg,
                );
            } else {
                let split_x = cx + sky_end_dx;
                let sky_w = (split_x - row_x0 + 1) as usize;
                let gnd_x = (split_x + 1) as usize;
                let gnd_w = (row_x1 - split_x) as usize;
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    row_x0 as usize,
                    py,
                    sky_w,
                    1,
                    style.sky_bg,
                );
                if gnd_w > 0 {
                    fill_rect_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        gnd_x,
                        py,
                        gnd_w,
                        1,
                        style.ground_bg,
                    );
                }
            }
        } else {
            let p = -nx;
            let gnd_end_dx = c.div_euclid(p);
            if gnd_end_dx >= dx_hi {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    row_x0 as usize,
                    py,
                    (row_x1 - row_x0 + 1) as usize,
                    1,
                    style.ground_bg,
                );
            } else if gnd_end_dx < dx_lo {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    row_x0 as usize,
                    py,
                    (row_x1 - row_x0 + 1) as usize,
                    1,
                    style.sky_bg,
                );
            } else {
                let split_x = cx + gnd_end_dx;
                let gnd_w = (split_x - row_x0 + 1) as usize;
                let sky_x = (split_x + 1) as usize;
                let sky_w = (row_x1 - split_x) as usize;
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    row_x0 as usize,
                    py,
                    gnd_w,
                    1,
                    style.ground_bg,
                );
                if sky_w > 0 {
                    fill_rect_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        sky_x,
                        py,
                        sky_w,
                        1,
                        style.sky_bg,
                    );
                }
            }
        }
    }

    // Borrow the tight widget sub-slice so all line/ladder/reticle draws clip strictly inside
    // `(x, y, ww, wh)` with zero bleed and respect minimal `sub_canvas` slice lengths.
    let sub_start = y * stride + x * 2;
    let sub_end = (y_end - 1) * stride + x_end * 2;
    let sub = &mut dst[sub_start..sub_end];

    let pitch_px = pitch_q7 >> 7;
    let line_clip_r = if style.circular {
        (rad * 4) / 5
    } else {
        (ww + wh) as i32
    };

    // 2. Crisp horizon dividing line.
    let h_half = if style.circular {
        let p_abs = pitch_px.unsigned_abs();
        if p_abs < rad as u32 {
            isqrt_u32(rad_sq - p_abs * p_abs) as i32
        } else {
            0
        }
    } else {
        (ww + wh) as i32
    };
    if h_half > 0 {
        let hx = cx_rel + (pitch_px * nx) / 32768;
        let hy = cy_rel + (pitch_px * ny) / 32768;
        let dx_h = (h_half * tx) / 32768;
        let dy_h = (h_half * ty) / 32768;
        draw_line_rgb565(
            sub,
            stride,
            ww,
            wh,
            hx - dx_h,
            hy - dy_h,
            hx + dx_h,
            hy + dy_h,
            style.horizon_fg,
        );
    }

    // 3. Rotated pitch ladder rungs at ±5°, ±10°, ±15°, ±20°, ±25°, ±30°.
    if style.show_pitch_ladder && min_dim >= 32 {
        let major_half = ((min_dim * 3) / 20).max(4) as i32;
        let minor_half = ((min_dim * 3) / 40).max(2) as i32;
        let max_off = if style.circular {
            (rad * 3) / 4
        } else {
            ((wh * 2) / 5) as i32
        };

        for deg in [-30i32, -25, -20, -15, -10, -5, 5, 10, 15, 20, 25, 30] {
            let deg_px = (deg * half_h) / pitch_span_deg;
            let off_n = pitch_px - deg_px;
            if off_n.abs() > max_off || off_n.abs() > line_clip_r {
                continue;
            }
            let rung_half = if deg % 10 == 0 {
                major_half
            } else {
                minor_half
            };
            let rx = cx_rel + (off_n * nx) / 32768;
            let ry = cy_rel + (off_n * ny) / 32768;
            let dx_r = (rung_half * tx) / 32768;
            let dy_r = (rung_half * ty) / 32768;
            draw_line_rgb565(
                sub,
                stride,
                ww,
                wh,
                rx - dx_r,
                ry - dy_r,
                rx + dx_r,
                ry + dy_r,
                style.ladder_fg,
            );
        }
    }

    // 4. Fixed center aircraft / level reticle (wings + downward tips + center dot).
    let wing_outer = ((min_dim * 7) / 32).max(6).min(ww / 2);
    let wing_inner = ((min_dim * 2) / 32)
        .max(3)
        .min(wing_outer.saturating_sub(2));
    let bar_h = if min_dim >= 96 { 3 } else { 2 };
    let tick_h = (bar_h + 2).min(wh / 6);
    let cy_u = cy_rel as usize;
    let cx_u = cx_rel as usize;
    let bar_y = cy_u.saturating_sub(bar_h / 2);

    let draw_reticle = |buf: &mut [u8], pad: usize, col: [u8; 2]| {
        let lw_x = cx_u.saturating_sub(wing_outer + pad);
        let lw_end = cx_u.saturating_sub(wing_inner.saturating_sub(pad));
        if lw_end > lw_x {
            fill_rect_rgb565(
                buf,
                stride,
                ww,
                wh,
                lw_x,
                bar_y.saturating_sub(pad),
                lw_end - lw_x,
                bar_h + pad * 2,
                col,
            );
        }
        // Left inner downward tick
        let lt_x = cx_u.saturating_sub(wing_inner + bar_h / 2 + pad);
        fill_rect_rgb565(
            buf,
            stride,
            ww,
            wh,
            lt_x,
            bar_y.saturating_sub(pad),
            bar_h + pad * 2,
            tick_h + pad * 2,
            col,
        );
        // Right wing
        let rw_x = cx_u + wing_inner.saturating_sub(pad);
        let rw_end = (cx_u + wing_outer + pad).min(ww);
        if rw_end > rw_x {
            fill_rect_rgb565(
                buf,
                stride,
                ww,
                wh,
                rw_x,
                bar_y.saturating_sub(pad),
                rw_end - rw_x,
                bar_h + pad * 2,
                col,
            );
        }
        // Right inner downward tick
        let rt_x = cx_u + wing_inner.saturating_sub(bar_h / 2 + pad);
        fill_rect_rgb565(
            buf,
            stride,
            ww,
            wh,
            rt_x,
            bar_y.saturating_sub(pad),
            bar_h + pad * 2,
            tick_h + pad * 2,
            col,
        );
        // Center dot
        let dot_s = bar_h + pad * 2;
        fill_rect_rgb565(
            buf,
            stride,
            ww,
            wh,
            cx_u.saturating_sub(dot_s / 2),
            cy_u.saturating_sub(dot_s / 2),
            dot_s,
            dot_s,
            col,
        );
    };

    if let Some(ol) = style.reticle_outline {
        draw_reticle(sub, 1, ol);
    }
    draw_reticle(sub, 0, style.reticle_fg);

    // 5. Optional outer border / circular bezel ring.
    if let Some(border_col) = style.border {
        if style.circular && rad >= 3 {
            let r_in_b = (rad - 1) as u32;
            let r_in_sq = r_in_b * r_in_b;
            for py in y..y_end {
                let dy = py as i32 - cy;
                let dy_sq = (dy as u32).wrapping_mul(dy as u32);
                if dy_sq > rad_sq {
                    continue;
                }
                let dx_out = isqrt_u32(rad_sq - dy_sq) as i32;
                let dx_in = if dy_sq < r_in_sq {
                    isqrt_u32(r_in_sq - 1 - dy_sq) as i32 + 1
                } else {
                    0
                };
                let row_off = py * stride;
                if dx_in == 0 {
                    let lx = (cx - dx_out).max(x as i32) as usize;
                    let rx = (cx + dx_out).min(x_end as i32 - 1) as usize;
                    if rx >= lx {
                        fill_rect_rgb565(
                            dst,
                            stride,
                            fb_width,
                            fb_height,
                            lx,
                            py,
                            rx - lx + 1,
                            1,
                            border_col,
                        );
                    }
                } else {
                    for &(a, b) in &[(-dx_out, -dx_in), (dx_in, dx_out)] {
                        let lx = (cx + a).max(x as i32);
                        let rx = (cx + b).min(x_end as i32 - 1);
                        for px in lx..=rx {
                            let off = row_off + (px as usize) * 2;
                            dst[off] = border_col[0];
                            dst[off + 1] = border_col[1];
                        }
                    }
                }
            }
        } else {
            draw_rect_outline_rgb565(
                dst, stride, fb_width, fb_height, x, y, ww, wh, 1, border_col,
            );
        }
    }
}

/// Branchless 3-element sort returning `(min, mid, max)`.
#[inline(always)]
const fn sort3_u8(a: u8, b: u8, c: u8) -> (u8, u8, u8) {
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    let (b, c) = if b <= c { (b, c) } else { (c, b) };
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    (a, b, c)
}

/// Branchless median of 3 bytes (`min(max(a, b), max(min(a, b), c))`).
#[inline(always)]
const fn median3_u8(a: u8, b: u8, c: u8) -> u8 {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let t = if lo >= c { lo } else { c };
    if hi <= t { hi } else { t }
}

/// Exact 9-element median from 3 already-sorted vertical columns `(lo, md, hi)` using only 10
/// comparisons (`median3(max(lo), median3(md), min(hi))`).
#[inline(always)]
const fn median_from_3_sorted_cols(c0: (u8, u8, u8), c1: (u8, u8, u8), c2: (u8, u8, u8)) -> u8 {
    let max_lo = {
        let t = if c0.0 >= c1.0 { c0.0 } else { c1.0 };
        if t >= c2.0 { t } else { c2.0 }
    };
    let med_md = median3_u8(c0.1, c1.1, c2.1);
    let min_hi = {
        let t = if c0.2 <= c1.2 { c0.2 } else { c1.2 };
        if t <= c2.2 { t } else { c2.2 }
    };
    median3_u8(max_lo, med_md, min_hi)
}

/// Pure-integer 3×3 median filter row kernel on `R8` luma for salt-and-pepper / hot-pixel camera
/// denoise.
///
/// Uses sliding-column sorted triples (13 comparisons per output pixel instead of 19, 4 pixels
/// unrolled per step, clamped borders, zero line buffer, zero allocation, zero floats, zero
/// `unsafe`).
pub fn median_3x3_r8_row(top: &[u8], mid: &[u8], bot: &[u8], dst: &mut [u8], width: usize) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let mid = &mid[..width];
    let bot = &bot[..width];
    let dst = &mut dst[..width];

    if width == 1 {
        let c0 = sort3_u8(top[0], mid[0], bot[0]);
        dst[0] = c0.1;
        return;
    }

    let mut c0 = sort3_u8(top[0], mid[0], bot[0]);
    let mut c1 = sort3_u8(top[1], mid[1], bot[1]);
    dst[0] = median_from_3_sorted_cols(c0, c0, c1);

    let rem_in = width - 2;
    let bulk_quads = rem_in / 4;
    let bulk_in_end = 2 + bulk_quads * 4;

    let (t_quads, _) = top[2..bulk_in_end].as_chunks::<4>();
    let (m_quads, _) = mid[2..bulk_in_end].as_chunks::<4>();
    let (b_quads, _) = bot[2..bulk_in_end].as_chunks::<4>();
    let (d_quads, _) = dst[1..1 + bulk_quads * 4].as_chunks_mut::<4>();

    for (((out, t), m), b) in d_quads.iter_mut().zip(t_quads).zip(m_quads).zip(b_quads) {
        let c2 = sort3_u8(t[0], m[0], b[0]);
        let c3 = sort3_u8(t[1], m[1], b[1]);
        let c4 = sort3_u8(t[2], m[2], b[2]);
        let c5 = sort3_u8(t[3], m[3], b[3]);

        let o0 = median_from_3_sorted_cols(c0, c1, c2);
        let o1 = median_from_3_sorted_cols(c1, c2, c3);
        let o2 = median_from_3_sorted_cols(c2, c3, c4);
        let o3 = median_from_3_sorted_cols(c3, c4, c5);
        *out = [o0, o1, o2, o3];

        c0 = c4;
        c1 = c5;
    }

    for x in bulk_in_end..width {
        let c2 = sort3_u8(top[x], mid[x], bot[x]);
        dst[x - 1] = median_from_3_sorted_cols(c0, c1, c2);
        c0 = c1;
        c1 = c2;
    }

    dst[width - 1] = median_from_3_sorted_cols(c0, c1, c1);
}

/// Row-band helper: pure-integer 3×3 median filter (`R8` salt-and-pepper / hot-pixel denoise)
/// over rows `y_range` with clamped borders and exact N-core split parity.
///
/// `dst_band` covers only rows `y_range` (row `y` at `(y - y_range.start) * dst_stride`).
/// Zero allocation, zero floats, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn median_3x3_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let max_y = height - 1;
    let start = y_range.start;
    for y in y_range {
        let y_top = y.saturating_sub(1);
        let y_mid = y.min(max_y);
        let y_bot = (y + 1).min(max_y);
        median_3x3_r8_row(
            &src[y_top * src_stride..],
            &src[y_mid * src_stride..],
            &src[y_bot * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// 32-bit SWAR inclusive horizontal prefix-sum row kernel on `R8` luma:
/// `dst[x] = sum_{i=0..=x} src[i]` (4 pixels per aligned `u32` load, zero allocation, zero
/// `unsafe`).
///
/// `src` must hold at least `width` bytes; `dst` at least `width` `u32` elements.
pub fn prefix_sum_r8_row(src: &[u8], dst: &mut [u32], width: usize) {
    if width == 0 {
        return;
    }
    let src = &src[..width];
    let dst = &mut dst[..width];
    let mut acc = 0u32;

    let (src_quads, src_tail) = src.as_chunks::<4>();
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();
    for (d4, s4) in dst_quads.iter_mut().zip(src_quads) {
        let w = u32::from_le_bytes(*s4);
        let p0 = acc + (w & 0xFF);
        let p1 = p0 + ((w >> 8) & 0xFF);
        let p2 = p1 + ((w >> 16) & 0xFF);
        let p3 = p2 + (w >> 24);
        *d4 = [p0, p1, p2, p3];
        acc = p3;
    }
    for (d, &s) in dst_tail.iter_mut().zip(src_tail) {
        acc += s as u32;
        *d = acc;
    }
}

/// Single-pass 32-bit SWAR 2D integral image (summed-area table) builder over an `R8` plane
/// (`width × height`), writing inclusive prefix sums `sat[y * sat_stride + x] = sum_{0..=x, 0..=y}
/// src` directly into `sat`.
///
/// Overflow-free in `u32` up to `16.7` megapixels (`4096 × 4096 × 255 < u32::MAX`). Pair with
/// [`integral_rect_r8`] and [`integral_rect_mean_r8`] for `O(1)` region brightness / contrast
/// queries. Zero heap allocation, zero floats, zero `unsafe`.
pub fn integral_image_r8(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    sat: &mut [u32],
    sat_stride: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    prefix_sum_r8_row(&src[..width], &mut sat[..width], width);

    for y in 1..height {
        let src_row = &src[y * src_stride..][..width];
        let (prev_part, curr_part) = sat.split_at_mut(y * sat_stride);
        let prev_row = &prev_part[(y - 1) * sat_stride..][..width];
        let curr_row = &mut curr_part[..width];

        let mut acc = 0u32;
        let (src_quads, src_tail) = src_row.as_chunks::<4>();
        let (prev_quads, prev_tail) = prev_row.as_chunks::<4>();
        let (curr_quads, curr_tail) = curr_row.as_chunks_mut::<4>();

        for ((c4, p4), s4) in curr_quads.iter_mut().zip(prev_quads).zip(src_quads) {
            let w = u32::from_le_bytes(*s4);
            let r0 = acc + (w & 0xFF);
            let r1 = r0 + ((w >> 8) & 0xFF);
            let r2 = r1 + ((w >> 16) & 0xFF);
            let r3 = r2 + (w >> 24);
            acc = r3;
            *c4 = [r0 + p4[0], r1 + p4[1], r2 + p4[2], r3 + p4[3]];
        }
        for ((c, &p), &s) in curr_tail.iter_mut().zip(prev_tail).zip(src_tail) {
            acc += s as u32;
            *c = acc + p;
        }
    }
}

/// `O(1)` rectangular region sum query over a 2D `R8` integral image built by
/// [`integral_image_r8`].
///
/// Clips `rect` cleanly to `(width, height)` and returns `0` when the clipped region is empty.
#[inline(always)]
pub fn integral_rect_r8(
    sat: &[u32],
    sat_stride: usize,
    width: usize,
    height: usize,
    rect: CanvasRect,
) -> u32 {
    let x0 = rect.x.min(width);
    let y0 = rect.y.min(height);
    let x1 = rect.x.saturating_add(rect.w).min(width);
    let y1 = rect.y.saturating_add(rect.h).min(height);
    if x0 >= x1 || y0 >= y1 {
        return 0;
    }
    let rx = x1 - 1;
    let ry = y1 - 1;
    let mut sum = sat[ry * sat_stride + rx];
    if x0 > 0 {
        sum = sum.wrapping_sub(sat[ry * sat_stride + (x0 - 1)]);
    }
    if y0 > 0 {
        sum = sum.wrapping_sub(sat[(y0 - 1) * sat_stride + rx]);
    }
    if x0 > 0 && y0 > 0 {
        sum = sum.wrapping_add(sat[(y0 - 1) * sat_stride + (x0 - 1)]);
    }
    sum
}

/// `O(1)` rounded mean `R8` brightness query (`0..=255`) over a 2D integral image built by
/// [`integral_image_r8`], using pure 32-bit integer division (zero floats, zero `__udivdi3`).
#[inline(always)]
pub fn integral_rect_mean_r8(
    sat: &[u32],
    sat_stride: usize,
    width: usize,
    height: usize,
    rect: CanvasRect,
) -> u8 {
    let x0 = rect.x.min(width);
    let y0 = rect.y.min(height);
    let x1 = rect.x.saturating_add(rect.w).min(width);
    let y1 = rect.y.saturating_add(rect.h).min(height);
    if x0 >= x1 || y0 >= y1 {
        return 0;
    }
    let area = ((x1 - x0) * (y1 - y0)) as u32;
    let sum = integral_rect_r8(sat, sat_stride, width, height, rect);
    ((sum.saturating_add(area >> 1)) / area).min(255) as u8
}

/// Styling options for [`draw_heading_tape_rgb565`] and [`Rgb565Canvas::heading_tape`] — a
/// compact 2D scrolling compass / heading tape HUD widget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadingTapeStyle {
    /// Background strip fill (`RGB565` in framebuffer byte order).
    pub bg: [u8; 2],
    /// Optional 1-pixel outer border (`None` = borderless).
    pub border: Option<[u8; 2]>,
    /// Minor (`5°`) and intermediate (`15°`/`30°`) tick/label color.
    pub tick_fg: [u8; 2],
    /// Cardinal (`N`/`E`/`S`/`W`) tick and label color.
    pub cardinal_fg: [u8; 2],
    /// Intercardinal (`NE`/`SE`/`SW`/`NW`) tick and label color.
    pub intercardinal_fg: [u8; 2],
    /// Center lubber caret color.
    pub caret_fg: [u8; 2],
    /// Center numeric degree pill fill color.
    pub pill_bg: [u8; 2],
    /// Optional 1-pixel outline around the center numeric degree pill.
    pub pill_border: Option<[u8; 2]>,
    /// Center numeric degree text color.
    pub pill_fg: [u8; 2],
    /// Integer 8×8 text scale (`>= 1`).
    pub scale: usize,
    /// Horizontal field of view spanned by the tape in degrees (clamped `30..=180`, default `90`).
    pub fov_deg: u16,
    /// When `true`, draws a centered opaque numeric `000°–359°` pill above the lubber caret.
    pub show_degree_pill: bool,
}

impl HeadingTapeStyle {
    /// Clean high-contrast dark instrument tape default palette for `order` and text `scale`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order, scale: usize) -> Self {
        Self {
            bg: order.rgb(16, 22, 32),
            border: Some(order.rgb(72, 88, 112)),
            tick_fg: order.rgb(160, 176, 196),
            cardinal_fg: order.rgb(252, 212, 32),
            intercardinal_fg: order.rgb(112, 212, 248),
            caret_fg: order.rgb(252, 212, 32),
            pill_bg: order.rgb(8, 12, 18),
            pill_border: Some(order.rgb(252, 212, 32)),
            pill_fg: order.rgb(248, 252, 255),
            scale: if scale == 0 { 1 } else { scale },
            fov_deg: 90,
            show_degree_pill: true,
        }
    }
}

/// Compact 2D scrolling compass / heading tape widget for `RGB565` framebuffers.
///
/// Takes `heading_cdeg` in hundredths of a degree (normalized modulo `36000` → `0.00°..359.99°`,
/// matching fixed-point magnetometer / CORDIC heading filters), renders a scrolling
/// `N`/`NE`/`E`/`SE`/`S`/`SW`/`W`/`NW` + `5°`/`15°`/`30°` tick tape, center triangular lubber
/// caret, and optional centered numeric `000°–359°` degree pill — designed to sit directly above
/// [`draw_horizon_rgb565`].
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`,
/// endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_heading_tape_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    heading_cdeg: i32,
    style: HeadingTapeStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }
    let ww = x_end - x;
    let wh = y_end - y;
    let sc = style.scale.max(1);
    let h_cdeg = heading_cdeg.rem_euclid(36000);

    // 1. Background fill.
    fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, style.bg);

    // Borrow tight sub-slice so ticks, labels, caret, and pill clip strictly inside `(x, y, ww, wh)`.
    let sub_start = y * stride + x * 2;
    let sub_end = (y_end - 1) * stride + x_end * 2;
    let sub = &mut dst[sub_start..sub_end];

    let inset = usize::from(style.border.is_some());
    let base_y = wh.saturating_sub(inset + 1);
    let major_h = (wh / 4).max(4).min(wh.saturating_sub(inset * 2));
    let mid_h = ((major_h * 3) / 4).clamp(3.min(major_h), major_h);
    let minor_h = (major_h / 2).clamp(2.min(mid_h), mid_h);
    let label_h = 8 * sc;
    let label_y = base_y.saturating_sub(major_h + label_h + 1).max(inset + 1);
    let can_draw_labels = base_y > major_h + label_h + inset;

    let fov_deg = (style.fov_deg.clamp(30, 180)) as i32;
    let half_fov_cdeg = (fov_deg * 100) / 2;
    let cx = (ww / 2) as i32;
    let half_w = (ww / 2).clamp(1, 2048) as i32;

    // 2. Scrolling 5° tick marks and cardinal / intercardinal / 30° labels.
    let min_deg_off = -(fov_deg / 2) - 5;
    let max_deg_off = (fov_deg / 2) + 5;
    let center_deg_floor = (h_cdeg / 500) * 5;
    let px_per_15deg = (1500 * half_w) / half_fov_cdeg;
    let show_num_30 = px_per_15deg >= (14 * sc as i32);

    let mut d_off = min_deg_off;
    while d_off <= max_deg_off {
        let tick_deg = (center_deg_floor + d_off).rem_euclid(360);
        let tick_cdeg = tick_deg * 100;
        let mut delta_cdeg = tick_cdeg - h_cdeg;
        if delta_cdeg > 18000 {
            delta_cdeg -= 36000;
        } else if delta_cdeg < -18000 {
            delta_cdeg += 36000;
        }

        let tx = cx + (delta_cdeg * half_w) / half_fov_cdeg;
        if tx >= inset as i32 && tx < (ww.saturating_sub(inset)) as i32 {
            let tx_u = tx as usize;
            let (th, tcol, label_opt): (usize, [u8; 2], Option<&str>) = match tick_deg {
                0 => (major_h, style.cardinal_fg, Some("N")),
                45 => (mid_h, style.intercardinal_fg, Some("NE")),
                90 => (major_h, style.cardinal_fg, Some("E")),
                135 => (mid_h, style.intercardinal_fg, Some("SE")),
                180 => (major_h, style.cardinal_fg, Some("S")),
                225 => (mid_h, style.intercardinal_fg, Some("SW")),
                270 => (major_h, style.cardinal_fg, Some("W")),
                315 => (mid_h, style.intercardinal_fg, Some("NW")),
                d if d % 15 == 0 => (mid_h, style.tick_fg, None),
                _ => (minor_h, style.tick_fg, None),
            };

            let ty0 = base_y.saturating_sub(th);
            draw_vline_rgb565(sub, stride, ww, wh, tx_u, ty0, th, tcol);

            if can_draw_labels {
                if let Some(lbl) = label_opt {
                    let (lw, _) = measure_text_px(lbl, sc);
                    let lx = tx - (lw as i32) / 2;
                    if lx >= inset as i32 && (lx as usize) + lw <= ww.saturating_sub(inset) {
                        draw_text_rgb565(
                            sub,
                            stride,
                            ww,
                            wh,
                            lx as usize,
                            label_y,
                            lbl,
                            sc,
                            tcol,
                            None,
                        );
                    }
                } else if show_num_30 && tick_deg % 30 == 0 {
                    let d2 = tick_deg / 10;
                    let buf = [b'0' + (d2 / 10) as u8, b'0' + (d2 % 10) as u8];
                    if let Ok(lbl) = core::str::from_utf8(&buf) {
                        let (lw, _) = measure_text_px(lbl, sc);
                        let lx = tx - (lw as i32) / 2;
                        if lx >= inset as i32 && (lx as usize) + lw <= ww.saturating_sub(inset) {
                            draw_text_rgb565(
                                sub,
                                stride,
                                ww,
                                wh,
                                lx as usize,
                                label_y,
                                lbl,
                                sc,
                                style.tick_fg,
                                None,
                            );
                        }
                    }
                }
            }
        }
        d_off += 5;
    }

    // 3. Center lubber caret pointing at current heading (symmetric upright triangle).
    let caret_h = (major_h.min(6) + sc.saturating_sub(1)).max(3);
    let tip_y = base_y.saturating_sub(caret_h);
    let cx_u = ww / 2;
    for r in 0..=caret_h {
        let sx = cx_u.saturating_sub(r);
        let sw = (r * 2 + 1).min(ww.saturating_sub(sx));
        if sw > 0 {
            fill_rect_rgb565(sub, stride, ww, wh, sx, tip_y + r, sw, 1, style.caret_fg);
        }
    }

    // 4. Optional centered numeric 000°-359° degree pill above the caret.
    if style.show_degree_pill && ww >= 30 * sc && wh >= label_h + 4 {
        let deg_round = ((h_cdeg + 50) / 100) % 360;
        let digits = [
            b'0' + (deg_round / 100) as u8,
            b'0' + ((deg_round / 10) % 10) as u8,
            b'0' + (deg_round % 10) as u8,
        ];
        if let Ok(deg_str) = core::str::from_utf8(&digits) {
            let (tw, th) = measure_text_px(deg_str, sc);
            let deg_ring = (3 * sc).min(6);
            let deg_gap = sc;
            let pad_x = 4 * sc;
            let pad_y = 2 * sc;
            let pw = (tw + deg_gap + deg_ring + pad_x * 2).min(ww.saturating_sub(inset * 2));
            let ph = (th + pad_y * 2).min(wh.saturating_sub(inset * 2));
            let px = (ww.saturating_sub(pw)) / 2;
            let py = inset + 1;
            fill_rect_rgb565(sub, stride, ww, wh, px, py, pw, ph, style.pill_bg);
            if let Some(pb) = style.pill_border {
                draw_rect_outline_rgb565(sub, stride, ww, wh, px, py, pw, ph, 1, pb);
            }
            let text_x = px + pad_x;
            let text_y = py + (ph.saturating_sub(th)) / 2;
            draw_text_rgb565(
                sub,
                stride,
                ww,
                wh,
                text_x,
                text_y,
                deg_str,
                sc,
                style.pill_fg,
                None,
            );
            let ring_x = text_x + tw + deg_gap;
            if ring_x + deg_ring < px + pw {
                draw_hollow_box_rgb565(
                    sub,
                    stride,
                    ww,
                    wh,
                    ring_x,
                    text_y,
                    deg_ring,
                    1,
                    style.pill_fg,
                );
            }
        }
    }

    // 5. Optional outer tape border.
    if let Some(bcol) = style.border {
        draw_rect_outline_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, 1, bcol);
    }
}

#[inline(always)]
const fn morph_op2<const DILATE: bool>(a: u8, b: u8) -> u8 {
    if DILATE {
        if a >= b { a } else { b }
    } else if a <= b {
        a
    } else {
        b
    }
}

#[inline(always)]
const fn morph_op3<const DILATE: bool>(a: u8, b: u8, c: u8) -> u8 {
    morph_op2::<DILATE>(morph_op2::<DILATE>(a, b), c)
}

fn morph_3x3_r8_row_impl<const DILATE: bool>(
    top: &[u8],
    mid: &[u8],
    bot: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let mid = &mid[..width];
    let bot = &bot[..width];
    let dst = &mut dst[..width];

    if width == 1 {
        dst[0] = morph_op3::<DILATE>(top[0], mid[0], bot[0]);
        return;
    }

    let mut c0 = morph_op3::<DILATE>(top[0], mid[0], bot[0]);
    let mut c1 = morph_op3::<DILATE>(top[1], mid[1], bot[1]);
    dst[0] = morph_op2::<DILATE>(c0, c1);

    let rem_in = width - 2;
    let bulk_quads = rem_in / 4;
    let bulk_in_end = 2 + bulk_quads * 4;

    let (t_quads, _) = top[2..bulk_in_end].as_chunks::<4>();
    let (m_quads, _) = mid[2..bulk_in_end].as_chunks::<4>();
    let (b_quads, _) = bot[2..bulk_in_end].as_chunks::<4>();
    let (d_quads, _) = dst[1..1 + bulk_quads * 4].as_chunks_mut::<4>();

    for (((out, t), m), b) in d_quads.iter_mut().zip(t_quads).zip(m_quads).zip(b_quads) {
        let c2 = morph_op3::<DILATE>(t[0], m[0], b[0]);
        let c3 = morph_op3::<DILATE>(t[1], m[1], b[1]);
        let c4 = morph_op3::<DILATE>(t[2], m[2], b[2]);
        let c5 = morph_op3::<DILATE>(t[3], m[3], b[3]);

        // Share overlapping horizontal pairs (p12, p34) -> 3.5 compares/px total.
        let p12 = morph_op2::<DILATE>(c1, c2);
        let p34 = morph_op2::<DILATE>(c3, c4);
        let o0 = morph_op2::<DILATE>(c0, p12);
        let o1 = morph_op2::<DILATE>(p12, c3);
        let o2 = morph_op2::<DILATE>(c2, p34);
        let o3 = morph_op2::<DILATE>(p34, c5);
        *out = [o0, o1, o2, o3];

        c0 = c4;
        c1 = c5;
    }

    for x in bulk_in_end..width {
        let c2 = morph_op3::<DILATE>(top[x], mid[x], bot[x]);
        dst[x - 1] = morph_op3::<DILATE>(c0, c1, c2);
        c0 = c1;
        c1 = c2;
    }

    dst[width - 1] = morph_op2::<DILATE>(c0, c1);
}

#[allow(clippy::too_many_arguments)]
fn morph_3x3_r8_band_impl<const DILATE: bool>(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let max_y = height - 1;
    let start = y_range.start;
    for y in y_range {
        let y_top = y.saturating_sub(1);
        let y_mid = y.min(max_y);
        let y_bot = (y + 1).min(max_y);
        morph_3x3_r8_row_impl::<DILATE>(
            &src[y_top * src_stride..],
            &src[y_mid * src_stride..],
            &src[y_bot * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Separable 3×3 morphological erosion (`min`) row kernel on `R8` luma/masks (3.5 compares/px via
/// sliding column minima + shared horizontal pairs, clamped borders, zero line buffer, zero
/// allocation, zero `unsafe`).
pub fn erode_3x3_r8_row(top: &[u8], mid: &[u8], bot: &[u8], dst: &mut [u8], width: usize) {
    morph_3x3_r8_row_impl::<false>(top, mid, bot, dst, width);
}

/// Separable 3×3 morphological dilation (`max`) row kernel on `R8` luma/masks (3.5 compares/px
/// via sliding column maxima + shared horizontal pairs, clamped borders, zero line buffer, zero
/// allocation, zero `unsafe`).
pub fn dilate_3x3_r8_row(top: &[u8], mid: &[u8], bot: &[u8], dst: &mut [u8], width: usize) {
    morph_3x3_r8_row_impl::<true>(top, mid, bot, dst, width);
}

/// Row-band helper: separable 3×3 morphological erosion (`min`) on `R8` over rows `y_range` with
/// clamped borders and exact N-core split parity.
#[allow(clippy::too_many_arguments)]
pub fn erode_3x3_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    morph_3x3_r8_band_impl::<false>(
        src, src_stride, width, height, dst_band, dst_stride, y_range,
    );
}

/// Row-band helper: separable 3×3 morphological dilation (`max`) on `R8` over rows `y_range` with
/// clamped borders and exact N-core split parity.
#[allow(clippy::too_many_arguments)]
pub fn dilate_3x3_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    morph_3x3_r8_band_impl::<true>(
        src, src_stride, width, height, dst_band, dst_stride, y_range,
    );
}

#[inline(always)]
const fn contrast_stretch_scale_q16(lo: u8, hi: u8) -> u32 {
    let span = (hi - lo) as u32;
    ((255u32 << 16) + (span >> 1)) / span
}

#[inline(always)]
const fn contrast_stretch_one(v: u8, lo: u8, span_u8: u8, scale_q16: u32) -> u8 {
    let clamped = v.saturating_sub(lo);
    let d = if clamped < span_u8 { clamped } else { span_u8 } as u32;
    let y = (d * scale_q16 + 0x8000) >> 16;
    if y > 255 { 255 } else { y as u8 }
}

/// Pure-integer linear contrast stretch row kernel on `R8` remapping `[lo, hi] → [0, 255]` via a
/// single Q16 reciprocal multiply (`(d * scale_q16 + 0x8000) >> 16`, 4-pixel unrolled branchless
/// inner loop, zero per-pixel division, zero floats, zero allocation, zero `unsafe`).
///
/// When `hi <= lo` or `(lo, hi) == (0, 255)`, copies `src[..width]` unchanged into `dst[..width]`.
pub fn contrast_stretch_r8_row(src: &[u8], dst: &mut [u8], width: usize, lo: u8, hi: u8) {
    if width == 0 {
        return;
    }
    let src = &src[..width];
    let dst = &mut dst[..width];
    if hi <= lo || (lo == 0 && hi == 255) {
        dst.copy_from_slice(src);
        return;
    }
    let span_u8 = hi - lo;
    let scale_q16 = contrast_stretch_scale_q16(lo, hi);

    let (src_quads, src_tail) = src.as_chunks::<4>();
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();
    for (d4, s4) in dst_quads.iter_mut().zip(src_quads) {
        *d4 = [
            contrast_stretch_one(s4[0], lo, span_u8, scale_q16),
            contrast_stretch_one(s4[1], lo, span_u8, scale_q16),
            contrast_stretch_one(s4[2], lo, span_u8, scale_q16),
            contrast_stretch_one(s4[3], lo, span_u8, scale_q16),
        ];
    }
    for (d, &s) in dst_tail.iter_mut().zip(src_tail) {
        *d = contrast_stretch_one(s, lo, span_u8, scale_q16);
    }
}

/// Row-band helper: pure-integer linear contrast stretch `[lo, hi] → [0, 255]` over `R8` rows
/// `y_range` via Q16 reciprocal multiply (one 32-bit reciprocal computed per band, zero per-pixel
/// division, zero floats, zero allocation, zero `unsafe`, exact N-core split parity).
#[allow(clippy::too_many_arguments)]
pub fn contrast_stretch_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    lo: u8,
    hi: u8,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    if hi <= lo || (lo == 0 && hi == 255) {
        for y in y_range {
            dst_band[(y - start) * dst_stride..(y - start) * dst_stride + width]
                .copy_from_slice(&src[y * src_stride..y * src_stride + width]);
        }
        return;
    }
    let span_u8 = hi - lo;
    let scale_q16 = contrast_stretch_scale_q16(lo, hi);
    for y in y_range {
        let srow = &src[y * src_stride..y * src_stride + width];
        let drow = &mut dst_band[(y - start) * dst_stride..(y - start) * dst_stride + width];
        let (src_quads, src_tail) = srow.as_chunks::<4>();
        let (dst_quads, dst_tail) = drow.as_chunks_mut::<4>();
        for (d4, s4) in dst_quads.iter_mut().zip(src_quads) {
            *d4 = [
                contrast_stretch_one(s4[0], lo, span_u8, scale_q16),
                contrast_stretch_one(s4[1], lo, span_u8, scale_q16),
                contrast_stretch_one(s4[2], lo, span_u8, scale_q16),
                contrast_stretch_one(s4[3], lo, span_u8, scale_q16),
            ];
        }
        for (d, &s) in dst_tail.iter_mut().zip(src_tail) {
            *d = contrast_stretch_one(s, lo, span_u8, scale_q16);
        }
    }
}

/// Pixel operation for the 1-bpp page-addressed monochrome canvas [`Mono1Canvas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonoColor {
    /// Clear pixel bit (`0`).
    Off,
    /// Set pixel bit (`1`).
    On,
    /// Toggle pixel bit (`^= 1`, ideal for inverted selection bars and cursors).
    Invert,
}

#[inline(always)]
fn apply_mono_mask(byte: &mut u8, mask: u8, color: MonoColor) {
    match color {
        MonoColor::Off => *byte &= !mask,
        MonoColor::On => *byte |= mask,
        MonoColor::Invert => *byte ^= mask,
    }
}

/// Transposes an 8×8 row-major MSB-left glyph into 8 vertical page-addressed column bytes
/// (bit `0` = top row, bit `7` = bottom row).
#[inline(always)]
const fn transpose_8x8_to_page_cols(rows: &[u8; 8]) -> [u8; 8] {
    let mut cols = [0u8; 8];
    let mut c = 0usize;
    while c < 8 {
        let bit_src = 7 - c;
        let mut col_byte = 0u8;
        let mut r = 0usize;
        while r < 8 {
            col_byte |= ((rows[r] >> bit_src) & 1) << r;
            r += 1;
        }
        cols[c] = col_byte;
        c += 1;
    }
    cols
}

/// Zero-allocation, pure-integer `#![no_std]` 1-bpp monochrome HUD canvas using vertical
/// 8-pixel-per-byte page addressing (LSB = top pixel of each 8-row page, matching standard I2C/SPI
/// monochrome OLED controllers directly without a conversion pass).
///
/// Buffer layout: `pages = height.div_ceil(8)` pages of `stride` bytes (`stride >= width`), where
/// pixel `(x, y)` lives at `buf[(y >> 3) * stride + x]` bit `(y & 7)`.
pub struct Mono1Canvas<'a> {
    buf: &'a mut [u8],
    stride: usize,
    width: usize,
    height: usize,
}

impl core::fmt::Debug for Mono1Canvas<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Mono1Canvas")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("pages", &self.pages())
            .field("buf_len", &self.buf.len())
            .finish()
    }
}

impl<'a> Mono1Canvas<'a> {
    /// Creates a page-addressed 1-bpp monochrome canvas over `buf` (`stride >= width`,
    /// `buf.len() >= height.div_ceil(8) * stride`).
    pub fn new(buf: &'a mut [u8], stride: usize, width: usize, height: usize) -> Self {
        let pages = height.div_ceil(8);
        assert!(stride >= width, "Mono1Canvas stride must be >= width");
        assert!(
            buf.len() >= pages.saturating_mul(stride),
            "Mono1Canvas buffer too small for pages * stride"
        );
        Self {
            buf,
            stride,
            width,
            height,
        }
    }

    /// Creates a tightly packed (`stride == width`) page-addressed 1-bpp canvas (e.g. 1024 bytes
    /// for `128 × 64`, 512 bytes for `128 × 32`).
    #[inline(always)]
    pub fn new_packed(buf: &'a mut [u8], width: usize, height: usize) -> Self {
        Self::new(buf, width, width, height)
    }

    #[inline(always)]
    pub const fn width(&self) -> usize {
        self.width
    }

    #[inline(always)]
    pub const fn height(&self) -> usize {
        self.height
    }

    #[inline(always)]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    #[inline(always)]
    pub const fn pages(&self) -> usize {
        self.height.div_ceil(8)
    }

    #[inline(always)]
    pub fn buffer(&self) -> &[u8] {
        self.buf
    }

    #[inline(always)]
    pub fn buffer_mut(&mut self) -> &mut [u8] {
        self.buf
    }

    /// Clears the entire canvas to `color` using full-page byte operations.
    #[inline(always)]
    pub fn clear(&mut self, color: MonoColor) {
        self.fill_rect(0, 0, self.width, self.height, color);
    }

    /// Sets a single pixel `(x, y)` (cleanly clipped to `(0..width, 0..height)`).
    #[inline(always)]
    pub fn set_pixel(&mut self, x: i32, y: i32, color: MonoColor) {
        if x < 0 || y < 0 {
            return;
        }
        let (xu, yu) = (x as usize, y as usize);
        if xu >= self.width || yu >= self.height {
            return;
        }
        let off = (yu >> 3) * self.stride + xu;
        apply_mono_mask(&mut self.buf[off], 1u8 << (yu & 7), color);
    }

    /// Reads pixel `(x, y)` (`false` when out of bounds).
    #[inline(always)]
    pub fn get_pixel(&self, x: usize, y: usize) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let off = (y >> 3) * self.stride + x;
        ((self.buf[off] >> (y & 7)) & 1) != 0
    }

    /// Fills rectangle `(x, y, w, h)` using fast page-masked byte spans (up to 8 vertical pixels
    /// per byte operation, clipped cleanly to canvas bounds).
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: MonoColor) {
        let x_end = x.saturating_add(w).min(self.width);
        let y_end = y.saturating_add(h).min(self.height);
        if x >= x_end || y >= y_end {
            return;
        }
        let first_page = y >> 3;
        let last_page = (y_end - 1) >> 3;
        for p in first_page..=last_page {
            let lo_bit = if p == first_page { y & 7 } else { 0 };
            let hi_bit = if p == last_page { (y_end - 1) & 7 } else { 7 };
            let mask = ((0xFFu16 << lo_bit) & (0xFFu16 >> (7 - hi_bit))) as u8;
            let row = &mut self.buf[p * self.stride + x..p * self.stride + x_end];
            if mask == 0xFF {
                match color {
                    MonoColor::Off => row.fill(0x00),
                    MonoColor::On => row.fill(0xFF),
                    MonoColor::Invert => {
                        for b in row {
                            *b ^= 0xFF;
                        }
                    }
                }
            } else {
                match color {
                    MonoColor::Off => {
                        let inv = !mask;
                        for b in row {
                            *b &= inv;
                        }
                    }
                    MonoColor::On => {
                        for b in row {
                            *b |= mask;
                        }
                    }
                    MonoColor::Invert => {
                        for b in row {
                            *b ^= mask;
                        }
                    }
                }
            }
        }
    }

    /// Draws a horizontal line of `len` pixels starting at `(x, y)`.
    #[inline(always)]
    pub fn draw_hline(&mut self, x: usize, y: usize, len: usize, color: MonoColor) {
        self.fill_rect(x, y, len, 1, color);
    }

    /// Draws a vertical line of `len` pixels starting at `(x, y)`.
    #[inline(always)]
    pub fn draw_vline(&mut self, x: usize, y: usize, len: usize, color: MonoColor) {
        self.fill_rect(x, y, 1, len, color);
    }

    /// Draws an axis-aligned rectangle outline `(x, y, w, h)` with stroke `thickness`.
    pub fn draw_rect_outline(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        thickness: usize,
        color: MonoColor,
    ) {
        if w == 0 || h == 0 || thickness == 0 {
            return;
        }
        let t = thickness.min(w).min(h);
        if t * 2 >= w || t * 2 >= h {
            self.fill_rect(x, y, w, h, color);
            return;
        }
        self.fill_rect(x, y, w, t, color);
        self.fill_rect(x, y + h - t, w, t, color);
        let mid_h = h - t * 2;
        self.fill_rect(x, y + t, t, mid_h, color);
        self.fill_rect(x + w - t, y + t, t, mid_h, color);
    }

    /// Draws an integer Bresenham line from `(x0, y0)` to `(x1, y1)` (clipped cleanly to canvas).
    pub fn draw_line(&mut self, mut x0: i32, mut y0: i32, x1: i32, y1: i32, color: MonoColor) {
        if y0 == y1 {
            if y0 < 0 || y0 as usize >= self.height {
                return;
            }
            let lx = x0.min(x1).max(0);
            let rx = x0.max(x1).min(self.width as i32 - 1);
            if lx <= rx {
                self.fill_rect(lx as usize, y0 as usize, (rx - lx + 1) as usize, 1, color);
            }
            return;
        }
        if x0 == x1 {
            if x0 < 0 || x0 as usize >= self.width {
                return;
            }
            let ty = y0.min(y1).max(0);
            let by = y0.max(y1).min(self.height as i32 - 1);
            if ty <= by {
                self.fill_rect(x0 as usize, ty as usize, 1, (by - ty + 1) as usize, color);
            }
            return;
        }

        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            self.set_pixel(x0, y0, color);
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = err * 2;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    /// Renders ASCII text using the built-in 768-byte 8×8 bitmap font (`FONT_8X8_ASCII`) at
    /// `(x, y)` with integer `scale` (`>= 1`), returning `(width, height)`.
    ///
    /// At `scale == 1`, transposes each 8×8 glyph directly into vertical page column bytes for
    /// fast 8–16 byte writes per character (both page-aligned and arbitrary `y`).
    pub fn draw_text_8x8(
        &mut self,
        x: usize,
        y: usize,
        text: &str,
        scale: usize,
        fg: MonoColor,
        bg: Option<MonoColor>,
    ) -> (usize, usize) {
        let sc = scale.max(1);
        let (tw, th) = measure_text_px(text, sc);
        if tw == 0 || th == 0 {
            return (0, 0);
        }
        if let Some(bg_col) = bg {
            self.fill_rect(x, y, tw, th, bg_col);
        }
        let step = 8 * sc;
        let pages = self.pages();
        let last_page_mask: u8 = {
            let rem = self.height & 7;
            if rem == 0 {
                0xFF
            } else {
                ((1u16 << rem) - 1) as u8
            }
        };

        let mut cx = x;
        for &b in text.as_bytes() {
            if cx >= self.width {
                break;
            }
            let rows = glyph_8x8(b);
            if sc == 1 {
                if y < self.height {
                    let cols = transpose_8x8_to_page_cols(rows);
                    let page = y >> 3;
                    let y_bit = y & 7;
                    let max_c = 8.min(self.width - cx);
                    if y_bit == 0 {
                        let p_mask = if page + 1 == pages {
                            last_page_mask
                        } else {
                            0xFF
                        };
                        let base = page * self.stride + cx;
                        for (c, &col_bits) in cols.iter().take(max_c).enumerate() {
                            let m = col_bits & p_mask;
                            if m != 0 {
                                apply_mono_mask(&mut self.buf[base + c], m, fg);
                            }
                        }
                    } else {
                        let lo_page_mask = if page + 1 == pages {
                            last_page_mask
                        } else {
                            0xFF
                        };
                        let base0 = page * self.stride + cx;
                        let has_hi = page + 1 < pages;
                        let hi_page_mask = if page + 2 == pages {
                            last_page_mask
                        } else {
                            0xFF
                        };
                        let base1 = (page + 1) * self.stride + cx;
                        let hi_shift = 8 - y_bit;
                        for (c, &col_bits) in cols.iter().take(max_c).enumerate() {
                            let m0 = (col_bits << y_bit) & lo_page_mask;
                            if m0 != 0 {
                                apply_mono_mask(&mut self.buf[base0 + c], m0, fg);
                            }
                            if has_hi {
                                let m1 = (col_bits >> hi_shift) & hi_page_mask;
                                if m1 != 0 {
                                    apply_mono_mask(&mut self.buf[base1 + c], m1, fg);
                                }
                            }
                        }
                    }
                }
            } else {
                for (r, &row_bits) in rows.iter().enumerate() {
                    if row_bits == 0 {
                        continue;
                    }
                    let py = y + r * sc;
                    if py >= self.height {
                        break;
                    }
                    // Coalesce contiguous horizontal lit runs for fewer fill_rect calls.
                    let mut c = 0usize;
                    while c < 8 {
                        if ((row_bits >> (7 - c)) & 1) == 0 {
                            c += 1;
                            continue;
                        }
                        let start = c;
                        while c < 8 && ((row_bits >> (7 - c)) & 1) != 0 {
                            c += 1;
                        }
                        self.fill_rect(cx + start * sc, py, (c - start) * sc, sc, fg);
                    }
                }
            }
            cx = cx.saturating_add(step);
        }

        (tw, th)
    }

    /// Draws a crisp 1-bpp framed horizontal progress bar `(x, y, w, h)` with 1-pixel border and
    /// proportional inner fill (`value / max_value`), zero floats, zero 64-bit division.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_progress_bar(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        value: u32,
        max_value: u32,
        fg: MonoColor,
        bg: MonoColor,
    ) {
        if w == 0 || h == 0 {
            return;
        }
        self.fill_rect(x, y, w, h, bg);
        self.draw_rect_outline(x, y, w, h, 1, fg);
        if w <= 2 || h <= 2 || value == 0 || max_value == 0 {
            return;
        }
        let inner_w = (w - 2) as u32;
        let fill_w = scale_u32_tenths(value, max_value, inner_w) as usize;
        if fill_w > 0 {
            self.fill_rect(x + 1, y + 1, fill_w, h - 2, fg);
        }
    }

    /// Draws a 1-bpp monochrome scrolling sparkline chart over `samples` inside `(x, y, w, h)`
    /// mapped across `[min_val, max_val]`, with optional `bg` clear and optional `fill_under`
    /// area shading down to the baseline. Pure integer, zero floats, zero allocation.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_sparkline(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        samples: &[u16],
        min_val: u16,
        max_val: u16,
        fg: MonoColor,
        bg: Option<MonoColor>,
        fill_under: bool,
    ) {
        if w == 0 || h == 0 {
            return;
        }
        if let Some(bcol) = bg {
            self.fill_rect(x, y, w, h, bcol);
        }
        if samples.is_empty() {
            return;
        }
        let span = max_val.saturating_sub(min_val) as u32;
        let max_y_off = (h - 1) as u32;
        let base_y = y + h - 1;

        let map_y = |s: u16| -> usize {
            if span == 0 || h == 1 {
                return y + h / 2;
            }
            let clamped = s.clamp(min_val, max_val);
            let rel = (clamped - min_val) as u32;
            let up = ((rel * max_y_off) + (span >> 1)) / span;
            base_y.saturating_sub(up as usize)
        };

        let n = samples.len();
        if n == 1 {
            let py = map_y(samples[0]);
            if fill_under {
                self.fill_rect(x, py, w, base_y - py + 1, fg);
            } else {
                self.draw_hline(x, py, w, fg);
            }
            return;
        }

        let x_span = (w - 1) as u32;
        let n_den = (n - 1) as u32;
        let mut prev_x = x as i32;
        let mut prev_y = map_y(samples[0]) as i32;
        if fill_under {
            self.fill_rect(x, prev_y as usize, 1, base_y - prev_y as usize + 1, fg);
        } else {
            self.set_pixel(prev_x, prev_y, fg);
        }

        for (i, &s) in samples.iter().enumerate().skip(1) {
            let cur_x = (x + (((i as u32) * x_span + (n_den >> 1)) / n_den) as usize) as i32;
            let cur_y = map_y(s) as i32;
            if fill_under {
                let dx_total = (cur_x - prev_x).max(1);
                for px in prev_x..=cur_x {
                    let t = px - prev_x;
                    let interp_y = prev_y + ((cur_y - prev_y) * t) / dx_total;
                    let py_u = interp_y.clamp(y as i32, base_y as i32) as usize;
                    self.fill_rect(px as usize, py_u, 1, base_y - py_u + 1, fg);
                }
            } else {
                self.draw_line(prev_x, prev_y, cur_x, cur_y, fg);
            }
            prev_x = cur_x;
            prev_y = cur_y;
        }
    }

    /// Compares `prev` (matching `self.stride()`) against `self` via 32-bit word XOR and returns
    /// a dirty-page bitmask (`bit p == 1` iff vertical 8-row page `p` changed, up to 32 pages /
    /// 256 px height). Pairs directly with partial-page I2C/SPI monochrome display flushes.
    #[inline(always)]
    pub fn diff_pages_mask(&self, prev: &[u8]) -> u32 {
        mono1_diff_pages_mask(
            prev,
            self.stride,
            self.buf,
            self.stride,
            self.width,
            self.height,
        )
    }

    /// Same as [`Self::diff_pages_mask`] when `prev` has a different row `prev_stride`.
    #[inline(always)]
    pub fn diff_pages_mask_strided(&self, prev: &[u8], prev_stride: usize) -> u32 {
        mono1_diff_pages_mask(
            prev,
            prev_stride,
            self.buf,
            self.stride,
            self.width,
            self.height,
        )
    }

    /// Renders an `R8` grayscale camera/image plane (`self.width() × self.height()`, stride
    /// `src_stride`) directly into this 1-bpp page-addressed canvas using 4×4 ordered Bayer
    /// dithering.
    #[inline(always)]
    pub fn dither_r8(&mut self, src: &[u8], src_stride: usize) {
        r8_to_mono1_dither(
            src,
            src_stride,
            self.width,
            self.height,
            self.buf,
            self.stride,
        );
    }
}

/// 32-bit word-XOR dirty-page bitmask comparing two vertical 8-pixel-per-byte page-addressed
/// 1-bpp monochrome framebuffers (`width × height`).
///
/// Bit `p` (`0..pages.min(32)`) is set iff any visible pixel in page `p` differs between `prev`
/// and `curr` (unused high bits in a partial last page when `height % 8 != 0` are masked out).
/// Early-exits each page on the first differing 32-bit word. Zero allocation, zero `unsafe`.
pub fn mono1_diff_pages_mask(
    prev: &[u8],
    prev_stride: usize,
    curr: &[u8],
    curr_stride: usize,
    width: usize,
    height: usize,
) -> u32 {
    if width == 0 || height == 0 {
        return 0;
    }
    let pages = height.div_ceil(8);
    let check_pages = pages.min(32);
    let rem_bits = height & 7;
    let last_mask: u8 = if rem_bits == 0 {
        0xFF
    } else {
        ((1u16 << rem_bits) - 1) as u8
    };
    let last_mask_u32 = u32::from_le_bytes([last_mask; 4]);

    let mut dirty = 0u32;
    for p in 0..check_pages {
        let a = &prev[p * prev_stride..p * prev_stride + width];
        let b = &curr[p * curr_stride..p * curr_stride + width];
        let is_partial = p + 1 == pages && rem_bits != 0;
        let (a_quads, a_tail) = a.as_chunks::<4>();
        let (b_quads, b_tail) = b.as_chunks::<4>();
        let mut changed = false;

        if is_partial {
            for (qa, qb) in a_quads.iter().zip(b_quads) {
                let diff = (u32::from_le_bytes(*qa) ^ u32::from_le_bytes(*qb)) & last_mask_u32;
                if diff != 0 {
                    changed = true;
                    break;
                }
            }
            if !changed {
                for (&ba, &bb) in a_tail.iter().zip(b_tail) {
                    if ((ba ^ bb) & last_mask) != 0 {
                        changed = true;
                        break;
                    }
                }
            }
        } else {
            for (qa, qb) in a_quads.iter().zip(b_quads) {
                if u32::from_le_bytes(*qa) != u32::from_le_bytes(*qb) {
                    changed = true;
                    break;
                }
            }
            if !changed && a_tail != b_tail {
                changed = true;
            }
        }

        if changed {
            dirty |= 1u32 << p;
        }
    }
    dirty
}

/// 4×4 ordered Bayer dither thresholds (`B[y&3][x&3] * 16 + 8` in `8..=248`) for unbiased 1-bpp
/// `R8 -> Mono1` quantization (`0` -> 0% lit, `255` -> 100% lit, `128` -> exact 50% checkerboard).
const BAYER_4X4_MONO1_THR: [[u8; 4]; 4] = [
    [8, 136, 40, 168],
    [200, 72, 232, 104],
    [56, 184, 24, 152],
    [248, 120, 216, 88],
];

/// Page-band helper: 4×4 ordered Bayer dithered `R8` grayscale → vertical 8-pixel-per-byte
/// page-addressed 1-bpp monochrome buffer over vertical pages `page_range` (`0..height.div_ceil(8)`),
/// with exact N-core split parity.
///
/// Packs 4 columns × 8 rows (32 dithered pixels) per 32-bit store on full pages using constant
/// Bayer thresholds, zero floats, zero allocation, zero `unsafe`. Unused high bits on a partial
/// last page (`height % 8 != 0`) are always cleared to `0`.
#[allow(clippy::too_many_arguments)]
pub fn r8_to_mono1_dither_page_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_pages: &mut [u8],
    dst_stride: usize,
    page_range: Range<usize>,
) {
    if width == 0 || height == 0 || page_range.is_empty() {
        return;
    }
    let start_p = page_range.start;
    for p in page_range {
        let row_base = p * 8;
        if row_base >= height {
            break;
        }
        let rows_in_page = (height - row_base).min(8);
        let dpage = &mut dst_pages[(p - start_p) * dst_stride..(p - start_p) * dst_stride + width];

        if rows_in_page == 8 {
            let r0 = &src[row_base * src_stride..row_base * src_stride + width];
            let r1 = &src[(row_base + 1) * src_stride..(row_base + 1) * src_stride + width];
            let r2 = &src[(row_base + 2) * src_stride..(row_base + 2) * src_stride + width];
            let r3 = &src[(row_base + 3) * src_stride..(row_base + 3) * src_stride + width];
            let r4 = &src[(row_base + 4) * src_stride..(row_base + 4) * src_stride + width];
            let r5 = &src[(row_base + 5) * src_stride..(row_base + 5) * src_stride + width];
            let r6 = &src[(row_base + 6) * src_stride..(row_base + 6) * src_stride + width];
            let r7 = &src[(row_base + 7) * src_stride..(row_base + 7) * src_stride + width];

            let (q0, t0) = r0.as_chunks::<4>();
            let (q1, t1) = r1.as_chunks::<4>();
            let (q2, t2) = r2.as_chunks::<4>();
            let (q3, t3) = r3.as_chunks::<4>();
            let (q4, t4) = r4.as_chunks::<4>();
            let (q5, t5) = r5.as_chunks::<4>();
            let (q6, t6) = r6.as_chunks::<4>();
            let (q7, t7) = r7.as_chunks::<4>();
            let (dq, dt) = dpage.as_chunks_mut::<4>();

            for (i, d4) in dq.iter_mut().enumerate() {
                let mut out = [0u8; 4];
                let rows = [q0[i], q1[i], q2[i], q3[i], q4[i], q5[i], q6[i], q7[i]];
                for (r, row4) in rows.iter().enumerate() {
                    let thr = BAYER_4X4_MONO1_THR[r & 3];
                    let bit = 1u8 << r;
                    if row4[0] >= thr[0] {
                        out[0] |= bit;
                    }
                    if row4[1] >= thr[1] {
                        out[1] |= bit;
                    }
                    if row4[2] >= thr[2] {
                        out[2] |= bit;
                    }
                    if row4[3] >= thr[3] {
                        out[3] |= bit;
                    }
                }
                *d4 = out;
            }

            let tail_rows = [t0, t1, t2, t3, t4, t5, t6, t7];
            for (c, d) in dt.iter_mut().enumerate() {
                let mut b = 0u8;
                for (r, tr) in tail_rows.iter().enumerate() {
                    if tr[c] >= BAYER_4X4_MONO1_THR[r & 3][c] {
                        b |= 1u8 << r;
                    }
                }
                *d = b;
            }
        } else {
            dpage.fill(0);
            for r in 0..rows_in_page {
                let srow = &src[(row_base + r) * src_stride..(row_base + r) * src_stride + width];
                let thr = BAYER_4X4_MONO1_THR[r & 3];
                let bit = 1u8 << r;
                for (x, (&s, d)) in srow.iter().zip(dpage.iter_mut()).enumerate() {
                    if s >= thr[x & 3] {
                        *d |= bit;
                    }
                }
            }
        }
    }
}

/// 4×4 ordered Bayer dithered `R8` grayscale → 1-bpp vertical page-addressed monochrome buffer
/// (`width × height`), ideal for live camera previews on compact I2C/SPI monochrome displays.
///
/// Pure `#![no_std]`, zero floats, zero allocation, zero `unsafe`.
pub fn r8_to_mono1_dither(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    let pages = height.div_ceil(8);
    r8_to_mono1_dither_page_band(src, src_stride, width, height, dst, dst_stride, 0..pages);
}

/// Bin resolution for [`draw_histogram_rgb565`] and [`Rgb565Canvas::draw_histogram_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistogramBins {
    /// 16 coarse luma bins (`16` gray levels per bar — compact HUDs).
    Bins16,
    /// 32 medium luma bins (`8` gray levels per bar — balanced AE/Otsu monitor).
    Bins32,
    /// 64 fine luma bins (`4` gray levels per bar — high-detail distribution).
    Bins64,
}

impl HistogramBins {
    #[inline(always)]
    pub const fn count(self) -> usize {
        match self {
            Self::Bins16 => 16,
            Self::Bins32 => 32,
            Self::Bins64 => 64,
        }
    }
}

/// Styling options for [`draw_histogram_rgb565`] and [`Rgb565Canvas::draw_histogram_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistogramStyle {
    /// Downsampled bin count (`16`, `32`, or `64`).
    pub bins: HistogramBins,
    /// Background fill behind the histogram plot (`RGB565` in framebuffer byte order).
    pub bg: [u8; 2],
    /// Optional 1-pixel outer border (`None` = borderless).
    pub border: Option<[u8; 2]>,
    /// Histogram bar fill color (below `marker` when `high_fg` is set).
    pub bar_fg: [u8; 2],
    /// Optional distinct bar fill color for bins at/above `marker.0` (e.g. Otsu foreground class).
    pub high_fg: Option<[u8; 2]>,
    /// Optional 1-pixel vertical threshold marker `(luma_0_to_255, color)` — pairs directly with
    /// [`crate::isp::r8_otsu_threshold`].
    pub marker: Option<(u8, [u8; 2])>,
    /// Horizontal gap between bars in pixels (`0` = solid filled distribution, `1` = separated).
    pub bar_gap: usize,
    /// Optional 1-pixel horizontal baseline at the bottom of the plot (`None` = omit).
    pub baseline: Option<[u8; 2]>,
}

impl HistogramStyle {
    /// Clean high-contrast dark instrument default palette for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order, bins: HistogramBins) -> Self {
        Self {
            bins,
            bg: order.rgb(12, 16, 24),
            border: Some(order.rgb(64, 78, 98)),
            bar_fg: order.rgb(72, 188, 248),
            high_fg: None,
            marker: None,
            bar_gap: 0,
            baseline: Some(order.rgb(96, 112, 132)),
        }
    }
}

/// Renders a compact 16-, 32-, or 64-bin luminance distribution histogram directly from a 256-bin
/// `R8` histogram (`&[u32; 256]`) into an `RGB565` framebuffer using zero heap allocation (stack
/// `[u32; 64]` reduction) and fast 32-bit SWAR rectangle fills.
///
/// Supports an optional vertical Otsu/AE threshold marker (`style.marker`) and split-class bar
/// coloring (`style.high_fg`). Pure `#![no_std]`, zero floats, zero 64-bit division, zero
/// `unsafe`, endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_histogram_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    bins_256: &[u32; 256],
    style: HistogramStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }
    let ww = x_end - x;
    let wh = y_end - y;

    // 1. Background & optional 1-pixel frame border.
    fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, style.bg);
    if let Some(bcol) = style.border {
        draw_rect_outline_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, 1, bcol);
    }

    let pad = usize::from(style.border.is_some());
    let inner_x = x + pad;
    let inner_y = y + pad;
    let inner_w = ww.saturating_sub(pad * 2);
    let inner_h = wh.saturating_sub(pad * 2);
    if inner_w == 0 || inner_h == 0 {
        return;
    }

    if let Some(base_col) = style.baseline {
        fill_rect_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            inner_x,
            inner_y + inner_h - 1,
            inner_w,
            1,
            base_col,
        );
    }
    let plot_h = inner_h.saturating_sub(usize::from(style.baseline.is_some()));
    if plot_h == 0 {
        return;
    }

    // 2. Stack-only downsampling of 256 bins -> 16/32/64 bins + peak detection.
    let n = style.bins.count();
    let group = 256 / n;
    let mut reduced = [0u32; 64];
    let mut peak = 0u32;
    for (bi, slot) in reduced.iter_mut().take(n).enumerate() {
        let base = bi * group;
        let mut sum = 0u32;
        for &c in &bins_256[base..base + group] {
            sum = sum.saturating_add(c);
        }
        *slot = sum;
        if sum > peak {
            peak = sum;
        }
    }

    // 3. Proportional SWAR vertical bars mapped cleanly across `inner_w`.
    if peak > 0 {
        let plot_bottom = inner_y + plot_h;
        let marker_bin = style.marker.map(|(thr, _)| (thr as usize) / group);
        for (bi, &val) in reduced.iter().take(n).enumerate() {
            if val == 0 {
                continue;
            }
            let bx0 = inner_x + (bi * inner_w) / n;
            let bx1 = inner_x + ((bi + 1) * inner_w) / n;
            let raw_bw = bx1.saturating_sub(bx0);
            if raw_bw == 0 {
                continue;
            }
            let bw = if style.bar_gap > 0 && raw_bw > style.bar_gap {
                raw_bw - style.bar_gap
            } else {
                raw_bw
            };
            let bh = (scale_u32_tenths(val, peak, plot_h as u32) as usize).max(1);
            let col = match (marker_bin, style.high_fg) {
                (Some(mb), Some(hf)) if bi >= mb => hf,
                _ => style.bar_fg,
            };
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                bx0,
                plot_bottom - bh,
                bw,
                bh,
                col,
            );
        }
    }

    // 4. Optional vertical threshold marker (e.g. Otsu threshold).
    if let Some((thr, mcol)) = style.marker {
        let mx = inner_x + ((thr as usize) * inner_w.saturating_sub(1)) / 255;
        draw_vline_rgb565(dst, stride, fb_width, fb_height, mx, inner_y, plot_h, mcol);
    }
}

/// Separable shift-only 3×3 Gaussian blur row kernel on `R8` luma
/// (`[1, 2, 1]/4 × [1, 2, 1]/4`, rounded `(sum + 8) >> 4`), using 4-pixel 32-bit SWAR vertical
/// column sums (zero multiplies, zero divides, zero line buffer, zero allocation, zero `unsafe`).
pub fn gaussian_3x3_r8_row(top: &[u8], mid: &[u8], bot: &[u8], dst: &mut [u8], width: usize) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let mid = &mid[..width];
    let bot = &bot[..width];
    let dst = &mut dst[..width];

    #[inline(always)]
    const fn col_v(t: u8, m: u8, b: u8) -> u32 {
        t as u32 + ((m as u32) << 1) + b as u32
    }

    #[inline(always)]
    const fn horiz(c0: u32, c1: u32, c2: u32) -> u8 {
        ((c0 + (c1 << 1) + c2 + 8) >> 4) as u8
    }

    if width == 1 {
        let c0 = col_v(top[0], mid[0], bot[0]);
        dst[0] = horiz(c0, c0, c0);
        return;
    }

    let mut c0 = col_v(top[0], mid[0], bot[0]);
    let mut c1 = col_v(top[1], mid[1], bot[1]);
    dst[0] = horiz(c0, c0, c1);

    const MASK: u32 = 0x00FF_00FF;
    let rem_in = width - 2;
    let bulk_quads = rem_in / 4;
    let bulk_in_end = 2 + bulk_quads * 4;

    let (t_quads, _) = top[2..bulk_in_end].as_chunks::<4>();
    let (m_quads, _) = mid[2..bulk_in_end].as_chunks::<4>();
    let (b_quads, _) = bot[2..bulk_in_end].as_chunks::<4>();
    let (d_quads, _) = dst[1..1 + bulk_quads * 4].as_chunks_mut::<4>();

    for (((out, t), m), b) in d_quads.iter_mut().zip(t_quads).zip(m_quads).zip(b_quads) {
        let tw = u32::from_le_bytes(*t);
        let mw = u32::from_le_bytes(*m);
        let bw = u32::from_le_bytes(*b);

        let se = (tw & MASK) + ((mw & MASK) << 1) + (bw & MASK);
        let so = ((tw >> 8) & MASK) + (((mw >> 8) & MASK) << 1) + ((bw >> 8) & MASK);

        let c2 = se & 0xFFFF;
        let c3 = so & 0xFFFF;
        let c4 = se >> 16;
        let c5 = so >> 16;

        *out = [
            horiz(c0, c1, c2),
            horiz(c1, c2, c3),
            horiz(c2, c3, c4),
            horiz(c3, c4, c5),
        ];

        c0 = c4;
        c1 = c5;
    }

    for x in bulk_in_end..width {
        let c2 = col_v(top[x], mid[x], bot[x]);
        dst[x - 1] = horiz(c0, c1, c2);
        c0 = c1;
        c1 = c2;
    }

    dst[width - 1] = horiz(c0, c1, c1);
}

/// Row-band helper: separable shift-only 3×3 Gaussian blur (`[1, 2, 1]/4 × [1, 2, 1]/4`, `>> 4`)
/// on `R8` luma over rows `y_range` with clamped borders and exact N-core split parity.
///
/// Zero multiplies, zero divides, zero floats, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn gaussian_3x3_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let max_y = height - 1;
    let start = y_range.start;
    for y in y_range {
        let yt = y.saturating_sub(1);
        let ym = y.min(max_y);
        let yb = (y + 1).min(max_y);
        gaussian_3x3_r8_row(
            &src[yt * src_stride..],
            &src[ym * src_stride..],
            &src[yb * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Separable shift-only 5×5 Gaussian blur row kernel on `R8` luma
/// (`[1, 4, 6, 4, 1]/16 × [1, 4, 6, 4, 1]/16`, rounded `(sum + 128) >> 8`), using 4-pixel 32-bit
/// SWAR vertical column sums (zero multiplies, zero divides, zero line buffer, zero allocation,
/// zero `unsafe`).
pub fn gaussian_5x5_r8_row(rows: [&[u8]; 5], dst: &mut [u8], width: usize) {
    if width == 0 {
        return;
    }
    let r0 = &rows[0][..width];
    let r1 = &rows[1][..width];
    let r2 = &rows[2][..width];
    let r3 = &rows[3][..width];
    let r4 = &rows[4][..width];
    let dst = &mut dst[..width];

    #[inline(always)]
    const fn col_v5(a: u8, b: u8, c: u8, d: u8, e: u8) -> u32 {
        let m13 = b as u32 + d as u32;
        let m2 = c as u32;
        a as u32 + e as u32 + ((m13 + m2) << 2) + (m2 << 1)
    }

    #[inline(always)]
    const fn horiz5(c0: u32, c1: u32, c2: u32, c3: u32, c4: u32) -> u8 {
        ((c0 + c4 + ((c1 + c2 + c3) << 2) + (c2 << 1) + 128) >> 8) as u8
    }

    if width < 4 {
        let mut cols = [0u32; 3];
        for (x, slot) in cols.iter_mut().take(width).enumerate() {
            *slot = col_v5(r0[x], r1[x], r2[x], r3[x], r4[x]);
        }
        let mx = width - 1;
        for (x, d) in dst.iter_mut().enumerate() {
            let v0 = cols[x.saturating_sub(2)];
            let v1 = cols[x.saturating_sub(1)];
            let v2 = cols[x];
            let v3 = cols[(x + 1).min(mx)];
            let v4 = cols[(x + 2).min(mx)];
            *d = horiz5(v0, v1, v2, v3, v4);
        }
        return;
    }

    let mut c0 = col_v5(r0[0], r1[0], r2[0], r3[0], r4[0]);
    let mut c1 = col_v5(r0[1], r1[1], r2[1], r3[1], r4[1]);
    let mut c2 = col_v5(r0[2], r1[2], r2[2], r3[2], r4[2]);
    let mut c3 = col_v5(r0[3], r1[3], r2[3], r3[3], r4[3]);

    // x = 0 uses clamped (c0, c0, c0, c1, c2); x = 1 uses (c0, c0, c1, c2, c3).
    dst[0] = horiz5(c0, c0, c0, c1, c2);
    dst[1] = horiz5(c0, c0, c1, c2, c3);

    const MASK: u32 = 0x00FF_00FF;
    let rem_in = width - 4;
    let bulk_quads = rem_in / 4;
    let bulk_in_end = 4 + bulk_quads * 4;

    let (q0, _) = r0[4..bulk_in_end].as_chunks::<4>();
    let (q1, _) = r1[4..bulk_in_end].as_chunks::<4>();
    let (q2, _) = r2[4..bulk_in_end].as_chunks::<4>();
    let (q3, _) = r3[4..bulk_in_end].as_chunks::<4>();
    let (q4, _) = r4[4..bulk_in_end].as_chunks::<4>();
    let (dq, _) = dst[2..2 + bulk_quads * 4].as_chunks_mut::<4>();

    for (((((out, s0), s1), s2), s3), s4) in dq.iter_mut().zip(q0).zip(q1).zip(q2).zip(q3).zip(q4) {
        let w0 = u32::from_le_bytes(*s0);
        let w1 = u32::from_le_bytes(*s1);
        let w2 = u32::from_le_bytes(*s2);
        let w3 = u32::from_le_bytes(*s3);
        let w4 = u32::from_le_bytes(*s4);

        let m13_e = (w1 & MASK) + (w3 & MASK);
        let m2_e = w2 & MASK;
        let se = (w0 & MASK) + (w4 & MASK) + ((m13_e + m2_e) << 2) + (m2_e << 1);

        let m13_o = ((w1 >> 8) & MASK) + ((w3 >> 8) & MASK);
        let m2_o = (w2 >> 8) & MASK;
        let so = ((w0 >> 8) & MASK) + ((w4 >> 8) & MASK) + ((m13_o + m2_o) << 2) + (m2_o << 1);

        let c4 = se & 0xFFFF;
        let c5 = so & 0xFFFF;
        let c6 = se >> 16;
        let c7 = so >> 16;

        *out = [
            horiz5(c0, c1, c2, c3, c4),
            horiz5(c1, c2, c3, c4, c5),
            horiz5(c2, c3, c4, c5, c6),
            horiz5(c3, c4, c5, c6, c7),
        ];

        c0 = c4;
        c1 = c5;
        c2 = c6;
        c3 = c7;
    }

    for x in bulk_in_end..width {
        let c4 = col_v5(r0[x], r1[x], r2[x], r3[x], r4[x]);
        dst[x - 2] = horiz5(c0, c1, c2, c3, c4);
        c0 = c1;
        c1 = c2;
        c2 = c3;
        c3 = c4;
    }

    // Last two output pixels (width - 2 and width - 1) clamp right neighbor to c3.
    dst[width - 2] = horiz5(c0, c1, c2, c3, c3);
    dst[width - 1] = horiz5(c1, c2, c3, c3, c3);
}

/// Row-band helper: separable shift-only 5×5 Gaussian blur
/// (`[1, 4, 6, 4, 1]/16 × [1, 4, 6, 4, 1]/16`, `>> 8`) on `R8` luma over rows `y_range` with
/// clamped borders and exact N-core split parity.
///
/// Zero multiplies, zero divides, zero floats, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn gaussian_5x5_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let max_y = height - 1;
    let start = y_range.start;
    for y in y_range {
        let rows = [
            &src[y.saturating_sub(2) * src_stride..],
            &src[y.saturating_sub(1) * src_stride..],
            &src[y.min(max_y) * src_stride..],
            &src[(y + 1).min(max_y) * src_stride..],
            &src[(y + 2).min(max_y) * src_stride..],
        ];
        gaussian_5x5_r8_row(rows, &mut dst_band[(y - start) * dst_stride..], width);
    }
}

/// Pure-integer `O(1)`-per-pixel running-box local adaptive threshold on `R8` luma over rows
/// `y_range`, outputting a binary `0`/`255` `R8` mask with exact N-core band parity.
///
/// Uses a `(2 * r + 1) × (2 * r + 1)` clamped-border mean box (`r = radius.clamp(1, 15)`, i.e.
/// `3×3` up to `31×31`) tiled in 64-column stack strips (188 B stack, zero heap allocation, zero
/// floats, zero divisions, zero `unsafe`).
///
/// Output pixel `(x, y)` is `255` iff `src(x, y) * area > box_sum(x, y) - c_offset * area`
/// (equivalent to `src(x, y) > local_mean(x, y) - c_offset`), separating dark/bright features
/// cleanly under uneven lighting.
#[allow(clippy::too_many_arguments)]
pub fn r8_adaptive_threshold_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    radius: usize,
    c_offset: i16,
    y_range: Range<usize>,
) {
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    const TILE_W: usize = 64;
    const MAX_R: usize = 15;
    let r = radius.clamp(1, MAX_R);
    let k = 2 * r + 1;
    let area = (k * k) as i32;
    let bias = (c_offset as i32) * area;
    let max_x = width - 1;
    let max_y = height - 1;
    let start_y = y_range.start;
    let end_y = y_range.end.min(height);
    if start_y >= end_y {
        return;
    }

    let mut col_sum = [0u16; TILE_W + 2 * MAX_R];
    let mut tx = 0usize;
    while tx < width {
        let tile_w = (width - tx).min(TILE_W);
        let num_cols = tile_w + 2 * r;
        let interior = tx >= r && tx + tile_w + r <= width;

        col_sum[..num_cols].fill(0);
        for dy_i in 0..k {
            let sy = (start_y + dy_i).saturating_sub(r).min(max_y);
            let srow = &src[sy * src_stride..sy * src_stride + width];
            if interior {
                let slice = &srow[tx - r..tx - r + num_cols];
                for (cs, &px) in col_sum[..num_cols].iter_mut().zip(slice) {
                    *cs += px as u16;
                }
            } else {
                for (j, cs) in col_sum[..num_cols].iter_mut().enumerate() {
                    let sx = (tx + j).saturating_sub(r).min(max_x);
                    *cs += srow[sx] as u16;
                }
            }
        }

        for y in start_y..end_y {
            let mut box_sum = 0i32;
            for &cs in &col_sum[..k] {
                box_sum += cs as i32;
            }
            let srow = &src[y * src_stride + tx..y * src_stride + tx + tile_w];
            let drow = &mut dst_band
                [(y - start_y) * dst_stride + tx..(y - start_y) * dst_stride + tx + tile_w];
            for j in 0..tile_w {
                drow[j] = if (srow[j] as i32) * area > box_sum - bias {
                    255
                } else {
                    0
                };
                if j + 1 < tile_w {
                    box_sum += col_sum[j + k] as i32 - col_sum[j] as i32;
                }
            }

            if y + 1 < end_y {
                let y_out = y.saturating_sub(r);
                let y_in = (y + r + 1).min(max_y);
                if y_out != y_in {
                    let row_out = &src[y_out * src_stride..y_out * src_stride + width];
                    let row_in = &src[y_in * src_stride..y_in * src_stride + width];
                    if interior {
                        let so = &row_out[tx - r..tx - r + num_cols];
                        let si = &row_in[tx - r..tx - r + num_cols];
                        for ((cs, &pi), &po) in col_sum[..num_cols].iter_mut().zip(si).zip(so) {
                            *cs = (*cs + pi as u16) - po as u16;
                        }
                    } else {
                        for (j, cs) in col_sum[..num_cols].iter_mut().enumerate() {
                            let sx = (tx + j).saturating_sub(r).min(max_x);
                            *cs = (*cs + row_in[sx] as u16) - row_out[sx] as u16;
                        }
                    }
                }
            }
        }

        tx += TILE_W;
    }
}

/// One 2D data sample for [`draw_scatter_plot_rgb565`] and
/// [`Rgb565Canvas::draw_scatter_plot_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScatterPoint {
    pub x: i32,
    pub y: i32,
    /// Optional per-point color override (`None` = use `style.point_fg`).
    pub color: Option<[u8; 2]>,
}

impl ScatterPoint {
    #[inline(always)]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y, color: None }
    }

    #[inline(always)]
    pub const fn colored(x: i32, y: i32, color: [u8; 2]) -> Self {
        Self {
            x,
            y,
            color: Some(color),
        }
    }
}

/// Axis coordinate range mode for [`draw_scatter_plot_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScatterRange {
    /// Fixed `(min, max)` axis bounds (ideal for calibrated IMU bubble levels or X/Z maps).
    Fixed { min: i32, max: i32 },
    /// Auto-scales to fit all plotted points (padded ~10%, optionally symmetric around `0`).
    Auto { symmetric: bool },
}

/// Styling options for [`draw_scatter_plot_rgb565`] and
/// [`Rgb565Canvas::draw_scatter_plot_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScatterPlotStyle {
    /// Plot background fill (`RGB565` in framebuffer byte order).
    pub bg: [u8; 2],
    /// Optional 1-pixel outer border (`None` = borderless).
    pub border: Option<[u8; 2]>,
    /// Optional crosshair axes through `(0, 0)` (or plot center when `0` lies outside range).
    pub axis_fg: Option<[u8; 2]>,
    /// When `true`, renders a subtle center target ring at 50% of plot radius (ideal for IMU
    /// bubble levels and centering targets).
    pub show_target_ring: bool,
    /// Default marker color when [`ScatterPoint::color`] is `None`.
    pub point_fg: [u8; 2],
    /// Optional highlight color for the final (most-recent) sample (`None` = normal).
    pub head_fg: Option<[u8; 2]>,
    /// Optional polyline trail connecting consecutive points in slice order (`None` = dots only).
    pub trail_fg: Option<[u8; 2]>,
    /// Marker radius in pixels (`0` = 1×1, `1` = 3×3, `>= 2` = filled disc).
    pub marker_radius: usize,
    /// Horizontal axis range.
    pub x_range: ScatterRange,
    /// Vertical axis range (`+y` maps upward on screen).
    pub y_range: ScatterRange,
}

impl ScatterPlotStyle {
    /// Clean high-contrast dark instrument default style for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            bg: order.rgb(12, 16, 24),
            border: Some(order.rgb(64, 78, 98)),
            axis_fg: Some(order.rgb(52, 64, 82)),
            show_target_ring: true,
            point_fg: order.rgb(72, 196, 248),
            head_fg: Some(order.rgb(252, 212, 32)),
            trail_fg: Some(order.rgb(44, 112, 148)),
            marker_radius: 2,
            x_range: ScatterRange::Auto { symmetric: true },
            y_range: ScatterRange::Auto { symmetric: true },
        }
    }
}

#[inline(always)]
fn resolve_scatter_bounds(points: &[ScatterPoint], range: ScatterRange, is_x: bool) -> (i32, i32) {
    match range {
        ScatterRange::Fixed { min, max } => {
            if min < max {
                (min, max)
            } else if min > max {
                (max, min)
            } else {
                (min.saturating_sub(1), max.saturating_add(1))
            }
        }
        ScatterRange::Auto { symmetric } => {
            if points.is_empty() {
                return (-100, 100);
            }
            let mut lo = i32::MAX;
            let mut hi = i32::MIN;
            for p in points {
                let v = if is_x { p.x } else { p.y };
                if v < lo {
                    lo = v;
                }
                if v > hi {
                    hi = v;
                }
            }
            if symmetric {
                let abs_max = lo.unsigned_abs().max(hi.unsigned_abs()).max(1);
                let pad = (abs_max / 10).max(1);
                let lim = abs_max.saturating_add(pad).min(i32::MAX as u32) as i32;
                (-lim, lim)
            } else {
                let span = hi.abs_diff(lo);
                if span == 0 {
                    (lo.saturating_sub(10), hi.saturating_add(10))
                } else {
                    let pad = (span / 10).max(1).min(i32::MAX as u32) as i32;
                    (lo.saturating_sub(pad), hi.saturating_add(pad))
                }
            }
        }
    }
}

#[inline(always)]
const fn map_scatter_coord(v: i32, lo: i32, hi: i32, span_px: u32) -> usize {
    if span_px == 0 || hi <= lo {
        return 0;
    }
    let range = hi.abs_diff(lo);
    let clamped = if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    };
    let off = clamped.abs_diff(lo);
    scale_u32_tenths(off, range, span_px) as usize
}

/// Renders a compact 2D scatter / target / bird's-eye plot widget into an `RGB565` framebuffer
/// with crosshair axes, optional center target ring, fixed or auto-scaled ranges, optional
/// trajectory trail, and colored point markers.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`,
/// endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_scatter_plot_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    points: &[ScatterPoint],
    style: ScatterPlotStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }
    let ww = x_end - x;
    let wh = y_end - y;

    // 1. Background & optional outer border.
    fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, style.bg);
    if let Some(bcol) = style.border {
        draw_rect_outline_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, 1, bcol);
    }

    let pad = usize::from(style.border.is_some()) + 2;
    if ww <= pad * 2 || wh <= pad * 2 {
        return;
    }
    let sub_start = y * stride + x * 2;
    let sub_end = (y_end - 1) * stride + x_end * 2;
    let sub = &mut dst[sub_start..sub_end];

    let inner_x0 = pad;
    let inner_y0 = pad;
    let inner_w = ww - pad * 2;
    let inner_h = wh - pad * 2;
    let span_x = (inner_w - 1) as u32;
    let span_y = (inner_h - 1) as u32;

    let (x_lo, x_hi) = resolve_scatter_bounds(points, style.x_range, true);
    let (y_lo, y_hi) = resolve_scatter_bounds(points, style.y_range, false);

    let map_px = |pt_x: i32, pt_y: i32| -> (i32, i32) {
        let px = inner_x0 + map_scatter_coord(pt_x, x_lo, x_hi, span_x);
        let py_up = map_scatter_coord(pt_y, y_lo, y_hi, span_y);
        let py = inner_y0 + (inner_h - 1).saturating_sub(py_up);
        (px as i32, py as i32)
    };

    // 2. Crosshair axes & optional 50%-radius target ring.
    if let Some(acol) = style.axis_fg {
        let (ax, ay) = if (x_lo..=x_hi).contains(&0) && (y_lo..=y_hi).contains(&0) {
            map_px(0, 0)
        } else {
            ((ww / 2) as i32, (wh / 2) as i32)
        };
        let inset = usize::from(style.border.is_some());
        draw_hline_rgb565(
            sub,
            stride,
            ww,
            wh,
            inset,
            ay as usize,
            ww - inset * 2,
            acol,
        );
        draw_vline_rgb565(
            sub,
            stride,
            ww,
            wh,
            ax as usize,
            inset,
            wh - inset * 2,
            acol,
        );

        if style.show_target_ring {
            let r_ring = (inner_w.min(inner_h) / 4) as i32;
            if r_ring >= 3 {
                let r_sq = (r_ring as u32) * (r_ring as u32);
                let r_in = (r_ring - 1) as u32;
                let r_in_sq = r_in * r_in;
                let y0 = (ay - r_ring).max(inset as i32);
                let y1 = (ay + r_ring).min((wh - inset) as i32 - 1);
                for py in y0..=y1 {
                    let dy = py - ay;
                    let dy_sq = (dy as u32).wrapping_mul(dy as u32);
                    if dy_sq > r_sq {
                        continue;
                    }
                    let dx_out = isqrt_u32(r_sq - dy_sq) as i32;
                    let dx_in = if dy_sq < r_in_sq {
                        isqrt_u32(r_in_sq - 1 - dy_sq) as i32 + 1
                    } else {
                        0
                    };
                    let row_off = (py as usize) * stride;
                    if dx_in == 0 {
                        let lx = (ax - dx_out).max(inset as i32) as usize;
                        let rx = (ax + dx_out).min((ww - inset) as i32 - 1) as usize;
                        if rx >= lx {
                            fill_rect_rgb565(
                                sub,
                                stride,
                                ww,
                                wh,
                                lx,
                                py as usize,
                                rx - lx + 1,
                                1,
                                acol,
                            );
                        }
                    } else {
                        for &(a, b) in &[(-dx_out, -dx_in), (dx_in, dx_out)] {
                            let lx = (ax + a).max(inset as i32);
                            let rx = (ax + b).min((ww - inset) as i32 - 1);
                            for px in lx..=rx {
                                let off = row_off + (px as usize) * 2;
                                sub[off] = acol[0];
                                sub[off + 1] = acol[1];
                            }
                        }
                    }
                }
            }
        }
    }

    if points.is_empty() {
        return;
    }

    // 3. Optional polyline trail connecting consecutive points.
    if let Some(tcol) = style.trail_fg
        && points.len() >= 2
    {
        let (mut prev_x, mut prev_y) = map_px(points[0].x, points[0].y);
        for p in &points[1..] {
            let (nx, ny) = map_px(p.x, p.y);
            draw_line_rgb565(sub, stride, ww, wh, prev_x, prev_y, nx, ny, tcol);
            prev_x = nx;
            prev_y = ny;
        }
    }

    // 4. Colored markers (drawing final point with optional head highlight).
    let last_idx = points.len() - 1;
    for (idx, p) in points.iter().enumerate() {
        let (px, py) = map_px(p.x, p.y);
        let is_head = idx == last_idx && style.head_fg.is_some();
        let col = if is_head {
            style.head_fg.unwrap_or(style.point_fg)
        } else {
            p.color.unwrap_or(style.point_fg)
        };
        let mr = if is_head {
            style.marker_radius.saturating_add(1)
        } else {
            style.marker_radius
        };
        if mr == 0 {
            if px >= 0 && py >= 0 && (px as usize) < ww && (py as usize) < wh {
                let off = (py as usize) * stride + (px as usize) * 2;
                sub[off] = col[0];
                sub[off + 1] = col[1];
            }
        } else if mr == 1 {
            let rx = (px - 1).max(0) as usize;
            let ry = (py - 1).max(0) as usize;
            fill_rect_rgb565(sub, stride, ww, wh, rx, ry, 3, 3, col);
        } else {
            draw_filled_disc_rgb565(sub, stride, ww, wh, px, py, mr, col);
        }
    }
}

/// Q18 reciprocal table (`round(2^18 / n)` for `n = 1..=16`) so 4×4 BTC cluster means compile to
/// a single 32-bit multiply + shift with zero hardware division.
const BTC_RECIP_Q18: [u32; 17] = [
    0, 262_144, // / 1
    131_072, // / 2
    87_381,  // round(262144 / 3)
    65_536,  // / 4
    52_429,  // round(262144 / 5)
    43_691,  // round(262144 / 6)
    37_449,  // round(262144 / 7)
    32_768,  // / 8
    29_127,  // round(262144 / 9)
    26_214,  // round(262144 / 10)
    23_831,  // round(262144 / 11)
    21_845,  // round(262144 / 12)
    20_165,  // round(262144 / 13)
    18_725,  // round(262144 / 14)
    17_476,  // round(262144 / 15)
    16_384,  // / 16
];

/// Expands a 4-bit row bitmask (`0..16`) into 4 little-endian byte masks (`0x00` or `0xFF`) for
/// branchless 32-bit SWAR BTC decoding (64 B `.rodata`).
const BTC_NIBBLE_MASK: [u32; 16] = [
    0x0000_0000,
    0x0000_00FF,
    0x0000_FF00,
    0x0000_FFFF,
    0x00FF_0000,
    0x00FF_00FF,
    0x00FF_FF00,
    0x00FF_FFFF,
    0xFF00_0000,
    0xFF00_00FF,
    0xFF00_FF00,
    0xFF00_FFFF,
    0xFFFF_0000,
    0xFFFF_00FF,
    0xFFFF_FF00,
    0xFFFF_FFFF,
];

#[inline(always)]
const fn btc_mean_u8(sum: u32, count: u32) -> u8 {
    ((sum * BTC_RECIP_Q18[count as usize] + (1 << 17)) >> 18) as u8
}

/// Decoded header of one 4-byte 4×4 Block Truncation Coding (`Btc4x4`) block:
/// `lo: u8`, `hi: u8`, and 16-bit little-endian pixel selector `mask: u16` (bit `r * 4 + c`
/// selects `hi` when `1` and `lo` when `0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Btc4x4Block {
    pub lo: u8,
    pub hi: u8,
    pub mask: u16,
}

impl Btc4x4Block {
    #[inline(always)]
    pub const fn to_bytes(self) -> [u8; 4] {
        let mb = self.mask.to_le_bytes();
        [self.lo, self.hi, mb[0], mb[1]]
    }

    #[inline(always)]
    pub const fn from_bytes(bytes: [u8; 4]) -> Self {
        Self {
            lo: bytes[0],
            hi: bytes[1],
            mask: u16::from_le_bytes([bytes[2], bytes[3]]),
        }
    }
}

/// Edge-preserving 4× compression (2 bpp) `R8` 4×4 Block Truncation Codec (`[lo, hi, mask_le]`).
///
/// Each 4×4 block of 16 luma bytes encodes to exactly 4 bytes (e.g. `320×240` → `19.2 KB`,
/// `640×480` → `76.8 KB`), preserving sharp binary/two-tone edges losslessly (ideal for fiducial
/// tag / marker detection and high-FPS low-bandwidth streaming). Pure `#![no_std]`, zero division,
/// zero floats, zero allocation, zero `unsafe`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Btc4x4;

impl Btc4x4 {
    /// Fixed encoded size of one 4×4 block in bytes (2 bits per pixel = 4× compression).
    pub const BYTES_PER_BLOCK: usize = 4;

    /// Number of 4×4 block columns for an image of width `width` pixels.
    #[inline(always)]
    pub const fn blocks_x(width: usize) -> usize {
        width.div_ceil(4)
    }

    /// Number of 4×4 block rows for an image of height `height` pixels.
    #[inline(always)]
    pub const fn blocks_y(height: usize) -> usize {
        height.div_ceil(4)
    }

    /// Encoded byte stride for one row of 4×4 blocks (`blocks_x(width) * 4`).
    #[inline(always)]
    pub const fn row_bytes(width: usize) -> usize {
        Self::blocks_x(width) * Self::BYTES_PER_BLOCK
    }

    /// Total encoded byte size for a `width × height` `R8` frame.
    #[inline(always)]
    pub const fn encoded_size(width: usize, height: usize) -> usize {
        Self::row_bytes(width) * Self::blocks_y(height)
    }

    #[inline(always)]
    pub(crate) const fn encode_words(w0: u32, w1: u32, w2: u32, w3: u32) -> [u8; 4] {
        const MASK: u32 = 0x00FF_00FF;
        let se = (w0 & MASK) + (w1 & MASK) + (w2 & MASK) + (w3 & MASK);
        let so = ((w0 >> 8) & MASK) + ((w1 >> 8) & MASK) + ((w2 >> 8) & MASK) + ((w3 >> 8) & MASK);
        let sum16 = (se & 0xFFFF) + (se >> 16) + (so & 0xFFFF) + (so >> 16);
        let mean = ((sum16 + 8) >> 4) as u8;

        let mut mask = 0u32;
        let mut sum_hi = 0u32;
        let mut cnt_hi = 0u32;

        let words = [w0, w1, w2, w3];
        let mut r = 0usize;
        while r < 4 {
            let w = words[r];
            let base = r * 4;
            let p0 = (w & 0xFF) as u8;
            let p1 = ((w >> 8) & 0xFF) as u8;
            let p2 = ((w >> 16) & 0xFF) as u8;
            let p3 = (w >> 24) as u8;
            if p0 >= mean {
                mask |= 1 << base;
                sum_hi += p0 as u32;
                cnt_hi += 1;
            }
            if p1 >= mean {
                mask |= 1 << (base + 1);
                sum_hi += p1 as u32;
                cnt_hi += 1;
            }
            if p2 >= mean {
                mask |= 1 << (base + 2);
                sum_hi += p2 as u32;
                cnt_hi += 1;
            }
            if p3 >= mean {
                mask |= 1 << (base + 3);
                sum_hi += p3 as u32;
                cnt_hi += 1;
            }
            r += 1;
        }

        let (lo, hi, mask_u16) = if cnt_hi == 0 || cnt_hi == 16 {
            (mean, mean, 0u16)
        } else {
            let cnt_lo = 16 - cnt_hi;
            let sum_lo = sum16 - sum_hi;
            (
                btc_mean_u8(sum_lo, cnt_lo),
                btc_mean_u8(sum_hi, cnt_hi),
                mask as u16,
            )
        };
        let mb = mask_u16.to_le_bytes();
        [lo, hi, mb[0], mb[1]]
    }

    /// Encodes a single row-major 4×4 `R8` pixel block (`16` bytes) into `4` `Btc4x4` bytes.
    #[inline(always)]
    pub const fn encode_block(pixels: &[u8; 16]) -> [u8; 4] {
        let w0 = u32::from_le_bytes([pixels[0], pixels[1], pixels[2], pixels[3]]);
        let w1 = u32::from_le_bytes([pixels[4], pixels[5], pixels[6], pixels[7]]);
        let w2 = u32::from_le_bytes([pixels[8], pixels[9], pixels[10], pixels[11]]);
        let w3 = u32::from_le_bytes([pixels[12], pixels[13], pixels[14], pixels[15]]);
        Self::encode_words(w0, w1, w2, w3)
    }

    /// Decodes a single 4-byte `Btc4x4` block into a row-major 4×4 `R8` pixel block (`16` bytes)
    /// using branchless 32-bit SWAR nibble expansion.
    #[inline(always)]
    pub const fn decode_block(block: [u8; 4]) -> [u8; 16] {
        let lo = block[0];
        let hi = block[1];
        let mask = u16::from_le_bytes([block[2], block[3]]) as usize;
        let lo4 = (lo as u32).wrapping_mul(0x0101_0101);
        let xor4 = ((lo ^ hi) as u32).wrapping_mul(0x0101_0101);

        let r0 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[mask & 0xF])).to_le_bytes();
        let r1 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[(mask >> 4) & 0xF])).to_le_bytes();
        let r2 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[(mask >> 8) & 0xF])).to_le_bytes();
        let r3 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[(mask >> 12) & 0xF])).to_le_bytes();
        [
            r0[0], r0[1], r0[2], r0[3], r1[0], r1[1], r1[2], r1[3], r2[0], r2[1], r2[2], r2[3],
            r3[0], r3[1], r3[2], r3[3],
        ]
    }
}

/// Row-band helper: encodes an `R8` luma frame into 4-byte-per-4×4-block [`Btc4x4`] stream over
/// block rows `block_y_range` (`0..Btc4x4::blocks_y(height)`), with exact N-core band split
/// parity.
///
/// Partial right/bottom blocks when `width % 4 != 0` or `height % 4 != 0` clamp edge pixels to
/// the last valid pixel in the frame. Zero division, zero floats, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn encode_r8_btc4x4_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_block_stride: usize,
    block_y_range: Range<usize>,
) {
    if width == 0 || height == 0 || block_y_range.is_empty() {
        return;
    }
    let total_by = Btc4x4::blocks_y(height);
    assert!(
        block_y_range.end <= total_by,
        "block_y_range end {} exceeds blocks_y {}",
        block_y_range.end,
        total_by
    );
    let full_bx = width / 4;
    let rem_w = width & 3;
    let max_y = height - 1;
    let start_by = block_y_range.start;

    for by in block_y_range {
        let y0 = by * 4;
        let r0 = &src[y0.min(max_y) * src_stride..y0.min(max_y) * src_stride + width];
        let r1 = &src[(y0 + 1).min(max_y) * src_stride..(y0 + 1).min(max_y) * src_stride + width];
        let r2 = &src[(y0 + 2).min(max_y) * src_stride..(y0 + 2).min(max_y) * src_stride + width];
        let r3 = &src[(y0 + 3).min(max_y) * src_stride..(y0 + 3).min(max_y) * src_stride + width];
        let out_row = &mut dst_band[(by - start_by) * dst_block_stride..];

        let (c0, _) = r0[..full_bx * 4].as_chunks::<4>();
        let (c1, _) = r1[..full_bx * 4].as_chunks::<4>();
        let (c2, _) = r2[..full_bx * 4].as_chunks::<4>();
        let (c3, _) = r3[..full_bx * 4].as_chunks::<4>();
        let (dout, _) = out_row[..full_bx * 4].as_chunks_mut::<4>();

        for ((((d, b0), b1), b2), b3) in dout.iter_mut().zip(c0).zip(c1).zip(c2).zip(c3) {
            *d = Btc4x4::encode_words(
                u32::from_le_bytes(*b0),
                u32::from_le_bytes(*b1),
                u32::from_le_bytes(*b2),
                u32::from_le_bytes(*b3),
            );
        }

        if rem_w != 0 {
            let x0 = full_bx * 4;
            let last_x = width - 1;
            let load_clamped = |row: &[u8]| -> u32 {
                u32::from_le_bytes([
                    row[x0],
                    row[(x0 + 1).min(last_x)],
                    row[(x0 + 2).min(last_x)],
                    row[(x0 + 3).min(last_x)],
                ])
            };
            let blk = Btc4x4::encode_words(
                load_clamped(r0),
                load_clamped(r1),
                load_clamped(r2),
                load_clamped(r3),
            );
            let off = full_bx * 4;
            out_row[off..off + 4].copy_from_slice(&blk);
        }
    }
}

/// Row-band helper: decodes a [`Btc4x4`] compressed block stream back into an `R8` luma frame
/// over block rows `block_y_range` (`0..Btc4x4::blocks_y(height)`), writing pixel rows
/// `(4 * block_y_range.start) .. (4 * block_y_range.end).min(height)` starting at row 0 of
/// `dst_band`.
///
/// Uses branchless 32-bit SWAR 4-pixel row expansion for full interior blocks and exact clipping
/// on partial right/bottom blocks. Exact N-core band split parity, zero division, zero floats,
/// zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn decode_r8_btc4x4_band(
    src_blocks: &[u8],
    src_block_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    block_y_range: Range<usize>,
) {
    if width == 0 || height == 0 || block_y_range.is_empty() {
        return;
    }
    let total_by = Btc4x4::blocks_y(height);
    assert!(
        block_y_range.end <= total_by,
        "block_y_range end {} exceeds blocks_y {}",
        block_y_range.end,
        total_by
    );
    let full_bx = width / 4;
    let rem_w = width & 3;
    let start_y = block_y_range.start * 4;

    for by in block_y_range {
        let y0 = by * 4;
        let local_y0 = y0 - start_y;
        let rem_h = (height - y0).min(4);
        let blk_row = &src_blocks[by * src_block_stride..];

        if rem_h == 4 {
            let (in_blks, _) = blk_row[..full_bx * 4].as_chunks::<4>();
            let (d0_all, rest) = dst_band[local_y0 * dst_stride..].split_at_mut(dst_stride);
            let (d1_all, rest) = rest.split_at_mut(dst_stride);
            let (d2_all, d3_all) = rest.split_at_mut(dst_stride);

            let (q0, _) = d0_all[..full_bx * 4].as_chunks_mut::<4>();
            let (q1, _) = d1_all[..full_bx * 4].as_chunks_mut::<4>();
            let (q2, _) = d2_all[..full_bx * 4].as_chunks_mut::<4>();
            let (q3, _) = d3_all[..full_bx * 4].as_chunks_mut::<4>();

            for ((((blk, o0), o1), o2), o3) in in_blks.iter().zip(q0).zip(q1).zip(q2).zip(q3) {
                let lo = blk[0];
                let hi = blk[1];
                let mask = u16::from_le_bytes([blk[2], blk[3]]) as usize;
                let lo4 = (lo as u32).wrapping_mul(0x0101_0101);
                let xor4 = ((lo ^ hi) as u32).wrapping_mul(0x0101_0101);
                *o0 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[mask & 0xF])).to_le_bytes();
                *o1 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[(mask >> 4) & 0xF])).to_le_bytes();
                *o2 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[(mask >> 8) & 0xF])).to_le_bytes();
                *o3 = (lo4 ^ (xor4 & BTC_NIBBLE_MASK[(mask >> 12) & 0xF])).to_le_bytes();
            }

            if rem_w != 0 {
                let off = full_bx * 4;
                let px = Btc4x4::decode_block([
                    blk_row[off],
                    blk_row[off + 1],
                    blk_row[off + 2],
                    blk_row[off + 3],
                ]);
                d0_all[off..off + rem_w].copy_from_slice(&px[0..rem_w]);
                d1_all[off..off + rem_w].copy_from_slice(&px[4..4 + rem_w]);
                d2_all[off..off + rem_w].copy_from_slice(&px[8..8 + rem_w]);
                d3_all[off..off + rem_w].copy_from_slice(&px[12..12 + rem_w]);
            }
        } else {
            let total_bx = Btc4x4::blocks_x(width);
            for bx in 0..total_bx {
                let boff = bx * 4;
                let px = Btc4x4::decode_block([
                    blk_row[boff],
                    blk_row[boff + 1],
                    blk_row[boff + 2],
                    blk_row[boff + 3],
                ]);
                let x0 = bx * 4;
                let cw = (width - x0).min(4);
                for r in 0..rem_h {
                    let dst_off = (local_y0 + r) * dst_stride + x0;
                    dst_band[dst_off..dst_off + cw].copy_from_slice(&px[r * 4..r * 4 + cw]);
                }
            }
        }
    }
}

/// Wire size in bytes of one sparse inter-frame `Btc4x4` delta record:
/// `[block_idx_lo, block_idx_hi, lo, hi, mask_lo, mask_hi]`.
pub const BTC4X4_DELTA_RECORD_BYTES: usize = 6;

/// One changed 4×4 block record in a sparse inter-frame `Btc4x4` delta stream (`6` bytes packed
/// little-endian: `block_idx: u16` + [`Btc4x4Block`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Btc4x4DeltaRecord {
    pub block_idx: u16,
    pub block: Btc4x4Block,
}

impl Btc4x4DeltaRecord {
    #[inline(always)]
    pub const fn to_bytes(self) -> [u8; BTC4X4_DELTA_RECORD_BYTES] {
        let idx = self.block_idx.to_le_bytes();
        let blk = self.block.to_bytes();
        [idx[0], idx[1], blk[0], blk[1], blk[2], blk[3]]
    }

    #[inline(always)]
    pub const fn from_bytes(bytes: [u8; BTC4X4_DELTA_RECORD_BYTES]) -> Self {
        Self {
            block_idx: u16::from_le_bytes([bytes[0], bytes[1]]),
            block: Btc4x4Block::from_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]),
        }
    }
}

/// Exact `max_{i=0..16} |decode(curr)[i] - decode(prev)[i]| > threshold` check directly on the
/// 4-byte encoded `Btc4x4` headers without decoding the 16 pixels (zero division, zero loops).
#[inline(always)]
const fn btc4x4_block_exceeds_threshold(prev: [u8; 4], curr: [u8; 4], threshold: u8) -> bool {
    let pw = u32::from_le_bytes(prev);
    let cw = u32::from_le_bytes(curr);
    if pw == cw {
        return false;
    }
    if threshold == 0 {
        return true;
    }
    let p_lo = prev[0];
    let p_hi = prev[1];
    let p_mask = u16::from_le_bytes([prev[2], prev[3]]);
    let c_lo = curr[0];
    let c_hi = curr[1];
    let c_mask = u16::from_le_bytes([curr[2], curr[3]]);

    let same0 = !p_mask & !c_mask;
    let same1 = p_mask & c_mask;
    let rose = !p_mask & c_mask;
    let fell = p_mask & !c_mask;

    (same0 != 0 && c_lo.abs_diff(p_lo) > threshold)
        || (same1 != 0 && c_hi.abs_diff(p_hi) > threshold)
        || (rose != 0 && c_hi.abs_diff(p_lo) > threshold)
        || (fell != 0 && c_lo.abs_diff(p_hi) > threshold)
}

/// Encodes sparse inter-frame changes between two flat [`Btc4x4`] frame buffers (`prev_blocks`
/// and `curr_blocks`, `4` bytes per block, up to `65_536` blocks) into packed 6-byte
/// [`Btc4x4DeltaRecord`] entries in `dst_delta`.
///
/// A block is emitted iff its maximum decoded pixel difference strictly exceeds `threshold`
/// (with `threshold == 0` emitting any byte-level change for bit-exact lossless deltas).
///
/// Returns `Some(bytes_written)` (always a multiple of [`BTC4X4_DELTA_RECORD_BYTES`]) on success,
/// or `None` if `dst_delta` does not have space for all changed blocks (signaling the caller to
/// fall back to sending a full `Btc4x4` keyframe). Pure `#![no_std]`, zero floats, zero
/// division, zero allocation, zero `unsafe`.
pub fn encode_btc4x4_delta(
    prev_blocks: &[u8],
    curr_blocks: &[u8],
    dst_delta: &mut [u8],
    threshold: u8,
) -> Option<usize> {
    let n_blocks = (prev_blocks.len().min(curr_blocks.len()) / 4).min(u16::MAX as usize + 1);
    let (p_chunks, _) = prev_blocks[..n_blocks * 4].as_chunks::<4>();
    let (c_chunks, _) = curr_blocks[..n_blocks * 4].as_chunks::<4>();

    let mut out_pos = 0usize;
    for (idx, (&p, &c)) in p_chunks.iter().zip(c_chunks).enumerate() {
        if !btc4x4_block_exceeds_threshold(p, c, threshold) {
            continue;
        }
        if out_pos + BTC4X4_DELTA_RECORD_BYTES > dst_delta.len() {
            return None;
        }
        let ib = (idx as u16).to_le_bytes();
        dst_delta[out_pos] = ib[0];
        dst_delta[out_pos + 1] = ib[1];
        dst_delta[out_pos + 2] = c[0];
        dst_delta[out_pos + 3] = c[1];
        dst_delta[out_pos + 4] = c[2];
        dst_delta[out_pos + 5] = c[3];
        out_pos += BTC4X4_DELTA_RECORD_BYTES;
    }
    Some(out_pos)
}

/// Like [`encode_btc4x4_delta`], and also updates `ref_blocks` in place for every emitted block
/// when encoding succeeds (`Some(bytes_written)`), keeping the encoder's reference buffer
/// bit-synchronized with the receiver across arbitrarily many `threshold > 0` delta frames with
/// zero drift.
///
/// If `dst_delta` overflows, returns `None` and leaves `ref_blocks` untouched (the caller can
/// copy `curr_blocks` into `ref_blocks` when transmitting a keyframe).
pub fn encode_btc4x4_delta_in_place_ref(
    ref_blocks: &mut [u8],
    curr_blocks: &[u8],
    dst_delta: &mut [u8],
    threshold: u8,
) -> Option<usize> {
    let written = encode_btc4x4_delta(ref_blocks, curr_blocks, dst_delta, threshold)?;
    decode_btc4x4_delta(ref_blocks, &dst_delta[..written]);
    Some(written)
}

/// Applies packed 6-byte [`Btc4x4DeltaRecord`] entries from `delta` in place onto `dst_blocks`
/// (the receiver's previous [`Btc4x4`] frame buffer), returning the number of valid blocks
/// updated.
///
/// Trailing partial bytes (`< 6`) and out-of-range `block_idx` entries are ignored safely
/// without panicking. Pure `#![no_std]`, zero floats, zero division, zero allocation, zero
/// `unsafe`.
pub fn decode_btc4x4_delta(dst_blocks: &mut [u8], delta: &[u8]) -> usize {
    let max_blocks = dst_blocks.len() / 4;
    let (records, _) = delta.as_chunks::<BTC4X4_DELTA_RECORD_BYTES>();
    let mut applied = 0usize;
    for rec in records {
        let idx = u16::from_le_bytes([rec[0], rec[1]]) as usize;
        if idx < max_blocks {
            let off = idx * 4;
            dst_blocks[off] = rec[2];
            dst_blocks[off + 1] = rec[3];
            dst_blocks[off + 2] = rec[4];
            dst_blocks[off + 3] = rec[5];
            applied += 1;
        }
    }
    applied
}

/// Expands a 2-bit selector (`0..4`) into two 16-bit lane masks (`0x0000` or `0xFFFF`) for
/// branchless 32-bit SWAR `Btc4x4 -> RGB565` decoding.
const BTC_PAIR_MASK_U32: [u32; 4] = [0x0000_0000, 0x0000_FFFF, 0xFFFF_0000, 0xFFFF_FFFF];

/// Expands a 1-bit selector (`0..2`) into a duplicated 32-bit lane mask for 2× `Btc4x4 -> RGB565`
/// decoding.
const BTC_BIT_MASK_U32: [u32; 2] = [0x0000_0000, 0xFFFF_FFFF];

#[inline(always)]
const fn pack_gray_rgb565_wire<const BIG_ENDIAN: bool>(g: u8) -> u16 {
    let px = (((g & 0xF8) as u16) << 8) | (((g & 0xFC) as u16) << 3) | ((g as u16) >> 3);
    if BIG_ENDIAN { px.swap_bytes() } else { px }
}

#[allow(clippy::too_many_arguments)]
fn decode_btc4x4_to_rgb565_band_impl<const BIG_ENDIAN: bool>(
    src_blocks: &[u8],
    src_block_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    block_y_range: Range<usize>,
) {
    if width == 0 || height == 0 || block_y_range.is_empty() {
        return;
    }
    let total_by = Btc4x4::blocks_y(height);
    assert!(
        block_y_range.end <= total_by,
        "block_y_range end {} exceeds blocks_y {}",
        block_y_range.end,
        total_by
    );
    let full_bx = width / 4;
    let rem_w = width & 3;
    let start_y = block_y_range.start * 4;

    for by in block_y_range {
        let y0 = by * 4;
        let local_y0 = y0 - start_y;
        let rem_h = (height - y0).min(4);
        let blk_row = &src_blocks[by * src_block_stride..];

        if rem_h == 4 {
            let (in_blks, _) = blk_row[..full_bx * 4].as_chunks::<4>();
            let (d0_all, rest) = dst_band[local_y0 * dst_stride..].split_at_mut(dst_stride);
            let (d1_all, rest) = rest.split_at_mut(dst_stride);
            let (d2_all, d3_all) = rest.split_at_mut(dst_stride);

            let (o0, _) = d0_all[..full_bx * 8].as_chunks_mut::<8>();
            let (o1, _) = d1_all[..full_bx * 8].as_chunks_mut::<8>();
            let (o2, _) = d2_all[..full_bx * 8].as_chunks_mut::<8>();
            let (o3, _) = d3_all[..full_bx * 8].as_chunks_mut::<8>();

            for ((((blk, r0), r1), r2), r3) in in_blks.iter().zip(o0).zip(o1).zip(o2).zip(o3) {
                let lo_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk[0]);
                let hi_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk[1]);
                let mask = u16::from_le_bytes([blk[2], blk[3]]) as usize;
                let lo2 = (lo_px as u32) | ((lo_px as u32) << 16);
                let diff = (lo_px ^ hi_px) as u32;
                let xor2 = diff | (diff << 16);

                let emit = |nib: usize| -> [u8; 8] {
                    let w0 = lo2 ^ (xor2 & BTC_PAIR_MASK_U32[nib & 3]);
                    let w1 = lo2 ^ (xor2 & BTC_PAIR_MASK_U32[(nib >> 2) & 3]);
                    ((w0 as u64) | ((w1 as u64) << 32)).to_le_bytes()
                };
                *r0 = emit(mask & 0xF);
                *r1 = emit((mask >> 4) & 0xF);
                *r2 = emit((mask >> 8) & 0xF);
                *r3 = emit((mask >> 12) & 0xF);
            }

            if rem_w != 0 {
                let boff = full_bx * 4;
                let lo_b = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff]).to_le_bytes();
                let hi_b = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff + 1]).to_le_bytes();
                let mask = u16::from_le_bytes([blk_row[boff + 2], blk_row[boff + 3]]);
                let x_byte = full_bx * 8;
                for (r, row_dst) in [d0_all, d1_all, d2_all, d3_all].into_iter().enumerate() {
                    let nib = (mask >> (r * 4)) & 0xF;
                    for c in 0..rem_w {
                        let px = if ((nib >> c) & 1) != 0 { hi_b } else { lo_b };
                        let off = x_byte + c * 2;
                        row_dst[off] = px[0];
                        row_dst[off + 1] = px[1];
                    }
                }
            }
        } else {
            let total_bx = Btc4x4::blocks_x(width);
            for bx in 0..total_bx {
                let boff = bx * 4;
                let lo_b = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff]).to_le_bytes();
                let hi_b = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff + 1]).to_le_bytes();
                let mask = u16::from_le_bytes([blk_row[boff + 2], blk_row[boff + 3]]);
                let x0 = bx * 4;
                let cw = (width - x0).min(4);
                for r in 0..rem_h {
                    let nib = (mask >> (r * 4)) & 0xF;
                    let row_off = (local_y0 + r) * dst_stride + x0 * 2;
                    for c in 0..cw {
                        let px = if ((nib >> c) & 1) != 0 { hi_b } else { lo_b };
                        dst_band[row_off + c * 2] = px[0];
                        dst_band[row_off + c * 2 + 1] = px[1];
                    }
                }
            }
        }
    }
}

/// Row-band helper: decodes a [`Btc4x4`] stream directly into little-endian `RGB565`
/// (`FourCc::RGBP`) over block rows `block_y_range` with **zero intermediate `R8` buffer**.
///
/// Bit-exact with [`decode_r8_btc4x4_band`] followed by [`gray8_to_rgb565_le_row`]. Exact N-core
/// band split parity, zero floats, zero division, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn decode_btc4x4_to_rgb565_le_band(
    src_blocks: &[u8],
    src_block_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    block_y_range: Range<usize>,
) {
    decode_btc4x4_to_rgb565_band_impl::<false>(
        src_blocks,
        src_block_stride,
        width,
        height,
        dst_band,
        dst_stride,
        block_y_range,
    );
}

/// Row-band helper: decodes a [`Btc4x4`] stream directly into big-endian `RGB565`
/// (`FourCc::RGBR`, SPI LCD wire order) over block rows `block_y_range` with **zero intermediate
/// `R8` buffer**.
///
/// Bit-exact with [`decode_r8_btc4x4_band`] followed by [`gray8_to_rgb565_be_row`]. Exact N-core
/// band split parity, zero floats, zero division, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn decode_btc4x4_to_rgb565_be_band(
    src_blocks: &[u8],
    src_block_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    block_y_range: Range<usize>,
) {
    decode_btc4x4_to_rgb565_band_impl::<true>(
        src_blocks,
        src_block_stride,
        width,
        height,
        dst_band,
        dst_stride,
        block_y_range,
    );
}

#[allow(clippy::too_many_arguments)]
fn decode_btc4x4_to_rgb565_scale2x_band_impl<const BIG_ENDIAN: bool>(
    src_blocks: &[u8],
    src_block_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    block_y_range: Range<usize>,
) {
    if src_width == 0 || src_height == 0 || block_y_range.is_empty() {
        return;
    }
    let total_by = Btc4x4::blocks_y(src_height);
    assert!(
        block_y_range.end <= total_by,
        "block_y_range end {} exceeds blocks_y {}",
        block_y_range.end,
        total_by
    );
    let full_bx = src_width / 4;
    let rem_w = src_width & 3;
    let start_dst_y = block_y_range.start * 8;

    for by in block_y_range {
        let sy0 = by * 4;
        let rem_h = (src_height - sy0).min(4);
        let local_dy0 = by * 8 - start_dst_y;
        let blk_row = &src_blocks[by * src_block_stride..];

        if rem_h == 4 {
            let (in_blks, _) = blk_row[..full_bx * 4].as_chunks::<4>();
            let (d0, rest) = dst_band[local_dy0 * dst_stride..].split_at_mut(dst_stride);
            let (d1, rest) = rest.split_at_mut(dst_stride);
            let (d2, rest) = rest.split_at_mut(dst_stride);
            let (d3, rest) = rest.split_at_mut(dst_stride);
            let (d4, rest) = rest.split_at_mut(dst_stride);
            let (d5, rest) = rest.split_at_mut(dst_stride);
            let (d6, d7) = rest.split_at_mut(dst_stride);

            let bulk_bytes = full_bx * 16;
            let (q0, _) = d0[..bulk_bytes].as_chunks_mut::<16>();
            let (q1, _) = d1[..bulk_bytes].as_chunks_mut::<16>();
            let (q2, _) = d2[..bulk_bytes].as_chunks_mut::<16>();
            let (q3, _) = d3[..bulk_bytes].as_chunks_mut::<16>();
            let (q4, _) = d4[..bulk_bytes].as_chunks_mut::<16>();
            let (q5, _) = d5[..bulk_bytes].as_chunks_mut::<16>();
            let (q6, _) = d6[..bulk_bytes].as_chunks_mut::<16>();
            let (q7, _) = d7[..bulk_bytes].as_chunks_mut::<16>();

            for (bx, blk) in in_blks.iter().enumerate() {
                let lo_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk[0]);
                let hi_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk[1]);
                let mask = u16::from_le_bytes([blk[2], blk[3]]) as usize;
                let lo2 = (lo_px as u32) | ((lo_px as u32) << 16);
                let diff = (lo_px ^ hi_px) as u32;
                let xor2 = diff | (diff << 16);

                let expand_row = |nib: usize| -> [u8; 16] {
                    let w0 = (lo2 ^ (xor2 & BTC_BIT_MASK_U32[nib & 1])).to_le_bytes();
                    let w1 = (lo2 ^ (xor2 & BTC_BIT_MASK_U32[(nib >> 1) & 1])).to_le_bytes();
                    let w2 = (lo2 ^ (xor2 & BTC_BIT_MASK_U32[(nib >> 2) & 1])).to_le_bytes();
                    let w3 = (lo2 ^ (xor2 & BTC_BIT_MASK_U32[(nib >> 3) & 1])).to_le_bytes();
                    [
                        w0[0], w0[1], w0[2], w0[3], w1[0], w1[1], w1[2], w1[3], w2[0], w2[1],
                        w2[2], w2[3], w3[0], w3[1], w3[2], w3[3],
                    ]
                };

                let r0 = expand_row(mask & 0xF);
                let r1 = expand_row((mask >> 4) & 0xF);
                let r2 = expand_row((mask >> 8) & 0xF);
                let r3 = expand_row((mask >> 12) & 0xF);
                q0[bx] = r0;
                q1[bx] = r0;
                q2[bx] = r1;
                q3[bx] = r1;
                q4[bx] = r2;
                q5[bx] = r2;
                q6[bx] = r3;
                q7[bx] = r3;
            }

            if rem_w != 0 {
                let boff = full_bx * 4;
                let lo_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff]);
                let hi_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff + 1]);
                let lo2 = ((lo_px as u32) | ((lo_px as u32) << 16)).to_le_bytes();
                let hi2 = ((hi_px as u32) | ((hi_px as u32) << 16)).to_le_bytes();
                let mask = u16::from_le_bytes([blk_row[boff + 2], blk_row[boff + 3]]);
                let x_byte = full_bx * 16;
                let row_pairs = [(d0, d1), (d2, d3), (d4, d5), (d6, d7)];
                for (r, (re, ro)) in row_pairs.into_iter().enumerate() {
                    let nib = (mask >> (r * 4)) & 0xF;
                    for c in 0..rem_w {
                        let pair = if ((nib >> c) & 1) != 0 { hi2 } else { lo2 };
                        let off = x_byte + c * 4;
                        re[off..off + 4].copy_from_slice(&pair);
                        ro[off..off + 4].copy_from_slice(&pair);
                    }
                }
            }
        } else {
            let total_bx = Btc4x4::blocks_x(src_width);
            for bx in 0..total_bx {
                let boff = bx * 4;
                let lo_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff]);
                let hi_px = pack_gray_rgb565_wire::<BIG_ENDIAN>(blk_row[boff + 1]);
                let lo2 = ((lo_px as u32) | ((lo_px as u32) << 16)).to_le_bytes();
                let hi2 = ((hi_px as u32) | ((hi_px as u32) << 16)).to_le_bytes();
                let mask = u16::from_le_bytes([blk_row[boff + 2], blk_row[boff + 3]]);
                let x0 = bx * 4;
                let cw = (src_width - x0).min(4);
                for r in 0..rem_h {
                    let nib = (mask >> (r * 4)) & 0xF;
                    let off_e = (local_dy0 + r * 2) * dst_stride + x0 * 4;
                    let off_o = (local_dy0 + r * 2 + 1) * dst_stride + x0 * 4;
                    for c in 0..cw {
                        let pair = if ((nib >> c) & 1) != 0 { hi2 } else { lo2 };
                        dst_band[off_e + c * 4..off_e + c * 4 + 4].copy_from_slice(&pair);
                        dst_band[off_o + c * 4..off_o + c * 4 + 4].copy_from_slice(&pair);
                    }
                }
            }
        }
    }
}

/// Row-band helper: decodes a `src_width × src_height` [`Btc4x4`] stream directly into a 2×
/// nearest-upscaled (`2*src_width × 2*src_height`) little-endian `RGB565` (`FourCc::RGBP`)
/// display buffer over block rows `block_y_range` with **zero intermediate `R8` buffer**.
///
/// Each 4×4 `Btc4x4` block expands directly into an 8×8 `RGB565` tile (e.g. `160×120` 4.8 KB
/// stream → `320×240` display, or `320×240` 19.2 KB stream → `640×480` display). `dst_band`
/// starts at destination row `block_y_range.start * 8`. Exact N-core band split parity, zero
/// floats, zero division, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn decode_btc4x4_to_rgb565_scale2x_le_band(
    src_blocks: &[u8],
    src_block_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    block_y_range: Range<usize>,
) {
    decode_btc4x4_to_rgb565_scale2x_band_impl::<false>(
        src_blocks,
        src_block_stride,
        src_width,
        src_height,
        dst_band,
        dst_stride,
        block_y_range,
    );
}

/// Row-band helper: decodes a `src_width × src_height` [`Btc4x4`] stream directly into a 2×
/// nearest-upscaled (`2*src_width × 2*src_height`) big-endian `RGB565` (`FourCc::RGBR`, SPI LCD
/// wire order) display buffer over block rows `block_y_range` with **zero intermediate `R8`
/// buffer**.
///
/// `dst_band` starts at destination row `block_y_range.start * 8`. Exact N-core band split
/// parity, zero floats, zero division, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn decode_btc4x4_to_rgb565_scale2x_be_band(
    src_blocks: &[u8],
    src_block_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    block_y_range: Range<usize>,
) {
    decode_btc4x4_to_rgb565_scale2x_band_impl::<true>(
        src_blocks,
        src_block_stride,
        src_width,
        src_height,
        dst_band,
        dst_stride,
        block_y_range,
    );
}

#[inline(always)]
const fn box2_r8_pair_u32(t: u32, b: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    const ROUND: u32 = 0x0002_0002;
    let sum = (t & MASK)
        .wrapping_add(b & MASK)
        .wrapping_add((t >> 8) & MASK)
        .wrapping_add((b >> 8) & MASK)
        .wrapping_add(ROUND);
    let avg = (sum >> 2) & MASK;
    (avg & 0xFF) | ((avg >> 8) & 0xFF00)
}

/// 4-pixel 32-bit SWAR 2×2 box-average grayscale pyramid downscaler (`R8` → half-res `R8`, exact
/// `(a + b + c + d + 2) >> 2`), reading 8+8 source bytes per 4 output bytes (zero division, zero
/// floats, zero allocation, zero `unsafe`).
pub fn r8_box_downscale_2x_row(top: &[u8], bottom: &[u8], dst: &mut [u8], dst_width: usize) {
    if dst_width == 0 {
        return;
    }
    let src_bytes = dst_width * 2;
    let top = &top[..src_bytes];
    let bottom = &bottom[..src_bytes];
    let dst = &mut dst[..dst_width];

    let (t_octs, t_tail) = top.as_chunks::<8>();
    let (b_octs, b_tail) = bottom.as_chunks::<8>();
    let (d_quads, d_tail) = dst.as_chunks_mut::<4>();

    for ((d, t), b) in d_quads.iter_mut().zip(t_octs).zip(b_octs) {
        let t0 = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
        let b0 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let t1 = u32::from_le_bytes([t[4], t[5], t[6], t[7]]);
        let b1 = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        let p01 = box2_r8_pair_u32(t0, b0);
        let p23 = box2_r8_pair_u32(t1, b1);
        *d = (p01 | (p23 << 16)).to_le_bytes();
    }

    for (i, d) in d_tail.iter_mut().enumerate() {
        let x = i * 2;
        let s = t_tail[x] as u16 + t_tail[x + 1] as u16 + b_tail[x] as u16 + b_tail[x + 1] as u16;
        *d = ((s + 2) >> 2) as u8;
    }
}

/// Row-band helper: 4-pixel SWAR 2×2 box-average grayscale pyramid downscaler (`R8` → half-res
/// `R8`, e.g. `1920×1080 → 960×540` or `1280×720 → 640×360`) over half-res output rows `y_range`,
/// with exact N-core band split parity. Zero division, zero floats, zero allocation, zero `unsafe`.
pub fn r8_box_downscale_2x_band(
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
        let top = &src[(2 * y) * src_stride..];
        let bot = &src[(2 * y + 1) * src_stride..];
        r8_box_downscale_2x_row(
            top,
            bot,
            &mut dst_band[(y - start) * dst_stride..],
            dst_width,
        );
    }
}

/// 4-pixel 32-bit SWAR 4×4 box-average grayscale pyramid downscaler (`R8` → quarter-res `R8`,
/// exact `(sum_16 + 8) >> 4`), reading 16 bytes × 4 rows (64 source bytes) per 4-byte output
/// store (zero division, zero floats, zero allocation, zero `unsafe`).
pub fn r8_box_downscale_4x_row(rows: [&[u8]; 4], dst: &mut [u8], dst_width: usize) {
    if dst_width == 0 {
        return;
    }
    let src_bytes = dst_width * 4;
    let r0 = &rows[0][..src_bytes];
    let r1 = &rows[1][..src_bytes];
    let r2 = &rows[2][..src_bytes];
    let r3 = &rows[3][..src_bytes];
    let dst = &mut dst[..dst_width];

    let (r0_q, r0_t) = r0.as_chunks::<16>();
    let (r1_q, r1_t) = r1.as_chunks::<16>();
    let (r2_q, r2_t) = r2.as_chunks::<16>();
    let (r3_q, r3_t) = r3.as_chunks::<16>();
    let (d_q, d_t) = dst.as_chunks_mut::<4>();

    for ((((d, s0), s1), s2), s3) in d_q.iter_mut().zip(r0_q).zip(r1_q).zip(r2_q).zip(r3_q) {
        let c0 = s0.as_chunks::<4>().0;
        let c1 = s1.as_chunks::<4>().0;
        let c2 = s2.as_chunks::<4>().0;
        let c3 = s3.as_chunks::<4>().0;
        let p0 = box4_luma_one_u32(
            u32::from_le_bytes(c0[0]),
            u32::from_le_bytes(c1[0]),
            u32::from_le_bytes(c2[0]),
            u32::from_le_bytes(c3[0]),
        );
        let p1 = box4_luma_one_u32(
            u32::from_le_bytes(c0[1]),
            u32::from_le_bytes(c1[1]),
            u32::from_le_bytes(c2[1]),
            u32::from_le_bytes(c3[1]),
        );
        let p2 = box4_luma_one_u32(
            u32::from_le_bytes(c0[2]),
            u32::from_le_bytes(c1[2]),
            u32::from_le_bytes(c2[2]),
            u32::from_le_bytes(c3[2]),
        );
        let p3 = box4_luma_one_u32(
            u32::from_le_bytes(c0[3]),
            u32::from_le_bytes(c1[3]),
            u32::from_le_bytes(c2[3]),
            u32::from_le_bytes(c3[3]),
        );
        *d = [p0, p1, p2, p3];
    }

    for ((((d, s0), s1), s2), s3) in d_t
        .iter_mut()
        .zip(r0_t.as_chunks::<4>().0)
        .zip(r1_t.as_chunks::<4>().0)
        .zip(r2_t.as_chunks::<4>().0)
        .zip(r3_t.as_chunks::<4>().0)
    {
        *d = box4_luma_one_u32(
            u32::from_le_bytes(*s0),
            u32::from_le_bytes(*s1),
            u32::from_le_bytes(*s2),
            u32::from_le_bytes(*s3),
        );
    }
}

/// Row-band helper: 4-pixel SWAR 4×4 box-average grayscale pyramid downscaler (`R8` → quarter-res
/// `R8`, e.g. `1920×1080 → 480×270` or `1280×720 → 320×180`) over quarter-res output rows
/// `y_range`, with exact N-core band split parity. Zero division, zero floats, zero allocation,
/// zero `unsafe`.
pub fn r8_box_downscale_4x_band(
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
        r8_box_downscale_4x_row(rows, &mut dst_band[(y - start) * dst_stride..], dst_width);
    }
}

/// Detected FAST-9 keypoint corner returned by [`r8_fast9_corners_band`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FastCorner {
    pub x: u16,
    pub y: u16,
    /// Maximum FAST-9 contiguous-arc contrast (`1..=255`, strictly `> threshold`).
    pub score: u8,
}

#[inline(always)]
const fn fast9_has_contiguous_9(mask16: u32) -> bool {
    let m = mask16 | (mask16 << 16);
    let m2 = m & (m >> 1);
    let m4 = m2 & (m2 >> 2);
    let m8 = m4 & (m4 >> 4);
    (m8 & (m >> 8)) != 0
}

/// Evaluates FAST-9 corner response at interior pixel `(x, y)` (`3 <= x < width - 3`,
/// `3 <= y < height - 3`), returning `0` if not a corner at `threshold` or its contrast score
/// (`1..=255`, strictly `> threshold`) when detected.
#[inline(always)]
fn fast9_score_at(src: &[u8], stride: usize, x: usize, y: usize, threshold: u8) -> u8 {
    let row0 = y * stride;
    let c = src[row0 + x] as i16;
    let t = threshold as i16;
    let hi = c + t;
    let lo = c - t;

    // 1. Fast 2-cardinal (N/S) then 4-cardinal (N/S/E/W) prefilter:
    //    Any 9-contiguous arc on the 16-px Bresenham ring MUST include >= 1 of {N, S}
    //    AND >= 1 of {E, W} (zero false negatives for FAST-9, rejects >95% of pixels).
    let r_m3 = (y - 3) * stride;
    let r_p3 = (y + 3) * stride;
    let p0 = src[r_m3 + x] as i16;
    let p8 = src[r_p3 + x] as i16;
    let b_ns = (p0 > hi) || (p8 > hi);
    let d_ns = (p0 < lo) || (p8 < lo);
    if !b_ns && !d_ns {
        return 0;
    }

    let p4 = src[row0 + x + 3] as i16;
    let p12 = src[row0 + x - 3] as i16;
    let can_bright = b_ns && ((p4 > hi) || (p12 > hi));
    let can_dark = d_ns && ((p4 < lo) || (p12 < lo));
    if !can_bright && !can_dark {
        return 0;
    }

    // 2. Load the remaining 12 ring pixels and build 16-bit bright/dark masks.
    let r_m2 = (y - 2) * stride;
    let r_m1 = (y - 1) * stride;
    let r_p1 = (y + 1) * stride;
    let r_p2 = (y + 2) * stride;
    let ring: [i16; 16] = [
        p0,
        src[r_m3 + x + 1] as i16,
        src[r_m2 + x + 2] as i16,
        src[r_m1 + x + 3] as i16,
        p4,
        src[r_p1 + x + 3] as i16,
        src[r_p2 + x + 2] as i16,
        src[r_p3 + x + 1] as i16,
        p8,
        src[r_p3 + x - 1] as i16,
        src[r_p2 + x - 2] as i16,
        src[r_p1 + x - 3] as i16,
        p12,
        src[r_m1 + x - 3] as i16,
        src[r_m2 + x - 2] as i16,
        src[r_m3 + x - 1] as i16,
    ];

    let mut b_mask = 0u32;
    let mut d_mask = 0u32;
    for (k, &p) in ring.iter().enumerate() {
        b_mask |= u32::from(p > hi) << k;
        d_mask |= u32::from(p < lo) << k;
    }

    let is_bright = can_bright && fast9_has_contiguous_9(b_mask);
    let is_dark = can_dark && fast9_has_contiguous_9(d_mask);
    if !is_bright && !is_dark {
        return 0;
    }

    // 3. Exact FAST-9 contrast score: max over 16 starting positions of min(9-arc contrast).
    let mut best = 0i16;
    if is_bright {
        for s in 0..16 {
            let mut m = 255i16;
            for k in 0..9 {
                let d = ring[(s + k) & 15] - c;
                if d < m {
                    m = d;
                }
            }
            if m > best {
                best = m;
            }
        }
    }
    if is_dark {
        for s in 0..16 {
            let mut m = 255i16;
            for k in 0..9 {
                let d = c - ring[(s + k) & 15];
                if d < m {
                    m = d;
                }
            }
            if m > best {
                best = m;
            }
        }
    }
    best.clamp(1, 255) as u8
}

/// Pure-integer, zero-allocation FAST-9 corner detector on `R8` luma over rows `y_range`, writing
/// up to `out.len()` detected corners into `out` and returning the number of corners written.
///
/// Uses the standard 16-pixel Bresenham circle (radius `3`) with a 2-cardinal / 4-cardinal fast
/// rejection prefilter and branchless 16-bit wraparound contiguous-9 test.
///
/// When `nms` is `true`, performs exact 3×3 non-maximum suppression directly against `src` with
/// deterministic raster tie-breaking (`s > prev_nb && s >= next_nb`) — zero scratch buffers, zero
/// heap allocation, and **exact N-core band split parity** even right across `y_range` boundaries.
/// Zero floats, zero division, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_fast9_corners_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    threshold: u8,
    nms: bool,
    y_range: Range<usize>,
    out: &mut [FastCorner],
) -> usize {
    if width < 7 || height < 7 || out.is_empty() || y_range.is_empty() {
        return 0;
    }
    let y_start = y_range.start.max(3);
    let y_end = y_range.end.min(height - 3).min(u16::MAX as usize + 1);
    let x_end = (width - 3).min(u16::MAX as usize + 1);
    if y_start >= y_end || x_end <= 3 {
        return 0;
    }
    let max_y_in = height - 3;
    let max_x_in = width - 3;

    let mut count = 0usize;
    let cap = out.len();

    for y in y_start..y_end {
        for x in 3..x_end {
            let s = fast9_score_at(src, src_stride, x, y, threshold);
            if s == 0 {
                continue;
            }
            if nms {
                // Check 4 raster-preceding neighbors with strict `>`, and 4 raster-following
                // neighbors with `>=` so adjacent equal-score plateaus deterministically keep
                // their first pixel regardless of N-core band split boundaries.
                let mut suppressed = false;
                let prev_nbs = [(x - 1, y - 1), (x, y - 1), (x + 1, y - 1), (x - 1, y)];
                for (nx, ny) in prev_nbs {
                    if nx >= 3
                        && nx < max_x_in
                        && ny >= 3
                        && ny < max_y_in
                        && fast9_score_at(src, src_stride, nx, ny, threshold) >= s
                    {
                        suppressed = true;
                        break;
                    }
                }
                if suppressed {
                    continue;
                }
                let next_nbs = [(x + 1, y), (x - 1, y + 1), (x, y + 1), (x + 1, y + 1)];
                for (nx, ny) in next_nbs {
                    if nx >= 3
                        && nx < max_x_in
                        && ny >= 3
                        && ny < max_y_in
                        && fast9_score_at(src, src_stride, nx, ny, threshold) > s
                    {
                        suppressed = true;
                        break;
                    }
                }
                if suppressed {
                    continue;
                }
            }

            out[count] = FastCorner {
                x: x as u16,
                y: y as u16,
                score: s,
            };
            count += 1;
            if count == cap {
                return count;
            }
        }
    }
    count
}

/// Patch half-size (`15` px → `31×31` patch) sampled by [`r8_brief256_extract`].
pub const BRIEF256_PATCH_RADIUS: usize = 15;

/// Compile-time deterministic isotropic Gaussian-like 256-pair sampling pattern inside `[-15, 15]`
/// (`sigma ≈ 5.5` via sum of 3 uniform `[-5, 5]` draws, rejecting degenerate `(x1, y1) == (x2, y2)`
/// pairs). Stored as a 1024-byte `.rodata` table with zero runtime initialization cost.
const fn build_brief256_pairs() -> [(i8, i8, i8, i8); 256] {
    let mut pairs = [(0i8, 0i8, 0i8, 0i8); 256];
    let mut state = 0x9E37_79B9u32;

    const fn next_gauss(s: u32) -> (i8, u32) {
        let s1 = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let u1 = (((s1 >> 16) % 11) as i8) - 5;
        let s2 = s1.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let u2 = (((s2 >> 16) % 11) as i8) - 5;
        let s3 = s2.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let u3 = (((s3 >> 16) % 11) as i8) - 5;
        (u1 + u2 + u3, s3)
    }

    let mut i = 0usize;
    while i < 256 {
        let (x1, s1) = next_gauss(state);
        let (y1, s2) = next_gauss(s1);
        let (x2, s3) = next_gauss(s2);
        let (y2, s4) = next_gauss(s3);
        state = s4;
        if x1 == x2 && y1 == y2 {
            continue;
        }
        pairs[i] = (x1, y1, x2, y2);
        i += 1;
    }
    pairs
}

const BRIEF256_PAIRS: [(i8, i8, i8, i8); 256] = build_brief256_pairs();

/// 256-bit binary feature descriptor (`[u32; 8]` = 32 bytes) extracted around a [`FastCorner`] via
/// [`r8_brief256_extract`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Brief256(pub [u32; 8]);

impl Brief256 {
    /// Hamming distance (`0..=256`) between `self` and `other`.
    #[inline(always)]
    pub const fn hamming(&self, other: &Self) -> u16 {
        brief256_hamming(self, other)
    }
}

/// Exact Hamming distance (`0..=256`) between two [`Brief256`] binary descriptors using
/// `u32::count_ones` (pure `#![no_std]`, zero floats, zero allocation, zero `unsafe`).
#[inline(always)]
pub const fn brief256_hamming(a: &Brief256, b: &Brief256) -> u16 {
    ((a.0[0] ^ b.0[0]).count_ones()
        + (a.0[1] ^ b.0[1]).count_ones()
        + (a.0[2] ^ b.0[2]).count_ones()
        + (a.0[3] ^ b.0[3]).count_ones()
        + (a.0[4] ^ b.0[4]).count_ones()
        + (a.0[5] ^ b.0[5]).count_ones()
        + (a.0[6] ^ b.0[6]).count_ones()
        + (a.0[7] ^ b.0[7]).count_ones()) as u16
}

/// Extracts [`Brief256`] 256-bit binary descriptors from an `R8` luma image for a slice of
/// [`FastCorner`] keypoints (1:1 aligned with `corners[..n]` where `n = corners.len().min(out.len())`),
/// returning the number of descriptors written.
///
/// Interior keypoints (`15 <= x < width - 15`, `15 <= y < height - 15`) run the direct unchecked
/// fast path; keypoints near the image border clamp patch coordinates safely to `[0, width - 1] ×
/// [0, height - 1]`. Pure `#![no_std]`, zero floats, zero division, zero allocation, zero `unsafe`.
pub fn r8_brief256_extract(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    corners: &[FastCorner],
    out: &mut [Brief256],
) -> usize {
    if width == 0 || height == 0 {
        return 0;
    }
    let n = corners.len().min(out.len());
    let max_x = (width - 1) as isize;
    let max_y = (height - 1) as isize;
    let r = BRIEF256_PATCH_RADIUS;

    for (corner, dst) in corners[..n].iter().zip(out[..n].iter_mut()) {
        let cx = (corner.x as usize).min(width - 1);
        let cy = (corner.y as usize).min(height - 1);
        let interior = cx >= r && cx + r < width && cy >= r && cy + r < height;
        let mut words = [0u32; 8];

        if interior {
            let cx_i = cx as isize;
            let cy_i = cy as isize;
            for (wi, chunk) in BRIEF256_PAIRS.as_chunks::<32>().0.iter().enumerate() {
                let mut w = 0u32;
                for (bit, &(x1, y1, x2, y2)) in chunk.iter().enumerate() {
                    let p1 = src[((cy_i + y1 as isize) as usize) * src_stride
                        + (cx_i + x1 as isize) as usize];
                    let p2 = src[((cy_i + y2 as isize) as usize) * src_stride
                        + (cx_i + x2 as isize) as usize];
                    w |= u32::from(p1 < p2) << bit;
                }
                words[wi] = w;
            }
        } else {
            let cx_i = cx as isize;
            let cy_i = cy as isize;
            for (wi, chunk) in BRIEF256_PAIRS.as_chunks::<32>().0.iter().enumerate() {
                let mut w = 0u32;
                for (bit, &(x1, y1, x2, y2)) in chunk.iter().enumerate() {
                    let sx1 = (cx_i + x1 as isize).clamp(0, max_x) as usize;
                    let sy1 = (cy_i + y1 as isize).clamp(0, max_y) as usize;
                    let sx2 = (cx_i + x2 as isize).clamp(0, max_x) as usize;
                    let sy2 = (cy_i + y2 as isize).clamp(0, max_y) as usize;
                    w |=
                        u32::from(src[sy1 * src_stride + sx1] < src[sy2 * src_stride + sx2]) << bit;
                }
                words[wi] = w;
            }
        }
        *dst = Brief256(words);
    }
    n
}

/// One matched BRIEF-256 descriptor pair returned by [`brief256_match_ratio`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BriefMatch {
    pub query_idx: u16,
    pub train_idx: u16,
    /// Hamming distance (`0..=256`) between `query[query_idx]` and `train[train_idx]`.
    pub distance: u16,
}

/// Pure-integer brute-force [`Brief256`] matcher with maximum Hamming distance threshold and
/// Lowe's second-best ratio test (`best_dist * ratio_den <= second_best_dist * ratio_num`, e.g.
/// `ratio_num = 3, ratio_den = 4` for `0.75×`).
///
/// Writes up to `out.len()` accepted [`BriefMatch`] pairs into `out` and returns the count
/// written. When `train.len() == 1` or `ratio_den == 0`, skips the ratio test and accepts iff
/// `best_dist <= max_hamming`. Pure `#![no_std]`, zero floats, zero division, zero allocation,
/// zero `unsafe`.
pub fn brief256_match_ratio(
    query: &[Brief256],
    train: &[Brief256],
    max_hamming: u16,
    ratio_num: u16,
    ratio_den: u16,
    out: &mut [BriefMatch],
) -> usize {
    if query.is_empty() || train.is_empty() || out.is_empty() {
        return 0;
    }
    let q_len = query.len().min(u16::MAX as usize + 1);
    let t_len = train.len().min(u16::MAX as usize + 1);
    let cap = out.len();
    let check_ratio = t_len >= 2 && ratio_den > 0 && ratio_num < ratio_den;
    let rn = ratio_num as u32;
    let rd = ratio_den as u32;

    let mut count = 0usize;
    for (qi, q) in query[..q_len].iter().enumerate() {
        let mut best_d = u16::MAX;
        let mut second_d = u16::MAX;
        let mut best_ti = 0usize;

        for (ti, t) in train[..t_len].iter().enumerate() {
            let d = brief256_hamming(q, t);
            if d < best_d {
                second_d = best_d;
                best_d = d;
                best_ti = ti;
            } else if d < second_d {
                second_d = d;
            }
        }

        if best_d <= max_hamming && (!check_ratio || (best_d as u32) * rd <= (second_d as u32) * rn)
        {
            out[count] = BriefMatch {
                query_idx: qi as u16,
                train_idx: best_ti as u16,
                distance: best_d,
            };
            count += 1;
            if count == cap {
                return count;
            }
        }
    }
    count
}

/// Sparse optical-flow track result for one keypoint in Q4 fixed-point pixel coordinates
/// (`16 == 1.0` pixel), produced by [`r8_track_corners_sad_band`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowTrack {
    /// Refined tracked X position in Q4 (`x * 16 + sub_x`, saturating `i16`).
    pub x_q4: i16,
    /// Refined tracked Y position in Q4 (`y * 16 + sub_y`, saturating `i16`).
    pub y_q4: i16,
    /// Horizontal displacement from the input corner in Q4 (`x_q4 - corner.x * 16`).
    pub dx_q4: i16,
    /// Vertical displacement from the input corner in Q4 (`y_q4 - corner.y * 16`).
    pub dy_q4: i16,
    /// Minimum 7×7 patch SAD (`0..=12_495`, or `u16::MAX` when out of bounds).
    pub sad: u16,
    /// `true` when the keypoint stayed inside the 7×7 valid margin and achieved `sad <= max_sad`.
    pub ok: bool,
}

#[inline(always)]
fn sad_7x7_pruned(
    tpl: &[u8; 49],
    curr: &[u8],
    curr_stride: usize,
    cx: usize,
    cy: usize,
    limit: u32,
) -> u32 {
    let mut acc = 0u32;
    let x0 = cx - 3;
    let y0 = cy - 3;
    for r in 0..7 {
        let crow = &curr[(y0 + r) * curr_stride + x0..(y0 + r) * curr_stride + x0 + 7];
        let trow = &tpl[r * 7..r * 7 + 7];
        acc += crow[0].abs_diff(trow[0]) as u32
            + crow[1].abs_diff(trow[1]) as u32
            + crow[2].abs_diff(trow[2]) as u32
            + crow[3].abs_diff(trow[3]) as u32
            + crow[4].abs_diff(trow[4]) as u32
            + crow[5].abs_diff(trow[5]) as u32
            + crow[6].abs_diff(trow[6]) as u32;
        if acc >= limit {
            return acc;
        }
    }
    acc
}

/// 1D parabolic subpixel vertex offset in Q4 (`[-8, +8]` == `[-0.5, +0.5]` px) around an integer
/// SAD minimum `(sm, s0, sp)` using pure 32-bit integer arithmetic (zero floats, zero 64-bit div).
#[inline(always)]
const fn parabolic_sub_q4(sm: u32, s0: u32, sp: u32) -> i32 {
    if s0 > sm || s0 > sp {
        return 0;
    }
    let den = (sm + sp).saturating_sub(2 * s0) as i32;
    if den <= 0 {
        return 0;
    }
    let num = (sm as i32 - sp as i32) * 8;
    let rounded = if num >= 0 {
        (num + (den >> 1)) / den
    } else {
        (num - (den >> 1)) / den
    };
    if rounded < -8 {
        -8
    } else if rounded > 8 {
        8
    } else {
        rounded
    }
}

#[inline(always)]
const fn clamp_i16(v: i32) -> i16 {
    if v < i16::MIN as i32 {
        i16::MIN
    } else if v > i16::MAX as i32 {
        i16::MAX
    } else {
        v as i16
    }
}

/// Pure-integer, zero-allocation sparse 7×7 block-SAD optical-flow tracker with 1D parabolic Q4
/// (`16 == 1.0` px) subpixel refinement over corner slice range `point_range` (`0..corners.len()`),
/// writing `point_range.len()` [`FlowTrack`] results starting at `out_band[0]`.
///
/// - Clamps `search_radius` to `1..=8` (`3×3` up to `17×17` search window).
/// - Copies each 7×7 template into a 49-byte stack buffer and seeds the search at `(0, 0)` for
///   fast early-exit SAD pruning and stationary tie-breaking.
/// - Guarantees **exact N-core point-range split parity** (`0..mid`, `mid..n` matches `0..n`
///   bit-for-bit). Zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_track_corners_sad_band(
    prev: &[u8],
    prev_stride: usize,
    curr: &[u8],
    curr_stride: usize,
    width: usize,
    height: usize,
    corners: &[FastCorner],
    search_radius: usize,
    max_sad: u16,
    point_range: Range<usize>,
    out_band: &mut [FlowTrack],
) {
    assert!(
        point_range.end <= corners.len(),
        "point_range end {} exceeds corners len {}",
        point_range.end,
        corners.len()
    );
    let len = point_range.len();
    assert!(
        out_band.len() >= len,
        "out_band len {} smaller than point_range len {}",
        out_band.len(),
        len
    );
    if len == 0 {
        return;
    }

    let r = search_radius.clamp(1, 8) as isize;
    let valid_frame = width >= 7 && height >= 7;
    let max_cx = width.saturating_sub(4);
    let max_cy = height.saturating_sub(4);

    let mut tpl = [0u8; 49];
    let start = point_range.start;

    for (idx, corner) in corners[point_range].iter().enumerate() {
        let cx = corner.x as usize;
        let cy = corner.y as usize;
        let base_x_q4 = (cx as i32) * 16;
        let base_y_q4 = (cy as i32) * 16;

        if !valid_frame || cx < 3 || cx > max_cx || cy < 3 || cy > max_cy {
            out_band[idx] = FlowTrack {
                x_q4: clamp_i16(base_x_q4),
                y_q4: clamp_i16(base_y_q4),
                dx_q4: 0,
                dy_q4: 0,
                sad: u16::MAX,
                ok: false,
            };
            continue;
        }

        // Load 7x7 template once into a 49-byte stack cache line.
        let x0 = cx - 3;
        let y0 = cy - 3;
        for row in 0..7 {
            let src_off = (y0 + row) * prev_stride + x0;
            tpl[row * 7..row * 7 + 7].copy_from_slice(&prev[src_off..src_off + 7]);
        }

        // Seed at (0, 0) first for tight early-exit pruning and stationary tie-breaking.
        let mut best_x = cx;
        let mut best_y = cy;
        let mut best_sad = sad_7x7_pruned(&tpl, curr, curr_stride, cx, cy, u32::MAX);

        let min_sx = (cx as isize - r).max(3) as usize;
        let max_sx = (cx as isize + r).min(max_cx as isize) as usize;
        let min_sy = (cy as isize - r).max(3) as usize;
        let max_sy = (cy as isize + r).min(max_cy as isize) as usize;

        if best_sad > 0 {
            for sy in min_sy..=max_sy {
                for sx in min_sx..=max_sx {
                    if sx == cx && sy == cy {
                        continue;
                    }
                    let s = sad_7x7_pruned(&tpl, curr, curr_stride, sx, sy, best_sad);
                    if s < best_sad {
                        best_sad = s;
                        best_x = sx;
                        best_y = sy;
                        if best_sad == 0 {
                            break;
                        }
                    }
                }
                if best_sad == 0 {
                    break;
                }
            }
        }

        let ok = best_sad <= max_sad as u32;
        let (sub_x, sub_y) = if ok && best_sad > 0 {
            let sx = if best_x > 3 && best_x < max_cx {
                let sl = sad_7x7_pruned(&tpl, curr, curr_stride, best_x - 1, best_y, u32::MAX);
                let sr = sad_7x7_pruned(&tpl, curr, curr_stride, best_x + 1, best_y, u32::MAX);
                parabolic_sub_q4(sl, best_sad, sr)
            } else {
                0
            };
            let sy = if best_y > 3 && best_y < max_cy {
                let su = sad_7x7_pruned(&tpl, curr, curr_stride, best_x, best_y - 1, u32::MAX);
                let sd = sad_7x7_pruned(&tpl, curr, curr_stride, best_x, best_y + 1, u32::MAX);
                parabolic_sub_q4(su, best_sad, sd)
            } else {
                0
            };
            (sx, sy)
        } else {
            (0, 0)
        };

        let x_q4 = (best_x as i32) * 16 + sub_x;
        let y_q4 = (best_y as i32) * 16 + sub_y;
        let _ = start;
        out_band[idx] = FlowTrack {
            x_q4: clamp_i16(x_q4),
            y_q4: clamp_i16(y_q4),
            dx_q4: clamp_i16(x_q4 - base_x_q4),
            dy_q4: clamp_i16(y_q4 - base_y_q4),
            sad: best_sad.min(u16::MAX as u32) as u16,
            ok,
        };
    }
}

/// Borrowed single-plane `R8` image view representing one level of a grayscale image pyramid
/// (level `0` = full resolution, level `1` = 1/2× via [`r8_box_downscale_2x_band`], level `2` =
/// 1/4×, etc.) for [`r8_track_corners_pyramidal_sad_band`].
#[derive(Clone, Copy, Debug)]
pub struct R8Level<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub width: usize,
    pub height: usize,
}

impl<'a> R8Level<'a> {
    #[inline(always)]
    pub const fn new(data: &'a [u8], stride: usize, width: usize, height: usize) -> Self {
        Self {
            data,
            stride,
            width,
            height,
        }
    }
}

/// Pure-integer, zero-allocation multi-scale pyramidal 7×7 block-SAD optical-flow tracker across
/// 1-, 2-, or 3-level (or deeper) `2×` [`r8_box_downscale_2x_band`] pyramids over corner range
/// `point_range`, writing `point_range.len()` [`FlowTrack`] results starting at `out_band[0]`.
///
/// `prev_levels` and `curr_levels` are ordered fine-to-coarse (`[L0, L1]` or `[L0, L1, L2]`).
/// Coarse-to-fine displacement propagation extends tracking range from `±8` px (single-level) to
/// `±32+` px/frame while retaining Q4 (`16 == 1.0` px) parabolic subpixel refinement at level `0`
/// and **exact N-core `point_range` split parity**. Zero floats, zero 64-bit division, zero heap
/// allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_track_corners_pyramidal_sad_band(
    prev_levels: &[R8Level<'_>],
    curr_levels: &[R8Level<'_>],
    corners: &[FastCorner],
    search_radius: usize,
    max_sad: u16,
    point_range: Range<usize>,
    out_band: &mut [FlowTrack],
) {
    assert!(
        point_range.end <= corners.len(),
        "point_range end {} exceeds corners len {}",
        point_range.end,
        corners.len()
    );
    let len = point_range.len();
    assert!(
        out_band.len() >= len,
        "out_band len {} smaller than point_range len {}",
        out_band.len(),
        len
    );
    let n_levels = prev_levels.len().min(curr_levels.len());
    if len == 0 || n_levels == 0 {
        return;
    }

    let r = search_radius.clamp(1, 8) as isize;
    let mut tpl = [0u8; 49];

    for (idx, corner) in corners[point_range].iter().enumerate() {
        let cx0 = corner.x as usize;
        let cy0 = corner.y as usize;
        let base_x_q4 = (cx0 as i32) * 16;
        let base_y_q4 = (cy0 as i32) * 16;

        let p0 = prev_levels[0];
        let c0 = curr_levels[0];
        if p0.width < 7
            || p0.height < 7
            || c0.width < 7
            || c0.height < 7
            || cx0 < 3
            || cx0 + 3 >= p0.width
            || cy0 < 3
            || cy0 + 3 >= p0.height
        {
            out_band[idx] = FlowTrack {
                x_q4: clamp_i16(base_x_q4),
                y_q4: clamp_i16(base_y_q4),
                dx_q4: 0,
                dy_q4: 0,
                sad: u16::MAX,
                ok: false,
            };
            continue;
        }

        let mut guess_dx = 0isize;
        let mut guess_dy = 0isize;
        let mut final_best_x = cx0;
        let mut final_best_y = cy0;
        let mut final_sad = u32::MAX;

        for lvl in (0..n_levels).rev() {
            let pl = prev_levels[lvl];
            let cl = curr_levels[lvl];
            let cx = cx0 >> lvl;
            let cy = cy0 >> lvl;
            if pl.width < 7
                || pl.height < 7
                || cl.width < 7
                || cl.height < 7
                || cx < 3
                || cx + 3 >= pl.width
                || cy < 3
                || cy + 3 >= pl.height
            {
                if lvl > 0 {
                    guess_dx *= 2;
                    guess_dy *= 2;
                }
                continue;
            }

            let max_cx = cl.width - 4;
            let max_cy = cl.height - 4;

            let x0 = cx - 3;
            let y0 = cy - 3;
            for row in 0..7 {
                let src_off = (y0 + row) * pl.stride + x0;
                tpl[row * 7..row * 7 + 7].copy_from_slice(&pl.data[src_off..src_off + 7]);
            }

            let seed_x = (cx as isize + guess_dx).clamp(3, max_cx as isize) as usize;
            let seed_y = (cy as isize + guess_dy).clamp(3, max_cy as isize) as usize;

            let mut best_x = seed_x;
            let mut best_y = seed_y;
            let mut best_sad = sad_7x7_pruned(&tpl, cl.data, cl.stride, seed_x, seed_y, u32::MAX);

            let min_sx = (seed_x as isize - r).max(3) as usize;
            let max_sx = (seed_x as isize + r).min(max_cx as isize) as usize;
            let min_sy = (seed_y as isize - r).max(3) as usize;
            let max_sy = (seed_y as isize + r).min(max_cy as isize) as usize;

            if best_sad > 0 {
                for sy in min_sy..=max_sy {
                    for sx in min_sx..=max_sx {
                        if sx == seed_x && sy == seed_y {
                            continue;
                        }
                        let s = sad_7x7_pruned(&tpl, cl.data, cl.stride, sx, sy, best_sad);
                        if s < best_sad {
                            best_sad = s;
                            best_x = sx;
                            best_y = sy;
                            if best_sad == 0 {
                                break;
                            }
                        }
                    }
                    if best_sad == 0 {
                        break;
                    }
                }
            }

            if lvl > 0 {
                guess_dx = (best_x as isize - cx as isize) * 2;
                guess_dy = (best_y as isize - cy as isize) * 2;
            } else {
                final_best_x = best_x;
                final_best_y = best_y;
                final_sad = best_sad;
            }
        }

        let max_cx0 = c0.width - 4;
        let max_cy0 = c0.height - 4;
        let ok = final_sad <= max_sad as u32;
        let (sub_x, sub_y) = if ok && final_sad > 0 {
            let sx = if final_best_x > 3 && final_best_x < max_cx0 {
                let sl = sad_7x7_pruned(
                    &tpl,
                    c0.data,
                    c0.stride,
                    final_best_x - 1,
                    final_best_y,
                    u32::MAX,
                );
                let sr = sad_7x7_pruned(
                    &tpl,
                    c0.data,
                    c0.stride,
                    final_best_x + 1,
                    final_best_y,
                    u32::MAX,
                );
                parabolic_sub_q4(sl, final_sad, sr)
            } else {
                0
            };
            let sy = if final_best_y > 3 && final_best_y < max_cy0 {
                let su = sad_7x7_pruned(
                    &tpl,
                    c0.data,
                    c0.stride,
                    final_best_x,
                    final_best_y - 1,
                    u32::MAX,
                );
                let sd = sad_7x7_pruned(
                    &tpl,
                    c0.data,
                    c0.stride,
                    final_best_x,
                    final_best_y + 1,
                    u32::MAX,
                );
                parabolic_sub_q4(su, final_sad, sd)
            } else {
                0
            };
            (sx, sy)
        } else {
            (0, 0)
        };

        let x_q4 = (final_best_x as i32) * 16 + sub_x;
        let y_q4 = (final_best_y as i32) * 16 + sub_y;
        out_band[idx] = FlowTrack {
            x_q4: clamp_i16(x_q4),
            y_q4: clamp_i16(y_q4),
            dx_q4: clamp_i16(x_q4 - base_x_q4),
            dy_q4: clamp_i16(y_q4 - base_y_q4),
            sad: final_sad.min(u16::MAX as u32) as u16,
            ok,
        };
    }
}

/// Robust pure-integer ego-motion & outlier-rejection summary estimated from a slice of
/// [`FlowTrack`] optical-flow tracks by [`flow_estimate_motion_q4`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowMotion {
    /// Robust median horizontal displacement in Q4 (`16 == 1.0` px).
    pub dx_q4: i16,
    /// Robust median vertical displacement in Q4 (`16 == 1.0` px).
    pub dy_q4: i16,
    /// Median Absolute Deviation (MAD) of `dx_q4` across valid tracks in Q4.
    pub mad_x_q4: u16,
    /// Median Absolute Deviation (MAD) of `dy_q4` across valid tracks in Q4.
    pub mad_y_q4: u16,
    /// Number of valid (`ok == true`) tracks within the inlier gate around `(dx_q4, dy_q4)`.
    pub inliers: u16,
    /// Total number of valid (`ok == true`) tracks considered.
    pub valid_tracks: u16,
}

fn shell_sort_i16(slice: &mut [i16]) {
    let n = slice.len();
    let mut gap = n >> 1;
    while gap > 0 {
        for i in gap..n {
            let v = slice[i];
            let mut j = i;
            while j >= gap && slice[j - gap] > v {
                slice[j] = slice[j - gap];
                j -= gap;
            }
            slice[j] = v;
        }
        gap >>= 1;
    }
}

fn shell_sort_u16(slice: &mut [u16]) {
    let n = slice.len();
    let mut gap = n >> 1;
    while gap > 0 {
        for i in gap..n {
            let v = slice[i];
            let mut j = i;
            while j >= gap && slice[j - gap] > v {
                slice[j] = slice[j - gap];
                j -= gap;
            }
            slice[j] = v;
        }
        gap >>= 1;
    }
}

/// Exact lower-median (order statistic `k = (n - 1) / 2`) over `i16` values via 16-step
/// value-domain binary search: zero heap allocation and O(1) stack for arbitrarily large slices.
fn exact_median_i16_tracks(tracks: &[FlowTrack], valid_n: usize, is_x: bool) -> i16 {
    let target = (valid_n - 1) / 2;
    let mut lo = i16::MIN as i32;
    let mut hi = i16::MAX as i32;
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let mut count_le = 0usize;
        for t in tracks {
            if t.ok {
                let v = if is_x { t.dx_q4 } else { t.dy_q4 } as i32;
                if v <= mid {
                    count_le += 1;
                }
            }
        }
        if count_le > target {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo as i16
}

/// Exact lower-median absolute deviation (`|v - med|`) over `u16` via 16-step value-domain binary
/// search (zero heap allocation, O(1) stack).
fn exact_mad_u16_tracks(tracks: &[FlowTrack], valid_n: usize, med: i16, is_x: bool) -> u16 {
    let target = (valid_n - 1) / 2;
    let mut lo = 0u32;
    let mut hi = u16::MAX as u32;
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let mut count_le = 0usize;
        for t in tracks {
            if t.ok {
                let v = if is_x { t.dx_q4 } else { t.dy_q4 };
                if (v.abs_diff(med) as u32) <= mid {
                    count_le += 1;
                }
            }
        }
        if count_le > target {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo as u16
}

/// Computes robust pure-integer ego-motion translation `(dx_q4, dy_q4)`, per-axis MAD spread
/// `(mad_x_q4, mad_y_q4)`, and outlier-rejected inlier count from a slice of [`FlowTrack`]s.
///
/// - Uses a fast L1-hot stack sort for `<= 256` valid tracks and falls back to exact 16-step
///   value-domain binary search for `> 256` tracks (zero heap allocation at any size).
/// - When `inlier_thresh_q4 > 0`, a valid track is counted as an inlier iff
///   `|dx_q4 - med_x| <= inlier_thresh_q4 && |dy_q4 - med_y| <= inlier_thresh_q4`.
/// - When `inlier_thresh_q4 == 0`, uses an automatic adaptive gate `max(8, 3 * mad)` per axis
///   (`8` Q4 = `0.5` px floor).
///
/// Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero `unsafe`.
pub fn flow_estimate_motion_q4(tracks: &[FlowTrack], inlier_thresh_q4: u16) -> FlowMotion {
    let mut valid_n = 0usize;
    for t in tracks {
        if t.ok {
            valid_n += 1;
        }
    }
    if valid_n == 0 {
        return FlowMotion::default();
    }

    const STACK_CAP: usize = 256;
    let (med_x, med_y, mad_x, mad_y) = if valid_n <= STACK_CAP {
        let mut xs = [0i16; STACK_CAP];
        let mut ys = [0i16; STACK_CAP];
        let mut k = 0usize;
        for t in tracks {
            if t.ok {
                xs[k] = t.dx_q4;
                ys[k] = t.dy_q4;
                k += 1;
            }
        }
        let xs = &mut xs[..valid_n];
        let ys = &mut ys[..valid_n];
        shell_sort_i16(xs);
        shell_sort_i16(ys);
        let mid = (valid_n - 1) / 2;
        let mx = if (valid_n & 1) == 1 {
            xs[mid]
        } else {
            ((xs[mid] as i32 + xs[mid + 1] as i32) >> 1) as i16
        };
        let my = if (valid_n & 1) == 1 {
            ys[mid]
        } else {
            ((ys[mid] as i32 + ys[mid + 1] as i32) >> 1) as i16
        };

        let mut dxs = [0u16; STACK_CAP];
        let mut dys = [0u16; STACK_CAP];
        for i in 0..valid_n {
            dxs[i] = xs[i].abs_diff(mx);
            dys[i] = ys[i].abs_diff(my);
        }
        let dxs = &mut dxs[..valid_n];
        let dys = &mut dys[..valid_n];
        shell_sort_u16(dxs);
        shell_sort_u16(dys);
        (mx, my, dxs[mid], dys[mid])
    } else {
        let mx = exact_median_i16_tracks(tracks, valid_n, true);
        let my = exact_median_i16_tracks(tracks, valid_n, false);
        let mdx = exact_mad_u16_tracks(tracks, valid_n, mx, true);
        let mdy = exact_mad_u16_tracks(tracks, valid_n, my, false);
        (mx, my, mdx, mdy)
    };

    let (gate_x, gate_y) = if inlier_thresh_q4 > 0 {
        (inlier_thresh_q4, inlier_thresh_q4)
    } else {
        (
            mad_x.saturating_mul(3).max(8),
            mad_y.saturating_mul(3).max(8),
        )
    };

    let mut inliers = 0usize;
    for t in tracks {
        if t.ok && t.dx_q4.abs_diff(med_x) <= gate_x && t.dy_q4.abs_diff(med_y) <= gate_y {
            inliers += 1;
        }
    }

    FlowMotion {
        dx_q4: med_x,
        dy_q4: med_y,
        mad_x_q4: mad_x,
        mad_y_q4: mad_y,
        inliers: inliers.min(u16::MAX as usize) as u16,
        valid_tracks: valid_n.min(u16::MAX as usize) as u16,
    }
}

/// Compact coarse control-point grid for pure-integer bilinear lens undistortion via
/// [`r8_undistort_grid_band`].
///
/// Stores `grid_w × grid_h` source sampling coordinates `(src_x_q4, src_y_q4)` in Q4 fixed point
/// (`16 == 1.0` source pixel) uniformly spanning `[0..=dst_width - 1] × [0..=dst_height - 1]`
/// (`grid_w >= 2`, `grid_h >= 2`; e.g. `17×13` = `221` points = `884` bytes instead of a `1.2 MB`
/// per-pixel remap table).
#[derive(Clone, Copy, Debug)]
pub struct UndistortGrid<'a> {
    /// Row-major `grid_w * grid_h` control points `(src_x_q4, src_y_q4)` in Q4 (`16 == 1.0` px).
    pub points: &'a [(i16, i16)],
    /// Number of grid columns (`>= 2`).
    pub grid_w: usize,
    /// Number of grid rows (`>= 2`).
    pub grid_h: usize,
}

impl<'a> UndistortGrid<'a> {
    #[inline(always)]
    pub const fn new(points: &'a [(i16, i16)], grid_w: usize, grid_h: usize) -> Self {
        Self {
            points,
            grid_w,
            grid_h,
        }
    }
}

/// Pure-integer helper: populates a `grid_w × grid_h` [`UndistortGrid`] control-point array using
/// a radial Brown-Conrady distortion model `scale = 1 + k1 * r² + k2 * r⁴` with `k1_q12` /
/// `k2_q12` in Q12 fixed point (`4096 == 1.0`, negative `k1` corrects barrel distortion, `0` / `0`
/// produces an exact identity remap).
///
/// Zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn fill_undistort_grid_radial_q12(
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
    grid_w: usize,
    grid_h: usize,
    k1_q12: i32,
    k2_q12: i32,
    out: &mut [(i16, i16)],
) {
    assert!(
        grid_w >= 2 && grid_h >= 2,
        "UndistortGrid requires grid_w >= 2 and grid_h >= 2"
    );
    assert!(
        out.len() >= grid_w * grid_h,
        "out len {} smaller than grid_w * grid_h {}",
        out.len(),
        grid_w * grid_h
    );
    if src_width == 0 || src_height == 0 || dst_width == 0 || dst_height == 0 {
        return;
    }
    let cells_x = (grid_w - 1) as i32;
    let cells_y = (grid_h - 1) as i32;
    let max_sx_q4 = ((src_width - 1) as i32) * 16;
    let max_sy_q4 = ((src_height - 1) as i32) * 16;
    let cx_q4 = max_sx_q4 / 2;
    let cy_q4 = max_sy_q4 / 2;
    let half_w_q4 = max_sx_q4 - cx_q4;
    let half_h_q4 = max_sy_q4 - cy_q4;
    let _ = (dst_width, dst_height);

    for gy in 0..grid_h {
        // Normalized coordinate yn in [-4096, +4096] (Q12).
        let yn = ((gy as i32) * 8192 - cells_y * 4096) / cells_y;
        let yn2 = (yn * yn + 2048) >> 12;
        for gx in 0..grid_w {
            let xn = ((gx as i32) * 8192 - cells_x * 4096) / cells_x;
            let r2 = ((xn * xn + 2048) >> 12) + yn2;
            let r4 = (r2 * r2 + 2048) >> 12;
            let scale_q12 = 4096 + ((k1_q12 * r2 + 2048) >> 12) + ((k2_q12 * r4 + 2048) >> 12);

            let scaled_x_q12 = (((xn as i64) * (scale_q12 as i64) + 2048) >> 12) as i32;
            let scaled_y_q12 = (((yn as i64) * (scale_q12 as i64) + 2048) >> 12) as i32;
            let dx_q4 = (((scaled_x_q12 as i64) * (half_w_q4 as i64) + 2048) >> 12) as i32;
            let dy_q4 = (((scaled_y_q12 as i64) * (half_h_q4 as i64) + 2048) >> 12) as i32;
            out[gy * grid_w + gx] = (clamp_i16(cx_q4 + dx_q4), clamp_i16(cy_q4 + dy_q4));
        }
    }
}

/// Pure-integer, zero-allocation coarse-grid Q4 bilinear lens undistortion remapper on `R8` luma
/// over destination rows `y_range` (`0..dst_height`), with **zero per-pixel division** and **exact
/// N-core band split parity**.
///
/// For each destination row, bilinearly interpolates `(src_x, src_y)` across each cell of `grid`
/// in Q12 fixed point via an incremental per-pixel DDA (`+step_x`, `+step_y`) and samples `src`
/// with exact Q4 (`16 × 16` → `>> 8`) bilinear interpolation. Out-of-bounds source samples fill
/// with `border_value`. Zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_undistort_grid_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    dst_height: usize,
    grid: &UndistortGrid<'_>,
    border_value: u8,
    y_range: Range<usize>,
) {
    assert!(
        grid.grid_w >= 2 && grid.grid_h >= 2,
        "UndistortGrid requires grid_w >= 2 and grid_h >= 2"
    );
    assert!(
        grid.points.len() >= grid.grid_w * grid.grid_h,
        "UndistortGrid points len {} smaller than grid_w * grid_h {}",
        grid.points.len(),
        grid.grid_w * grid.grid_h
    );
    assert!(
        y_range.end <= dst_height,
        "y_range end {} exceeds dst_height {}",
        y_range.end,
        dst_height
    );
    if dst_width == 0 || dst_height == 0 || y_range.is_empty() {
        return;
    }

    let cells_x = grid.grid_w - 1;
    let cells_y = grid.grid_h - 1;
    let max_dx = (dst_width - 1).max(1);
    let max_dy = (dst_height - 1).max(1);
    let max_dx_i = max_dx as i32;
    let cells_x_i = cells_x as i32;
    let start_y = y_range.start;

    for y in y_range {
        let pos_y_q12 = if dst_height == 1 {
            0usize
        } else {
            (y * cells_y * 4096 + (max_dy >> 1)) / max_dy
        };
        let gy = (pos_y_q12 >> 12).min(cells_y - 1);
        let wy = (pos_y_q12 - (gy << 12)) as i32; // 0..=4096
        let inv_wy = 4096 - wy;

        let row0_idx = gy * grid.grid_w;
        let row1_idx = (gy + 1) * grid.grid_w;
        let dst_row =
            &mut dst_band[(y - start_y) * dst_stride..(y - start_y) * dst_stride + dst_width];

        for gx in 0..cells_x {
            let x_start = if gx == 0 {
                0
            } else {
                (gx * max_dx).div_ceil(cells_x).min(dst_width)
            };
            let x_end = if gx + 1 == cells_x {
                dst_width
            } else {
                ((gx + 1) * max_dx).div_ceil(cells_x).min(dst_width)
            };
            if x_start >= x_end {
                continue;
            }

            let p00 = grid.points[row0_idx + gx];
            let p10 = grid.points[row0_idx + gx + 1];
            let p01 = grid.points[row1_idx + gx];
            let p11 = grid.points[row1_idx + gx + 1];

            // Vertical cell-edge interpolation from Q4 * Q12 -> Q12 (`>> 4`).
            let lx_q12 = (p00.0 as i32 * inv_wy + p01.0 as i32 * wy + 8) >> 4;
            let ly_q12 = (p00.1 as i32 * inv_wy + p01.1 as i32 * wy + 8) >> 4;
            let rx_q12 = (p10.0 as i32 * inv_wy + p11.0 as i32 * wy + 8) >> 4;
            let ry_q12 = (p10.1 as i32 * inv_wy + p11.1 as i32 * wy + 8) >> 4;

            let dx_cell = rx_q12 - lx_q12;
            let dy_cell = ry_q12 - ly_q12;

            let u0_q12 = if dst_width == 1 {
                0i32
            } else {
                ((x_start * cells_x * 4096 + (max_dx >> 1)) / max_dx) as i32 - (gx as i32) * 4096
            };
            let mut cur_x_q12 = lx_q12 + (((dx_cell as i64) * (u0_q12 as i64) + 2048) >> 12) as i32;
            let mut cur_y_q12 = ly_q12 + (((dy_cell as i64) * (u0_q12 as i64) + 2048) >> 12) as i32;

            // Exact cell derivative per destination pixel in Q12 (computed once per cell).
            let step_x_q12 = if dst_width == 1 {
                0
            } else {
                let num = dx_cell * cells_x_i;
                if num >= 0 {
                    (num + (max_dx_i >> 1)) / max_dx_i
                } else {
                    (num - (max_dx_i >> 1)) / max_dx_i
                }
            };
            let step_y_q12 = if dst_width == 1 {
                0
            } else {
                let num = dy_cell * cells_x_i;
                if num >= 0 {
                    (num + (max_dx_i >> 1)) / max_dx_i
                } else {
                    (num - (max_dx_i >> 1)) / max_dx_i
                }
            };

            for px in &mut dst_row[x_start..x_end] {
                let sx_q4 = (cur_x_q12 + 128) >> 8;
                let sy_q4 = (cur_y_q12 + 128) >> 8;
                cur_x_q12 += step_x_q12;
                cur_y_q12 += step_y_q12;

                if sx_q4 < 0 || sy_q4 < 0 {
                    *px = border_value;
                    continue;
                }
                let ix = (sx_q4 >> 4) as usize;
                let iy = (sy_q4 >> 4) as usize;
                let fx = sx_q4 & 15;
                let fy = sy_q4 & 15;

                if ix + 1 < src_width && iy + 1 < src_height {
                    let off0 = iy * src_stride + ix;
                    let off1 = off0 + src_stride;
                    let a = src[off0] as i32;
                    let b = src[off0 + 1] as i32;
                    let c = src[off1] as i32;
                    let d = src[off1 + 1] as i32;
                    let top = (a << 4) + (b - a) * fx;
                    let bot = (c << 4) + (d - c) * fx;
                    *px = (((top << 4) + (bot - top) * fy + 128) >> 8) as u8;
                } else if ix < src_width && iy < src_height {
                    let ix1 = (ix + 1).min(src_width - 1);
                    let iy1 = (iy + 1).min(src_height - 1);
                    if (ix + 1 >= src_width && fx > 0) || (iy + 1 >= src_height && fy > 0) {
                        *px = border_value;
                    } else {
                        let a = src[iy * src_stride + ix] as i32;
                        let b = src[iy * src_stride + ix1] as i32;
                        let c = src[iy1 * src_stride + ix] as i32;
                        let d = src[iy1 * src_stride + ix1] as i32;
                        let top = (a << 4) + (b - a) * fx;
                        let bot = (c << 4) + (d - c) * fx;
                        *px = (((top << 4) + (bot - top) * fy + 128) >> 8) as u8;
                    }
                } else {
                    *px = border_value;
                }
            }
        }
    }
}

/// Neighborhood connectivity mode for [`r8_find_blobs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobConnectivity {
    /// 4-connected (orthogonal neighbors only: up/down/left/right).
    Four,
    /// 8-connected (orthogonal and diagonal neighbors).
    Eight,
}

/// Connected-component blob summary emitted by [`r8_find_blobs`].
///
/// Bounding box `(x0, y0)..=(x1, y1)` is inclusive pixel coordinates; `(cx_q4, cy_q4)` is the
/// exact centroid in Q4 fixed point (`16 == 1.0` px, rounded to nearest `1/16` px).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blob {
    /// Leftmost pixel column (inclusive).
    pub x0: u16,
    /// Topmost pixel row (inclusive).
    pub y0: u16,
    /// Rightmost pixel column (inclusive).
    pub x1: u16,
    /// Bottommost pixel row (inclusive).
    pub y1: u16,
    /// Centroid X coordinate in Q4 fixed point (`pixel * 16`).
    pub cx_q4: u16,
    /// Centroid Y coordinate in Q4 fixed point (`pixel * 16`).
    pub cy_q4: u16,
    /// Total foreground pixel count in the connected component.
    pub area: u32,
}

#[derive(Clone, Copy)]
struct BlobRun {
    x0: u16,
    x1: u16,
    label: u8,
}

#[derive(Clone, Copy)]
struct BlobComp {
    x0: u16,
    y0: u16,
    x1: u16,
    y1: u16,
    area: u32,
    sum_x: u32,
    sum_y: u32,
}

const BLOB_MAX_ROW_RUNS: usize = 126;
const BLOB_MAX_ACTIVE: usize = 254;
const BLOB_LABEL_NONE: u8 = 0xFF;

#[inline(always)]
fn blob_find_root(parent: &mut [u8; BLOB_MAX_ACTIVE], mut x: u8) -> u8 {
    let mut r = x;
    while parent[r as usize] != r {
        r = parent[r as usize];
    }
    while parent[x as usize] != r {
        let next = parent[x as usize];
        parent[x as usize] = r;
        x = next;
    }
    r
}

/// Exact Q4 centroid `round(sum * 16 / area)` using pure 32-bit `u32` division (zero `__udivdi3`).
#[inline(always)]
fn blob_centroid_q4_u32(sum: u32, area: u32) -> u16 {
    let q = sum / area;
    let r = sum % area;
    let frac = (r * 16 + (area >> 1)) / area;
    (q * 16 + frac).min(u16::MAX as u32) as u16
}

#[inline(always)]
fn blob_ranks_before(a: &Blob, b: &Blob) -> bool {
    a.area > b.area || (a.area == b.area && (a.y0 < b.y0 || (a.y0 == b.y0 && a.x0 < b.x0)))
}

#[inline(never)]
fn retire_blob_comp(comp: &BlobComp, min_area: u32, out: &mut [Blob], out_count: &mut usize) {
    if comp.area < min_area || out.is_empty() {
        return;
    }
    let blob = Blob {
        x0: comp.x0,
        y0: comp.y0,
        x1: comp.x1,
        y1: comp.y1,
        cx_q4: blob_centroid_q4_u32(comp.sum_x, comp.area),
        cy_q4: blob_centroid_q4_u32(comp.sum_y, comp.area),
        area: comp.area,
    };

    let cap = out.len();
    let count = *out_count;
    if count == cap && !blob_ranks_before(&blob, &out[cap - 1]) {
        return;
    }
    let mut pos = count.min(cap - 1);
    if count < cap {
        *out_count = count + 1;
    }
    while pos > 0 && blob_ranks_before(&blob, &out[pos - 1]) {
        out[pos] = out[pos - 1];
        pos -= 1;
    }
    out[pos] = blob;
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn compact_blob_labels(
    parent: &mut [u8; BLOB_MAX_ACTIVE],
    comps: &mut [BlobComp; BLOB_MAX_ACTIVE],
    active_count: usize,
    prev_runs: &mut [BlobRun],
    curr_runs: &mut [BlobRun],
    min_area: u32,
    out: &mut [Blob],
    out_count: &mut usize,
) -> usize {
    let mut remap = [BLOB_LABEL_NONE; BLOB_MAX_ACTIVE];

    for r in prev_runs.iter_mut() {
        let root = blob_find_root(parent, r.label);
        r.label = root;
        remap[root as usize] = 1;
    }
    for r in curr_runs.iter_mut() {
        let root = blob_find_root(parent, r.label);
        r.label = root;
        remap[root as usize] = 1;
    }

    // Retire all closed roots (not touching prev_runs or curr_runs).
    for i in 0..active_count {
        if parent[i] as usize == i && remap[i] == BLOB_LABEL_NONE {
            retire_blob_comp(&comps[i], min_area, out, out_count);
        }
    }

    // Pack live roots densely into 0..new_active.
    let mut new_active = 0usize;
    for i in 0..active_count {
        if remap[i] == 1 {
            remap[i] = new_active as u8;
            if new_active != i {
                comps[new_active] = comps[i];
            }
            parent[new_active] = new_active as u8;
            new_active += 1;
        }
    }

    for r in prev_runs.iter_mut() {
        r.label = remap[r.label as usize];
    }
    for r in curr_runs.iter_mut() {
        r.label = remap[r.label as usize];
    }
    new_active
}

/// Zero-allocation, single-pass run-length connected-component blob finder on an `R8` image
/// thresholded at `pixel >= min_luma`.
///
/// Uses streaming row-by-row RLE union-find in fixed stack scratch (~6.8 KiB) with automatic
/// closed-component retirement so arbitrarily many blobs across a frame are handled without heap
/// allocation or label exhaustion (up to 126 disjoint runs per scanline).
///
/// Emits at most `out.len()` blobs with `area >= min_area`, sorted by `area` descending
/// (tie-broken by `y0` ascending, `x0` ascending), and returns the number of blobs written.
/// Exact `u32` moment sums hold for full-foreground frames up to `2048×2047`, and Q4 centroids
/// fit `u16` up to `4095` pixels.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_find_blobs(
    src: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    min_luma: u8,
    min_area: u32,
    connectivity: BlobConnectivity,
    out: &mut [Blob],
) -> usize {
    if width == 0 || height == 0 || out.is_empty() {
        return 0;
    }
    assert!(
        width <= u16::MAX as usize && height <= u16::MAX as usize,
        "image dimensions {width}x{height} exceed u16 bounds"
    );
    assert!(
        stride >= width,
        "stride {stride} smaller than width {width}"
    );
    assert!(
        src.len() >= (height - 1) * stride + width,
        "src len {} too small for {}x{} stride {}",
        src.len(),
        width,
        height,
        stride
    );

    let pad: u32 = match connectivity {
        BlobConnectivity::Four => 0,
        BlobConnectivity::Eight => 1,
    };

    let empty_run = BlobRun {
        x0: 0,
        x1: 0,
        label: BLOB_LABEL_NONE,
    };
    let empty_comp = BlobComp {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
        area: 0,
        sum_x: 0,
        sum_y: 0,
    };

    let mut prev_runs = [empty_run; BLOB_MAX_ROW_RUNS];
    let mut curr_runs = [empty_run; BLOB_MAX_ROW_RUNS];
    let mut prev_len = 0usize;

    let mut parent = [0u8; BLOB_MAX_ACTIVE];
    let mut comps = [empty_comp; BLOB_MAX_ACTIVE];
    let mut active_count = 0usize;
    let mut out_count = 0usize;

    for y in 0..height {
        let row = &src[y * stride..y * stride + width];
        let mut curr_len = 0usize;

        if min_luma == 0 {
            curr_runs[0] = BlobRun {
                x0: 0,
                x1: (width - 1) as u16,
                label: BLOB_LABEL_NONE,
            };
            curr_len = 1;
        } else {
            let mut x = 0usize;
            while x < width && curr_len < BLOB_MAX_ROW_RUNS {
                // Fast 4-byte zero-word skip for sparse binary/IR masks.
                while x + 4 <= width
                    && u32::from_ne_bytes([row[x], row[x + 1], row[x + 2], row[x + 3]]) == 0
                {
                    x += 4;
                }
                while x < width && row[x] < min_luma {
                    x += 1;
                }
                if x >= width {
                    break;
                }
                let x0 = x;
                x += 1;
                while x < width && row[x] >= min_luma {
                    x += 1;
                }
                curr_runs[curr_len] = BlobRun {
                    x0: x0 as u16,
                    x1: (x - 1) as u16,
                    label: BLOB_LABEL_NONE,
                };
                curr_len += 1;
            }
        }

        // Two-pointer union-find overlap against previous scanline's runs.
        let mut p_idx = 0usize;
        let y_u16 = y as u16;
        let y_u32 = y as u32;

        for c_idx in 0..curr_len {
            let cx0 = curr_runs[c_idx].x0;
            let cx1 = curr_runs[c_idx].x1;
            let cx0_u32 = cx0 as u32;
            let cx1_pad = (cx1 as u32) + pad;

            while p_idx < prev_len && (prev_runs[p_idx].x1 as u32) + pad < cx0_u32 {
                p_idx += 1;
            }

            let run_len = (cx1 - cx0) as u32 + 1;
            let run_sum_x = (run_len * (cx0_u32 + cx1 as u32)) >> 1;
            let run_sum_y = run_len * y_u32;

            let mut assigned = BLOB_LABEL_NONE;
            let mut j = p_idx;
            while j < prev_len && (prev_runs[j].x0 as u32) <= cx1_pad {
                let root_j = blob_find_root(&mut parent, prev_runs[j].label) as usize;
                if assigned == BLOB_LABEL_NONE {
                    assigned = root_j as u8;
                    let c = &mut comps[root_j];
                    if cx0 < c.x0 {
                        c.x0 = cx0;
                    }
                    if cx1 > c.x1 {
                        c.x1 = cx1;
                    }
                    if y_u16 > c.y1 {
                        c.y1 = y_u16;
                    }
                    c.area = c.area.saturating_add(run_len);
                    c.sum_x = c.sum_x.saturating_add(run_sum_x);
                    c.sum_y = c.sum_y.saturating_add(run_sum_y);
                } else {
                    let root_a = blob_find_root(&mut parent, assigned) as usize;
                    if root_j != root_a {
                        let (keep, drop_idx) = if root_a < root_j {
                            (root_a, root_j)
                        } else {
                            (root_j, root_a)
                        };
                        let d = comps[drop_idx];
                        let k = &mut comps[keep];
                        if d.x0 < k.x0 {
                            k.x0 = d.x0;
                        }
                        if d.y0 < k.y0 {
                            k.y0 = d.y0;
                        }
                        if d.x1 > k.x1 {
                            k.x1 = d.x1;
                        }
                        if d.y1 > k.y1 {
                            k.y1 = d.y1;
                        }
                        k.area = k.area.saturating_add(d.area);
                        k.sum_x = k.sum_x.saturating_add(d.sum_x);
                        k.sum_y = k.sum_y.saturating_add(d.sum_y);
                        parent[drop_idx] = keep as u8;
                        assigned = keep as u8;
                    }
                }
                j += 1;
            }
            if j > p_idx {
                p_idx = j - 1;
            }

            if assigned == BLOB_LABEL_NONE {
                if active_count == BLOB_MAX_ACTIVE {
                    active_count = compact_blob_labels(
                        &mut parent,
                        &mut comps,
                        active_count,
                        &mut prev_runs[..prev_len],
                        &mut curr_runs[..c_idx],
                        min_area,
                        out,
                        &mut out_count,
                    );
                }
                let lbl = active_count;
                active_count += 1;
                parent[lbl] = lbl as u8;
                comps[lbl] = BlobComp {
                    x0: cx0,
                    y0: y_u16,
                    x1: cx1,
                    y1: y_u16,
                    area: run_len,
                    sum_x: run_sum_x,
                    sum_y: run_sum_y,
                };
                assigned = lbl as u8;
            }

            curr_runs[c_idx].label = assigned;
        }

        prev_runs[..curr_len].copy_from_slice(&curr_runs[..curr_len]);
        prev_len = curr_len;
    }

    // Retire all remaining root components.
    for i in 0..active_count {
        if parent[i] as usize == i {
            retire_blob_comp(&comps[i], min_area, out, &mut out_count);
        }
    }

    out_count
}

/// Target dominant color channel for [`rgb565_chroma_mask_le_band`] and
/// [`rgb565_chroma_mask_be_band`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromaChannel {
    /// Red dominance: `R8 - max(G8, B8) >= thresh`.
    Red,
    /// Green dominance: `G8 - max(R8, B8) >= thresh`.
    Green,
    /// Blue dominance: `B8 - max(R8, G8) >= thresh`.
    Blue,
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn rgb565_chroma_mask_band_impl<const BE: bool>(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    channel: ChromaChannel,
    thresh: u8,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    assert!(
        src_stride >= width * 2,
        "src_stride {src_stride} smaller than width * 2 ({})",
        width * 2
    );
    assert!(
        dst_stride >= width,
        "dst_stride {dst_stride} smaller than width {width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (y_range.end - 1) * src_stride + width * 2,
        "src len {} too small for y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride + width,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    let thresh_pair = (thresh as u32) * 0x0001_0001;
    let thresh_i = thresh as i32;
    let pairs = width / 2;
    let has_tail = (width & 1) != 0;
    let start_y = y_range.start;

    for y in y_range {
        let srow = &src[y * src_stride..y * src_stride + width * 2];
        let drow = &mut dst_band[(y - start_y) * dst_stride..(y - start_y) * dst_stride + width];

        // 2-pixel 32-bit SWAR pipeline: exact 8-bit expanded channels in 16-bit lanes,
        // borrow-guarded `(primary | 0x0200_0200) - thresh - other` with zero branches/muls.
        for p in 0..pairs {
            let so = p * 4;
            let raw = u32::from_le_bytes([srow[so], srow[so + 1], srow[so + 2], srow[so + 3]]);
            let w = if BE {
                ((raw & 0x00FF_00FF) << 8) | ((raw >> 8) & 0x00FF_00FF)
            } else {
                raw
            };
            let r = ((w >> 8) & 0x00F8_00F8) | ((w >> 13) & 0x0007_0007);
            let g = ((w >> 3) & 0x00FC_00FC) | ((w >> 9) & 0x0003_0003);
            let b = ((w << 3) & 0x00F8_00F8) | ((w >> 2) & 0x0007_0007);
            let (pri, o1, o2) = match channel {
                ChromaChannel::Red => (r, g, b),
                ChromaChannel::Green => (g, r, b),
                ChromaChannel::Blue => (b, r, g),
            };
            let p_bias = (pri | 0x0200_0200) - thresh_pair;
            let pass = (p_bias - o1) & (p_bias - o2) & 0x0200_0200;
            let m = (pass >> 1) - (pass >> 9);
            let dx = p * 2;
            drow[dx] = m as u8;
            drow[dx + 1] = (m >> 16) as u8;
        }

        if has_tail {
            let x = pairs * 2;
            let so = x * 2;
            let px = if BE {
                u16::from_be_bytes([srow[so], srow[so + 1]])
            } else {
                u16::from_le_bytes([srow[so], srow[so + 1]])
            };
            let r5 = (px >> 11) & 0x1F;
            let g6 = (px >> 5) & 0x3F;
            let b5 = px & 0x1F;
            let r8 = ((r5 << 3) | (r5 >> 2)) as i32;
            let g8 = ((g6 << 2) | (g6 >> 4)) as i32;
            let b8 = ((b5 << 3) | (b5 >> 2)) as i32;
            let (pri, other) = match channel {
                ChromaChannel::Red => (r8, g8.max(b8)),
                ChromaChannel::Green => (g8, r8.max(b8)),
                ChromaChannel::Blue => (b8, r8.max(g8)),
            };
            drow[x] = if pri - other >= thresh_i { 0xFF } else { 0x00 };
        }
    }
}

/// Pure-integer 32-bit SWAR `RGB565`-LE chroma-dominance mask over rows `y_range`, writing
/// `0xFF` where `channel - max(others) >= thresh` (on 8-bit expanded `[0..=255]` channels) and
/// `0x00` otherwise. Feeds directly into [`r8_find_blobs`] with exact N-core band split parity.
#[allow(clippy::too_many_arguments)]
pub fn rgb565_chroma_mask_le_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    channel: ChromaChannel,
    thresh: u8,
    y_range: Range<usize>,
) {
    rgb565_chroma_mask_band_impl::<false>(
        src, src_stride, dst_band, dst_stride, width, channel, thresh, y_range,
    );
}

/// Pure-integer 32-bit SWAR `RGB565`-BE chroma-dominance mask over rows `y_range`, writing
/// `0xFF` where `channel - max(others) >= thresh` (on 8-bit expanded `[0..=255]` channels) and
/// `0x00` otherwise. Feeds directly into [`r8_find_blobs`] with exact N-core band split parity.
#[allow(clippy::too_many_arguments)]
pub fn rgb565_chroma_mask_be_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    channel: ChromaChannel,
    thresh: u8,
    y_range: Range<usize>,
) {
    rgb565_chroma_mask_band_impl::<true>(
        src, src_stride, dst_band, dst_stride, width, channel, thresh, y_range,
    );
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn rgb565_undistort_grid_band_impl(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    dst_height: usize,
    grid: &UndistortGrid<'_>,
    border: [u8; 2],
    y_range: Range<usize>,
) {
    assert!(
        grid.grid_w >= 2 && grid.grid_h >= 2,
        "UndistortGrid requires grid_w >= 2 and grid_h >= 2"
    );
    assert!(
        grid.points.len() >= grid.grid_w * grid.grid_h,
        "UndistortGrid points len {} smaller than grid_w * grid_h {}",
        grid.points.len(),
        grid.grid_w * grid.grid_h
    );
    assert!(
        y_range.end <= dst_height,
        "y_range end {} exceeds dst_height {}",
        y_range.end,
        dst_height
    );
    if dst_width == 0 || dst_height == 0 || y_range.is_empty() {
        return;
    }
    assert!(
        dst_stride >= dst_width * 2,
        "dst_stride {dst_stride} smaller than dst_width * 2 ({})",
        dst_width * 2
    );
    let rows = y_range.end - y_range.start;
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride + dst_width * 2,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );
    if src_width > 0 && src_height > 0 {
        assert!(
            src_stride >= src_width * 2,
            "src_stride {src_stride} smaller than src_width * 2 ({})",
            src_width * 2
        );
        assert!(
            src.len() >= (src_height - 1) * src_stride + src_width * 2,
            "src len {} too small for {}x{} RGB565",
            src.len(),
            src_width,
            src_height
        );
    }

    let cells_x = grid.grid_w - 1;
    let cells_y = grid.grid_h - 1;
    let max_dx = (dst_width - 1).max(1);
    let max_dy = (dst_height - 1).max(1);
    let max_dx_i = max_dx as i32;
    let cells_x_i = cells_x as i32;
    let start_y = y_range.start;
    let src_w_u32 = src_width as u32;
    let src_h_u32 = src_height as u32;

    for y in y_range {
        let pos_y_q12 = if dst_height == 1 {
            0usize
        } else {
            (y * cells_y * 4096 + (max_dy >> 1)) / max_dy
        };
        let gy = (pos_y_q12 >> 12).min(cells_y - 1);
        let wy = (pos_y_q12 - (gy << 12)) as i32;
        let inv_wy = 4096 - wy;

        let row0_idx = gy * grid.grid_w;
        let row1_idx = (gy + 1) * grid.grid_w;
        let dst_row =
            &mut dst_band[(y - start_y) * dst_stride..(y - start_y) * dst_stride + dst_width * 2];

        for gx in 0..cells_x {
            let x_start = if gx == 0 {
                0
            } else {
                (gx * max_dx).div_ceil(cells_x).min(dst_width)
            };
            let x_end = if gx + 1 == cells_x {
                dst_width
            } else {
                ((gx + 1) * max_dx).div_ceil(cells_x).min(dst_width)
            };
            if x_start >= x_end {
                continue;
            }

            let p00 = grid.points[row0_idx + gx];
            let p10 = grid.points[row0_idx + gx + 1];
            let p01 = grid.points[row1_idx + gx];
            let p11 = grid.points[row1_idx + gx + 1];

            let lx_q12 = (p00.0 as i32 * inv_wy + p01.0 as i32 * wy + 8) >> 4;
            let ly_q12 = (p00.1 as i32 * inv_wy + p01.1 as i32 * wy + 8) >> 4;
            let rx_q12 = (p10.0 as i32 * inv_wy + p11.0 as i32 * wy + 8) >> 4;
            let ry_q12 = (p10.1 as i32 * inv_wy + p11.1 as i32 * wy + 8) >> 4;

            let dx_cell = rx_q12 - lx_q12;
            let dy_cell = ry_q12 - ly_q12;

            let u0_q12 = if dst_width == 1 {
                0i32
            } else {
                ((x_start * cells_x * 4096 + (max_dx >> 1)) / max_dx) as i32 - (gx as i32) * 4096
            };
            let mut cur_x_q12 = lx_q12 + (((dx_cell as i64) * (u0_q12 as i64) + 2048) >> 12) as i32;
            let mut cur_y_q12 = ly_q12 + (((dy_cell as i64) * (u0_q12 as i64) + 2048) >> 12) as i32;

            let step_x_q12 = if dst_width == 1 {
                0
            } else {
                let num = dx_cell * cells_x_i;
                if num >= 0 {
                    (num + (max_dx_i >> 1)) / max_dx_i
                } else {
                    (num - (max_dx_i >> 1)) / max_dx_i
                }
            };
            let step_y_q12 = if dst_width == 1 {
                0
            } else {
                let num = dy_cell * cells_x_i;
                if num >= 0 {
                    (num + (max_dx_i >> 1)) / max_dx_i
                } else {
                    (num - (max_dx_i >> 1)) / max_dx_i
                }
            };

            for x in x_start..x_end {
                let sx = (cur_x_q12 + 2048) >> 12;
                let sy = (cur_y_q12 + 2048) >> 12;
                cur_x_q12 += step_x_q12;
                cur_y_q12 += step_y_q12;

                let doff = x * 2;
                if (sx as u32) < src_w_u32 && (sy as u32) < src_h_u32 {
                    let off = (sy as usize) * src_stride + (sx as usize) * 2;
                    dst_row[doff] = src[off];
                    dst_row[doff + 1] = src[off + 1];
                } else {
                    dst_row[doff] = border[0];
                    dst_row[doff + 1] = border[1];
                }
            }
        }
    }
}

/// Pure-integer, zero-allocation coarse-grid Q4 nearest-neighbor lens undistortion on `RGB565`-LE
/// over destination rows `y_range`, with **zero per-pixel division** and **exact N-core band split
/// parity**. Out-of-bounds source samples fill with `border_rgb565` (encoded little-endian).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_undistort_grid_le_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    dst_height: usize,
    grid: &UndistortGrid<'_>,
    border_rgb565: u16,
    y_range: Range<usize>,
) {
    rgb565_undistort_grid_band_impl(
        src,
        src_stride,
        src_width,
        src_height,
        dst_band,
        dst_stride,
        dst_width,
        dst_height,
        grid,
        border_rgb565.to_le_bytes(),
        y_range,
    );
}

/// Pure-integer, zero-allocation coarse-grid Q4 nearest-neighbor lens undistortion on `RGB565`-BE
/// over destination rows `y_range`, with **zero per-pixel division** and **exact N-core band split
/// parity**. Out-of-bounds source samples fill with `border_rgb565` (encoded big-endian).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_undistort_grid_be_band(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    dst_height: usize,
    grid: &UndistortGrid<'_>,
    border_rgb565: u16,
    y_range: Range<usize>,
) {
    rgb565_undistort_grid_band_impl(
        src,
        src_stride,
        src_width,
        src_height,
        dst_band,
        dst_stride,
        dst_width,
        dst_height,
        grid,
        border_rgb565.to_be_bytes(),
        y_range,
    );
}

/// Styling options for [`draw_blobs_rgb565`] and [`Rgb565Canvas::draw_blobs_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobOverlayStyle {
    /// Bounding-box outline color.
    pub box_fg: [u8; 2],
    /// Bounding-box border thickness in pixels (clamped to `>= 1`).
    pub box_thickness: usize,
    /// Q4 centroid crosshair color.
    pub centroid_fg: [u8; 2],
    /// Crosshair arm radius in pixels (`0` = 1×1 pixel, default `3`).
    pub centroid_radius: usize,
    /// Optional area readout foreground color (`None` disables area labels).
    pub label_fg: Option<[u8; 2]>,
    /// Optional solid background color behind each area label.
    pub label_bg: Option<[u8; 2]>,
}

impl BlobOverlayStyle {
    /// High-contrast telemetry default style for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            box_fg: order.rgb(56, 240, 128),
            box_thickness: 1,
            centroid_fg: order.rgb(255, 80, 64),
            centroid_radius: 3,
            label_fg: Some(order.rgb(255, 255, 255)),
            label_bg: Some(order.rgb(16, 24, 32)),
        }
    }
}

/// Renders [`Blob`] bounding boxes, Q4 centroid crosshairs, and optional decimal area labels onto
/// an `RGB565` framebuffer.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`,
/// endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
pub fn draw_blobs_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    blobs: &[Blob],
    style: BlobOverlayStyle,
) {
    if fb_width == 0 || fb_height == 0 || blobs.is_empty() {
        return;
    }

    let thickness = style.box_thickness.max(1);
    let cr = style.centroid_radius;
    let mut fmt_buf = [0u8; 16];

    for b in blobs {
        let bx0 = b.x0 as usize;
        let by0 = b.y0 as usize;
        if bx0 < fb_width && by0 < fb_height {
            let bx1 = (b.x1 as usize).min(fb_width - 1);
            let by1 = (b.y1 as usize).min(fb_height - 1);
            if bx1 >= bx0 && by1 >= by0 {
                let bw = bx1 - bx0 + 1;
                let bh = by1 - by0 + 1;
                draw_rect_outline_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    bx0,
                    by0,
                    bw,
                    bh,
                    thickness,
                    style.box_fg,
                );
            }
        }

        // Q4 centroid crosshair (rounded to nearest integer pixel).
        let cx = ((b.cx_q4 as usize) + 8) >> 4;
        let cy = ((b.cy_q4 as usize) + 8) >> 4;
        if cx < fb_width && cy < fb_height {
            if cr == 0 {
                let off = cy * stride + cx * 2;
                dst[off] = style.centroid_fg[0];
                dst[off + 1] = style.centroid_fg[1];
            } else {
                let hx0 = cx.saturating_sub(cr);
                let hx1 = (cx + cr).min(fb_width - 1);
                draw_hline_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    hx0,
                    cy,
                    hx1 - hx0 + 1,
                    style.centroid_fg,
                );
                let vy0 = cy.saturating_sub(cr);
                let vy1 = (cy + cr).min(fb_height - 1);
                draw_vline_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    cx,
                    vy0,
                    vy1 - vy0 + 1,
                    style.centroid_fg,
                );
            }
        }

        // Optional decimal area label above the bounding box (or tucked inside top edge).
        if let Some(lfg) = style.label_fg
            && fb_height >= 8
            && fb_width >= 8
        {
            let text = format_u32_suffix(b.area, "", &mut fmt_buf);
            let tw = text.len() * 8;
            let tx = bx0.min(fb_width.saturating_sub(tw));
            let ty = if by0 >= 9 {
                by0 - 9
            } else {
                (by0 + 1).min(fb_height - 8)
            };
            draw_text_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                tx,
                ty,
                text,
                1,
                lfg,
                style.label_bg,
            );
        }
    }
}

/// Compact coarse control-point grid for pure-integer bilinear flat-field / lens-vignette shading
/// correction via [`r8_flatfield_correct_band`].
///
/// Stores `grid_w × grid_h` multiplicative gains in Q8 fixed point (`256 == 1.0×`, `512 == 2.0×`)
/// uniformly spanning `[0..=width - 1] × [0..=height - 1]` (`grid_w >= 2`, `grid_h >= 2`; e.g.
/// `9×7` = `63` `u16` entries = `126` bytes).
#[derive(Clone, Copy, Debug)]
pub struct FlatFieldGrid<'a> {
    /// Row-major `grid_w * grid_h` Q8 multiplicative gains (`256 == 1.0×`).
    pub gains_q8: &'a [u16],
    /// Number of grid columns (`>= 2`).
    pub grid_w: usize,
    /// Number of grid rows (`>= 2`).
    pub grid_h: usize,
}

impl<'a> FlatFieldGrid<'a> {
    #[inline(always)]
    pub const fn new(gains_q8: &'a [u16], grid_w: usize, grid_h: usize) -> Self {
        Self {
            gains_q8,
            grid_w,
            grid_h,
        }
    }
}

/// Pure-integer helper: populates a `grid_w × grid_h` [`FlatFieldGrid`] gain table using a radial
/// shading compensation polynomial `gain_q8 = 256 + k1_q8 * r² + k2_q8 * r⁴` where normalized
/// coordinates span `[-1, +1]` (`r² = 0` at optical center, `r² = 1` at edge midpoints, `r² = 2`
/// at frame corners). `k1_q8 = 0, k2_q8 = 0` yields an exact unity `256` grid everywhere.
///
/// Zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
pub fn fill_flatfield_grid_radial_q8(
    grid_w: usize,
    grid_h: usize,
    k1_q8: i32,
    k2_q8: i32,
    out: &mut [u16],
) {
    assert!(
        grid_w >= 2 && grid_h >= 2,
        "FlatFieldGrid requires grid_w >= 2 and grid_h >= 2"
    );
    assert!(
        out.len() >= grid_w * grid_h,
        "out len {} smaller than grid_w * grid_h {}",
        out.len(),
        grid_w * grid_h
    );

    let cells_x = (grid_w - 1) as i32;
    let cells_y = (grid_h - 1) as i32;

    for gy in 0..grid_h {
        let yn = ((gy as i32) * 8192 - cells_y * 4096) / cells_y;
        let yn2 = (yn * yn + 2048) >> 12;
        for gx in 0..grid_w {
            let xn = ((gx as i32) * 8192 - cells_x * 4096) / cells_x;
            let r2 = ((xn * xn + 2048) >> 12) + yn2;
            let r4 = (r2 * r2 + 2048) >> 12;
            let t1 = (((k1_q8 as i64) * (r2 as i64) + 2048) >> 12) as i32;
            let t2 = (((k2_q8 as i64) * (r4 as i64) + 2048) >> 12) as i32;
            let g = (256 + t1 + t2).clamp(0, u16::MAX as i32) as u16;
            out[gy * grid_w + gx] = g;
        }
    }
}

/// Pure-integer, zero-allocation coarse-tile Q8 flat-field / lens-vignette shading corrector on
/// `R8` luma over rows `y_range` (`0..height`), with **zero per-pixel division** and **exact
/// N-core band split parity**.
///
/// Bilinearly interpolates the Q8 gain across each cell of `grid` in Q16 fixed point via an
/// incremental per-pixel DDA (`cur_g_q16 += step_g_q16`), multiplying each input pixel by
/// `(g_q8 / 256)` rounded to nearest and saturated to `255`.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_flatfield_correct_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    grid: &FlatFieldGrid<'_>,
    y_range: Range<usize>,
) {
    assert!(
        grid.grid_w >= 2 && grid.grid_h >= 2,
        "FlatFieldGrid requires grid_w >= 2 and grid_h >= 2"
    );
    assert!(
        grid.gains_q8.len() >= grid.grid_w * grid.grid_h,
        "FlatFieldGrid gains len {} smaller than grid_w * grid_h {}",
        grid.gains_q8.len(),
        grid.grid_w * grid.grid_h
    );
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    assert!(
        src_stride >= width && dst_stride >= width,
        "strides ({src_stride}, {dst_stride}) smaller than width {width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (y_range.end - 1) * src_stride + width,
        "src len {} too small for y_range {:?}",
        src.len(),
        y_range
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride + width,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    let cells_x = grid.grid_w - 1;
    let cells_y = grid.grid_h - 1;
    let max_dx = (width - 1).max(1);
    let max_dy = (height - 1).max(1);
    let max_dx_i = max_dx as i32;
    let cells_x_i = cells_x as i32;
    let start_y = y_range.start;

    for y in y_range {
        let pos_y_q12 = if height == 1 {
            0usize
        } else {
            (y * cells_y * 4096 + (max_dy >> 1)) / max_dy
        };
        let gy = (pos_y_q12 >> 12).min(cells_y - 1);
        let wy = (pos_y_q12 - (gy << 12)) as i32;
        let inv_wy = 4096 - wy;

        let row0_idx = gy * grid.grid_w;
        let row1_idx = (gy + 1) * grid.grid_w;
        let srow = &src[y * src_stride..y * src_stride + width];
        let drow = &mut dst_band[(y - start_y) * dst_stride..(y - start_y) * dst_stride + width];

        for gx in 0..cells_x {
            let x_start = if gx == 0 {
                0
            } else {
                (gx * max_dx).div_ceil(cells_x).min(width)
            };
            let x_end = if gx + 1 == cells_x {
                width
            } else {
                ((gx + 1) * max_dx).div_ceil(cells_x).min(width)
            };
            if x_start >= x_end {
                continue;
            }

            let g00 = grid.gains_q8[row0_idx + gx] as i32;
            let g10 = grid.gains_q8[row0_idx + gx + 1] as i32;
            let g01 = grid.gains_q8[row1_idx + gx] as i32;
            let g11 = grid.gains_q8[row1_idx + gx + 1] as i32;

            // Vertical cell-edge interpolation: Q8 * Q12 >> 4 -> Q16 (`65536 == 1.0×`).
            let lg_q16 = (g00 * inv_wy + g01 * wy + 8) >> 4;
            let rg_q16 = (g10 * inv_wy + g11 * wy + 8) >> 4;
            let dg_cell = rg_q16 - lg_q16;

            let u0_q12 = if width == 1 {
                0i32
            } else {
                ((x_start * cells_x * 4096 + (max_dx >> 1)) / max_dx) as i32 - (gx as i32) * 4096
            };
            let mut cur_g_q16 = lg_q16 + (((dg_cell as i64) * (u0_q12 as i64) + 2048) >> 12) as i32;

            let step_g_q16 = if width == 1 {
                0
            } else {
                let num = dg_cell * cells_x_i;
                if num >= 0 {
                    (num + (max_dx_i >> 1)) / max_dx_i
                } else {
                    (num - (max_dx_i >> 1)) / max_dx_i
                }
            };

            for (d, &s) in drow[x_start..x_end].iter_mut().zip(&srow[x_start..x_end]) {
                let g_q8 = ((cur_g_q16 + 128) >> 8).max(0) as u32;
                cur_g_q16 += step_g_q16;
                let v = ((s as u32) * g_q8 + 128) >> 8;
                *d = v.min(255) as u8;
            }
        }
    }
}

const CANNY_TILE_W: usize = 64;
const CANNY_SOBEL_W: usize = CANNY_TILE_W + 4;
const CANNY_NMS_W: usize = CANNY_TILE_W + 2;

#[allow(clippy::too_many_arguments)]
fn canny_sobel_strip_row(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    tx0: usize,
    strip_w: usize,
    iy: isize,
    dst: &mut [u16; CANNY_SOBEL_W],
) {
    let cols = strip_w + 4;
    if iy <= 0 || iy + 1 >= height as isize {
        dst[..cols].fill(0);
        return;
    }
    let y = iy as usize;
    let base_x = tx0 as isize - 2;
    let ix_start = base_x.max(1) as usize;
    let ix_end = (base_x + cols as isize).min(width as isize - 1).max(1) as usize;
    let k_start = (ix_start as isize - base_x) as usize;
    let k_end = (ix_end as isize - base_x) as usize;

    dst[..k_start].fill(0);
    dst[k_end..cols].fill(0);
    if ix_start >= ix_end {
        return;
    }

    let n = ix_end - ix_start;
    let x0 = ix_start - 1;
    let r0 = &src[(y - 1) * src_stride + x0..(y - 1) * src_stride + x0 + n + 2];
    let r1 = &src[y * src_stride + x0..y * src_stride + x0 + n + 2];
    let r2 = &src[(y + 1) * src_stride + x0..(y + 1) * src_stride + x0 + n + 2];
    let out = &mut dst[k_start..k_end];

    for i in 0..n {
        let t0 = r0[i] as i32;
        let t1 = r0[i + 1] as i32;
        let t2 = r0[i + 2] as i32;
        let m0 = r1[i] as i32;
        let m2 = r1[i + 2] as i32;
        let b0 = r2[i] as i32;
        let b1 = r2[i + 1] as i32;
        let b2 = r2[i + 2] as i32;

        let gx = (t2 + (m2 << 1) + b2) - (t0 + (m0 << 1) + b0);
        let gy = (b0 + (b1 << 1) + b2) - (t0 + (t1 << 1) + t2);
        if (gx | gy) == 0 {
            out[i] = 0;
            continue;
        }
        let ax = gx.abs();
        let ay = gy.abs();
        let mag = (ax + ay) as u16;
        // Exact integer octant quantization using tan(22.5°) ≈ 53/128 and tan(67.5°) ≈ 309/128.
        let ay128 = ay << 7;
        let dir: u16 = if ay128 < ax * 53 {
            0 // 0° horizontal gradient -> compare left/right
        } else if ay128 > ax * 309 {
            1 // 90° vertical gradient -> compare top/bottom
        } else if (gx ^ gy) >= 0 {
            2 // 45° diagonal gradient -> compare TL/BR
        } else {
            3 // 135° anti-diagonal gradient -> compare TR/BL
        };
        out[i] = (mag << 2) | dir;
    }
}

fn canny_nms_strip_row(
    s_top: &[u16; CANNY_SOBEL_W],
    s_mid: &[u16; CANNY_SOBEL_W],
    s_bot: &[u16; CANNY_SOBEL_W],
    strip_w: usize,
    low: u16,
    high: u16,
    dst_nms: &mut [u8; CANNY_NMS_W],
) {
    let nms_cols = strip_w + 2;
    for (m, out_cell) in dst_nms[..nms_cols].iter_mut().enumerate() {
        let k = m + 1;
        let packed = s_mid[k];
        let mag = packed >> 2;
        if mag == 0 || mag < low {
            *out_cell = 0;
            continue;
        }
        let (n1, n2) = match packed & 3 {
            0 => (s_mid[k - 1] >> 2, s_mid[k + 1] >> 2),
            1 => (s_top[k] >> 2, s_bot[k] >> 2),
            2 => (s_top[k - 1] >> 2, s_bot[k + 1] >> 2),
            _ => (s_top[k + 1] >> 2, s_bot[k - 1] >> 2),
        };
        if mag >= n1 && mag > n2 {
            *out_cell = if mag >= high { 2 } else { 1 };
        } else {
            *out_cell = 0;
        }
    }
}

/// Pure-integer, zero-allocation 3×3 Sobel non-maximum suppression (NMS) + dual-threshold Canny
/// edge detector over rows `y_range` (`0..height`), outputting `0` or `255` into `dst_band` with
/// **exact N-core band split parity**.
///
/// Uses L1 Sobel magnitude `|gx| + |gy|` (`0..=2040`), integer octant-quantized gradient direction
/// (`tan(22.5°) ≈ 53/128`, `tan(67.5°) ≈ 309/128` — zero `atan2`, zero float, zero division),
/// 3×3 ridge thinning, and 8-connected strong/weak hysteresis in a `< 1 KiB` tiled rolling ring
/// buffer for arbitrary frame widths. Image borders (`x == 0`, `x == width - 1`, `y == 0`,
/// `y == height - 1`) emit `0`.
///
/// Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_canny_edges_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    low_thresh: u16,
    high_thresh: u16,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    assert!(
        src_stride >= width && dst_stride >= width,
        "strides ({src_stride}, {dst_stride}) smaller than width {width}"
    );
    let rows = y_range.end - y_range.start;
    assert!(
        src.len() >= (height - 1) * src_stride + width,
        "src len {} too small for {}x{} stride {}",
        src.len(),
        width,
        height,
        src_stride
    );
    assert!(
        dst_band.len() >= (rows - 1) * dst_stride + width,
        "dst_band len {} too small for {} rows",
        dst_band.len(),
        rows
    );

    if width < 3 || height < 3 {
        for r in 0..rows {
            dst_band[r * dst_stride..r * dst_stride + width].fill(0);
        }
        return;
    }

    let low = low_thresh.min(high_thresh);
    let high = high_thresh;
    let y_start = y_range.start;
    let y_start_i = y_start as isize;

    let mut sobel_ring = [[0u16; CANNY_SOBEL_W]; 5];
    let mut nms_ring = [[0u8; CANNY_NMS_W]; 3];

    let mut tx0 = 0usize;
    while tx0 < width {
        let tx1 = (tx0 + CANNY_TILE_W).min(width);
        let strip_w = tx1 - tx0;

        // Prime 4 Sobel rows (y_start - 2 ..= y_start + 1) and 2 NMS rows (y_start - 1, y_start).
        for (slot, ring_row) in sobel_ring[..4].iter_mut().enumerate() {
            canny_sobel_strip_row(
                src,
                src_stride,
                width,
                height,
                tx0,
                strip_w,
                y_start_i - 2 + slot as isize,
                ring_row,
            );
        }

        canny_nms_strip_row(
            &sobel_ring[0],
            &sobel_ring[1],
            &sobel_ring[2],
            strip_w,
            low,
            high,
            &mut nms_ring[0],
        );
        canny_nms_strip_row(
            &sobel_ring[1],
            &sobel_ring[2],
            &sobel_ring[3],
            strip_w,
            low,
            high,
            &mut nms_ring[1],
        );

        for step in 0..rows {
            let s_new = (step + 4) % 5;
            let s_mid = (step + 3) % 5;
            let s_top = (step + 2) % 5;
            canny_sobel_strip_row(
                src,
                src_stride,
                width,
                height,
                tx0,
                strip_w,
                y_start_i + step as isize + 2,
                &mut sobel_ring[s_new],
            );

            let n_bot = (step + 2) % 3;
            let n_mid = (step + 1) % 3;
            let n_top = step % 3;
            canny_nms_strip_row(
                &sobel_ring[s_top],
                &sobel_ring[s_mid],
                &sobel_ring[s_new],
                strip_w,
                low,
                high,
                &mut nms_ring[n_bot],
            );

            let top = &nms_ring[n_top];
            let mid = &nms_ring[n_mid];
            let bot = &nms_ring[n_bot];
            let drow = &mut dst_band[step * dst_stride + tx0..step * dst_stride + tx1];

            for (c, out_px) in drow.iter_mut().enumerate() {
                let m = c + 1;
                let v = mid[m];
                *out_px = if v == 2 {
                    255
                } else if v == 1 {
                    let strong_nb = (top[m - 1]
                        | top[m]
                        | top[m + 1]
                        | mid[m - 1]
                        | mid[m + 1]
                        | bot[m - 1]
                        | bot[m]
                        | bot[m + 1])
                        & 2;
                    if strong_nb != 0 { 255 } else { 0 }
                } else {
                    0
                };
            }
        }

        tx0 = tx1;
    }
}

/// Template matching result returned by [`r8_template_match_sad`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TemplateMatch {
    /// Best matched top-left X coordinate in Q4 fixed point (`16 == 1.0` px).
    pub x_q4: i16,
    /// Best matched top-left Y coordinate in Q4 fixed point (`16 == 1.0` px).
    pub y_q4: i16,
    /// Minimum Sum of Absolute Differences (`0` = exact match; `u32::MAX` if no valid ROI).
    pub sad: u32,
    /// `true` iff a valid candidate existed in the ROI and `sad <= max_sad`.
    pub ok: bool,
}

#[inline(always)]
fn sad_block_8x8_pruned(
    img: &[u8],
    img_stride: usize,
    tpl: &[u8],
    tpl_stride: usize,
    x: usize,
    y: usize,
    limit: u32,
) -> u32 {
    let mut sad = 0u32;
    for r in 0..8 {
        let ir = &img[(y + r) * img_stride + x..(y + r) * img_stride + x + 8];
        let tr = &tpl[r * tpl_stride..r * tpl_stride + 8];
        sad += ir[0].abs_diff(tr[0]) as u32
            + ir[1].abs_diff(tr[1]) as u32
            + ir[2].abs_diff(tr[2]) as u32
            + ir[3].abs_diff(tr[3]) as u32
            + ir[4].abs_diff(tr[4]) as u32
            + ir[5].abs_diff(tr[5]) as u32
            + ir[6].abs_diff(tr[6]) as u32
            + ir[7].abs_diff(tr[7]) as u32;
        if sad >= limit {
            return sad;
        }
    }
    sad
}

#[inline(always)]
fn sad_block_16x16_pruned(
    img: &[u8],
    img_stride: usize,
    tpl: &[u8],
    tpl_stride: usize,
    x: usize,
    y: usize,
    limit: u32,
) -> u32 {
    let mut sad = 0u32;
    for r in 0..16 {
        let ir = &img[(y + r) * img_stride + x..(y + r) * img_stride + x + 16];
        let tr = &tpl[r * tpl_stride..r * tpl_stride + 16];
        sad += ir[0].abs_diff(tr[0]) as u32
            + ir[1].abs_diff(tr[1]) as u32
            + ir[2].abs_diff(tr[2]) as u32
            + ir[3].abs_diff(tr[3]) as u32
            + ir[4].abs_diff(tr[4]) as u32
            + ir[5].abs_diff(tr[5]) as u32
            + ir[6].abs_diff(tr[6]) as u32
            + ir[7].abs_diff(tr[7]) as u32
            + ir[8].abs_diff(tr[8]) as u32
            + ir[9].abs_diff(tr[9]) as u32
            + ir[10].abs_diff(tr[10]) as u32
            + ir[11].abs_diff(tr[11]) as u32
            + ir[12].abs_diff(tr[12]) as u32
            + ir[13].abs_diff(tr[13]) as u32
            + ir[14].abs_diff(tr[14]) as u32
            + ir[15].abs_diff(tr[15]) as u32;
        if sad >= limit {
            return sad;
        }
    }
    sad
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn sad_block_generic_pruned(
    img: &[u8],
    img_stride: usize,
    tpl: &[u8],
    tpl_stride: usize,
    tpl_size: usize,
    x: usize,
    y: usize,
    limit: u32,
) -> u32 {
    let mut sad = 0u32;
    for r in 0..tpl_size {
        let ir = &img[(y + r) * img_stride + x..(y + r) * img_stride + x + tpl_size];
        let tr = &tpl[r * tpl_stride..r * tpl_stride + tpl_size];
        for c in 0..tpl_size {
            sad += ir[c].abs_diff(tr[c]) as u32;
        }
        if sad >= limit {
            return sad;
        }
    }
    sad
}

/// Pure-integer, zero-allocation small-template SAD matcher over an `R8` ROI (`roi_x × roi_y`)
/// with fast unrolled `8×8` and `16×16` kernels (plus general `tpl_size >= 1` fallback),
/// row-level early-exit SAD pruning, and 1D parabolic Q4 subpixel refinement.
///
/// Valid top-left candidate positions satisfy `x ∈ roi_x`, `y ∈ roi_y`, `x + tpl_size <= img_width`,
/// and `y + tpl_size <= img_height`. Returns `ok = false` if no valid candidate fits or the best
/// SAD exceeds `max_sad`.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_template_match_sad(
    img: &[u8],
    img_stride: usize,
    img_width: usize,
    img_height: usize,
    template: &[u8],
    tpl_stride: usize,
    tpl_size: usize,
    roi_x: Range<usize>,
    roi_y: Range<usize>,
    max_sad: u32,
) -> TemplateMatch {
    let fail = TemplateMatch {
        x_q4: 0,
        y_q4: 0,
        sad: u32::MAX,
        ok: false,
    };
    if tpl_size == 0 || img_width < tpl_size || img_height < tpl_size {
        return fail;
    }
    assert!(
        img_stride >= img_width,
        "img_stride {img_stride} smaller than img_width {img_width}"
    );
    assert!(
        tpl_stride >= tpl_size,
        "tpl_stride {tpl_stride} smaller than tpl_size {tpl_size}"
    );
    assert!(
        img.len() >= (img_height - 1) * img_stride + img_width,
        "img len {} too small for {}x{} stride {}",
        img.len(),
        img_width,
        img_height,
        img_stride
    );
    assert!(
        template.len() >= (tpl_size - 1) * tpl_stride + tpl_size,
        "template len {} too small for {}x{} stride {}",
        template.len(),
        tpl_size,
        tpl_size,
        tpl_stride
    );

    let max_valid_x = img_width - tpl_size + 1;
    let max_valid_y = img_height - tpl_size + 1;
    let x_min = roi_x.start;
    let x_max = roi_x.end.min(max_valid_x);
    let y_min = roi_y.start;
    let y_max = roi_y.end.min(max_valid_y);
    if x_min >= x_max || y_min >= y_max {
        return fail;
    }

    let mut best_sad = u32::MAX;
    let mut best_x = x_min;
    let mut best_y = y_min;
    let mut found = false;
    let initial_limit = max_sad.saturating_add(1);

    match tpl_size {
        8 => {
            'outer8: for y in y_min..y_max {
                for x in x_min..x_max {
                    let limit = if found { best_sad } else { initial_limit };
                    let sad =
                        sad_block_8x8_pruned(img, img_stride, template, tpl_stride, x, y, limit);
                    if sad <= max_sad && (!found || sad < best_sad) {
                        best_sad = sad;
                        best_x = x;
                        best_y = y;
                        found = true;
                        if best_sad == 0 {
                            break 'outer8;
                        }
                    }
                }
            }
        }
        16 => {
            'outer16: for y in y_min..y_max {
                for x in x_min..x_max {
                    let limit = if found { best_sad } else { initial_limit };
                    let sad =
                        sad_block_16x16_pruned(img, img_stride, template, tpl_stride, x, y, limit);
                    if sad <= max_sad && (!found || sad < best_sad) {
                        best_sad = sad;
                        best_x = x;
                        best_y = y;
                        found = true;
                        if best_sad == 0 {
                            break 'outer16;
                        }
                    }
                }
            }
        }
        _ => {
            'outer_gen: for y in y_min..y_max {
                for x in x_min..x_max {
                    let limit = if found { best_sad } else { initial_limit };
                    let sad = sad_block_generic_pruned(
                        img, img_stride, template, tpl_stride, tpl_size, x, y, limit,
                    );
                    if sad <= max_sad && (!found || sad < best_sad) {
                        best_sad = sad;
                        best_x = x;
                        best_y = y;
                        found = true;
                        if best_sad == 0 {
                            break 'outer_gen;
                        }
                    }
                }
            }
        }
    }

    if !found {
        return fail;
    }

    let eval_sad = |cx: usize, cy: usize| -> u32 {
        match tpl_size {
            8 => sad_block_8x8_pruned(img, img_stride, template, tpl_stride, cx, cy, u32::MAX),
            16 => sad_block_16x16_pruned(img, img_stride, template, tpl_stride, cx, cy, u32::MAX),
            _ => sad_block_generic_pruned(
                img,
                img_stride,
                template,
                tpl_stride,
                tpl_size,
                cx,
                cy,
                u32::MAX,
            ),
        }
    };

    let mut sub_x = 0i32;
    let mut sub_y = 0i32;
    if best_sad > 0 {
        if best_x > x_min && best_x + 1 < x_max {
            let sm = eval_sad(best_x - 1, best_y) as i32;
            let sp = eval_sad(best_x + 1, best_y) as i32;
            let denom = sm + sp - 2 * (best_sad as i32);
            if denom > 0 {
                let num = (sm - sp) * 8;
                sub_x = if num >= 0 {
                    (num + (denom >> 1)) / denom
                } else {
                    (num - (denom >> 1)) / denom
                }
                .clamp(-8, 8);
            }
        }
        if best_y > y_min && best_y + 1 < y_max {
            let sm = eval_sad(best_x, best_y - 1) as i32;
            let sp = eval_sad(best_x, best_y + 1) as i32;
            let denom = sm + sp - 2 * (best_sad as i32);
            if denom > 0 {
                let num = (sm - sp) * 8;
                sub_y = if num >= 0 {
                    (num + (denom >> 1)) / denom
                } else {
                    (num - (denom >> 1)) / denom
                }
                .clamp(-8, 8);
            }
        }
    }

    TemplateMatch {
        x_q4: clamp_i16((best_x as i32) * 16 + sub_x),
        y_q4: clamp_i16((best_y as i32) * 16 + sub_y),
        sad: best_sad,
        ok: true,
    }
}

/// Interactive touch button descriptor for [`draw_touch_button_rgb565`] and
/// [`Rgb565Canvas::draw_touch_button_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchButton<'a> {
    /// Top-left X coordinate in framebuffer pixels.
    pub x: usize,
    /// Top-left Y coordinate in framebuffer pixels.
    pub y: usize,
    /// Button width in pixels.
    pub w: usize,
    /// Button height in pixels.
    pub h: usize,
    /// Centered ASCII label text.
    pub label: &'a str,
    /// Whether the button is currently active / toggled on.
    pub active: bool,
}

impl<'a> TouchButton<'a> {
    #[inline(always)]
    pub const fn new(x: usize, y: usize, w: usize, h: usize, label: &'a str, active: bool) -> Self {
        Self {
            x,
            y,
            w,
            h,
            label,
            active,
        }
    }

    /// Returns `true` iff touch point `(tx, ty)` falls inside `[x..x + w) × [y..y + h)`.
    #[inline(always)]
    pub const fn hit_test(&self, tx: i32, ty: i32) -> bool {
        if tx < 0 || ty < 0 || self.w == 0 || self.h == 0 {
            return false;
        }
        let ux = tx as usize;
        let uy = ty as usize;
        ux >= self.x
            && uy >= self.y
            && ux < self.x.saturating_add(self.w)
            && uy < self.y.saturating_add(self.h)
    }
}

/// Styling options for [`draw_touch_button_rgb565`] and [`Rgb565Canvas::draw_touch_button_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchButtonStyle {
    /// Fill color when `active == false`.
    pub bg: [u8; 2],
    /// Fill color when `active == true`.
    pub active_bg: [u8; 2],
    /// Optional 1px rounded outline when `active == false`.
    pub border: Option<[u8; 2]>,
    /// Optional 1px rounded outline when `active == true`.
    pub active_border: Option<[u8; 2]>,
    /// Label foreground color when `active == false`.
    pub fg: [u8; 2],
    /// Label foreground color when `active == true`.
    pub active_fg: [u8; 2],
    /// Corner radius in pixels (clamped to `min(w, h) / 2`).
    pub radius: usize,
    /// Integer bitmap font scale (`1` = 8×8, `2` = 16×16).
    pub text_scale: usize,
}

impl TouchButtonStyle {
    /// High-contrast dark-slate / cyan toggle-pill default style for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            bg: order.rgb(28, 36, 48),
            active_bg: order.rgb(24, 152, 212),
            border: Some(order.rgb(72, 92, 116)),
            active_border: Some(order.rgb(120, 232, 255)),
            fg: order.rgb(212, 224, 236),
            active_fg: order.rgb(255, 255, 255),
            radius: 10,
            text_scale: 1,
        }
    }

    /// Returns a copy with integer font scale `text_scale` (e.g. `2` for 16×16 large-display labels).
    #[inline(always)]
    pub const fn with_scale(mut self, text_scale: usize) -> Self {
        self.text_scale = text_scale;
        self
    }
}

/// Renders a rounded [`TouchButton`] toggle pill with centered text onto an `RGB565` framebuffer.
///
/// Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero `unsafe`,
/// endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
pub fn draw_touch_button_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    button: &TouchButton<'_>,
    style: TouchButtonStyle,
) {
    if button.w == 0 || button.h == 0 || button.x >= fb_width || button.y >= fb_height {
        return;
    }
    let radius = style.radius.min(button.w / 2).min(button.h / 2);
    let (bg, border, fg) = if button.active {
        (style.active_bg, style.active_border, style.active_fg)
    } else {
        (style.bg, style.border, style.fg)
    };
    fill_rounded_rect_rgb565(
        dst, stride, fb_width, fb_height, button.x, button.y, button.w, button.h, radius, bg,
    );
    if let Some(bcol) = border {
        draw_rounded_rect_rgb565(
            dst, stride, fb_width, fb_height, button.x, button.y, button.w, button.h, radius, bcol,
        );
    }
    if !button.label.is_empty() && style.text_scale > 0 {
        let (tw, th) = measure_text_px(button.label, style.text_scale);
        let tx = button.x.saturating_add(button.w.saturating_sub(tw) / 2);
        let ty = button.y.saturating_add(button.h.saturating_sub(th) / 2);
        draw_text_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            tx,
            ty,
            button.label,
            style.text_scale,
            fg,
            None,
        );
    }
}

/// Styling options for [`draw_tab_bar_rgb565`] and [`Rgb565Canvas::draw_tab_bar_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabBarStyle {
    /// Outer tab-bar container fill color.
    pub bar_bg: [u8; 2],
    /// Optional 1px rounded outer border on the tab-bar container.
    pub bar_border: Option<[u8; 2]>,
    /// Fill color for the active tab pill.
    pub active_bg: [u8; 2],
    /// Optional 1px rounded outline on the active tab pill.
    pub active_border: Option<[u8; 2]>,
    /// Optional fill color for inactive tab pills (`None` = blends into `bar_bg`).
    pub inactive_bg: Option<[u8; 2]>,
    /// Label foreground color for inactive tabs.
    pub fg: [u8; 2],
    /// Label foreground color for the active tab.
    pub active_fg: [u8; 2],
    /// Outer container corner radius in pixels (clamped to `min(w, h) / 2`).
    pub radius: usize,
    /// Inner margin between container edge and tab pills in pixels.
    pub pad: usize,
    /// Horizontal gap between adjacent tab pills in pixels.
    pub gap: usize,
    /// Integer bitmap font scale (`1` = 8×8, `2` = 16×16).
    pub text_scale: usize,
}

impl TabBarStyle {
    /// High-contrast dark-tray / emerald-cyan active pill default style for byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            bar_bg: order.rgb(18, 24, 34),
            bar_border: Some(order.rgb(60, 76, 98)),
            active_bg: order.rgb(32, 168, 128),
            active_border: Some(order.rgb(128, 248, 200)),
            inactive_bg: Some(order.rgb(28, 36, 48)),
            fg: order.rgb(196, 208, 224),
            active_fg: order.rgb(255, 255, 255),
            radius: 12,
            pad: 3,
            gap: 4,
            text_scale: 1,
        }
    }

    /// Returns a copy with integer font scale `text_scale`.
    #[inline(always)]
    pub const fn with_scale(mut self, text_scale: usize) -> Self {
        self.text_scale = text_scale;
        self
    }
}

/// Pure-integer O(1) touch hit test for a horizontal tab bar spanning `[x..x + w) × [y..y + h)`
/// with `tab_count` evenly spaced tabs.
///
/// Returns `Some(tab_idx)` (`0..tab_count`) when `(tx, ty)` lands inside the bar (including the
/// narrow inter-tab gap so taps never drop on dead zones), or `None` outside / when empty.
#[inline(always)]
pub const fn hit_test_tab_bar(
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    tab_count: usize,
    tx: i32,
    ty: i32,
) -> Option<usize> {
    if tx < 0 || ty < 0 || w == 0 || h == 0 || tab_count == 0 {
        return None;
    }
    let ux = tx as usize;
    let uy = ty as usize;
    if ux < x || uy < y || ux >= x.saturating_add(w) || uy >= y.saturating_add(h) {
        return None;
    }
    let idx = ((ux - x) * tab_count) / w;
    if idx < tab_count {
        Some(idx)
    } else {
        Some(tab_count - 1)
    }
}

/// Renders a zero-allocation horizontal rounded tab bar inside `(x, y, w, h)` with `labels.len()`
/// evenly spaced mode-switching pills and `active_idx` highlighted.
///
/// Pair directly with [`hit_test_tab_bar`] for responsive touchscreen mode switching.
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn draw_tab_bar_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    labels: &[&str],
    active_idx: usize,
    style: TabBarStyle,
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    let bar_r = style.radius.min(w / 2).min(h / 2);
    fill_rounded_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        bar_r,
        style.bar_bg,
    );
    if let Some(bcol) = style.bar_border {
        draw_rounded_rect_rgb565(dst, stride, fb_width, fb_height, x, y, w, h, bar_r, bcol);
    }

    let count = labels.len();
    if count == 0 {
        return;
    }
    let pad = style.pad;
    let pad2 = pad.saturating_mul(2);
    if w <= pad2 || h <= pad2 {
        return;
    }
    let ix = x + pad;
    let iy = y + pad;
    let iw = w - pad2;
    let ih = h - pad2;
    let total_gaps = style.gap.saturating_mul(count - 1);
    if iw <= total_gaps {
        return;
    }
    let avail = iw - total_gaps;
    let pill_r_max = bar_r.saturating_sub(pad);

    for (idx, &label) in labels.iter().enumerate() {
        let left = ix + (idx * avail) / count + idx * style.gap;
        let right = ix + ((idx + 1) * avail) / count + idx * style.gap;
        let tw = right.saturating_sub(left);
        if tw == 0 {
            continue;
        }
        let is_active = idx == active_idx;
        let pill_r = pill_r_max.min(tw / 2).min(ih / 2);
        if is_active {
            fill_rounded_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                left,
                iy,
                tw,
                ih,
                pill_r,
                style.active_bg,
            );
            if let Some(ab) = style.active_border {
                draw_rounded_rect_rgb565(
                    dst, stride, fb_width, fb_height, left, iy, tw, ih, pill_r, ab,
                );
            }
        } else if let Some(ibg) = style.inactive_bg {
            fill_rounded_rect_rgb565(
                dst, stride, fb_width, fb_height, left, iy, tw, ih, pill_r, ibg,
            );
        }

        if !label.is_empty() && style.text_scale > 0 {
            let (lw, lh) = measure_text_px(label, style.text_scale);
            let tx = left.saturating_add(tw.saturating_sub(lw) / 2);
            let ty = iy.saturating_add(ih.saturating_sub(lh) / 2);
            draw_text_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                tx,
                ty,
                label,
                style.text_scale,
                if is_active { style.active_fg } else { style.fg },
                None,
            );
        }
    }
}

/// Interactive horizontal touch slider descriptor for [`draw_touch_slider_rgb565`] and
/// [`Rgb565Canvas::draw_touch_slider_rgb565`] (e.g. live exposure, gain, or threshold controls).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchSlider<'a> {
    /// Top-left X coordinate of the slider widget bounding box in pixels.
    pub x: usize,
    /// Top-left Y coordinate of the slider widget bounding box in pixels.
    pub y: usize,
    /// Total widget width in pixels.
    pub w: usize,
    /// Total widget height in pixels.
    pub h: usize,
    /// Minimum value (inclusive).
    pub min_val: i32,
    /// Maximum value (inclusive; if `<= min_val`, value clamps to `min_val`).
    pub max_val: i32,
    /// Current slider value (clamped to `[min_val, max_val]`).
    pub value: i32,
    /// Optional short ASCII label rendered above/left of the track.
    pub label: &'a str,
}

impl<'a> TouchSlider<'a> {
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub const fn new(
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        min_val: i32,
        max_val: i32,
        value: i32,
        label: &'a str,
    ) -> Self {
        Self {
            x,
            y,
            w,
            h,
            min_val,
            max_val,
            value,
            label,
        }
    }

    #[inline(always)]
    const fn track_inset(&self) -> usize {
        let half_h = self.h / 2;
        let quarter_w = self.w / 4;
        if half_h < quarter_w {
            half_h
        } else {
            quarter_w
        }
    }

    /// Pure-integer touch hit test mapping `(tx, ty)` inside `[x..x + w) × [y..y + h)` to a
    /// slider value in `[min_val, max_val]` (returns `None` outside the slider box).
    ///
    /// Exact across the full `i32` range with zero floats and zero 64-bit division.
    #[inline(always)]
    pub const fn hit_test_value(&self, tx: i32, ty: i32) -> Option<i32> {
        if tx < 0 || ty < 0 || self.w == 0 || self.h == 0 {
            return None;
        }
        let ux = tx as usize;
        let uy = ty as usize;
        if ux < self.x
            || uy < self.y
            || ux >= self.x.saturating_add(self.w)
            || uy >= self.y.saturating_add(self.h)
        {
            return None;
        }
        if self.max_val <= self.min_val {
            return Some(self.min_val);
        }
        let inset = self.track_inset();
        let x0 = self.x + inset;
        let x1 = self.x + self.w - inset - 1;
        if ux <= x0 {
            return Some(self.min_val);
        }
        if ux >= x1 {
            return Some(self.max_val);
        }
        let pos = (ux - x0) as u32;
        let span = (x1 - x0) as u32;
        let range = self.max_val.abs_diff(self.min_val);
        // Exact overflow-free 32-bit scaled rounding: round(pos * range / span).
        let q = range / span;
        let r = range % span;
        let delta = pos * q + (pos * r + (span >> 1)) / span;
        let v = self.min_val.wrapping_add(delta as i32);
        if v > self.max_val {
            Some(self.max_val)
        } else {
            Some(v)
        }
    }
}

/// Styling options for [`draw_touch_slider_rgb565`] and [`Rgb565Canvas::draw_touch_slider_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchSliderStyle {
    /// Inactive track background color.
    pub track_bg: [u8; 2],
    /// Active filled track color from left edge to knob center.
    pub fill_fg: [u8; 2],
    /// Circular knob fill color.
    pub knob_fg: [u8; 2],
    /// Optional 1px rounded outline around the knob.
    pub knob_border: Option<[u8; 2]>,
    /// Optional label and numeric readout color (`None` hides both text strings).
    pub label_fg: Option<[u8; 2]>,
    /// Whether to draw the decimal `value` readout on the right (when `label_fg.is_some()`).
    pub show_value: bool,
    /// Integer bitmap font scale (`1` = 8×8, `2` = 16×16).
    pub text_scale: usize,
}

impl TouchSliderStyle {
    /// High-contrast dark-track / cyan-fill / bright-knob default style for byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            track_bg: order.rgb(36, 46, 60),
            fill_fg: order.rgb(32, 176, 232),
            knob_fg: order.rgb(248, 252, 255),
            knob_border: Some(order.rgb(20, 96, 136)),
            label_fg: Some(order.rgb(220, 232, 244)),
            show_value: true,
            text_scale: 1,
        }
    }

    /// Returns a copy with integer font scale `text_scale`.
    #[inline(always)]
    pub const fn with_scale(mut self, text_scale: usize) -> Self {
        self.text_scale = text_scale;
        self
    }
}

#[inline(always)]
fn format_i32_decimal(v: i32, buf: &mut [u8; 16]) -> &str {
    let neg = v < 0;
    let mut mag = v.unsigned_abs();
    let mut pos = buf.len();
    if mag == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while mag > 0 {
            pos -= 1;
            buf[pos] = b'0' + (mag % 10) as u8;
            mag /= 10;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    core::str::from_utf8(&buf[pos..]).unwrap_or("")
}

/// Renders a rounded [`TouchSlider`] with active fill, circular thumb knob, and optional header
/// label + numeric readout onto an `RGB565` framebuffer.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`.
pub fn draw_touch_slider_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    slider: &TouchSlider<'_>,
    style: TouchSliderStyle,
) {
    if slider.w == 0 || slider.h == 0 || slider.x >= fb_width || slider.y >= fb_height {
        return;
    }

    let text_h = if style.label_fg.is_some()
        && style.text_scale > 0
        && (!slider.label.is_empty() || style.show_value)
    {
        let th = 8 * style.text_scale;
        if slider.h >= th + 12 { th + 2 } else { 0 }
    } else {
        0
    };

    // Optional top header row (left-aligned label, right-aligned decimal value).
    if let Some(lfg) = style.label_fg
        && text_h > 0
    {
        if !slider.label.is_empty() {
            draw_text_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                slider.x,
                slider.y,
                slider.label,
                style.text_scale,
                lfg,
                None,
            );
        }
        if style.show_value {
            let mut fmt_buf = [0u8; 16];
            let clamped = if slider.max_val <= slider.min_val {
                slider.min_val
            } else {
                slider.value.clamp(slider.min_val, slider.max_val)
            };
            let s = format_i32_decimal(clamped, &mut fmt_buf);
            let (vw, _) = measure_text_px(s, style.text_scale);
            let vx = slider.x.saturating_add(slider.w.saturating_sub(vw));
            draw_text_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                vx,
                slider.y,
                s,
                style.text_scale,
                lfg,
                None,
            );
        }
    }

    let track_band_y = slider.y + text_h;
    let track_band_h = slider.h - text_h;
    if track_band_h < 2 {
        return;
    }

    let inset = slider.track_inset();
    let x0 = slider.x + inset;
    let x1 = slider.x + slider.w - inset - 1;
    let span = x1.saturating_sub(x0);

    let track_h = (track_band_h / 3).clamp(4, 16).min(track_band_h);
    let track_y = track_band_y + (track_band_h - track_h) / 2;
    let track_r = track_h / 2;
    let track_w = span + 1;

    fill_rounded_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x0,
        track_y,
        track_w,
        track_h,
        track_r,
        style.track_bg,
    );

    let knob_cx = if slider.max_val <= slider.min_val || span == 0 {
        x0
    } else {
        let clamped = slider.value.clamp(slider.min_val, slider.max_val);
        let mut off = clamped.abs_diff(slider.min_val);
        let mut range = slider.max_val.abs_diff(slider.min_val);
        while range > 0x000F_FFFF {
            off >>= 1;
            range >>= 1;
        }
        let px_off = (off * span as u32 + (range >> 1))
            .checked_div(range)
            .unwrap_or(0) as usize;
        x0 + px_off.min(span)
    };

    let fill_w = (knob_cx - x0 + 1).min(track_w);
    if fill_w > 0 {
        fill_rounded_rect_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x0,
            track_y,
            fill_w,
            track_h,
            track_r,
            style.fill_fg,
        );
    }

    // Circular knob drawn via filled rounded square (pure 32-bit math, zero 64-bit mul).
    let knob_d = (track_band_h.saturating_sub(2)).min(inset.saturating_mul(2).max(track_h + 2));
    let knob_d = knob_d.clamp(4, slider.w.min(track_band_h));
    let knob_r = knob_d / 2;
    let kx = knob_cx
        .saturating_sub(knob_r)
        .min(slider.x + slider.w - knob_d);
    let ky = track_band_y + (track_band_h - knob_d) / 2;
    fill_rounded_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        kx,
        ky,
        knob_d,
        knob_d,
        knob_r,
        style.knob_fg,
    );
    if let Some(kb) = style.knob_border {
        draw_rounded_rect_rgb565(
            dst, stride, fb_width, fb_height, kx, ky, knob_d, knob_d, knob_r, kb,
        );
    }
}

/// Interactive boolean touch toggle switch descriptor for [`draw_touch_toggle_rgb565`] and
/// [`Rgb565Canvas::draw_touch_toggle_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchToggle<'a> {
    /// Top-left X coordinate of the toggle hit/draw bounding box in pixels.
    pub x: usize,
    /// Top-left Y coordinate of the toggle hit/draw bounding box in pixels.
    pub y: usize,
    /// Total widget width in pixels.
    pub w: usize,
    /// Total widget height in pixels.
    pub h: usize,
    /// Current boolean toggle state (`true` = switch thumb on right, `false` = on left).
    pub on: bool,
    /// Optional left-aligned ASCII label (`""` renders a full-width switch pill).
    pub label: &'a str,
}

impl<'a> TouchToggle<'a> {
    #[inline(always)]
    pub const fn new(x: usize, y: usize, w: usize, h: usize, on: bool, label: &'a str) -> Self {
        Self {
            x,
            y,
            w,
            h,
            on,
            label,
        }
    }

    /// Returns `true` iff touch point `(tx, ty)` falls inside `[x..x + w) × [y..y + h)`.
    #[inline(always)]
    pub const fn hit_test(&self, tx: i32, ty: i32) -> bool {
        if tx < 0 || ty < 0 || self.w == 0 || self.h == 0 {
            return false;
        }
        let ux = tx as usize;
        let uy = ty as usize;
        ux >= self.x
            && uy >= self.y
            && ux < self.x.saturating_add(self.w)
            && uy < self.y.saturating_add(self.h)
    }
}

/// Styling options for [`draw_touch_toggle_rgb565`] and [`Rgb565Canvas::draw_touch_toggle_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TouchToggleStyle {
    /// Switch pill fill color when `on == false`.
    pub off_bg: [u8; 2],
    /// Switch pill fill color when `on == true`.
    pub on_bg: [u8; 2],
    /// Optional 1px rounded outline around the switch pill.
    pub border: Option<[u8; 2]>,
    /// Sliding thumb knob fill color.
    pub knob_fg: [u8; 2],
    /// Label foreground color.
    pub label_fg: [u8; 2],
    /// Integer bitmap font scale (`1` = 8×8, `2` = 16×16).
    pub text_scale: usize,
}

impl TouchToggleStyle {
    /// High-contrast slate-off / emerald-on toggle switch default style for byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            off_bg: order.rgb(48, 58, 72),
            on_bg: order.rgb(36, 196, 128),
            border: Some(order.rgb(92, 112, 136)),
            knob_fg: order.rgb(252, 252, 255),
            label_fg: order.rgb(228, 236, 244),
            text_scale: 1,
        }
    }

    /// Returns a copy with integer font scale `text_scale`.
    #[inline(always)]
    pub const fn with_scale(mut self, text_scale: usize) -> Self {
        self.text_scale = text_scale;
        self
    }
}

/// Renders a rounded sliding [`TouchToggle`] switch with optional left-aligned label onto an
/// `RGB565` framebuffer.
///
/// Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero `unsafe`.
pub fn draw_touch_toggle_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    toggle: &TouchToggle<'_>,
    style: TouchToggleStyle,
) {
    if toggle.w == 0 || toggle.h == 0 || toggle.x >= fb_width || toggle.y >= fb_height {
        return;
    }

    let (sx, sw) = if toggle.label.is_empty() {
        (toggle.x, toggle.w)
    } else {
        let pill_w = toggle.h.saturating_mul(2).min(toggle.w);
        (toggle.x + toggle.w - pill_w, pill_w)
    };
    let sh = toggle.h;
    let pill_r = (sh / 2).min(sw / 2);
    let bg = if toggle.on { style.on_bg } else { style.off_bg };

    fill_rounded_rect_rgb565(
        dst, stride, fb_width, fb_height, sx, toggle.y, sw, sh, pill_r, bg,
    );
    if let Some(bcol) = style.border {
        draw_rounded_rect_rgb565(
            dst, stride, fb_width, fb_height, sx, toggle.y, sw, sh, pill_r, bcol,
        );
    }

    // Sliding circular thumb knob inside the pill.
    let pad = if sh >= 12 { 3 } else { 1 };
    let knob_d = sh.saturating_sub(pad * 2).max(2).min(sw);
    let knob_r = knob_d / 2;
    let ky = toggle.y + (sh - knob_d) / 2;
    let kx = if toggle.on {
        sx + sw.saturating_sub(pad + knob_d)
    } else {
        sx + pad.min(sw.saturating_sub(knob_d))
    };
    fill_rounded_rect_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        kx,
        ky,
        knob_d,
        knob_d,
        knob_r,
        style.knob_fg,
    );

    if !toggle.label.is_empty() && style.text_scale > 0 {
        let (_, th) = measure_text_px(toggle.label, style.text_scale);
        let ty = toggle.y.saturating_add(toggle.h.saturating_sub(th) / 2);
        let label_limit = sx.saturating_sub(4);
        if toggle.x < label_limit {
            draw_text_rgb565(
                dst,
                stride,
                label_limit.min(fb_width),
                fb_height,
                toggle.x,
                ty,
                toggle.label,
                style.text_scale,
                style.label_fg,
                None,
            );
        }
    }
}

/// Pure-integer, zero-allocation bilinear quadrilateral rectifier warping an arbitrary skewed quad
/// from an `R8` luma frame into a flat `dst_width × dst_height` `R8` patch (e.g. zoomed fiducial
/// tag or 2D barcode inspection thumbnails on embedded HUDs).
///
/// - `corners_q4`: 4 source corner coordinates `(x_q4, y_q4)` in Q4 fixed point (`16 == 1.0` px)
///   in clockwise order `[top_left, top_right, bottom_right, bottom_left]`.
/// - Interpolates vertical quad edges in Q12 (`wy ∈ 0..=4096`), advances each scanline with a
///   zero-division Q16 incremental DDA (`cur_x_q16 += step_x_q16`), and samples `src` with exact
///   Q4 (`16 × 16 → >> 8`) bilinear filtering. Out-of-bounds samples fill with `border_value`.
/// - Pure `#![no_std]`, zero floats, zero per-pixel division, zero 64-bit math, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn r8_rectify_quad_q12(
    src: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    dst: &mut [u8],
    dst_stride: usize,
    dst_width: usize,
    dst_height: usize,
    corners_q4: [(i16, i16); 4],
    border_value: u8,
) {
    if dst_width == 0 || dst_height == 0 {
        return;
    }
    assert!(
        dst_stride >= dst_width,
        "dst_stride {dst_stride} smaller than dst_width {dst_width}"
    );
    assert!(
        dst.len() >= (dst_height - 1) * dst_stride + dst_width,
        "dst len {} too small for {}x{} stride {}",
        dst.len(),
        dst_width,
        dst_height,
        dst_stride
    );
    if src_width > 0 && src_height > 0 {
        assert!(
            src_stride >= src_width,
            "src_stride {src_stride} smaller than src_width {src_width}"
        );
        assert!(
            src.len() >= (src_height - 1) * src_stride + src_width,
            "src len {} too small for {}x{} stride {}",
            src.len(),
            src_width,
            src_height,
            src_stride
        );
    }

    let p00 = corners_q4[0]; // top-left
    let p10 = corners_q4[1]; // top-right
    let p11 = corners_q4[2]; // bottom-right
    let p01 = corners_q4[3]; // bottom-left

    let max_dx = (dst_width - 1).max(1) as i32;
    let max_dy = (dst_height - 1).max(1);

    for y in 0..dst_height {
        let wy = if dst_height == 1 {
            0i32
        } else {
            ((y * 4096 + (max_dy >> 1)) / max_dy) as i32
        };
        let inv_wy = 4096 - wy;

        // Exact Q16 edge endpoints (Q4 * Q12 = Q16, max magnitude <= 1.34e8 << i32::MAX).
        let lx_q16 = (p00.0 as i32) * inv_wy + (p01.0 as i32) * wy;
        let ly_q16 = (p00.1 as i32) * inv_wy + (p01.1 as i32) * wy;
        let rx_q16 = (p10.0 as i32) * inv_wy + (p11.0 as i32) * wy;
        let ry_q16 = (p10.1 as i32) * inv_wy + (p11.1 as i32) * wy;

        let step_x_q16 = if dst_width == 1 {
            0
        } else {
            let num = rx_q16 - lx_q16;
            if num >= 0 {
                (num + (max_dx >> 1)) / max_dx
            } else {
                (num - (max_dx >> 1)) / max_dx
            }
        };
        let step_y_q16 = if dst_width == 1 {
            0
        } else {
            let num = ry_q16 - ly_q16;
            if num >= 0 {
                (num + (max_dx >> 1)) / max_dx
            } else {
                (num - (max_dx >> 1)) / max_dx
            }
        };

        let mut cur_x_q16 = lx_q16;
        let mut cur_y_q16 = ly_q16;
        let drow = &mut dst[y * dst_stride..y * dst_stride + dst_width];

        for px in drow.iter_mut() {
            let sx_q4 = (cur_x_q16 + 2048) >> 12;
            let sy_q4 = (cur_y_q16 + 2048) >> 12;
            cur_x_q16 += step_x_q16;
            cur_y_q16 += step_y_q16;

            if sx_q4 < 0 || sy_q4 < 0 {
                *px = border_value;
                continue;
            }
            let ix = (sx_q4 >> 4) as usize;
            let iy = (sy_q4 >> 4) as usize;
            let fx = sx_q4 & 15;
            let fy = sy_q4 & 15;

            if ix + 1 < src_width && iy + 1 < src_height {
                let off0 = iy * src_stride + ix;
                let off1 = off0 + src_stride;
                let a = src[off0] as i32;
                let b = src[off0 + 1] as i32;
                let c = src[off1] as i32;
                let d = src[off1 + 1] as i32;
                let top = (a << 4) + (b - a) * fx;
                let bot = (c << 4) + (d - c) * fx;
                *px = (((top << 4) + (bot - top) * fy + 128) >> 8) as u8;
            } else if ix < src_width && iy < src_height {
                if (ix + 1 >= src_width && fx > 0) || (iy + 1 >= src_height && fy > 0) {
                    *px = border_value;
                } else {
                    let ix1 = (ix + 1).min(src_width - 1);
                    let iy1 = (iy + 1).min(src_height - 1);
                    let a = src[iy * src_stride + ix] as i32;
                    let b = src[iy * src_stride + ix1] as i32;
                    let c = src[iy1 * src_stride + ix] as i32;
                    let d = src[iy1 * src_stride + ix1] as i32;
                    let top = (a << 4) + (b - a) * fx;
                    let bot = (c << 4) + (d - c) * fx;
                    *px = (((top << 4) + (bot - top) * fy + 128) >> 8) as u8;
                }
            } else {
                *px = border_value;
            }
        }
    }
}

/// Renders a 12-edge projected 3D AR wireframe cube onto an `RGB565` framebuffer from 8 screen-space
/// vertices `verts` (e.g. projected from a 6-DOF fiducial marker pose).
///
/// Vertex layout:
/// - `verts[0..4]`: base face quad in cyclic order (`0→1→2→3→0`), drawn first in `base_color`.
/// - `verts[4..8]`: raised top face quad in matching cyclic order (`4→5→6→7→4`), drawn last in
///   `top_color` so it cleanly overlays the base and pillars.
/// - Vertical pillars `(0→4, 1→5, 2→6, 3→7)` drawn in `pillar_color`.
///
/// Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero `unsafe`,
/// endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_3d_wireframe_cube_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    verts: &[(i32, i32); 8],
    base_color: [u8; 2],
    top_color: [u8; 2],
    pillar_color: [u8; 2],
    thickness: usize,
) {
    if thickness == 0 || fb_width == 0 || fb_height == 0 {
        return;
    }
    const BASE_EDGES: [(usize, usize); 4] = [(0, 1), (1, 2), (2, 3), (3, 0)];
    const PILLAR_EDGES: [(usize, usize); 4] = [(0, 4), (1, 5), (2, 6), (3, 7)];
    const TOP_EDGES: [(usize, usize); 4] = [(4, 5), (5, 6), (6, 7), (7, 4)];

    for &(a, b) in &BASE_EDGES {
        draw_thick_line_rgb565(
            dst, stride, fb_width, fb_height, verts[a].0, verts[a].1, verts[b].0, verts[b].1,
            thickness, base_color,
        );
    }
    for &(a, b) in &PILLAR_EDGES {
        draw_thick_line_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            verts[a].0,
            verts[a].1,
            verts[b].0,
            verts[b].1,
            thickness,
            pillar_color,
        );
    }
    for &(a, b) in &TOP_EDGES {
        draw_thick_line_rgb565(
            dst, stride, fb_width, fb_height, verts[a].0, verts[a].1, verts[b].0, verts[b].1,
            thickness, top_color,
        );
    }
}

/// Aligned-`u32` 2× integer pixel-doubling `RGB565` blitter over source rows `src_y_range` (e.g.
/// `320×240 → 640×480` or `480×270 → 960×540`).
///
/// Endianness-agnostic (works identically on both LE and BE `RGB565` framebuffers): reads 2 source
/// pixels per aligned `u32` load and writes 2 replicated packed `u32` words to BOTH even and odd
/// destination rows with **100% aligned 32-bit loads and stores** (`sb = 0`, zero framebuffer
/// readback, zero `unsafe`, exact N-core `src_y_range` band split parity).
///
/// - `src_width`: source pixel width (must be even; `src_stride_u32 >= src_width / 2`).
/// - `dst_band`: destination slice covering `2 * src_y_range.len()` output rows with
///   `dst_stride_u32 >= src_width` (`2 * src_width` pixels = `src_width` `u32` words per row).
pub fn rgb565_scale2x_aligned_band(
    src: &[u32],
    src_stride_u32: usize,
    dst_band: &mut [u32],
    dst_stride_u32: usize,
    src_width: usize,
    src_y_range: Range<usize>,
) {
    assert!(
        (src_width & 1) == 0,
        "src_width {src_width} must be even for aligned u32 2x RGB565 blitter"
    );
    if src_width == 0 || src_y_range.is_empty() {
        return;
    }
    let src_words = src_width / 2;
    let dst_words = src_width;
    assert!(
        src_stride_u32 >= src_words && dst_stride_u32 >= dst_words,
        "u32 strides ({src_stride_u32}, {dst_stride_u32}) too small for src_width {src_width}"
    );
    let src_rows = src_y_range.end - src_y_range.start;
    assert!(
        src.len() >= (src_y_range.end - 1) * src_stride_u32 + src_words,
        "src len {} too small for src_y_range {:?}",
        src.len(),
        src_y_range
    );
    assert!(
        dst_band.len() >= (src_rows * 2 - 1) * dst_stride_u32 + dst_words,
        "dst_band len {} too small for {} output rows",
        dst_band.len(),
        src_rows * 2
    );

    let start = src_y_range.start;
    for sy in src_y_range {
        let srow = &src[sy * src_stride_u32..sy * src_stride_u32 + src_words];
        let out_off = (sy - start) * 2 * dst_stride_u32;
        let pair_slice = &mut dst_band[out_off..out_off + dst_stride_u32 + dst_words];
        let (dst_even, dst_odd) = pair_slice.split_at_mut(dst_stride_u32);
        let dst_even = &mut dst_even[..dst_words];
        let dst_odd = &mut dst_odd[..dst_words];

        for (i, &w) in srow.iter().enumerate() {
            let lo = w & 0xFFFF;
            let hi = w >> 16;
            let w0 = lo | (lo << 16);
            let w1 = hi | (hi << 16);
            let d0 = i * 2;
            let d1 = d0 + 1;
            dst_even[d0] = w0;
            dst_even[d1] = w1;
            dst_odd[d0] = w0;
            dst_odd[d1] = w1;
        }
    }
}

/// Styling options for [`draw_tag_card_rgb565`] and [`Rgb565Canvas::draw_tag_card_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TagCardStyle {
    /// Pill card background fill color.
    pub bg: [u8; 2],
    /// Optional 1px rounded outline around the card.
    pub border: Option<[u8; 2]>,
    /// Tag ID header text color (line 1: `"ID <id>"`).
    pub id_fg: [u8; 2],
    /// Pose readout text color (line 2: distance + yaw).
    pub detail_fg: [u8; 2],
    /// Corner radius in pixels.
    pub radius: usize,
    /// Integer bitmap font scale (`1` = 8×8, `2` = 16×16).
    pub text_scale: usize,
}

impl TagCardStyle {
    /// High-contrast dark-slate / gold-ID / cyan-pose default card style for byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            bg: order.rgb(16, 24, 36),
            border: Some(order.rgb(64, 188, 244)),
            id_fg: order.rgb(252, 212, 48),
            detail_fg: order.rgb(220, 236, 248),
            radius: 6,
            text_scale: 1,
        }
    }

    /// Returns a copy with integer font scale `text_scale`.
    #[inline(always)]
    pub const fn with_scale(mut self, text_scale: usize) -> Self {
        self.text_scale = text_scale;
        self
    }
}

#[inline(always)]
fn push_u32_decimal(mut v: u32, buf: &mut [u8], pos: &mut usize) {
    let mut tmp = [0u8; 10];
    let mut n = 0usize;
    if v == 0 {
        tmp[0] = b'0';
        n = 1;
    } else {
        while v > 0 {
            tmp[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
    }
    while n > 0 && *pos < buf.len() {
        n -= 1;
        buf[*pos] = tmp[n];
        *pos += 1;
    }
}

#[inline(always)]
fn push_bytes(src: &[u8], buf: &mut [u8], pos: &mut usize) {
    for &b in src {
        if *pos < buf.len() {
            buf[*pos] = b;
            *pos += 1;
        }
    }
}

/// Renders a compact, zero-allocation 2-line fiducial-marker pose pill card (`ID <tag_id>` on line
/// 1, `<dist> <yaw>d` on line 2) onto an `RGB565` framebuffer near `(anchor_x, anchor_y)`,
/// auto-clamping inside `(fb_width, fb_height)` so edge markers stay fully legible.
///
/// Formats `distance_mm >= 1000` as rounded tenths of a meter (e.g. `1450 → "1.5m"`) and `< 1000`
/// in millimeters (e.g. `640 → "640mm"`), followed by signed yaw in degrees (e.g. `"+12d"`,
/// `"-8d"`, `"0d"`). Returns the rendered `(card_w, card_h)` in pixels.
///
/// Pure `#![no_std]`, zero floats, zero `core::fmt`, zero heap allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn draw_tag_card_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    anchor_x: usize,
    anchor_y: usize,
    tag_id: u16,
    distance_mm: u32,
    yaw_deg: i16,
    style: TagCardStyle,
) -> (usize, usize) {
    let scale = style.text_scale.max(1);
    let mut line1_buf = [0u8; 16];
    let mut n1 = 0usize;
    push_bytes(b"ID ", &mut line1_buf, &mut n1);
    push_u32_decimal(tag_id as u32, &mut line1_buf, &mut n1);
    let line1 = core::str::from_utf8(&line1_buf[..n1]).unwrap_or("");

    let mut line2_buf = [0u8; 24];
    let mut n2 = 0usize;
    if distance_mm >= 1000 {
        let dm = distance_mm.saturating_add(50) / 100;
        push_u32_decimal(dm / 10, &mut line2_buf, &mut n2);
        push_bytes(b".", &mut line2_buf, &mut n2);
        push_u32_decimal(dm % 10, &mut line2_buf, &mut n2);
        push_bytes(b"m ", &mut line2_buf, &mut n2);
    } else {
        push_u32_decimal(distance_mm, &mut line2_buf, &mut n2);
        push_bytes(b"mm ", &mut line2_buf, &mut n2);
    }
    if yaw_deg > 0 {
        push_bytes(b"+", &mut line2_buf, &mut n2);
        push_u32_decimal(yaw_deg as u32, &mut line2_buf, &mut n2);
    } else if yaw_deg < 0 {
        push_bytes(b"-", &mut line2_buf, &mut n2);
        push_u32_decimal(yaw_deg.unsigned_abs() as u32, &mut line2_buf, &mut n2);
    } else {
        push_bytes(b"0", &mut line2_buf, &mut n2);
    }
    push_bytes(b"d", &mut line2_buf, &mut n2);
    let line2 = core::str::from_utf8(&line2_buf[..n2]).unwrap_or("");

    let (w1, h1) = measure_text_px(line1, scale);
    let (w2, h2) = measure_text_px(line2, scale);
    let pad_x = 4 * scale;
    let pad_y = 3 * scale;
    let line_gap = 2 * scale;
    let card_w = w1.max(w2) + pad_x * 2;
    let card_h = h1 + line_gap + h2 + pad_y * 2;

    if fb_width == 0 || fb_height == 0 {
        return (card_w, card_h);
    }

    let x = anchor_x.min(fb_width.saturating_sub(card_w));
    let y = anchor_y.min(fb_height.saturating_sub(card_h));
    let radius = style.radius.min(card_w / 2).min(card_h / 2);

    fill_rounded_rect_rgb565(
        dst, stride, fb_width, fb_height, x, y, card_w, card_h, radius, style.bg,
    );
    if let Some(bcol) = style.border {
        draw_rounded_rect_rgb565(
            dst, stride, fb_width, fb_height, x, y, card_w, card_h, radius, bcol,
        );
    }

    draw_text_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x + pad_x,
        y + pad_y,
        line1,
        scale,
        style.id_fg,
        None,
    );
    draw_text_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x + pad_x,
        y + pad_y + h1 + line_gap,
        line2,
        scale,
        style.detail_fg,
        None,
    );

    (card_w, card_h)
}

/// Styling options for [`draw_corners_and_flow_rgb565`] and
/// [`Rgb565Canvas::draw_corners_and_flow_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CornerFlowStyle {
    /// Marker color for detected [`FastCorner`] keypoints.
    pub corner_fg: [u8; 2],
    /// Optional highlight color for strong keypoints (`score >= strong_score_threshold`).
    pub strong_corner_fg: Option<[u8; 2]>,
    /// Minimum FAST-9 score for [`Self::strong_corner_fg`] (default `80`).
    pub strong_score_threshold: u8,
    /// Motion vector line color for valid [`FlowTrack`] entries (`ok == true`).
    pub flow_fg: [u8; 2],
    /// Endpoint dot color at the tracked destination (`None` = reuse `flow_fg`).
    pub flow_tip_fg: Option<[u8; 2]>,
    /// Visual vector length scale in Q4 (`16 == 1.0×`, `32 == 2.0×`).
    pub vector_scale_q4: u16,
    /// Crosshair arm radius in pixels for each corner marker (`0` = 1×1, `1` = 3×3 `+` cross).
    pub marker_radius: usize,
}

impl CornerFlowStyle {
    /// High-contrast cyan/gold/emerald telemetry default style for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            corner_fg: order.rgb(56, 212, 248),
            strong_corner_fg: Some(order.rgb(252, 212, 32)),
            strong_score_threshold: 80,
            flow_fg: order.rgb(48, 232, 128),
            flow_tip_fg: Some(order.rgb(255, 96, 80)),
            vector_scale_q4: 16,
            marker_radius: 1,
        }
    }
}

#[inline(always)]
const fn round_div16(v: i32) -> i32 {
    if v >= 0 {
        (v + 8) >> 4
    } else {
        -((-v + 8) >> 4)
    }
}

#[inline(always)]
const fn round_div256(v: i32) -> i32 {
    if v >= 0 {
        (v + 128) >> 8
    } else {
        -((-v + 128) >> 8)
    }
}

/// Renders [`FastCorner`] keypoint markers and [`FlowTrack`] optical-flow motion vectors onto an
/// `RGB565` framebuffer (either slice may be empty).
///
/// Pure `#![no_std]`, zero floats, zero division, zero heap allocation, zero `unsafe`,
/// endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_corners_and_flow_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    corners: &[FastCorner],
    tracks: &[FlowTrack],
    style: CornerFlowStyle,
) {
    if fb_width == 0 || fb_height == 0 {
        return;
    }

    // 1. Keypoint markers (clamped crosshair arms).
    let mr = style.marker_radius;
    for c in corners {
        let cx = c.x as usize;
        let cy = c.y as usize;
        if cx >= fb_width || cy >= fb_height {
            continue;
        }
        let col = if let Some(scol) = style.strong_corner_fg
            && c.score >= style.strong_score_threshold
        {
            scol
        } else {
            style.corner_fg
        };
        if mr == 0 {
            let off = cy * stride + cx * 2;
            dst[off] = col[0];
            dst[off + 1] = col[1];
        } else {
            let hx0 = cx.saturating_sub(mr);
            let hx1 = (cx + mr).min(fb_width - 1);
            draw_hline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                hx0,
                cy,
                hx1 - hx0 + 1,
                col,
            );
            let vy0 = cy.saturating_sub(mr);
            let vy1 = (cy + mr).min(fb_height - 1);
            draw_vline_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                cx,
                vy0,
                vy1 - vy0 + 1,
                col,
            );
        }
    }

    // 2. Optical-flow motion vectors + tracked destination tip dots.
    let scale = style.vector_scale_q4 as i32;
    let tip_col = style.flow_tip_fg.unwrap_or(style.flow_fg);
    for t in tracks {
        if !t.ok {
            continue;
        }
        let x0_q4 = t.x_q4 as i32 - t.dx_q4 as i32;
        let y0_q4 = t.y_q4 as i32 - t.dy_q4 as i32;
        let x0 = round_div16(x0_q4);
        let y0 = round_div16(y0_q4);
        let dx_px = round_div256((t.dx_q4 as i32) * scale);
        let dy_px = round_div256((t.dy_q4 as i32) * scale);
        let x1 = x0 + dx_px;
        let y1 = y0 + dy_px;

        draw_line_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            x0,
            y0,
            x1,
            y1,
            style.flow_fg,
        );

        if x1 >= 0 && y1 >= 0 && (x1 as usize) < fb_width && (y1 as usize) < fb_height {
            let tx = x1 as usize;
            let ty = y1 as usize;
            let off = ty * stride + tx * 2;
            dst[off] = tip_col[0];
            dst[off + 1] = tip_col[1];
        }
    }
}

/// Compact latency distribution summary for [`draw_latency_bars_rgb565`] and
/// [`Rgb565Canvas::draw_latency_bars_rgb565`]: strictly `AVG / P50 / P90 / P99 / MAX` (omitting
/// `min`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LatencyStats {
    pub avg: u32,
    pub p50: u32,
    pub p90: u32,
    pub p99: u32,
    pub max: u32,
}

#[inline(always)]
const fn div_u64_u32_32bit(mut num: u64, mut den: u64) -> u32 {
    if den == 0 {
        return 0;
    }
    while num > u32::MAX as u64 || den > u32::MAX as u64 {
        num >>= 1;
        den >>= 1;
    }
    if den == 0 {
        return u32::MAX;
    }
    (num as u32) / (den as u32)
}

impl LatencyStats {
    #[inline(always)]
    pub const fn new(avg: u32, p50: u32, p90: u32, p99: u32, max: u32) -> Self {
        Self {
            avg,
            p50,
            p90,
            p99,
            max,
        }
    }

    /// Computes exact rounded `avg`, nearest-rank `p50`/`p90`/`p99`, and `max` from a slice of
    /// latency samples sorted in ascending order (strictly omitting `min`, zero heap allocation,
    /// zero floats, zero 64-bit division).
    pub fn from_sorted_samples(sorted: &[u32]) -> Self {
        let n = sorted.len();
        if n == 0 {
            return Self::new(0, 0, 0, 0, 0);
        }
        let mut sum = 0u64;
        for &v in sorted {
            sum += v as u64;
        }
        let n64 = n as u64;
        let avg = div_u64_u32_32bit(sum + (n64 >> 1), n64);
        let last = n - 1;
        let idx = |pct: usize| -> usize { ((last * pct + 50) / 100).min(last) };
        Self {
            avg,
            p50: sorted[idx(50)],
            p90: sorted[idx(90)],
            p99: sorted[idx(99)],
            max: sorted[last],
        }
    }
}

/// Styling options for [`draw_latency_bars_rgb565`] and
/// [`Rgb565Canvas::draw_latency_bars_rgb565`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LatencyBarsStyle {
    /// Widget background fill (`RGB565` in framebuffer byte order).
    pub bg: [u8; 2],
    /// Optional 1-pixel outer border (`None` = borderless).
    pub border: Option<[u8; 2]>,
    /// Unfilled horizontal bar track color.
    pub track_bg: [u8; 2],
    /// Text color for `AVG`/`P50`/`P90`/`P99`/`MAX` labels and numeric readouts.
    pub label_fg: [u8; 2],
    /// Bar fill color for `AVG`.
    pub avg_fg: [u8; 2],
    /// Bar fill color for `P50`.
    pub p50_fg: [u8; 2],
    /// Bar fill color for `P90`.
    pub p90_fg: [u8; 2],
    /// Bar fill color for `P99`.
    pub p99_fg: [u8; 2],
    /// Bar fill color for `MAX`.
    pub max_fg: [u8; 2],
    /// Optional vertical deadline / frame-budget reference line `(budget_value, color)`.
    pub budget_marker: Option<(u32, [u8; 2])>,
    /// Full-scale bar ceiling (`0` = auto-scale to `max(avg, p50, p90, p99, max, budget)`).
    pub scale_max: u32,
    /// When `true`, prints right-aligned integer values beside each bar when width permits.
    pub show_values: bool,
    /// Short unit suffix appended to numeric readouts (e.g. `"us"`, `"ms"`, or `""`).
    pub unit_suffix: &'static str,
}

impl LatencyBarsStyle {
    /// High-contrast dark telemetry default style for framebuffer byte `order`.
    #[inline(always)]
    pub const fn default_for_order(order: Rgb565Order) -> Self {
        Self {
            bg: order.rgb(12, 16, 24),
            border: Some(order.rgb(64, 78, 98)),
            track_bg: order.rgb(28, 36, 48),
            label_fg: order.rgb(220, 228, 240),
            avg_fg: order.rgb(72, 196, 248),
            p50_fg: order.rgb(56, 224, 144),
            p90_fg: order.rgb(252, 204, 48),
            p99_fg: order.rgb(252, 128, 40),
            max_fg: order.rgb(244, 68, 88),
            budget_marker: None,
            scale_max: 0,
            show_values: true,
            unit_suffix: "us",
        }
    }
}

fn format_u32_suffix<'a>(mut val: u32, suffix: &str, out: &'a mut [u8; 16]) -> &'a str {
    let mut digits = [0u8; 10];
    let mut dlen = 0usize;
    if val == 0 {
        digits[0] = b'0';
        dlen = 1;
    } else {
        while val > 0 {
            digits[dlen] = b'0' + (val % 10) as u8;
            val /= 10;
            dlen += 1;
        }
    }
    let mut len = 0usize;
    for i in (0..dlen).rev() {
        out[len] = digits[i];
        len += 1;
    }
    for &b in suffix.as_bytes() {
        if len >= out.len() {
            break;
        }
        out[len] = b;
        len += 1;
    }
    core::str::from_utf8(&out[..len]).unwrap_or("")
}

/// Renders compact horizontal `AVG / P50 / P90 / P99 / MAX` latency distribution bars (strictly
/// omitting `min`) into an `RGB565` framebuffer, with optional deadline budget marker and
/// right-aligned pure-integer readouts.
///
/// Pure `#![no_std]`, zero floats, zero 64-bit division, zero heap allocation, zero `unsafe`,
/// endianness-agnostic, clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_latency_bars_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    stats: LatencyStats,
    style: LatencyBarsStyle,
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }
    let ww = x_end - x;
    let wh = y_end - y;

    // 1. Background & optional outer border.
    fill_rect_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, style.bg);
    if let Some(bcol) = style.border {
        draw_rect_outline_rgb565(dst, stride, fb_width, fb_height, x, y, ww, wh, 1, bcol);
    }

    let pad = usize::from(style.border.is_some()) + 2;
    if ww <= pad * 2 || wh <= pad * 2 + 4 {
        return;
    }
    let sub_start = y * stride + x * 2;
    let sub_end = (y_end - 1) * stride + x_end * 2;
    let sub = &mut dst[sub_start..sub_end];

    let inner_x = pad;
    let inner_y = pad;
    let inner_w = ww - pad * 2;
    let inner_h = wh - pad * 2;

    let rows: [(&str, u32, [u8; 2]); 5] = [
        ("AVG", stats.avg, style.avg_fg),
        ("P50", stats.p50, style.p50_fg),
        ("P90", stats.p90, style.p90_fg),
        ("P99", stats.p99, style.p99_fg),
        ("MAX", stats.max, style.max_fg),
    ];

    let mut ceiling = if style.scale_max > 0 {
        style.scale_max
    } else {
        let mut m = stats
            .avg
            .max(stats.p50)
            .max(stats.p90)
            .max(stats.p99)
            .max(stats.max);
        if let Some((b, _)) = style.budget_marker {
            m = m.max(b);
        }
        m
    };
    if ceiling == 0 {
        ceiling = 1;
    }

    let row_h = inner_h / 5;
    if row_h == 0 {
        return;
    }
    let show_labels = row_h >= 8 && inner_w >= 48;
    let label_col_w = if show_labels { 28 } else { 0 }; // "P99" = 24 px + 4 px gap

    // Precompute widest formatted numeric readout so all 5 bars share identical alignment.
    let mut max_val_px = 0usize;
    if style.show_values && row_h >= 8 {
        let mut buf = [0u8; 16];
        for &(_, val, _) in &rows {
            let s = format_u32_suffix(val, style.unit_suffix, &mut buf);
            let px_w = s.len() * 8;
            if px_w > max_val_px {
                max_val_px = px_w;
            }
        }
    }
    let show_values = style.show_values
        && row_h >= 8
        && max_val_px > 0
        && inner_w >= label_col_w + max_val_px + 20;
    let val_col_w = if show_values { max_val_px + 4 } else { 0 };

    let bar_x = inner_x + label_col_w;
    let bar_track_w = inner_w.saturating_sub(label_col_w + val_col_w);
    if bar_track_w == 0 {
        return;
    }

    let bar_h = if row_h >= 10 {
        (row_h - 4).min(10)
    } else if row_h >= 4 {
        row_h - 2
    } else {
        row_h
    };
    let bar_y_off = (row_h - bar_h) / 2;
    let txt_y_off = row_h.saturating_sub(8) / 2;

    let mut fmt_buf = [0u8; 16];
    for (idx, &(label, val, col)) in rows.iter().enumerate() {
        let ry = inner_y + idx * row_h;
        if show_labels {
            draw_text_rgb565(
                sub,
                stride,
                ww,
                wh,
                inner_x,
                ry + txt_y_off,
                label,
                1,
                style.label_fg,
                None,
            );
        }

        let by = ry + bar_y_off;
        fill_rect_rgb565(
            sub,
            stride,
            ww,
            wh,
            bar_x,
            by,
            bar_track_w,
            bar_h,
            style.track_bg,
        );
        let fill_w = if val == 0 {
            0
        } else {
            (scale_u32_tenths(val, ceiling, bar_track_w as u32) as usize).clamp(1, bar_track_w)
        };
        if fill_w > 0 {
            fill_rect_rgb565(sub, stride, ww, wh, bar_x, by, fill_w, bar_h, col);
        }

        if show_values {
            let text = format_u32_suffix(val, style.unit_suffix, &mut fmt_buf);
            let tw = text.len() * 8;
            let tx = inner_x + inner_w - tw;
            draw_text_rgb565(
                sub,
                stride,
                ww,
                wh,
                tx,
                ry + txt_y_off,
                text,
                1,
                style.label_fg,
                None,
            );
        }
    }

    if let Some((budget, mcol)) = style.budget_marker {
        let mx = bar_x
            + (scale_u32_tenths(budget, ceiling, bar_track_w.saturating_sub(1) as u32) as usize)
                .min(bar_track_w.saturating_sub(1));
        draw_vline_rgb565(sub, stride, ww, wh, mx, inner_y, row_h * 5, mcol);
    }
}

fn nv12_to_rgb565_row_impl<const BIG_ENDIAN: bool>(
    y_row: &[u8],
    uv_row: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let y_row = &y_row[..width];
    let uv_row = &uv_row[..width.div_ceil(2) * 2];
    let dst = &mut dst[..width * 2];

    let (y_pairs, y_tail) = y_row.as_chunks::<2>();
    let (uv_pairs, _) = uv_row.as_chunks::<2>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for ((d, yp), uv) in dst_pairs.iter_mut().zip(y_pairs).zip(uv_pairs) {
        let (dr, dg, db) = bt601_chroma_deltas(uv[0], uv[1]);
        let p0 = bt601_rgb565_one(yp[0], dr, dg, db) as u32;
        let p1 = bt601_rgb565_one(yp[1], dr, dg, db) as u32;
        let pair_le = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if let Some(&y_last) = y_tail.first() {
        let uv = uv_pairs[y_pairs.len()];
        let (dr, dg, db) = bt601_chroma_deltas(uv[0], uv[1]);
        let px = bt601_rgb565_one(y_last, dr, dg, db);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// Fused 2-row NV12 → `RGB565`: shares each 2×2 `(U, V)` pair and its BT.601 chroma deltas across
/// four output pixels (two rows × two columns), halving chroma reads and chroma math.
fn nv12_to_rgb565_pair_rows_impl<const BIG_ENDIAN: bool>(
    y_top: &[u8],
    y_bot: &[u8],
    uv_row: &[u8],
    dst_top: &mut [u8],
    dst_bot: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let y_top = &y_top[..width];
    let y_bot = &y_bot[..width];
    let uv_row = &uv_row[..width.div_ceil(2) * 2];
    let dst_top = &mut dst_top[..width * 2];
    let dst_bot = &mut dst_bot[..width * 2];

    let (yt_pairs, yt_tail) = y_top.as_chunks::<2>();
    let (yb_pairs, yb_tail) = y_bot.as_chunks::<2>();
    let (uv_pairs, _) = uv_row.as_chunks::<2>();
    let (dt_pairs, dt_tail) = dst_top.as_chunks_mut::<4>();
    let (db_pairs, db_tail) = dst_bot.as_chunks_mut::<4>();

    for ((((dt, db_row), yt), yb), uv) in dt_pairs
        .iter_mut()
        .zip(db_pairs)
        .zip(yt_pairs)
        .zip(yb_pairs)
        .zip(uv_pairs)
    {
        let (dr, dg, db) = bt601_chroma_deltas(uv[0], uv[1]);
        let t0 = bt601_rgb565_one(yt[0], dr, dg, db) as u32;
        let t1 = bt601_rgb565_one(yt[1], dr, dg, db) as u32;
        let b0 = bt601_rgb565_one(yb[0], dr, dg, db) as u32;
        let b1 = bt601_rgb565_one(yb[1], dr, dg, db) as u32;
        let pt = t0 | (t1 << 16);
        let pb = b0 | (b1 << 16);
        let (pt, pb) = if BIG_ENDIAN {
            (swap_u16_pair(pt), swap_u16_pair(pb))
        } else {
            (pt, pb)
        };
        *dt = pt.to_le_bytes();
        *db_row = pb.to_le_bytes();
    }

    if let (Some(&yt_last), Some(&yb_last)) = (yt_tail.first(), yb_tail.first()) {
        let uv = uv_pairs[yt_pairs.len()];
        let (dr, dg, db) = bt601_chroma_deltas(uv[0], uv[1]);
        let pt = bt601_rgb565_one(yt_last, dr, dg, db);
        let pb = bt601_rgb565_one(yb_last, dr, dg, db);
        let (bt, bb) = if BIG_ENDIAN {
            (pt.to_be_bytes(), pb.to_be_bytes())
        } else {
            (pt.to_le_bytes(), pb.to_le_bytes())
        };
        dt_tail[0] = bt[0];
        dt_tail[1] = bt[1];
        db_tail[0] = bb[0];
        db_tail[1] = bb[1];
    }
}

/// Semi-planar 4:2:0 `NV12` (`Y` + interleaved `UV`) row → little-endian `RGB565` (`FourCc::RGBP`),
/// fixed-point integer BT.601 (`YuvMatrix::BT601_FULL`), 2 pixels per `u32` store, zero floats,
/// zero `unsafe`.
pub fn nv12_to_rgb565_le_row(y_row: &[u8], uv_row: &[u8], dst: &mut [u8], width: usize) {
    nv12_to_rgb565_row_impl::<false>(y_row, uv_row, dst, width);
}

/// Semi-planar 4:2:0 `NV12` (`Y` + interleaved `UV`) row → big-endian `RGB565` (`FourCc::RGBR`,
/// SPI LCD wire order), fixed-point integer BT.601, 2 pixels per `u32` store, zero `unsafe`.
pub fn nv12_to_rgb565_be_row(y_row: &[u8], uv_row: &[u8], dst: &mut [u8], width: usize) {
    nv12_to_rgb565_row_impl::<true>(y_row, uv_row, dst, width);
}

#[allow(clippy::too_many_arguments)]
fn nv12_to_rgb565_band_impl<const BIG_ENDIAN: bool>(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let end = y_range.end;
    let mut y = start;

    // If the band starts on an odd row, finish that single row so subsequent pairs share UV.
    if (y & 1) == 1 {
        nv12_to_rgb565_row_impl::<BIG_ENDIAN>(
            &y_plane[y * y_stride..],
            &uv_plane[(y / 2) * uv_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
        y += 1;
    }

    while y + 1 < end {
        let rel = y - start;
        let (pair_dst, _) = dst_band[rel * dst_stride..].split_at_mut(dst_stride + width * 2);
        let (d_top, d_bot) = pair_dst.split_at_mut(dst_stride);
        nv12_to_rgb565_pair_rows_impl::<BIG_ENDIAN>(
            &y_plane[y * y_stride..],
            &y_plane[(y + 1) * y_stride..],
            &uv_plane[(y / 2) * uv_stride..],
            d_top,
            d_bot,
            width,
        );
        y += 2;
    }

    if y < end {
        nv12_to_rgb565_row_impl::<BIG_ENDIAN>(
            &y_plane[y * y_stride..],
            &uv_plane[(y / 2) * uv_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: semi-planar 4:2:0 `NV12` → little-endian `RGB565` (`FourCc::RGBP`) over
/// output rows `y_range`, fusing even/odd row pairs to share chroma reads and BT.601 deltas across
/// 2×2 quads. `dst_band` covers only rows `y_range` (safe N-core `split_at_mut` parity even on odd
/// split boundaries).
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_rgb565_le_band(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    nv12_to_rgb565_band_impl::<false>(
        y_plane, y_stride, uv_plane, uv_stride, dst_band, dst_stride, width, y_range,
    );
}

/// Row-band helper: semi-planar 4:2:0 `NV12` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire
/// order) over output rows `y_range`, fusing even/odd row pairs to share chroma.
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_rgb565_be_band(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    nv12_to_rgb565_band_impl::<true>(
        y_plane, y_stride, uv_plane, uv_stride, dst_band, dst_stride, width, y_range,
    );
}

fn i420_to_rgb565_row_impl<const BIG_ENDIAN: bool>(
    y_row: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let chroma_w = width.div_ceil(2);
    let y_row = &y_row[..width];
    let u_row = &u_row[..chroma_w];
    let v_row = &v_row[..chroma_w];
    let dst = &mut dst[..width * 2];

    let (y_pairs, y_tail) = y_row.as_chunks::<2>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for (((d, yp), &u), &v) in dst_pairs.iter_mut().zip(y_pairs).zip(u_row).zip(v_row) {
        let (dr, dg, db) = bt601_chroma_deltas(u, v);
        let p0 = bt601_rgb565_one(yp[0], dr, dg, db) as u32;
        let p1 = bt601_rgb565_one(yp[1], dr, dg, db) as u32;
        let pair_le = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if let Some(&y_last) = y_tail.first() {
        let c = y_pairs.len();
        let (dr, dg, db) = bt601_chroma_deltas(u_row[c], v_row[c]);
        let px = bt601_rgb565_one(y_last, dr, dg, db);
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

fn i420_to_rgb565_pair_rows_impl<const BIG_ENDIAN: bool>(
    y_top: &[u8],
    y_bot: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    dst_top: &mut [u8],
    dst_bot: &mut [u8],
    width: usize,
) {
    if width == 0 {
        return;
    }
    let chroma_w = width.div_ceil(2);
    let y_top = &y_top[..width];
    let y_bot = &y_bot[..width];
    let u_row = &u_row[..chroma_w];
    let v_row = &v_row[..chroma_w];
    let dst_top = &mut dst_top[..width * 2];
    let dst_bot = &mut dst_bot[..width * 2];

    let (yt_pairs, yt_tail) = y_top.as_chunks::<2>();
    let (yb_pairs, yb_tail) = y_bot.as_chunks::<2>();
    let (dt_pairs, dt_tail) = dst_top.as_chunks_mut::<4>();
    let (db_pairs, db_tail) = dst_bot.as_chunks_mut::<4>();

    for (((((dt, db_row), yt), yb), &u), &v) in dt_pairs
        .iter_mut()
        .zip(db_pairs)
        .zip(yt_pairs)
        .zip(yb_pairs)
        .zip(u_row)
        .zip(v_row)
    {
        let (dr, dg, db) = bt601_chroma_deltas(u, v);
        let t0 = bt601_rgb565_one(yt[0], dr, dg, db) as u32;
        let t1 = bt601_rgb565_one(yt[1], dr, dg, db) as u32;
        let b0 = bt601_rgb565_one(yb[0], dr, dg, db) as u32;
        let b1 = bt601_rgb565_one(yb[1], dr, dg, db) as u32;
        let pt = t0 | (t1 << 16);
        let pb = b0 | (b1 << 16);
        let (pt, pb) = if BIG_ENDIAN {
            (swap_u16_pair(pt), swap_u16_pair(pb))
        } else {
            (pt, pb)
        };
        *dt = pt.to_le_bytes();
        *db_row = pb.to_le_bytes();
    }

    if let (Some(&yt_last), Some(&yb_last)) = (yt_tail.first(), yb_tail.first()) {
        let c = yt_pairs.len();
        let (dr, dg, db) = bt601_chroma_deltas(u_row[c], v_row[c]);
        let pt = bt601_rgb565_one(yt_last, dr, dg, db);
        let pb = bt601_rgb565_one(yb_last, dr, dg, db);
        let (bt, bb) = if BIG_ENDIAN {
            (pt.to_be_bytes(), pb.to_be_bytes())
        } else {
            (pt.to_le_bytes(), pb.to_le_bytes())
        };
        dt_tail[0] = bt[0];
        dt_tail[1] = bt[1];
        db_tail[0] = bb[0];
        db_tail[1] = bb[1];
    }
}

/// Planar 4:2:0 `I420` (`Y` + `U` + `V`) row → little-endian `RGB565` (`FourCc::RGBP`),
/// fixed-point integer BT.601 (`YuvMatrix::BT601_FULL`), 2 pixels per `u32` store, zero floats,
/// zero `unsafe`.
pub fn i420_to_rgb565_le_row(
    y_row: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    i420_to_rgb565_row_impl::<false>(y_row, u_row, v_row, dst, width);
}

/// Planar 4:2:0 `I420` (`Y` + `U` + `V`) row → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire
/// order), fixed-point integer BT.601, 2 pixels per `u32` store, zero `unsafe`.
pub fn i420_to_rgb565_be_row(
    y_row: &[u8],
    u_row: &[u8],
    v_row: &[u8],
    dst: &mut [u8],
    width: usize,
) {
    i420_to_rgb565_row_impl::<true>(y_row, u_row, v_row, dst, width);
}

#[allow(clippy::too_many_arguments)]
fn i420_to_rgb565_band_impl<const BIG_ENDIAN: bool>(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    if width == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let end = y_range.end;
    let mut y = start;

    if (y & 1) == 1 {
        let cy = y / 2;
        i420_to_rgb565_row_impl::<BIG_ENDIAN>(
            &y_plane[y * y_stride..],
            &u_plane[cy * u_stride..],
            &v_plane[cy * v_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
        y += 1;
    }

    while y + 1 < end {
        let rel = y - start;
        let cy = y / 2;
        let (pair_dst, _) = dst_band[rel * dst_stride..].split_at_mut(dst_stride + width * 2);
        let (d_top, d_bot) = pair_dst.split_at_mut(dst_stride);
        i420_to_rgb565_pair_rows_impl::<BIG_ENDIAN>(
            &y_plane[y * y_stride..],
            &y_plane[(y + 1) * y_stride..],
            &u_plane[cy * u_stride..],
            &v_plane[cy * v_stride..],
            d_top,
            d_bot,
            width,
        );
        y += 2;
    }

    if y < end {
        let cy = y / 2;
        i420_to_rgb565_row_impl::<BIG_ENDIAN>(
            &y_plane[y * y_stride..],
            &u_plane[cy * u_stride..],
            &v_plane[cy * v_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: planar 4:2:0 `I420` (`Y`, `U`, `V`) → little-endian `RGB565` (`FourCc::RGBP`)
/// over output rows `y_range`, fusing even/odd row pairs to share chroma across 2×2 quads.
#[allow(clippy::too_many_arguments)]
pub fn i420_to_rgb565_le_band(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    i420_to_rgb565_band_impl::<false>(
        y_plane, y_stride, u_plane, u_stride, v_plane, v_stride, dst_band, dst_stride, width,
        y_range,
    );
}

/// Row-band helper: planar 4:2:0 `I420` (`Y`, `U`, `V`) → big-endian `RGB565` (`FourCc::RGBR`,
/// SPI LCD wire order) over output rows `y_range`, fusing even/odd row pairs to share chroma.
#[allow(clippy::too_many_arguments)]
pub fn i420_to_rgb565_be_band(
    y_plane: &[u8],
    y_stride: usize,
    u_plane: &[u8],
    u_stride: usize,
    v_plane: &[u8],
    v_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    i420_to_rgb565_band_impl::<true>(
        y_plane, y_stride, u_plane, u_stride, v_plane, v_stride, dst_band, dst_stride, width,
        y_range,
    );
}

/// Converts two packed LE `RGB565` pixels in `w` (`[px0, px1]`) into two full-range BT.601 8-bit
/// luma bytes `[y0, y1]` in parallel using 16-bit SWAR lanes:
/// `Y = (633 * R5 + 608 * G6 + 238 * B5 + 128) >> 8`.
///
/// Max per 16-bit lane is `633*31 + 608*63 + 238*31 + 128 = 65433 <= 65535` (zero cross-lane
/// carry); maps `[Black, Red, Green, Blue, White]` to exact BT.601 `[0, 77, 150, 29, 255]`.
#[inline(always)]
const fn rgb565_pair_to_luma_u32(w: u32) -> [u8; 2] {
    let r = (w >> 11) & 0x001F_001F;
    let g = (w >> 5) & 0x003F_003F;
    let b = w & 0x001F_001F;
    let sum = r
        .wrapping_mul(633)
        .wrapping_add(g.wrapping_mul(608))
        .wrapping_add(b.wrapping_mul(238))
        .wrapping_add(0x0080_0080);
    [(sum >> 8) as u8, (sum >> 24) as u8]
}

fn rgb565_to_luma_row_impl<const BIG_ENDIAN: bool>(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width * 2];
    let dst = &mut dst[..width];

    // Bulk 4 pixels per iteration: two 32-bit RGB565 loads -> one 32-bit R8 store.
    let (src_octs, src_rem) = src.as_chunks::<8>();
    let (dst_quads, dst_rem) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_quads.iter_mut().zip(src_octs) {
        let words = s.as_chunks::<4>().0;
        let w0 = u32::from_le_bytes(words[0]);
        let w1 = u32::from_le_bytes(words[1]);
        let (w0_le, w1_le) = if BIG_ENDIAN {
            (swap_u16_pair(w0), swap_u16_pair(w1))
        } else {
            (w0, w1)
        };
        let p01 = rgb565_pair_to_luma_u32(w0_le);
        let p23 = rgb565_pair_to_luma_u32(w1_le);
        *d = [p01[0], p01[1], p23[0], p23[1]];
    }

    let (src_pairs, src_tail) = src_rem.as_chunks::<4>();
    let (dst_pairs, dst_tail) = dst_rem.as_chunks_mut::<2>();
    for (d, s) in dst_pairs.iter_mut().zip(src_pairs) {
        let w = u32::from_le_bytes(*s);
        let w_le = if BIG_ENDIAN { swap_u16_pair(w) } else { w };
        *d = rgb565_pair_to_luma_u32(w_le);
    }

    if let Some(d_last) = dst_tail.first_mut() {
        let px = if BIG_ENDIAN {
            u16::from_be_bytes([src_tail[0], src_tail[1]])
        } else {
            u16::from_le_bytes([src_tail[0], src_tail[1]])
        };
        let r = ((px >> 11) & 0x1F) as u32;
        let g = ((px >> 5) & 0x3F) as u32;
        let b = (px & 0x1F) as u32;
        *d_last = ((r * 633 + g * 608 + b * 238 + 128) >> 8) as u8;
    }
}

/// Little-endian `RGB565` (`FourCc::RGBP`) → full-range BT.601 `R8` luma, 4 pixels per unrolled
/// 32-bit SWAR step (`(633 * R5 + 608 * G6 + 238 * B5 + 128) >> 8`), zero floats, zero `unsafe`.
pub fn rgb565_le_to_luma_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb565_to_luma_row_impl::<false>(src, dst, width);
}

/// Big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) → full-range BT.601 `R8` luma, 4
/// pixels per unrolled 32-bit SWAR step, zero floats, zero `unsafe`.
pub fn rgb565_be_to_luma_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb565_to_luma_row_impl::<true>(src, dst, width);
}

/// Row-band helper: little-endian `RGB565` (`FourCc::RGBP`) → `R8` luma over rows `y_range`.
pub fn rgb565_le_to_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb565_le_to_luma_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: big-endian `RGB565` (`FourCc::RGBR`) → `R8` luma over rows `y_range`.
pub fn rgb565_be_to_luma_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        rgb565_be_to_luma_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Alias for [`rgb565_le_to_luma_row`]: 32-bit SWAR `RGB565`-LE → `R8` luma row extraction.
#[inline(always)]
pub fn rgb565_le_to_r8_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb565_le_to_luma_row(src, dst, width);
}

/// Alias for [`rgb565_be_to_luma_row`]: 32-bit SWAR `RGB565`-BE → `R8` luma row extraction.
#[inline(always)]
pub fn rgb565_be_to_r8_row(src: &[u8], dst: &mut [u8], width: usize) {
    rgb565_be_to_luma_row(src, dst, width);
}

/// Alias for [`rgb565_le_to_luma_band`]: 32-bit SWAR `RGB565`-LE → `R8` luma band extraction.
#[inline(always)]
pub fn rgb565_le_to_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    rgb565_le_to_luma_band(src, src_stride, dst_band, dst_stride, width, y_range);
}

/// Alias for [`rgb565_be_to_luma_band`]: 32-bit SWAR `RGB565`-BE → `R8` luma band extraction.
#[inline(always)]
pub fn rgb565_be_to_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    rgb565_be_to_luma_band(src, src_stride, dst_band, dst_stride, width, y_range);
}

/// Cache-tiled (8×8 stack tile = 64 B, zero heap, zero `unsafe`) 90° clockwise `R8` luma rotation
/// over **output** rows `y_range` (`0..src_w`).
///
/// Maps source `(sx, sy)` of a `src_w × src_h` image (`src_stride >= src_w`) to destination
/// `(dx, dy) = (src_h - 1 - sy, sx)` in an output image of dimensions `src_h × src_w`
/// (`dst_stride >= src_h`). `dst_band` covers only rows `y_range` (`y_range.end <= src_w`).
#[allow(clippy::too_many_arguments)]
pub fn rotate90_cw_r8_band(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if src_w == 0 || src_h == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let end = y_range.end;
    let mut tile = [[0u8; 8]; 8];

    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let mut dx0 = 0usize;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            #[allow(clippy::needless_range_loop)]
            for c in 0..tile_w {
                let sy = src_h - 1 - (dx0 + c);
                let s_row = &src[sy * src_stride + dy0..sy * src_stride + dy0 + tile_h];
                for r in 0..tile_h {
                    tile[r][c] = s_row[r];
                }
            }
            for (r, tile_row) in tile[..tile_h].iter().enumerate() {
                let d_off = (dy0 + r - start) * dst_stride + dx0;
                dst_band[d_off..d_off + tile_w].copy_from_slice(&tile_row[..tile_w]);
            }
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame 90° clockwise `R8` luma rotation (`src_w × src_h` → `src_h × src_w`) using 8×8
/// 64-byte stack cache tiling, zero heap, zero `unsafe`.
pub fn rotate90_cw_r8(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    rotate90_cw_r8_band(src, src_w, src_h, src_stride, dst, dst_stride, 0..src_w);
}

/// Cache-tiled (8×8 stack tile = 64 B, zero heap, zero `unsafe`) 270° clockwise (90° CCW) `R8`
/// luma rotation over **output** rows `y_range` (`0..src_w`).
///
/// Maps source `(sx, sy)` of a `src_w × src_h` image (`src_stride >= src_w`) to destination
/// `(dx, dy) = (sy, src_w - 1 - sx)` in an output image of dimensions `src_h × src_w`
/// (`dst_stride >= src_h`). `dst_band` covers only rows `y_range` (`y_range.end <= src_w`).
#[allow(clippy::too_many_arguments)]
pub fn rotate270_ccw_r8_band(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    if src_w == 0 || src_h == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let end = y_range.end;
    let mut tile = [[0u8; 8]; 8];

    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let sx_lo = src_w - (dy0 + tile_h);
        let mut dx0 = 0usize;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            #[allow(clippy::needless_range_loop)]
            for c in 0..tile_w {
                let sy = dx0 + c;
                let s_row = &src[sy * src_stride + sx_lo..sy * src_stride + sx_lo + tile_h];
                for r in 0..tile_h {
                    tile[r][c] = s_row[tile_h - 1 - r];
                }
            }
            for (r, tile_row) in tile[..tile_h].iter().enumerate() {
                let d_off = (dy0 + r - start) * dst_stride + dx0;
                dst_band[d_off..d_off + tile_w].copy_from_slice(&tile_row[..tile_w]);
            }
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame 270° clockwise (90° CCW) `R8` luma rotation (`src_w × src_h` → `src_h × src_w`)
/// using 8×8 64-byte stack cache tiling, zero heap, zero `unsafe`.
pub fn rotate270_ccw_r8(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    rotate270_ccw_r8_band(src, src_w, src_h, src_stride, dst, dst_stride, 0..src_w);
}

/// Fixed translucent blend ratios for channel-masked bit-parallel SWAR `RGB565` blending
/// (zero unpack-to-`u8`, zero multiplies, exact `R5:G6:B5` channel isolation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendAlpha {
    /// `25%` foreground + `75%` background (`avg_ceil(bg, avg_floor(bg, fg))`).
    Quarter,
    /// `50%` foreground + `50%` background (`avg_ceil(bg, fg)`).
    Half,
    /// `75%` foreground + `25%` background (`avg_ceil(fg, avg_floor(bg, fg))`).
    ThreeQuarters,
}

/// Bit-parallel SWAR blend of two packed LE `RGB565` pixels in `bg_pair` with constant `fg_pair`.
/// `ALPHA`: `0 => Quarter (25% fg)`, `1 => Half (50% fg)`, `2 => ThreeQuarters (75% fg)`.
#[inline(always)]
const fn blend_pair_rgb565_u32<const ALPHA: u8>(bg_pair: u32, fg_pair: u32) -> u32 {
    match ALPHA {
        0 => {
            let mid = avg2_floor_rgb565_u32(bg_pair, fg_pair);
            avg2_ceil_rgb565_u32(bg_pair, mid)
        }
        1 => avg2_ceil_rgb565_u32(bg_pair, fg_pair),
        _ => {
            let mid = avg2_floor_rgb565_u32(bg_pair, fg_pair);
            avg2_ceil_rgb565_u32(fg_pair, mid)
        }
    }
}

#[inline(always)]
fn blend_span_rgb565<const BIG_ENDIAN: bool, const ALPHA: u8>(
    mut span: &mut [u8],
    fg_u16: u16,
    fg_pair: u32,
    odd_start: bool,
) {
    if span.len() < 2 {
        return;
    }
    if odd_start {
        let bg = if BIG_ENDIAN {
            u16::from_be_bytes([span[0], span[1]])
        } else {
            u16::from_le_bytes([span[0], span[1]])
        };
        let blended = blend_pair_rgb565_u32::<ALPHA>(bg as u32, fg_u16 as u32) as u16;
        let bytes = if BIG_ENDIAN {
            blended.to_be_bytes()
        } else {
            blended.to_le_bytes()
        };
        span[0] = bytes[0];
        span[1] = bytes[1];
        span = &mut span[2..];
    }

    let (pairs, tail) = span.as_chunks_mut::<4>();
    for d in pairs {
        let raw = u32::from_le_bytes(*d);
        let bg_le = if BIG_ENDIAN { swap_u16_pair(raw) } else { raw };
        let out_le = blend_pair_rgb565_u32::<ALPHA>(bg_le, fg_pair);
        let out = if BIG_ENDIAN {
            swap_u16_pair(out_le)
        } else {
            out_le
        };
        *d = out.to_le_bytes();
    }

    if tail.len() >= 2 {
        let bg = if BIG_ENDIAN {
            u16::from_be_bytes([tail[0], tail[1]])
        } else {
            u16::from_le_bytes([tail[0], tail[1]])
        };
        let blended = blend_pair_rgb565_u32::<ALPHA>(bg as u32, fg_u16 as u32) as u16;
        let bytes = if BIG_ENDIAN {
            blended.to_be_bytes()
        } else {
            blended.to_le_bytes()
        };
        tail[0] = bytes[0];
        tail[1] = bytes[1];
    }
}

#[allow(clippy::too_many_arguments)]
fn blend_rect_rgb565_impl<const BIG_ENDIAN: bool, const ALPHA: u8>(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: [u8; 2],
) {
    let x_end = x.saturating_add(w).min(fb_width);
    let y_end = y.saturating_add(h).min(fb_height);
    if x >= x_end || y >= y_end {
        return;
    }

    let fg_u16 = if BIG_ENDIAN {
        u16::from_be_bytes(color)
    } else {
        u16::from_le_bytes(color)
    };
    let fg_pair = (fg_u16 as u32) | ((fg_u16 as u32) << 16);

    if x == 0 && x_end == fb_width && stride == fb_width * 2 {
        blend_span_rgb565::<BIG_ENDIAN, ALPHA>(
            &mut dst[y * stride..y_end * stride],
            fg_u16,
            fg_pair,
            false,
        );
        return;
    }

    let x_byte = x * 2;
    let x_end_byte = x_end * 2;
    let odd_start = (x & 1) != 0;
    let end_byte = (y_end - 1) * stride + x_end_byte;
    for row in dst[y * stride..end_byte].chunks_mut(stride) {
        blend_span_rgb565::<BIG_ENDIAN, ALPHA>(
            &mut row[x_byte..x_end_byte],
            fg_u16,
            fg_pair,
            odd_start,
        );
    }
}

/// Bit-parallel SWAR translucent rectangle blend over a little-endian `RGB565` (`FourCc::RGBP`)
/// framebuffer (2 pixels per aligned 32-bit store, zero unpack-to-`u8`, zero multiplies, zero
/// `unsafe`). Ideal for semi-transparent HUD backdrop pills over live camera video.
///
/// `color` is a little-endian `RGB565` pixel (see [`rgb565_le`]). Clips cleanly to
/// `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn blend_rect_rgb565_le(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: [u8; 2],
    alpha: BlendAlpha,
) {
    match alpha {
        BlendAlpha::Quarter => {
            blend_rect_rgb565_impl::<false, 0>(dst, stride, fb_width, fb_height, x, y, w, h, color)
        }
        BlendAlpha::Half => {
            blend_rect_rgb565_impl::<false, 1>(dst, stride, fb_width, fb_height, x, y, w, h, color)
        }
        BlendAlpha::ThreeQuarters => {
            blend_rect_rgb565_impl::<false, 2>(dst, stride, fb_width, fb_height, x, y, w, h, color)
        }
    }
}

/// Bit-parallel SWAR translucent rectangle blend over a big-endian `RGB565` (`FourCc::RGBR`, SPI
/// LCD wire order) framebuffer (2 pixels per aligned 32-bit store, zero unpack-to-`u8`, zero
/// `unsafe`). `color` is a big-endian `RGB565` pixel (see [`rgb565_be`]).
#[allow(clippy::too_many_arguments)]
pub fn blend_rect_rgb565_be(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    color: [u8; 2],
    alpha: BlendAlpha,
) {
    match alpha {
        BlendAlpha::Quarter => {
            blend_rect_rgb565_impl::<true, 0>(dst, stride, fb_width, fb_height, x, y, w, h, color)
        }
        BlendAlpha::Half => {
            blend_rect_rgb565_impl::<true, 1>(dst, stride, fb_width, fb_height, x, y, w, h, color)
        }
        BlendAlpha::ThreeQuarters => {
            blend_rect_rgb565_impl::<true, 2>(dst, stride, fb_width, fb_height, x, y, w, h, color)
        }
    }
}

/// Horizontal mirror of one `R8` row (`dst[x] = src[width - 1 - x]`), 4 pixels per 32-bit SWAR
/// `swap_bytes()` step, zero `unsafe`.
pub fn flip_h_r8_row(src: &[u8], dst: &mut [u8], width: usize) {
    let src = &src[..width];
    let dst = &mut dst[..width];
    let head_rem = width & 3;
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();
    let (src_quads, _) = src[head_rem..].as_chunks::<4>();

    for (d, s) in dst_quads.iter_mut().zip(src_quads.iter().rev()) {
        *d = u32::from_le_bytes(*s).swap_bytes().to_le_bytes();
    }
    for (i, d) in dst_tail.iter_mut().enumerate() {
        *d = src[head_rem - 1 - i];
    }
}

/// Row-band helper: horizontal mirror of `R8` rows `y_range` (`src` → `dst_band`).
/// `dst_band` covers only rows `y_range` (row `y` written at `(y - y_range.start) * dst_stride`).
pub fn flip_h_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        flip_h_r8_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: 180° rotation of an `R8` frame (`width × height`) over **output** rows
/// `y_range`, using 32-bit SWAR 4 px/step reversal (`dst(x, y) = src(width - 1 - x, height - 1 - y)`).
pub fn rotate180_r8_band(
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
    let start = y_range.start;
    for y in y_range {
        let sy = height - 1 - y;
        flip_h_r8_row(
            &src[sy * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Whole-frame 180° `R8` rotation (`width × height`) using 32-bit SWAR, zero `unsafe`.
pub fn rotate180_r8(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
) {
    rotate180_r8_band(src, src_stride, dst, dst_stride, width, height, 0..height);
}

/// Horizontal mirror of one `RGB565` row (endian-agnostic: works for both `RGBP` LE and `RGBR`
/// BE), 2 pixels per 32-bit SWAR `rotate_right(16)` step, zero `unsafe`.
pub fn flip_h_rgb565_row(src: &[u8], dst: &mut [u8], width: usize) {
    let bytes = width * 2;
    let src = &src[..bytes];
    let dst = &mut dst[..bytes];
    let head_rem_bytes = (width & 1) * 2;
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();
    let (src_pairs, _) = src[head_rem_bytes..].as_chunks::<4>();

    for (d, s) in dst_pairs.iter_mut().zip(src_pairs.iter().rev()) {
        *d = u32::from_le_bytes(*s).rotate_right(16).to_le_bytes();
    }
    if head_rem_bytes == 2 {
        dst_tail[0] = src[0];
        dst_tail[1] = src[1];
    }
}

/// Row-band helper: horizontal mirror of `RGB565` rows `y_range` (`src` → `dst_band`,
/// endian-agnostic for `RGBP` LE & `RGBR` BE).
pub fn flip_h_rgb565_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        flip_h_rgb565_row(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Row-band helper: 180° rotation of an `RGB565` frame (`width × height`, endian-agnostic for
/// `RGBP` LE & `RGBR` BE) over **output** rows `y_range`, 2 pixels per 32-bit SWAR step.
pub fn rotate180_rgb565_band(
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
    let start = y_range.start;
    for y in y_range {
        let sy = height - 1 - y;
        flip_h_rgb565_row(
            &src[sy * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Whole-frame 180° `RGB565` rotation (`width × height`, endian-agnostic) using 32-bit SWAR.
pub fn rotate180_rgb565(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
) {
    rotate180_rgb565_band(src, src_stride, dst, dst_stride, width, height, 0..height);
}

/// One proportional color-coded segment of a stacked horizontal breakdown bar (see
/// [`draw_stacked_bar_rgb565`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarSegment {
    pub value: u32,
    pub color: [u8; 2],
}

impl BarSegment {
    #[inline(always)]
    pub const fn new(value: u32, color: [u8; 2]) -> Self {
        Self { value, color }
    }
}

/// Draws a framed horizontal multi-segment stacked breakdown bar `(x, y, w, h)` with 1-pixel
/// `border_color`, `N` color-coded proportional `segments` scaled cumulatively against `total`,
/// and any unused remainder filled with `track_color`.
///
/// - Cumulative boundary mapping guarantees zero rounding-drift gaps when `sum(segments) >= total`
///   and matches [`draw_progress_bar_rgb565`] bit-for-bit for a single segment.
/// - Every border and interior pixel is written at most once (zero overdraw).
/// - Pure 32-bit integer arithmetic (`scale_u32_to_range`), zero floats, zero 64-bit division,
///   zero `unsafe`, zero allocation, clips cleanly to `(fb_width, fb_height)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_stacked_bar_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    segments: &[BarSegment],
    total: u32,
    border_color: [u8; 2],
    track_color: [u8; 2],
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    draw_rect_outline_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        1,
        border_color,
    );
    if w <= 2 || h <= 2 {
        return;
    }

    let ix = x + 1;
    let iy = y + 1;
    let inner_w = w - 2;
    let inner_h = h - 2;

    if total == 0 {
        fill_rect_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            ix,
            iy,
            inner_w,
            inner_h,
            track_color,
        );
        return;
    }

    let mut cum = 0u32;
    let mut prev_px = 0usize;
    for seg in segments {
        if prev_px >= inner_w {
            break;
        }
        if seg.value == 0 {
            continue;
        }
        cum = cum.saturating_add(seg.value).min(total);
        let next_px = (scale_u32_to_range(cum, 0, total, inner_w as u32) as usize)
            .max(prev_px)
            .min(inner_w);
        let seg_w = next_px - prev_px;
        if seg_w > 0 {
            fill_rect_rgb565(
                dst,
                stride,
                fb_width,
                fb_height,
                ix + prev_px,
                iy,
                seg_w,
                inner_h,
                seg.color,
            );
            prev_px = next_px;
        }
    }

    if prev_px < inner_w {
        fill_rect_rgb565(
            dst,
            stride,
            fb_width,
            fb_height,
            ix + prev_px,
            iy,
            inner_w - prev_px,
            inner_h,
            track_color,
        );
    }
}

/// Wire byte order of pixels in an [`Rgb565Canvas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rgb565Order {
    /// Little-endian `RGB565` (`FourCc::RGBP`).
    Le,
    /// Big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order).
    Be,
}

impl Rgb565Order {
    /// Encodes 8-bit `(r, g, b)` into wire-order `RGB565` bytes for this byte order.
    #[inline(always)]
    pub const fn rgb(self, r: u8, g: u8, b: u8) -> [u8; 2] {
        match self {
            Self::Le => rgb565_le(r, g, b),
            Self::Be => rgb565_be(r, g, b),
        }
    }
}

/// Axis-aligned pixel rectangle used to create clipped viewports with
/// [`Rgb565Canvas::sub_canvas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasRect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl CanvasRect {
    #[inline(always)]
    pub const fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Self { x, y, w, h }
    }

    /// Returns `true` if the rectangle covers zero pixels.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Exclusive right edge (`x + w`, saturating).
    #[inline(always)]
    pub const fn right(&self) -> usize {
        self.x.saturating_add(self.w)
    }

    /// Exclusive bottom edge (`y + h`, saturating).
    #[inline(always)]
    pub const fn bottom(&self) -> usize {
        self.y.saturating_add(self.h)
    }

    /// Returns the tight bounding box enclosing both `self` and `other` (ignoring empty rects).
    #[inline(always)]
    pub const fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = if self.x < other.x { self.x } else { other.x };
        let y0 = if self.y < other.y { self.y } else { other.y };
        let r0 = self.right();
        let r1 = other.right();
        let x1 = if r0 > r1 { r0 } else { r1 };
        let b0 = self.bottom();
        let b1 = other.bottom();
        let y1 = if b0 > b1 { b0 } else { b1 };
        Self {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        }
    }

    /// Merges two optional bounding boxes (`None` is the identity element), for N-core band
    /// reduction of [`diff_rect_rgb565_band`] and [`crate::isp::motion_diff_r8_band`].
    #[inline(always)]
    pub const fn union_opt(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(ra), Some(rb)) => Some(ra.union(rb)),
            (Some(r), None) | (None, Some(r)) => Some(r),
            (None, None) => None,
        }
    }
}

/// Finds the exact tight dirty [`CanvasRect`] between `prev` and `curr` `RGB565` framebuffers over
/// rows `y_range` using 32-bit word XOR (2 pixels per word, endian-agnostic for `RGBP` LE &
/// `RGBR` BE).
///
/// - Unchanged rows skip at full 32-bit word speed; once a dirty horizontal span `[min_x, max_x]`
///   is established, reverse scans stop at `max_x` so interior pixels of multi-row dirty regions
///   are never re-read.
/// - Returned `CanvasRect` uses full-frame coordinates (`y_range.start <= rect.y < y_range.end`),
///   so N-core bands reduce bit-exactly with [`CanvasRect::union_opt`].
/// - Pure `#![no_std]`, zero `unsafe`, zero allocation, zero floats.
pub fn diff_rect_rgb565_band(
    prev: &[u8],
    prev_stride: usize,
    curr: &[u8],
    curr_stride: usize,
    width: usize,
    y_range: Range<usize>,
) -> Option<CanvasRect> {
    if width == 0 || y_range.is_empty() {
        return None;
    }
    let row_bytes = width * 2;
    let mut has_any = false;
    let mut min_x = width;
    let mut max_x = 0usize;
    let mut min_y = 0usize;
    let mut max_y = 0usize;

    for y in y_range {
        let p_row = &prev[y * prev_stride..y * prev_stride + row_bytes];
        let c_row = &curr[y * curr_stride..y * curr_stride + row_bytes];
        let (p_pairs, p_tail) = p_row.as_chunks::<4>();
        let (c_pairs, c_tail) = c_row.as_chunks::<4>();

        // 1. Forward 32-bit word-XOR scan to locate the leftmost differing pixel on row `y`.
        let mut first_x: Option<usize> = None;
        for (i, (pw, cw)) in p_pairs.iter().zip(c_pairs).enumerate() {
            let xor = u32::from_le_bytes(*pw) ^ u32::from_le_bytes(*cw);
            if xor != 0 {
                first_x = Some(if (xor & 0xFFFF) != 0 {
                    i * 2
                } else {
                    i * 2 + 1
                });
                break;
            }
        }
        if first_x.is_none()
            && p_tail.len() >= 2
            && (p_tail[0] != c_tail[0] || p_tail[1] != c_tail[1])
        {
            first_x = Some(p_pairs.len() * 2);
        }

        let Some(lx) = first_x else {
            continue;
        };

        if !has_any {
            has_any = true;
            min_y = y;
            max_y = y;
            min_x = lx;
            max_x = lx;
        } else {
            max_y = y;
            if lx < min_x {
                min_x = lx;
            }
            if lx > max_x {
                max_x = lx;
            }
        }

        // 2. Reverse 32-bit word-XOR scan strictly to the right of `max_x`.
        if max_x + 1 >= width {
            continue;
        }
        if p_tail.len() >= 2 && (p_tail[0] != c_tail[0] || p_tail[1] != c_tail[1]) {
            max_x = p_pairs.len() * 2;
            continue;
        }
        let stop_word = max_x / 2;
        let mut wi = p_pairs.len();
        while wi > stop_word {
            wi -= 1;
            let xor = u32::from_le_bytes(p_pairs[wi]) ^ u32::from_le_bytes(c_pairs[wi]);
            if xor != 0 {
                let rx = if (xor & 0xFFFF_0000) != 0 {
                    wi * 2 + 1
                } else {
                    wi * 2
                };
                if rx > max_x {
                    max_x = rx;
                }
                break;
            }
        }
    }

    if has_any {
        Some(CanvasRect {
            x: min_x,
            y: min_y,
            w: max_x - min_x + 1,
            h: max_y - min_y + 1,
        })
    } else {
        None
    }
}

/// Whole-frame 32-bit word-XOR dirty-rectangle finder (`0..height`) between `prev` and `curr`
/// `RGB565` framebuffers. Returns `None` when identical.
pub fn diff_rect_rgb565(
    prev: &[u8],
    prev_stride: usize,
    curr: &[u8],
    curr_stride: usize,
    width: usize,
    height: usize,
) -> Option<CanvasRect> {
    diff_rect_rgb565_band(prev, prev_stride, curr, curr_stride, width, 0..height)
}

/// Styling options for [`draw_bar_chart_rgb565`] and [`draw_bar_chart_u16_rgb565`]
/// (endian-agnostic `[u8; 2]` wire pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BarChartStyle {
    pub border: [u8; 2],
    pub bg: [u8; 2],
    pub bar: [u8; 2],
    /// Horizontal gap in pixels between adjacent bars (`0` = touching histogram bars, `1` =
    /// separated buckets). Ignored for any slot too narrow to keep at least a 1px bar.
    pub bar_gap: usize,
    /// Optional 1-pixel highlight cap on top of each non-zero bar.
    pub cap: Option<[u8; 2]>,
}

#[allow(clippy::too_many_arguments)]
fn draw_bar_chart_impl<T: Copy + Into<u32>>(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    buckets: &[T],
    max_value: u32,
    style: BarChartStyle,
) {
    if w == 0 || h == 0 || x >= fb_width || y >= fb_height {
        return;
    }
    draw_rect_outline_rgb565(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        1,
        style.border,
    );
    if w <= 2 || h <= 2 {
        return;
    }

    let ix = x + 1;
    let iy = y + 1;
    let inner_w = w - 2;
    let inner_h = h - 2;

    if buckets.is_empty() {
        fill_rect_rgb565(
            dst, stride, fb_width, fb_height, ix, iy, inner_w, inner_h, style.bg,
        );
        return;
    }

    let peak = if max_value == 0 {
        let mut mx = 0u32;
        for &b in buckets {
            let v: u32 = b.into();
            if v > mx {
                mx = v;
            }
        }
        mx
    } else {
        max_value
    };

    if peak == 0 {
        fill_rect_rgb565(
            dst, stride, fb_width, fb_height, ix, iy, inner_w, inner_h, style.bg,
        );
        return;
    }

    let n = buckets.len();
    let draw_column_bar = |dst: &mut [u8], col_x: usize, bar_w: usize, val: u32| {
        let bar_h = scale_u32_to_range(val, 0, peak, inner_h as u32) as usize;
        let bg_h = inner_h - bar_h;
        if bg_h > 0 {
            fill_rect_rgb565(
                dst, stride, fb_width, fb_height, col_x, iy, bar_w, bg_h, style.bg,
            );
        }
        if bar_h > 0 {
            if let Some(cap_col) = style.cap {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    col_x,
                    iy + bg_h,
                    bar_w,
                    1,
                    cap_col,
                );
                if bar_h > 1 {
                    fill_rect_rgb565(
                        dst,
                        stride,
                        fb_width,
                        fb_height,
                        col_x,
                        iy + bg_h + 1,
                        bar_w,
                        bar_h - 1,
                        style.bar,
                    );
                }
            } else {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    col_x,
                    iy + bg_h,
                    bar_w,
                    bar_h,
                    style.bar,
                );
            }
        }
    };

    if n <= inner_w {
        let n32 = n as u32;
        let iw32 = inner_w as u32;
        for (i, &b) in buckets.iter().enumerate() {
            let col0 = (scale_u32_to_range(i as u32, 0, n32, iw32)) as usize;
            let col1 = (scale_u32_to_range((i + 1) as u32, 0, n32, iw32)) as usize;
            let slot_w = col1.saturating_sub(col0);
            if slot_w == 0 {
                continue;
            }
            let gap = if i + 1 < n && slot_w > style.bar_gap {
                style.bar_gap
            } else {
                0
            };
            let bar_w = slot_w - gap;
            draw_column_bar(dst, ix + col0, bar_w, b.into());
            if gap > 0 {
                fill_rect_rgb565(
                    dst,
                    stride,
                    fb_width,
                    fb_height,
                    ix + col0 + bar_w,
                    iy,
                    gap,
                    inner_h,
                    style.bg,
                );
            }
        }
    } else {
        // More buckets than interior pixels (e.g. raw 256-bin histogram in a narrow widget):
        // collapse each column's bucket span by peak value so every pixel column is drawn once.
        let n32 = n as u32;
        let iw32 = inner_w as u32;
        for col in 0..inner_w {
            let b0 = scale_u32_to_range(col as u32, 0, iw32, n32) as usize;
            let b1 = (scale_u32_to_range((col + 1) as u32, 0, iw32, n32) as usize)
                .max(b0 + 1)
                .min(n);
            let mut mx = 0u32;
            for &b in &buckets[b0..b1] {
                let v: u32 = b.into();
                if v > mx {
                    mx = v;
                }
            }
            draw_column_bar(dst, ix + col, 1, mx);
        }
    }
}

/// Draws a framed vertical histogram / bucket bar chart `(x, y, w, h)` from `u32` bucket counts
/// (e.g. binned [`crate::isp::Histogram256`] or latency histogram buckets) with pure 32-bit
/// integer scaling and zero overdraw.
///
/// - Pass `max_value == 0` to auto-normalize to the maximum bucket in `buckets`, or a positive
///   `max_value` for fixed-scale vertical range.
/// - Every border and interior pixel is written at most once (zero overdraw).
/// - Pure `#![no_std]`, zero floats, zero 64-bit division, zero `unsafe`, zero allocation.
#[allow(clippy::too_many_arguments)]
pub fn draw_bar_chart_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    buckets: &[u32],
    max_value: u32,
    style: BarChartStyle,
) {
    draw_bar_chart_impl(
        dst, stride, fb_width, fb_height, x, y, w, h, buckets, max_value, style,
    );
}

/// Draws a framed vertical histogram / bucket bar chart `(x, y, w, h)` from `u16` bucket counts
/// with pure 32-bit integer scaling and zero overdraw (see [`draw_bar_chart_rgb565`]).
#[allow(clippy::too_many_arguments)]
pub fn draw_bar_chart_u16_rgb565(
    dst: &mut [u8],
    stride: usize,
    fb_width: usize,
    fb_height: usize,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    buckets: &[u16],
    max_value: u16,
    style: BarChartStyle,
) {
    draw_bar_chart_impl(
        dst,
        stride,
        fb_width,
        fb_height,
        x,
        y,
        w,
        h,
        buckets,
        max_value as u32,
        style,
    );
}

/// Zero-cost ergonomic `RGB565` framebuffer wrapper holding `(buf, stride, width, height, order)`.
///
/// Every drawing method is an `#[inline(always)]` zero-overhead forwarder to the pure `#![no_std]`
/// zero-`unsafe` 2D and HUD primitives in `styx_simd::mcu`, and [`Self::sub_canvas`] borrows a
/// clipped sub-rectangle with zero copying and zero heap allocation.
pub struct Rgb565Canvas<'a> {
    buf: &'a mut [u8],
    stride: usize,
    width: usize,
    height: usize,
    order: Rgb565Order,
}

impl core::fmt::Debug for Rgb565Canvas<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Rgb565Canvas")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("order", &self.order)
            .field("buf_len", &self.buf.len())
            .finish()
    }
}

impl<'a> Rgb565Canvas<'a> {
    /// Wraps a mutable `RGB565` framebuffer with explicit byte `stride` (`stride >= width * 2`).
    #[inline(always)]
    pub fn new(
        buf: &'a mut [u8],
        stride: usize,
        width: usize,
        height: usize,
        order: Rgb565Order,
    ) -> Self {
        assert!(
            width == 0 || stride >= width * 2,
            "stride {stride} is smaller than width * 2 ({})",
            width * 2
        );
        if width > 0 && height > 0 {
            let min_bytes = (height - 1) * stride + width * 2;
            assert!(
                buf.len() >= min_bytes,
                "buffer len {} is smaller than required {min_bytes} bytes",
                buf.len()
            );
        }
        Self {
            buf,
            stride,
            width,
            height,
            order,
        }
    }

    /// Wraps a tightly packed (`stride == width * 2`) mutable `RGB565` framebuffer.
    #[inline(always)]
    pub fn new_packed(buf: &'a mut [u8], width: usize, height: usize, order: Rgb565Order) -> Self {
        Self::new(buf, width * 2, width, height, order)
    }

    #[inline(always)]
    pub const fn width(&self) -> usize {
        self.width
    }

    #[inline(always)]
    pub const fn height(&self) -> usize {
        self.height
    }

    #[inline(always)]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    #[inline(always)]
    pub const fn order(&self) -> Rgb565Order {
        self.order
    }

    /// Encodes 8-bit `(r, g, b)` into wire-order `RGB565` bytes matching `self.order()`.
    #[inline(always)]
    pub const fn rgb(&self, r: u8, g: u8, b: u8) -> [u8; 2] {
        self.order.rgb(r, g, b)
    }

    #[inline(always)]
    pub fn buffer(&self) -> &[u8] {
        self.buf
    }

    #[inline(always)]
    pub fn buffer_mut(&mut self) -> &mut [u8] {
        self.buf
    }

    /// Borrows a zero-copy clipped sub-viewport `rect` inside this canvas. Drawing on the returned
    /// canvas uses coordinates local to `rect` and cannot write outside `rect`.
    #[inline(always)]
    pub fn sub_canvas(&mut self, rect: CanvasRect) -> Rgb565Canvas<'_> {
        let x_end = rect.x.saturating_add(rect.w).min(self.width);
        let y_end = rect.y.saturating_add(rect.h).min(self.height);
        if rect.x >= x_end || rect.y >= y_end {
            return Rgb565Canvas {
                buf: &mut [],
                stride: self.stride,
                width: 0,
                height: 0,
                order: self.order,
            };
        }
        let sub_w = x_end - rect.x;
        let sub_h = y_end - rect.y;
        let start = rect.y * self.stride + rect.x * 2;
        let end = (y_end - 1) * self.stride + x_end * 2;
        Rgb565Canvas {
            buf: &mut self.buf[start..end],
            stride: self.stride,
            width: sub_w,
            height: sub_h,
            order: self.order,
        }
    }

    /// Fills the entire canvas with wire-order `color`.
    #[inline(always)]
    pub fn clear(&mut self, color: [u8; 2]) {
        fill_rect_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            0,
            0,
            self.width,
            self.height,
            color,
        );
    }

    #[inline(always)]
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: [u8; 2]) {
        fill_rect_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            color,
        );
    }

    #[inline(always)]
    pub fn blend_rect(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        color: [u8; 2],
        alpha: BlendAlpha,
    ) {
        match self.order {
            Rgb565Order::Le => blend_rect_rgb565_le(
                self.buf,
                self.stride,
                self.width,
                self.height,
                x,
                y,
                w,
                h,
                color,
                alpha,
            ),
            Rgb565Order::Be => blend_rect_rgb565_be(
                self.buf,
                self.stride,
                self.width,
                self.height,
                x,
                y,
                w,
                h,
                color,
                alpha,
            ),
        }
    }

    #[inline(always)]
    pub fn hline(&mut self, x: usize, y: usize, len: usize, color: [u8; 2]) {
        draw_hline_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            len,
            color,
        );
    }

    #[inline(always)]
    pub fn vline(&mut self, x: usize, y: usize, len: usize, color: [u8; 2]) {
        draw_vline_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            len,
            color,
        );
    }

    #[inline(always)]
    pub fn outline_rect(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        thickness: usize,
        color: [u8; 2],
    ) {
        draw_rect_outline_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            thickness,
            color,
        );
    }

    #[inline(always)]
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: [u8; 2]) {
        draw_line_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x0,
            y0,
            x1,
            y1,
            color,
        );
    }

    #[inline(always)]
    pub fn thick_line(
        &mut self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        thickness: usize,
        color: [u8; 2],
    ) {
        draw_thick_line_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x0,
            y0,
            x1,
            y1,
            thickness,
            color,
        );
    }

    #[inline(always)]
    pub fn quad(&mut self, corners: [(i32, i32); 4], thickness: usize, color: [u8; 2]) {
        draw_quad_outline_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            corners,
            thickness,
            color,
        );
    }

    #[inline(always)]
    pub fn disc(&mut self, cx: i32, cy: i32, radius: usize, color: [u8; 2]) {
        draw_filled_disc_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            cx,
            cy,
            radius,
            color,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn progress_bar(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        value: u32,
        max_value: u32,
        border_color: [u8; 2],
        fill_color: [u8; 2],
        track_color: [u8; 2],
    ) {
        draw_progress_bar_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            value,
            max_value,
            border_color,
            fill_color,
            track_color,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn stacked_bar(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        segments: &[BarSegment],
        total: u32,
        border_color: [u8; 2],
        track_color: [u8; 2],
    ) {
        draw_stacked_bar_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            segments,
            total,
            border_color,
            track_color,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn sparkline(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        samples: &[u32],
        head: usize,
        min_val: u32,
        max_val: u32,
        style: SparklineStyle,
    ) {
        draw_sparkline_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            samples,
            head,
            min_val,
            max_val,
            style,
        );
    }

    #[inline(always)]
    pub fn text(
        &mut self,
        x: usize,
        y: usize,
        text: &str,
        scale: usize,
        fg: [u8; 2],
        bg: Option<[u8; 2]>,
    ) {
        draw_text_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            text,
            scale,
            fg,
            bg,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn glyph_1bpp(
        &mut self,
        glyph: &[u8],
        glyph_w: usize,
        glyph_h: usize,
        dst_x: usize,
        dst_y: usize,
        scale: usize,
        fg: [u8; 2],
        bg: Option<[u8; 2]>,
    ) {
        blit_1bpp_glyph_rgb565(
            glyph,
            glyph_w,
            glyph_h,
            self.buf,
            self.stride,
            self.width,
            self.height,
            dst_x,
            dst_y,
            scale,
            fg,
            bg,
        );
    }

    #[inline(always)]
    pub fn blit_rect(
        &mut self,
        src: &[u8],
        src_stride: usize,
        dst_x: usize,
        dst_y: usize,
        w: usize,
        h: usize,
    ) {
        blit_rgb565_rect(
            src,
            src_stride,
            self.buf,
            self.stride,
            self.width,
            self.height,
            dst_x,
            dst_y,
            w,
            h,
        );
    }

    /// Compares `prev` (`prev_stride` bytes/row) against `self` via 32-bit word XOR and returns
    /// the exact tight dirty [`CanvasRect`], or `None` when identical.
    #[inline(always)]
    pub fn diff_rect(&self, prev: &[u8], prev_stride: usize) -> Option<CanvasRect> {
        diff_rect_rgb565(
            prev,
            prev_stride,
            self.buf,
            self.stride,
            self.width,
            self.height,
        )
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn bar_chart(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        buckets: &[u32],
        max_value: u32,
        style: BarChartStyle,
    ) {
        draw_bar_chart_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            buckets,
            max_value,
            style,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn bar_chart_u16(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        buckets: &[u16],
        max_value: u16,
        style: BarChartStyle,
    ) {
        draw_bar_chart_u16_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            buckets,
            max_value,
            style,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn multi_sparkline(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        series: &[SparklineSeries<'_>],
        min_val: u32,
        max_val: u32,
        style: MultiSparklineStyle,
    ) {
        draw_multi_sparkline_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            series,
            min_val,
            max_val,
            style,
        );
    }

    #[inline(always)]
    pub fn fill_rounded_rect(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        radius: usize,
        color: [u8; 2],
    ) {
        fill_rounded_rect_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            radius,
            color,
        );
    }

    #[inline(always)]
    pub fn rounded_rect(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        radius: usize,
        color: [u8; 2],
    ) {
        draw_rounded_rect_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            radius,
            color,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn blend_rounded_rect(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        radius: usize,
        color: [u8; 2],
        alpha: BlendAlpha,
    ) {
        blend_rounded_rect_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            radius,
            color,
            alpha,
            self.order,
        );
    }

    #[inline(always)]
    pub fn pill_badge(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        text: &str,
        style: PillBadgeStyle,
    ) -> (usize, usize) {
        draw_pill_badge_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            text,
            style,
        )
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn crosshair(
        &mut self,
        cx: i32,
        cy: i32,
        arm_len: usize,
        gap: usize,
        thickness: usize,
        center_dot: bool,
        color: [u8; 2],
    ) {
        draw_crosshair_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            cx,
            cy,
            arm_len,
            gap,
            thickness,
            center_dot,
            color,
        );
    }

    #[inline(always)]
    pub fn tag_overlay(&mut self, corners: [(i32, i32); 4], label: &str, style: TagOverlayStyle) {
        draw_tag_overlay_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            corners,
            label,
            style,
        );
    }

    #[inline(always)]
    pub fn threshold_r8(
        &mut self,
        src: &[u8],
        src_stride: usize,
        threshold: u8,
        mode: ThresholdMode,
    ) {
        r8_threshold_to_rgb565_band(
            src,
            src_stride,
            self.buf,
            self.stride,
            self.width,
            threshold,
            mode,
            0..self.height,
        );
    }

    #[inline(always)]
    pub fn crop_scale_rgb565(
        &mut self,
        src: &[u8],
        src_stride: usize,
        src_w: usize,
        src_h: usize,
        roi: CanvasRect,
    ) {
        crop_scale_rgb565_band(
            src,
            src_stride,
            src_w,
            src_h,
            roi,
            self.buf,
            self.stride,
            self.width,
            self.height,
            0..self.height,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn arrow(
        &mut self,
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        thickness: usize,
        head_len: usize,
        color: [u8; 2],
    ) {
        draw_arrow_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x0,
            y0,
            x1,
            y1,
            thickness,
            head_len,
            color,
        );
    }

    #[inline(always)]
    pub fn axes_2d(
        &mut self,
        origin: (i32, i32),
        x_tip: (i32, i32),
        y_tip: (i32, i32),
        z_tip: (i32, i32),
        style: Axes2dStyle,
    ) {
        draw_axes_2d_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            origin,
            x_tip,
            y_tip,
            z_tip,
            style,
        );
    }

    #[inline(always)]
    pub fn grid(&mut self, x: usize, y: usize, w: usize, h: usize, style: GridStyle) {
        draw_grid_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            style,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn kv_row(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        label: &str,
        value: &str,
        style: KvRowStyle,
    ) {
        draw_kv_row_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            label,
            value,
            style,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn meter_row(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        label: &str,
        value: u32,
        max_value: u32,
        value_text: &str,
        style: MeterRowStyle,
    ) {
        draw_meter_row_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            label,
            value,
            max_value,
            value_text,
            style,
        );
    }

    /// Draws a responsive rounded HUD card container and returns the inner content [`CanvasRect`].
    #[inline(always)]
    pub fn card_rect(
        &mut self,
        rect: CanvasRect,
        title: &str,
        status: Option<(&str, PillBadgeStyle)>,
        style: CardStyle,
    ) -> CanvasRect {
        draw_card_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            title,
            status,
            style,
        )
    }

    /// Draws a responsive rounded HUD card container and immediately returns a zero-copy clipped
    /// inner content [`Rgb565Canvas`] for 1-call dashboard composition.
    #[inline(always)]
    pub fn card(
        &mut self,
        rect: CanvasRect,
        title: &str,
        status: Option<(&str, PillBadgeStyle)>,
        style: CardStyle,
    ) -> Rgb565Canvas<'_> {
        let inner = self.card_rect(rect, title, status, style);
        self.sub_canvas(inner)
    }

    /// Renders an `R8` grayscale/thermal/motion plane into this canvas using a 256-entry
    /// host-order `RGB565` false-color colormap LUT (matching `self.order()`).
    #[inline(always)]
    pub fn colormap_r8(&mut self, src: &[u8], src_stride: usize, lut: &[u16; 256]) {
        match self.order {
            Rgb565Order::Le => r8_to_rgb565_le_colormap_band(
                src,
                src_stride,
                self.buf,
                self.stride,
                self.width,
                lut,
                0..self.height,
            ),
            Rgb565Order::Be => r8_to_rgb565_be_colormap_band(
                src,
                src_stride,
                self.buf,
                self.stride,
                self.width,
                lut,
                0..self.height,
            ),
        }
    }

    /// Transparent color-key `RGB565` sprite/icon blit at `(dst_x, dst_y)`, clipped cleanly to
    /// the canvas bounds. Source pixels equal to `key` leave the canvas untouched.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn blit_colorkey(
        &mut self,
        src: &[u8],
        src_stride: usize,
        dst_x: usize,
        dst_y: usize,
        w: usize,
        h: usize,
        key: [u8; 2],
    ) {
        blit_rgb565_colorkey_rect(
            src,
            src_stride,
            self.buf,
            self.stride,
            self.width,
            self.height,
            dst_x,
            dst_y,
            w,
            h,
            key,
        );
    }

    /// SWAR translucent (`25%` / `50%` / `75%`) `RGB565` sprite/icon blit at `(dst_x, dst_y)`
    /// with optional transparent `key`, automatically matching `self.order()` and clipping cleanly.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn blit_alpha(
        &mut self,
        src: &[u8],
        src_stride: usize,
        dst_x: usize,
        dst_y: usize,
        w: usize,
        h: usize,
        alpha: BlendAlpha,
        key: Option<[u8; 2]>,
    ) {
        blit_rgb565_alpha_rect(
            src,
            src_stride,
            self.buf,
            self.stride,
            self.width,
            self.height,
            dst_x,
            dst_y,
            w,
            h,
            alpha,
            self.order,
            key,
        );
    }

    /// Renders crisp scalable 7-segment / bold-block big-KPI digits (`'0'..='9'`, `'.'`, `'-'`,
    /// `'+'`, `'%'`, `'C'`, `'F'`, `'°'`, `':'`, `' '`) at `(x, y)` and returns `(width, height)`.
    #[inline(always)]
    pub fn big_digits(
        &mut self,
        x: usize,
        y: usize,
        text: &str,
        style: BigDigitStyle,
    ) -> (usize, usize) {
        draw_big_digits_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            text,
            style,
        )
    }

    /// True 8-bit Porter-Duff source-over composite of a straight-alpha `RGBA8888` sprite at
    /// `(dst_x, dst_y)`, automatically matching `self.order()` and clipping cleanly to canvas bounds.
    #[inline(always)]
    pub fn blit_rgba8888(
        &mut self,
        src: &[u8],
        src_stride: usize,
        dst_x: usize,
        dst_y: usize,
        w: usize,
        h: usize,
    ) {
        let x_end = dst_x.saturating_add(w).min(self.width);
        let y_end = dst_y.saturating_add(h).min(self.height);
        if dst_x >= x_end || dst_y >= y_end {
            return;
        }
        let copy_w = x_end - dst_x;
        let copy_h = y_end - dst_y;
        let dst_off = dst_y * self.stride + dst_x * 2;
        match self.order {
            Rgb565Order::Le => rgba8888_alpha_over_rgb565_le_band(
                src,
                src_stride,
                &mut self.buf[dst_off..],
                self.stride,
                copy_w,
                0..copy_h,
            ),
            Rgb565Order::Be => rgba8888_alpha_over_rgb565_be_band(
                src,
                src_stride,
                &mut self.buf[dst_off..],
                self.stride,
                copy_w,
                0..copy_h,
            ),
        }
    }

    /// Draws a pure-integer radial gauge (180° semicircle or 270° instrument arc) with track,
    /// active arc, optional warning/critical zones, optional needle, and optional center KPI readout.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    pub fn radial_gauge(
        &mut self,
        cx: i32,
        cy: i32,
        radius: usize,
        value: u32,
        max_value: u32,
        center_value: Option<&str>,
        caption: Option<&str>,
        style: RadialGaugeStyle,
    ) {
        draw_radial_gauge_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            cx,
            cy,
            radius,
            value,
            max_value,
            center_value,
            caption,
            style,
        );
    }

    /// Overlays live focus-peaking edge highlights onto this canvas from an `R8` luma plane
    /// wherever integer Sobel magnitude `((|Gx| + |Gy|) >> 2).min(255) >= threshold`.
    #[inline(always)]
    pub fn focus_peaking_r8(
        &mut self,
        luma: &[u8],
        luma_stride: usize,
        threshold: u8,
        highlight: [u8; 2],
    ) {
        focus_peaking_rgb565_band(
            luma,
            luma_stride,
            self.width,
            self.height,
            self.buf,
            self.stride,
            threshold,
            highlight,
            0..self.height,
        );
    }

    /// Draws a pure-integer IMU artificial-horizon / attitude indicator inside `rect` using
    /// `roll_cdeg` and `pitch_cdeg` in hundredths of a degree.
    #[inline(always)]
    pub fn horizon(
        &mut self,
        rect: CanvasRect,
        roll_cdeg: i32,
        pitch_cdeg: i32,
        style: HorizonStyle,
    ) {
        draw_horizon_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            roll_cdeg,
            pitch_cdeg,
            style,
        );
    }

    /// Draws a compact 2D scrolling compass / heading tape inside `rect` for `heading_cdeg`
    /// (`0..36000` hundredths of a degree).
    #[inline(always)]
    pub fn heading_tape(&mut self, rect: CanvasRect, heading_cdeg: i32, style: HeadingTapeStyle) {
        draw_heading_tape_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            heading_cdeg,
            style,
        );
    }

    /// Byte-swaps every pixel in this canvas between LE (`RGBP`) and BE (`RGBR`) in place via
    /// 32-bit SWAR and flips `self.order()` accordingly.
    #[inline(always)]
    pub fn swap_endian_in_place(&mut self) {
        rgb565_swap_endian_in_place_band(self.buf, self.stride, self.width, 0..self.height);
        self.order = match self.order {
            Rgb565Order::Le => Rgb565Order::Be,
            Rgb565Order::Be => Rgb565Order::Le,
        };
    }

    /// Renders a compact 16/32/64-bin luminance distribution histogram directly from a 256-bin
    /// `R8` histogram inside `rect` (with optional Otsu/threshold marker).
    #[inline(always)]
    pub fn draw_histogram_rgb565(
        &mut self,
        rect: CanvasRect,
        bins_256: &[u32; 256],
        style: HistogramStyle,
    ) {
        draw_histogram_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            bins_256,
            style,
        );
    }

    /// Renders a compact 2D scatter / target / bird's-eye plot widget inside `rect` with
    /// crosshair axes, fixed or auto-scaled ranges, optional trail, and colored point markers.
    #[inline(always)]
    pub fn draw_scatter_plot_rgb565(
        &mut self,
        rect: CanvasRect,
        points: &[ScatterPoint],
        style: ScatterPlotStyle,
    ) {
        draw_scatter_plot_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            points,
            style,
        );
    }

    /// Renders compact horizontal `AVG / P50 / P90 / P99 / MAX` latency distribution bars
    /// (strictly omitting `min`) inside `rect`, with optional deadline budget marker and
    /// right-aligned pure-integer readouts.
    #[inline(always)]
    pub fn draw_latency_bars_rgb565(
        &mut self,
        rect: CanvasRect,
        stats: LatencyStats,
        style: LatencyBarsStyle,
    ) {
        draw_latency_bars_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            stats,
            style,
        );
    }

    /// Renders [`FastCorner`] keypoint markers and [`FlowTrack`] optical-flow motion vectors
    /// directly onto this canvas (clipped strictly to canvas bounds).
    #[inline(always)]
    pub fn draw_corners_and_flow_rgb565(
        &mut self,
        corners: &[FastCorner],
        tracks: &[FlowTrack],
        style: CornerFlowStyle,
    ) {
        draw_corners_and_flow_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            corners,
            tracks,
            style,
        );
    }

    /// Renders [`Blob`] bounding boxes, Q4 centroid crosshairs, and optional area labels directly
    /// onto this canvas (clipped strictly to canvas bounds).
    #[inline(always)]
    pub fn draw_blobs_rgb565(&mut self, blobs: &[Blob], style: BlobOverlayStyle) {
        draw_blobs_rgb565(self.buf, self.stride, self.width, self.height, blobs, style);
    }

    /// Renders a rounded [`TouchButton`] toggle pill onto this canvas.
    #[inline(always)]
    pub fn draw_touch_button_rgb565(&mut self, button: &TouchButton<'_>, style: TouchButtonStyle) {
        draw_touch_button_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            button,
            style,
        );
    }

    /// Renders a zero-allocation horizontal rounded tab bar onto this canvas.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub fn draw_tab_bar_rgb565(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        labels: &[&str],
        active_idx: usize,
        style: TabBarStyle,
    ) {
        draw_tab_bar_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            x,
            y,
            w,
            h,
            labels,
            active_idx,
            style,
        );
    }

    /// Renders an interactive [`TouchSlider`] with active track fill, circular thumb knob, and
    /// optional label/value header onto this canvas.
    #[inline(always)]
    pub fn draw_touch_slider_rgb565(&mut self, slider: &TouchSlider<'_>, style: TouchSliderStyle) {
        draw_touch_slider_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            slider,
            style,
        );
    }

    /// Renders a sliding [`TouchToggle`] switch with optional left-aligned label onto this canvas.
    #[inline(always)]
    pub fn draw_touch_toggle_rgb565(&mut self, toggle: &TouchToggle<'_>, style: TouchToggleStyle) {
        draw_touch_toggle_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            toggle,
            style,
        );
    }

    /// Renders a 12-edge projected 3D AR wireframe cube (`verts[0..4]` base, `verts[4..8]` top,
    /// `0..4 → 4..8` pillars) directly onto this canvas, clipped cleanly to canvas bounds.
    #[inline(always)]
    pub fn draw_3d_wireframe_cube_rgb565(
        &mut self,
        verts: &[(i32, i32); 8],
        base_color: [u8; 2],
        top_color: [u8; 2],
        pillar_color: [u8; 2],
        thickness: usize,
    ) {
        draw_3d_wireframe_cube_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            verts,
            base_color,
            top_color,
            pillar_color,
            thickness,
        );
    }

    /// Renders a compact zero-allocation tag-ID + 6-DOF distance + yaw pill card near
    /// `(anchor_x, anchor_y)`, auto-clamping inside canvas bounds. Returns `(card_w, card_h)`.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub fn draw_tag_card_rgb565(
        &mut self,
        anchor_x: usize,
        anchor_y: usize,
        tag_id: u16,
        distance_mm: u32,
        yaw_deg: i16,
        style: TagCardStyle,
    ) -> (usize, usize) {
        draw_tag_card_rgb565(
            self.buf,
            self.stride,
            self.width,
            self.height,
            anchor_x,
            anchor_y,
            tag_id,
            distance_mm,
            yaw_deg,
            style,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scalar::YuvMatrix;
    use std::vec;

    #[test]
    fn yuyv_and_uyvy_luma_match_naive_oracle() {
        for width in [0, 1, 2, 3, 4, 5, 7, 8, 15, 63, 64, 172, 320] {
            let src: std::vec::Vec<u8> = (0..width * 2)
                .map(|i| ((i * 53 + 17) & 0xFF) as u8)
                .collect();
            let want_yuyv: std::vec::Vec<u8> = (0..width).map(|i| src[2 * i]).collect();
            let want_uyvy: std::vec::Vec<u8> = (0..width).map(|i| src[2 * i + 1]).collect();

            let mut got_yuyv = vec![0xAA; width];
            let mut got_uyvy = vec![0xAA; width];
            yuyv_to_luma_row(&src, &mut got_yuyv, width);
            uyvy_to_luma_row(&src, &mut got_uyvy, width);
            assert_eq!(got_yuyv, want_yuyv, "yuyv luma width={width}");
            assert_eq!(got_uyvy, want_uyvy, "uyvy luma width={width}");
        }
    }

    #[test]
    fn yuyv_and_uyvy_rgb565_match_bt601_full_oracle() {
        let m = YuvMatrix::BT601_FULL;

        // Verify BT.601 identity across full (y, u, v) extremes.
        for y in [0u8, 1, 16, 127, 128, 235, 254, 255] {
            for u in [0u8, 1, 64, 128, 192, 254, 255] {
                for v in [0u8, 1, 64, 128, 192, 254, 255] {
                    let [r, g, b] = m.rgb(y, u, v);
                    let want = pack_rgb565(r, g, b);
                    let (dr, dg, db) = bt601_chroma_deltas(u, v);
                    let got = bt601_rgb565_one(y, dr, dg, db);
                    assert_eq!(got, want, "y={y} u={u} v={v}");
                }
            }
        }

        for width in [0usize, 1, 2, 3, 4, 5, 7, 8, 15, 64, 172] {
            let src_len = width.div_ceil(2) * 4;
            let src: std::vec::Vec<u8> =
                (0..src_len).map(|i| ((i * 97 + 31) & 0xFF) as u8).collect();

            let mut want_yuyv_le = std::vec::Vec::with_capacity(width * 2);
            let mut want_yuyv_be = std::vec::Vec::with_capacity(width * 2);
            let mut want_uyvy_le = std::vec::Vec::with_capacity(width * 2);
            let mut want_uyvy_be = std::vec::Vec::with_capacity(width * 2);
            for i in 0..width {
                let base = (i / 2) * 4;
                let (y, u, v) = (src[base + (i & 1) * 2], src[base + 1], src[base + 3]);
                let [r, g, b] = m.rgb(y, u, v);
                let px = pack_rgb565(r, g, b);
                want_yuyv_le.extend_from_slice(&px.to_le_bytes());
                want_yuyv_be.extend_from_slice(&px.to_be_bytes());

                let (y2, u2, v2) = (src[base + (i & 1) * 2 + 1], src[base], src[base + 2]);
                let [r2, g2, b2] = m.rgb(y2, u2, v2);
                let px2 = pack_rgb565(r2, g2, b2);
                want_uyvy_le.extend_from_slice(&px2.to_le_bytes());
                want_uyvy_be.extend_from_slice(&px2.to_be_bytes());
            }

            let mut got = vec![0xEE; width * 2];
            yuyv_to_rgb565_le_row(&src, &mut got, width);
            assert_eq!(got, want_yuyv_le, "yuyv LE width={width}");
            yuyv_to_rgb565_be_row(&src, &mut got, width);
            assert_eq!(got, want_yuyv_be, "yuyv BE width={width}");
            uyvy_to_rgb565_le_row(&src, &mut got, width);
            assert_eq!(got, want_uyvy_le, "uyvy LE width={width}");
            uyvy_to_rgb565_be_row(&src, &mut got, width);
            assert_eq!(got, want_uyvy_be, "uyvy BE width={width}");
        }
    }

    #[test]
    fn gray8_to_rgb565_lut_and_endian_swap_match_oracle() {
        let mut lut = [0u16; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let v = i as u8;
            *slot = pack_rgb565(v, 255 - v, v.wrapping_mul(3));
        }
        let lut_swapped = swap_rgb565_lut(&lut);

        for width in [0usize, 1, 2, 3, 4, 5, 7, 8, 15, 64, 172] {
            let src: std::vec::Vec<u8> = (0..width).map(|i| ((i * 71 + 9) & 0xFF) as u8).collect();

            let mut want_gray_le = std::vec::Vec::with_capacity(width * 2);
            let mut want_gray_be = std::vec::Vec::with_capacity(width * 2);
            let mut want_lut_le = std::vec::Vec::with_capacity(width * 2);
            let mut want_lut_be = std::vec::Vec::with_capacity(width * 2);
            for &g in &src {
                let px = pack_rgb565(g, g, g);
                want_gray_le.extend_from_slice(&px.to_le_bytes());
                want_gray_be.extend_from_slice(&px.to_be_bytes());
                let lp = lut[g as usize];
                want_lut_le.extend_from_slice(&lp.to_le_bytes());
                want_lut_be.extend_from_slice(&lp.to_be_bytes());
            }

            let mut got = vec![0x55; width * 2];
            gray8_to_rgb565_le_row(&src, &mut got, width);
            assert_eq!(got, want_gray_le, "gray8 LE width={width}");
            gray8_to_rgb565_be_row(&src, &mut got, width);
            assert_eq!(got, want_gray_be, "gray8 BE width={width}");

            gray8_lut_rgb565_le_row(&src, &mut got, width, &lut);
            assert_eq!(got, want_lut_le, "lut LE width={width}");
            gray8_lut_rgb565_be_row(&src, &mut got, width, &lut);
            assert_eq!(got, want_lut_be, "lut BE width={width}");

            // Pre-swapped LUT through `_le_row` produces identical BE wire bytes.
            gray8_lut_rgb565_le_row(&src, &mut got, width, &lut_swapped);
            assert_eq!(got, want_lut_be, "pre-swapped lut width={width}");

            // Out-of-place and in-place RGB565 LE <-> BE swap.
            let mut swapped = vec![0x33; width * 2];
            rgb565_swap_endian_row(&want_lut_le, &mut swapped, width);
            assert_eq!(swapped, want_lut_be, "swap out-of-place width={width}");

            let mut roundtrip = want_lut_le.clone();
            rgb565_swap_endian_in_place(&mut roundtrip, width);
            assert_eq!(roundtrip, want_lut_be, "swap in-place -> BE width={width}");
            rgb565_swap_endian_in_place(&mut roundtrip, width);
            assert_eq!(roundtrip, want_lut_le, "swap in-place -> LE width={width}");
        }
    }

    #[test]
    fn mcu_band_helpers_match_whole_frame_when_split() {
        let w = 23usize;
        let h = 11usize;
        let yuv_stride = w.div_ceil(2) * 4 + 4;
        let luma_stride = w + 3;
        let rgb_stride = w * 2 + 6;
        let yuv: std::vec::Vec<u8> = (0..yuv_stride * h)
            .map(|i| ((i * 43 + 7) & 0xFF) as u8)
            .collect();
        let mut lut = [0u16; 256];
        for (i, s) in lut.iter_mut().enumerate() {
            *s = pack_rgb565(i as u8, (i * 2) as u8, 255 - i as u8);
        }

        let mut full_luma = vec![0xAA; luma_stride * h];
        yuyv_to_luma_band(&yuv, yuv_stride, &mut full_luma, luma_stride, w, 0..h);
        let mut split_luma = vec![0xAA; luma_stride * h];
        {
            let (b0, b1) = split_luma.split_at_mut(5 * luma_stride);
            yuyv_to_luma_band(&yuv, yuv_stride, b0, luma_stride, w, 0..5);
            yuyv_to_luma_band(&yuv, yuv_stride, b1, luma_stride, w, 5..h);
        }
        assert_eq!(split_luma, full_luma);

        let mut full_rgb = vec![0xBB; rgb_stride * h];
        uyvy_to_rgb565_be_band(&yuv, yuv_stride, &mut full_rgb, rgb_stride, w, 0..h);
        let mut split_rgb = vec![0xBB; rgb_stride * h];
        {
            let (b0, b1) = split_rgb.split_at_mut(4 * rgb_stride);
            uyvy_to_rgb565_be_band(&yuv, yuv_stride, b0, rgb_stride, w, 0..4);
            uyvy_to_rgb565_be_band(&yuv, yuv_stride, b1, rgb_stride, w, 4..h);
        }
        assert_eq!(split_rgb, full_rgb);

        let mut full_lut = vec![0xCC; rgb_stride * h];
        gray8_lut_rgb565_be_band(
            &full_luma,
            luma_stride,
            &mut full_lut,
            rgb_stride,
            w,
            &lut,
            0..h,
        );
        let mut split_lut = vec![0xCC; rgb_stride * h];
        {
            let (b0, b1) = split_lut.split_at_mut(6 * rgb_stride);
            gray8_lut_rgb565_be_band(&full_luma, luma_stride, b0, rgb_stride, w, &lut, 0..6);
            gray8_lut_rgb565_be_band(&full_luma, luma_stride, b1, rgb_stride, w, &lut, 6..h);
        }
        assert_eq!(split_lut, full_lut);

        let mut full_swap = vec![0xDD; rgb_stride * h];
        rgb565_swap_endian_band(&full_lut, rgb_stride, &mut full_swap, rgb_stride, w, 0..h);
        let mut split_swap = vec![0xDD; rgb_stride * h];
        {
            let (b0, b1) = split_swap.split_at_mut(3 * rgb_stride);
            rgb565_swap_endian_band(&full_lut, rgb_stride, b0, rgb_stride, w, 0..3);
            rgb565_swap_endian_band(&full_lut, rgb_stride, b1, rgb_stride, w, 3..h);
        }
        assert_eq!(split_swap, full_swap);
    }

    #[test]
    fn upscale_2x_and_4x_rows_and_split_bands_match_oracle() {
        for src_w in [0usize, 1, 2, 3, 4, 5, 7, 15, 64] {
            let r8: std::vec::Vec<u8> = (0..src_w).map(|i| ((i * 59 + 13) & 0xFF) as u8).collect();
            let rgb565: std::vec::Vec<u8> = (0..src_w * 2)
                .map(|i| ((i * 83 + 5) & 0xFF) as u8)
                .collect();

            // 2x & 4x R8 -> R8
            let mut got2 = vec![0xAA; src_w * 2];
            let mut got4 = vec![0xAA; src_w * 4];
            upscale2x_r8_row(&r8, &mut got2, src_w);
            upscale4x_r8_row(&r8, &mut got4, src_w);
            for i in 0..src_w {
                assert_eq!(&got2[i * 2..i * 2 + 2], &[r8[i]; 2]);
                assert_eq!(&got4[i * 4..i * 4 + 4], &[r8[i]; 4]);
            }

            // 2x & 4x R8 -> RGB565 LE & BE
            let mut g2_le = vec![0xBB; src_w * 4];
            let mut g2_be = vec![0xBB; src_w * 4];
            let mut g4_le = vec![0xBB; src_w * 8];
            let mut g4_be = vec![0xBB; src_w * 8];
            upscale2x_r8_to_rgb565_le_row(&r8, &mut g2_le, src_w);
            upscale2x_r8_to_rgb565_be_row(&r8, &mut g2_be, src_w);
            upscale4x_r8_to_rgb565_le_row(&r8, &mut g4_le, src_w);
            upscale4x_r8_to_rgb565_be_row(&r8, &mut g4_be, src_w);
            for i in 0..src_w {
                let px = pack_rgb565(r8[i], r8[i], r8[i]);
                let le = px.to_le_bytes();
                let be = px.to_be_bytes();
                assert_eq!(&g2_le[i * 4..i * 4 + 4], &[le[0], le[1], le[0], le[1]]);
                assert_eq!(&g2_be[i * 4..i * 4 + 4], &[be[0], be[1], be[0], be[1]]);
                assert_eq!(
                    &g4_le[i * 8..i * 8 + 8],
                    &[le[0], le[1], le[0], le[1], le[0], le[1], le[0], le[1]]
                );
                assert_eq!(
                    &g4_be[i * 8..i * 8 + 8],
                    &[be[0], be[1], be[0], be[1], be[0], be[1], be[0], be[1]]
                );
            }

            // 2x & 4x RGB565 -> RGB565
            let mut p2 = vec![0xCC; src_w * 4];
            let mut p4 = vec![0xCC; src_w * 8];
            upscale2x_rgb565_row(&rgb565, &mut p2, src_w);
            upscale4x_rgb565_row(&rgb565, &mut p4, src_w);
            for i in 0..src_w {
                let a = rgb565[i * 2];
                let b = rgb565[i * 2 + 1];
                assert_eq!(&p2[i * 4..i * 4 + 4], &[a, b, a, b]);
                assert_eq!(&p4[i * 8..i * 8 + 8], &[a, b, a, b, a, b, a, b]);
            }
        }

        // Band split at odd output rows (e.g., splitting a 4x upscale inside a repeated 4-row block!).
        let (sw, sh) = (11usize, 7usize);
        let s_stride = sw + 5;
        let d4_stride = sw * 8 + 4;
        let src: std::vec::Vec<u8> = (0..s_stride * sh).map(|i| (i * 31) as u8).collect();
        let out_h = sh * 4;
        let mut full = vec![0xDD; d4_stride * out_h];
        upscale4x_r8_to_rgb565_be_band(&src, s_stride, &mut full, d4_stride, sw, 0..out_h);
        let mut split = vec![0xDD; d4_stride * out_h];
        {
            // Split at y = 5 (mid-block of sy = 1) and y = 19 (mid-block of sy = 4).
            let (b0, rest) = split.split_at_mut(5 * d4_stride);
            let (b1, b2) = rest.split_at_mut(14 * d4_stride);
            upscale4x_r8_to_rgb565_be_band(&src, s_stride, b0, d4_stride, sw, 0..5);
            upscale4x_r8_to_rgb565_be_band(&src, s_stride, b1, d4_stride, sw, 5..19);
            upscale4x_r8_to_rgb565_be_band(&src, s_stride, b2, d4_stride, sw, 19..out_h);
        }
        assert_eq!(split, full);
    }

    #[test]
    fn rotate90_cw_and_270_ccw_rgb565_match_oracle_and_invert() {
        for (w, h) in [(1usize, 1usize), (7, 9), (8, 8), (17, 25), (32, 24)] {
            let src_stride = w * 2 + 6;
            let dst_stride = h * 2 + 4;
            let mut src = vec![0xAA; src_stride * h];
            for sy in 0..h {
                for sx in 0..w {
                    let px = (((sy * 31 + sx) & 0xFFFF) as u16).to_le_bytes();
                    src[sy * src_stride + sx * 2] = px[0];
                    src[sy * src_stride + sx * 2 + 1] = px[1];
                }
            }

            let mut cw = vec![0xBB; dst_stride * w];
            let mut ccw = vec![0xBB; dst_stride * w];
            rotate90_cw_rgb565(&src, w, h, src_stride, &mut cw, dst_stride);
            rotate270_ccw_rgb565(&src, w, h, src_stride, &mut ccw, dst_stride);

            // Check exact coordinate mapping against naive oracle.
            for sy in 0..h {
                for sx in 0..w {
                    let s_off = sy * src_stride + sx * 2;
                    let want = &src[s_off..s_off + 2];

                    let (dx_cw, dy_cw) = (h - 1 - sy, sx);
                    let cw_off = dy_cw * dst_stride + dx_cw * 2;
                    assert_eq!(&cw[cw_off..cw_off + 2], want, "CW ({w}x{h}) at ({sx},{sy})");

                    let (dx_ccw, dy_ccw) = (sy, w - 1 - sx);
                    let ccw_off = dy_ccw * dst_stride + dx_ccw * 2;
                    assert_eq!(
                        &ccw[ccw_off..ccw_off + 2],
                        want,
                        "CCW ({w}x{h}) at ({sx},{sy})"
                    );
                }
            }

            // CW followed by CCW restores original image exactly.
            let mut roundtrip = vec![0xCC; src_stride * h];
            rotate270_ccw_rgb565(&cw, h, w, dst_stride, &mut roundtrip, src_stride);
            for sy in 0..h {
                assert_eq!(
                    &roundtrip[sy * src_stride..sy * src_stride + w * 2],
                    &src[sy * src_stride..sy * src_stride + w * 2]
                );
            }

            // Multi-band split parity (split output rows at non-8-multiple boundary).
            if w >= 5 {
                let mid = w / 2 + 1;
                let mut cw_split = vec![0xBB; dst_stride * w];
                let mut ccw_split = vec![0xBB; dst_stride * w];
                {
                    let (b0, b1) = cw_split.split_at_mut(mid * dst_stride);
                    rotate90_cw_rgb565_band(&src, w, h, src_stride, b0, dst_stride, 0..mid);
                    rotate90_cw_rgb565_band(&src, w, h, src_stride, b1, dst_stride, mid..w);
                }
                {
                    let (b0, b1) = ccw_split.split_at_mut(mid * dst_stride);
                    rotate270_ccw_rgb565_band(&src, w, h, src_stride, b0, dst_stride, 0..mid);
                    rotate270_ccw_rgb565_band(&src, w, h, src_stride, b1, dst_stride, mid..w);
                }
                assert_eq!(cw_split, cw);
                assert_eq!(ccw_split, ccw);
            }
        }
    }

    #[test]
    fn rgb888_and_rgba8888_to_rgb565_match_oracle() {
        for width in [0usize, 1, 2, 3, 4, 5, 7, 15, 64, 172] {
            let rgb888: std::vec::Vec<u8> = (0..width * 3)
                .map(|i| ((i * 73 + 11) & 0xFF) as u8)
                .collect();
            let mut rgba8888 = std::vec::Vec::with_capacity(width * 4);
            let mut want_le = std::vec::Vec::with_capacity(width * 2);
            let mut want_be = std::vec::Vec::with_capacity(width * 2);
            for i in 0..width {
                let (r, g, b) = (rgb888[i * 3], rgb888[i * 3 + 1], rgb888[i * 3 + 2]);
                rgba8888.extend_from_slice(&[r, g, b, (i * 19) as u8]);
                let px = pack_rgb565(r, g, b);
                want_le.extend_from_slice(&px.to_le_bytes());
                want_be.extend_from_slice(&px.to_be_bytes());
            }

            let mut got = vec![0xEE; width * 2];
            rgb888_to_rgb565_le_row(&rgb888, &mut got, width);
            assert_eq!(got, want_le, "rgb888 LE width={width}");
            rgb888_to_rgb565_be_row(&rgb888, &mut got, width);
            assert_eq!(got, want_be, "rgb888 BE width={width}");
            rgba8888_to_rgb565_le_row(&rgba8888, &mut got, width);
            assert_eq!(got, want_le, "rgba8888 LE width={width}");
            rgba8888_to_rgb565_be_row(&rgba8888, &mut got, width);
            assert_eq!(got, want_be, "rgba8888 BE width={width}");
        }
    }

    #[test]
    fn rgb565_2d_fill_lines_outline_and_blit_match_naive_oracle() {
        let fg = rgb565_le(248, 128, 32);
        let fg_be = rgb565_be(248, 128, 32);
        assert_eq!(fg[0], fg_be[1]);
        assert_eq!(fg[1], fg_be[0]);
        let bg = rgb565_le(16, 32, 64);

        for (fb_w, fb_h, pad) in [(32usize, 24usize, 0usize), (35, 21, 6)] {
            let stride = fb_w * 2 + pad;

            // 1. fill_rect_rgb565: even/odd x, widths 0..9, full-screen fast path, and edge clipping.
            for (x, y, w, h) in [
                (0, 0, fb_w, fb_h),
                (0, 0, 0, 5),
                (1, 2, 1, 3),
                (1, 3, 7, 5),
                (2, 4, 11, 6),
                (fb_w - 3, fb_h - 2, 10, 10),
                (fb_w + 5, 0, 4, 4),
            ] {
                let mut got = vec![0xAA; stride * fb_h];
                let mut want = got.clone();
                fill_rect_rgb565(&mut got, stride, fb_w, fb_h, x, y, w, h, fg);
                for py in y..y.saturating_add(h).min(fb_h) {
                    for px in x..x.saturating_add(w).min(fb_w) {
                        want[py * stride + px * 2] = fg[0];
                        want[py * stride + px * 2 + 1] = fg[1];
                    }
                }
                assert_eq!(
                    got, want,
                    "fill_rect {fb_w}x{fb_h} pad={pad} ({x},{y},{w},{h})"
                );
            }

            // 2. draw_hline_rgb565 & draw_vline_rgb565
            let mut got = vec![0x55; stride * fb_h];
            let mut want = got.clone();
            for (x, y, len) in [(0, 0, fb_w), (3, 5, 9), (fb_w - 2, 7, 10), (1, fb_h, 5)] {
                draw_hline_rgb565(&mut got, stride, fb_w, fb_h, x, y, len, fg);
                if y < fb_h {
                    for px in x..x.saturating_add(len).min(fb_w) {
                        want[y * stride + px * 2] = fg[0];
                        want[y * stride + px * 2 + 1] = fg[1];
                    }
                }
            }
            for (x, y, len) in [
                (0, 0, fb_h),
                (5, 3, 7),
                (fb_w - 1, fb_h - 3, 10),
                (fb_w, 0, 5),
            ] {
                draw_vline_rgb565(&mut got, stride, fb_w, fb_h, x, y, len, bg);
                if x < fb_w {
                    for py in y..y.saturating_add(len).min(fb_h) {
                        want[py * stride + x * 2] = bg[0];
                        want[py * stride + x * 2 + 1] = bg[1];
                    }
                }
            }
            assert_eq!(got, want, "hline/vline {fb_w}x{fb_h} pad={pad}");

            // 3. draw_rect_outline_rgb565 (thickness 0, 1, 2, degenerate >= w/2, clipped)
            for (x, y, w, h, t) in [
                (2, 3, 12, 9, 1),
                (3, 2, 13, 10, 2),
                (5, 5, 4, 4, 3),
                (fb_w - 4, fb_h - 4, 10, 10, 2),
                (1, 1, 8, 8, 0),
            ] {
                let mut got = vec![0x33; stride * fb_h];
                let mut want = got.clone();
                draw_rect_outline_rgb565(&mut got, stride, fb_w, fb_h, x, y, w, h, t, fg_be);
                if t > 0 && w > 0 && h > 0 {
                    for py in y..y.saturating_add(h).min(fb_h) {
                        for px in x..x.saturating_add(w).min(fb_w) {
                            let on_edge =
                                px < x + t || px + t >= x + w || py < y + t || py + t >= y + h;
                            if on_edge {
                                want[py * stride + px * 2] = fg_be[0];
                                want[py * stride + px * 2 + 1] = fg_be[1];
                            }
                        }
                    }
                }
                assert_eq!(got, want, "outline ({x},{y},{w},{h}) t={t}");
            }

            // 4. blit_rgb565_rect (full-width fast path, padded src, clipped right/bottom)
            for (sw, sh, src_pad, dx, dy) in [
                (fb_w, fb_h, pad, 0, 0),
                (11, 7, 4, 5, 3),
                (10, 9, 2, fb_w - 4, fb_h - 3),
            ] {
                let src_stride = sw * 2 + src_pad;
                let src: std::vec::Vec<u8> = (0..src_stride * sh)
                    .map(|i| ((i * 37 + 13) & 0xFF) as u8)
                    .collect();
                let mut got = vec![0xCC; stride * fb_h];
                let mut want = got.clone();
                blit_rgb565_rect(
                    &src, src_stride, &mut got, stride, fb_w, fb_h, dx, dy, sw, sh,
                );
                for ry in 0..sh {
                    let py = dy + ry;
                    if py >= fb_h {
                        break;
                    }
                    for rx in 0..sw {
                        let px = dx + rx;
                        if px >= fb_w {
                            break;
                        }
                        want[py * stride + px * 2] = src[ry * src_stride + rx * 2];
                        want[py * stride + px * 2 + 1] = src[ry * src_stride + rx * 2 + 1];
                    }
                }
                assert_eq!(got, want, "blit_rect {sw}x{sh} -> ({dx},{dy})");
            }
        }
    }

    #[test]
    fn blit_1bpp_glyph_rgb565_matches_naive_oracle_all_scales_and_clipping() {
        let fg = rgb565_le(255, 255, 0);
        let bg = rgb565_le(0, 0, 128);

        // Test 5x7, 8x8, and 12x6 glyphs (multi-byte rows & non-byte-multiple widths).
        let glyphs: &[(usize, usize, &[u8])] = &[
            (5, 7, &[0x70, 0x88, 0x88, 0xF8, 0x88, 0x88, 0x88]),
            (8, 8, &[0x3C, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x3C, 0x00]),
            (
                12,
                6,
                &[
                    0xAA, 0xF0, 0x55, 0x00, 0xFF, 0xF0, 0x00, 0x00, 0x81, 0x90, 0xC3, 0x60,
                ],
            ),
        ];

        let (fb_w, fb_h, stride) = (45usize, 37usize, 96usize);

        for &(gw, gh, bitmap) in glyphs {
            let g_stride = gw.div_ceil(8);
            for scale in [0usize, 1, 2, 3, 4, 5] {
                for &(dx, dy) in &[(0usize, 0usize), (3, 2), (fb_w - 5, fb_h - 4), (fb_w, 0)] {
                    for bg_opt in [Some(bg), None] {
                        let mut got = vec![0x42; stride * fb_h];
                        let mut want = got.clone();
                        blit_1bpp_glyph_rgb565(
                            bitmap, gw, gh, &mut got, stride, fb_w, fb_h, dx, dy, scale, fg, bg_opt,
                        );
                        if scale > 0 {
                            for gy in 0..gh {
                                for gx in 0..gw {
                                    let bit = (bitmap[gy * g_stride + (gx >> 3)]
                                        & (0x80 >> (gx & 7)))
                                        != 0;
                                    let px_opt = if bit { Some(fg) } else { bg_opt };
                                    if let Some(px) = px_opt {
                                        for sy in 0..scale {
                                            let py = dy + gy * scale + sy;
                                            if py >= fb_h {
                                                continue;
                                            }
                                            for sx in 0..scale {
                                                let px_x = dx + gx * scale + sx;
                                                if px_x >= fb_w {
                                                    continue;
                                                }
                                                want[py * stride + px_x * 2] = px[0];
                                                want[py * stride + px_x * 2 + 1] = px[1];
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        assert_eq!(
                            got, want,
                            "glyph {gw}x{gh} scale={scale} at ({dx},{dy}) bg={bg_opt:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn draw_line_thick_line_quad_disc_and_progress_bar_match_oracle() {
        let fg = rgb565_le(0, 252, 0);
        let border = rgb565_be(248, 252, 248);
        let track = rgb565_be(32, 32, 32);
        let (fb_w, fb_h, stride) = (41usize, 33usize, 88usize);

        // 1. draw_line_rgb565: endpoints, symmetry, axis-aligned, and extreme off-screen clipping.
        let mut fb = vec![0x00; stride * fb_h];
        // Completely off-screen lines -> no pixels touched.
        draw_line_rgb565(&mut fb, stride, fb_w, fb_h, -50, -10, -1, 100, fg);
        draw_line_rgb565(&mut fb, stride, fb_w, fb_h, 0, -5, 100, -5, fg);
        draw_line_rgb565(
            &mut fb,
            stride,
            fb_w,
            fb_h,
            i32::MIN / 2,
            -100,
            i32::MAX / 2,
            -50,
            fg,
        );
        assert!(fb.iter().all(|&b| b == 0));

        // Diagonal clipped from negative coordinates through framebuffer center.
        draw_line_rgb565(&mut fb, stride, fb_w, fb_h, -10, -10, 60, 60, fg);
        for i in 0..fb_h {
            assert_eq!(&fb[i * stride + i * 2..i * stride + i * 2 + 2], &fg);
        }

        // All 8 octants + thick lines (1..=5) never panic and touch both endpoints.
        for t in 0usize..=5 {
            let mut buf = vec![0u8; stride * fb_h];
            for &(x0, y0, x1, y1) in &[
                (2, 2, 38, 12),
                (38, 12, 2, 2),
                (5, 3, 14, 30),
                (14, 30, 5, 3),
                (4, 16, 36, 16),
                (20, 4, 20, 29),
                (-8, 10, 48, 22),
            ] {
                draw_thick_line_rgb565(&mut buf, stride, fb_w, fb_h, x0, y0, x1, y1, t, fg);
            }
            if t == 0 {
                assert!(buf.iter().all(|&b| b == 0));
            } else {
                // Both endpoints of interior diagonal (2,2)-(38,12) are drawn.
                assert_eq!(&buf[2 * stride + 2 * 2..2 * stride + 2 * 2 + 2], &fg);
                assert_eq!(&buf[12 * stride + 38 * 2..12 * stride + 38 * 2 + 2], &fg);
            }
        }

        // 2. draw_quad_outline_rgb565: rotated diamond partially off-screen.
        let mut qbuf = vec![0u8; stride * fb_h];
        let corners = [(20, -4), (44, 16), (20, 36), (-4, 16)];
        draw_quad_outline_rgb565(&mut qbuf, stride, fb_w, fb_h, corners, 2, fg);
        assert!(qbuf.iter().any(|&b| b != 0));
        // Center of diamond must remain untouched.
        assert_eq!(
            &qbuf[16 * stride + 20 * 2..16 * stride + 20 * 2 + 2],
            &[0, 0]
        );

        // 3. draw_filled_disc_rgb565: exact dx^2 + dy^2 <= r^2 oracle (interior & clipped).
        for &(cx, cy, r) in &[
            (20i32, 16i32, 0usize),
            (20, 16, 1),
            (19, 15, 7),
            (2, 2, 6),
            (40, 32, 5),
            (-10, -10, 3),
        ] {
            let mut got = vec![0x55; stride * fb_h];
            let mut want = got.clone();
            draw_filled_disc_rgb565(&mut got, stride, fb_w, fb_h, cx, cy, r, fg);
            let r2 = (r as i64) * (r as i64);
            for y in 0..fb_h {
                for x in 0..fb_w {
                    let dx = x as i64 - cx as i64;
                    let dy = y as i64 - cy as i64;
                    if dx * dx + dy * dy <= r2 {
                        want[y * stride + x * 2] = fg[0];
                        want[y * stride + x * 2 + 1] = fg[1];
                    }
                }
            }
            assert_eq!(got, want, "disc ({cx},{cy}) r={r}");
        }

        // 4. draw_progress_bar_rgb565: 0%, 50%, 100%, >100% clamp, max=0.
        for &(val, max_v, want_fill_w) in &[
            (0u32, 100u32, 0usize),
            (50, 100, 10),
            (100, 100, 20),
            (250, 100, 20),
            (10, 0, 0),
        ] {
            let mut got = vec![0x11; stride * fb_h];
            draw_progress_bar_rgb565(
                &mut got, stride, fb_w, fb_h, 5, 6, 22, 8, val, max_v, border, fg, track,
            );
            for y in 6..14 {
                for x in 5..27 {
                    let px = &got[y * stride + x * 2..y * stride + x * 2 + 2];
                    if y == 6 || y == 13 || x == 5 || x == 26 {
                        assert_eq!(px, &border, "border ({x},{y})");
                    } else if x < 6 + want_fill_w {
                        assert_eq!(px, &fg, "fill ({x},{y}) val={val}");
                    } else {
                        assert_eq!(px, &track, "track ({x},{y}) val={val}");
                    }
                }
            }
        }
    }

    #[test]
    fn box4_luma_row_and_split_band_match_naive_oracle() {
        for dst_w in [0usize, 1, 2, 3, 4, 5, 7, 8, 15, 16, 17, 65] {
            let src_w = dst_w * 4;
            let rows_v: [std::vec::Vec<u8>; 4] = core::array::from_fn(|r| {
                (0..src_w)
                    .map(|x| ((r * 71 + x * 37 + 13) & 0xFF) as u8)
                    .collect()
            });
            let want: std::vec::Vec<u8> = (0..dst_w)
                .map(|x| {
                    let mut s = 0u32;
                    for row in &rows_v {
                        for dx in 0..4 {
                            s += row[x * 4 + dx] as u32;
                        }
                    }
                    ((s + 8) >> 4) as u8
                })
                .collect();
            let mut got = vec![0xCC; dst_w];
            box4_luma_row(
                [&rows_v[0], &rows_v[1], &rows_v[2], &rows_v[3]],
                &mut got,
                dst_w,
            );
            assert_eq!(got, want, "box4_luma_row dst_w={dst_w}");
        }

        // Rounding extremes: 0, 7 -> 0, 8 -> 1, 255 -> 255.
        let r0 = [0, 0, 0, 0, 7, 0, 0, 0, 8, 0, 0, 0, 255, 255, 255, 255];
        let r1 = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255];
        let mut got = [0u8; 4];
        box4_luma_row([&r0, &r1, &r1, &r1], &mut got, 4);
        assert_eq!(got, [0, 0, 1, 255]);

        // Multi-band split_at_mut parity with padded strides.
        let (dst_w, dst_h) = (19usize, 11usize);
        let (src_w, src_h) = (dst_w * 4, dst_h * 4);
        let src_stride = src_w + 9;
        let dst_stride = dst_w + 5;
        let mut src = vec![0xAA; src_stride * src_h];
        for y in 0..src_h {
            for x in 0..src_w {
                src[y * src_stride + x] = ((y * 29 + x * 43 + 7) & 0xFF) as u8;
            }
        }
        let mut full = vec![0xDD; dst_stride * dst_h];
        box4_luma_band(&src, src_stride, &mut full, dst_stride, dst_w, 0..dst_h);

        let mut split = vec![0xDD; dst_stride * dst_h];
        let (b0, rest) = split.split_at_mut(3 * dst_stride);
        let (b1, b2) = rest.split_at_mut(4 * dst_stride);
        box4_luma_band(&src, src_stride, b0, dst_stride, dst_w, 0..3);
        box4_luma_band(&src, src_stride, b1, dst_stride, dst_w, 3..7);
        box4_luma_band(&src, src_stride, b2, dst_stride, dst_w, 7..dst_h);
        assert_eq!(split, full);
    }

    #[test]
    fn box2_rgb565_le_and_be_match_per_channel_oracle_and_split_bands() {
        fn oracle_px(t0: u16, t1: u16, b0: u16, b1: u16) -> u16 {
            let avg_ch = |shift: u32, mask: u16| -> u16 {
                let v0 = (((t0 >> shift) & mask) + ((b0 >> shift) & mask)) >> 1;
                let v1 = (((t1 >> shift) & mask) + ((b1 >> shift) & mask)) >> 1;
                ((v0 + v1 + 1) >> 1) << shift
            };
            avg_ch(11, 0x1F) | avg_ch(5, 0x3F) | avg_ch(0, 0x1F)
        }

        // Channel-isolation & lossless uniform-color spot checks (no carry/borrow between R/G/B).
        for &c in &[0x0000u16, 0xF800, 0x07E0, 0x001F, 0xFFFF, 0xA55A, 0x5AA5] {
            assert_eq!(box2_rgb565_one(c, c, c, c), c);
            assert_eq!(box2_rgb565_one(c, 0, 0, c), oracle_px(c, 0, 0, c));
            assert_eq!(box2_rgb565_one(c, 0xFFFF, 0, c), oracle_px(c, 0xFFFF, 0, c));
        }

        for dst_w in [0usize, 1, 2, 3, 4, 5, 7, 8, 15, 16, 17, 65] {
            let top_u16: std::vec::Vec<u16> = (0..dst_w * 2)
                .map(|i| ((i * 2579 + 131) & 0xFFFF) as u16)
                .collect();
            let bot_u16: std::vec::Vec<u16> = (0..dst_w * 2)
                .map(|i| ((i * 4093 + 911) & 0xFFFF) as u16)
                .collect();
            let mut top_le = std::vec::Vec::with_capacity(dst_w * 4);
            let mut bot_le = std::vec::Vec::with_capacity(dst_w * 4);
            let mut top_be = std::vec::Vec::with_capacity(dst_w * 4);
            let mut bot_be = std::vec::Vec::with_capacity(dst_w * 4);
            for (&t, &b) in top_u16.iter().zip(&bot_u16) {
                top_le.extend_from_slice(&t.to_le_bytes());
                bot_le.extend_from_slice(&b.to_le_bytes());
                top_be.extend_from_slice(&t.to_be_bytes());
                bot_be.extend_from_slice(&b.to_be_bytes());
            }
            let mut want_le = std::vec::Vec::with_capacity(dst_w * 2);
            let mut want_be = std::vec::Vec::with_capacity(dst_w * 2);
            for x in 0..dst_w {
                let px = oracle_px(
                    top_u16[2 * x],
                    top_u16[2 * x + 1],
                    bot_u16[2 * x],
                    bot_u16[2 * x + 1],
                );
                want_le.extend_from_slice(&px.to_le_bytes());
                want_be.extend_from_slice(&px.to_be_bytes());
            }

            let mut got_le = vec![0xEE; dst_w * 2];
            let mut got_be = vec![0xEE; dst_w * 2];
            box2_rgb565_le_row(&top_le, &bot_le, &mut got_le, dst_w);
            box2_rgb565_be_row(&top_be, &bot_be, &mut got_be, dst_w);
            assert_eq!(got_le, want_le, "box2_rgb565_le_row dst_w={dst_w}");
            assert_eq!(got_be, want_be, "box2_rgb565_be_row dst_w={dst_w}");
        }

        // Band split parity with padded strides.
        let (dst_w, dst_h) = (17usize, 13usize);
        let src_stride = dst_w * 4 + 6;
        let dst_stride = dst_w * 2 + 4;
        let src: std::vec::Vec<u8> = (0..src_stride * (dst_h * 2))
            .map(|i| ((i * 53 + 17) & 0xFF) as u8)
            .collect();

        for is_be in [false, true] {
            let f = if is_be {
                box2_rgb565_be_band
            } else {
                box2_rgb565_le_band
            };
            let mut full = vec![0xCC; dst_stride * dst_h];
            f(&src, src_stride, &mut full, dst_stride, dst_w, 0..dst_h);

            let mut split = vec![0xCC; dst_stride * dst_h];
            let (b0, rest) = split.split_at_mut(4 * dst_stride);
            let (b1, b2) = rest.split_at_mut(5 * dst_stride);
            f(&src, src_stride, b0, dst_stride, dst_w, 0..4);
            f(&src, src_stride, b1, dst_stride, dst_w, 4..9);
            f(&src, src_stride, b2, dst_stride, dst_w, 9..dst_h);
            assert_eq!(split, full, "box2_rgb565 band be={is_be}");
        }
    }

    #[test]
    fn font_8x8_measure_and_draw_text_rgb565_match_glyph_oracle() {
        // Table size is strictly 768 bytes (96 glyphs * 8 bytes).
        assert_eq!(core::mem::size_of_val(&FONT_8X8_ASCII), 768);
        // Space is blank; every printable non-space glyph 0x21..=0x7F has at least one lit pixel.
        assert_eq!(*glyph_8x8(b' '), [0u8; 8]);
        for ch in 0x21u8..=0x7Fu8 {
            assert!(
                glyph_8x8(ch).iter().any(|&row| row != 0),
                "empty glyph for 0x{ch:02x}"
            );
        }
        // Control & non-ASCII map to the 0x7F replacement box glyph.
        assert_eq!(glyph_8x8(0x00), &FONT_8X8_ASCII[95]);
        assert_eq!(glyph_8x8(0xFF), &FONT_8X8_ASCII[95]);

        // measure_text_px
        assert_eq!(measure_text_px("", 2), (0, 0));
        assert_eq!(measure_text_px("FPS: 60", 0), (0, 0));
        assert_eq!(measure_text_px("FPS: 60", 1), (56, 8));
        assert_eq!(measure_text_px("FPS: 60", 2), (112, 16));
        assert_eq!(measure_text_px("FPS: 60\r\nHEAP: 98%", 2), (144, 32));
        // Multi-byte UTF-8 counts as 1 glyph cell (rendered as replacement box).
        assert_eq!(measure_text_px("AµB", 1), (24, 8));

        // draw_text_rgb565 matches per-glyph blit_1bpp_glyph_rgb565 across scales, multiline, and clipping.
        let fg = rgb565_le(255, 255, 255);
        let bg = rgb565_le(0, 32, 64);
        let (fb_w, fb_h, stride) = (100usize, 50usize, 208usize);
        let sample = "FPS:60\r\nOK µ!";

        for scale in [1usize, 2, 3, 4] {
            for bg_opt in [Some(bg), None] {
                let mut got = vec![0x22; stride * fb_h];
                let mut want = got.clone();
                draw_text_rgb565(
                    &mut got, stride, fb_w, fb_h, 4, 3, sample, scale, fg, bg_opt,
                );
                let cell = 8 * scale;
                let mut cx = 4usize;
                let mut cy = 3usize;
                for ch in sample.chars() {
                    if ch == '\n' {
                        cx = 4;
                        cy += cell;
                        continue;
                    }
                    if ch == '\r' {
                        continue;
                    }
                    let g = glyph_8x8(if ch.is_ascii() { ch as u8 } else { 0x7F });
                    blit_1bpp_glyph_rgb565(
                        g, 8, 8, &mut want, stride, fb_w, fb_h, cx, cy, scale, fg, bg_opt,
                    );
                    cx += cell;
                }
                assert_eq!(got, want, "draw_text scale={scale} bg={bg_opt:?}");
            }
        }
    }

    #[test]
    fn blit_scale_rgb565_and_r8_match_dda_oracle_and_split_bands() {
        // Test upscaling (triggers row-duplication fast path), downscaling, 1:1, and odd ratios.
        for &(sw, sh, dw, dh) in &[
            (1usize, 1usize, 5usize, 5usize),
            (13, 9, 13, 9),
            (17, 11, 29, 23), // upscale (1.71x, 2.09x) -> hits row duplication!
            (37, 25, 19, 13), // downscale (0.51x, 0.52x)
            (64, 48, 80, 60), // 1.25x (640x480 -> 800x600 ratio)
            (64, 48, 17, 13), // small display aspect ratio
        ] {
            let src_rgb_stride = sw * 2 + 6;
            let src_r8_stride = sw + 5;
            let dst_stride = dw * 2 + 4;
            let src_rgb: std::vec::Vec<u8> = (0..src_rgb_stride * sh)
                .map(|i| ((i * 53 + 17) & 0xFF) as u8)
                .collect();
            let src_r8: std::vec::Vec<u8> = (0..src_r8_stride * sh)
                .map(|i| ((i * 71 + 13) & 0xFF) as u8)
                .collect();

            let (x_init, x_step) = dda_q16_params(sw, dw);
            let (y_init, y_step) = dda_q16_params(sh, dh);

            // Naive pixel-by-pixel DDA oracle.
            let mut want_rgb = vec![0xDD; dst_stride * dh];
            let mut want_r8_le = vec![0xDD; dst_stride * dh];
            let mut want_r8_be = vec![0xDD; dst_stride * dh];
            for dy in 0..dh {
                let sy = ((y_init + (dy as u32) * y_step) >> 16) as usize;
                for dx in 0..dw {
                    let sx = ((x_init + (dx as u32) * x_step) >> 16) as usize;
                    let d_off = dy * dst_stride + dx * 2;
                    let s_off = sy * src_rgb_stride + sx * 2;
                    want_rgb[d_off] = src_rgb[s_off];
                    want_rgb[d_off + 1] = src_rgb[s_off + 1];

                    let g = src_r8[sy * src_r8_stride + sx];
                    let px = pack_rgb565(g, g, g);
                    want_r8_le[d_off..d_off + 2].copy_from_slice(&px.to_le_bytes());
                    want_r8_be[d_off..d_off + 2].copy_from_slice(&px.to_be_bytes());
                }
            }

            let mut got_rgb = vec![0xDD; dst_stride * dh];
            let mut got_le = vec![0xDD; dst_stride * dh];
            let mut got_be = vec![0xDD; dst_stride * dh];
            blit_scale_rgb565_band(
                &src_rgb,
                src_rgb_stride,
                sw,
                sh,
                &mut got_rgb,
                dst_stride,
                dw,
                dh,
                0..dh,
            );
            blit_scale_r8_to_rgb565_le_band(
                &src_r8,
                src_r8_stride,
                sw,
                sh,
                &mut got_le,
                dst_stride,
                dw,
                dh,
                0..dh,
            );
            blit_scale_r8_to_rgb565_be_band(
                &src_r8,
                src_r8_stride,
                sw,
                sh,
                &mut got_be,
                dst_stride,
                dw,
                dh,
                0..dh,
            );
            assert_eq!(got_rgb, want_rgb, "scale rgb565 {sw}x{sh}->{dw}x{dh}");
            assert_eq!(got_le, want_r8_le, "scale r8 LE {sw}x{sh}->{dw}x{dh}");
            assert_eq!(got_be, want_r8_be, "scale r8 BE {sw}x{sh}->{dw}x{dh}");

            // Multi-band split parity (split right through duplicated rows!).
            if dh >= 6 {
                let s1 = 2usize;
                let s2 = dh / 2 + 1;
                let mut sp_rgb = vec![0xDD; dst_stride * dh];
                let mut sp_le = vec![0xDD; dst_stride * dh];
                let mut sp_be = vec![0xDD; dst_stride * dh];
                {
                    let (b0, r) = sp_rgb.split_at_mut(s1 * dst_stride);
                    let (b1, b2) = r.split_at_mut((s2 - s1) * dst_stride);
                    blit_scale_rgb565_band(
                        &src_rgb,
                        src_rgb_stride,
                        sw,
                        sh,
                        b0,
                        dst_stride,
                        dw,
                        dh,
                        0..s1,
                    );
                    blit_scale_rgb565_band(
                        &src_rgb,
                        src_rgb_stride,
                        sw,
                        sh,
                        b1,
                        dst_stride,
                        dw,
                        dh,
                        s1..s2,
                    );
                    blit_scale_rgb565_band(
                        &src_rgb,
                        src_rgb_stride,
                        sw,
                        sh,
                        b2,
                        dst_stride,
                        dw,
                        dh,
                        s2..dh,
                    );
                }
                {
                    let (b0, r) = sp_le.split_at_mut(s1 * dst_stride);
                    let (b1, b2) = r.split_at_mut((s2 - s1) * dst_stride);
                    blit_scale_r8_to_rgb565_le_band(
                        &src_r8,
                        src_r8_stride,
                        sw,
                        sh,
                        b0,
                        dst_stride,
                        dw,
                        dh,
                        0..s1,
                    );
                    blit_scale_r8_to_rgb565_le_band(
                        &src_r8,
                        src_r8_stride,
                        sw,
                        sh,
                        b1,
                        dst_stride,
                        dw,
                        dh,
                        s1..s2,
                    );
                    blit_scale_r8_to_rgb565_le_band(
                        &src_r8,
                        src_r8_stride,
                        sw,
                        sh,
                        b2,
                        dst_stride,
                        dw,
                        dh,
                        s2..dh,
                    );
                }
                {
                    let (b0, r) = sp_be.split_at_mut(s1 * dst_stride);
                    let (b1, b2) = r.split_at_mut((s2 - s1) * dst_stride);
                    blit_scale_r8_to_rgb565_be_band(
                        &src_r8,
                        src_r8_stride,
                        sw,
                        sh,
                        b0,
                        dst_stride,
                        dw,
                        dh,
                        0..s1,
                    );
                    blit_scale_r8_to_rgb565_be_band(
                        &src_r8,
                        src_r8_stride,
                        sw,
                        sh,
                        b1,
                        dst_stride,
                        dw,
                        dh,
                        s1..s2,
                    );
                    blit_scale_r8_to_rgb565_be_band(
                        &src_r8,
                        src_r8_stride,
                        sw,
                        sh,
                        b2,
                        dst_stride,
                        dw,
                        dh,
                        s2..dh,
                    );
                }
                assert_eq!(sp_rgb, want_rgb);
                assert_eq!(sp_le, want_r8_le);
                assert_eq!(sp_be, want_r8_be);
            }
        }
    }

    #[test]
    fn draw_sparkline_rgb565_ring_rotation_reference_fill_and_edges() {
        let style = SparklineStyle {
            border: rgb565_le(240, 240, 240),
            bg: rgb565_le(8, 12, 16),
            line: rgb565_le(0, 252, 64),
            fill: Some(rgb565_le(0, 64, 24)),
            reference: Some((16_667, rgb565_le(248, 64, 0))),
        };
        let (fb_w, fb_h, stride) = (120usize, 50usize, 248usize);

        // 1. Ring-buffer head rotation must match a flat rotated slice bit-for-bit.
        let flat = [
            8_000u32, 12_000, 16_667, 25_000, 33_333, 14_000, 9_500, 20_000,
        ];
        let mut rotated = [0u32; 8];
        let head = 5usize;
        for i in 0..flat.len() {
            rotated[(head + i) % flat.len()] = flat[i];
        }

        let mut fb_flat = vec![0x11; stride * fb_h];
        let mut fb_ring = vec![0x11; stride * fb_h];
        draw_sparkline_rgb565(
            &mut fb_flat,
            stride,
            fb_w,
            fb_h,
            4,
            4,
            80,
            34,
            &flat,
            0,
            0,
            40_000,
            style,
        );
        draw_sparkline_rgb565(
            &mut fb_ring,
            stride,
            fb_w,
            fb_h,
            4,
            4,
            80,
            34,
            &rotated,
            head,
            0,
            40_000,
            style,
        );
        assert_eq!(fb_ring, fb_flat);

        // Border corner is drawn, reference dash color appears inside chart, curve color appears.
        assert_eq!(
            &fb_flat[4 * stride + 4 * 2..4 * stride + 4 * 2 + 2],
            &style.border
        );
        let has_px = |buf: &[u8], col: [u8; 2]| buf.as_chunks::<2>().0.contains(&col);
        assert!(has_px(&fb_flat, style.line));
        assert!(has_px(&fb_flat, style.fill.unwrap()));
        assert!(has_px(&fb_flat, style.reference.unwrap().1));

        // 2. Dense samples (n > inner_w), empty, single sample, large span, and right/bottom clipping.
        let dense: std::vec::Vec<u32> = (0..200).map(|i| (i * 5_000_000) % 400_000_000).collect();
        let mut fb = vec![0x22; stride * fb_h];
        draw_sparkline_rgb565(
            &mut fb,
            stride,
            fb_w,
            fb_h,
            10,
            8,
            60,
            28,
            &dense,
            37,
            0,
            400_000_000,
            style,
        );
        assert!(has_px(&fb, style.line));

        draw_sparkline_rgb565(
            &mut fb,
            stride,
            fb_w,
            fb_h,
            100,
            35,
            40,
            30,
            &[],
            0,
            0,
            100,
            style,
        );
        draw_sparkline_rgb565(
            &mut fb,
            stride,
            fb_w,
            fb_h,
            100,
            35,
            40,
            30,
            &[50],
            0,
            0,
            100,
            style,
        );
    }

    #[test]
    fn nv12_and_i420_to_rgb565_match_bt601_oracle_and_odd_split_bands() {
        fn bt601_oracle(y: u8, u: u8, v: u8) -> u16 {
            let m = YuvMatrix::BT601_FULL;
            let c = (y as i32 - m.y_offset as i32) * m.y_scale as i32;
            let d = u as i32 - 128;
            let e = v as i32 - 128;
            let r = ((c + m.r_v as i32 * e + 128) >> 8).clamp(0, 255) as u8;
            let g = ((c - m.g_u as i32 * d - m.g_v as i32 * e + 128) >> 8).clamp(0, 255) as u8;
            let b = ((c + m.b_u as i32 * d + 128) >> 8).clamp(0, 255) as u8;
            pack_rgb565(r, g, b)
        }

        // Row tests across even & odd widths.
        for width in [0usize, 1, 2, 3, 4, 5, 7, 15, 64] {
            let cw = width.div_ceil(2);
            let y_row: std::vec::Vec<u8> =
                (0..width).map(|i| ((i * 53 + 17) & 0xFF) as u8).collect();
            let u_row: std::vec::Vec<u8> = (0..cw).map(|i| ((i * 71 + 41) & 0xFF) as u8).collect();
            let v_row: std::vec::Vec<u8> = (0..cw).map(|i| ((i * 97 + 193) & 0xFF) as u8).collect();
            let mut uv_row = std::vec::Vec::with_capacity(cw * 2);
            for i in 0..cw {
                uv_row.push(u_row[i]);
                uv_row.push(v_row[i]);
            }

            let mut want_le = std::vec::Vec::with_capacity(width * 2);
            let mut want_be = std::vec::Vec::with_capacity(width * 2);
            for x in 0..width {
                let px = bt601_oracle(y_row[x], u_row[x / 2], v_row[x / 2]);
                want_le.extend_from_slice(&px.to_le_bytes());
                want_be.extend_from_slice(&px.to_be_bytes());
            }

            let mut got = vec![0xEE; width * 2];
            nv12_to_rgb565_le_row(&y_row, &uv_row, &mut got, width);
            assert_eq!(got, want_le, "nv12 LE row w={width}");
            nv12_to_rgb565_be_row(&y_row, &uv_row, &mut got, width);
            assert_eq!(got, want_be, "nv12 BE row w={width}");
            i420_to_rgb565_le_row(&y_row, &u_row, &v_row, &mut got, width);
            assert_eq!(got, want_le, "i420 LE row w={width}");
            i420_to_rgb565_be_row(&y_row, &u_row, &v_row, &mut got, width);
            assert_eq!(got, want_be, "i420 BE row w={width}");
        }

        // Band tests with odd width, odd height, padded strides, and odd split boundaries!
        let (w, h) = (35usize, 19usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let (y_s, uv_s, u_s, v_s, d_s) = (w + 7, cw * 2 + 4, cw + 3, cw + 5, w * 2 + 6);
        let mut y_pl = vec![0x55; y_s * h];
        let mut uv_pl = vec![0x55; uv_s * ch];
        let mut u_pl = vec![0x55; u_s * ch];
        let mut v_pl = vec![0x55; v_s * ch];
        for y in 0..h {
            for x in 0..w {
                y_pl[y * y_s + x] = ((y * 41 + x * 29 + 7) & 0xFF) as u8;
            }
        }
        for cy in 0..ch {
            for cx in 0..cw {
                let u = ((cy * 67 + cx * 37 + 19) & 0xFF) as u8;
                let v = ((cy * 83 + cx * 59 + 113) & 0xFF) as u8;
                u_pl[cy * u_s + cx] = u;
                v_pl[cy * v_s + cx] = v;
                uv_pl[cy * uv_s + cx * 2] = u;
                uv_pl[cy * uv_s + cx * 2 + 1] = v;
            }
        }

        let mut want_le = vec![0xDD; d_s * h];
        let mut want_be = vec![0xDD; d_s * h];
        for y in 0..h {
            for x in 0..w {
                let px = bt601_oracle(
                    y_pl[y * y_s + x],
                    u_pl[(y / 2) * u_s + x / 2],
                    v_pl[(y / 2) * v_s + x / 2],
                );
                let off = y * d_s + x * 2;
                want_le[off..off + 2].copy_from_slice(&px.to_le_bytes());
                want_be[off..off + 2].copy_from_slice(&px.to_be_bytes());
            }
        }

        // Split across 3 bands with odd boundaries: 0..5, 5..12, 12..19.
        let splits = [0usize, 5, 12, h];
        for (is_be, want) in [(false, &want_le), (true, &want_be)] {
            let mut got_nv12 = vec![0xDD; d_s * h];
            let mut got_i420 = vec![0xDD; d_s * h];
            {
                let (b0, rest) = got_nv12.split_at_mut(splits[1] * d_s);
                let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * d_s);
                let f = if is_be {
                    nv12_to_rgb565_be_band
                } else {
                    nv12_to_rgb565_le_band
                };
                f(&y_pl, y_s, &uv_pl, uv_s, b0, d_s, w, splits[0]..splits[1]);
                f(&y_pl, y_s, &uv_pl, uv_s, b1, d_s, w, splits[1]..splits[2]);
                f(&y_pl, y_s, &uv_pl, uv_s, b2, d_s, w, splits[2]..splits[3]);
            }
            {
                let (b0, rest) = got_i420.split_at_mut(splits[1] * d_s);
                let (b1, b2) = rest.split_at_mut((splits[2] - splits[1]) * d_s);
                let f = if is_be {
                    i420_to_rgb565_be_band
                } else {
                    i420_to_rgb565_le_band
                };
                f(
                    &y_pl,
                    y_s,
                    &u_pl,
                    u_s,
                    &v_pl,
                    v_s,
                    b0,
                    d_s,
                    w,
                    splits[0]..splits[1],
                );
                f(
                    &y_pl,
                    y_s,
                    &u_pl,
                    u_s,
                    &v_pl,
                    v_s,
                    b1,
                    d_s,
                    w,
                    splits[1]..splits[2],
                );
                f(
                    &y_pl,
                    y_s,
                    &u_pl,
                    u_s,
                    &v_pl,
                    v_s,
                    b2,
                    d_s,
                    w,
                    splits[2]..splits[3],
                );
            }
            assert_eq!(&got_nv12, want, "nv12 band be={is_be}");
            assert_eq!(&got_i420, want, "i420 band be={is_be}");
        }
    }

    #[test]
    fn rgb565_to_luma_le_and_be_exhaustive_65536_and_split_bands() {
        // Pure channel spot checks: Black=0, Red=77, Green=150, Blue=29, White=255.
        let spots = [0x0000u16, 0xF800, 0x07E0, 0x001F, 0xFFFF];
        let mut spots_le = std::vec::Vec::new();
        let mut spots_be = std::vec::Vec::new();
        for p in spots {
            spots_le.extend_from_slice(&p.to_le_bytes());
            spots_be.extend_from_slice(&p.to_be_bytes());
        }
        let mut out_le = [0u8; 5];
        let mut out_be = [0u8; 5];
        rgb565_le_to_luma_row(&spots_le, &mut out_le, 5);
        rgb565_be_to_luma_row(&spots_be, &mut out_be, 5);
        assert_eq!(out_le, [0, 77, 150, 29, 255]);
        assert_eq!(out_be, [0, 77, 150, 29, 255]);

        // Exhaustive check across ALL 65,536 RGB565 codes!
        let mut all_le = std::vec::Vec::with_capacity(65536 * 2);
        let mut all_be = std::vec::Vec::with_capacity(65536 * 2);
        let mut want = std::vec::Vec::with_capacity(65536);
        for v in 0u32..65536 {
            let px = v as u16;
            all_le.extend_from_slice(&px.to_le_bytes());
            all_be.extend_from_slice(&px.to_be_bytes());
            let r = (v >> 11) & 0x1F;
            let g = (v >> 5) & 0x3F;
            let b = v & 0x1F;
            want.push(((r * 633 + g * 608 + b * 238 + 128) >> 8) as u8);
        }
        let mut got_le = vec![0u8; 65536];
        let mut got_be = vec![0u8; 65536];
        rgb565_le_to_luma_row(&all_le, &mut got_le, 65536);
        rgb565_be_to_luma_row(&all_be, &mut got_be, 65536);
        assert_eq!(got_le, want);
        assert_eq!(got_be, want);

        // Multi-band split parity with odd width & padded strides.
        let (w, h, s_s, d_s) = (19usize, 13usize, 44usize, 23usize);
        let src: std::vec::Vec<u8> = (0..s_s * h).map(|i| ((i * 37 + 11) & 0xFF) as u8).collect();
        for is_be in [false, true] {
            let f = if is_be {
                rgb565_be_to_luma_band
            } else {
                rgb565_le_to_luma_band
            };
            let mut full = vec![0xCC; d_s * h];
            f(&src, s_s, &mut full, d_s, w, 0..h);
            let mut split = vec![0xCC; d_s * h];
            let (b0, b1) = split.split_at_mut(5 * d_s);
            f(&src, s_s, b0, d_s, w, 0..5);
            f(&src, s_s, b1, d_s, w, 5..h);
            assert_eq!(split, full);
        }
    }

    #[test]
    fn rotate90_cw_and_270_ccw_r8_match_oracle_invert_and_split_bands() {
        for &(w, h) in &[(1usize, 1usize), (7, 5), (13, 9), (19, 17), (32, 24)] {
            let s_stride = w + 5;
            let d_stride = h + 3;
            let mut src = vec![0xAA; s_stride * h];
            for y in 0..h {
                for x in 0..w {
                    src[y * s_stride + x] = ((y * 53 + x * 19 + 7) & 0xFF) as u8;
                }
            }

            let mut want_cw = vec![0xCC; d_stride * w];
            let mut want_ccw = vec![0xCC; d_stride * w];
            for sy in 0..h {
                for sx in 0..w {
                    let v = src[sy * s_stride + sx];
                    want_cw[sx * d_stride + (h - 1 - sy)] = v;
                    want_ccw[(w - 1 - sx) * d_stride + sy] = v;
                }
            }

            let mut got_cw = vec![0xCC; d_stride * w];
            let mut got_ccw = vec![0xCC; d_stride * w];
            rotate90_cw_r8(&src, w, h, s_stride, &mut got_cw, d_stride);
            rotate270_ccw_r8(&src, w, h, s_stride, &mut got_ccw, d_stride);
            assert_eq!(got_cw, want_cw, "rotate90_cw_r8 {w}x{h}");
            assert_eq!(got_ccw, want_ccw, "rotate270_ccw_r8 {w}x{h}");

            // Round-trip inversion: rotate270_ccw(rotate90_cw(img)) == img inside active pixels.
            let mut back = vec![0xAA; s_stride * h];
            rotate270_ccw_r8(&got_cw, h, w, d_stride, &mut back, s_stride);
            assert_eq!(back, src, "r8 rotate round-trip {w}x{h}");

            // Multi-band split parity across odd splits.
            if w >= 6 {
                let s1 = 3usize;
                let s2 = w / 2 + 1;
                let mut sp_cw = vec![0xCC; d_stride * w];
                let mut sp_ccw = vec![0xCC; d_stride * w];
                {
                    let (b0, r) = sp_cw.split_at_mut(s1 * d_stride);
                    let (b1, b2) = r.split_at_mut((s2 - s1) * d_stride);
                    rotate90_cw_r8_band(&src, w, h, s_stride, b0, d_stride, 0..s1);
                    rotate90_cw_r8_band(&src, w, h, s_stride, b1, d_stride, s1..s2);
                    rotate90_cw_r8_band(&src, w, h, s_stride, b2, d_stride, s2..w);
                }
                {
                    let (b0, r) = sp_ccw.split_at_mut(s1 * d_stride);
                    let (b1, b2) = r.split_at_mut((s2 - s1) * d_stride);
                    rotate270_ccw_r8_band(&src, w, h, s_stride, b0, d_stride, 0..s1);
                    rotate270_ccw_r8_band(&src, w, h, s_stride, b1, d_stride, s1..s2);
                    rotate270_ccw_r8_band(&src, w, h, s_stride, b2, d_stride, s2..w);
                }
                assert_eq!(sp_cw, want_cw);
                assert_eq!(sp_ccw, want_ccw);
            }
        }
    }

    #[test]
    fn blend_rect_rgb565_le_and_be_match_per_channel_oracle() {
        fn oracle_blend(bg: u16, fg: u16, alpha: BlendAlpha) -> u16 {
            let blend_ch = |shift: u32, mask: u16| -> u16 {
                let b = (bg >> shift) & mask;
                let f = (fg >> shift) & mask;
                let out = match alpha {
                    BlendAlpha::Quarter => (b + ((b + f) >> 1) + 1) >> 1,
                    BlendAlpha::Half => (b + f + 1) >> 1,
                    BlendAlpha::ThreeQuarters => (f + ((b + f) >> 1) + 1) >> 1,
                };
                out << shift
            };
            blend_ch(11, 0x1F) | blend_ch(5, 0x3F) | blend_ch(0, 0x1F)
        }

        // Lossless same-color & saturated primary isolation checks.
        for alpha in [
            BlendAlpha::Quarter,
            BlendAlpha::Half,
            BlendAlpha::ThreeQuarters,
        ] {
            for &c in &[0x0000u16, 0xF800, 0x07E0, 0x001F, 0xFFFF, 0xA55A] {
                assert_eq!(
                    match alpha {
                        BlendAlpha::Quarter =>
                            blend_pair_rgb565_u32::<0>(c as u32, c as u32) as u16,
                        BlendAlpha::Half => blend_pair_rgb565_u32::<1>(c as u32, c as u32) as u16,
                        BlendAlpha::ThreeQuarters => {
                            blend_pair_rgb565_u32::<2>(c as u32, c as u32) as u16
                        }
                    },
                    c
                );
            }
        }

        let fg_u16 = pack_rgb565(24, 48, 80);
        let fg_le = fg_u16.to_le_bytes();
        let fg_be = fg_u16.to_be_bytes();

        for (fb_w, fb_h, pad) in [(32usize, 20usize, 0usize), (35, 19, 6)] {
            let stride = fb_w * 2 + pad;
            for alpha in [
                BlendAlpha::Quarter,
                BlendAlpha::Half,
                BlendAlpha::ThreeQuarters,
            ] {
                for &(x, y, w, h) in &[
                    (0, 0, fb_w, fb_h),
                    (1, 2, 1, 3),
                    (1, 3, 7, 5),
                    (2, 4, 11, 6),
                    (fb_w - 3, fb_h - 2, 10, 10),
                ] {
                    let base: std::vec::Vec<u8> = (0..stride * fb_h)
                        .map(|i| ((i * 53 + 17) & 0xFF) as u8)
                        .collect();

                    let mut got_le = base.clone();
                    let mut want_le = base.clone();
                    blend_rect_rgb565_le(&mut got_le, stride, fb_w, fb_h, x, y, w, h, fg_le, alpha);
                    for py in y..y.saturating_add(h).min(fb_h) {
                        for px in x..x.saturating_add(w).min(fb_w) {
                            let o = py * stride + px * 2;
                            let bg = u16::from_le_bytes([want_le[o], want_le[o + 1]]);
                            let b = oracle_blend(bg, fg_u16, alpha).to_le_bytes();
                            want_le[o] = b[0];
                            want_le[o + 1] = b[1];
                        }
                    }
                    assert_eq!(got_le, want_le, "blend LE {alpha:?} ({x},{y},{w},{h})");

                    let mut got_be = base.clone();
                    let mut want_be = base.clone();
                    blend_rect_rgb565_be(&mut got_be, stride, fb_w, fb_h, x, y, w, h, fg_be, alpha);
                    for py in y..y.saturating_add(h).min(fb_h) {
                        for px in x..x.saturating_add(w).min(fb_w) {
                            let o = py * stride + px * 2;
                            let bg = u16::from_be_bytes([want_be[o], want_be[o + 1]]);
                            let b = oracle_blend(bg, fg_u16, alpha).to_be_bytes();
                            want_be[o] = b[0];
                            want_be[o + 1] = b[1];
                        }
                    }
                    assert_eq!(got_be, want_be, "blend BE {alpha:?} ({x},{y},{w},{h})");
                }
            }
        }
    }

    #[test]
    fn flip_h_and_rotate180_r8_and_rgb565_match_oracle_involution_and_split_bands() {
        // Row tests across widths 0..=65.
        for width in [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 65] {
            let r8: std::vec::Vec<u8> = (0..width).map(|i| ((i * 41 + 13) & 0xFF) as u8).collect();
            let mut want_r8 = r8.clone();
            want_r8.reverse();
            let mut got_r8 = vec![0xCC; width];
            flip_h_r8_row(&r8, &mut got_r8, width);
            assert_eq!(got_r8, want_r8, "flip_h_r8_row w={width}");

            let rgb: std::vec::Vec<u8> = (0..width * 2)
                .map(|i| ((i * 59 + 7) & 0xFF) as u8)
                .collect();
            let mut want_rgb = std::vec::Vec::with_capacity(width * 2);
            for x in (0..width).rev() {
                want_rgb.push(rgb[x * 2]);
                want_rgb.push(rgb[x * 2 + 1]);
            }
            let mut got_rgb = vec![0xDD; width * 2];
            flip_h_rgb565_row(&rgb, &mut got_rgb, width);
            assert_eq!(got_rgb, want_rgb, "flip_h_rgb565_row w={width}");
        }

        // Band + involution + padded stride tests for R8 & RGB565.
        let (w, h) = (35usize, 19usize);
        let (r8_s, rgb_s) = (w + 7, w * 2 + 6);
        let mut r8_src = vec![0xAA; r8_s * h];
        let mut rgb_src = vec![0xBB; rgb_s * h];
        for y in 0..h {
            for x in 0..w {
                r8_src[y * r8_s + x] = ((y * 53 + x * 29 + 11) & 0xFF) as u8;
                rgb_src[y * rgb_s + x * 2] = ((y * 37 + x * 19 + 3) & 0xFF) as u8;
                rgb_src[y * rgb_s + x * 2 + 1] = ((y * 71 + x * 13 + 5) & 0xFF) as u8;
            }
        }
        let splits = [0usize, 5, 12, h];

        // flip_h_r8_band & rotate180_r8_band
        let mut fh_r8_full = vec![0xCC; r8_s * h];
        let mut r180_r8_full = vec![0xCC; r8_s * h];
        flip_h_r8_band(&r8_src, r8_s, &mut fh_r8_full, r8_s, w, 0..h);
        rotate180_r8(&r8_src, r8_s, &mut r180_r8_full, r8_s, w, h);

        let mut fh_r8_sp = vec![0xCC; r8_s * h];
        let mut r180_r8_sp = vec![0xCC; r8_s * h];
        {
            let (b0, r) = fh_r8_sp.split_at_mut(splits[1] * r8_s);
            let (b1, b2) = r.split_at_mut((splits[2] - splits[1]) * r8_s);
            flip_h_r8_band(&r8_src, r8_s, b0, r8_s, w, splits[0]..splits[1]);
            flip_h_r8_band(&r8_src, r8_s, b1, r8_s, w, splits[1]..splits[2]);
            flip_h_r8_band(&r8_src, r8_s, b2, r8_s, w, splits[2]..splits[3]);
        }
        {
            let (b0, r) = r180_r8_sp.split_at_mut(splits[1] * r8_s);
            let (b1, b2) = r.split_at_mut((splits[2] - splits[1]) * r8_s);
            rotate180_r8_band(&r8_src, r8_s, b0, r8_s, w, h, splits[0]..splits[1]);
            rotate180_r8_band(&r8_src, r8_s, b1, r8_s, w, h, splits[1]..splits[2]);
            rotate180_r8_band(&r8_src, r8_s, b2, r8_s, w, h, splits[2]..splits[3]);
        }
        assert_eq!(fh_r8_sp, fh_r8_full);
        assert_eq!(r180_r8_sp, r180_r8_full);
        let mut back_r8 = vec![0xAA; r8_s * h];
        rotate180_r8(&r180_r8_full, r8_s, &mut back_r8, r8_s, w, h);
        assert_eq!(back_r8, r8_src);

        // flip_h_rgb565_band & rotate180_rgb565_band
        let mut fh_rgb_full = vec![0xDD; rgb_s * h];
        let mut r180_rgb_full = vec![0xDD; rgb_s * h];
        flip_h_rgb565_band(&rgb_src, rgb_s, &mut fh_rgb_full, rgb_s, w, 0..h);
        rotate180_rgb565(&rgb_src, rgb_s, &mut r180_rgb_full, rgb_s, w, h);

        let mut fh_rgb_sp = vec![0xDD; rgb_s * h];
        let mut r180_rgb_sp = vec![0xDD; rgb_s * h];
        {
            let (b0, r) = fh_rgb_sp.split_at_mut(splits[1] * rgb_s);
            let (b1, b2) = r.split_at_mut((splits[2] - splits[1]) * rgb_s);
            flip_h_rgb565_band(&rgb_src, rgb_s, b0, rgb_s, w, splits[0]..splits[1]);
            flip_h_rgb565_band(&rgb_src, rgb_s, b1, rgb_s, w, splits[1]..splits[2]);
            flip_h_rgb565_band(&rgb_src, rgb_s, b2, rgb_s, w, splits[2]..splits[3]);
        }
        {
            let (b0, r) = r180_rgb_sp.split_at_mut(splits[1] * rgb_s);
            let (b1, b2) = r.split_at_mut((splits[2] - splits[1]) * rgb_s);
            rotate180_rgb565_band(&rgb_src, rgb_s, b0, rgb_s, w, h, splits[0]..splits[1]);
            rotate180_rgb565_band(&rgb_src, rgb_s, b1, rgb_s, w, h, splits[1]..splits[2]);
            rotate180_rgb565_band(&rgb_src, rgb_s, b2, rgb_s, w, h, splits[2]..splits[3]);
        }
        assert_eq!(fh_rgb_sp, fh_rgb_full);
        assert_eq!(r180_rgb_sp, r180_rgb_full);
        let mut back_rgb = vec![0xBB; rgb_s * h];
        rotate180_rgb565(&r180_rgb_full, rgb_s, &mut back_rgb, rgb_s, w, h);
        assert_eq!(back_rgb, rgb_src);
    }

    #[test]
    fn stacked_bar_matches_progress_bar_and_proportional_oracle() {
        let fb_w = 128usize;
        let fb_h = 36usize;
        let stride = fb_w * 2 + 10;
        let border = rgb565_le(220, 220, 220);
        let track = rgb565_le(30, 34, 42);
        let cyan = rgb565_le(0, 220, 255);
        let blue = rgb565_le(40, 120, 255);
        let green = rgb565_le(32, 220, 96);
        let amber = rgb565_le(255, 180, 0);

        // 1. Single segment must match draw_progress_bar_rgb565 bit-for-bit across edge cases.
        for &(val, max_v) in &[
            (0, 100),
            (37, 100),
            (100, 100),
            (150, 100),
            (50, 0),
            (250_000, 1_000_000),
        ] {
            let mut a = vec![0x11; stride * fb_h];
            let mut b = vec![0x11; stride * fb_h];
            draw_progress_bar_rgb565(
                &mut a, stride, fb_w, fb_h, 7, 5, 102, 14, val, max_v, border, cyan, track,
            );
            let segs = [BarSegment::new(val, cyan)];
            draw_stacked_bar_rgb565(
                &mut b, stride, fb_w, fb_h, 7, 5, 102, 14, &segs, max_v, border, track,
            );
            assert_eq!(a, b, "1-segment parity failed for val={val} max={max_v}");
        }

        // 2. Multi-segment pipeline breakdown with zero-value segment and remainder track.
        let mut fb = vec![0x55; stride * fb_h];
        let segs = [
            BarSegment::new(20, cyan),
            BarSegment::new(0, blue),
            BarSegment::new(30, blue),
            BarSegment::new(15, green),
            BarSegment::new(10, amber),
        ];
        // x=5, y=4, w=102 (inner_w=100), h=10 (inner_h=8), total=100 -> exact pixel counts: 20, 30, 15, 10, 25 track.
        draw_stacked_bar_rgb565(
            &mut fb, stride, fb_w, fb_h, 5, 4, 102, 10, &segs, 100, border, track,
        );
        let px = |x: usize, y: usize| -> [u8; 2] {
            let o = y * stride + x * 2;
            [fb[o], fb[o + 1]]
        };
        // Border untouched outside.
        assert_eq!(px(4, 4), [0x55, 0x55]);
        assert_eq!(px(107, 4), [0x55, 0x55]);
        // Exact segment boundaries across every interior row.
        for y in 5..13 {
            assert_eq!(px(5, y), border);
            assert_eq!(px(106, y), border);
            for dx in 0..100 {
                let want = if dx < 20 {
                    cyan
                } else if dx < 50 {
                    blue
                } else if dx < 65 {
                    green
                } else if dx < 75 {
                    amber
                } else {
                    track
                };
                assert_eq!(px(6 + dx, y), want, "mismatch at dx={dx} y={y}");
            }
        }

        // 3. Sum == total (even with indivisible 3-way split 1+1+1 = 3 across inner_w=100):
        // cumulative boundaries must leave ZERO track pixels (no rounding-drift gap).
        let mut fb_full = vec![0x00; stride * fb_h];
        let thirds = [
            BarSegment::new(1, cyan),
            BarSegment::new(1, blue),
            BarSegment::new(1, green),
        ];
        draw_stacked_bar_rgb565(
            &mut fb_full,
            stride,
            fb_w,
            fb_h,
            2,
            2,
            102,
            8,
            &thirds,
            3,
            border,
            track,
        );
        for dx in 0..100 {
            let o = 4 * stride + (3 + dx) * 2;
            let got = [fb_full[o], fb_full[o + 1]];
            assert_ne!(got, track, "rounding gap left track pixel at dx={dx}");
        }

        // 4. Overflow sum > total, large u32 totals (> 131_071), tiny w/h, and off-screen clipping.
        let overflow_segs = [
            BarSegment::new(u32::MAX, cyan),
            BarSegment::new(u32::MAX, amber),
        ];
        draw_stacked_bar_rgb565(
            &mut fb_full,
            stride,
            fb_w,
            fb_h,
            120,
            30,
            20,
            12,
            &overflow_segs,
            500_000,
            border,
            track,
        );
        draw_stacked_bar_rgb565(
            &mut fb_full,
            stride,
            fb_w,
            fb_h,
            0,
            0,
            2,
            2,
            &segs,
            100,
            border,
            track,
        );
        draw_stacked_bar_rgb565(
            &mut fb_full,
            stride,
            fb_w,
            fb_h,
            fb_w,
            0,
            10,
            10,
            &segs,
            100,
            border,
            track,
        );
    }

    #[test]
    fn rgb565_canvas_matches_direct_primitives_and_clips_sub_canvas_cleanly() {
        for order in [Rgb565Order::Le, Rgb565Order::Be] {
            let w = 96usize;
            let h = 64usize;
            let stride = w * 2 + 8;

            let bg = order.rgb(12, 18, 28);
            let panel = order.rgb(32, 48, 72);
            let accent = order.rgb(0, 224, 255);
            let green = order.rgb(32, 232, 96);
            let amber = order.rgb(255, 192, 0);
            let white = order.rgb(255, 255, 255);
            let track = order.rgb(24, 28, 36);

            let samples = [12u32, 40, 28, 75, 62, 90, 50, 82];
            let style = SparklineStyle {
                border: white,
                bg: track,
                line: accent,
                fill: Some(panel),
                reference: Some((60, amber)),
            };
            let segs = [
                BarSegment::new(30, accent),
                BarSegment::new(40, green),
                BarSegment::new(10, amber),
            ];
            let sprite = vec![0x5Au8; 6 * 4 * 2];

            // Reference using direct free functions.
            let mut want = vec![0x00u8; stride * h];
            fill_rect_rgb565(&mut want, stride, w, h, 0, 0, w, h, bg);
            fill_rect_rgb565(&mut want, stride, w, h, 4, 4, 30, 12, panel);
            match order {
                Rgb565Order::Le => blend_rect_rgb565_le(
                    &mut want,
                    stride,
                    w,
                    h,
                    7,
                    6,
                    20,
                    10,
                    accent,
                    BlendAlpha::Half,
                ),
                Rgb565Order::Be => blend_rect_rgb565_be(
                    &mut want,
                    stride,
                    w,
                    h,
                    7,
                    6,
                    20,
                    10,
                    accent,
                    BlendAlpha::Half,
                ),
            }
            draw_rect_outline_rgb565(&mut want, stride, w, h, 2, 2, 40, 20, 1, white);
            draw_line_rgb565(&mut want, stride, w, h, 3, 25, 45, 35, green);
            draw_thick_line_rgb565(&mut want, stride, w, h, 5, 40, 35, 55, 2, amber);
            draw_quad_outline_rgb565(
                &mut want,
                stride,
                w,
                h,
                [(50, 4), (72, 6), (70, 22), (48, 20)],
                1,
                accent,
            );
            draw_filled_disc_rgb565(&mut want, stride, w, h, 82, 14, 6, green);
            draw_progress_bar_rgb565(
                &mut want, stride, w, h, 4, 24, 42, 8, 27, 40, white, green, track,
            );
            draw_stacked_bar_rgb565(
                &mut want, stride, w, h, 4, 34, 42, 8, &segs, 100, white, track,
            );
            draw_sparkline_rgb565(
                &mut want, stride, w, h, 48, 28, 44, 24, &samples, 3, 0, 100, style,
            );
            draw_text_rgb565(&mut want, stride, w, h, 6, 46, "OK", 1, white, Some(bg));
            blit_rgb565_rect(&sprite, 12, &mut want, stride, w, h, 80, 54, 6, 4);

            // Canvas wrapper must produce bit-exact identical framebuffer.
            let mut got = vec![0x00u8; stride * h];
            {
                let mut canvas = Rgb565Canvas::new(&mut got, stride, w, h, order);
                assert_eq!(canvas.width(), w);
                assert_eq!(canvas.height(), h);
                assert_eq!(canvas.stride(), stride);
                assert_eq!(canvas.order(), order);
                assert_eq!(canvas.rgb(0, 224, 255), accent);

                canvas.clear(bg);
                canvas.fill_rect(4, 4, 30, 12, panel);
                canvas.blend_rect(7, 6, 20, 10, accent, BlendAlpha::Half);
                canvas.outline_rect(2, 2, 40, 20, 1, white);
                canvas.line(3, 25, 45, 35, green);
                canvas.thick_line(5, 40, 35, 55, 2, amber);
                canvas.quad([(50, 4), (72, 6), (70, 22), (48, 20)], 1, accent);
                canvas.disc(82, 14, 6, green);
                canvas.progress_bar(4, 24, 42, 8, 27, 40, white, green, track);
                canvas.stacked_bar(4, 34, 42, 8, &segs, 100, white, track);
                canvas.sparkline(48, 28, 44, 24, &samples, 3, 0, 100, style);
                canvas.text(6, 46, "OK", 1, white, Some(bg));
                canvas.blit_rect(&sprite, 12, 80, 54, 6, 4);
            }
            assert_eq!(got, want, "Rgb565Canvas parity failed for {order:?}");

            // Sub-canvas touching the exact bottom-right corner with odd x (tests minimal slice
            // length across fill_rect, blend_rect, vline, text opaque/clipped, stacked_bar, etc.)
            // and strict viewport clipping (zero pixels mutated outside sub_rect).
            let sentinel = order.rgb(200, 40, 160);
            let mut fb = vec![0u8; w * 2 * h];
            {
                let mut root = Rgb565Canvas::new_packed(&mut fb, w, h, order);
                root.clear(sentinel);

                // Off-screen / empty sub_canvas is a safe no-op.
                let mut empty = root.sub_canvas(CanvasRect::new(w + 5, 0, 10, 10));
                assert_eq!(empty.width(), 0);
                assert_eq!(empty.height(), 0);
                empty.fill_rect(0, 0, 10, 10, white);
                empty.blend_rect(0, 0, 10, 10, white, BlendAlpha::Half);
                empty.text(0, 0, "NOOP", 1, white, Some(bg));

                // Bottom-right sub-canvas starting at odd x=47, y=35 covering to exact (w, h).
                let rect = CanvasRect::new(47, 35, w - 47, h - 35);
                let mut sub = root.sub_canvas(rect);
                assert_eq!(sub.width(), rect.w);
                assert_eq!(sub.height(), rect.h);
                sub.clear(bg);
                sub.blend_rect(0, 0, rect.w + 10, rect.h + 10, accent, BlendAlpha::Quarter);
                sub.vline(rect.w - 1, 0, rect.h + 5, white);
                sub.hline(0, rect.h - 1, rect.w + 5, green);
                sub.outline_rect(0, 0, rect.w, rect.h, 1, white);
                // Opaque text touching the very bottom row (tests single-row rep_rows == 1 path).
                sub.text(1, rect.h - 1, "EDGE", 1, white, Some(panel));
                sub.text(rect.w - 4, rect.h - 8, "CLIP", 1, amber, Some(bg));
                sub.stacked_bar(2, 2, rect.w - 4, 8, &segs, 100, white, track);

                // Nested sub-canvas inside sub.
                let mut nested = sub.sub_canvas(CanvasRect::new(3, 12, 16, 10));
                nested.fill_rect(0, 0, 20, 20, amber);
            }

            // Verify ZERO pixels outside rect (x=47..w, y=35..h) were modified.
            for y in 0..h {
                for x in 0..w {
                    let o = (y * w + x) * 2;
                    let px = [fb[o], fb[o + 1]];
                    if x < 47 || y < 35 {
                        assert_eq!(px, sentinel, "sub_canvas leaked at ({x}, {y})");
                    }
                }
            }
            // Verify nested sub_canvas painted inside (47+3..47+19, 35+12..35+22).
            let o = ((35 + 14) * w + (47 + 5)) * 2;
            assert_eq!([fb[o], fb[o + 1]], amber);
        }
    }

    #[test]
    fn diff_rect_rgb565_matches_oracle_across_odd_widths_strides_and_split_bands() {
        let oracle = |prev: &[u8], ps: usize, curr: &[u8], cs: usize, w: usize, h: usize| {
            let mut min_x = w;
            let mut max_x = 0usize;
            let mut min_y = h;
            let mut max_y = 0usize;
            let mut any = false;
            for y in 0..h {
                for x in 0..w {
                    let po = y * ps + x * 2;
                    let co = y * cs + x * 2;
                    if prev[po] != curr[co] || prev[po + 1] != curr[co + 1] {
                        any = true;
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                        min_y = min_y.min(y);
                        max_y = max_y.max(y);
                    }
                }
            }
            if any {
                Some(CanvasRect::new(
                    min_x,
                    min_y,
                    max_x - min_x + 1,
                    max_y - min_y + 1,
                ))
            } else {
                None
            }
        };

        for &(w, h) in &[
            (0usize, 4usize),
            (4, 0),
            (1, 1),
            (1, 5),
            (2, 3),
            (3, 7),
            (17, 13),
            (65, 29),
        ] {
            let ps = w * 2 + 6;
            let cs = w * 2 + 10;
            let prev: std::vec::Vec<u8> =
                (0..ps * h).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
            let mut curr = vec![0xAAu8; cs * h];
            for y in 0..h {
                curr[y * cs..y * cs + w * 2].copy_from_slice(&prev[y * ps..y * ps + w * 2]);
            }

            // Identical frame -> None (even when padding bytes differ!).
            assert_eq!(diff_rect_rgb565(&prev, ps, &curr, cs, w, h), None);

            if w == 0 || h == 0 {
                continue;
            }

            // Single pixel mutation at every corner and odd column/byte.
            for &(mx, my, byte_off) in &[
                (0, 0, 0),
                (0, 0, 1),
                (w - 1, 0, 0),
                (w - 1, h - 1, 1),
                (w / 2, h / 2, 0),
                ((w / 2).min(w - 1), (h / 2).min(h - 1), 1),
            ] {
                let mut mutated = curr.clone();
                mutated[my * cs + mx * 2 + byte_off] ^= 0x01;
                let want = Some(CanvasRect::new(mx, my, 1, 1));
                assert_eq!(diff_rect_rgb565(&prev, ps, &mutated, cs, w, h), want);
            }

            // Multiple scattered dirty pixels + multi-row interior region + 3-way split union parity.
            let mut multi = curr.clone();
            let pts = [
                (w / 4, h / 5),
                ((w * 3) / 4, h / 5),
                (w / 2, h / 2),
                (w / 6, h - 1),
                (w - 1, h / 3),
            ];
            for &(px, py) in &pts {
                multi[py * cs + px * 2] ^= 0xFF;
            }
            let want = oracle(&prev, ps, &multi, cs, w, h);
            assert_eq!(diff_rect_rgb565(&prev, ps, &multi, cs, w, h), want);

            if h >= 3 {
                let s1 = 1usize;
                let s2 = h / 2 + 1;
                let b0 = diff_rect_rgb565_band(&prev, ps, &multi, cs, w, 0..s1);
                let b1 = diff_rect_rgb565_band(&prev, ps, &multi, cs, w, s1..s2);
                let b2 = diff_rect_rgb565_band(&prev, ps, &multi, cs, w, s2..h);
                let merged = CanvasRect::union_opt(CanvasRect::union_opt(b0, b1), b2);
                assert_eq!(merged, want);
            }

            // Rgb565Canvas::diff_rect parity (including sub-canvas).
            let canvas = Rgb565Canvas::new(&mut multi, cs, w, h, Rgb565Order::Le);
            assert_eq!(canvas.diff_rect(&prev, ps), want);
        }

        // CanvasRect::union edge cases with empty rects.
        let r = CanvasRect::new(10, 20, 5, 6);
        let empty = CanvasRect::new(0, 0, 0, 10);
        assert_eq!(empty.union(r), r);
        assert_eq!(r.union(empty), r);
        assert_eq!(
            r.union(CanvasRect::new(4, 24, 20, 10)),
            CanvasRect::new(4, 20, 20, 14)
        );
    }

    #[test]
    fn bar_chart_rgb565_matches_oracle_scaling_gaps_caps_and_canvas() {
        let w = 80usize;
        let h = 40usize;
        let stride = w * 2 + 6;
        let border = rgb565_le(220, 220, 220);
        let bg = rgb565_le(12, 16, 24);
        let bar = rgb565_le(0, 180, 255);
        let cap = rgb565_le(255, 255, 255);
        let style = BarChartStyle {
            border,
            bg,
            bar,
            bar_gap: 1,
            cap: Some(cap),
        };

        // 1. Exact 4 buckets across inner_w = 20 (slot_w = 5, gap = 1 for first 3, bar_w = 4,4,4,5),
        // inner_h = 20, auto-peak (max_value == 0 -> peak = 100).
        let buckets = [0u32, 25, 50, 100];
        let mut fb = vec![0x33u8; stride * h];
        draw_bar_chart_rgb565(&mut fb, stride, w, h, 4, 4, 22, 22, &buckets, 0, style);
        let px = |buf: &[u8], x: usize, y: usize| -> [u8; 2] {
            let o = y * stride + x * 2;
            [buf[o], buf[o + 1]]
        };
        // Border intact; outside untouched.
        assert_eq!(px(&fb, 3, 4), [0x33, 0x33]);
        assert_eq!(px(&fb, 4, 4), border);
        assert_eq!(px(&fb, 25, 25), border);
        // Bucket 0 (val=0) at x=5..9: all bg.
        for dy in 0..20 {
            assert_eq!(px(&fb, 5, 5 + dy), bg);
        }
        // Gap after bucket 0 at x=9: all bg.
        for dy in 0..20 {
            assert_eq!(px(&fb, 9, 5 + dy), bg);
        }
        // Bucket 1 (val=25 -> bar_h=5, bg_h=15) at x=10..14: top 15 bg, row 15 cap, rows 16..20 bar.
        for dy in 0..20 {
            let want = if dy < 15 {
                bg
            } else if dy == 15 {
                cap
            } else {
                bar
            };
            assert_eq!(px(&fb, 11, 5 + dy), want, "bucket 1 mismatch at dy={dy}");
        }
        // Bucket 3 (val=100 -> bar_h=20, bg_h=0) at x=20..25: row 0 cap, rows 1..20 bar.
        assert_eq!(px(&fb, 22, 5), cap);
        for dy in 1..20 {
            assert_eq!(px(&fb, 22, 5 + dy), bar);
        }

        // 2. u16 parity + Rgb565Canvas::bar_chart / bar_chart_u16 parity.
        let buckets_u16 = [0u16, 25, 50, 100];
        let mut fb_u16 = vec![0x33u8; stride * h];
        let mut fb_canvas = vec![0x33u8; stride * h];
        draw_bar_chart_u16_rgb565(
            &mut fb_u16,
            stride,
            w,
            h,
            4,
            4,
            22,
            22,
            &buckets_u16,
            0,
            style,
        );
        assert_eq!(fb_u16, fb);
        {
            let mut canvas = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
            canvas.bar_chart(4, 4, 22, 22, &buckets, 0, style);
        }
        assert_eq!(fb_canvas, fb);

        // 3. More buckets than width (256 buckets in 34px chart -> inner_w=32), all-zero, empty,
        // fixed max_value, and right/bottom clipping.
        let mut hist256 = [0u32; 256];
        hist256[128] = 500_000;
        draw_bar_chart_rgb565(
            &mut fb,
            stride,
            w,
            h,
            30,
            4,
            34,
            22,
            &hist256,
            0,
            BarChartStyle {
                cap: None,
                bar_gap: 0,
                ..style
            },
        );
        // Peak column (col = 16 -> x = 31 + 16 = 47) reaches full height.
        assert_eq!(px(&fb, 47, 5), bar);
        assert_eq!(px(&fb, 47, 24), bar);
        // Empty & all-zero buckets fill interior with bg cleanly.
        draw_bar_chart_rgb565(&mut fb, stride, w, h, 70, 30, 20, 20, &[], 0, style);
        draw_bar_chart_rgb565(&mut fb, stride, w, h, 70, 30, 20, 20, &[0, 0, 0], 0, style);
    }

    #[test]
    fn multi_sparkline_and_rounded_rect_match_invariants_and_canvas() {
        let w = 96usize;
        let h = 64usize;
        let stride = w * 2 + 6;
        let border = rgb565_le(200, 200, 210);
        let bg = rgb565_le(16, 20, 28);
        let cyan = rgb565_le(0, 224, 255);
        let fill_c = rgb565_le(12, 48, 64);
        let amber = rgb565_le(255, 180, 0);
        let green = rgb565_le(32, 232, 96);

        // 1. Multi-sparkline: 2 overlaid series with ring-buffer heads + fill + dashed ref line.
        let s0 = [20u32, 40, 60, 80, 100, 60, 40, 20];
        let s1 = [90u32, 70, 50, 30, 10, 30, 50, 70];
        let series = [
            SparklineSeries::new(&s0, 2, cyan).with_fill(fill_c),
            SparklineSeries::new(&s1, 5, green),
        ];
        let mstyle = MultiSparklineStyle {
            border,
            bg,
            reference: Some((50, amber)),
        };

        let mut fb_direct = vec![0x22u8; stride * h];
        let mut fb_canvas = vec![0x22u8; stride * h];
        draw_multi_sparkline_rgb565(
            &mut fb_direct,
            stride,
            w,
            h,
            4,
            4,
            84,
            42,
            &series,
            0,
            100,
            mstyle,
        );
        {
            let mut c = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
            c.multi_sparkline(4, 4, 84, 42, &series, 0, 100, mstyle);
        }
        assert_eq!(fb_direct, fb_canvas);

        // Both series colors and the fill color must be present in the chart interior.
        let mut count_cyan = 0usize;
        let mut count_green = 0usize;
        let mut count_fill = 0usize;
        for y in 5..45 {
            for x in 5..87 {
                let o = y * stride + x * 2;
                let px = [fb_direct[o], fb_direct[o + 1]];
                if px == cyan {
                    count_cyan += 1;
                } else if px == green {
                    count_green += 1;
                } else if px == fill_c {
                    count_fill += 1;
                }
            }
        }
        assert!(
            count_cyan >= 60,
            "expected series 0 line pixels, got {count_cyan}"
        );
        assert!(
            count_green >= 60,
            "expected series 1 line pixels, got {count_green}"
        );
        assert!(count_fill > 0, "expected area fill pixels under series 0");

        // 2. Rounded rect fill + outline: 4-way symmetry, exact outer-boundary inclusion,
        // radius == 0 parity with rect, clipping, and Rgb565Canvas parity.
        for radius in [0usize, 1, 2, 3, 4, 6, 8, 12, 30] {
            let rx = 7usize;
            let ry = 5usize;
            let rw = 37usize;
            let rh = 27usize;
            let mut fill_fb = vec![0x00u8; stride * h];
            let mut out_fb = vec![0x00u8; stride * h];
            fill_rounded_rect_rgb565(&mut fill_fb, stride, w, h, rx, ry, rw, rh, radius, cyan);
            draw_rounded_rect_rgb565(&mut out_fb, stride, w, h, rx, ry, rw, rh, radius, border);

            let get = |buf: &[u8], x: usize, y: usize| -> [u8; 2] {
                let o = y * stride + x * 2;
                [buf[o], buf[o + 1]]
            };

            if radius == 0 {
                let mut ref_fill = vec![0x00u8; stride * h];
                let mut ref_out = vec![0x00u8; stride * h];
                fill_rect_rgb565(&mut ref_fill, stride, w, h, rx, ry, rw, rh, cyan);
                draw_rect_outline_rgb565(&mut ref_out, stride, w, h, rx, ry, rw, rh, 1, border);
                assert_eq!(fill_fb, ref_fill);
                assert_eq!(out_fb, ref_out);
            } else {
                // Outer 4 corner pixels must be trimmed off.
                assert_eq!(
                    get(&fill_fb, rx, ry),
                    [0, 0],
                    "top-left corner not trimmed for r={radius}"
                );
                assert_eq!(get(&fill_fb, rx + rw - 1, ry), [0, 0]);
                assert_eq!(get(&fill_fb, rx, ry + rh - 1), [0, 0]);
                assert_eq!(get(&fill_fb, rx + rw - 1, ry + rh - 1), [0, 0]);
            }

            // Exact 4-way symmetry for both fill and outline, AND every outline pixel must lie
            // strictly inside the filled shape and on its boundary (having >= 1 unfilled 4-neighbor).
            let mut outline_count = 0usize;
            for dy in 0..rh {
                for dx in 0..rw {
                    let x = rx + dx;
                    let y = ry + dy;
                    let mx = rx + rw - 1 - dx;
                    let my = ry + rh - 1 - dy;
                    let f = get(&fill_fb, x, y);
                    assert_eq!(
                        f,
                        get(&fill_fb, mx, y),
                        "fill H-sym failed r={radius} ({dx},{dy})"
                    );
                    assert_eq!(
                        f,
                        get(&fill_fb, x, my),
                        "fill V-sym failed r={radius} ({dx},{dy})"
                    );

                    let o = get(&out_fb, x, y);
                    assert_eq!(
                        o,
                        get(&out_fb, mx, y),
                        "out H-sym failed r={radius} ({dx},{dy})"
                    );
                    assert_eq!(
                        o,
                        get(&out_fb, x, my),
                        "out V-sym failed r={radius} ({dx},{dy})"
                    );

                    if o == border {
                        outline_count += 1;
                        assert_eq!(
                            f, cyan,
                            "outline pixel ({dx},{dy}) outside fill for r={radius}"
                        );
                        let is_boundary = dx == 0
                            || dx + 1 == rw
                            || dy == 0
                            || dy + 1 == rh
                            || get(&fill_fb, x - 1, y) != cyan
                            || get(&fill_fb, x + 1, y) != cyan
                            || get(&fill_fb, x, y - 1) != cyan
                            || get(&fill_fb, x, y + 1) != cyan;
                        assert!(
                            is_boundary,
                            "outline pixel ({dx},{dy}) is strictly interior for r={radius}"
                        );
                    }
                }
            }
            assert!(outline_count >= 2 * (rw + rh - 2) / 2);

            // Rgb565Canvas parity.
            let mut c_fill = vec![0x00u8; stride * h];
            let mut c_out = vec![0x00u8; stride * h];
            {
                let mut c1 = Rgb565Canvas::new(&mut c_fill, stride, w, h, Rgb565Order::Le);
                c1.fill_rounded_rect(rx, ry, rw, rh, radius, cyan);
                let mut c2 = Rgb565Canvas::new(&mut c_out, stride, w, h, Rgb565Order::Le);
                c2.rounded_rect(rx, ry, rw, rh, radius, border);
            }
            assert_eq!(c_fill, fill_fb);
            assert_eq!(c_out, out_fb);
        }

        // Edge clipping (partially off-screen & tiny sizes).
        let mut clip_fb = vec![0x00u8; stride * h];
        fill_rounded_rect_rgb565(&mut clip_fb, stride, w, h, w - 5, h - 5, 20, 20, 6, cyan);
        draw_rounded_rect_rgb565(&mut clip_fb, stride, w, h, w - 5, h - 5, 20, 20, 6, border);
        fill_rounded_rect_rgb565(&mut clip_fb, stride, w, h, 0, 0, 1, 1, 5, cyan);
        draw_rounded_rect_rgb565(&mut clip_fb, stride, w, h, 0, 0, 1, 1, 5, border);
    }

    #[test]
    fn pill_badge_crosshair_and_rgb565_to_r8_match_oracles_and_canvas() {
        let w = 160usize;
        let h = 48usize;
        let stride = w * 2 + 6;
        let bg = rgb565_le(32, 64, 96);
        let pill_bg = rgb565_le(16, 128, 64);
        let border = rgb565_le(220, 240, 255);
        let fg = rgb565_le(255, 255, 255);
        let red = rgb565_le(248, 32, 32);

        // 1. Auto-sized solid pill badge + translucent pill badge (LE & BE) + Canvas parity.
        let solid_style = PillBadgeStyle::solid(pill_bg, Some(border), fg, 1);
        let trans_style = PillBadgeStyle::translucent(
            rgb565_le(0, 0, 0),
            BlendAlpha::Half,
            Rgb565Order::Le,
            Some(border),
            fg,
            1,
        );
        let mut fb1 = vec![0u8; stride * h];
        let mut fb2 = vec![0u8; stride * h];
        fill_rect_rgb565(&mut fb1, stride, w, h, 0, 0, w, h, bg);
        fill_rect_rgb565(&mut fb2, stride, w, h, 0, 0, w, h, bg);

        let (bw1, bh1) =
            draw_pill_badge_rgb565(&mut fb1, stride, w, h, 6, 8, 0, 0, "LIVE", solid_style);
        assert_eq!((bw1, bh1), (4 * 8 + 12, 8 + 6));
        let (bw2, bh2) = draw_pill_badge_rgb565(
            &mut fb1,
            stride,
            w,
            h,
            6 + bw1 + 6,
            8,
            0,
            0,
            "16H5",
            trans_style,
        );
        assert_eq!((bw2, bh2), (4 * 8 + 12, 8 + 6));
        // Crosshairs: solid cross (gap=0), open-aperture w/ dot (gap=4), and partially off-screen.
        draw_crosshair_rgb565(&mut fb1, stride, w, h, 130, 24, 10, 0, 1, false, red);
        draw_crosshair_rgb565(&mut fb1, stride, w, h, 130, 24, 12, 4, 2, true, fg);
        draw_crosshair_rgb565(&mut fb1, stride, w, h, -2, -2, 8, 2, 1, true, red);

        {
            let mut c = Rgb565Canvas::new(&mut fb2, stride, w, h, Rgb565Order::Le);
            assert_eq!(c.pill_badge(6, 8, 0, 0, "LIVE", solid_style), (bw1, bh1));
            assert_eq!(
                c.pill_badge(6 + bw1 + 6, 8, 0, 0, "16H5", trans_style),
                (bw2, bh2)
            );
            c.crosshair(130, 24, 10, 0, 1, false, red);
            c.crosshair(130, 24, 12, 4, 2, true, fg);
            c.crosshair(-2, -2, 8, 2, 1, true, red);
        }
        assert_eq!(fb1, fb2);

        // Verify solid pill corner is untouched bg, text fg is present inside, and translucent
        // pill darkened bg inside.
        let get = |buf: &[u8], x: usize, y: usize| -> [u8; 2] {
            let o = y * stride + x * 2;
            [buf[o], buf[o + 1]]
        };
        assert_eq!(
            get(&fb1, 6, 8),
            bg,
            "pill top-left corner should be rounded off"
        );
        let mut fg_count = 0usize;
        for y in 8..8 + bh1 {
            for x in 6..6 + bw1 {
                if get(&fb1, x, y) == fg {
                    fg_count += 1;
                }
            }
        }
        assert!(
            fg_count > 20,
            "expected centered text pixels inside pill, got {fg_count}"
        );

        // Verify open-aperture crosshair leaves gap pixels untouched around center when center_dot=false.
        let mut ch_fb = vec![0u8; stride * h];
        fill_rect_rgb565(&mut ch_fb, stride, w, h, 0, 0, w, h, bg);
        draw_crosshair_rgb565(&mut ch_fb, stride, w, h, 40, 20, 10, 3, 1, false, red);
        assert_eq!(get(&ch_fb, 40, 20), bg);
        assert_eq!(get(&ch_fb, 42, 20), bg);
        assert_eq!(get(&ch_fb, 43, 20), red);
        assert_eq!(get(&ch_fb, 50, 20), red);
        assert_eq!(get(&ch_fb, 51, 20), bg);
        assert_eq!(get(&ch_fb, 40, 17), red);
        assert_eq!(get(&ch_fb, 40, 18), bg);

        // 2. rgb565_{le,be}_to_r8_band aliases match rgb565_{le,be}_to_luma_band bit-for-bit across
        // odd widths (1..=19) and split bands.
        for rw in [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 17] {
            let rh = 5usize;
            let src_s = rw * 2 + 4;
            let dst_s = rw + 3;
            let src: std::vec::Vec<u8> = (0..src_s * rh)
                .map(|i| ((i * 53 + 11) & 0xFF) as u8)
                .collect();
            let mut a_le = vec![0xAAu8; dst_s * rh];
            let mut b_le = vec![0xAAu8; dst_s * rh];
            let mut a_be = vec![0xBBu8; dst_s * rh];
            let mut b_be = vec![0xBBu8; dst_s * rh];
            rgb565_le_to_luma_band(&src, src_s, &mut a_le, dst_s, rw, 0..rh);
            rgb565_le_to_r8_band(&src, src_s, &mut b_le, dst_s, rw, 0..rh);
            rgb565_be_to_luma_band(&src, src_s, &mut a_be, dst_s, rw, 0..rh);
            rgb565_be_to_r8_band(&src, src_s, &mut b_be, dst_s, rw, 0..rh);
            assert_eq!(a_le, b_le);
            assert_eq!(a_be, b_be);
        }
    }

    #[test]
    fn r8_threshold_crop_scale_and_tag_overlay_match_oracles_and_split_bands() {
        // 1. r8_threshold_to_rgb565_band: Binary & Overlay (LE + BE, all BlendAlpha) + split bands.
        for &(w, h) in &[(0usize, 3usize), (1, 1), (3, 5), (7, 5), (19, 11)] {
            let src_s = w + 3;
            let dst_s = w * 2 + 6;
            let src: std::vec::Vec<u8> = (0..src_s * h)
                .map(|i| ((i * 37 + 13) & 0xFF) as u8)
                .collect();
            let base_fb: std::vec::Vec<u8> = (0..dst_s * h)
                .map(|i| ((i * 29 + 5) & 0xFF) as u8)
                .collect();
            let thr = 120u8;

            // Binary mode oracle.
            let fg = rgb565_le(0, 255, 128);
            let bg = rgb565_le(16, 16, 24);
            let mut want_bin = base_fb.clone();
            for y in 0..h {
                for x in 0..w {
                    let px = if src[y * src_s + x] >= thr { fg } else { bg };
                    want_bin[y * dst_s + x * 2] = px[0];
                    want_bin[y * dst_s + x * 2 + 1] = px[1];
                }
            }
            let mut got_bin = base_fb.clone();
            r8_threshold_to_rgb565_band(
                &src,
                src_s,
                &mut got_bin,
                dst_s,
                w,
                thr,
                ThresholdMode::Binary { fg, bg },
                0..h,
            );
            assert_eq!(got_bin, want_bin, "binary threshold {w}x{h}");

            // Overlay mode oracle across LE/BE and all alphas.
            for order in [Rgb565Order::Le, Rgb565Order::Be] {
                let ov_col = order.rgb(255, 64, 0);
                for alpha in [
                    BlendAlpha::Quarter,
                    BlendAlpha::Half,
                    BlendAlpha::ThreeQuarters,
                ] {
                    let mut want_ov = base_fb.clone();
                    for y in 0..h {
                        for x in 0..w {
                            if src[y * src_s + x] >= thr {
                                match order {
                                    Rgb565Order::Le => blend_rect_rgb565_le(
                                        &mut want_ov,
                                        dst_s,
                                        w,
                                        h,
                                        x,
                                        y,
                                        1,
                                        1,
                                        ov_col,
                                        alpha,
                                    ),
                                    Rgb565Order::Be => blend_rect_rgb565_be(
                                        &mut want_ov,
                                        dst_s,
                                        w,
                                        h,
                                        x,
                                        y,
                                        1,
                                        1,
                                        ov_col,
                                        alpha,
                                    ),
                                }
                            }
                        }
                    }
                    let mut got_ov = base_fb.clone();
                    let mode = ThresholdMode::Overlay {
                        color: ov_col,
                        alpha,
                        order,
                    };
                    r8_threshold_to_rgb565_band(
                        &src,
                        src_s,
                        &mut got_ov,
                        dst_s,
                        w,
                        thr,
                        mode,
                        0..h,
                    );
                    assert_eq!(got_ov, want_ov, "overlay {w}x{h} {order:?} {alpha:?}");

                    if h >= 3 {
                        let s1 = 1usize;
                        let s2 = h / 2 + 1;
                        let mut sp = base_fb.clone();
                        let (b0, rest) = sp.split_at_mut(s1 * dst_s);
                        let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_s);
                        r8_threshold_to_rgb565_band(&src, src_s, b0, dst_s, w, thr, mode, 0..s1);
                        r8_threshold_to_rgb565_band(&src, src_s, b1, dst_s, w, thr, mode, s1..s2);
                        r8_threshold_to_rgb565_band(&src, src_s, b2, dst_s, w, thr, mode, s2..h);
                        assert_eq!(sp, want_ov);
                    }
                }
            }
        }

        // 2. crop_scale_r8_band & crop_scale_rgb565_band: DDA oracle, ROI clipping, zoom-in &
        // zoom-out, and 3-way split band parity.
        let sw = 33usize;
        let sh = 25usize;
        let r8_ss = sw + 5;
        let rgb_ss = sw * 2 + 6;
        let r8_src: std::vec::Vec<u8> = (0..r8_ss * sh)
            .map(|i| ((i * 43 + 7) & 0xFF) as u8)
            .collect();
        let rgb_src: std::vec::Vec<u8> = (0..rgb_ss * sh)
            .map(|i| ((i * 31 + 19) & 0xFF) as u8)
            .collect();

        for &(roi, dw, dh) in &[
            (CanvasRect::new(5, 3, 17, 13), 29usize, 21usize), // zoom-in odd ROI
            (CanvasRect::new(2, 4, 29, 19), 11, 7),            // zoom-out
            (CanvasRect::new(25, 18, 20, 20), 16, 12),         // ROI clipped at bottom-right edge
        ] {
            let rx0 = roi.x.min(sw);
            let ry0 = roi.y.min(sh);
            let cw = roi.right().min(sw) - rx0;
            let ch = roi.bottom().min(sh) - ry0;
            let (xi, xs) = dda_q16_params(cw, dw);
            let (yi, ys) = dda_q16_params(ch, dh);

            let r8_ds = dw + 3;
            let rgb_ds = dw * 2 + 4;
            let mut want_r8 = vec![0xAAu8; r8_ds * dh];
            let mut want_rgb = vec![0xBBu8; rgb_ds * dh];
            for dy in 0..dh {
                let sy = ry0 + ((yi + dy as u32 * ys) >> 16) as usize;
                for dx in 0..dw {
                    let sx = rx0 + ((xi + dx as u32 * xs) >> 16) as usize;
                    want_r8[dy * r8_ds + dx] = r8_src[sy * r8_ss + sx];
                    let so = sy * rgb_ss + sx * 2;
                    let do_ = dy * rgb_ds + dx * 2;
                    want_rgb[do_] = rgb_src[so];
                    want_rgb[do_ + 1] = rgb_src[so + 1];
                }
            }

            let mut got_r8 = vec![0xAAu8; r8_ds * dh];
            let mut got_rgb = vec![0xBBu8; rgb_ds * dh];
            crop_scale_r8_band(
                &r8_src,
                r8_ss,
                sw,
                sh,
                roi,
                &mut got_r8,
                r8_ds,
                dw,
                dh,
                0..dh,
            );
            crop_scale_rgb565_band(
                &rgb_src,
                rgb_ss,
                sw,
                sh,
                roi,
                &mut got_rgb,
                rgb_ds,
                dw,
                dh,
                0..dh,
            );
            assert_eq!(got_r8, want_r8);
            assert_eq!(got_rgb, want_rgb);

            // 3-way split parity.
            let s1 = 2usize;
            let s2 = dh / 2 + 1;
            let mut sp_r8 = vec![0xAAu8; r8_ds * dh];
            let mut sp_rgb = vec![0xBBu8; rgb_ds * dh];
            {
                let (b0, r) = sp_r8.split_at_mut(s1 * r8_ds);
                let (b1, b2) = r.split_at_mut((s2 - s1) * r8_ds);
                crop_scale_r8_band(&r8_src, r8_ss, sw, sh, roi, b0, r8_ds, dw, dh, 0..s1);
                crop_scale_r8_band(&r8_src, r8_ss, sw, sh, roi, b1, r8_ds, dw, dh, s1..s2);
                crop_scale_r8_band(&r8_src, r8_ss, sw, sh, roi, b2, r8_ds, dw, dh, s2..dh);
            }
            {
                let (b0, r) = sp_rgb.split_at_mut(s1 * rgb_ds);
                let (b1, b2) = r.split_at_mut((s2 - s1) * rgb_ds);
                crop_scale_rgb565_band(&rgb_src, rgb_ss, sw, sh, roi, b0, rgb_ds, dw, dh, 0..s1);
                crop_scale_rgb565_band(&rgb_src, rgb_ss, sw, sh, roi, b1, rgb_ds, dw, dh, s1..s2);
                crop_scale_rgb565_band(&rgb_src, rgb_ss, sw, sh, roi, b2, rgb_ds, dw, dh, s2..dh);
            }
            assert_eq!(sp_r8, want_r8);
            assert_eq!(sp_rgb, want_rgb);
        }

        // 3. draw_tag_overlay_rgb565 & Rgb565Canvas::tag_overlay (interior + top-edge flip +
        // off-screen corner clipping).
        for order in [Rgb565Order::Le, Rgb565Order::Be] {
            let fw = 128usize;
            let fh = 96usize;
            let fs = fw * 2 + 4;
            let bg = order.rgb(24, 32, 48);
            let style = TagOverlayStyle::default_for_order(order, 1);

            let mut fb1 = vec![0u8; fs * fh];
            let mut fb2 = vec![0u8; fs * fh];
            fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, bg);
            fill_rect_rgb565(&mut fb2, fs, fw, fh, 0, 0, fw, fh, bg);

            // Centered tag + top-right clipped tag (forces badge flip below quad & right-edge X clamping).
            let q_center = [(40, 34), (84, 30), (88, 70), (36, 74)];
            let q_top = [(102, 2), (130, 0), (132, 20), (104, 22)];
            draw_tag_overlay_rgb565(&mut fb1, fs, fw, fh, q_center, "ID:42", style);
            draw_tag_overlay_rgb565(&mut fb1, fs, fw, fh, q_top, "EDGE", style);

            {
                let mut c = Rgb565Canvas::new(&mut fb2, fs, fw, fh, order);
                c.tag_overlay(q_center, "ID:42", style);
                c.tag_overlay(q_top, "EDGE", style);
            }
            assert_eq!(fb1, fb2, "tag_overlay Canvas parity failed for {order:?}");

            // Confirm corner 0 accent, quad green, and crosshair amber were all rendered.
            let c0_off = 34 * fs + 40 * 2;
            assert_eq!([fb1[c0_off], fb1[c0_off + 1]], style.corner0_color.unwrap());
            let mut seen_green = false;
            let mut seen_amber = false;
            let amber = style.crosshair.unwrap().3;
            for y in 0..fh {
                for x in 0..fw {
                    let px = [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]];
                    if px == style.quad_color {
                        seen_green = true;
                    }
                    if px == amber {
                        seen_amber = true;
                    }
                }
            }
            assert!(seen_green && seen_amber);
        }
    }

    #[test]
    fn arrow_axes_2d_rgb888_to_r8_and_rgb565_to_rgb888_match_oracles() {
        // 1. draw_arrow_rgb565 & draw_axes_2d_rgb565 + Rgb565Canvas parity + off-screen clip.
        for order in [Rgb565Order::Le, Rgb565Order::Be] {
            let fw = 128usize;
            let fh = 96usize;
            let fs = fw * 2 + 4;
            let bg = order.rgb(16, 20, 28);
            let style = Axes2dStyle::default_for_order(order, 1);

            let mut fb1 = vec![0u8; fs * fh];
            let mut fb2 = vec![0u8; fs * fh];
            fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, bg);
            fill_rect_rgb565(&mut fb2, fs, fw, fh, 0, 0, fw, fh, bg);

            let origin = (64, 52);
            let x_tip = (100, 48);
            let y_tip = (58, 16);
            let z_tip = (38, 72);
            draw_axes_2d_rgb565(&mut fb1, fs, fw, fh, origin, x_tip, y_tip, z_tip, style);
            // Edge-clipped & degenerate zero-length arrow safety.
            draw_arrow_rgb565(&mut fb1, fs, fw, fh, -10, -10, 20, 12, 2, 6, style.x_color);
            draw_arrow_rgb565(&mut fb1, fs, fw, fh, 10, 10, 10, 10, 2, 6, style.y_color);

            {
                let mut c = Rgb565Canvas::new(&mut fb2, fs, fw, fh, order);
                c.axes_2d(origin, x_tip, y_tip, z_tip, style);
                c.arrow(-10, -10, 20, 12, 2, 6, style.x_color);
                c.arrow(10, 10, 10, 10, 2, 6, style.y_color);
            }
            assert_eq!(fb1, fb2, "axes_2d Canvas parity failed for {order:?}");

            // Confirm X/Y/Z colors and origin pivot pixel are all rendered.
            let get = |x: usize, y: usize| [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]];
            assert_eq!(get(64, 52), style.origin_color.unwrap());
            assert_eq!(get(100, 48), style.x_color);
            assert_eq!(get(58, 16), style.y_color);
            assert_eq!(get(38, 72), style.z_color);
        }

        // 2. rgb888_to_r8_band: exact BT.601 full-range oracle across odd widths & split bands.
        for &(w, h) in &[(0usize, 3usize), (1, 1), (3, 5), (7, 5), (19, 11)] {
            let src_s = w * 3 + 5;
            let dst_s = w + 3;
            let src: std::vec::Vec<u8> = (0..src_s * h)
                .map(|i| ((i * 47 + 13) & 0xFF) as u8)
                .collect();
            let mut want = vec![0xAAu8; dst_s * h];
            for y in 0..h {
                for x in 0..w {
                    let o = y * src_s + x * 3;
                    want[y * dst_s + x] = ((src[o] as u32 * 77
                        + src[o + 1] as u32 * 150
                        + src[o + 2] as u32 * 29
                        + 128)
                        >> 8) as u8;
                }
            }
            let mut got = vec![0xAAu8; dst_s * h];
            rgb888_to_r8_band(&src, src_s, &mut got, dst_s, w, 0..h);
            assert_eq!(got, want, "rgb888_to_r8 {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = h / 2 + 1;
                let mut sp = vec![0xAAu8; dst_s * h];
                let (b0, r) = sp.split_at_mut(s1 * dst_s);
                let (b1, b2) = r.split_at_mut((s2 - s1) * dst_s);
                rgb888_to_r8_band(&src, src_s, b0, dst_s, w, 0..s1);
                rgb888_to_r8_band(&src, src_s, b1, dst_s, w, s1..s2);
                rgb888_to_r8_band(&src, src_s, b2, dst_s, w, s2..h);
                assert_eq!(sp, want);
            }
        }

        // 3. Exhaustive 65,536-code check of rgb565_{le,be}_to_rgb888_row + exact round-trip back
        // to RGB565 + odd-width band check!
        let mut all_le = vec![0u8; 65536 * 2];
        let mut all_be = vec![0u8; 65536 * 2];
        let mut want_888 = vec![0u8; 65536 * 3];
        for code in 0..65536usize {
            let px = code as u16;
            let le = px.to_le_bytes();
            let be = px.to_be_bytes();
            all_le[code * 2] = le[0];
            all_le[code * 2 + 1] = le[1];
            all_be[code * 2] = be[0];
            all_be[code * 2 + 1] = be[1];
            let r5 = ((px >> 11) & 0x1F) as u8;
            let g6 = ((px >> 5) & 0x3F) as u8;
            let b5 = (px & 0x1F) as u8;
            want_888[code * 3] = (r5 << 3) | (r5 >> 2);
            want_888[code * 3 + 1] = (g6 << 2) | (g6 >> 4);
            want_888[code * 3 + 2] = (b5 << 3) | (b5 >> 2);
        }
        let mut got_le = vec![0u8; 65536 * 3];
        let mut got_be = vec![0u8; 65536 * 3];
        rgb565_le_to_rgb888_row(&all_le, &mut got_le, 65536);
        rgb565_be_to_rgb888_row(&all_be, &mut got_be, 65536);
        assert_eq!(got_le, want_888);
        assert_eq!(got_be, want_888);

        // Lossless round-trip RGB565 -> RGB888 -> RGB565 across all 65,536 codes!
        let mut rt_le = vec![0u8; 65536 * 2];
        rgb888_to_rgb565_le_row(&got_le, &mut rt_le, 65536);
        assert_eq!(rt_le, all_le);

        // Odd width (17x5) band check.
        let (ow, oh) = (17usize, 5usize);
        let mut b_out = vec![0u8; ow * 3 * oh];
        rgb565_le_to_rgb888_band(&all_le, ow * 2, &mut b_out, ow * 3, ow, 0..oh);
        assert_eq!(&b_out[..ow * 3 * oh], &want_888[..ow * 3 * oh]);
    }

    #[test]
    fn bayer_dither_yuyv_dual_output_and_grid_match_oracles_and_split_bands() {
        // 1. 4x4 ordered Bayer dithering RGB888 -> RGB565 LE/BE: exact oracle, 0-noise black/white,
        // unbiased intermediate mean over 4x4 block, and 3-way split parity.
        for &(w, h) in &[(0usize, 4usize), (1, 1), (3, 5), (7, 9), (19, 13)] {
            let src_s = w * 3 + 5;
            let dst_s = w * 2 + 6;
            let src: std::vec::Vec<u8> = (0..src_s * h)
                .map(|i| ((i * 59 + 17) & 0xFF) as u8)
                .collect();
            let mut want_le = vec![0xAAu8; dst_s * h];
            let mut want_be = vec![0xBBu8; dst_s * h];
            for y in 0..h {
                for x in 0..w {
                    let b = BAYER_4X4[y & 3][x & 3];
                    let o = y * src_s + x * 3;
                    let px = pack_rgb565_dither_one(src[o], src[o + 1], src[o + 2], b >> 1, b >> 2);
                    let le = px.to_le_bytes();
                    let be = px.to_be_bytes();
                    want_le[y * dst_s + x * 2] = le[0];
                    want_le[y * dst_s + x * 2 + 1] = le[1];
                    want_be[y * dst_s + x * 2] = be[0];
                    want_be[y * dst_s + x * 2 + 1] = be[1];
                }
            }
            let mut got_le = vec![0xAAu8; dst_s * h];
            let mut got_be = vec![0xBBu8; dst_s * h];
            rgb888_to_rgb565_le_dither_band(&src, src_s, &mut got_le, dst_s, w, 0..h);
            rgb888_to_rgb565_be_dither_band(&src, src_s, &mut got_be, dst_s, w, 0..h);
            assert_eq!(got_le, want_le, "dither LE {w}x{h}");
            assert_eq!(got_be, want_be, "dither BE {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = h / 2 + 1;
                let mut sp_le = vec![0xAAu8; dst_s * h];
                let mut sp_be = vec![0xBBu8; dst_s * h];
                {
                    let (b0, r) = sp_le.split_at_mut(s1 * dst_s);
                    let (b1, b2) = r.split_at_mut((s2 - s1) * dst_s);
                    rgb888_to_rgb565_le_dither_band(&src, src_s, b0, dst_s, w, 0..s1);
                    rgb888_to_rgb565_le_dither_band(&src, src_s, b1, dst_s, w, s1..s2);
                    rgb888_to_rgb565_le_dither_band(&src, src_s, b2, dst_s, w, s2..h);
                }
                {
                    let (b0, r) = sp_be.split_at_mut(s1 * dst_s);
                    let (b1, b2) = r.split_at_mut((s2 - s1) * dst_s);
                    rgb888_to_rgb565_be_dither_band(&src, src_s, b0, dst_s, w, 0..s1);
                    rgb888_to_rgb565_be_dither_band(&src, src_s, b1, dst_s, w, s1..s2);
                    rgb888_to_rgb565_be_dither_band(&src, src_s, b2, dst_s, w, s2..h);
                }
                assert_eq!(sp_le, want_le);
                assert_eq!(sp_be, want_be);
            }
        }
        // Check pure black & pure white have 0 dither noise, and mid-step (R=4, G=2, B=4) rounds up
        // on exactly 8 of 16 pixels in a 4x4 block (exact 50% duty cycle!).
        let mid_4x4 = [4u8, 2, 4].repeat(16);
        let mut mid_out = vec![0u8; 16 * 2];
        rgb888_to_rgb565_le_dither_band(&mid_4x4, 12, &mut mid_out, 8, 4, 0..4);
        let mut r_hi = 0usize;
        let mut g_hi = 0usize;
        let mut b_hi = 0usize;
        for px in mid_out.as_chunks::<2>().0 {
            let v = u16::from_le_bytes(*px);
            r_hi += usize::from((v >> 11) > 0);
            g_hi += usize::from(((v >> 5) & 0x3F) > 0);
            b_hi += usize::from((v & 0x1F) > 0);
        }
        assert_eq!((r_hi, g_hi, b_hi), (8, 8, 8));

        // 2. 1-pass dual-output yuyv_to_rgb565_{le,be}_and_r8_band: bit-exact match with running
        // yuyv_to_rgb565_{le,be}_row + yuyv_to_luma_row separately, plus 3-way split parity.
        for &(w, h) in &[(0usize, 3usize), (1, 1), (2, 3), (3, 5), (7, 5), (19, 11)] {
            let src_s = w.div_ceil(2) * 4 + 4;
            let rgb_s = w * 2 + 6;
            let r8_s = w + 5;
            let src: std::vec::Vec<u8> = (0..src_s * h)
                .map(|i| ((i * 41 + 9) & 0xFF) as u8)
                .collect();

            let mut ref_le = vec![0xAAu8; rgb_s * h];
            let mut ref_be = vec![0xBBu8; rgb_s * h];
            let mut ref_y = vec![0xCCu8; r8_s * h];
            for y in 0..h {
                yuyv_to_rgb565_le_row(&src[y * src_s..], &mut ref_le[y * rgb_s..], w);
                yuyv_to_rgb565_be_row(&src[y * src_s..], &mut ref_be[y * rgb_s..], w);
                yuyv_to_luma_row(&src[y * src_s..], &mut ref_y[y * r8_s..], w);
            }

            let mut got_le = vec![0xAAu8; rgb_s * h];
            let mut got_y_le = vec![0xCCu8; r8_s * h];
            yuyv_to_rgb565_le_and_r8_band(
                &src,
                src_s,
                &mut got_le,
                rgb_s,
                &mut got_y_le,
                r8_s,
                w,
                0..h,
            );
            assert_eq!(got_le, ref_le);
            assert_eq!(got_y_le, ref_y);

            let mut got_be = vec![0xBBu8; rgb_s * h];
            let mut got_y_be = vec![0xCCu8; r8_s * h];
            yuyv_to_rgb565_be_and_r8_band(
                &src,
                src_s,
                &mut got_be,
                rgb_s,
                &mut got_y_be,
                r8_s,
                w,
                0..h,
            );
            assert_eq!(got_be, ref_be);
            assert_eq!(got_y_be, ref_y);

            if h >= 3 {
                let s1 = 1usize;
                let s2 = h / 2 + 1;
                let mut sp_rgb = vec![0xAAu8; rgb_s * h];
                let mut sp_y = vec![0xCCu8; r8_s * h];
                let (r0, rr) = sp_rgb.split_at_mut(s1 * rgb_s);
                let (r1, r2) = rr.split_at_mut((s2 - s1) * rgb_s);
                let (y0, yr) = sp_y.split_at_mut(s1 * r8_s);
                let (y1, y2) = yr.split_at_mut((s2 - s1) * r8_s);
                yuyv_to_rgb565_le_and_r8_band(&src, src_s, r0, rgb_s, y0, r8_s, w, 0..s1);
                yuyv_to_rgb565_le_and_r8_band(&src, src_s, r1, rgb_s, y1, r8_s, w, s1..s2);
                yuyv_to_rgb565_le_and_r8_band(&src, src_s, r2, rgb_s, y2, r8_s, w, s2..h);
                assert_eq!(sp_rgb, ref_le);
                assert_eq!(sp_y, ref_y);
            }
        }

        // 3. draw_grid_rgb565 & Rgb565Canvas::grid: dotted, dashed, solid, clipping, zero outside bleed.
        let fw = 96usize;
        let fh = 64usize;
        let fs = fw * 2 + 4;
        let bg = rgb565_le(12, 16, 24);
        let grid_col = rgb565_le(56, 68, 84);
        for style in [
            GridStyle::dotted(grid_col, 4, 4),
            GridStyle::dashed(grid_col, 4, 3),
            GridStyle {
                color: grid_col,
                h_divisions: 2,
                v_divisions: 2,
                dash_on: 4,
                dash_off: 0,
            },
        ] {
            let mut fb1 = vec![0u8; fs * fh];
            let mut fb2 = vec![0u8; fs * fh];
            fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, bg);
            fill_rect_rgb565(&mut fb2, fs, fw, fh, 0, 0, fw, fh, bg);
            draw_grid_rgb565(&mut fb1, fs, fw, fh, 8, 6, 80, 48, style);
            {
                let mut c = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
                c.grid(8, 6, 80, 48, style);
            }
            assert_eq!(fb1, fb2);

            // Confirm pixels outside (8..88, 6..54) are untouched bg and interior gridlines exist.
            let mut lit = 0usize;
            for y in 0..fh {
                for x in 0..fw {
                    let px = [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]];
                    if !(8..88).contains(&x) || !(6..54).contains(&y) {
                        assert_eq!(px, bg, "grid leaked at ({x},{y})");
                    } else if px == grid_col {
                        lit += 1;
                    }
                }
            }
            assert!(lit > 30, "expected lit gridline pixels, got {lit}");
        }
        // Partially off-screen clipping safety.
        let mut clip_fb = vec![0u8; fs * fh];
        draw_grid_rgb565(
            &mut clip_fb,
            fs,
            fw,
            fh,
            fw - 10,
            fh - 10,
            40,
            40,
            GridStyle::dotted(grid_col, 4, 4),
        );
    }

    #[test]
    fn box_downscale_2x_uyvy_dual_output_and_kv_meter_rows_match_oracles() {
        // 1. box_downscale_rgb565_{le,be}_2x_band aliases match box2_rgb565_{le,be}_band & split bands.
        let (dw, dh) = (17usize, 9usize);
        let (sw, sh) = (dw * 2, dh * 2);
        let src_s = sw * 2 + 4;
        let dst_s = dw * 2 + 6;
        let src: std::vec::Vec<u8> = (0..src_s * sh)
            .map(|i| ((i * 53 + 17) & 0xFF) as u8)
            .collect();
        let mut ref_le = vec![0xAAu8; dst_s * dh];
        let mut got_le = vec![0xAAu8; dst_s * dh];
        let mut ref_be = vec![0xBBu8; dst_s * dh];
        let mut got_be = vec![0xBBu8; dst_s * dh];
        box2_rgb565_le_band(&src, src_s, &mut ref_le, dst_s, dw, 0..dh);
        box_downscale_rgb565_le_2x_band(&src, src_s, &mut got_le, dst_s, dw, 0..dh);
        box2_rgb565_be_band(&src, src_s, &mut ref_be, dst_s, dw, 0..dh);
        box_downscale_rgb565_be_2x_band(&src, src_s, &mut got_be, dst_s, dw, 0..dh);
        assert_eq!(got_le, ref_le);
        assert_eq!(got_be, ref_be);

        // 2. 1-pass dual-output uyvy_to_rgb565_{le,be}_and_r8_band: bit-exact with separate
        // uyvy_to_rgb565 + uyvy_to_luma across odd widths and 3-way band splits.
        for &(w, h) in &[(0usize, 3usize), (1, 1), (2, 3), (3, 5), (7, 5), (19, 11)] {
            let ss = w.div_ceil(2) * 4 + 4;
            let rgb_s = w * 2 + 6;
            let r8_s = w + 5;
            let uyvy: std::vec::Vec<u8> =
                (0..ss * h).map(|i| ((i * 43 + 11) & 0xFF) as u8).collect();

            let mut want_le = vec![0xAAu8; rgb_s * h];
            let mut want_be = vec![0xBBu8; rgb_s * h];
            let mut want_y = vec![0xCCu8; r8_s * h];
            for y in 0..h {
                uyvy_to_rgb565_le_row(&uyvy[y * ss..], &mut want_le[y * rgb_s..], w);
                uyvy_to_rgb565_be_row(&uyvy[y * ss..], &mut want_be[y * rgb_s..], w);
                uyvy_to_luma_row(&uyvy[y * ss..], &mut want_y[y * r8_s..], w);
            }

            let mut out_le = vec![0xAAu8; rgb_s * h];
            let mut out_y_le = vec![0xCCu8; r8_s * h];
            uyvy_to_rgb565_le_and_r8_band(
                &uyvy,
                ss,
                &mut out_le,
                rgb_s,
                &mut out_y_le,
                r8_s,
                w,
                0..h,
            );
            assert_eq!(out_le, want_le);
            assert_eq!(out_y_le, want_y);

            let mut out_be = vec![0xBBu8; rgb_s * h];
            let mut out_y_be = vec![0xCCu8; r8_s * h];
            uyvy_to_rgb565_be_and_r8_band(
                &uyvy,
                ss,
                &mut out_be,
                rgb_s,
                &mut out_y_be,
                r8_s,
                w,
                0..h,
            );
            assert_eq!(out_be, want_be);
            assert_eq!(out_y_be, want_y);

            if h >= 3 {
                let s1 = 1usize;
                let s2 = h / 2 + 1;
                let mut sp_rgb = vec![0xBBu8; rgb_s * h];
                let mut sp_y = vec![0xCCu8; r8_s * h];
                let (r0, rr) = sp_rgb.split_at_mut(s1 * rgb_s);
                let (r1, r2) = rr.split_at_mut((s2 - s1) * rgb_s);
                let (y0, yr) = sp_y.split_at_mut(s1 * r8_s);
                let (y1, y2) = yr.split_at_mut((s2 - s1) * r8_s);
                uyvy_to_rgb565_be_and_r8_band(&uyvy, ss, r0, rgb_s, y0, r8_s, w, 0..s1);
                uyvy_to_rgb565_be_and_r8_band(&uyvy, ss, r1, rgb_s, y1, r8_s, w, s1..s2);
                uyvy_to_rgb565_be_and_r8_band(&uyvy, ss, r2, rgb_s, y2, r8_s, w, s2..h);
                assert_eq!(sp_rgb, want_be);
                assert_eq!(sp_y, want_y);
            }
        }

        // 3. draw_kv_row_rgb565 & draw_meter_row_rgb565 + Rgb565Canvas parity + threshold colors
        // + narrow-screen label clipping without colliding with right-aligned value.
        let fw = 172usize;
        let fh = 64usize;
        let fs = fw * 2 + 4;
        let bg = rgb565_le(12, 16, 24);
        let warn = rgb565_le(255, 192, 0);
        let crit = rgb565_le(248, 48, 48);

        let kv_style = KvRowStyle {
            bg: Some(bg),
            ..KvRowStyle::default_for_order(Rgb565Order::Le, 1)
        };
        let meter_style = MeterRowStyle {
            bg: Some(bg),
            warn_threshold: Some((70, warn)),
            crit_threshold: Some((90, crit)),
            label_w: 36,
            value_w: 36,
            ..MeterRowStyle::default_for_order(Rgb565Order::Le, 1)
        };

        let mut fb1 = vec![0x11u8; fs * fh];
        let mut fb2 = vec![0x11u8; fs * fh];
        draw_kv_row_rgb565(&mut fb1, fs, fw, fh, 4, 4, 164, 12, "FPS", "60.0", kv_style);
        draw_meter_row_rgb565(
            &mut fb1,
            fs,
            fw,
            fh,
            4,
            18,
            164,
            12,
            "CPU",
            50,
            100,
            "50%",
            meter_style,
        );
        draw_meter_row_rgb565(
            &mut fb1,
            fs,
            fw,
            fh,
            4,
            32,
            164,
            12,
            "TMP",
            78,
            100,
            "78C",
            meter_style,
        );
        draw_meter_row_rgb565(
            &mut fb1,
            fs,
            fw,
            fh,
            4,
            46,
            164,
            12,
            "RAM",
            95,
            100,
            "95%",
            meter_style,
        );

        {
            let mut c = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            c.kv_row(4, 4, 164, 12, "FPS", "60.0", kv_style);
            c.meter_row(4, 18, 164, 12, "CPU", 50, 100, "50%", meter_style);
            c.meter_row(4, 32, 164, 12, "TMP", 78, 100, "78C", meter_style);
            c.meter_row(4, 46, 164, 12, "RAM", 95, 100, "95%", meter_style);
        }
        assert_eq!(fb1, fb2);

        // Verify each meter row picked its exact tier color (normal green, warn amber, crit red).
        let row_has_color = |y0: usize, y1: usize, col: [u8; 2]| -> bool {
            for y in y0..y1 {
                for x in 40..130 {
                    if [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]] == col {
                        return true;
                    }
                }
            }
            false
        };
        assert!(row_has_color(18, 30, meter_style.fill));
        assert!(row_has_color(32, 44, warn));
        assert!(row_has_color(46, 58, crit));
        // Pixels outside x=4..168 stay untouched sentinel 0x11.
        assert_eq!([fb1[4 * fs], fb1[4 * fs + 1]], [0x11, 0x11]);
    }

    #[test]
    fn rgba_dither_r8_colormap_and_hud_card_match_oracles_and_split_bands() {
        // 1. rgba8888_to_rgb565_{le,be}_dither_band matches rgb888_to_rgb565_{le,be}_dither_band
        // bit-for-bit when alpha bytes are stripped, across odd widths & 3-way band splits.
        for &(w, h) in &[(0usize, 3usize), (1, 1), (3, 5), (7, 9), (19, 11)] {
            let rgba_s = w * 4 + 4;
            let rgb3_s = w * 3 + 3;
            let dst_s = w * 2 + 6;
            let mut rgba = vec![0xEEu8; rgba_s * h];
            let mut rgb3 = vec![0xDDu8; rgb3_s * h];
            for y in 0..h {
                for x in 0..w {
                    let r = ((x * 37 + y * 19 + 5) & 0xFF) as u8;
                    let g = ((x * 13 + y * 53 + 11) & 0xFF) as u8;
                    let b = ((x * 61 + y * 29 + 17) & 0xFF) as u8;
                    let a = ((x + y) & 0xFF) as u8;
                    let o4 = y * rgba_s + x * 4;
                    let o3 = y * rgb3_s + x * 3;
                    rgba[o4..o4 + 4].copy_from_slice(&[r, g, b, a]);
                    rgb3[o3..o3 + 3].copy_from_slice(&[r, g, b]);
                }
            }
            let mut want_le = vec![0xAAu8; dst_s * h];
            let mut got_le = vec![0xAAu8; dst_s * h];
            let mut want_be = vec![0xBBu8; dst_s * h];
            let mut got_be = vec![0xBBu8; dst_s * h];
            rgb888_to_rgb565_le_dither_band(&rgb3, rgb3_s, &mut want_le, dst_s, w, 0..h);
            rgba8888_to_rgb565_le_dither_band(&rgba, rgba_s, &mut got_le, dst_s, w, 0..h);
            rgb888_to_rgb565_be_dither_band(&rgb3, rgb3_s, &mut want_be, dst_s, w, 0..h);
            rgba8888_to_rgb565_be_dither_band(&rgba, rgba_s, &mut got_be, dst_s, w, 0..h);
            assert_eq!(got_le, want_le, "rgba dither LE {w}x{h}");
            assert_eq!(got_be, want_be, "rgba dither BE {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = h / 2 + 1;
                let mut sp = vec![0xAAu8; dst_s * h];
                let (b0, r) = sp.split_at_mut(s1 * dst_s);
                let (b1, b2) = r.split_at_mut((s2 - s1) * dst_s);
                rgba8888_to_rgb565_le_dither_band(&rgba, rgba_s, b0, dst_s, w, 0..s1);
                rgba8888_to_rgb565_le_dither_band(&rgba, rgba_s, b1, dst_s, w, s1..s2);
                rgba8888_to_rgb565_le_dither_band(&rgba, rgba_s, b2, dst_s, w, s2..h);
                assert_eq!(sp, want_le);
            }
        }

        // 2. Colormap presets (HEATMAP, VIRIDIS, TURBO) & r8_to_rgb565_{le,be}_colormap_band
        // bit-exact oracle + split parity + Canvas::colormap_r8.
        assert_eq!(COLORMAP_HEATMAP_RGB565[0], pack_rgb565(0, 0, 0));
        assert_eq!(COLORMAP_HEATMAP_RGB565[255], pack_rgb565(255, 255, 255));
        assert_eq!(COLORMAP_VIRIDIS_RGB565[0], pack_rgb565(68, 1, 84));
        assert_eq!(COLORMAP_VIRIDIS_RGB565[255], pack_rgb565(253, 231, 37));
        assert_eq!(COLORMAP_TURBO_RGB565[0], pack_rgb565(48, 18, 59));
        assert_eq!(COLORMAP_TURBO_RGB565[255], pack_rgb565(122, 4, 3));

        for &(w, h) in &[(0usize, 3usize), (1, 1), (3, 5), (7, 5), (19, 11)] {
            let src_s = w + 3;
            let dst_s = w * 2 + 6;
            let r8: std::vec::Vec<u8> = (0..src_s * h)
                .map(|i| ((i * 37 + 13) & 0xFF) as u8)
                .collect();
            for lut in [
                &COLORMAP_HEATMAP_RGB565,
                &COLORMAP_VIRIDIS_RGB565,
                &COLORMAP_TURBO_RGB565,
            ] {
                let mut want_le = vec![0xAAu8; dst_s * h];
                let mut want_be = vec![0xBBu8; dst_s * h];
                for y in 0..h {
                    for x in 0..w {
                        let px = lut[r8[y * src_s + x] as usize];
                        let le = px.to_le_bytes();
                        let be = px.to_be_bytes();
                        want_le[y * dst_s + x * 2] = le[0];
                        want_le[y * dst_s + x * 2 + 1] = le[1];
                        want_be[y * dst_s + x * 2] = be[0];
                        want_be[y * dst_s + x * 2 + 1] = be[1];
                    }
                }
                let mut got_le = vec![0xAAu8; dst_s * h];
                let mut got_be = vec![0xBBu8; dst_s * h];
                r8_to_rgb565_le_colormap_band(&r8, src_s, &mut got_le, dst_s, w, lut, 0..h);
                r8_to_rgb565_be_colormap_band(&r8, src_s, &mut got_be, dst_s, w, lut, 0..h);
                assert_eq!(got_le, want_le);
                assert_eq!(got_be, want_be);
            }
        }

        // 3. draw_card_rgb565 & Rgb565Canvas::card (1-call rounded card + title + status pill +
        // clipped inner sub_canvas that never mutates the outer border or header!).
        let fw = 200usize;
        let fh = 120usize;
        let fs = fw * 2 + 4;
        let sentinel = rgb565_le(192, 32, 160);
        let style = CardStyle::default_for_order(Rgb565Order::Le, 1);
        let badge = PillBadgeStyle::solid(
            rgb565_le(24, 144, 72),
            Some(rgb565_le(160, 255, 192)),
            rgb565_le(255, 255, 255),
            1,
        );
        let card_rect = CanvasRect::new(11, 9, 178, 102);

        let mut fb1 = vec![0u8; fs * fh];
        let mut fb2 = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
        fill_rect_rgb565(&mut fb2, fs, fw, fh, 0, 0, fw, fh, sentinel);

        let inner1 = draw_card_rgb565(
            &mut fb1,
            fs,
            fw,
            fh,
            card_rect.x,
            card_rect.y,
            card_rect.w,
            card_rect.h,
            "TELEMETRY",
            Some(("LIVE", badge)),
            style,
        );
        assert!(inner1.x > card_rect.x && inner1.y > card_rect.y);
        assert!(inner1.right() < card_rect.right() && inner1.bottom() < card_rect.bottom());
        // Direct-draw a meter row inside inner1.
        let mstyle = MeterRowStyle::default_for_order(Rgb565Order::Le, 1);
        draw_meter_row_rgb565(
            &mut fb1,
            fs,
            inner1.right(),
            inner1.bottom(),
            inner1.x,
            inner1.y,
            inner1.w,
            12,
            "CPU",
            64,
            100,
            "64%",
            mstyle,
        );

        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            let mut body = root.card(card_rect, "TELEMETRY", Some(("LIVE", badge)), style);
            assert_eq!(body.width(), inner1.w);
            assert_eq!(body.height(), inner1.h);
            body.meter_row(0, 0, body.width(), 12, "CPU", 64, 100, "64%", mstyle);
        }
        assert_eq!(fb1, fb2);
        // Outer corners of card_rect stayed untouched sentinel (rounded corners).
        assert_eq!(
            [
                fb1[card_rect.y * fs + card_rect.x * 2],
                fb1[card_rect.y * fs + card_rect.x * 2 + 1]
            ],
            sentinel
        );
    }

    #[test]
    fn blit_rgb565_colorkey_matches_scalar_and_band_split() {
        let key = rgb565_le(255, 0, 255);
        for w in 0..=19 {
            let mut src = vec![0u8; w * 2];
            let mut dst = vec![0u8; w * 2];
            let mut oracle = vec![0u8; w * 2];
            for x in 0..w {
                let dpx = rgb565_le(((x * 19) & 255) as u8, ((x * 37) & 255) as u8, 80);
                dst[x * 2..x * 2 + 2].copy_from_slice(&dpx);
                oracle[x * 2..x * 2 + 2].copy_from_slice(&dpx);
                // Mix all-key, mixed-pair, and opaque spans.
                let spx = if x % 5 == 0 || (4..8).contains(&x) {
                    key
                } else {
                    rgb565_le(((x * 53 + 11) & 255) as u8, 180, ((x * 29) & 255) as u8)
                };
                src[x * 2..x * 2 + 2].copy_from_slice(&spx);
                if spx != key {
                    oracle[x * 2..x * 2 + 2].copy_from_slice(&spx);
                }
            }
            blit_rgb565_colorkey_row(&src, &mut dst, w, key);
            assert_eq!(dst, oracle, "colorkey row mismatch for width={w}");
        }

        // Band split parity + padded strides + Rgb565Canvas::blit_colorkey clipping on sub_canvas.
        let (sw, sh) = (17usize, 13usize);
        let ss = sw * 2 + 6;
        let ds = sw * 2 + 10;
        let mut sprite = vec![0u8; ss * sh];
        for y in 0..sh {
            for x in 0..sw {
                let px = if (x + y) % 3 == 0 {
                    key
                } else {
                    rgb565_le((x * 13) as u8, (y * 19) as u8, 220)
                };
                sprite[y * ss + x * 2..y * ss + x * 2 + 2].copy_from_slice(&px);
            }
        }
        let mut full = vec![0x5Au8; ds * sh];
        let mut split = full.clone();
        blit_rgb565_colorkey_band(&sprite, ss, &mut full, ds, sw, key, 0..sh);
        for range in [0..3, 3..8, 8..sh] {
            let off = range.start * ds;
            blit_rgb565_colorkey_band(&sprite, ss, &mut split[off..], ds, sw, key, range);
        }
        assert_eq!(full, split);

        // Canvas clipping + sub_canvas minimal-slice test.
        let (fw, fh) = (24usize, 20usize);
        let fs = fw * 2 + 4;
        let mut fb1 = vec![0x3Cu8; fs * fh];
        let mut fb2 = fb1.clone();
        blit_rgb565_colorkey_rect(&sprite, ss, &mut fb1, fs, fw, fh, 12, 10, sw, sh, key);
        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            let mut sub = root.sub_canvas(CanvasRect::new(12, 10, fw - 12, fh - 10));
            sub.blit_colorkey(&sprite, ss, 0, 0, sw, sh, key);
        }
        assert_eq!(fb1, fb2);
    }

    #[test]
    fn blit_rgb565_alpha_matches_blend_rect_and_band_split() {
        for order in [Rgb565Order::Le, Rgb565Order::Be] {
            let key = order.rgb(255, 0, 255);
            let solid = order.rgb(40, 200, 120);
            for alpha in [
                BlendAlpha::Quarter,
                BlendAlpha::Half,
                BlendAlpha::ThreeQuarters,
            ] {
                // Uniform solid sprite with key=None must match blend_rect_rgb565_{le,be} bit-for-bit.
                for w in 0..=19 {
                    let mut src = vec![0u8; w * 2];
                    let mut dst = vec![0u8; w * 2];
                    for x in 0..w {
                        src[x * 2..x * 2 + 2].copy_from_slice(&solid);
                        let bg = order.rgb(
                            ((x * 23 + 7) & 255) as u8,
                            ((x * 41 + 3) & 255) as u8,
                            ((x * 17 + 99) & 255) as u8,
                        );
                        dst[x * 2..x * 2 + 2].copy_from_slice(&bg);
                    }
                    let mut oracle = dst.clone();
                    if w > 0 {
                        match order {
                            Rgb565Order::Le => blend_rect_rgb565_le(
                                &mut oracle,
                                w * 2,
                                w,
                                1,
                                0,
                                0,
                                w,
                                1,
                                solid,
                                alpha,
                            ),
                            Rgb565Order::Be => blend_rect_rgb565_be(
                                &mut oracle,
                                w * 2,
                                w,
                                1,
                                0,
                                0,
                                w,
                                1,
                                solid,
                                alpha,
                            ),
                        }
                    }
                    blit_rgb565_alpha_row(&src, &mut dst, w, alpha, order, None);
                    assert_eq!(
                        dst, oracle,
                        "alpha solid mismatch w={w} {order:?} {alpha:?}"
                    );
                }

                // Keyed sprite: key pixels untouched, non-key pixels equal solid-alpha result.
                let (sw, sh) = (15usize, 11usize);
                let ss = sw * 2 + 4;
                let ds = sw * 2 + 8;
                let mut sprite = vec![0u8; ss * sh];
                for y in 0..sh {
                    for x in 0..sw {
                        let px = if (x + y * 2) % 4 == 0 || (y == 2 && x < 4) {
                            key
                        } else {
                            order.rgb((x * 16) as u8, (y * 22) as u8, 200)
                        };
                        sprite[y * ss + x * 2..y * ss + x * 2 + 2].copy_from_slice(&px);
                    }
                }
                let mut bg = vec![0u8; ds * sh];
                for (i, b) in bg.iter_mut().enumerate() {
                    *b = ((i * 37 + 13) & 255) as u8;
                }
                let mut full = bg.clone();
                let mut split = bg.clone();
                blit_rgb565_alpha_band(
                    &sprite,
                    ss,
                    &mut full,
                    ds,
                    sw,
                    alpha,
                    order,
                    Some(key),
                    0..sh,
                );
                for range in [0..3, 3..7, 7..sh] {
                    let off = range.start * ds;
                    blit_rgb565_alpha_band(
                        &sprite,
                        ss,
                        &mut split[off..],
                        ds,
                        sw,
                        alpha,
                        order,
                        Some(key),
                        range,
                    );
                }
                assert_eq!(full, split);
                // Verify every key pixel stayed bit-identical to bg.
                for y in 0..sh {
                    for x in 0..sw {
                        let spx = [sprite[y * ss + x * 2], sprite[y * ss + x * 2 + 1]];
                        if spx == key {
                            assert_eq!(
                                &full[y * ds + x * 2..y * ds + x * 2 + 2],
                                &bg[y * ds + x * 2..y * ds + x * 2 + 2]
                            );
                        }
                    }
                }
            }
        }

        // Canvas::blit_alpha clipping parity on sub_canvas.
        let (fw, fh) = (26usize, 18usize);
        let fs = fw * 2 + 6;
        let (sw, sh) = (15usize, 11usize);
        let ss = sw * 2 + 2;
        let key = rgb565_be(255, 0, 255);
        let mut sprite = vec![0u8; ss * sh];
        for y in 0..sh {
            for x in 0..sw {
                let px = if (x ^ y) & 1 == 0 {
                    key
                } else {
                    rgb565_be(240, 120, 40)
                };
                sprite[y * ss + x * 2..y * ss + x * 2 + 2].copy_from_slice(&px);
            }
        }
        let mut fb1 = vec![0x42u8; fs * fh];
        let mut fb2 = fb1.clone();
        blit_rgb565_alpha_rect(
            &sprite,
            ss,
            &mut fb1,
            fs,
            fw,
            fh,
            14,
            9,
            sw,
            sh,
            BlendAlpha::Half,
            Rgb565Order::Be,
            Some(key),
        );
        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Be);
            let mut sub = root.sub_canvas(CanvasRect::new(14, 9, fw - 14, fh - 9));
            sub.blit_alpha(&sprite, ss, 0, 0, sw, sh, BlendAlpha::Half, Some(key));
        }
        assert_eq!(fb1, fb2);
    }

    #[test]
    fn bilinear_upscale_2x_r8_exhaustive_swar_and_band_parity() {
        // Exhaustively verify blend_3_1_u8x4 == ((3*a + b + 2) >> 2) across all 65,536 byte pairs.
        for a in 0u16..=255 {
            for b in (0u16..=255).step_by(4) {
                let aw = u32::from_le_bytes([a as u8; 4]);
                let bw = u32::from_le_bytes([b as u8, (b + 1) as u8, (b + 2) as u8, (b + 3) as u8]);
                let got = blend_3_1_u8x4(aw, bw).to_le_bytes();
                for (lane, &got_px) in got.iter().enumerate() {
                    let expected = ((3 * a + (b + lane as u16) + 2) >> 2) as u8;
                    assert_eq!(got_px, expected, "a={a} b={}", b + lane as u16);
                }
            }
        }

        // Compare SWAR band output against naive 2D scalar separable oracle across odd/even sizes.
        for sw in [1usize, 2, 3, 4, 5, 6, 7, 8, 9, 13, 19] {
            for sh in [1usize, 2, 5, 9] {
                let ss = sw + 3;
                let ds = sw * 2 + 5;
                let mut src = vec![0u8; ss * sh];
                for y in 0..sh {
                    for x in 0..sw {
                        src[y * ss + x] = ((x * 37 + y * 71 + x * y * 3) & 255) as u8;
                    }
                }
                let mut oracle = vec![0xAAu8; ds * (sh * 2)];
                for dy in 0..sh * 2 {
                    let sy = dy / 2;
                    let minor_sy = if dy % 2 == 0 {
                        sy.saturating_sub(1)
                    } else {
                        (sy + 1).min(sh - 1)
                    };
                    let mut v = vec![0u8; sw];
                    for x in 0..sw {
                        v[x] = blend_3_1_u8(src[sy * ss + x], src[minor_sy * ss + x]);
                    }
                    for x in 0..sw {
                        let left = v[x.saturating_sub(1)];
                        let right = v[(x + 1).min(sw - 1)];
                        oracle[dy * ds + 2 * x] = blend_3_1_u8(v[x], left);
                        oracle[dy * ds + 2 * x + 1] = blend_3_1_u8(v[x], right);
                    }
                }
                let mut got = vec![0xAAu8; ds * (sh * 2)];
                bilinear_upscale_2x_r8_band(&src, ss, sw, sh, &mut got, ds, 0..sh * 2);
                assert_eq!(got, oracle, "bilinear 2x mismatch for {sw}x{sh}");

                // Exact N-core band split parity including odd split boundaries.
                let mut split = vec![0xAAu8; ds * (sh * 2)];
                let mid1 = (sh * 2) / 3;
                let mid2 = (sh * 4) / 3;
                for range in [0..mid1, mid1..mid2, mid2..sh * 2] {
                    if !range.is_empty() {
                        let off = range.start * ds;
                        bilinear_upscale_2x_r8_band(&src, ss, sw, sh, &mut split[off..], ds, range);
                    }
                }
                assert_eq!(got, split, "band split mismatch for {sw}x{sh}");
            }
        }

        // Constant plane stays bit-exact constant.
        let src = vec![173u8; 11 * 7];
        let mut dst = vec![0u8; 22 * 14];
        bilinear_upscale_2x_r8_band(&src, 11, 11, 7, &mut dst, 22, 0..14);
        assert!(dst.iter().all(|&p| p == 173));
    }

    #[test]
    fn big_digits_rgb565_distinct_disjoint_and_canvas_parity() {
        let fg = rgb565_le(248, 252, 255);
        let ghost = rgb565_le(32, 40, 48);
        let bg = rgb565_le(8, 12, 16);
        let sentinel = rgb565_le(255, 0, 255);

        // 1. All 10 chamfered digits '0'..'9' produce distinct non-empty bitmaps inside their cell.
        let style = BigDigitStyle::from_height(36, fg);
        let (cw, ch) = measure_big_digits_rgb565("8", style);
        assert_eq!(ch, 36);
        let mut digit_bufs = std::vec::Vec::new();
        for d in '0'..='9' {
            let mut tmp = [0u8; 4];
            let s = d.encode_utf8(&mut tmp);
            let mut buf = vec![0u8; cw * ch * 2];
            let dims = draw_big_digits_rgb565(&mut buf, cw * 2, cw, ch, 0, 0, s, style);
            assert_eq!(dims, (cw, ch));
            assert!(buf.iter().any(|&b| b != 0), "digit {d} rendered empty");
            digit_bufs.push(buf);
        }
        for i in 0..10 {
            for j in (i + 1)..10 {
                assert_ne!(digit_bufs[i], digit_bufs[j], "digits {i} and {j} collided");
            }
        }

        // 2. Chamfered 7-segment bars are pairwise disjoint (zero pixel overlap on all 7 segments).
        let m = resolve_big_digit_metrics(style);
        let mut seg_maps = std::vec::Vec::new();
        for bit in 0..7u8 {
            let mut buf = vec![0u8; cw * ch * 2];
            draw_seg7_mask_rgb565(&mut buf, cw * 2, cw, ch, 0, 0, m, 1 << bit, true, fg);
            assert!(buf.iter().any(|&b| b != 0), "segment {bit} rendered empty");
            seg_maps.push(buf);
        }
        for a in 0..7 {
            for b in (a + 1)..7 {
                for px in 0..(cw * ch) {
                    let pa = &seg_maps[a][px * 2..px * 2 + 2];
                    let pb = &seg_maps[b][px * 2..px * 2 + 2];
                    assert!(
                        !(pa == fg && pb == fg),
                        "chamfered segments {a} and {b} overlapped at px {px}"
                    );
                }
            }
        }

        // 3. Full KPI character set ("-42.5°C 98% +12:34F") renders strictly within bounding box
        //    for both chamfered+ghost and bold_block styles, at tiny (9px) and large (64px) sizes.
        for (h, chamfer, use_ghost) in [(9, false, false), (28, true, true), (64, false, true)] {
            let mut st = if chamfer {
                BigDigitStyle::from_height(h, fg)
            } else {
                BigDigitStyle::bold_block(h, fg)
            };
            st.bg = Some(bg);
            st.ghost_fg = if use_ghost { Some(ghost) } else { None };
            let text = "-42.5°C 98% +12:34F";
            let (tw, th) = measure_big_digits_rgb565(text, st);
            assert!(tw > 0 && th == h);
            let fw = tw + 10;
            let fh = th + 10;
            let fs = fw * 2 + 4;
            let mut fb1 = vec![0u8; fs * fh];
            fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
            let mut fb2 = fb1.clone();
            let got_dims = draw_big_digits_rgb565(&mut fb1, fs, fw, fh, 5, 5, text, st);
            assert_eq!(got_dims, (tw, th));
            {
                let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
                let mut sub = root.sub_canvas(CanvasRect::new(5, 5, tw, th));
                let got_dims2 = sub.big_digits(0, 0, text, st);
                assert_eq!(got_dims2, (tw, th));
            }
            assert_eq!(fb1, fb2);
            // Verify 1px border outside (5, 5, tw, th) stayed untouched sentinel.
            for x in 0..fw {
                assert_eq!(&fb1[4 * fs + x * 2..4 * fs + x * 2 + 2], &sentinel);
                assert_eq!(
                    &fb1[(5 + th) * fs + x * 2..(5 + th) * fs + x * 2 + 2],
                    &sentinel
                );
            }
        }

        // 4. Clean clipping when overflowing right/bottom edge and empty/unknown strings.
        let mut tiny = vec![0u8; 40 * 20 * 2];
        assert_eq!(
            draw_big_digits_rgb565(&mut tiny, 80, 40, 20, 30, 12, "59.8", style),
            measure_big_digits_rgb565("59.8", style)
        );
        assert_eq!(
            draw_big_digits_rgb565(&mut tiny, 80, 40, 20, 0, 0, "", style),
            (0, 0)
        );
    }

    #[test]
    fn bilinear_upscale_2x_rgb565_le_be_match_per_channel_oracle_and_splits() {
        let blend_ch = |a: u16, b: u16| -> u16 { (3 * a + b + 2) >> 2 };
        let blend_px = |a: u16, b: u16| -> u16 {
            let r = blend_ch((a >> 11) & 31, (b >> 11) & 31);
            let g = blend_ch((a >> 5) & 63, (b >> 5) & 63);
            let bl = blend_ch(a & 31, b & 31);
            (r << 11) | (g << 5) | bl
        };

        for order in [Rgb565Order::Le, Rgb565Order::Be] {
            for sw in [1usize, 2, 3, 4, 5, 7, 8, 13] {
                for sh in [1usize, 2, 5, 7] {
                    let ss = sw * 2 + 4;
                    let ds = sw * 4 + 6;
                    let mut src = vec![0u8; ss * sh];
                    for y in 0..sh {
                        for x in 0..sw {
                            let px = order.rgb(
                                ((x * 41 + y * 17) & 255) as u8,
                                ((x * 23 + y * 53) & 255) as u8,
                                ((x * 11 + y * 89) & 255) as u8,
                            );
                            src[y * ss + x * 2..y * ss + x * 2 + 2].copy_from_slice(&px);
                        }
                    }

                    let read_u16 = |buf: &[u8], off: usize| -> u16 {
                        match order {
                            Rgb565Order::Le => u16::from_le_bytes([buf[off], buf[off + 1]]),
                            Rgb565Order::Be => u16::from_be_bytes([buf[off], buf[off + 1]]),
                        }
                    };
                    let write_u16 = |buf: &mut [u8], off: usize, v: u16| {
                        let b = match order {
                            Rgb565Order::Le => v.to_le_bytes(),
                            Rgb565Order::Be => v.to_be_bytes(),
                        };
                        buf[off] = b[0];
                        buf[off + 1] = b[1];
                    };

                    let mut oracle = vec![0x5Au8; ds * (sh * 2)];
                    for dy in 0..sh * 2 {
                        let sy = dy / 2;
                        let minor_sy = if dy % 2 == 0 {
                            sy.saturating_sub(1)
                        } else {
                            (sy + 1).min(sh - 1)
                        };
                        let mut v = vec![0u16; sw];
                        for (x, slot) in v.iter_mut().enumerate() {
                            let maj = read_u16(&src, sy * ss + x * 2);
                            let min = read_u16(&src, minor_sy * ss + x * 2);
                            *slot = blend_px(maj, min);
                        }
                        for x in 0..sw {
                            let left = v[x.saturating_sub(1)];
                            let right = v[(x + 1).min(sw - 1)];
                            write_u16(&mut oracle, dy * ds + (2 * x) * 2, blend_px(v[x], left));
                            write_u16(
                                &mut oracle,
                                dy * ds + (2 * x + 1) * 2,
                                blend_px(v[x], right),
                            );
                        }
                    }

                    let mut got = vec![0x5Au8; ds * (sh * 2)];
                    let mut split = vec![0x5Au8; ds * (sh * 2)];
                    let mid1 = (sh * 2) / 3;
                    let mid2 = (sh * 4) / 3;
                    match order {
                        Rgb565Order::Le => {
                            bilinear_upscale_2x_rgb565_le_band(
                                &src,
                                ss,
                                sw,
                                sh,
                                &mut got,
                                ds,
                                0..sh * 2,
                            );
                            for r in [0..mid1, mid1..mid2, mid2..sh * 2] {
                                if !r.is_empty() {
                                    let off = r.start * ds;
                                    bilinear_upscale_2x_rgb565_le_band(
                                        &src,
                                        ss,
                                        sw,
                                        sh,
                                        &mut split[off..],
                                        ds,
                                        r,
                                    );
                                }
                            }
                        }
                        Rgb565Order::Be => {
                            bilinear_upscale_2x_rgb565_be_band(
                                &src,
                                ss,
                                sw,
                                sh,
                                &mut got,
                                ds,
                                0..sh * 2,
                            );
                            for r in [0..mid1, mid1..mid2, mid2..sh * 2] {
                                if !r.is_empty() {
                                    let off = r.start * ds;
                                    bilinear_upscale_2x_rgb565_be_band(
                                        &src,
                                        ss,
                                        sw,
                                        sh,
                                        &mut split[off..],
                                        ds,
                                        r,
                                    );
                                }
                            }
                        }
                    }
                    assert_eq!(
                        got, oracle,
                        "rgb565 bilinear 2x mismatch {order:?} {sw}x{sh}"
                    );
                    assert_eq!(
                        got, split,
                        "rgb565 bilinear 2x split mismatch {order:?} {sw}x{sh}"
                    );
                }
            }
        }
    }

    #[test]
    fn rgba8888_alpha_over_rgb565_le_be_match_exact_porter_duff_and_splits() {
        // Exhaustively verify division-free round-to-nearest /255 across all 0..=65025.
        for t in 0u32..=65025 {
            let x = t + 128;
            let swar = (x + (x >> 8)) >> 8;
            let exact = (t + 127) / 255;
            assert_eq!(swar, exact, "div255 mismatch at t={t}");
        }

        let oracle_over = |s: [u8; 4], bg_u16: u16| -> u16 {
            let a = s[3] as u32;
            if a == 0 {
                return bg_u16;
            }
            if a == 255 {
                return pack_rgb565(s[0], s[1], s[2]);
            }
            let r5 = ((bg_u16 >> 11) & 31) as u32;
            let g6 = ((bg_u16 >> 5) & 63) as u32;
            let b5 = (bg_u16 & 31) as u32;
            let rd = (r5 << 3) | (r5 >> 2);
            let gd = (g6 << 2) | (g6 >> 4);
            let bd = (b5 << 3) | (b5 >> 2);
            let inv = 255 - a;
            let ro = ((s[0] as u32 * a + rd * inv + 127) / 255) as u8;
            let go = ((s[1] as u32 * a + gd * inv + 127) / 255) as u8;
            let bo = ((s[2] as u32 * a + bd * inv + 127) / 255) as u8;
            pack_rgb565(ro, go, bo)
        };

        let alphas = [0u8, 0, 255, 255, 1, 64, 127, 128, 191, 254, 0, 255, 37];
        for order in [Rgb565Order::Le, Rgb565Order::Be] {
            for w in 0..=17 {
                let mut src = vec![0u8; w * 4];
                let mut dst = vec![0u8; w * 2];
                let mut oracle = vec![0u8; w * 2];
                for x in 0..w {
                    let s = [
                        ((x * 53 + 17) & 255) as u8,
                        ((x * 29 + 91) & 255) as u8,
                        ((x * 71 + 5) & 255) as u8,
                        alphas[x % alphas.len()],
                    ];
                    src[x * 4..x * 4 + 4].copy_from_slice(&s);
                    let bg_bytes = order.rgb(
                        ((x * 19 + 40) & 255) as u8,
                        ((x * 61 + 10) & 255) as u8,
                        ((x * 37 + 120) & 255) as u8,
                    );
                    dst[x * 2..x * 2 + 2].copy_from_slice(&bg_bytes);
                    let bg_u16 = match order {
                        Rgb565Order::Le => u16::from_le_bytes(bg_bytes),
                        Rgb565Order::Be => u16::from_be_bytes(bg_bytes),
                    };
                    let out_u16 = oracle_over(s, bg_u16);
                    let out_bytes = match order {
                        Rgb565Order::Le => out_u16.to_le_bytes(),
                        Rgb565Order::Be => out_u16.to_be_bytes(),
                    };
                    oracle[x * 2..x * 2 + 2].copy_from_slice(&out_bytes);
                }
                match order {
                    Rgb565Order::Le => rgba8888_alpha_over_rgb565_le_row(&src, &mut dst, w),
                    Rgb565Order::Be => rgba8888_alpha_over_rgb565_be_row(&src, &mut dst, w),
                }
                assert_eq!(dst, oracle, "rgba8888 alpha over mismatch {order:?} w={w}");
            }

            // Band split parity + Rgb565Canvas::blit_rgba8888 clipping on sub_canvas.
            let (sw, sh) = (13usize, 11usize);
            let ss = sw * 4 + 8;
            let ds = sw * 2 + 6;
            let mut sprite = vec![0u8; ss * sh];
            for y in 0..sh {
                for x in 0..sw {
                    let s = [
                        ((x * 21 + y * 13) & 255) as u8,
                        ((x * 9 + y * 31) & 255) as u8,
                        ((x * 43 + y * 7) & 255) as u8,
                        alphas[(x + y * 3) % alphas.len()],
                    ];
                    sprite[y * ss + x * 4..y * ss + x * 4 + 4].copy_from_slice(&s);
                }
            }
            let mut full = vec![0x6Bu8; ds * sh];
            let mut split = full.clone();
            match order {
                Rgb565Order::Le => {
                    rgba8888_alpha_over_rgb565_le_band(&sprite, ss, &mut full, ds, sw, 0..sh);
                    for r in [0..3, 3..7, 7..sh] {
                        let off = r.start * ds;
                        rgba8888_alpha_over_rgb565_le_band(
                            &sprite,
                            ss,
                            &mut split[off..],
                            ds,
                            sw,
                            r,
                        );
                    }
                }
                Rgb565Order::Be => {
                    rgba8888_alpha_over_rgb565_be_band(&sprite, ss, &mut full, ds, sw, 0..sh);
                    for r in [0..3, 3..7, 7..sh] {
                        let off = r.start * ds;
                        rgba8888_alpha_over_rgb565_be_band(
                            &sprite,
                            ss,
                            &mut split[off..],
                            ds,
                            sw,
                            r,
                        );
                    }
                }
            }
            assert_eq!(full, split);

            let (fw, fh) = (20usize, 16usize);
            let fs = fw * 2 + 4;
            let mut fb1 = vec![0x33u8; fs * fh];
            let mut fb2 = fb1.clone();
            let (ox, oy) = (10usize, 7usize);
            let cw = sw.min(fw - ox);
            let ch = sh.min(fh - oy);
            let dst_off = oy * fs + ox * 2;
            match order {
                Rgb565Order::Le => rgba8888_alpha_over_rgb565_le_band(
                    &sprite,
                    ss,
                    &mut fb1[dst_off..],
                    fs,
                    cw,
                    0..ch,
                ),
                Rgb565Order::Be => rgba8888_alpha_over_rgb565_be_band(
                    &sprite,
                    ss,
                    &mut fb1[dst_off..],
                    fs,
                    cw,
                    0..ch,
                ),
            }
            {
                let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, order);
                let mut sub = root.sub_canvas(CanvasRect::new(ox, oy, fw - ox, fh - oy));
                sub.blit_rgba8888(&sprite, ss, 0, 0, sw, sh);
            }
            assert_eq!(fb1, fb2);
        }
    }

    #[test]
    fn radial_gauge_trig_invariants_sweeps_zones_and_canvas_parity() {
        // 1. Verify exact cardinal & diagonal integer atan2 + Q15 sin/cos unit-circle norm.
        assert_eq!(atan2_tenths_cw(100, 0), 0);
        assert_eq!(atan2_tenths_cw(100, 100), 450);
        assert_eq!(atan2_tenths_cw(0, 100), 900);
        assert_eq!(atan2_tenths_cw(-100, 100), 1350);
        assert_eq!(atan2_tenths_cw(-100, 0), 1800);
        assert_eq!(atan2_tenths_cw(-100, -100), 2250);
        assert_eq!(atan2_tenths_cw(0, -100), 2700);
        assert_eq!(atan2_tenths_cw(100, -100), 3150);

        let target_norm = 32767i64 * 32767i64;
        for ang in (0u32..3600).step_by(7) {
            let (c, s) = cos_sin_tenths_q15(ang);
            let norm = (c as i64) * (c as i64) + (s as i64) * (s as i64);
            assert!(
                (norm - target_norm).abs() <= 400_000,
                "Q15 unit norm drift at ang={ang}: c={c} s={s}"
            );
        }

        // 2. Verify overflow-safe scaling for large u32 values.
        assert_eq!(scale_u32_tenths(u32::MAX / 2, u32::MAX, 2700), 1350);
        assert_eq!(scale_u32_tenths(u32::MAX, u32::MAX, 2700), 2700);

        let sentinel = rgb565_le(12, 16, 24);
        let active = rgb565_le(40, 220, 120);
        let warn_col = rgb565_le(248, 188, 32);
        let crit_col = rgb565_le(240, 48, 48);
        let track = rgb565_le(48, 56, 72);
        let needle = rgb565_le(255, 255, 255);

        // 3. Semicircle180 leaves y > cy completely untouched and renders active + track.
        let (fw, fh) = (160usize, 140usize);
        let fs = fw * 2 + 4;
        let mut fb_semi = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb_semi, fs, fw, fh, 0, 0, fw, fh, sentinel);
        let mut st_semi =
            RadialGaugeStyle::default_for_order(Rgb565Order::Le, GaugeSweep::Semicircle180);
        st_semi.thickness = 12;
        st_semi.track_bg = track;
        st_semi.active_fg = active;
        st_semi.warn = Some((70, warn_col));
        st_semi.crit = Some((90, crit_col));
        draw_radial_gauge_rgb565(
            &mut fb_semi,
            fs,
            fw,
            fh,
            80,
            100,
            60,
            50,
            100,
            Some("50%"),
            Some("LOAD"),
            st_semi,
        );
        // Every row below cy (y > 100) must remain sentinel.
        for y in 101..fh {
            for x in 0..fw {
                assert_eq!(
                    &fb_semi[y * fs + x * 2..y * fs + x * 2 + 2],
                    &sentinel,
                    "semicircle leaked below baseline at ({x},{y})"
                );
            }
        }
        // Left-mid arc (10:30, 25% of semicircle) must be active; right-mid (1:30, 75%) inactive/warn rim.
        let px_at = |buf: &[u8], x: usize, y: usize| -> [u8; 2] {
            [buf[y * fs + x * 2], buf[y * fs + x * 2 + 1]]
        };
        assert_eq!(px_at(&fb_semi, 80 - 38, 100 - 38), active);
        assert_eq!(px_at(&fb_semi, 80 + 36, 100 - 36), track);

        // 4. Arc270 with warn/crit zones + needle + center KPI + Rgb565Canvas::radial_gauge parity.
        let mut st_270 = RadialGaugeStyle::default_for_order(Rgb565Order::Le, GaugeSweep::Arc270);
        st_270.thickness = 14;
        st_270.track_bg = track;
        st_270.active_fg = active;
        st_270.warn = Some((65, warn_col));
        st_270.crit = Some((85, crit_col));
        st_270.needle = Some(needle);
        let mut fb1 = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
        let mut fb2 = fb1.clone();
        draw_radial_gauge_rgb565(
            &mut fb1,
            fs,
            fw,
            fh,
            80,
            70,
            56,
            92,
            100,
            Some("92°C"),
            Some("TEMP"),
            st_270,
        );
        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            let mut sub = root.sub_canvas(CanvasRect::new(10, 6, 140, 128));
            sub.radial_gauge(70, 64, 56, 92, 100, Some("92°C"), Some("TEMP"), st_270);
        }
        assert_eq!(fb1, fb2);
        // Check active normal (9:00 = 16.7%), warn (2:30 ~ 78%), crit (3:30 ~ 89%), and needle hub.
        assert_eq!(px_at(&fb1, 80 - 50, 70), active);
        assert_eq!(px_at(&fb1, 80 + 48, 70 - 15), warn_col);
        assert_eq!(px_at(&fb1, 80 + 48, 70 + 15), crit_col);
        assert_eq!(px_at(&fb1, 80, 70), needle);
        // Bottom cutout (6:00, outside text) at y = 70 + 50 must remain sentinel.
        assert_eq!(px_at(&fb1, 80, 70 + 52), sentinel);
    }

    #[test]
    fn sobel_mag_focus_peaking_and_sharpness_match_oracle_and_splits() {
        let sobel_oracle =
            |src: &[u8], ss: usize, w: usize, h: usize, x: usize, y: usize| -> (i32, i32) {
                let at = |ix: usize, iy: usize| src[iy * ss + ix] as i32;
                let xl = x.saturating_sub(1);
                let xr = (x + 1).min(w - 1);
                let yt = y.saturating_sub(1);
                let yb = (y + 1).min(h - 1);
                let gx = -at(xl, yt) + at(xr, yt) - 2 * at(xl, y) + 2 * at(xr, y) - at(xl, yb)
                    + at(xr, yb);
                let gy = -at(xl, yt) - 2 * at(x, yt) - at(xr, yt)
                    + at(xl, yb)
                    + 2 * at(x, yb)
                    + at(xr, yb);
                (gx, gy)
            };

        let highlight = rgb565_le(255, 48, 48);
        for w in [1usize, 2, 3, 4, 5, 6, 7, 11, 17] {
            for h in [1usize, 2, 5, 9] {
                let ss = w + 3;
                let ds = w + 5;
                let mut src = vec![0u8; ss * h];
                for y in 0..h {
                    for x in 0..w {
                        src[y * ss + x] = ((x * 43 + y * 67 + (x ^ y) * 19) & 255) as u8;
                    }
                }
                let mut oracle_mag = vec![0xA5u8; ds * h];
                let mut exp_energy = 0u64;
                let mut exp_grad = 0u64;
                let mut exp_max = 0u8;
                for y in 0..h {
                    for x in 0..w {
                        let (gx, gy) = sobel_oracle(&src, ss, w, h, x, y);
                        let ax = gx.unsigned_abs();
                        let ay = gy.unsigned_abs();
                        let g = ax + ay;
                        let m = (g >> 2).min(255) as u8;
                        oracle_mag[y * ds + x] = m;
                        exp_energy += (ax * ax + ay * ay) as u64;
                        exp_grad += g as u64;
                        exp_max = exp_max.max(m);
                    }
                }

                let mut got = vec![0xA5u8; ds * h];
                let mut split = vec![0xA5u8; ds * h];
                sobel_mag_r8_band(&src, ss, w, h, &mut got, ds, 0..h);
                let mid = h / 2;
                for r in [0..mid, mid..h] {
                    if !r.is_empty() {
                        let off = r.start * ds;
                        sobel_mag_r8_band(&src, ss, w, h, &mut split[off..], ds, r);
                    }
                }
                assert_eq!(got, oracle_mag, "sobel_mag mismatch {w}x{h}");
                assert_eq!(got, split, "sobel_mag split mismatch {w}x{h}");

                // Focus peaking overlay matches oracle_mag >= threshold exactly.
                let rgb_s = w * 2 + 4;
                let bg = vec![0x3Cu8; rgb_s * h];
                let mut fp_full = bg.clone();
                let mut fp_split = bg.clone();
                let thr = 60u8;
                focus_peaking_rgb565_band(
                    &src,
                    ss,
                    w,
                    h,
                    &mut fp_full,
                    rgb_s,
                    thr,
                    highlight,
                    0..h,
                );
                for r in [0..mid, mid..h] {
                    if !r.is_empty() {
                        let off = r.start * rgb_s;
                        focus_peaking_rgb565_band(
                            &src,
                            ss,
                            w,
                            h,
                            &mut fp_split[off..],
                            rgb_s,
                            thr,
                            highlight,
                            r,
                        );
                    }
                }
                assert_eq!(fp_full, fp_split);
                for y in 0..h {
                    for x in 0..w {
                        let off = y * rgb_s + x * 2;
                        let px = [fp_full[off], fp_full[off + 1]];
                        if oracle_mag[y * ds + x] >= thr {
                            assert_eq!(px, highlight);
                        } else {
                            assert_eq!(px, [0x3C, 0x3C]);
                        }
                    }
                }

                // FocusSharpness full-frame & split-band merge parity.
                let sh_full = focus_sharpness_r8_band(&src, ss, w, h, 0..w, 0..h);
                assert_eq!(sh_full.energy_sum, exp_energy);
                assert_eq!(sh_full.grad_sum, exp_grad);
                assert_eq!(sh_full.max_mag, exp_max);
                assert_eq!(sh_full.pixel_count, (w * h) as u32);
                let mut sh_merged = FocusSharpness::empty();
                for r in [0..mid, mid..h] {
                    sh_merged.merge(&focus_sharpness_r8_band(&src, ss, w, h, 0..w, r));
                }
                assert_eq!(sh_full, sh_merged);
            }
        }

        // Cropped ROI sharpness + Canvas::focus_peaking_r8 + sharp vs flat ordering.
        let (w, h) = (32usize, 24usize);
        let mut sharp = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                sharp[y * w + x] = if x >= 16 { 240 } else { 16 };
            }
        }
        let flat = vec![128u8; w * h];
        let s_sharp = focus_sharpness_r8_band(&sharp, w, w, h, 8..24, 4..20);
        let s_flat = focus_sharpness_r8_band(&flat, w, w, h, 8..24, 4..20);
        assert_eq!(s_flat.energy_sum, 0);
        assert_eq!(s_flat.mean_energy(), 0);
        assert_eq!(s_flat.mean_mag(), 0);
        assert!(s_sharp.mean_energy() > 10_000);
        assert!(s_sharp.mean_mag() > 10);

        let mut fb1 = vec![0x22u8; w * 2 * h];
        let mut fb2 = fb1.clone();
        focus_peaking_rgb565_band(&sharp, w, w, h, &mut fb1, w * 2, 80, highlight, 0..h);
        {
            let mut c = Rgb565Canvas::new_packed(&mut fb2, w, h, Rgb565Order::Le);
            c.focus_peaking_r8(&sharp, w, 80, highlight);
        }
        assert_eq!(fb1, fb2);
    }

    #[test]
    fn horizon_rgb565_attitude_geometry_circular_and_canvas_parity() {
        let style = HorizonStyle::default_for_order(Rgb565Order::Le);
        let sentinel = rgb565_le(255, 0, 255);
        let (fw, fh) = (160usize, 140usize);
        let fs = fw * 2 + 6;
        let rect = CanvasRect::new(20, 10, 120, 120);
        let px_at = |buf: &[u8], x: usize, y: usize| -> [u8; 2] {
            [buf[y * fs + x * 2], buf[y * fs + x * 2 + 1]]
        };

        // 1. Level flight (roll=0, pitch=0): top-left interior = sky, bottom-left = ground, center = reticle.
        let mut fb = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb, fs, fw, fh, 0, 0, fw, fh, sentinel);
        draw_horizon_rgb565(
            &mut fb, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 0, 0, style,
        );
        assert_eq!(px_at(&fb, rect.x + 8, rect.y + 8), style.sky_bg);
        assert_eq!(px_at(&fb, rect.x + 8, rect.bottom() - 8), style.ground_bg);
        assert_eq!(
            px_at(&fb, rect.x + rect.w / 2, rect.y + rect.h / 2),
            style.reticle_fg
        );
        // Outside rect untouched.
        assert_eq!(px_at(&fb, rect.x - 1, rect.y), sentinel);

        // 2. Pitch up (+25 deg) pushes horizon down; pitch down (-25 deg) pulls horizon up.
        let mut st_clean = style;
        st_clean.show_pitch_ladder = false;
        draw_horizon_rgb565(
            &mut fb, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 0, 2500, st_clean,
        );
        assert_eq!(
            px_at(&fb, rect.x + 8, rect.y + rect.h / 2 + 12),
            style.sky_bg
        );
        draw_horizon_rgb565(
            &mut fb, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 0, -2500, st_clean,
        );
        assert_eq!(
            px_at(&fb, rect.x + 8, rect.y + rect.h / 2 - 12),
            style.ground_bg
        );

        // 3. Bank right (+30 deg): left-center is sky, right-center is ground; bank left flips.
        draw_horizon_rgb565(
            &mut fb, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 3000, 0, st_clean,
        );
        assert_eq!(px_at(&fb, rect.x + 8, rect.y + rect.h / 2), style.sky_bg);
        assert_eq!(
            px_at(&fb, rect.right() - 8, rect.y + rect.h / 2),
            style.ground_bg
        );
        draw_horizon_rgb565(
            &mut fb, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, -3000, 0, st_clean,
        );
        assert_eq!(px_at(&fb, rect.x + 8, rect.y + rect.h / 2), style.ground_bg);
        assert_eq!(
            px_at(&fb, rect.right() - 8, rect.y + rect.h / 2),
            style.sky_bg
        );

        // 4. Circular mode leaves outer corners untouched & matches Rgb565Canvas::horizon on sub_canvas.
        let mut st_circ = style;
        st_circ.circular = true;
        let mut fb1 = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
        let mut fb2 = fb1.clone();
        draw_horizon_rgb565(
            &mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 2250, -1250, st_circ,
        );
        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            let mut sub = root.sub_canvas(rect);
            sub.horizon(CanvasRect::new(0, 0, rect.w, rect.h), 2250, -1250, st_circ);
        }
        assert_eq!(fb1, fb2);
        assert_eq!(px_at(&fb1, rect.x, rect.y), sentinel);
        assert_eq!(px_at(&fb1, rect.right() - 1, rect.bottom() - 1), sentinel);

        // 5. Inverted / extreme attitudes never panic.
        draw_horizon_rgb565(
            &mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 18000, 9000, st_circ,
        );
        draw_horizon_rgb565(
            &mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, -18000, -9000, style,
        );
    }

    #[test]
    fn median_3x3_r8_matches_sort9_oracle_removes_hot_pixels_and_splits() {
        let median_oracle = |src: &[u8], ss: usize, w: usize, h: usize, x: usize, y: usize| -> u8 {
            let xl = x.saturating_sub(1);
            let xr = (x + 1).min(w - 1);
            let yt = y.saturating_sub(1);
            let yb = (y + 1).min(h - 1);
            let mut win = [
                src[yt * ss + xl],
                src[yt * ss + x],
                src[yt * ss + xr],
                src[y * ss + xl],
                src[y * ss + x],
                src[y * ss + xr],
                src[yb * ss + xl],
                src[yb * ss + x],
                src[yb * ss + xr],
            ];
            win.sort_unstable();
            win[4]
        };

        for w in [1usize, 2, 3, 4, 5, 6, 7, 11, 17] {
            for h in [1usize, 2, 5, 9] {
                let ss = w + 3;
                let ds = w + 5;
                let mut src = vec![0u8; ss * h];
                for y in 0..h {
                    for x in 0..w {
                        src[y * ss + x] = ((x * 53 + y * 97 + (x * y * 7)) & 255) as u8;
                    }
                }
                let mut oracle = vec![0x99u8; ds * h];
                for y in 0..h {
                    for x in 0..w {
                        oracle[y * ds + x] = median_oracle(&src, ss, w, h, x, y);
                    }
                }

                let mut got = vec![0x99u8; ds * h];
                let mut split = vec![0x99u8; ds * h];
                median_3x3_r8_band(&src, ss, w, h, &mut got, ds, 0..h);
                let mid = h / 2;
                for r in [0..mid, mid..h] {
                    if !r.is_empty() {
                        let off = r.start * ds;
                        median_3x3_r8_band(&src, ss, w, h, &mut split[off..], ds, r);
                    }
                }
                assert_eq!(got, oracle, "median_3x3 mismatch {w}x{h}");
                assert_eq!(got, split, "median_3x3 split mismatch {w}x{h}");
            }
        }

        // Isolated hot/dead pixels vanish cleanly while a crisp vertical step edge stays sharp.
        let (w, h) = (16usize, 12usize);
        let mut img = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                img[y * w + x] = if x < 8 { 40 } else { 200 };
            }
        }
        img[5 * w + 3] = 255; // hot pixel in dark half
        img[6 * w + 12] = 0; // dead pixel in bright half
        let mut out = vec![0u8; w * h];
        median_3x3_r8_band(&img, w, w, h, &mut out, w, 0..h);
        assert_eq!(out[5 * w + 3], 40);
        assert_eq!(out[6 * w + 12], 200);
        // Step edge preserved sharply (no blurring across x=7..8).
        assert_eq!(out[5 * w + 7], 40);
        assert_eq!(out[5 * w + 8], 200);
    }

    #[test]
    fn prefix_sum_and_integral_image_r8_match_exact_rect_sums_and_means() {
        for w in [1usize, 2, 3, 4, 5, 7, 13, 19] {
            for h in [1usize, 2, 5, 11] {
                let ss = w + 3;
                let sat_s = w + 4;
                let mut src = vec![0u8; ss * h];
                for y in 0..h {
                    for x in 0..w {
                        src[y * ss + x] = ((x * 29 + y * 61 + 13) & 255) as u8;
                    }
                }
                let mut sat = vec![0xDEAD_BEEFu32; sat_s * h];
                integral_image_r8(&src, ss, w, h, &mut sat, sat_s);

                // Query corners, edges, interior, full frame, clipped overflow, and empty rects.
                let rects = [
                    CanvasRect::new(0, 0, w, h),
                    CanvasRect::new(0, 0, 1, 1),
                    CanvasRect::new(w - 1, h - 1, 1, 1),
                    CanvasRect::new(0, h / 2, w / 2 + 1, h - h / 2),
                    CanvasRect::new(w / 3, 0, w - w / 3, h / 2 + 1),
                    CanvasRect::new(w / 4, h / 4, (w / 2).max(1), (h / 2).max(1)),
                    CanvasRect::new(w / 2, h / 2, w + 10, h + 10),
                    CanvasRect::new(w, h, 4, 4),
                    CanvasRect::new(0, 0, 0, 5),
                ];
                for r in rects {
                    let x0 = r.x.min(w);
                    let y0 = r.y.min(h);
                    let x1 = r.x.saturating_add(r.w).min(w);
                    let y1 = r.y.saturating_add(r.h).min(h);
                    let mut exp_sum = 0u32;
                    let mut count = 0u32;
                    for y in y0..y1 {
                        for x in x0..x1 {
                            exp_sum += src[y * ss + x] as u32;
                            count += 1;
                        }
                    }
                    let exp_mean = (exp_sum + (count >> 1)).checked_div(count).unwrap_or(0) as u8;
                    assert_eq!(
                        integral_rect_r8(&sat, sat_s, w, h, r),
                        exp_sum,
                        "sum mismatch {w}x{h} {r:?}"
                    );
                    assert_eq!(
                        integral_rect_mean_r8(&sat, sat_s, w, h, r),
                        exp_mean,
                        "mean mismatch {w}x{h} {r:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn heading_tape_rgb565_wraparound_alignment_and_canvas_parity() {
        let style = HeadingTapeStyle::default_for_order(Rgb565Order::Le, 1);
        let sentinel = rgb565_le(255, 0, 255);
        let (fw, fh) = (240usize, 80usize);
        let fs = fw * 2 + 4;
        let rect = CanvasRect::new(12, 10, 216, 28);
        let px_at = |buf: &[u8], x: usize, y: usize| -> [u8; 2] {
            [buf[y * fs + x * 2], buf[y * fs + x * 2 + 1]]
        };

        // 1. Exact wrap-around equivalence (0 == 36000 == -36000; -1500 == 34500).
        let mut fb_a = vec![0u8; fs * fh];
        let mut fb_b = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb_a, fs, fw, fh, 0, 0, fw, fh, sentinel);
        fill_rect_rgb565(&mut fb_b, fs, fw, fh, 0, 0, fw, fh, sentinel);
        draw_heading_tape_rgb565(
            &mut fb_a, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 0, style,
        );
        draw_heading_tape_rgb565(
            &mut fb_b, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, -36000, style,
        );
        assert_eq!(fb_a, fb_b);
        draw_heading_tape_rgb565(
            &mut fb_a, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, -1500, style,
        );
        draw_heading_tape_rgb565(
            &mut fb_b, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 34500, style,
        );
        assert_eq!(fb_a, fb_b);

        // 2. Outside rect stayed untouched sentinel; center caret painted at center baseline.
        assert_eq!(px_at(&fb_a, rect.x - 1, rect.y), sentinel);
        assert_eq!(px_at(&fb_a, rect.x, rect.y - 1), sentinel);
        assert_eq!(px_at(&fb_a, rect.x, rect.bottom()), sentinel);
        assert_eq!(
            px_at(&fb_a, rect.x + rect.w / 2, rect.bottom() - 2),
            style.caret_fg
        );

        // 3. Heading 35975 (359.75° -> rounds to 000°) renders cleanly & matches Canvas::heading_tape
        //    on sub_canvas.
        let mut fb1 = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
        let mut fb2 = fb1.clone();
        draw_heading_tape_rgb565(
            &mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, 35975, style,
        );
        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            let mut sub = root.sub_canvas(rect);
            sub.heading_tape(CanvasRect::new(0, 0, rect.w, rect.h), 35975, style);
        }
        assert_eq!(fb1, fb2);
    }

    #[test]
    fn erode_and_dilate_3x3_r8_match_oracle_open_close_and_splits() {
        for w in [1usize, 2, 3, 4, 5, 6, 7, 11, 17] {
            for h in [1usize, 2, 5, 9] {
                let ss = w + 3;
                let ds = w + 5;
                let mut src = vec![0u8; ss * h];
                for y in 0..h {
                    for x in 0..w {
                        src[y * ss + x] = ((x * 47 + y * 83 + (x ^ y) * 13) & 255) as u8;
                    }
                }
                let mut oracle_e = vec![0x77u8; ds * h];
                let mut oracle_d = vec![0x77u8; ds * h];
                for y in 0..h {
                    for x in 0..w {
                        let xl = x.saturating_sub(1);
                        let xr = (x + 1).min(w - 1);
                        let yt = y.saturating_sub(1);
                        let yb = (y + 1).min(h - 1);
                        let mut mn = 255u8;
                        let mut mx = 0u8;
                        for yy in [yt, y, yb] {
                            for xx in [xl, x, xr] {
                                let v = src[yy * ss + xx];
                                mn = mn.min(v);
                                mx = mx.max(v);
                            }
                        }
                        oracle_e[y * ds + x] = mn;
                        oracle_d[y * ds + x] = mx;
                    }
                }

                let mut got_e = vec![0x77u8; ds * h];
                let mut split_e = vec![0x77u8; ds * h];
                let mut got_d = vec![0x77u8; ds * h];
                let mut split_d = vec![0x77u8; ds * h];
                erode_3x3_r8_band(&src, ss, w, h, &mut got_e, ds, 0..h);
                dilate_3x3_r8_band(&src, ss, w, h, &mut got_d, ds, 0..h);
                let mid = h / 2;
                for r in [0..mid, mid..h] {
                    if !r.is_empty() {
                        let off = r.start * ds;
                        erode_3x3_r8_band(&src, ss, w, h, &mut split_e[off..], ds, r.clone());
                        dilate_3x3_r8_band(&src, ss, w, h, &mut split_d[off..], ds, r);
                    }
                }
                assert_eq!(got_e, oracle_e, "erode mismatch {w}x{h}");
                assert_eq!(got_e, split_e, "erode split mismatch {w}x{h}");
                assert_eq!(got_d, oracle_d, "dilate mismatch {w}x{h}");
                assert_eq!(got_d, split_d, "dilate split mismatch {w}x{h}");
            }
        }

        // Opening removes an isolated bright speckle; closing fills an isolated dark pinhole.
        let (w, h) = (12usize, 12usize);
        let mut speckle = vec![0u8; w * h];
        speckle[6 * w + 6] = 255;
        let mut tmp = vec![0u8; w * h];
        let mut opened = vec![0u8; w * h];
        erode_3x3_r8_band(&speckle, w, w, h, &mut tmp, w, 0..h);
        dilate_3x3_r8_band(&tmp, w, w, h, &mut opened, w, 0..h);
        assert!(opened.iter().all(|&p| p == 0));

        let mut pinhole = vec![255u8; w * h];
        pinhole[5 * w + 5] = 0;
        let mut closed = vec![0u8; w * h];
        dilate_3x3_r8_band(&pinhole, w, w, h, &mut tmp, w, 0..h);
        erode_3x3_r8_band(&tmp, w, w, h, &mut closed, w, 0..h);
        assert!(closed.iter().all(|&p| p == 255));
    }

    #[test]
    fn contrast_stretch_r8_matches_q16_bounds_monotonic_and_splits() {
        let ramp: std::vec::Vec<u8> = (0u8..=255).collect();
        for (lo, hi) in [
            (0u8, 255u8),
            (16, 235),
            (50, 51),
            (80, 180),
            (100, 100),
            (200, 40),
        ] {
            let mut out = vec![0u8; 256];
            contrast_stretch_r8_row(&ramp, &mut out, 256, lo, hi);
            if hi <= lo {
                assert_eq!(out, ramp);
            } else {
                assert_eq!(out[lo as usize], 0);
                assert_eq!(out[hi as usize], 255);
                let span = (hi - lo) as u32;
                for i in 0..256usize {
                    if i > 0 {
                        assert!(out[i] >= out[i - 1], "non-monotonic at {i} for ({lo},{hi})");
                    }
                    let exact = if (i as u8) <= lo {
                        0
                    } else if (i as u8) >= hi {
                        255
                    } else {
                        (((i as u32 - lo as u32) * 255 + (span >> 1)) / span) as u8
                    };
                    assert!(
                        out[i].abs_diff(exact) <= 1,
                        "err > 1 at {i} for ({lo},{hi}): got={} exact={exact}",
                        out[i]
                    );
                }
            }
        }

        // Band split parity across odd widths & padded strides.
        let (w, h) = (19usize, 11usize);
        let (ss, ds) = (w + 3, w + 5);
        let mut src = vec![0u8; ss * h];
        for (i, b) in src.iter_mut().enumerate() {
            *b = ((i * 37 + 11) & 255) as u8;
        }
        let mut full = vec![0xCCu8; ds * h];
        let mut split = full.clone();
        contrast_stretch_r8_band(&src, ss, &mut full, ds, w, 30, 210, 0..h);
        for r in [0..3, 3..7, 7..h] {
            let off = r.start * ds;
            contrast_stretch_r8_band(&src, ss, &mut split[off..], ds, w, 30, 210, r);
        }
        assert_eq!(full, split);
    }

    #[test]
    fn mono1_canvas_page_layout_primitives_text_and_widgets() {
        // 1. Page-addressed fill_rect matches pixel-by-pixel set_pixel oracle on non-8-aligned height.
        let (w, h) = (64usize, 20usize); // 3 pages (rows 0..7, 8..15, 16..19; bits 4..7 of page 2 unused)
        let mut buf_fast = vec![0u8; w * h.div_ceil(8)];
        let mut buf_ref = vec![0u8; w * h.div_ceil(8)];
        let ops = [
            (3usize, 2usize, 25usize, 14usize, MonoColor::On),
            (10, 6, 30, 12, MonoColor::Invert),
            (15, 0, 12, 25, MonoColor::Off),
            (50, 14, 20, 10, MonoColor::On),
        ];
        {
            let mut c_fast = Mono1Canvas::new_packed(&mut buf_fast, w, h);
            let mut c_ref = Mono1Canvas::new_packed(&mut buf_ref, w, h);
            for &(x, y, rw, rh, col) in &ops {
                c_fast.fill_rect(x, y, rw, rh, col);
                for yy in y..y.saturating_add(rh).min(h) {
                    for xx in x..x.saturating_add(rw).min(w) {
                        c_ref.set_pixel(xx as i32, yy as i32, col);
                    }
                }
            }
        }
        assert_eq!(buf_fast, buf_ref);
        // Verify unused bits 4..7 on partial last page (page 2) stayed 0.
        for &b in &buf_fast[2 * w..3 * w] {
            assert_eq!(b & 0xF0, 0, "leaked into unused partial-page bits");
        }

        // 2. draw_text_8x8 at scale=1 (page-aligned & unaligned) and scale=2 matches glyph_8x8 oracle.
        let (ow, oh) = (128usize, 64usize);
        for (ty, sc) in [(8usize, 1usize), (3, 1), (19, 2)] {
            let mut fb_fast = vec![0u8; ow * (oh / 8)];
            let mut fb_ref = vec![0u8; ow * (oh / 8)];
            let text = "Styx 42%";
            {
                let mut cf = Mono1Canvas::new_packed(&mut fb_fast, ow, oh);
                let mut cr = Mono1Canvas::new_packed(&mut fb_ref, ow, oh);
                let dims = cf.draw_text_8x8(5, ty, text, sc, MonoColor::On, Some(MonoColor::Off));
                assert_eq!(dims, measure_text_px(text, sc));
                for (ci, &ch) in text.as_bytes().iter().enumerate() {
                    let g = glyph_8x8(ch);
                    for (r, &bits) in g.iter().enumerate() {
                        for c in 0..8usize {
                            if ((bits >> (7 - c)) & 1) != 0 {
                                for sy in 0..sc {
                                    for sx in 0..sc {
                                        cr.set_pixel(
                                            (5 + ci * 8 * sc + c * sc + sx) as i32,
                                            (ty + r * sc + sy) as i32,
                                            MonoColor::On,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            assert_eq!(fb_fast, fb_ref, "Mono1Canvas text mismatch ty={ty} sc={sc}");
        }

        // 3. Progress bar, outline, Bresenham line, and sparkline (trace & fill_under) on 128x64.
        let mut oled = vec![0u8; ow * (oh / 8)];
        let mut c = Mono1Canvas::new_packed(&mut oled, ow, oh);
        c.clear(MonoColor::Off);
        c.draw_progress_bar(4, 4, 102, 10, 50, 100, MonoColor::On, MonoColor::Off);
        assert!(c.get_pixel(4, 4)); // border
        assert!(c.get_pixel(5 + 25, 8)); // inside 50% fill
        assert!(!c.get_pixel(5 + 75, 8)); // outside 50% fill
        c.draw_line(0, 20, 15, 35, MonoColor::On);
        assert!(c.get_pixel(0, 20) && c.get_pixel(7, 27) && c.get_pixel(15, 35));
        let samples = [10u16, 40, 20, 90, 60, 100, 30];
        c.draw_sparkline(4, 40, 120, 20, &samples, 0, 100, MonoColor::On, None, true);
        // Bottom baseline at peak sample x must be lit; top at min sample must be off.
        assert!(c.get_pixel(4, 59));
        assert!(!c.get_pixel(4, 40));
    }

    #[test]
    fn mono1_diff_pages_dither_and_rgb565_swap_in_place_match_oracles() {
        // 1. diff_pages_mask on 128x64 and partial-page 64x20 (masks unused high bits).
        let (ow, oh) = (128usize, 64usize);
        let prev = vec![0u8; ow * 8];
        let mut curr = prev.clone();
        {
            let mut c = Mono1Canvas::new_packed(&mut curr, ow, oh);
            assert_eq!(c.diff_pages_mask(&prev), 0);
            c.set_pixel(0, 0, MonoColor::On); // page 0
            c.set_pixel(127, 27, MonoColor::On); // page 3
            c.set_pixel(63, 63, MonoColor::On); // page 7
            assert_eq!(c.diff_pages_mask(&prev), (1 << 0) | (1 << 3) | (1 << 7));
        }

        let (pw, ph) = (19usize, 20usize); // 3 pages; page 2 uses only bits 0..3
        let mut prev_p = vec![0u8; pw * 3];
        let mut curr_p = prev_p.clone();
        // Flip unused high bits (4..7) on page 2 -> must NOT trigger dirty bit!
        curr_p[2 * pw + 5] = 0xF0;
        curr_p[2 * pw + 18] = 0x80;
        assert_eq!(mono1_diff_pages_mask(&prev_p, pw, &curr_p, pw, pw, ph), 0);
        // Flip visible bit 3 on page 2 -> must set bit 2!
        curr_p[2 * pw + 18] |= 0x08;
        assert_eq!(
            mono1_diff_pages_mask(&prev_p, pw, &curr_p, pw, pw, ph),
            1 << 2
        );
        prev_p[pw] = 1;
        assert_eq!(
            mono1_diff_pages_mask(&prev_p, pw, &curr_p, pw, pw, ph),
            (1 << 1) | (1 << 2)
        );

        // 2. r8_to_mono1_dither matches per-pixel 4x4 Bayer oracle + page-band split parity.
        for w in [1usize, 3, 4, 5, 13, 19] {
            for h in [1usize, 7, 8, 12, 20] {
                let ss = w + 3;
                let ds = w + 2;
                let pages = h.div_ceil(8);
                let mut src = vec![0u8; ss * h];
                for y in 0..h {
                    for x in 0..w {
                        src[y * ss + x] = ((x * 29 + y * 53 + (x ^ y) * 7) & 255) as u8;
                    }
                }
                let mut oracle = vec![0u8; ds * pages];
                {
                    let mut c = Mono1Canvas::new(&mut oracle, ds, w, h);
                    for y in 0..h {
                        for x in 0..w {
                            if src[y * ss + x] >= BAYER_4X4_MONO1_THR[y & 3][x & 3] {
                                c.set_pixel(x as i32, y as i32, MonoColor::On);
                            }
                        }
                    }
                }
                let mut got = vec![0u8; ds * pages];
                {
                    let mut c = Mono1Canvas::new(&mut got, ds, w, h);
                    c.dither_r8(&src, ss);
                }
                assert_eq!(got, oracle, "mono1 dither mismatch {w}x{h}");

                let mut split = vec![0u8; ds * pages];
                let mid = pages / 2;
                for pr in [0..mid, mid..pages] {
                    if !pr.is_empty() {
                        let off = pr.start * ds;
                        r8_to_mono1_dither_page_band(&src, ss, w, h, &mut split[off..], ds, pr);
                    }
                }
                assert_eq!(got, split, "mono1 dither split mismatch {w}x{h}");
            }
        }
        // Endpoints: 0 -> all off, 255 -> all on, 128 -> exact 50% lit on 16x16.
        let black = vec![0u8; 16 * 16];
        let white = vec![255u8; 16 * 16];
        let mid_gray = vec![128u8; 16 * 16];
        let mut out = vec![0u8; 16 * 2];
        r8_to_mono1_dither(&black, 16, 16, 16, &mut out, 16);
        assert!(out.iter().all(|&b| b == 0x00));
        r8_to_mono1_dither(&white, 16, 16, 16, &mut out, 16);
        assert!(out.iter().all(|&b| b == 0xFF));
        r8_to_mono1_dither(&mid_gray, 16, 16, 16, &mut out, 16);
        let lit_bits: u32 = out.iter().map(|b| b.count_ones()).sum();
        assert_eq!(lit_bits, 128);

        // 3. rgb565_swap_endian_in_place_band & Rgb565Canvas::swap_endian_in_place.
        let (sw, sh) = (17usize, 9usize);
        let stride = sw * 2 + 6;
        let mut orig = vec![0u8; stride * sh];
        for (i, b) in orig.iter_mut().enumerate() {
            *b = ((i * 31 + 7) & 255) as u8;
        }
        let mut oop = orig.clone();
        rgb565_swap_endian_band(&orig, stride, &mut oop, stride, sw, 0..sh);
        let mut ip = orig.clone();
        {
            let mut c = Rgb565Canvas::new(&mut ip, stride, sw, sh, Rgb565Order::Le);
            c.swap_endian_in_place();
            assert_eq!(c.order(), Rgb565Order::Be);
        }
        assert_eq!(ip, oop);
        // Double swap returns exact original.
        rgb565_swap_endian_in_place_band(&mut ip, stride, sw, 0..sh);
        assert_eq!(ip, orig);
    }

    #[test]
    fn draw_histogram_rgb565_16_32_64_bins_marker_and_canvas_parity() {
        let sentinel = rgb565_le(255, 0, 255);
        let (fw, fh) = (160usize, 80usize);
        let fs = fw * 2 + 4;
        let rect = CanvasRect::new(12, 8, 130, 52);

        let mut bins = [0u32; 256];
        for (i, slot) in bins.iter_mut().enumerate() {
            let d1 = i.abs_diff(48);
            let d2 = i.abs_diff(204);
            *slot = if d1 < 16 {
                (16 - d1) as u32 * 50
            } else if d2 < 20 {
                (20 - d2) as u32 * 80
            } else {
                0
            };
        }
        let otsu = crate::isp::r8_otsu_threshold(&bins);
        let marker_col = rgb565_le(252, 212, 32);
        let high_col = rgb565_le(56, 224, 144);

        for bin_mode in [
            HistogramBins::Bins16,
            HistogramBins::Bins32,
            HistogramBins::Bins64,
        ] {
            let mut style = HistogramStyle::default_for_order(Rgb565Order::Le, bin_mode);
            style.marker = Some((otsu, marker_col));
            style.high_fg = Some(high_col);
            style.bar_gap = 1;

            let mut fb1 = vec![0u8; fs * fh];
            fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
            let mut fb2 = fb1.clone();

            draw_histogram_rgb565(
                &mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, &bins, style,
            );
            {
                let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
                let mut sub = root.sub_canvas(rect);
                sub.draw_histogram_rgb565(CanvasRect::new(0, 0, rect.w, rect.h), &bins, style);
            }
            assert_eq!(fb1, fb2, "histogram canvas parity failed for {bin_mode:?}");

            // Outside rect untouched sentinel; marker line & both bar colors present inside rect.
            assert_eq!(
                &fb1[rect.y * fs + (rect.x - 1) * 2..rect.y * fs + rect.x * 2],
                &sentinel
            );
            let mut seen_low = false;
            let mut seen_high = false;
            let mut seen_marker = false;
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    let px = [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]];
                    if px == style.bar_fg {
                        seen_low = true;
                    } else if px == high_col {
                        seen_high = true;
                    } else if px == marker_col {
                        seen_marker = true;
                    }
                }
            }
            assert!(
                seen_low && seen_high && seen_marker,
                "missing histogram regions for {bin_mode:?}: low={seen_low} high={seen_high} marker={seen_marker}"
            );
        }

        // Empty histogram renders background + border cleanly without panic.
        let mut empty_fb = vec![0u8; fs * fh];
        let style = HistogramStyle::default_for_order(Rgb565Order::Le, HistogramBins::Bins32);
        draw_histogram_rgb565(
            &mut empty_fb,
            fs,
            fw,
            fh,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            &[0u32; 256],
            style,
        );
    }

    #[test]
    fn gaussian_3x3_and_5x5_r8_match_2d_oracle_and_split_bands() {
        let oracle_3x3 =
            |src: &[u8], stride: usize, w: usize, h: usize, x: usize, y: usize| -> u8 {
                const K: [u32; 3] = [1, 2, 1];
                let mut sum = 0u32;
                for (ky, &wy) in K.iter().enumerate() {
                    let sy = (y + ky).saturating_sub(1).min(h - 1);
                    for (kx, &wx) in K.iter().enumerate() {
                        let sx = (x + kx).saturating_sub(1).min(w - 1);
                        sum += src[sy * stride + sx] as u32 * wy * wx;
                    }
                }
                ((sum + 8) >> 4) as u8
            };

        let oracle_5x5 =
            |src: &[u8], stride: usize, w: usize, h: usize, x: usize, y: usize| -> u8 {
                const K: [u32; 5] = [1, 4, 6, 4, 1];
                let mut sum = 0u32;
                for (ky, &wy) in K.iter().enumerate() {
                    let sy = (y + ky).saturating_sub(2).min(h - 1);
                    for (kx, &wx) in K.iter().enumerate() {
                        let sx = (x + kx).saturating_sub(2).min(w - 1);
                        sum += src[sy * stride + sx] as u32 * wy * wx;
                    }
                }
                ((sum + 128) >> 8) as u8
            };

        // Zero-width no-op smoke check.
        gaussian_3x3_r8_row(&[], &[], &[], &mut [], 0);
        gaussian_5x5_r8_row([&[], &[], &[], &[], &[]], &mut [], 0);

        for &w in &[1usize, 2, 3, 4, 5, 6, 7, 8, 9, 13, 19] {
            for &h in &[1usize, 2, 3, 5, 11] {
                let src_stride = w + 5;
                let dst_stride = w + 3;
                let src: std::vec::Vec<u8> = (0..src_stride * h)
                    .map(|i| ((i * 73 + 29) & 0xFF) as u8)
                    .collect();

                let mut want3 = vec![0xA5; dst_stride * h];
                let mut want5 = vec![0xA5; dst_stride * h];
                for y in 0..h {
                    for x in 0..w {
                        want3[y * dst_stride + x] = oracle_3x3(&src, src_stride, w, h, x, y);
                        want5[y * dst_stride + x] = oracle_5x5(&src, src_stride, w, h, x, y);
                    }
                }

                let mut got3 = vec![0xA5; dst_stride * h];
                let mut got5 = vec![0xA5; dst_stride * h];
                crate::isp::gaussian_3x3_r8_band(
                    &src,
                    src_stride,
                    w,
                    h,
                    &mut got3,
                    dst_stride,
                    0..h,
                );
                crate::isp::gaussian_5x5_r8_band(
                    &src,
                    src_stride,
                    w,
                    h,
                    &mut got5,
                    dst_stride,
                    0..h,
                );
                assert_eq!(got3, want3, "gaussian_3x3 {w}x{h}");
                assert_eq!(got5, want5, "gaussian_5x5 {w}x{h}");
            }
        }

        // Constant-image preservation and 3-way N-core band split parity.
        let (w, h) = (19usize, 11usize);
        let src_stride = w + 4;
        let dst_stride = w + 6;
        for &val in &[0u8, 127, 255] {
            let src = vec![val; src_stride * h];
            let mut d3 = vec![0x55; dst_stride * h];
            let mut d5 = vec![0x55; dst_stride * h];
            gaussian_3x3_r8_band(&src, src_stride, w, h, &mut d3, dst_stride, 0..h);
            gaussian_5x5_r8_band(&src, src_stride, w, h, &mut d5, dst_stride, 0..h);
            for y in 0..h {
                assert!(
                    d3[y * dst_stride..y * dst_stride + w]
                        .iter()
                        .all(|&p| p == val)
                );
                assert!(
                    d5[y * dst_stride..y * dst_stride + w]
                        .iter()
                        .all(|&p| p == val)
                );
            }
        }

        let src: std::vec::Vec<u8> = (0..src_stride * h)
            .map(|i| ((i * 101 + 17) & 0xFF) as u8)
            .collect();
        let mut full3 = vec![0x77; dst_stride * h];
        let mut full5 = vec![0x77; dst_stride * h];
        gaussian_3x3_r8_band(&src, src_stride, w, h, &mut full3, dst_stride, 0..h);
        gaussian_5x5_r8_band(&src, src_stride, w, h, &mut full5, dst_stride, 0..h);

        let mut split3 = vec![0x77; dst_stride * h];
        let mut split5 = vec![0x77; dst_stride * h];
        {
            let (b0, rest) = split3.split_at_mut(3 * dst_stride);
            let (b1, b2) = rest.split_at_mut(4 * dst_stride);
            gaussian_3x3_r8_band(&src, src_stride, w, h, b0, dst_stride, 0..3);
            gaussian_3x3_r8_band(&src, src_stride, w, h, b1, dst_stride, 3..7);
            gaussian_3x3_r8_band(&src, src_stride, w, h, b2, dst_stride, 7..h);
        }
        {
            let (b0, rest) = split5.split_at_mut(3 * dst_stride);
            let (b1, b2) = rest.split_at_mut(4 * dst_stride);
            gaussian_5x5_r8_band(&src, src_stride, w, h, b0, dst_stride, 0..3);
            gaussian_5x5_r8_band(&src, src_stride, w, h, b1, dst_stride, 3..7);
            gaussian_5x5_r8_band(&src, src_stride, w, h, b2, dst_stride, 7..h);
        }
        assert_eq!(split3, full3);
        assert_eq!(split5, full5);
    }

    #[test]
    fn r8_adaptive_threshold_band_matches_oracle_tiles_and_gradient() {
        let oracle = |src: &[u8],
                      src_stride: usize,
                      w: usize,
                      h: usize,
                      r: usize,
                      c_offset: i16|
         -> std::vec::Vec<u8> {
            let r = r.clamp(1, 15);
            let k = 2 * r + 1;
            let area = (k * k) as i32;
            let bias = (c_offset as i32) * area;
            let mut out = vec![0u8; w * h];
            for y in 0..h {
                for x in 0..w {
                    let mut sum = 0i32;
                    for dy in 0..k {
                        let sy = (y + dy).saturating_sub(r).min(h - 1);
                        for dx in 0..k {
                            let sx = (x + dx).saturating_sub(r).min(w - 1);
                            sum += src[sy * src_stride + sx] as i32;
                        }
                    }
                    let px = src[y * src_stride + x] as i32;
                    out[y * w + x] = if px * area > sum - bias { 255 } else { 0 };
                }
            }
            out
        };

        // Cover narrow, tile-exact (64), tile+1 (65), and multi-tile interior + edge (133).
        for &(w, h) in &[
            (1usize, 1usize),
            (5, 5),
            (19, 11),
            (64, 9),
            (65, 9),
            (133, 17),
        ] {
            let src_stride = w + 7;
            let dst_stride = w + 5;
            let src: std::vec::Vec<u8> = (0..src_stride * h)
                .map(|i| ((i * 67 + 41) & 0xFF) as u8)
                .collect();

            for &radius in &[1usize, 3, 7, 15] {
                for &c_offset in &[-10i16, 0, 12] {
                    let want = oracle(&src, src_stride, w, h, radius, c_offset);
                    let mut got = vec![0xCC; dst_stride * h];
                    crate::isp::r8_adaptive_threshold_band(
                        &src,
                        src_stride,
                        w,
                        h,
                        &mut got,
                        dst_stride,
                        radius,
                        c_offset,
                        0..h,
                    );
                    for y in 0..h {
                        assert_eq!(
                            &got[y * dst_stride..y * dst_stride + w],
                            &want[y * w..(y + 1) * w],
                            "adaptive_threshold {w}x{h} r={radius} c={c_offset} row={y}"
                        );
                        // Padding bytes untouched.
                        assert!(
                            got[y * dst_stride + w..(y + 1) * dst_stride]
                                .iter()
                                .all(|&b| b == 0xCC)
                        );
                    }
                }
            }
        }

        // 3-way N-core band split parity on a multi-tile frame (133x17, r=7).
        let (w, h) = (133usize, 17usize);
        let src_stride = w + 3;
        let dst_stride = w + 4;
        let src: std::vec::Vec<u8> = (0..src_stride * h)
            .map(|i| ((i * 97 + 13) & 0xFF) as u8)
            .collect();
        let mut full = vec![0x99; dst_stride * h];
        r8_adaptive_threshold_band(&src, src_stride, w, h, &mut full, dst_stride, 7, 6, 0..h);

        let mut split = vec![0x99; dst_stride * h];
        let (b0, rest) = split.split_at_mut(4 * dst_stride);
        let (b1, b2) = rest.split_at_mut(7 * dst_stride);
        r8_adaptive_threshold_band(&src, src_stride, w, h, b0, dst_stride, 7, 6, 0..4);
        r8_adaptive_threshold_band(&src, src_stride, w, h, b1, dst_stride, 7, 6, 4..11);
        r8_adaptive_threshold_band(&src, src_stride, w, h, b2, dst_stride, 7, 6, 11..h);
        assert_eq!(split, full);

        // Uneven-lighting gradient: dark vertical bars on a 40..220 ramp are detected as 0
        // regardless of whether they sit in the dark left or bright right side.
        let (gw, gh) = (96usize, 24usize);
        let mut grad = vec![0u8; gw * gh];
        for y in 0..gh {
            for x in 0..gw {
                let ramp = (40 + (x * 180) / (gw - 1)) as u8;
                let on_bar = (18..=20).contains(&x) || (72..=74).contains(&x);
                grad[y * gw + x] = if on_bar { ramp - 35 } else { ramp };
            }
        }
        let mut mask = vec![0u8; gw * gh];
        r8_adaptive_threshold_band(&grad, gw, gw, gh, &mut mask, gw, 5, 10, 0..gh);
        // Both dark bars become 0, while uniform ramp pixels away from bars stay 255.
        assert_eq!(mask[12 * gw + 19], 0);
        assert_eq!(mask[12 * gw + 73], 0);
        assert_eq!(mask[12 * gw + 5], 255);
        assert_eq!(mask[12 * gw + 45], 255);
        assert_eq!(mask[12 * gw + 90], 255);
    }

    #[test]
    fn scatter_plot_rgb565_renders_fixed_auto_trail_and_matches_canvas() {
        let sentinel = rgb565_le(255, 0, 255);
        let (fw, fh) = (180usize, 140usize);
        let fs = fw * 2 + 4;
        let rect = CanvasRect::new(14, 12, 120, 100);

        let override_col = rgb565_le(248, 64, 96);
        let pts = [
            ScatterPoint::new(-80, -40),
            ScatterPoint::colored(-20, 30, override_col),
            ScatterPoint::new(40, -10),
            ScatterPoint::new(75, 60),
        ];

        for (x_range, y_range, mr) in [
            (
                ScatterRange::Fixed {
                    min: -100,
                    max: 100,
                },
                ScatterRange::Fixed {
                    min: -100,
                    max: 100,
                },
                2usize,
            ),
            (
                ScatterRange::Auto { symmetric: true },
                ScatterRange::Auto { symmetric: true },
                1usize,
            ),
            (
                ScatterRange::Auto { symmetric: false },
                ScatterRange::Auto { symmetric: false },
                0usize,
            ),
            (
                ScatterRange::Fixed {
                    min: 100,
                    max: -100,
                },
                ScatterRange::Fixed { min: 50, max: 50 },
                3usize,
            ),
        ] {
            let mut style = ScatterPlotStyle::default_for_order(Rgb565Order::Le);
            style.x_range = x_range;
            style.y_range = y_range;
            style.marker_radius = mr;

            let mut fb1 = vec![0u8; fs * fh];
            fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
            let mut fb2 = fb1.clone();

            draw_scatter_plot_rgb565(
                &mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, &pts, style,
            );
            {
                let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
                let mut sub = root.sub_canvas(rect);
                sub.draw_scatter_plot_rgb565(CanvasRect::new(0, 0, rect.w, rect.h), &pts, style);
            }
            assert_eq!(fb1, fb2, "scatter canvas parity failed for mr={mr}");

            // Sentinel outside rect untouched on all 4 borders.
            assert_eq!(
                &fb1[rect.y * fs + (rect.x - 1) * 2..rect.y * fs + rect.x * 2],
                &sentinel
            );
            assert_eq!(
                &fb1[(rect.y - 1) * fs + rect.x * 2..(rect.y - 1) * fs + (rect.x + 1) * 2],
                &sentinel
            );

            // Key visual components appear inside rect.
            let border_col = style.border.unwrap();
            let axis_col = style.axis_fg.unwrap();
            let trail_col = style.trail_fg.unwrap();
            let head_col = style.head_fg.unwrap();
            let (
                mut seen_border,
                mut seen_axis,
                mut seen_trail,
                mut seen_pt,
                mut seen_ov,
                mut seen_hd,
            ) = (false, false, false, false, false, false);
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    let px = [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]];
                    if px == border_col {
                        seen_border = true;
                    } else if px == axis_col {
                        seen_axis = true;
                    } else if px == trail_col {
                        seen_trail = true;
                    } else if px == style.point_fg {
                        seen_pt = true;
                    } else if px == override_col {
                        seen_ov = true;
                    } else if px == head_col {
                        seen_hd = true;
                    }
                }
            }
            assert!(
                seen_border && seen_axis && seen_trail && seen_pt && seen_ov && seen_hd,
                "missing scatter elements for mr={mr}: border={seen_border} axis={seen_axis} trail={seen_trail} pt={seen_pt} ov={seen_ov} hd={seen_hd}"
            );
        }

        // Degenerate / extreme cases: empty points, single point, and i32::MIN/MAX bounds.
        let mut fb = vec![0u8; fs * fh];
        let style = ScatterPlotStyle::default_for_order(Rgb565Order::Be);
        draw_scatter_plot_rgb565(
            &mut fb,
            fs,
            fw,
            fh,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            &[],
            style,
        );
        draw_scatter_plot_rgb565(
            &mut fb,
            fs,
            fw,
            fh,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            &[ScatterPoint::new(0, 0)],
            style,
        );
        draw_scatter_plot_rgb565(
            &mut fb,
            fs,
            fw,
            fh,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            &[
                ScatterPoint::new(i32::MIN, i32::MIN),
                ScatterPoint::new(i32::MAX, i32::MAX),
            ],
            style,
        );
    }

    #[test]
    fn btc4x4_codec_exact_two_tone_edges_q18_recip_and_split_bands() {
        // 1. Exact 4x compression sizing: 320x240 -> 80x60 blocks * 4 B = 19,200 B.
        assert_eq!(Btc4x4::blocks_x(320), 80);
        assert_eq!(Btc4x4::blocks_y(240), 60);
        assert_eq!(Btc4x4::row_bytes(320), 320);
        assert_eq!(Btc4x4::encoded_size(320, 240), 19_200);

        // 2. Exhaustive Q18 reciprocal table verification across all n=1..=16, sum=0..=255*n.
        for n in 1u32..=16 {
            for sum in 0..=255 * n {
                let got = btc_mean_u8(sum, n);
                let exact_round = ((sum + (n >> 1)) / n) as u8;
                let exact_floor = (sum / n) as u8;
                if sum % n == 0 {
                    assert_eq!(got, exact_floor, "exact multiple n={n} sum={sum}");
                } else {
                    // Exact match on every non-tie; exact half-ties (2*rem == n) may round either way.
                    let rem = sum % n;
                    if rem * 2 != n {
                        assert_eq!(got, exact_round, "non-tie n={n} sum={sum}");
                    } else {
                        assert!(got == exact_floor || got == exact_floor + 1);
                    }
                }
            }
        }

        // 3. Uniform blocks (0..=255) and sharp 2-tone fiducial-tag blocks round-trip bit-exactly!
        for v in 0u8..=255 {
            let blk = [v; 16];
            let enc = Btc4x4::encode_block(&blk);
            assert_eq!(enc, [v, v, 0, 0]);
            assert_eq!(Btc4x4::decode_block(enc), blk);
        }
        for &(lo, hi, mask) in &[
            (16u8, 240u8, 0x00FFu16), // sharp horizontal edge
            (22, 232, 0x3333u16),     // sharp vertical edge
            (10, 250, 0x5A5Au16),     // checkerboard
            (30, 210, 0x0137u16),     // diagonal corner
            (40, 200, 0x0001u16),     // single bright pixel
            (40, 200, 0xFFFEu16),     // single dark pixel
        ] {
            let mut blk = [0u8; 16];
            for (i, slot) in blk.iter_mut().enumerate() {
                *slot = if ((mask >> i) & 1) != 0 { hi } else { lo };
            }
            let enc = Btc4x4::encode_block(&blk);
            let parsed = Btc4x4Block::from_bytes(enc);
            assert_eq!(parsed.to_bytes(), enc);
            assert_eq!(parsed.lo, lo);
            assert_eq!(parsed.hi, hi);
            assert_eq!(parsed.mask, mask);
            assert_eq!(Btc4x4::decode_block(enc), blk);
        }

        // 4. Band encode/decode across odd & aligned sizes, padded strides, and 3-way band splits.
        for &(w, h) in &[(1usize, 1usize), (3, 5), (13, 9), (16, 12), (37, 25)] {
            let src_s = w + 5;
            let dst_s = w + 7;
            let bx = Btc4x4::blocks_x(w);
            let by = Btc4x4::blocks_y(h);
            let blk_s = bx * 4 + 4;

            let mut src = vec![0u8; src_s * h];
            for y in 0..h {
                for x in 0..w {
                    // Mix two-tone tag squares and smooth gradient.
                    src[y * src_s + x] = if (x ^ y) & 4 != 0 {
                        220 - ((x * 3) & 31) as u8
                    } else {
                        28 + ((y * 5) & 31) as u8
                    };
                }
            }

            // Naive per-block reference oracle.
            let mut want_enc = vec![0xAAu8; blk_s * by];
            let mut want_dec = vec![0x55u8; dst_s * h];
            for row_b in 0..by {
                for col_b in 0..bx {
                    let mut p = [0u8; 16];
                    for r in 0..4 {
                        let sy = (row_b * 4 + r).min(h - 1);
                        for c in 0..4 {
                            let sx = (col_b * 4 + c).min(w - 1);
                            p[r * 4 + c] = src[sy * src_s + sx];
                        }
                    }
                    let enc = Btc4x4::encode_block(&p);
                    let off = row_b * blk_s + col_b * 4;
                    want_enc[off..off + 4].copy_from_slice(&enc);

                    let dec = Btc4x4::decode_block(enc);
                    for r in 0..4 {
                        let dy = row_b * 4 + r;
                        if dy >= h {
                            break;
                        }
                        for c in 0..4 {
                            let dx = col_b * 4 + c;
                            if dx >= w {
                                break;
                            }
                            want_dec[dy * dst_s + dx] = dec[r * 4 + c];
                        }
                    }
                }
            }

            let mut got_enc = vec![0xAAu8; blk_s * by];
            crate::isp::encode_r8_btc4x4_band(&src, src_s, w, h, &mut got_enc, blk_s, 0..by);
            assert_eq!(got_enc, want_enc, "btc4x4 encode {w}x{h}");

            let mut got_dec = vec![0x55u8; dst_s * h];
            crate::isp::decode_r8_btc4x4_band(&got_enc, blk_s, w, h, &mut got_dec, dst_s, 0..by);
            assert_eq!(got_dec, want_dec, "btc4x4 decode {w}x{h}");

            // 3-way N-core band split parity on both encode and decode.
            if by >= 3 {
                let s1 = 1usize;
                let s2 = by / 2 + 1;
                let mut sp_enc = vec![0xAAu8; blk_s * by];
                {
                    let (b0, rest) = sp_enc.split_at_mut(s1 * blk_s);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * blk_s);
                    encode_r8_btc4x4_band(&src, src_s, w, h, b0, blk_s, 0..s1);
                    encode_r8_btc4x4_band(&src, src_s, w, h, b1, blk_s, s1..s2);
                    encode_r8_btc4x4_band(&src, src_s, w, h, b2, blk_s, s2..by);
                }
                assert_eq!(sp_enc, want_enc, "btc4x4 split encode {w}x{h}");

                let mut sp_dec = vec![0x55u8; dst_s * h];
                {
                    let (b0, rest) = sp_dec.split_at_mut((s1 * 4) * dst_s);
                    let (b1, b2) = rest.split_at_mut(((s2 - s1) * 4) * dst_s);
                    decode_r8_btc4x4_band(&got_enc, blk_s, w, h, b0, dst_s, 0..s1);
                    decode_r8_btc4x4_band(&got_enc, blk_s, w, h, b1, dst_s, s1..s2);
                    decode_r8_btc4x4_band(&got_enc, blk_s, w, h, b2, dst_s, s2..by);
                }
                assert_eq!(sp_dec, want_dec, "btc4x4 split decode {w}x{h}");
            }
        }
    }

    #[test]
    fn latency_bars_rgb565_renders_five_bars_budget_and_matches_canvas() {
        // 1. LatencyStats::from_sorted_samples accuracy & empty edge case.
        assert_eq!(
            LatencyStats::from_sorted_samples(&[]),
            LatencyStats::new(0, 0, 0, 0, 0)
        );
        let mut samples = std::vec::Vec::new();
        for i in 1u32..=100 {
            samples.push(i * 100);
        }
        let s = LatencyStats::from_sorted_samples(&samples);
        assert_eq!(s.avg, 5_050);
        assert_eq!(s.p50, 5_100);
        assert_eq!(s.p90, 9_000);
        assert_eq!(s.p99, 9_900);
        assert_eq!(s.max, 10_000);

        // 2. Canvas parity, zero bleed outside rect, all 5 bars + budget marker + labels present.
        let sentinel = rgb565_le(255, 0, 255);
        let (fw, fh) = (220usize, 110usize);
        let fs = fw * 2 + 4;
        let rect = CanvasRect::new(10, 8, 196, 86);
        let stats = LatencyStats::new(6_200, 5_800, 9_400, 14_200, 18_500);
        let budget_col = rgb565_le(255, 255, 255);

        let mut style = LatencyBarsStyle::default_for_order(Rgb565Order::Le);
        style.budget_marker = Some((16_667, budget_col));

        let mut fb1 = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
        let mut fb2 = fb1.clone();

        draw_latency_bars_rgb565(
            &mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, stats, style,
        );
        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            let mut sub = root.sub_canvas(rect);
            sub.draw_latency_bars_rgb565(CanvasRect::new(0, 0, rect.w, rect.h), stats, style);
        }
        assert_eq!(fb1, fb2, "latency_bars canvas parity mismatch");

        // Sentinel untouched outside rect.
        assert_eq!(
            &fb1[rect.y * fs + (rect.x - 1) * 2..rect.y * fs + rect.x * 2],
            &sentinel
        );
        assert_eq!(
            &fb1[(rect.y - 1) * fs + rect.x * 2..(rect.y - 1) * fs + (rect.x + 1) * 2],
            &sentinel
        );

        let mut counts = [0usize; 5];
        let bar_cols = [
            style.avg_fg,
            style.p50_fg,
            style.p90_fg,
            style.p99_fg,
            style.max_fg,
        ];
        let (mut seen_track, mut seen_label, mut seen_budget) = (false, false, false);
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let px = [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]];
                for (i, &c) in bar_cols.iter().enumerate() {
                    if px == c {
                        counts[i] += 1;
                    }
                }
                if px == style.track_bg {
                    seen_track = true;
                } else if px == style.label_fg {
                    seen_label = true;
                } else if px == budget_col {
                    seen_budget = true;
                }
            }
        }
        assert!(seen_track && seen_label && seen_budget);
        // Every one of AVG/P50/P90/P99/MAX is rendered and pixel areas follow value ordering.
        assert!(counts.iter().all(|&c| c > 0), "counts={counts:?}");
        assert!(counts[1] < counts[0]); // p50 (5800) < avg (6200)
        assert!(counts[0] < counts[2]); // avg (6200) < p90 (9400)
        assert!(counts[2] < counts[3]); // p90 (9400) < p99 (14200)
        assert!(counts[3] < counts[4]); // p99 (14200) < max (18500)

        // Compact / tiny widget, zero stats, BE byte order, fixed scale_max: no panic.
        let mut tiny_fb = vec![0u8; fs * fh];
        let mut be_style = LatencyBarsStyle::default_for_order(Rgb565Order::Be);
        be_style.scale_max = 20_000;
        draw_latency_bars_rgb565(
            &mut tiny_fb,
            fs,
            fw,
            fh,
            4,
            4,
            36,
            24,
            LatencyStats::new(0, 0, 0, 0, 0),
            be_style,
        );
    }

    #[test]
    fn btc4x4_delta_codec_matches_pixel_diff_oracle_and_prevents_drift() {
        // 1. Verify btc4x4_block_exceeds_threshold matches exact max_i |dec(c)[i] - dec(p)[i]| > thr
        //    across hundreds of diverse synthetic block pairs and thresholds.
        let mut seed = 0x1234_5678u32;
        let mut next_u32 = || -> u32 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        for _ in 0..400 {
            let p = next_u32().to_le_bytes();
            let c = if (next_u32() & 7) == 0 {
                p
            } else {
                next_u32().to_le_bytes()
            };
            let dp = Btc4x4::decode_block(p);
            let dc = Btc4x4::decode_block(c);
            let max_diff = dp
                .iter()
                .zip(&dc)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            for thr in [1u8, 4, 12, 32, 100, 255] {
                assert_eq!(
                    btc4x4_block_exceeds_threshold(p, c, thr),
                    max_diff > thr,
                    "p={p:?} c={c:?} max_diff={max_diff} thr={thr}"
                );
            }
            assert_eq!(btc4x4_block_exceeds_threshold(p, c, 0), p != c);
        }

        // 2. Static-background scene with sensor noise (±3) + moving bright box:
        //    threshold=4 rejects noisy static background while capturing 100% of moving object.
        let (w, h) = (64usize, 48usize);
        let row_b = Btc4x4::row_bytes(w);
        let by = Btc4x4::blocks_y(h);
        let sz = Btc4x4::encoded_size(w, h);

        let make_frame = |box_x: usize, noise_phase: u8| -> std::vec::Vec<u8> {
            let mut img = vec![0u8; w * h];
            for y in 0..h {
                for x in 0..w {
                    let noise =
                        ((x.wrapping_mul(7) + y.wrapping_mul(13) + noise_phase as usize) & 3) as u8;
                    let in_box = (box_x..box_x + 8).contains(&x) && (16..24).contains(&y);
                    img[y * w + x] = if in_box { 230 } else { 40 + noise };
                }
            }
            let mut enc = vec![0u8; sz];
            encode_r8_btc4x4_band(&img, w, w, h, &mut enc, row_b, 0..by);
            enc
        };

        let f0 = make_frame(8, 0);
        let f1 = make_frame(8, 2); // static scene, ±3 sensor noise only
        let f2 = make_frame(24, 3); // 8x8 box moved -> only 8 blocks (old 4 + new 4) changed!

        let mut delta = vec![0u8; (sz / 4) * BTC4X4_DELTA_RECORD_BYTES];
        // Lossless threshold=0 round-trips f0 -> f2 bit-identically.
        let n0 = crate::isp::encode_btc4x4_delta(&f0, &f2, &mut delta, 0).unwrap();
        let mut rx = f0.clone();
        let applied0 = crate::isp::decode_btc4x4_delta(&mut rx, &delta[..n0]);
        assert_eq!(applied0, n0 / BTC4X4_DELTA_RECORD_BYTES);
        assert_eq!(rx, f2);

        // With threshold=4, static noisy frame emits ZERO bytes!
        let n_static = encode_btc4x4_delta(&f0, &f1, &mut delta, 4).unwrap();
        assert_eq!(n_static, 0);

        // Moving 8x8 box emits strictly the 8 changed blocks (48 B vs 768 B = 16x smaller!).
        let mut enc_ref = f0.clone();
        let mut dec_ref = f0.clone();
        let n_move =
            crate::isp::encode_btc4x4_delta_in_place_ref(&mut enc_ref, &f2, &mut delta, 4).unwrap();
        assert_eq!(n_move, 8 * BTC4X4_DELTA_RECORD_BYTES);
        let applied = decode_btc4x4_delta(&mut dec_ref, &delta[..n_move]);
        assert_eq!(applied, 8);
        assert_eq!(enc_ref, dec_ref, "encoder and decoder references diverged");

        // Record round-trip + overflow returns None cleanly + truncated/oob decode is safe.
        let rec = Btc4x4DeltaRecord::from_bytes(delta[..6].try_into().unwrap());
        assert_eq!(rec.to_bytes(), delta[..6]);
        let mut too_small = [0u8; 10];
        let ref_before = enc_ref.clone();
        assert_eq!(
            encode_btc4x4_delta_in_place_ref(&mut enc_ref, &f0, &mut too_small, 0),
            None
        );
        assert_eq!(enc_ref, ref_before, "ref must stay untouched on overflow");

        let mut oob = [0u8; 11]; // 1 out-of-range record + 5 trailing partial bytes
        oob[..6].copy_from_slice(
            &Btc4x4DeltaRecord {
                block_idx: 60_000,
                block: Btc4x4Block {
                    lo: 1,
                    hi: 2,
                    mask: 3,
                },
            }
            .to_bytes(),
        );
        assert_eq!(decode_btc4x4_delta(&mut dec_ref, &oob), 0);
    }

    #[test]
    fn decode_btc4x4_to_rgb565_1x_and_2x_le_be_match_oracles_and_splits() {
        for &(w, h) in &[(1usize, 1usize), (3, 5), (13, 9), (16, 12), (21, 17)] {
            let bx = Btc4x4::blocks_x(w);
            let by = Btc4x4::blocks_y(h);
            let blk_s = bx * 4 + 4;
            let src_s = w + 3;
            let src: std::vec::Vec<u8> = (0..src_s * h)
                .map(|i| ((i * 61 + 23) & 0xFF) as u8)
                .collect();

            let mut blks = vec![0u8; blk_s * by];
            encode_r8_btc4x4_band(&src, src_s, w, h, &mut blks, blk_s, 0..by);

            let mut r8 = vec![0u8; w * h];
            decode_r8_btc4x4_band(&blks, blk_s, w, h, &mut r8, w, 0..by);

            // 1x LE & BE oracle via gray8_to_rgb565_{le,be}_row.
            let dst1_s = w * 2 + 6;
            let mut want1_le = vec![0xAAu8; dst1_s * h];
            let mut want1_be = vec![0xBBu8; dst1_s * h];
            for y in 0..h {
                gray8_to_rgb565_le_row(
                    &r8[y * w..(y + 1) * w],
                    &mut want1_le[y * dst1_s..y * dst1_s + w * 2],
                    w,
                );
                gray8_to_rgb565_be_row(
                    &r8[y * w..(y + 1) * w],
                    &mut want1_be[y * dst1_s..y * dst1_s + w * 2],
                    w,
                );
            }

            let mut got1_le = vec![0xAAu8; dst1_s * h];
            let mut got1_be = vec![0xBBu8; dst1_s * h];
            crate::isp::decode_btc4x4_to_rgb565_le_band(
                &blks,
                blk_s,
                w,
                h,
                &mut got1_le,
                dst1_s,
                0..by,
            );
            crate::isp::decode_btc4x4_to_rgb565_be_band(
                &blks,
                blk_s,
                w,
                h,
                &mut got1_be,
                dst1_s,
                0..by,
            );
            assert_eq!(got1_le, want1_le, "btc->rgb565 1x LE {w}x{h}");
            assert_eq!(got1_be, want1_be, "btc->rgb565 1x BE {w}x{h}");

            // 2x LE & BE oracle: each pixel duplicated 2x2.
            let (w2, h2) = (w * 2, h * 2);
            let dst2_s = w2 * 2 + 4;
            let mut want2_le = vec![0xCCu8; dst2_s * h2];
            let mut want2_be = vec![0xDDu8; dst2_s * h2];
            for sy in 0..h {
                for sx in 0..w {
                    let g = r8[sy * w + sx];
                    let le = rgb565_le(g, g, g);
                    let be = rgb565_be(g, g, g);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let off = (sy * 2 + dy) * dst2_s + (sx * 2 + dx) * 2;
                            want2_le[off..off + 2].copy_from_slice(&le);
                            want2_be[off..off + 2].copy_from_slice(&be);
                        }
                    }
                }
            }

            let mut got2_le = vec![0xCCu8; dst2_s * h2];
            let mut got2_be = vec![0xDDu8; dst2_s * h2];
            crate::isp::decode_btc4x4_to_rgb565_scale2x_le_band(
                &blks,
                blk_s,
                w,
                h,
                &mut got2_le,
                dst2_s,
                0..by,
            );
            crate::isp::decode_btc4x4_to_rgb565_scale2x_be_band(
                &blks,
                blk_s,
                w,
                h,
                &mut got2_be,
                dst2_s,
                0..by,
            );
            assert_eq!(got2_le, want2_le, "btc->rgb565 2x LE {w}x{h}");
            assert_eq!(got2_be, want2_be, "btc->rgb565 2x BE {w}x{h}");

            // 3-way N-core band split parity on both 1x and 2x.
            if by >= 3 {
                let (s1, s2) = (1usize, by / 2 + 1);
                let mut sp1 = vec![0xAAu8; dst1_s * h];
                {
                    let (b0, rest) = sp1.split_at_mut((s1 * 4) * dst1_s);
                    let (b1, b2) = rest.split_at_mut(((s2 - s1) * 4) * dst1_s);
                    decode_btc4x4_to_rgb565_le_band(&blks, blk_s, w, h, b0, dst1_s, 0..s1);
                    decode_btc4x4_to_rgb565_le_band(&blks, blk_s, w, h, b1, dst1_s, s1..s2);
                    decode_btc4x4_to_rgb565_le_band(&blks, blk_s, w, h, b2, dst1_s, s2..by);
                }
                assert_eq!(sp1, want1_le, "btc->rgb565 1x split {w}x{h}");

                let mut sp2 = vec![0xDDu8; dst2_s * h2];
                {
                    let (b0, rest) = sp2.split_at_mut((s1 * 8) * dst2_s);
                    let (b1, b2) = rest.split_at_mut(((s2 - s1) * 8) * dst2_s);
                    decode_btc4x4_to_rgb565_scale2x_be_band(&blks, blk_s, w, h, b0, dst2_s, 0..s1);
                    decode_btc4x4_to_rgb565_scale2x_be_band(&blks, blk_s, w, h, b1, dst2_s, s1..s2);
                    decode_btc4x4_to_rgb565_scale2x_be_band(&blks, blk_s, w, h, b2, dst2_s, s2..by);
                }
                assert_eq!(sp2, want2_be, "btc->rgb565 2x split {w}x{h}");
            }
        }
    }

    #[test]
    fn r8_box_downscale_2x_and_4x_match_oracles_and_split_bands() {
        for &dw in &[1usize, 2, 3, 4, 5, 7, 8, 13, 19] {
            for &dh in &[1usize, 2, 5, 11] {
                let dst_s = dw + 3;

                // 2x box downscale
                let (sw2, sh2) = (dw * 2, dh * 2);
                let src2_s = sw2 + 5;
                let src2: std::vec::Vec<u8> = (0..src2_s * sh2)
                    .map(|i| ((i * 73 + 19) & 0xFF) as u8)
                    .collect();
                let mut want2 = vec![0x55u8; dst_s * dh];
                for y in 0..dh {
                    for x in 0..dw {
                        let s = src2[(2 * y) * src2_s + 2 * x] as u32
                            + src2[(2 * y) * src2_s + 2 * x + 1] as u32
                            + src2[(2 * y + 1) * src2_s + 2 * x] as u32
                            + src2[(2 * y + 1) * src2_s + 2 * x + 1] as u32;
                        want2[y * dst_s + x] = ((s + 2) >> 2) as u8;
                    }
                }
                let mut got2 = vec![0x55u8; dst_s * dh];
                crate::isp::r8_box_downscale_2x_band(&src2, src2_s, &mut got2, dst_s, dw, 0..dh);
                assert_eq!(got2, want2, "r8_box_downscale_2x {dw}x{dh}");

                // 4x box downscale
                let (sw4, sh4) = (dw * 4, dh * 4);
                let src4_s = sw4 + 7;
                let src4: std::vec::Vec<u8> = (0..src4_s * sh4)
                    .map(|i| ((i * 97 + 31) & 0xFF) as u8)
                    .collect();
                let mut want4 = vec![0x77u8; dst_s * dh];
                for y in 0..dh {
                    for x in 0..dw {
                        let mut s = 0u32;
                        for dy in 0..4 {
                            for dx in 0..4 {
                                s += src4[(4 * y + dy) * src4_s + 4 * x + dx] as u32;
                            }
                        }
                        want4[y * dst_s + x] = ((s + 8) >> 4) as u8;
                    }
                }
                let mut got4 = vec![0x77u8; dst_s * dh];
                crate::isp::r8_box_downscale_4x_band(&src4, src4_s, &mut got4, dst_s, dw, 0..dh);
                assert_eq!(got4, want4, "r8_box_downscale_4x {dw}x{dh}");

                if dh >= 5 {
                    let (s1, s2) = (2usize, dh / 2 + 1);
                    let mut sp2 = vec![0x55u8; dst_s * dh];
                    let mut sp4 = vec![0x77u8; dst_s * dh];
                    {
                        let (b0, r) = sp2.split_at_mut(s1 * dst_s);
                        let (b1, b2) = r.split_at_mut((s2 - s1) * dst_s);
                        r8_box_downscale_2x_band(&src2, src2_s, b0, dst_s, dw, 0..s1);
                        r8_box_downscale_2x_band(&src2, src2_s, b1, dst_s, dw, s1..s2);
                        r8_box_downscale_2x_band(&src2, src2_s, b2, dst_s, dw, s2..dh);
                    }
                    {
                        let (b0, r) = sp4.split_at_mut(s1 * dst_s);
                        let (b1, b2) = r.split_at_mut((s2 - s1) * dst_s);
                        r8_box_downscale_4x_band(&src4, src4_s, b0, dst_s, dw, 0..s1);
                        r8_box_downscale_4x_band(&src4, src4_s, b1, dst_s, dw, s1..s2);
                        r8_box_downscale_4x_band(&src4, src4_s, b2, dst_s, dw, s2..dh);
                    }
                    assert_eq!(sp2, want2);
                    assert_eq!(sp4, want4);
                }
            }
        }
    }

    #[test]
    fn r8_fast9_corners_matches_naive_oracle_nms_and_split_bands() {
        // 1. Exhaustive verification of fast9_has_contiguous_9 across all 65,536 16-bit masks.
        for mask in 0u32..=0xFFFF {
            let mut naive = false;
            for start in 0..16 {
                let mut ok = true;
                for k in 0..9 {
                    if ((mask >> ((start + k) & 15)) & 1) == 0 {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    naive = true;
                    break;
                }
            }
            assert_eq!(fast9_has_contiguous_9(mask), naive, "mask=0x{mask:04x}");
        }

        // 2. Synthetic scene: flat background, straight edge (0 corners), bright square, dark
        //    square, checkerboard, and mild texture, with padded stride.
        const OFF: [(isize, isize); 16] = [
            (0, -3),
            (1, -3),
            (2, -2),
            (3, -1),
            (3, 0),
            (3, 1),
            (2, 2),
            (1, 3),
            (0, 3),
            (-1, 3),
            (-2, 2),
            (-3, 1),
            (-3, 0),
            (-3, -1),
            (-2, -2),
            (-1, -3),
        ];

        let (w, h) = (40usize, 32usize);
        let stride = w + 5;
        let mut img = vec![120u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let v = if (8..16).contains(&x) && (7..15).contains(&y) {
                    235 // bright square -> 4 sharp corners
                } else if (22..31).contains(&x) && (6..14).contains(&y) {
                    15 // dark square -> 4 sharp corners
                } else if (10..30).contains(&x) && (19..27).contains(&y) {
                    if ((x / 4) ^ (y / 4)) & 1 != 0 {
                        210
                    } else {
                        40
                    }
                } else {
                    120 + (((x * 3 + y * 5) & 7) as u8)
                };
                img[y * stride + x] = v;
            }
        }

        // Independent naive FAST-9 oracle (no cardinal prefilter, no bitmask tricks).
        let naive_score = |x: usize, y: usize, thr: u8| -> u8 {
            let c = img[y * stride + x] as i16;
            let t = thr as i16;
            let mut ring = [0i16; 16];
            for (k, &(dx, dy)) in OFF.iter().enumerate() {
                ring[k] =
                    img[((y as isize + dy) as usize) * stride + (x as isize + dx) as usize] as i16;
            }
            let mut best = 0i16;
            for start in 0..16 {
                let mut min_b = 255i16;
                let mut min_d = 255i16;
                for k in 0..9 {
                    let p = ring[(start + k) & 15];
                    min_b = min_b.min(p - c);
                    min_d = min_d.min(c - p);
                }
                if min_b > t {
                    best = best.max(min_b);
                }
                if min_d > t {
                    best = best.max(min_d);
                }
            }
            best.clamp(0, 255) as u8
        };

        for thr in [15u8, 40, 80] {
            let mut want_raw = std::vec::Vec::new();
            let mut scores = vec![0u8; w * h];
            for y in 3..h - 3 {
                for x in 3..w - 3 {
                    let s = naive_score(x, y, thr);
                    scores[y * w + x] = s;
                    if s > 0 {
                        want_raw.push(FastCorner {
                            x: x as u16,
                            y: y as u16,
                            score: s,
                        });
                    }
                }
            }
            assert!(!want_raw.is_empty());

            let mut want_nms = std::vec::Vec::new();
            for c in &want_raw {
                let (x, y, s) = (c.x as usize, c.y as usize, c.score);
                let mut keep = true;
                for dy in -1isize..=1 {
                    for dx in -1isize..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let ns =
                            scores[(y as isize + dy) as usize * w + (x as isize + dx) as usize];
                        let is_prev = dy < 0 || (dy == 0 && dx < 0);
                        if (is_prev && ns >= s) || (!is_prev && ns > s) {
                            keep = false;
                            break;
                        }
                    }
                    if !keep {
                        break;
                    }
                }
                if keep {
                    want_nms.push(*c);
                }
            }

            let mut buf = vec![FastCorner::default(); 512];
            let n_raw =
                crate::isp::r8_fast9_corners_band(&img, stride, w, h, thr, false, 0..h, &mut buf);
            assert_eq!(&buf[..n_raw], want_raw.as_slice(), "FAST-9 raw thr={thr}");

            let n_nms =
                crate::isp::r8_fast9_corners_band(&img, stride, w, h, thr, true, 0..h, &mut buf);
            assert_eq!(&buf[..n_nms], want_nms.as_slice(), "FAST-9 NMS thr={thr}");
            assert!(n_nms < n_raw, "NMS should thin clusters");

            // 3-way N-core band split parity right through the corners (y=11, y=21)!
            for nms in [false, true] {
                let mut split_all = std::vec::Vec::new();
                for r in [0..11, 11..21, 21..h] {
                    let mut sub = vec![FastCorner::default(); 512];
                    let n = r8_fast9_corners_band(&img, stride, w, h, thr, nms, r, &mut sub);
                    split_all.extend_from_slice(&sub[..n]);
                }
                let want = if nms { &want_nms } else { &want_raw };
                assert_eq!(split_all, *want, "FAST-9 split parity thr={thr} nms={nms}");
            }
        }

        // Fixed-capacity truncation, flat image (0 corners), and tiny image (<7x7 -> 0 corners).
        let mut small_out = [FastCorner::default(); 5];
        assert_eq!(
            r8_fast9_corners_band(&img, stride, w, h, 20, true, 0..h, &mut small_out),
            5
        );
        let flat = vec![100u8; 32 * 32];
        assert_eq!(
            r8_fast9_corners_band(&flat, 32, 32, 32, 10, true, 0..32, &mut small_out),
            0
        );
        assert_eq!(
            r8_fast9_corners_band(&flat, 6, 6, 6, 10, true, 0..6, &mut small_out),
            0
        );
    }

    #[test]
    fn brief256_extract_hamming_and_ratio_matcher_find_shifted_corners() {
        // 1. Validate compile-time BRIEF-256 pair table bounds and non-degeneracy.
        for &(x1, y1, x2, y2) in &BRIEF256_PAIRS {
            assert!((-15..=15).contains(&x1) && (-15..=15).contains(&y1));
            assert!((-15..=15).contains(&x2) && (-15..=15).contains(&y2));
            assert!(!(x1 == x2 && y1 == y2));
        }

        // 2. Exact Hamming distance properties.
        let zero = Brief256([0; 8]);
        let ones = Brief256([u32::MAX; 8]);
        assert_eq!(brief256_hamming(&zero, &zero), 0);
        assert_eq!(brief256_hamming(&zero, &ones), 256);
        assert_eq!(ones.hamming(&zero), 256);
        let a = Brief256([0xF0F0_00FF, 1, 2, 4, 8, 16, 32, 64]);
        let b = Brief256([0x0F0F_00FF, 0, 2, 0, 8, 0, 32, 0]);
        assert_eq!(brief256_hamming(&a, &b), 16 + 4);

        // 3. Textured image + (+5, -3) shifted copy: FAST-9 + BRIEF-256 + Lowe 3/4 ratio match.
        let (w, h) = (96usize, 80usize);
        let stride = w + 5;
        let sample_tex = |gx: i32, gy: i32| -> u8 {
            // Distinct multi-frequency pseudo-random texture + crisp feature squares.
            let h1 = (gx.wrapping_mul(374_761_393) ^ gy.wrapping_mul(668_265_263)) as u32;
            let h2 = h1.wrapping_mul(2_246_822_519) >> 24;
            let sq = if ((gx - 30).abs() <= 4 && (gy - 30).abs() <= 4)
                || ((gx - 62).abs() <= 5 && (gy - 28).abs() <= 5)
                || ((gx - 46).abs() <= 4 && (gy - 52).abs() <= 4)
            {
                235u32
            } else {
                (h2 >> 1) + 20
            };
            sq as u8
        };

        let mut img0 = vec![0u8; stride * h];
        let mut img1 = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                img0[y * stride + x] = sample_tex(x as i32, y as i32);
                img1[y * stride + x] = sample_tex(x as i32 - 5, y as i32 + 3);
            }
        }

        // Smooth slightly before BRIEF (standard BRIEF workflow).
        let mut s0 = vec![0u8; stride * h];
        let mut s1 = vec![0u8; stride * h];
        gaussian_3x3_r8_band(&img0, stride, w, h, &mut s0, stride, 0..h);
        gaussian_3x3_r8_band(&img1, stride, w, h, &mut s1, stride, 0..h);

        let mut c0 = [FastCorner::default(); 64];
        let mut c1 = [FastCorner::default(); 64];
        let n0 = r8_fast9_corners_band(&img0, stride, w, h, 45, true, 0..h, &mut c0);
        let n1 = r8_fast9_corners_band(&img1, stride, w, h, 45, true, 0..h, &mut c1);
        assert!(n0 >= 8 && n1 >= 8, "n0={n0} n1={n1}");

        let mut d0 = [Brief256::default(); 64];
        let mut d1 = [Brief256::default(); 64];
        assert_eq!(
            crate::isp::r8_brief256_extract(&s0, stride, w, h, &c0[..n0], &mut d0),
            n0
        );
        assert_eq!(
            crate::isp::r8_brief256_extract(&s1, stride, w, h, &c1[..n1], &mut d1),
            n1
        );

        let mut matches = [BriefMatch::default(); 64];
        let nm = crate::isp::brief256_match_ratio(&d0[..n0], &d1[..n1], 32, 3, 4, &mut matches);
        assert!(nm >= 6, "expected >=6 clean matches, got {nm}");
        for m in &matches[..nm] {
            let p0 = c0[m.query_idx as usize];
            let p1 = c1[m.train_idx as usize];
            assert_eq!(
                (p1.x as i32 - p0.x as i32, p1.y as i32 - p0.y as i32),
                (5, -3),
                "wrong match {m:?}: {p0:?} -> {p1:?}"
            );
            assert!(m.distance <= 32);
        }

        // 4. Lowe ratio test rejects ambiguous duplicate train descriptors.
        let q = [Brief256([0xAAAA_5555; 8])];
        let t_dup = [Brief256([0xAAAA_5555; 8]), Brief256([0xAAAA_5554; 8])];
        let mut m_out = [BriefMatch::default(); 4];
        // best=0, second=1 => 0 * 4 <= 1 * 3 passes! Now make best=10, second=11 => 10*4 > 11*3 rejects!
        let q_amb = [Brief256([0x0000_03FF, 0, 0, 0, 0, 0, 0, 0])];
        let t_amb = [
            Brief256([0; 8]),                             // dist = 10
            Brief256([0x0000_0400, 0, 0, 0, 0, 0, 0, 0]), // dist = 11
        ];
        assert_eq!(brief256_match_ratio(&q, &t_dup, 32, 3, 4, &mut m_out), 1);
        assert_eq!(
            brief256_match_ratio(&q_amb, &t_amb, 32, 3, 4, &mut m_out),
            0
        );

        // Border clamping smoke test: corner at (0, 0) and (w-1, h-1) never panics.
        let edge_c = [
            FastCorner {
                x: 0,
                y: 0,
                score: 50,
            },
            FastCorner {
                x: (w - 1) as u16,
                y: (h - 1) as u16,
                score: 50,
            },
        ];
        let mut edge_d = [Brief256::default(); 2];
        assert_eq!(
            r8_brief256_extract(&s0, stride, w, h, &edge_c, &mut edge_d),
            2
        );
    }

    #[test]
    fn r8_track_corners_sad_band_recovers_integer_and_subpixel_shifts_and_splits() {
        // 1. Parabolic Q4 subpixel formula checks.
        assert_eq!(parabolic_sub_q4(100, 20, 100), 0);
        assert_eq!(parabolic_sub_q4(100, 20, 20), 8);
        assert_eq!(parabolic_sub_q4(20, 20, 100), -8);
        assert_eq!(parabolic_sub_q4(50, 50, 50), 0); // flat floor
        assert_eq!(parabolic_sub_q4(10, 50, 10), 0); // non-convex

        // 2. Build rich smooth+textured scene at 2x resolution so we can sample exact integer AND
        //    half-pixel shifts cleanly.
        let (w, h) = (64usize, 48usize);
        let prev_s = w + 5;
        let curr_s = w + 7;
        let eval_2x = |x2: i32, y2: i32| -> u8 {
            // Clean well-separated 2D bowls (no overlap/aliasing) for exact integer & subpixel tests.
            let bowl = |cx2: i32, cy2: i32| -> i32 {
                let dx = x2 - cx2;
                let dy = y2 - cy2;
                (400 - (dx * dx + dy * dy)).max(0) / 2
            };
            let v = 30 + bowl(44, 36) + bowl(84, 58) + bowl(60, 72) + bowl(36, 68) + bowl(92, 32);
            v.clamp(10, 245) as u8
        };

        let mut prev = vec![0u8; prev_s * h];
        let mut curr_int = vec![0u8; curr_s * h];
        let mut curr_sub = vec![0u8; curr_s * h];
        for y in 0..h {
            for x in 0..w {
                prev[y * prev_s + x] = eval_2x(x as i32 * 2, y as i32 * 2);
                // Integer shift (+4, -3) px => curr(x, y) = prev(x - 4, y + 3)
                curr_int[y * curr_s + x] = eval_2x((x as i32 - 4) * 2, (y as i32 + 3) * 2);
                // Half-pixel shift (+2.5, +1.5) px => 2x coords shifted by (-5, -3)
                curr_sub[y * curr_s + x] = eval_2x(x as i32 * 2 - 5, y as i32 * 2 - 3);
            }
        }

        let corners = [
            FastCorner {
                x: 22,
                y: 18,
                score: 90,
            },
            FastCorner {
                x: 42,
                y: 29,
                score: 85,
            },
            FastCorner {
                x: 30,
                y: 36,
                score: 70,
            },
            FastCorner {
                x: 18,
                y: 34,
                score: 65,
            },
            FastCorner {
                x: 46,
                y: 16,
                score: 60,
            },
            FastCorner {
                x: 1,
                y: 1,
                score: 50,
            }, // out of 7x7 margin -> ok=false
        ];

        // Integer shift (+4, -3) recovers exact dx_q4 = +64, dy_q4 = -48, sad = 0.
        let mut tracks_int = [FlowTrack::default(); 6];
        crate::isp::r8_track_corners_sad_band(
            &prev,
            prev_s,
            &curr_int,
            curr_s,
            w,
            h,
            &corners,
            6,
            500,
            0..corners.len(),
            &mut tracks_int,
        );
        for (i, t) in tracks_int[..5].iter().enumerate() {
            assert!(t.ok, "corner {i} failed: {t:?}");
            assert_eq!(t.sad, 0, "corner {i} sad: {t:?}");
            assert_eq!(t.dx_q4, 64, "corner {i} dx_q4: {t:?}");
            assert_eq!(t.dy_q4, -48, "corner {i} dy_q4: {t:?}");
        }
        assert!(!tracks_int[5].ok);
        assert_eq!(tracks_int[5].sad, u16::MAX);

        // Subpixel shift (+2.5, +1.5) px => target dx_q4 = +40, dy_q4 = +24.
        let mut tracks_sub = [FlowTrack::default(); 6];
        r8_track_corners_sad_band(
            &prev,
            prev_s,
            &curr_sub,
            curr_s,
            w,
            h,
            &corners,
            6,
            1200,
            0..corners.len(),
            &mut tracks_sub,
        );
        for (i, t) in tracks_sub[..2].iter().enumerate() {
            assert!(t.ok, "subpixel corner {i} failed: {t:?}");
            assert!(
                t.dx_q4.abs_diff(40) <= 3,
                "subpixel corner {i} dx_q4={} expected ~40",
                t.dx_q4
            );
            assert!(
                t.dy_q4.abs_diff(24) <= 3,
                "subpixel corner {i} dy_q4={} expected ~24",
                t.dy_q4
            );
        }

        // Exact 3-way N-core point_range split parity.
        let mut split = [FlowTrack::default(); 6];
        r8_track_corners_sad_band(
            &prev,
            prev_s,
            &curr_sub,
            curr_s,
            w,
            h,
            &corners,
            6,
            1200,
            0..2,
            &mut split[0..2],
        );
        r8_track_corners_sad_band(
            &prev,
            prev_s,
            &curr_sub,
            curr_s,
            w,
            h,
            &corners,
            6,
            1200,
            2..4,
            &mut split[2..4],
        );
        r8_track_corners_sad_band(
            &prev,
            prev_s,
            &curr_sub,
            curr_s,
            w,
            h,
            &corners,
            6,
            1200,
            4..6,
            &mut split[4..6],
        );
        assert_eq!(split, tracks_sub);
    }

    #[test]
    fn draw_corners_and_flow_rgb565_renders_markers_vectors_and_matches_canvas() {
        let sentinel = rgb565_le(255, 0, 255);
        let bg = rgb565_le(12, 16, 24);
        let (fw, fh) = (120usize, 90usize);
        let fs = fw * 2 + 4;
        let rect = CanvasRect::new(10, 8, 96, 72);

        let corners = [
            FastCorner {
                x: 20,
                y: 20,
                score: 40,
            }, // normal corner_fg
            FastCorner {
                x: 50,
                y: 36,
                score: 110,
            }, // strong_corner_fg
            FastCorner {
                x: 200,
                y: 200,
                score: 90,
            }, // out-of-bounds -> clipped safely
        ];
        let tracks = [
            FlowTrack {
                x_q4: 36 * 16,
                y_q4: 28 * 16,
                dx_q4: 16 * 16,
                dy_q4: 8 * 16,
                sad: 120,
                ok: true,
            },
            FlowTrack {
                x_q4: 70 * 16,
                y_q4: 50 * 16,
                dx_q4: -12 * 16,
                dy_q4: 10 * 16,
                sad: 9000,
                ok: false, // skipped!
            },
        ];

        let style = CornerFlowStyle::default_for_order(Rgb565Order::Le);
        let mut fb1 = vec![0u8; fs * fh];
        fill_rect_rgb565(&mut fb1, fs, fw, fh, 0, 0, fw, fh, sentinel);
        fill_rect_rgb565(&mut fb1, fs, fw, fh, rect.x, rect.y, rect.w, rect.h, bg);
        let mut fb2 = fb1.clone();

        // Direct draw onto sub-slice vs Rgb565Canvas::sub_canvas::draw_corners_and_flow_rgb565.
        {
            let sub_start = rect.y * fs + rect.x * 2;
            let sub_end = (rect.bottom() - 1) * fs + rect.right() * 2;
            draw_corners_and_flow_rgb565(
                &mut fb1[sub_start..sub_end],
                fs,
                rect.w,
                rect.h,
                &corners,
                &tracks,
                style,
            );
        }
        {
            let mut root = Rgb565Canvas::new(&mut fb2, fs, fw, fh, Rgb565Order::Le);
            let mut sub = root.sub_canvas(rect);
            sub.draw_corners_and_flow_rgb565(&corners, &tracks, style);
        }
        assert_eq!(fb1, fb2, "corners_and_flow canvas parity mismatch");

        // Sentinel outside rect untouched.
        assert_eq!(
            &fb1[rect.y * fs + (rect.x - 1) * 2..rect.y * fs + rect.x * 2],
            &sentinel
        );

        let strong_col = style.strong_corner_fg.unwrap();
        let tip_col = style.flow_tip_fg.unwrap();
        let (mut seen_c, mut seen_s, mut seen_f, mut seen_t) = (false, false, false, false);
        for y in rect.y..rect.bottom() {
            for x in rect.x..rect.right() {
                let px = [fb1[y * fs + x * 2], fb1[y * fs + x * 2 + 1]];
                if px == style.corner_fg {
                    seen_c = true;
                } else if px == strong_col {
                    seen_s = true;
                } else if px == style.flow_fg {
                    seen_f = true;
                } else if px == tip_col {
                    seen_t = true;
                }
            }
        }
        assert!(
            seen_c && seen_s && seen_f && seen_t,
            "missing colors: c={seen_c} s={seen_s} f={seen_f} t={seen_t}"
        );
    }

    #[test]
    fn r8_track_corners_pyramidal_sad_tracks_large_24px_motion_and_splits() {
        let (w0, h0) = (160usize, 120usize);
        let (w1, h1) = (w0 / 2, h0 / 2);
        let (w2, h2) = (w1 / 2, h1 / 2);

        // Multi-scale rich textured scene with distinct landmarks visible across all 3 pyramid levels.
        let sample = |gx: i32, gy: i32| -> u8 {
            let blob = |cx: i32, cy: i32, rad2: i32| -> i32 {
                let dx = gx - cx;
                let dy = gy - cy;
                ((rad2 - (dx * dx + dy * dy)).max(0) * 180) / rad2
            };
            let v = 35
                + blob(56, 62, 400)
                + blob(98, 72, 484)
                + blob(72, 48, 324)
                + blob(108, 52, 361)
                + ((((gx >> 2) * 19 + (gy >> 2) * 31) ^ ((gx >> 3) * 13)) & 31);
            v.clamp(10, 245) as u8
        };

        // Shift by (+22, -18) px: far beyond single-level r=4 (±4) or even r=8 (±8)!
        let (shift_x, shift_y) = (22i32, -18i32);
        let mut prev0 = vec![0u8; w0 * h0];
        let mut curr0 = vec![0u8; w0 * h0];
        for y in 0..h0 {
            for x in 0..w0 {
                prev0[y * w0 + x] = sample(x as i32, y as i32);
                curr0[y * w0 + x] = sample(x as i32 - shift_x, y as i32 - shift_y);
            }
        }

        let mut prev1 = vec![0u8; w1 * h1];
        let mut curr1 = vec![0u8; w1 * h1];
        let mut prev2 = vec![0u8; w2 * h2];
        let mut curr2 = vec![0u8; w2 * h2];
        r8_box_downscale_2x_band(&prev0, w0, &mut prev1, w1, w1, 0..h1);
        r8_box_downscale_2x_band(&curr0, w0, &mut curr1, w1, w1, 0..h1);
        r8_box_downscale_2x_band(&prev1, w1, &mut prev2, w2, w2, 0..h2);
        r8_box_downscale_2x_band(&curr1, w1, &mut curr2, w2, w2, 0..h2);

        let p_lvls = [
            R8Level::new(&prev0, w0, w0, h0),
            R8Level::new(&prev1, w1, w1, h1),
            R8Level::new(&prev2, w2, w2, h2),
        ];
        let c_lvls = [
            R8Level::new(&curr0, w0, w0, h0),
            R8Level::new(&curr1, w1, w1, h1),
            R8Level::new(&curr2, w2, w2, h2),
        ];

        let corners = [
            FastCorner {
                x: 56,
                y: 62,
                score: 90,
            },
            FastCorner {
                x: 98,
                y: 72,
                score: 85,
            },
            FastCorner {
                x: 72,
                y: 48,
                score: 80,
            },
            FastCorner {
                x: 108,
                y: 52,
                score: 75,
            },
            FastCorner {
                x: 2,
                y: 2,
                score: 50,
            }, // out of 7x7 margin
        ];

        // 3-level pyramidal tracker with r=6 tracks (+22, -18) px with exact SAD=0!
        let mut pyr = [FlowTrack::default(); 5];
        crate::isp::r8_track_corners_pyramidal_sad_band(
            &p_lvls,
            &c_lvls,
            &corners,
            6,
            500,
            0..corners.len(),
            &mut pyr,
        );
        for (i, t) in pyr[..4].iter().enumerate() {
            assert!(t.ok, "pyramidal corner {i} failed: {t:?}");
            assert_eq!(t.sad, 0, "pyramidal corner {i} sad: {t:?}");
            assert_eq!(t.dx_q4, (shift_x * 16) as i16, "corner {i} dx_q4: {t:?}");
            assert_eq!(t.dy_q4, (shift_y * 16) as i16, "corner {i} dy_q4: {t:?}");
        }
        assert!(!pyr[4].ok);

        // 1-level pyramidal tracker matches single-level r8_track_corners_sad_band bit-for-bit.
        let mut single = [FlowTrack::default(); 5];
        let mut pyr1 = [FlowTrack::default(); 5];
        r8_track_corners_sad_band(
            &prev0,
            w0,
            &curr0,
            w0,
            w0,
            h0,
            &corners,
            6,
            2000,
            0..5,
            &mut single,
        );
        r8_track_corners_pyramidal_sad_band(
            &p_lvls[..1],
            &c_lvls[..1],
            &corners,
            6,
            2000,
            0..5,
            &mut pyr1,
        );
        assert_eq!(pyr1, single);

        // Exact 3-way N-core point_range split parity.
        let mut split = [FlowTrack::default(); 5];
        r8_track_corners_pyramidal_sad_band(
            &p_lvls,
            &c_lvls,
            &corners,
            6,
            500,
            0..2,
            &mut split[0..2],
        );
        r8_track_corners_pyramidal_sad_band(
            &p_lvls,
            &c_lvls,
            &corners,
            6,
            500,
            2..4,
            &mut split[2..4],
        );
        r8_track_corners_pyramidal_sad_band(
            &p_lvls,
            &c_lvls,
            &corners,
            6,
            500,
            4..5,
            &mut split[4..5],
        );
        assert_eq!(split, pyr);
    }

    #[test]
    fn flow_estimate_motion_q4_rejects_outliers_and_matches_large_slice_fallback() {
        // 1. Empty & single-track edge cases.
        assert_eq!(flow_estimate_motion_q4(&[], 16), FlowMotion::default());
        let one = [FlowTrack {
            x_q4: 100,
            y_q4: 200,
            dx_q4: 32,
            dy_q4: -16,
            sad: 10,
            ok: true,
        }];
        assert_eq!(
            flow_estimate_motion_q4(&one, 0),
            FlowMotion {
                dx_q4: 32,
                dy_q4: -16,
                mad_x_q4: 0,
                mad_y_q4: 0,
                inliers: 1,
                valid_tracks: 1,
            }
        );

        // 2. 20 inliers around (+48, -32) ± 2 Q4 + 12 wild outliers + 5 ok=false tracks.
        let mut tracks = std::vec::Vec::new();
        for i in 0..20i16 {
            let jx = (i % 5) - 2;
            let jy = ((i * 3) % 5) - 2;
            tracks.push(FlowTrack {
                x_q4: 500,
                y_q4: 500,
                dx_q4: 48 + jx,
                dy_q4: -32 + jy,
                sad: 40,
                ok: true,
            });
        }
        for i in 0..12i16 {
            tracks.push(FlowTrack {
                x_q4: 500,
                y_q4: 500,
                dx_q4: if i % 2 == 0 { 420 } else { -380 },
                dy_q4: if i % 2 == 0 { -300 } else { 350 },
                sad: 150,
                ok: true,
            });
        }
        for _ in 0..5 {
            tracks.push(FlowTrack {
                x_q4: 0,
                y_q4: 0,
                dx_q4: 999,
                dy_q4: -999,
                sad: u16::MAX,
                ok: false,
            });
        }

        let m = crate::isp::flow_estimate_motion_q4(&tracks, 8);
        assert_eq!(m.valid_tracks, 32);
        assert!(m.dx_q4.abs_diff(48) <= 1, "dx_q4={}", m.dx_q4);
        assert!(m.dy_q4.abs_diff(-32) <= 1, "dy_q4={}", m.dy_q4);
        assert!(m.mad_x_q4 <= 3, "mad_x_q4={}", m.mad_x_q4);
        assert!(m.mad_y_q4 <= 3, "mad_y_q4={}", m.mad_y_q4);
        assert_eq!(m.inliers, 20);

        let m_auto = flow_estimate_motion_q4(&tracks, 0);
        assert_eq!(m_auto.inliers, 20);

        // 3. >256 valid tracks triggers exact 16-step binary-search path (zero heap alloc!).
        let mut big = std::vec::Vec::new();
        for i in 0..301i16 {
            let (dx, dy) = if i < 201 {
                (-64 + (i % 5) - 2, 80 + ((i * 7) % 5) - 2)
            } else {
                (500 + i, -500 - i)
            };
            big.push(FlowTrack {
                x_q4: 0,
                y_q4: 0,
                dx_q4: dx,
                dy_q4: dy,
                sad: 20,
                ok: true,
            });
        }
        let mut xs: std::vec::Vec<i16> = big.iter().map(|t| t.dx_q4).collect();
        let mut ys: std::vec::Vec<i16> = big.iter().map(|t| t.dy_q4).collect();
        xs.sort();
        ys.sort();
        let want_mx = xs[150];
        let want_my = ys[150];
        let mut dxs: std::vec::Vec<u16> = xs.iter().map(|&v| v.abs_diff(want_mx)).collect();
        let mut dys: std::vec::Vec<u16> = ys.iter().map(|&v| v.abs_diff(want_my)).collect();
        dxs.sort();
        dys.sort();

        let mb = flow_estimate_motion_q4(&big, 8);
        assert_eq!(mb.valid_tracks, 301);
        assert_eq!(mb.dx_q4, want_mx);
        assert_eq!(mb.dy_q4, want_my);
        assert_eq!(mb.mad_x_q4, dxs[150]);
        assert_eq!(mb.mad_y_q4, dys[150]);
        assert_eq!(mb.inliers, 201);
    }

    #[test]
    fn r8_undistort_grid_band_identity_shift_radial_and_split_bands() {
        let (w, h) = (160usize, 120usize);
        let src_s = w + 5;
        let dst_s = w + 7;
        let (gw, gh) = (17usize, 13usize); // 221 pts = 884 B!
        let mut pts = [(0i16, 0i16); 17 * 13];

        // 1. Identity radial grid (k1=0, k2=0) reproduces linear gradient and interior within <=1.
        let mut src = vec![0u8; src_s * h];
        for y in 0..h {
            for x in 0..w {
                src[y * src_s + x] = ((x + y) & 255) as u8;
            }
        }
        crate::isp::fill_undistort_grid_radial_q12(w, h, w, h, gw, gh, 0, 0, &mut pts);
        let grid_id = UndistortGrid::new(&pts, gw, gh);
        let mut dst_id = vec![0xAAu8; dst_s * h];
        crate::isp::r8_undistort_grid_band(
            &src,
            src_s,
            w,
            h,
            &mut dst_id,
            dst_s,
            w,
            h,
            &grid_id,
            0,
            0..h,
        );
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let diff = dst_id[y * dst_s + x].abs_diff(src[y * src_s + x]);
                assert!(diff <= 1, "identity drift at ({x},{y}): diff={diff}");
            }
            assert!(
                dst_id[y * dst_s + w..(y + 1) * dst_s]
                    .iter()
                    .all(|&b| b == 0xAA)
            );
        }

        // 2. Exact (+0.5, +0.5) shift grid matches exact 2x2 bilinear average ((a+b+c+d+2)>>2).
        let (sw, sh) = (33usize, 25usize); // divisible by cells_x=16, cells_y=12 -> exact coords!
        let mut shift_pts = [(0i16, 0i16); 17 * 13];
        for gy in 0..gh {
            for gx in 0..gw {
                let sx_q4 = ((gx * (sw - 1) / (gw - 1)) * 16 + 8) as i16;
                let sy_q4 = ((gy * (sh - 1) / (gh - 1)) * 16 + 8) as i16;
                shift_pts[gy * gw + gx] = (sx_q4, sy_q4);
            }
        }
        let mut s2 = vec![0u8; sw * sh];
        for y in 0..sh {
            for x in 0..sw {
                s2[y * sw + x] = ((x * 37 + y * 53 + (x ^ y) * 11) & 255) as u8;
            }
        }
        let mut d2 = vec![0u8; sw * sh];
        let g_shift = UndistortGrid::new(&shift_pts, gw, gh);
        r8_undistort_grid_band(&s2, sw, sw, sh, &mut d2, sw, sw, sh, &g_shift, 77, 0..sh);
        for y in 0..sh - 1 {
            for x in 0..sw - 1 {
                let want = ((s2[y * sw + x] as u32
                    + s2[y * sw + x + 1] as u32
                    + s2[(y + 1) * sw + x] as u32
                    + s2[(y + 1) * sw + x + 1] as u32
                    + 2)
                    >> 2) as u8;
                assert_eq!(d2[y * sw + x], want, "half-px shift at ({x},{y})");
            }
            // Right edge maps to sw - 0.5 (out of bounds) -> border_value = 77.
            assert_eq!(d2[y * sw + sw - 1], 77);
        }

        // 3. Barrel undistortion (k1=-600, k2=120) + exact 3-way N-core band split parity.
        fill_undistort_grid_radial_q12(w, h, w, h, gw, gh, -600, 120, &mut pts);
        let grid_rad = UndistortGrid::new(&pts, gw, gh);
        let mut full = vec![0x55u8; dst_s * h];
        r8_undistort_grid_band(
            &src,
            src_s,
            w,
            h,
            &mut full,
            dst_s,
            w,
            h,
            &grid_rad,
            0,
            0..h,
        );
        // Center pixel maps right onto itself.
        assert_eq!(
            full[(h / 2) * dst_s + (w / 2)],
            src[(h / 2) * src_s + (w / 2)]
        );

        let mut split = vec![0x55u8; dst_s * h];
        {
            let (b0, rest) = split.split_at_mut(37 * dst_s);
            let (b1, b2) = rest.split_at_mut(46 * dst_s);
            r8_undistort_grid_band(&src, src_s, w, h, b0, dst_s, w, h, &grid_rad, 0, 0..37);
            r8_undistort_grid_band(&src, src_s, w, h, b1, dst_s, w, h, &grid_rad, 0, 37..83);
            r8_undistort_grid_band(&src, src_s, w, h, b2, dst_s, w, h, &grid_rad, 0, 83..h);
        }
        assert_eq!(split, full);
    }

    #[test]
    fn r8_find_blobs_u_shape_4_vs_8_connectivity_compaction_and_area_sort() {
        // Naive BFS oracle for exact connected-component verification.
        let bfs_oracle = |img: &[u8],
                          stride: usize,
                          w: usize,
                          h: usize,
                          min_luma: u8,
                          min_area: u32,
                          eight: bool|
         -> std::vec::Vec<Blob> {
            let mut vis = vec![false; w * h];
            let mut blobs = std::vec::Vec::new();
            let mut q = std::vec::Vec::new();
            let dirs4: [(isize, isize); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
            let dirs8: [(isize, isize); 8] = [
                (-1, -1),
                (0, -1),
                (1, -1),
                (-1, 0),
                (1, 0),
                (-1, 1),
                (0, 1),
                (1, 1),
            ];
            for sy in 0..h {
                for sx in 0..w {
                    if vis[sy * w + sx] || img[sy * stride + sx] < min_luma {
                        continue;
                    }
                    vis[sy * w + sx] = true;
                    q.clear();
                    q.push((sx, sy));
                    let mut head = 0usize;
                    let (mut x0, mut y0, mut x1, mut y1) = (sx, sy, sx, sy);
                    let (mut area, mut sum_x, mut sum_y) = (0u64, 0u64, 0u64);
                    while head < q.len() {
                        let (cx, cy) = q[head];
                        head += 1;
                        x0 = x0.min(cx);
                        y0 = y0.min(cy);
                        x1 = x1.max(cx);
                        y1 = y1.max(cy);
                        area += 1;
                        sum_x += cx as u64;
                        sum_y += cy as u64;
                        let dirs: &[(isize, isize)] = if eight { &dirs8 } else { &dirs4 };
                        for &(dx, dy) in dirs {
                            let nx = cx as isize + dx;
                            let ny = cy as isize + dy;
                            if nx >= 0 && ny >= 0 && (nx as usize) < w && (ny as usize) < h {
                                let (nx, ny) = (nx as usize, ny as usize);
                                if !vis[ny * w + nx] && img[ny * stride + nx] >= min_luma {
                                    vis[ny * w + nx] = true;
                                    q.push((nx, ny));
                                }
                            }
                        }
                    }
                    if area as u32 >= min_area {
                        blobs.push(Blob {
                            x0: x0 as u16,
                            y0: y0 as u16,
                            x1: x1 as u16,
                            y1: y1 as u16,
                            cx_q4: ((sum_x * 16 + area / 2) / area) as u16,
                            cy_q4: ((sum_y * 16 + area / 2) / area) as u16,
                            area: area as u32,
                        });
                    }
                }
            }
            blobs.sort_by(|a, b| {
                b.area
                    .cmp(&a.area)
                    .then(a.y0.cmp(&b.y0))
                    .then(a.x0.cmp(&b.x0))
            });
            blobs
        };

        // 1. U-shape merge + diagonal-touching pair + small noise dot (padded stride).
        let (w, h, stride) = (48usize, 40usize, 55usize);
        let mut img = vec![0u8; stride * h];
        // U-shape: left leg x=4..=6 y=3..=15, right leg x=14..=16 y=3..=15, bottom bridge x=4..=16 y=14..=15
        for y in 3..=15 {
            for x in 4..=6 {
                img[y * stride + x] = 220;
            }
            for x in 14..=16 {
                img[y * stride + x] = 210;
            }
        }
        for y in 14..=15 {
            for x in 4..=16 {
                img[y * stride + x] = 200;
            }
        }
        // Diagonal pair: 2x2 at (28..=29, 20..=21) and 2x2 at (30..=31, 22..=23)
        for y in 20..=21 {
            for x in 28..=29 {
                img[y * stride + x] = 180;
            }
        }
        for y in 22..=23 {
            for x in 30..=31 {
                img[y * stride + x] = 180;
            }
        }
        // Tiny 2-pixel noise below min_area=4.
        img[35 * stride + 10] = 255;
        img[35 * stride + 11] = 255;

        let mut out4 = [Blob::default(); 8];
        let n4 = r8_find_blobs(
            &img,
            stride,
            w,
            h,
            128,
            4,
            BlobConnectivity::Four,
            &mut out4,
        );
        let want4 = bfs_oracle(&img, stride, w, h, 128, 4, false);
        assert_eq!(n4, 3);
        assert_eq!(&out4[..n4], &want4[..]);

        let mut out8 = [Blob::default(); 8];
        let n8 = r8_find_blobs(
            &img,
            stride,
            w,
            h,
            128,
            4,
            BlobConnectivity::Eight,
            &mut out8,
        );
        let want8 = bfs_oracle(&img, stride, w, h, 128, 4, true);
        assert_eq!(n8, 2);
        assert_eq!(&out8[..n8], &want8[..]);

        // 2. Label-compaction stress: >350 distinct components (> BLOB_MAX_ACTIVE=254) + 2 big targets.
        let (sw, sh) = (128usize, 128usize);
        let mut stress = vec![0u8; sw * sh];
        // Scatter 20x20 = 400 isolated 2x2 dots (area=4) across the frame.
        for gy in 0..20 {
            for gx in 0..20 {
                let bx = 2 + gx * 6;
                let by = 2 + gy * 6;
                if bx + 1 < sw && by + 1 < sh {
                    stress[by * sw + bx] = 200;
                    stress[by * sw + bx + 1] = 200;
                    stress[(by + 1) * sw + bx] = 200;
                    stress[(by + 1) * sw + bx + 1] = 200;
                }
            }
        }
        // Two large target rectangles near top and bottom (area 64 and area 100).
        for y in 1..9 {
            for x in 100..108 {
                stress[y * sw + x] = 250;
            }
        }
        for y in 110..120 {
            for x in 90..100 {
                stress[y * sw + x] = 250;
            }
        }
        let mut top5 = [Blob::default(); 5];
        let nt = r8_find_blobs(
            &stress,
            sw,
            sw,
            sh,
            128,
            4,
            BlobConnectivity::Four,
            &mut top5,
        );
        let want_all = bfs_oracle(&stress, sw, sw, sh, 128, 4, false);
        assert_eq!(nt, 5);
        assert_eq!(&top5[..5], &want_all[..5]);

        // 3. min_luma == 0 produces one full-frame blob.
        let mut single = [Blob::default(); 2];
        let ns = r8_find_blobs(
            &img,
            stride,
            w,
            h,
            0,
            1,
            BlobConnectivity::Four,
            &mut single,
        );
        assert_eq!(ns, 1);
        assert_eq!(single[0].area, (w * h) as u32);
        assert_eq!(single[0].x0, 0);
        assert_eq!(single[0].y0, 0);
        assert_eq!(single[0].x1, (w - 1) as u16);
        assert_eq!(single[0].y1, (h - 1) as u16);
    }

    #[test]
    fn rgb565_chroma_mask_le_be_matches_exact_oracle_and_split_bands() {
        let oracle_px = |px: u16, ch: ChromaChannel, thresh: u8| -> u8 {
            let r5 = (px >> 11) & 0x1F;
            let g6 = (px >> 5) & 0x3F;
            let b5 = px & 0x1F;
            let r8 = ((r5 << 3) | (r5 >> 2)) as i32;
            let g8 = ((g6 << 2) | (g6 >> 4)) as i32;
            let b8 = ((b5 << 3) | (b5 >> 2)) as i32;
            let (pri, other) = match ch {
                ChromaChannel::Red => (r8, g8.max(b8)),
                ChromaChannel::Green => (g8, r8.max(b8)),
                ChromaChannel::Blue => (b8, r8.max(g8)),
            };
            if pri - other >= thresh as i32 {
                0xFF
            } else {
                0x00
            }
        };

        // Odd width + padded strides to exercise both 2-px SWAR and 1-px scalar tail.
        let (w, h) = (37usize, 29usize);
        let src_s = w * 2 + 10;
        let dst_s = w + 7;
        let mut src_le = vec![0u8; src_s * h];
        let mut src_be = vec![0u8; src_s * h];
        for y in 0..h {
            for x in 0..w {
                // Sweep rich colors + pure grays + pure primaries.
                let px: u16 = if x == 0 {
                    0xFFFF // white
                } else if x == 1 {
                    0x0000 // black
                } else if x == 2 {
                    0xF800 // pure red
                } else if x == 3 {
                    0x07E0 // pure green
                } else if x == 4 {
                    0x001F // pure blue
                } else {
                    (((x * 277 + y * 541) ^ (x * y * 19)) & 0xFFFF) as u16
                };
                let le = px.to_le_bytes();
                let be = px.to_be_bytes();
                src_le[y * src_s + x * 2..y * src_s + x * 2 + 2].copy_from_slice(&le);
                src_be[y * src_s + x * 2..y * src_s + x * 2 + 2].copy_from_slice(&be);
            }
        }

        for ch in [
            ChromaChannel::Red,
            ChromaChannel::Green,
            ChromaChannel::Blue,
        ] {
            for thresh in [0u8, 1, 48, 128, 255] {
                let mut got_le = vec![0xAAu8; dst_s * h];
                let mut got_be = vec![0xAAu8; dst_s * h];
                rgb565_chroma_mask_le_band(&src_le, src_s, &mut got_le, dst_s, w, ch, thresh, 0..h);
                rgb565_chroma_mask_be_band(&src_be, src_s, &mut got_be, dst_s, w, ch, thresh, 0..h);
                assert_eq!(
                    got_le, got_be,
                    "LE vs BE mismatch ch={ch:?} thresh={thresh}"
                );

                for y in 0..h {
                    for x in 0..w {
                        let px = u16::from_le_bytes([
                            src_le[y * src_s + x * 2],
                            src_le[y * src_s + x * 2 + 1],
                        ]);
                        let want = oracle_px(px, ch, thresh);
                        assert_eq!(
                            got_le[y * dst_s + x],
                            want,
                            "mismatch at ({x},{y}) ch={ch:?} thresh={thresh} px={px:#06x}"
                        );
                    }
                }

                // Exact 3-way N-core band split parity.
                let mut split = vec![0xAAu8; dst_s * h];
                {
                    let (b0, rest) = split.split_at_mut(9 * dst_s);
                    let (b1, b2) = rest.split_at_mut(11 * dst_s);
                    rgb565_chroma_mask_le_band(&src_le, src_s, b0, dst_s, w, ch, thresh, 0..9);
                    rgb565_chroma_mask_le_band(&src_le, src_s, b1, dst_s, w, ch, thresh, 9..20);
                    rgb565_chroma_mask_le_band(&src_le, src_s, b2, dst_s, w, ch, thresh, 20..h);
                }
                assert_eq!(split, got_le);
            }
        }

        // End-to-end color-blob tracking: bright green square on gray background.
        let (cw, ch_h) = (64usize, 48usize);
        let mut fb = vec![0u8; cw * ch_h * 2];
        let gray = Rgb565Order::Le.rgb(120, 120, 120);
        let green = Rgb565Order::Le.rgb(20, 230, 30);
        for y in 0..ch_h {
            for x in 0..cw {
                let c = if (20..30).contains(&x) && (12..24).contains(&y) {
                    green
                } else {
                    gray
                };
                fb[y * cw * 2 + x * 2] = c[0];
                fb[y * cw * 2 + x * 2 + 1] = c[1];
            }
        }
        let mut mask = vec![0u8; cw * ch_h];
        rgb565_chroma_mask_le_band(
            &fb,
            cw * 2,
            &mut mask,
            cw,
            cw,
            ChromaChannel::Green,
            80,
            0..ch_h,
        );
        let mut blobs = [Blob::default(); 4];
        let nb = r8_find_blobs(
            &mask,
            cw,
            cw,
            ch_h,
            128,
            10,
            BlobConnectivity::Four,
            &mut blobs,
        );
        assert_eq!(nb, 1);
        assert_eq!(blobs[0].x0, 20);
        assert_eq!(blobs[0].x1, 29);
        assert_eq!(blobs[0].y0, 12);
        assert_eq!(blobs[0].y1, 23);
        assert_eq!(blobs[0].area, 120);
    }

    #[test]
    fn rgb565_undistort_grid_le_be_identity_radial_and_split_bands() {
        let (w, h) = (96usize, 72usize);
        let src_s = w * 2 + 12;
        let dst_s = w * 2 + 8;
        let mut src_le = vec![0u8; src_s * h];
        let mut src_be = vec![0u8; src_s * h];
        for y in 0..h {
            for x in 0..w {
                let px = (((x * 31 + y * 57) << 5) ^ (x * 7 + y * 13)) as u16;
                src_le[y * src_s + x * 2..y * src_s + x * 2 + 2].copy_from_slice(&px.to_le_bytes());
                src_be[y * src_s + x * 2..y * src_s + x * 2 + 2].copy_from_slice(&px.to_be_bytes());
            }
        }

        // 1. Identity grid (k1=0, k2=0) reproduces src pixels bit-for-bit on LE and BE.
        let (gw, gh) = (17usize, 13usize);
        let mut pts = [(0i16, 0i16); 17 * 13];
        fill_undistort_grid_radial_q12(w, h, w, h, gw, gh, 0, 0, &mut pts);
        let grid_id = UndistortGrid::new(&pts, gw, gh);
        let mut out_le = vec![0x33u8; dst_s * h];
        let mut out_be = vec![0x33u8; dst_s * h];
        rgb565_undistort_grid_le_band(
            &src_le,
            src_s,
            w,
            h,
            &mut out_le,
            dst_s,
            w,
            h,
            &grid_id,
            0x1234,
            0..h,
        );
        rgb565_undistort_grid_be_band(
            &src_be,
            src_s,
            w,
            h,
            &mut out_be,
            dst_s,
            w,
            h,
            &grid_id,
            0x1234,
            0..h,
        );
        for y in 0..h {
            assert_eq!(
                &out_le[y * dst_s..y * dst_s + w * 2],
                &src_le[y * src_s..y * src_s + w * 2]
            );
            assert_eq!(
                &out_be[y * dst_s..y * dst_s + w * 2],
                &src_be[y * src_s..y * src_s + w * 2]
            );
        }

        // 2. Out-of-bounds border fill honors LE vs BE byte order.
        let oob_pts = [(-64i16, -64i16); 4];
        let g_oob = UndistortGrid::new(&oob_pts, 2, 2);
        let mut b_le = vec![0u8; 8 * 4];
        let mut b_be = vec![0u8; 8 * 4];
        rgb565_undistort_grid_le_band(
            &src_le,
            src_s,
            w,
            h,
            &mut b_le,
            8,
            4,
            4,
            &g_oob,
            0xABCD,
            0..4,
        );
        rgb565_undistort_grid_be_band(
            &src_be,
            src_s,
            w,
            h,
            &mut b_be,
            8,
            4,
            4,
            &g_oob,
            0xABCD,
            0..4,
        );
        for i in 0..16 {
            assert_eq!(&b_le[i * 2..i * 2 + 2], &0xABCDu16.to_le_bytes());
            assert_eq!(&b_be[i * 2..i * 2 + 2], &0xABCDu16.to_be_bytes());
        }

        // 3. Radial barrel undistortion + exact 3-way N-core band split parity.
        fill_undistort_grid_radial_q12(w, h, w, h, gw, gh, -550, 100, &mut pts);
        let grid_rad = UndistortGrid::new(&pts, gw, gh);
        let mut full = vec![0x77u8; dst_s * h];
        rgb565_undistort_grid_le_band(
            &src_le,
            src_s,
            w,
            h,
            &mut full,
            dst_s,
            w,
            h,
            &grid_rad,
            0x001F,
            0..h,
        );
        let mut split = vec![0x77u8; dst_s * h];
        {
            let (b0, rest) = split.split_at_mut(23 * dst_s);
            let (b1, b2) = rest.split_at_mut(27 * dst_s);
            rgb565_undistort_grid_le_band(
                &src_le,
                src_s,
                w,
                h,
                b0,
                dst_s,
                w,
                h,
                &grid_rad,
                0x001F,
                0..23,
            );
            rgb565_undistort_grid_le_band(
                &src_le,
                src_s,
                w,
                h,
                b1,
                dst_s,
                w,
                h,
                &grid_rad,
                0x001F,
                23..50,
            );
            rgb565_undistort_grid_le_band(
                &src_le,
                src_s,
                w,
                h,
                b2,
                dst_s,
                w,
                h,
                &grid_rad,
                0x001F,
                50..h,
            );
        }
        assert_eq!(split, full);
    }

    #[test]
    fn draw_blobs_rgb565_and_canvas_renders_boxes_centroids_labels_and_clips() {
        let (w, h) = (96usize, 64usize);
        let stride = w * 2;
        let style = BlobOverlayStyle::default_for_order(Rgb565Order::Le);
        let blobs = [
            Blob {
                x0: 16,
                y0: 18,
                x1: 40,
                y1: 42,
                cx_q4: 28 * 16 + 4,
                cy_q4: 30 * 16 - 4,
                area: 625,
            },
            // Near top-right edge to test tucked label and border clipping.
            Blob {
                x0: 82,
                y0: 2,
                x1: 110,
                y1: 18,
                cx_q4: 90 * 16,
                cy_q4: 10 * 16,
                area: 99,
            },
        ];

        let mut fb_free = vec![0u8; stride * h];
        draw_blobs_rgb565(&mut fb_free, stride, w, h, &blobs, style);

        let mut fb_canvas = vec![0u8; stride * h];
        {
            let mut canvas = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
            canvas.draw_blobs_rgb565(&blobs, style);
        }
        assert_eq!(fb_canvas, fb_free);

        // Box top-left corner has box_fg.
        assert_eq!(
            &fb_free[18 * stride + 16 * 2..18 * stride + 16 * 2 + 2],
            &style.box_fg
        );
        // Centroid pixel (28, 30) has centroid_fg.
        assert_eq!(
            &fb_free[30 * stride + 28 * 2..30 * stride + 28 * 2 + 2],
            &style.centroid_fg
        );
        // Label "625" rendered above box (y = 9..17, x = 16..40) has at least one label_fg pixel.
        let lfg = style.label_fg.unwrap();
        let mut found_label_px = false;
        for y in 9..17 {
            for x in 16..40 {
                if fb_free[y * stride + x * 2..y * stride + x * 2 + 2] == lfg {
                    found_label_px = true;
                }
            }
        }
        assert!(found_label_px, "expected area label foreground pixels");
    }

    #[test]
    fn r8_flatfield_correct_band_identity_vignette_saturation_and_splits() {
        let (w, h) = (113usize, 89usize);
        let src_s = w + 11;
        let dst_s = w + 7;
        let mut src = vec![0u8; src_s * h];
        for y in 0..h {
            for x in 0..w {
                src[y * src_s + x] = ((x * 29 + y * 43 + 17) & 0xFF) as u8;
            }
        }

        // 1. Unity 9x7 grid (126 B) reproduces src bit-for-bit.
        let mut gains = [0u16; 9 * 7];
        fill_flatfield_grid_radial_q8(9, 7, 0, 0, &mut gains);
        assert!(gains.iter().all(|&g| g == 256));
        let grid_id = FlatFieldGrid::new(&gains, 9, 7);
        let mut out_id = vec![0xAAu8; dst_s * h];
        r8_flatfield_correct_band(&src, src_s, &mut out_id, dst_s, w, h, &grid_id, 0..h);
        for y in 0..h {
            assert_eq!(
                &out_id[y * dst_s..y * dst_s + w],
                &src[y * src_s..y * src_s + w]
            );
        }

        // 2. Radial shading boost: center stays 1.0x, corners boost >1.5x and saturate cleanly at 255.
        fill_flatfield_grid_radial_q8(9, 7, 160, 48, &mut gains);
        assert_eq!(gains[3 * 9 + 4], 256); // center vertex exact 1.0x
        assert!(gains[0] > 512); // corner > 2.0x
        let grid_rad = FlatFieldGrid::new(&gains, 9, 7);
        let flat100 = vec![100u8; src_s * h];
        let mut boosted = vec![0u8; dst_s * h];
        r8_flatfield_correct_band(&flat100, src_s, &mut boosted, dst_s, w, h, &grid_rad, 0..h);
        assert_eq!(boosted[(h / 2) * dst_s + (w / 2)], 100);
        assert!(boosted[0] >= 200);

        let bright = vec![200u8; src_s * h];
        let mut sat = vec![0u8; dst_s * h];
        r8_flatfield_correct_band(&bright, src_s, &mut sat, dst_s, w, h, &grid_rad, 0..h);
        assert_eq!(sat[0], 255); // saturated cleanly

        // 3. Exact 3-way N-core band split parity.
        let mut full = vec![0x55u8; dst_s * h];
        r8_flatfield_correct_band(&src, src_s, &mut full, dst_s, w, h, &grid_rad, 0..h);
        let mut split = vec![0x55u8; dst_s * h];
        {
            let (b0, rest) = split.split_at_mut(29 * dst_s);
            let (b1, b2) = rest.split_at_mut(32 * dst_s);
            r8_flatfield_correct_band(&src, src_s, b0, dst_s, w, h, &grid_rad, 0..29);
            r8_flatfield_correct_band(&src, src_s, b1, dst_s, w, h, &grid_rad, 29..61);
            r8_flatfield_correct_band(&src, src_s, b2, dst_s, w, h, &grid_rad, 61..h);
        }
        assert_eq!(split, full);
    }

    #[test]
    fn r8_canny_edges_band_matches_oracle_thinning_hysteresis_and_splits() {
        // Multi-tile width (149 -> tiles 0..64, 64..128, 128..149) with padded strides.
        let (w, h) = (149usize, 83usize);
        let src_s = w + 13;
        let dst_s = w + 9;
        let mut src = vec![20u8; src_s * h];

        // Strong crisp bright rectangle (tests horizontal + vertical edges & thinning).
        for y in 12..40 {
            for x in 18..90 {
                src[y * src_s + x] = 220;
            }
        }
        // Diagonal bright triangle (tests 45° and 135° octant NMS across tile seam x=64).
        for y in 48..76 {
            for x in 45..110 {
                if (x - 45) + (y - 48) < 36 {
                    src[y * src_s + x] = 210;
                }
            }
        }
        // Weak-gradient bridge touching right side of rectangle (mag ~ 160, between low=100 & high=300)
        // plus an isolated weak patch far away (must be suppressed!).
        for y in 20..30 {
            for x in 90..98 {
                src[y * src_s + x] = 60;
            }
            for x in 120..135 {
                src[y * src_s + x] = 60;
            }
        }

        let (low, high) = (100u16, 300u16);

        // Whole-frame naive oracle for Sobel L1 + octant NMS + 8-connected strong/weak hysteresis.
        let mut mag = vec![0u16; w * h];
        let mut dir = vec![0u8; w * h];
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let p = |xx: usize, yy: usize| src[yy * src_s + xx] as i32;
                let gx = (p(x + 1, y - 1) + 2 * p(x + 1, y) + p(x + 1, y + 1))
                    - (p(x - 1, y - 1) + 2 * p(x - 1, y) + p(x - 1, y + 1));
                let gy = (p(x - 1, y + 1) + 2 * p(x, y + 1) + p(x + 1, y + 1))
                    - (p(x - 1, y - 1) + 2 * p(x, y - 1) + p(x + 1, y - 1));
                let ax = gx.abs();
                let ay = gy.abs();
                mag[y * w + x] = (ax + ay) as u16;
                dir[y * w + x] = if ay * 128 < ax * 53 {
                    0
                } else if ay * 128 > ax * 309 {
                    1
                } else if (gx ^ gy) >= 0 {
                    2
                } else {
                    3
                };
            }
        }
        let mut nms = vec![0u8; w * h];
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let m = mag[y * w + x];
                if m == 0 || m < low {
                    continue;
                }
                let (n1, n2) = match dir[y * w + x] {
                    0 => (mag[y * w + x - 1], mag[y * w + x + 1]),
                    1 => (mag[(y - 1) * w + x], mag[(y + 1) * w + x]),
                    2 => (mag[(y - 1) * w + x - 1], mag[(y + 1) * w + x + 1]),
                    _ => (mag[(y - 1) * w + x + 1], mag[(y + 1) * w + x - 1]),
                };
                if m >= n1 && m > n2 {
                    nms[y * w + x] = if m >= high { 2 } else { 1 };
                }
            }
        }
        let mut want = vec![0u8; w * h];
        for y in 1..h - 1 {
            for x in 1..w - 1 {
                let v = nms[y * w + x];
                if v == 2 {
                    want[y * w + x] = 255;
                } else if v == 1 {
                    let mut has_strong = false;
                    for dy in -1isize..=1 {
                        for dx in -1isize..=1 {
                            if nms[(y as isize + dy) as usize * w + (x as isize + dx) as usize] == 2
                            {
                                has_strong = true;
                            }
                        }
                    }
                    if has_strong {
                        want[y * w + x] = 255;
                    }
                }
            }
        }

        let mut got = vec![0x77u8; dst_s * h];
        r8_canny_edges_band(&src, src_s, &mut got, dst_s, w, h, low, high, 0..h);
        for y in 0..h {
            assert_eq!(
                &got[y * dst_s..y * dst_s + w],
                &want[y * w..y * w + w],
                "Canny oracle mismatch on row {y}"
            );
        }
        // Isolated weak box at x=120..135 must be fully suppressed.
        for y in 18..32 {
            for x in 118..137 {
                assert_eq!(
                    got[y * dst_s + x],
                    0,
                    "isolated weak edge leaked at ({x},{y})"
                );
            }
        }
        // Strong rectangle edge pixels must fire.
        let edge_count: usize = want.iter().filter(|&&v| v == 255).count();
        assert!(
            edge_count > 200,
            "expected rich Canny edges, got {edge_count}"
        );

        // Exact 3-way N-core band split parity.
        let mut split = vec![0x77u8; dst_s * h];
        {
            let (b0, rest) = split.split_at_mut(23 * dst_s);
            let (b1, b2) = rest.split_at_mut(34 * dst_s);
            r8_canny_edges_band(&src, src_s, b0, dst_s, w, h, low, high, 0..23);
            r8_canny_edges_band(&src, src_s, b1, dst_s, w, h, low, high, 23..57);
            r8_canny_edges_band(&src, src_s, b2, dst_s, w, h, low, high, 57..h);
        }
        assert_eq!(split, got);
    }

    #[test]
    fn r8_template_match_sad_8x8_16x16_subpixel_roi_and_rejection() {
        let (w, h) = (96usize, 80usize);
        let img_s = w + 12;
        let mut img = vec![0u8; img_s * h];
        for y in 0..h {
            for x in 0..w {
                img[y * img_s + x] =
                    (((x * 37 + y * 53) ^ ((x >> 1) * 19) ^ ((y >> 1) * 29)) & 0xFF) as u8;
            }
        }

        // 1. Exact matches for 8x8, 16x16, and generic 10x10 with padded template strides.
        for &(sz, tx, ty) in &[(8usize, 43usize, 29usize), (16, 52, 41), (10, 27, 50)] {
            let tpl_s = sz + 5;
            let mut tpl = vec![0xAAu8; tpl_s * sz];
            for r in 0..sz {
                for c in 0..sz {
                    tpl[r * tpl_s + c] = img[(ty + r) * img_s + (tx + c)];
                }
            }
            let m = r8_template_match_sad(
                &img,
                img_s,
                w,
                h,
                &tpl,
                tpl_s,
                sz,
                (tx - 12)..(tx + 12),
                (ty - 10)..(ty + 10),
                500,
            );
            assert!(m.ok, "expected match for sz={sz}");
            assert_eq!(m.sad, 0);
            assert_eq!(m.x_q4, (tx as i16) * 16);
            assert_eq!(m.y_q4, (ty as i16) * 16);
        }

        // 2. Subpixel Q4 parabolic refinement on a smooth 2D bowl shifted by (+0.5, +0.5) px.
        let mut smooth = vec![0u8; w * h];
        let eval_bowl = |x2: i32, y2: i32| -> u8 {
            // Centered at (40.0, 32.0) in half-pixel units (80, 64).
            let dx = x2 - 80;
            let dy = y2 - 64;
            let d2 = (dx * dx + dy * dy) / 6;
            240i32.saturating_sub(d2).clamp(10, 240) as u8
        };
        for y in 0..h {
            for x in 0..w {
                smooth[y * w + x] = eval_bowl((x as i32) * 2, (y as i32) * 2);
            }
        }
        // Extract 8x8 template sampled at (36.5, 28.5) -> top-left in half-px is (73, 57).
        let mut tpl8 = [0u8; 64];
        for r in 0..8 {
            for c in 0..8 {
                tpl8[r * 8 + c] = eval_bowl(73 + (c as i32) * 2, 57 + (r as i32) * 2);
            }
        }
        let sub = r8_template_match_sad(&smooth, w, w, h, &tpl8, 8, 8, 28..46, 20..38, 2000);
        assert!(sub.ok);
        // True top-left is (36.5, 28.5) -> (584, 456) in Q4.
        assert!(
            (sub.x_q4 - 584).abs() <= 2 && (sub.y_q4 - 456).abs() <= 2,
            "subpixel template match off: got ({}, {}), want ~(584, 456)",
            sub.x_q4,
            sub.y_q4
        );

        // 3. Rejection via tight max_sad and empty ROI.
        let bad_tpl = [255u8; 64];
        let rej = r8_template_match_sad(&img, img_s, w, h, &bad_tpl, 8, 8, 10..30, 10..30, 10);
        assert!(!rej.ok);
        let empty = r8_template_match_sad(&img, img_s, w, h, &tpl8, 8, 8, w..w + 5, 0..10, 10_000);
        assert!(!empty.ok);
    }

    #[test]
    fn touch_button_and_tab_bar_hit_test_render_and_canvas_parity() {
        let btn_off = TouchButton::new(12, 20, 80, 32, "OFF", false);
        let btn_on = TouchButton::new(104, 20, 80, 32, "ON", true);

        // Exact half-open hit testing [x..x+w) x [y..y+h) and negative-coord safety.
        assert!(btn_off.hit_test(12, 20));
        assert!(btn_off.hit_test(91, 51));
        assert!(!btn_off.hit_test(11, 20));
        assert!(!btn_off.hit_test(92, 20));
        assert!(!btn_off.hit_test(50, 52));
        assert!(!btn_off.hit_test(-1, 25));

        // Tab bar hit testing across 4 evenly spaced tabs.
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, 10, 70), Some(0));
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, 59, 88), Some(0));
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, 60, 88), Some(1));
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, 159, 88), Some(2));
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, 209, 105), Some(3));
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, 210, 88), None);
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, 100, 106), None);
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 0, 100, 88), None);
        assert_eq!(hit_test_tab_bar(10, 70, 200, 36, 4, -5, 88), None);

        // Render parity between free functions and Rgb565Canvas + active vs inactive styling.
        let (w, h) = (240usize, 128usize);
        let stride = w * 2;
        let btn_style = TouchButtonStyle::default_for_order(Rgb565Order::Le).with_scale(2);
        let tab_style = TabBarStyle::default_for_order(Rgb565Order::Le);
        let tabs = ["LIVE", "BLOB", "FLOW", "EDGE"];

        let mut fb_free = vec![0u8; stride * h];
        draw_touch_button_rgb565(&mut fb_free, stride, w, h, &btn_off, btn_style);
        draw_touch_button_rgb565(&mut fb_free, stride, w, h, &btn_on, btn_style);
        draw_tab_bar_rgb565(
            &mut fb_free,
            stride,
            w,
            h,
            10,
            70,
            200,
            36,
            &tabs,
            2,
            tab_style,
        );

        let mut fb_canvas = vec![0u8; stride * h];
        {
            let mut canvas = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
            canvas.draw_touch_button_rgb565(&btn_off, btn_style);
            canvas.draw_touch_button_rgb565(&btn_on, btn_style);
            canvas.draw_tab_bar_rgb565(10, 70, 200, 36, &tabs, 2, tab_style);
        }
        assert_eq!(fb_canvas, fb_free);

        // Verify inactive vs active button fills differ at interior background pixels.
        let px_off = &fb_free[23 * stride + 20 * 2..23 * stride + 20 * 2 + 2];
        let px_on = &fb_free[23 * stride + 112 * 2..23 * stride + 112 * 2 + 2];
        assert_eq!(px_off, &btn_style.bg);
        assert_eq!(px_on, &btn_style.active_bg);

        // Verify active tab (index 2, around x=135) has active_bg fill while tab 0 (x=35) has inactive_bg.
        let tab0_px = &fb_free[76 * stride + 35 * 2..76 * stride + 35 * 2 + 2];
        let tab2_px = &fb_free[76 * stride + 135 * 2..76 * stride + 135 * 2 + 2];
        assert_eq!(tab0_px, &tab_style.inactive_bg.unwrap());
        assert_eq!(tab2_px, &tab_style.active_bg);
    }

    #[test]
    fn touch_slider_and_toggle_hit_test_render_and_canvas_parity() {
        // 1. TouchSlider hit_test_value: edges, midpoint, negative range, huge i32 range, outside.
        let sl = TouchSlider::new(20, 16, 200, 40, -100, 300, 100, "EXP");
        assert_eq!(sl.hit_test_value(19, 30), None);
        assert_eq!(sl.hit_test_value(220, 30), None);
        assert_eq!(sl.hit_test_value(100, 15), None);
        assert_eq!(sl.hit_test_value(100, 56), None);
        assert_eq!(sl.hit_test_value(20, 30), Some(-100)); // left margin clamps to min
        assert_eq!(sl.hit_test_value(219, 30), Some(300)); // right margin clamps to max
        let mid = sl.hit_test_value(120, 36).unwrap();
        assert!((mid - 100).abs() <= 2, "midpoint got {mid}, want ~100");

        // Large signed range must not overflow 32-bit math.
        let big = TouchSlider::new(0, 0, 200, 40, -1_000_000, 1_000_000, 0, "");
        assert_eq!(big.hit_test_value(0, 20), Some(-1_000_000));
        assert_eq!(big.hit_test_value(199, 20), Some(1_000_000));
        let bmid = big.hit_test_value(100, 20).unwrap();
        assert!(bmid.abs() <= 15_000, "large-range midpoint got {bmid}");

        // 2. TouchToggle hit_test + off/on states.
        let tog_off = TouchToggle::new(20, 72, 180, 32, false, "AWB");
        let tog_on = TouchToggle::new(20, 112, 180, 32, true, "AE");
        assert!(tog_off.hit_test(20, 72));
        assert!(tog_off.hit_test(199, 103));
        assert!(!tog_off.hit_test(200, 80));
        assert!(!tog_off.hit_test(-1, 80));

        // 3. Render parity between free functions and Rgb565Canvas + visual markers.
        let (w, h) = (256usize, 160usize);
        let stride = w * 2;
        let sl_style = TouchSliderStyle::default_for_order(Rgb565Order::Le);
        let tog_style = TouchToggleStyle::default_for_order(Rgb565Order::Le);

        let mut fb_free = vec![0u8; stride * h];
        draw_touch_slider_rgb565(&mut fb_free, stride, w, h, &sl, sl_style);
        draw_touch_toggle_rgb565(&mut fb_free, stride, w, h, &tog_off, tog_style);
        draw_touch_toggle_rgb565(&mut fb_free, stride, w, h, &tog_on, tog_style);

        let mut fb_canvas = vec![0u8; stride * h];
        {
            let mut canvas = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
            canvas.draw_touch_slider_rgb565(&sl, sl_style);
            canvas.draw_touch_toggle_rgb565(&tog_off, tog_style);
            canvas.draw_touch_toggle_rgb565(&tog_on, tog_style);
        }
        assert_eq!(fb_canvas, fb_free);

        // Slider midpoint knob (x=120, y=41) should carry knob_fg.
        assert_eq!(
            &fb_free[41 * stride + 120 * 2..41 * stride + 120 * 2 + 2],
            &sl_style.knob_fg
        );
        // Toggle off has knob on left of switch pill (x ~ 152, y = 88) and off_bg on right (x ~ 184).
        assert_eq!(
            &fb_free[88 * stride + 152 * 2..88 * stride + 152 * 2 + 2],
            &tog_style.knob_fg
        );
        assert_eq!(
            &fb_free[88 * stride + 184 * 2..88 * stride + 184 * 2 + 2],
            &tog_style.off_bg
        );
        // Toggle on has on_bg on left of switch pill (x ~ 152, y = 128) and knob on right (x ~ 184).
        assert_eq!(
            &fb_free[128 * stride + 152 * 2..128 * stride + 152 * 2 + 2],
            &tog_style.on_bg
        );
        assert_eq!(
            &fb_free[128 * stride + 184 * 2..128 * stride + 184 * 2 + 2],
            &tog_style.knob_fg
        );
    }

    #[test]
    fn r8_rectify_quad_q12_identity_rotated_skewed_and_border() {
        let (sw, sh) = (64usize, 48usize);
        let src_s = sw + 7;
        let mut src = vec![0u8; src_s * sh];
        for y in 0..sh {
            for x in 0..sw {
                src[y * src_s + x] = ((x * 3 + y * 5 + 10) & 255) as u8;
            }
        }

        // 1. Axis-aligned sub-rect copy (exact identity).
        let (dw, dh, dst_s) = (16usize, 12usize, 21usize);
        let corners_id = [
            (10 * 16, 8 * 16),
            (25 * 16, 8 * 16),
            (25 * 16, 19 * 16),
            (10 * 16, 19 * 16),
        ];
        let mut out_id = vec![0xAAu8; dst_s * dh];
        r8_rectify_quad_q12(
            &src,
            src_s,
            sw,
            sh,
            &mut out_id,
            dst_s,
            dw,
            dh,
            corners_id,
            99,
        );
        for y in 0..dh {
            for x in 0..dw {
                assert_eq!(out_id[y * dst_s + x], src[(8 + y) * src_s + (10 + x)]);
            }
        }

        // 2. 90-degree clockwise rotated quad maps columns to rows accurately.
        let corners_rot90 = [
            (25 * 16, 8 * 16),  // TL -> top-right of src rect
            (25 * 16, 23 * 16), // TR -> bottom-right of src rect
            (10 * 16, 23 * 16), // BR -> bottom-left of src rect
            (10 * 16, 8 * 16),  // BL -> top-left of src rect
        ];
        let mut out_rot = vec![0u8; 16 * 16];
        r8_rectify_quad_q12(
            &src,
            src_s,
            sw,
            sh,
            &mut out_rot,
            16,
            16,
            16,
            corners_rot90,
            99,
        );
        assert_eq!(out_rot[0], src[8 * src_s + 25]);
        assert_eq!(out_rot[15], src[23 * src_s + 25]);
        assert_eq!(out_rot[15 * 16 + 15], src[23 * src_s + 10]);
        assert_eq!(out_rot[15 * 16], src[8 * src_s + 10]);

        // 3. Skewed quad with out-of-bounds top-left corner fills OOB with border_value = 77.
        let corners_skew = [
            (-4 * 16, -2 * 16),
            (40 * 16, 4 * 16),
            (36 * 16, 38 * 16),
            (6 * 16, 34 * 16),
        ];
        let mut out_sk = vec![0u8; 32 * 32];
        r8_rectify_quad_q12(
            &src,
            src_s,
            sw,
            sh,
            &mut out_sk,
            32,
            32,
            32,
            corners_skew,
            77,
        );
        assert_eq!(out_sk[0], 77); // (-4, -2) is out of bounds
        assert_eq!(out_sk[31 * 32 + 31], src[38 * src_s + 36]); // BR corner exact
    }

    #[test]
    fn draw_3d_wireframe_cube_rgb565_renders_12_edges_clips_and_matches_canvas() {
        let (w, h) = (128usize, 96usize);
        let stride = w * 2;
        let base_c = Rgb565Order::Le.rgb(40, 220, 120);
        let pillar_c = Rgb565Order::Le.rgb(252, 200, 40);
        let top_c = Rgb565Order::Le.rgb(56, 184, 255);
        let verts: [(i32, i32); 8] = [
            (24, 56),
            (72, 56),
            (84, 80),
            (36, 80),
            (24, 24),
            (72, 24),
            (84, 48),
            (36, 48),
        ];

        let mut fb_free = vec![0u8; stride * h];
        draw_3d_wireframe_cube_rgb565(
            &mut fb_free,
            stride,
            w,
            h,
            &verts,
            base_c,
            top_c,
            pillar_c,
            2,
        );

        let mut fb_canvas = vec![0u8; stride * h];
        {
            let mut canvas = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
            canvas.draw_3d_wireframe_cube_rgb565(&verts, base_c, top_c, pillar_c, 2);
        }
        assert_eq!(fb_canvas, fb_free);

        // Verify distinct base, pillar, and top edge colors land on their respective segments.
        // Base bottom edge midpoint (60, 80) -> base_c.
        assert_eq!(
            &fb_free[80 * stride + 60 * 2..80 * stride + 60 * 2 + 2],
            &base_c
        );
        // Vertical left pillar midpoint (24, 40) -> pillar_c.
        assert_eq!(
            &fb_free[40 * stride + 24 * 2..40 * stride + 24 * 2 + 2],
            &pillar_c
        );
        // Top upper edge midpoint (48, 24) -> top_c.
        assert_eq!(
            &fb_free[24 * stride + 48 * 2..24 * stride + 48 * 2 + 2],
            &top_c
        );

        // Off-screen vertices clip safely without panicking.
        let oob_verts: [(i32, i32); 8] = [
            (-20, 10),
            (150, 10),
            (150, 120),
            (-20, 120),
            (-10, -30),
            (160, -30),
            (160, 80),
            (-10, 80),
        ];
        let mut canvas = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
        canvas.draw_3d_wireframe_cube_rgb565(&oob_verts, base_c, top_c, pillar_c, 2);
    }

    #[test]
    fn rgb565_scale2x_aligned_band_doubles_pixels_and_splits() {
        let (sw, sh) = (36usize, 18usize);
        let src_s = sw / 2 + 2;
        let dst_s = sw + 3;
        let mut src = vec![0u32; src_s * sh];
        for y in 0..sh {
            for wi in 0..sw / 2 {
                let p0 = ((y * 67 + wi * 31 + 5) & 0xFFFF) as u32;
                let p1 = ((y * 67 + wi * 31 + 19) & 0xFFFF) as u32;
                src[y * src_s + wi] = p0 | (p1 << 16);
            }
        }

        let mut full = vec![0x9999_9999u32; dst_s * sh * 2];
        rgb565_scale2x_aligned_band(&src, src_s, &mut full, dst_s, sw, 0..sh);

        for sy in 0..sh {
            let ye = sy * 2;
            let yo = ye + 1;
            assert_eq!(
                &full[ye * dst_s..ye * dst_s + sw],
                &full[yo * dst_s..yo * dst_s + sw]
            );
            for wi in 0..sw / 2 {
                let w = src[sy * src_s + wi];
                let lo = w & 0xFFFF;
                let hi = w >> 16;
                assert_eq!(full[ye * dst_s + wi * 2], lo | (lo << 16));
                assert_eq!(full[ye * dst_s + wi * 2 + 1], hi | (hi << 16));
            }
        }

        // Exact 3-way N-core band split parity.
        let mut split = vec![0x9999_9999u32; dst_s * sh * 2];
        {
            let (b0, rest) = split.split_at_mut(5 * 2 * dst_s);
            let (b1, b2) = rest.split_at_mut(7 * 2 * dst_s);
            rgb565_scale2x_aligned_band(&src, src_s, b0, dst_s, sw, 0..5);
            rgb565_scale2x_aligned_band(&src, src_s, b1, dst_s, sw, 5..12);
            rgb565_scale2x_aligned_band(&src, src_s, b2, dst_s, sw, 12..sh);
        }
        assert_eq!(split, full);
    }

    #[test]
    fn draw_tag_card_rgb565_formats_pose_clamps_edges_and_matches_canvas() {
        let (w, h) = (160usize, 96usize);
        let stride = w * 2;
        let style = TagCardStyle::default_for_order(Rgb565Order::Le);

        let mut fb_free = vec![0u8; stride * h];
        let (cw1, ch1) =
            draw_tag_card_rgb565(&mut fb_free, stride, w, h, 10, 10, 42, 1450, 12, style);
        // Near bottom-right corner -> must auto-clamp inside framebuffer without panic.
        let (cw2, ch2) =
            draw_tag_card_rgb565(&mut fb_free, stride, w, h, 150, 88, 7, 640, -18, style);
        assert!(cw1 >= 64 && ch1 >= 24);
        assert!(cw2 >= 64 && ch2 >= 24);

        let mut fb_canvas = vec![0u8; stride * h];
        {
            let mut canvas = Rgb565Canvas::new(&mut fb_canvas, stride, w, h, Rgb565Order::Le);
            assert_eq!(
                canvas.draw_tag_card_rgb565(10, 10, 42, 1450, 12, style),
                (cw1, ch1)
            );
            assert_eq!(
                canvas.draw_tag_card_rgb565(150, 88, 7, 640, -18, style),
                (cw2, ch2)
            );
        }
        assert_eq!(fb_canvas, fb_free);

        // Verify ID header pixels and pose detail pixels both rendered inside the first card.
        let mut has_id = false;
        let mut has_detail = false;
        for y in 10..10 + ch1 {
            for x in 10..10 + cw1 {
                let px = &fb_free[y * stride + x * 2..y * stride + x * 2 + 2];
                if px == style.id_fg {
                    has_id = true;
                }
                if px == style.detail_fg {
                    has_detail = true;
                }
            }
        }
        assert!(
            has_id && has_detail,
            "expected both id_fg and detail_fg pixels in tag card"
        );
    }
}
