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

    let (src_pairs, src_tail) = src.as_chunks::<2>();
    let (dst_pairs, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_pairs.iter_mut().zip(src_pairs) {
        let p0 = lut[s[0] as usize] as u32;
        let p1 = lut[s[1] as usize] as u32;
        let pair_le = p0 | (p1 << 16);
        let packed = if BIG_ENDIAN {
            swap_u16_pair(pair_le)
        } else {
            pair_le
        };
        *d = packed.to_le_bytes();
    }

    if let Some(&g) = src_tail.first() {
        let px = lut[g as usize];
        let bytes = if BIG_ENDIAN {
            px.to_be_bytes()
        } else {
            px.to_le_bytes()
        };
        dst_tail[0] = bytes[0];
        dst_tail[1] = bytes[1];
    }
}

/// `R8` → little-endian `RGB565` (`FourCc::RGBP`) via a 256-entry RGB565 LUT (2 pixels per `u32`
/// store, zero `unsafe`). Useful for Sobel/depth/false-colour heatmaps.
pub fn gray8_lut_rgb565_le_row(src: &[u8], dst: &mut [u8], width: usize, lut: &[u16; 256]) {
    gray8_lut_rgb565_row_impl::<false>(src, dst, width, lut);
}

/// `R8` → big-endian `RGB565` (`FourCc::RGBR`, SPI LCD wire order) via a 256-entry standard
/// host-order RGB565 LUT (2 pixels per `u32` store, zero `unsafe`).
pub fn gray8_lut_rgb565_be_row(src: &[u8], dst: &mut [u8], width: usize, lut: &[u16; 256]) {
    gray8_lut_rgb565_row_impl::<true>(src, dst, width, lut);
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
    for row in dst[y * stride..y_end * stride].chunks_mut(stride) {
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
    for row in dst[y * stride..y_end * stride].chunks_mut(stride) {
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

                let (head, tail) = dst.split_at_mut((y0 + 1) * dst_stride);
                let row0 =
                    &mut head[y0 * dst_stride + x_byte..y0 * dst_stride + x_byte + vis_bytes];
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

            let (head, tail) = dst.split_at_mut((y0 + 1) * dst_stride);
            let row0 = &mut head[y0 * dst_stride + x_byte..y0 * dst_stride + x_byte + vis_bytes];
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
}
