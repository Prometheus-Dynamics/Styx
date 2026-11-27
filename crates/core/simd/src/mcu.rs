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
}
