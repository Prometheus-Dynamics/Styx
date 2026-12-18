//! Cache-tiled 90°, 180°, and 270° rotation kernels for `R8` and `RGB565` planes (used by
//! `styx-service::turn`), plus optional MCU 2D/HUD/BTC4x4 kernels behind feature `mcu-extra`.

use core::ops::Range;

#[cfg(feature = "mcu-extra")]
mod extra;
#[cfg(feature = "mcu-extra")]
pub use extra::*;
#[cfg(all(feature = "neon", target_arch = "aarch64"))]
mod neon;
#[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
mod x86;

#[inline(always)]
fn band_rows(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    y_range: Range<usize>,
    row_fn: fn(&[u8], &mut [u8], usize),
) {
    let start = y_range.start;
    for y in y_range {
        row_fn(
            &src[y * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn rotate180_band_with(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    height: usize,
    y_range: Range<usize>,
    flip_row: fn(&[u8], &mut [u8], usize),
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
        flip_row(
            &src[sy * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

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
fn scalar_tile_cw_rgb565(
    src: &[u8],
    src_h: usize,
    src_stride: usize,
    dst_stride: usize,
    dst_band: &mut [u8],
    start: usize,
    dy0: usize,
    tile_h: usize,
    dx0: usize,
    tile_w: usize,
) {
    let mut tile = [[0u16; 8]; 8];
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
}

#[allow(clippy::too_many_arguments)]
fn scalar_tile_ccw_rgb565(
    src: &[u8],
    src_stride: usize,
    dst_stride: usize,
    sx_lo: usize,
    dst_band: &mut [u8],
    start: usize,
    dy0: usize,
    tile_h: usize,
    dx0: usize,
    tile_w: usize,
) {
    let mut tile = [[0u16; 8]; 8];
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
}

#[allow(clippy::too_many_arguments)]
fn scalar_tile_cw_r8(
    src: &[u8],
    src_h: usize,
    src_stride: usize,
    dst_stride: usize,
    dst_band: &mut [u8],
    start: usize,
    dy0: usize,
    tile_h: usize,
    dx0: usize,
    tile_w: usize,
) {
    let mut tile = [[0u8; 8]; 8];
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
}

#[allow(clippy::too_many_arguments)]
fn scalar_tile_ccw_r8(
    src: &[u8],
    src_stride: usize,
    dst_stride: usize,
    sx_lo: usize,
    dst_band: &mut [u8],
    start: usize,
    dy0: usize,
    tile_h: usize,
    dx0: usize,
    tile_w: usize,
) {
    let mut tile = [[0u8; 8]; 8];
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
}

/// Cache-tiled 90° clockwise `RGB565` rotation over **output** rows `y_range` (`0..src_w`),
/// using SSE2/NEON 8×8 register transposes when enabled and an 8×8 scalar tile fallback.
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
    assert!(y_range.end <= src_w && src_w * 2 <= src_stride && src_h * 2 <= dst_stride);
    assert!(src.len() >= (src_h - 1) * src_stride + src_w * 2);
    assert!(dst_band.len() >= (y_range.len() - 1) * dst_stride + src_h * 2);

    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled()
        && y_range.len() >= 8
        && src_h >= 8
        && crate::X86FeatureSet::detect().sse2
    {
        // SAFETY: SSE2 verified and slice bounds checked above.
        unsafe {
            x86::rotate90_cw_rgb565_band_sse2(
                src,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_cw_rgb565,
            );
        }
        return;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && y_range.len() >= 8 && src_h >= 8 {
        // SAFETY: NEON is AArch64 baseline and slice bounds checked above.
        unsafe {
            neon::rotate90_cw_rgb565_band_neon(
                src,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_cw_rgb565,
            );
        }
        return;
    }

    let start = y_range.start;
    let end = y_range.end;
    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let mut dx0 = 0;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile_cw_rgb565(
                src, src_h, src_stride, dst_stride, dst_band, start, dy0, tile_h, dx0, tile_w,
            );
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame cache-tiled 90° clockwise `RGB565` rotation (`src_w × src_h` → `src_h × src_w`).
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

/// Cache-tiled 270° clockwise (90° CCW) `RGB565` rotation over **output** rows `y_range`
/// (`0..src_w`), using SSE2/NEON 8×8 register transposes when enabled and scalar tile fallback.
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
    assert!(y_range.end <= src_w && src_w * 2 <= src_stride && src_h * 2 <= dst_stride);
    assert!(src.len() >= (src_h - 1) * src_stride + src_w * 2);
    assert!(dst_band.len() >= (y_range.len() - 1) * dst_stride + src_h * 2);

    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled()
        && y_range.len() >= 8
        && src_h >= 8
        && crate::X86FeatureSet::detect().sse2
    {
        // SAFETY: SSE2 verified and slice bounds checked above.
        unsafe {
            x86::rotate270_ccw_rgb565_band_sse2(
                src,
                src_w,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_ccw_rgb565,
            );
        }
        return;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && y_range.len() >= 8 && src_h >= 8 {
        // SAFETY: NEON is AArch64 baseline and slice bounds checked above.
        unsafe {
            neon::rotate270_ccw_rgb565_band_neon(
                src,
                src_w,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_ccw_rgb565,
            );
        }
        return;
    }

    let start = y_range.start;
    let end = y_range.end;
    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let sx_lo = src_w - (dy0 + tile_h);
        let mut dx0 = 0;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile_ccw_rgb565(
                src, src_stride, dst_stride, sx_lo, dst_band, start, dy0, tile_h, dx0, tile_w,
            );
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame cache-tiled 270° clockwise (90° CCW) `RGB565` rotation (`src_w × src_h` →
/// `src_h × src_w`).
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

/// Cache-tiled 90° clockwise `R8` luma rotation over **output** rows `y_range` (`0..src_w`),
/// using SSE2 16×8 / NEON 8×8 register transposes when enabled and an 8×8 scalar tile fallback.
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
    assert!(y_range.end <= src_w && src_w <= src_stride && src_h <= dst_stride);
    assert!(src.len() >= (src_h - 1) * src_stride + src_w);
    assert!(dst_band.len() >= (y_range.len() - 1) * dst_stride + src_h);

    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled()
        && y_range.len() >= 8
        && src_h >= 8
        && crate::X86FeatureSet::detect().sse2
    {
        // SAFETY: SSE2 verified and slice bounds checked above.
        unsafe {
            x86::rotate90_cw_r8_band_sse2(
                src,
                src_w,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_cw_r8,
            );
        }
        return;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && y_range.len() >= 8 && src_h >= 8 {
        // SAFETY: NEON is AArch64 baseline and slice bounds checked above.
        unsafe {
            neon::rotate90_cw_r8_band_neon(
                src,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_cw_r8,
            );
        }
        return;
    }

    let start = y_range.start;
    let end = y_range.end;
    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let mut dx0 = 0usize;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile_cw_r8(
                src, src_h, src_stride, dst_stride, dst_band, start, dy0, tile_h, dx0, tile_w,
            );
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame 90° clockwise `R8` luma rotation (`src_w × src_h` → `src_h × src_w`).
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

/// Cache-tiled 270° clockwise (90° CCW) `R8` luma rotation over **output** rows `y_range`
/// (`0..src_w`), using SSE2 16×8 / NEON 8×8 register transposes when enabled and scalar fallback.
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
    assert!(y_range.end <= src_w && src_w <= src_stride && src_h <= dst_stride);
    assert!(src.len() >= (src_h - 1) * src_stride + src_w);
    assert!(dst_band.len() >= (y_range.len() - 1) * dst_stride + src_h);

    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled()
        && y_range.len() >= 8
        && src_h >= 8
        && crate::X86FeatureSet::detect().sse2
    {
        // SAFETY: SSE2 verified and slice bounds checked above.
        unsafe {
            x86::rotate270_ccw_r8_band_sse2(
                src,
                src_w,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_ccw_r8,
            );
        }
        return;
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && y_range.len() >= 8 && src_h >= 8 {
        // SAFETY: NEON is AArch64 baseline and slice bounds checked above.
        unsafe {
            neon::rotate270_ccw_r8_band_neon(
                src,
                src_w,
                src_h,
                src_stride,
                dst_band,
                dst_stride,
                y_range,
                scalar_tile_ccw_r8,
            );
        }
        return;
    }

    let start = y_range.start;
    let end = y_range.end;
    let mut dy0 = start;
    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let sx_lo = src_w - (dy0 + tile_h);
        let mut dx0 = 0usize;
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile_ccw_r8(
                src, src_stride, dst_stride, sx_lo, dst_band, start, dy0, tile_h, dx0, tile_w,
            );
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// Whole-frame 270° clockwise (90° CCW) `R8` luma rotation (`src_w × src_h` → `src_h × src_w`).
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

/// Horizontal mirror of one `R8` row (`dst[x] = src[width - 1 - x]`), using AVX2/NEON when
/// enabled and 64-bit SWAR `swap_bytes()` for remainder / scalar fallback.
pub fn flip_h_r8_row(src: &[u8], dst: &mut [u8], width: usize) {
    #[allow(unused_mut)]
    let mut src = &src[..width];
    #[allow(unused_mut)]
    let mut dst = &mut dst[..width];
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled() && width >= 32 && crate::X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 verified and both slices hold `width` bytes.
        let done = unsafe { x86::flip_h_r8_avx2(src, dst, width) };
        src = &src[..width - done];
        dst = &mut dst[done..];
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && width >= 16 {
        // SAFETY: NEON is AArch64 baseline and both slices hold `width` bytes.
        let done = unsafe { neon::flip_h_r8_neon(src, dst, width) };
        src = &src[..width - done];
        dst = &mut dst[done..];
    }

    let rem = src.len();
    let head_rem = rem & 7;
    let (dst_octs, dst_tail) = dst.as_chunks_mut::<8>();
    let (src_octs, _) = src[head_rem..].as_chunks::<8>();
    for (d, s) in dst_octs.iter_mut().zip(src_octs.iter().rev()) {
        *d = u64::from_le_bytes(*s).swap_bytes().to_le_bytes();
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
    band_rows(
        src,
        src_stride,
        dst_band,
        dst_stride,
        width,
        y_range,
        flip_h_r8_row,
    );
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
    rotate180_band_with(
        src,
        src_stride,
        dst_band,
        dst_stride,
        width,
        height,
        y_range,
        flip_h_r8_row,
    );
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
/// BE), using AVX2/NEON when enabled and 64-bit SWAR for remainder / scalar fallback.
pub fn flip_h_rgb565_row(src: &[u8], dst: &mut [u8], width: usize) {
    let bytes = width * 2;
    #[allow(unused_mut)]
    let mut src = &src[..bytes];
    #[allow(unused_mut)]
    let mut dst = &mut dst[..bytes];
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    if crate::vector_enabled() && width >= 16 && crate::X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 verified and both slices hold `width * 2` bytes.
        let done = unsafe { x86::flip_h_rgb565_avx2(src, dst, width) };
        src = &src[..(width - done) * 2];
        dst = &mut dst[done * 2..];
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    if crate::vector_enabled() && width >= 8 {
        // SAFETY: NEON is AArch64 baseline and both slices hold `width * 2` bytes.
        let done = unsafe { neon::flip_h_rgb565_neon(src, dst, width) };
        src = &src[..(width - done) * 2];
        dst = &mut dst[done * 2..];
    }

    let rem_px = src.len() / 2;
    let head_rem_bytes = (rem_px & 3) * 2;
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<8>();
    let (src_quads, _) = src[head_rem_bytes..].as_chunks::<8>();
    for (d, s) in dst_quads.iter_mut().zip(src_quads.iter().rev()) {
        let r32 = u64::from_le_bytes(*s).rotate_right(32);
        let rev = ((r32 >> 16) & 0x0000_FFFF_0000_FFFF) | ((r32 & 0x0000_FFFF_0000_FFFF) << 16);
        *d = rev.to_le_bytes();
    }
    let rem_tail_px = rem_px & 3;
    for i in 0..rem_tail_px {
        let s_off = (rem_tail_px - 1 - i) * 2;
        dst_tail[i * 2] = src[s_off];
        dst_tail[i * 2 + 1] = src[s_off + 1];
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
    band_rows(
        src,
        src_stride,
        dst_band,
        dst_stride,
        width,
        y_range,
        flip_h_rgb565_row,
    );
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
    rotate180_band_with(
        src,
        src_stride,
        dst_band,
        dst_stride,
        width,
        height,
        y_range,
        flip_h_rgb565_row,
    );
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

#[cfg(test)]
mod tests {
    use super::*;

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

}
