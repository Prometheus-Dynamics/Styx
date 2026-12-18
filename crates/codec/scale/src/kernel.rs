//! The per-sample arithmetic of the software path, and its scalar reference.
//!
//! [`Path::Scalar`] computes every output sample straight from the formula in the module's
//! documentation, with no tables and no SIMD. [`Path::Fast`] computes the same numbers, and uses
//! `styx-simd` where a kernel fits exactly: a 2:1 area average of a single-channel plane, and the
//! red and blue swap between RG24 and BG24. Both paths are checked against each other in the tests.
//!
//! The formulas, for an output sample at `(x, y)`:
//!
//! - Area: the input block `[x0, x1) x [y0, y1)` with `x0 = x * sw / dw` and
//!   `x1 = max((x + 1) * sw / dw, x0 + 1)` (integer division, likewise for `y`). The value is
//!   `(sum + n / 2) / n` over the `n` samples of the block, per channel.
//! - Bilinear: the centre of output pixel `x` maps to `p = ((2x + 1) * sw * 256) / (2 dw) - 128`
//!   in 1/256 pixels. `x0 = max(p, 0) >> 8`, `fx = max(p, 0) & 255`, `x1 = min(x0 + 1, sw - 1)`,
//!   and likewise for `y`. With the four corner samples `a, b, c, d` (top-left, top-right,
//!   bottom-left, bottom-right) the value is
//!   `((a (256 - fx) + b fx)(256 - fy) + (c (256 - fx) + d fx) fy + 32768) >> 16`.

use styx_simd::{box2_row, box2_uv_row, swap_rb24_row};

use crate::layout::{Filter, Rgb};

/// Which implementation runs the arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// The formulas with `styx-simd` rows where they fit.
    Fast,
    /// The formulas, one sample at a time.
    Scalar,
}

/// Precomputed 1D horizontal coordinates/weights for non-2:1 [`Filter::Area`] and
/// [`Filter::Bilinear`], cached across frames of the same `(filter, sw, dw)`.
#[derive(Debug, Default)]
pub(crate) struct HorizTable {
    dims: Option<(Filter, usize, usize)>,
    area: Vec<(usize, usize)>,
    bilinear: Vec<(usize, usize, u32)>,
}

impl HorizTable {
    fn area_spans(&mut self, sw: usize, dw: usize) -> &[(usize, usize)] {
        if self.dims != Some((Filter::Area, sw, dw)) {
            self.area.clear();
            self.area.reserve(dw);
            for x in 0..dw {
                self.area.push(block(x, sw, dw));
            }
            self.dims = Some((Filter::Area, sw, dw));
        }
        &self.area
    }

    fn bilinear_taps(&mut self, sw: usize, dw: usize) -> &[(usize, usize, u32)] {
        if self.dims != Some((Filter::Bilinear, sw, dw)) {
            self.bilinear.clear();
            self.bilinear.reserve(dw);
            for x in 0..dw {
                self.bilinear.push(tap(x, sw, dw));
            }
            self.dims = Some((Filter::Bilinear, sw, dw));
        }
        &self.bilinear
    }
}

/// Resamples a `sw` x `sh` plane of `ch`-byte samples, its rows `src_stride` bytes apart, into
/// `dst`, a `dw` x `dh` plane of `ch`-byte samples with rows `dst_stride` bytes apart. `dst` must
/// hold `(dh - 1) * dst_stride + dw * ch` bytes and `src` the rows named by `sw`, `sh` and
/// `src_stride`.
#[allow(clippy::too_many_arguments)]
pub fn resample(
    path: Path,
    filter: Filter,
    src: &[u8],
    src_stride: usize,
    (sw, sh): (usize, usize),
    ch: usize,
    dst: &mut [u8],
    dst_stride: usize,
    (dw, dh): (usize, usize),
) {
    let mut local = HorizTable::default();
    resample_cached(
        path,
        filter,
        src,
        src_stride,
        (sw, sh),
        ch,
        dst,
        dst_stride,
        (dw, dh),
        &mut local,
    );
}

/// [`resample`] reusing a caller-owned [`HorizTable`] scratch cache.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resample_cached(
    path: Path,
    filter: Filter,
    src: &[u8],
    src_stride: usize,
    (sw, sh): (usize, usize),
    ch: usize,
    dst: &mut [u8],
    dst_stride: usize,
    (dw, dh): (usize, usize),
    table: &mut HorizTable,
) {
    debug_assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
    debug_assert!(src_stride >= sw * ch && dst_stride >= dw * ch);
    debug_assert!(src.len() >= (sh - 1) * src_stride + sw * ch);
    debug_assert!(dst.len() >= (dh - 1) * dst_stride + dw * ch);
    if path == Path::Fast && sw == dw && sh == dh {
        let row_bytes = dw * ch;
        for y in 0..dh {
            dst[y * dst_stride..][..row_bytes]
                .copy_from_slice(&src[y * src_stride..][..row_bytes]);
        }
        return;
    }
    match filter {
        Filter::Area => area(
            path,
            src,
            src_stride,
            (sw, sh),
            ch,
            dst,
            dst_stride,
            (dw, dh),
            table,
        ),
        Filter::Bilinear => bilinear(
            path,
            src,
            src_stride,
            (sw, sh),
            ch,
            dst,
            dst_stride,
            (dw, dh),
            table,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn area(
    path: Path,
    src: &[u8],
    src_stride: usize,
    (sw, sh): (usize, usize),
    ch: usize,
    dst: &mut [u8],
    dst_stride: usize,
    (dw, dh): (usize, usize),
    table: &mut HorizTable,
) {
    // The 2:1 case of one or two channels is the 2x2 box row kernel, which rounds the same way.
    if path == Path::Fast && sw == 2 * dw && sh == 2 * dh {
        if ch == 1 {
            for y in 0..dh {
                let top = &src[2 * y * src_stride..][..2 * dw];
                let bottom = &src[(2 * y + 1) * src_stride..][..2 * dw];
                box2_row(top, bottom, &mut dst[y * dst_stride..][..dw], dw);
            }
            return;
        }
        if ch == 2 {
            for y in 0..dh {
                let top = &src[2 * y * src_stride..][..4 * dw];
                let bottom = &src[(2 * y + 1) * src_stride..][..4 * dw];
                box2_uv_row(top, bottom, &mut dst[y * dst_stride..][..dw * 2], dw);
            }
            return;
        }
    }
    if path == Path::Fast {
        let x_spans = table.area_spans(sw, dw);
        for y in 0..dh {
            let (y0, y1) = block(y, sh, dh);
            let dst_row = &mut dst[y * dst_stride..][..dw * ch];
            if ch == 1 {
                for (x, &(x0, x1)) in x_spans.iter().enumerate() {
                    let n = ((y1 - y0) * (x1 - x0)) as u32;
                    let mut sum = 0u32;
                    for yy in y0..y1 {
                        let row = &src[yy * src_stride..];
                        for &v in &row[x0..x1] {
                            sum += u32::from(v);
                        }
                    }
                    dst_row[x] = ((sum + n / 2) / n) as u8;
                }
            } else {
                for (x, &(x0, x1)) in x_spans.iter().enumerate() {
                    let n = ((y1 - y0) * (x1 - x0)) as u32;
                    for c in 0..ch {
                        let mut sum = 0u32;
                        for yy in y0..y1 {
                            let row = &src[yy * src_stride..];
                            for xx in x0..x1 {
                                sum += u32::from(row[xx * ch + c]);
                            }
                        }
                        dst_row[x * ch + c] = ((sum + n / 2) / n) as u8;
                    }
                }
            }
        }
        return;
    }
    for y in 0..dh {
        let (y0, y1) = block(y, sh, dh);
        let dst_row = &mut dst[y * dst_stride..][..dw * ch];
        for x in 0..dw {
            let (x0, x1) = block(x, sw, dw);
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            for c in 0..ch {
                let mut sum = 0u32;
                for yy in y0..y1 {
                    let row = &src[yy * src_stride..];
                    for xx in x0..x1 {
                        sum += u32::from(row[xx * ch + c]);
                    }
                }
                dst_row[x * ch + c] = ((sum + n / 2) / n) as u8;
            }
        }
    }
}

/// The input block `[i0, i1)` of output index `i` on an axis `s` long resized to `d`.
fn block(i: usize, s: usize, d: usize) -> (usize, usize) {
    let i0 = i * s / d;
    let i1 = ((i + 1) * s / d).max(i0 + 1);
    (i0, i1)
}

/// The fixed-point source position of output index `i` on an axis `s` long resized to `d`:
/// the integer sample below, and the 1/256 fraction toward the next one.
fn tap(i: usize, s: usize, d: usize) -> (usize, usize, u32) {
    let p = ((2 * i + 1) * s * 256) as isize / (2 * d) as isize - 128;
    if p <= 0 {
        return (0, 0, 0);
    }
    let p = p as usize;
    let i0 = (p >> 8).min(s - 1);
    let i1 = (i0 + 1).min(s - 1);
    (i0, i1, (p & 255) as u32)
}

#[allow(clippy::too_many_arguments)]
fn bilinear(
    path: Path,
    src: &[u8],
    src_stride: usize,
    (sw, sh): (usize, usize),
    ch: usize,
    dst: &mut [u8],
    dst_stride: usize,
    (dw, dh): (usize, usize),
    table: &mut HorizTable,
) {
    if path == Path::Fast {
        let x_taps = table.bilinear_taps(sw, dw);
        for y in 0..dh {
            let (y0, y1, fy) = tap(y, sh, dh);
            let row0 = &src[y0 * src_stride..];
            let row1 = &src[y1 * src_stride..];
            let dst_row = &mut dst[y * dst_stride..][..dw * ch];
            for (x, &(x0, x1, fx)) in x_taps.iter().enumerate() {
                for c in 0..ch {
                    let a = u32::from(row0[x0 * ch + c]);
                    let b = u32::from(row0[x1 * ch + c]);
                    let cc = u32::from(row1[x0 * ch + c]);
                    let d = u32::from(row1[x1 * ch + c]);
                    let top = a * (256 - fx) + b * fx;
                    let bottom = cc * (256 - fx) + d * fx;
                    let v = (top * (256 - fy) + bottom * fy + 32768) >> 16;
                    dst_row[x * ch + c] = v as u8;
                }
            }
        }
        return;
    }
    for y in 0..dh {
        let (y0, y1, fy) = tap(y, sh, dh);
        let dst_row = &mut dst[y * dst_stride..][..dw * ch];
        for x in 0..dw {
            let (x0, x1, fx) = tap(x, sw, dw);
            for c in 0..ch {
                let at = |yy: usize, xx: usize| u32::from(src[yy * src_stride + xx * ch + c]);
                let (a, b) = (at(y0, x0), at(y0, x1));
                let (cc, d) = (at(y1, x0), at(y1, x1));
                let top = a * (256 - fx) + b * fx;
                let bottom = cc * (256 - fx) + d * fx;
                let v = (top * (256 - fy) + bottom * fy + 32768) >> 16;
                dst_row[x * ch + c] = v as u8;
            }
        }
    }
}

/// Converts `width` pixels of `src` (kind `from`) into `dst` (kind `to`), both packed.
pub fn convert_pixels(path: Path, from: Rgb, to: Rgb, src: &[u8], dst: &mut [u8], width: usize) {
    if from == to {
        dst[..width * from.bpp()].copy_from_slice(&src[..width * from.bpp()]);
        return;
    }
    let both_24 = from.bpp() == 3 && to.bpp() == 3;
    if path == Path::Fast && both_24 {
        // RG24 and BG24 differ only in the red and blue bytes.
        swap_rb24_row(src, dst, width);
        return;
    }
    let [fr, fg, fb] = from.rgb_index();
    let [tr, tg, tb] = to.rgb_index();
    for x in 0..width {
        let s = &src[x * from.bpp()..][..from.bpp()];
        let d = &mut dst[x * to.bpp()..][..to.bpp()];
        d[tr] = s[fr];
        d[tg] = s[fg];
        d[tb] = s[fb];
        if to == Rgb::Bgra32 {
            d[3] = if from == Rgb::Bgra32 { s[3] } else { 255 };
        }
    }
}
