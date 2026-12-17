//! AArch64 NEON kernels for `mcu` 90°/270° tile transpose and 180° horizontal row reversal.

use core::arch::aarch64::*;
use core::ops::Range;

#[inline]
#[target_feature(enable = "neon")]
unsafe fn transpose_r8_8x8(mut r: [uint8x8_t; 8]) -> [uint8x8_t; 8] {
    // SAFETY: NEON intrinsics operate in registers on `uint8x8_t` values.
    unsafe {
        let a0 = vtrn1_u8(r[0], r[1]);
        let a1 = vtrn2_u8(r[0], r[1]);
        let a2 = vtrn1_u8(r[2], r[3]);
        let a3 = vtrn2_u8(r[2], r[3]);
        let a4 = vtrn1_u8(r[4], r[5]);
        let a5 = vtrn2_u8(r[4], r[5]);
        let a6 = vtrn1_u8(r[6], r[7]);
        let a7 = vtrn2_u8(r[6], r[7]);

        let b0 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a0), vreinterpret_u16_u8(a2)));
        let b1 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a0), vreinterpret_u16_u8(a2)));
        let b2 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a1), vreinterpret_u16_u8(a3)));
        let b3 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a1), vreinterpret_u16_u8(a3)));
        let b4 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a4), vreinterpret_u16_u8(a6)));
        let b5 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a4), vreinterpret_u16_u8(a6)));
        let b6 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a5), vreinterpret_u16_u8(a7)));
        let b7 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a5), vreinterpret_u16_u8(a7)));

        r[0] = vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b0), vreinterpret_u32_u8(b4)));
        r[4] = vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b0), vreinterpret_u32_u8(b4)));
        r[1] = vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b2), vreinterpret_u32_u8(b6)));
        r[5] = vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b2), vreinterpret_u32_u8(b6)));
        r[2] = vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b1), vreinterpret_u32_u8(b5)));
        r[6] = vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b1), vreinterpret_u32_u8(b5)));
        r[3] = vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b3), vreinterpret_u32_u8(b7)));
        r[7] = vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b3), vreinterpret_u32_u8(b7)));
        r
    }
}

#[inline]
#[target_feature(enable = "neon")]
unsafe fn transpose_u16_8x8(r: [uint16x8_t; 8]) -> [uint16x8_t; 8] {
    // SAFETY: NEON intrinsics operate in registers on `uint16x8_t` values.
    unsafe {
        let a0 = vtrn1q_u16(r[0], r[1]);
        let a1 = vtrn2q_u16(r[0], r[1]);
        let a2 = vtrn1q_u16(r[2], r[3]);
        let a3 = vtrn2q_u16(r[2], r[3]);
        let a4 = vtrn1q_u16(r[4], r[5]);
        let a5 = vtrn2q_u16(r[4], r[5]);
        let a6 = vtrn1q_u16(r[6], r[7]);
        let a7 = vtrn2q_u16(r[6], r[7]);

        let b0 = vreinterpretq_u16_u32(vtrn1q_u32(vreinterpretq_u32_u16(a0), vreinterpretq_u32_u16(a2)));
        let b1 = vreinterpretq_u16_u32(vtrn2q_u32(vreinterpretq_u32_u16(a0), vreinterpretq_u32_u16(a2)));
        let b2 = vreinterpretq_u16_u32(vtrn1q_u32(vreinterpretq_u32_u16(a1), vreinterpretq_u32_u16(a3)));
        let b3 = vreinterpretq_u16_u32(vtrn2q_u32(vreinterpretq_u32_u16(a1), vreinterpretq_u32_u16(a3)));
        let b4 = vreinterpretq_u16_u32(vtrn1q_u32(vreinterpretq_u32_u16(a4), vreinterpretq_u32_u16(a6)));
        let b5 = vreinterpretq_u16_u32(vtrn2q_u32(vreinterpretq_u32_u16(a4), vreinterpretq_u32_u16(a6)));
        let b6 = vreinterpretq_u16_u32(vtrn1q_u32(vreinterpretq_u32_u16(a5), vreinterpretq_u32_u16(a7)));
        let b7 = vreinterpretq_u16_u32(vtrn2q_u32(vreinterpretq_u32_u16(a5), vreinterpretq_u32_u16(a7)));

        [
            vreinterpretq_u16_u64(vtrn1q_u64(vreinterpretq_u64_u16(b0), vreinterpretq_u64_u16(b4))),
            vreinterpretq_u16_u64(vtrn1q_u64(vreinterpretq_u64_u16(b2), vreinterpretq_u64_u16(b6))),
            vreinterpretq_u16_u64(vtrn1q_u64(vreinterpretq_u64_u16(b1), vreinterpretq_u64_u16(b5))),
            vreinterpretq_u16_u64(vtrn1q_u64(vreinterpretq_u64_u16(b3), vreinterpretq_u64_u16(b7))),
            vreinterpretq_u16_u64(vtrn2q_u64(vreinterpretq_u64_u16(b0), vreinterpretq_u64_u16(b4))),
            vreinterpretq_u16_u64(vtrn2q_u64(vreinterpretq_u64_u16(b2), vreinterpretq_u64_u16(b6))),
            vreinterpretq_u16_u64(vtrn2q_u64(vreinterpretq_u64_u16(b1), vreinterpretq_u64_u16(b5))),
            vreinterpretq_u16_u64(vtrn2q_u64(vreinterpretq_u64_u16(b3), vreinterpretq_u64_u16(b7))),
        ]
    }
}

/// # Safety
/// NEON must be available (AArch64 baseline); slices must satisfy the band bounds.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate90_cw_r8_band_neon(
    src: &[u8],
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
    scalar_tile: fn(&[u8], usize, usize, usize, &mut [u8], usize, usize, usize, usize, usize),
) {
    let start = y_range.start;
    let end = y_range.end;
    let full_cols = src_h & !7;
    let mut dy0 = start;

    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let mut dx0 = 0usize;
        if tile_h == 8 {
            while dx0 < full_cols {
                let sy_bot = src_h - 1 - dx0;
                // SAFETY: caller verified full 8x8 tile is in bounds for `src` and `dst_band`.
                unsafe {
                    let base = src.as_ptr().add(sy_bot * src_stride + dy0);
                    let r = [
                        vld1_u8(base),
                        vld1_u8(base.sub(src_stride)),
                        vld1_u8(base.sub(2 * src_stride)),
                        vld1_u8(base.sub(3 * src_stride)),
                        vld1_u8(base.sub(4 * src_stride)),
                        vld1_u8(base.sub(5 * src_stride)),
                        vld1_u8(base.sub(6 * src_stride)),
                        vld1_u8(base.sub(7 * src_stride)),
                    ];
                    let t = transpose_r8_8x8(r);
                    let mut d = dst_band.as_mut_ptr().add((dy0 - start) * dst_stride + dx0);
                    for v in t {
                        vst1_u8(d, v);
                        d = d.add(dst_stride);
                    }
                }
                dx0 += 8;
            }
        }
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile(src, src_h, src_stride, dst_stride, dst_band, start, dy0, tile_h, dx0, tile_w);
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// # Safety
/// NEON must be available (AArch64 baseline); slices must satisfy the band bounds.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate270_ccw_r8_band_neon(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
    scalar_tile: fn(&[u8], usize, usize, usize, &mut [u8], usize, usize, usize, usize, usize),
) {
    let start = y_range.start;
    let end = y_range.end;
    let full_cols = src_h & !7;
    let mut dy0 = start;

    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let sx_lo = src_w - (dy0 + tile_h);
        let mut dx0 = 0usize;
        if tile_h == 8 {
            while dx0 < full_cols {
                // SAFETY: caller verified full 8x8 tile is in bounds for `src` and `dst_band`.
                unsafe {
                    let base = src.as_ptr().add(dx0 * src_stride + sx_lo);
                    let r = [
                        vld1_u8(base),
                        vld1_u8(base.add(src_stride)),
                        vld1_u8(base.add(2 * src_stride)),
                        vld1_u8(base.add(3 * src_stride)),
                        vld1_u8(base.add(4 * src_stride)),
                        vld1_u8(base.add(5 * src_stride)),
                        vld1_u8(base.add(6 * src_stride)),
                        vld1_u8(base.add(7 * src_stride)),
                    ];
                    let t = transpose_r8_8x8(r);
                    let mut d = dst_band.as_mut_ptr().add((dy0 - start) * dst_stride + dx0);
                    for &v in t.iter().rev() {
                        vst1_u8(d, v);
                        d = d.add(dst_stride);
                    }
                }
                dx0 += 8;
            }
        }
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile(src, src_stride, dst_stride, sx_lo, dst_band, start, dy0, tile_h, dx0, tile_w);
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// # Safety
/// NEON must be available (AArch64 baseline); slices must satisfy the band bounds.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate90_cw_rgb565_band_neon(
    src: &[u8],
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
    scalar_tile: fn(&[u8], usize, usize, usize, &mut [u8], usize, usize, usize, usize, usize),
) {
    let start = y_range.start;
    let end = y_range.end;
    let full_cols = src_h & !7;
    let mut dy0 = start;

    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let mut dx0 = 0usize;
        if tile_h == 8 {
            while dx0 < full_cols {
                let sy_bot = src_h - 1 - dx0;
                // SAFETY: caller verified full 8x8 u16 tile is in bounds for `src` and `dst_band`.
                unsafe {
                    let base = src.as_ptr().add(sy_bot * src_stride + dy0 * 2);
                    let r = [
                        vld1q_u16(base.cast()),
                        vld1q_u16(base.sub(src_stride).cast()),
                        vld1q_u16(base.sub(2 * src_stride).cast()),
                        vld1q_u16(base.sub(3 * src_stride).cast()),
                        vld1q_u16(base.sub(4 * src_stride).cast()),
                        vld1q_u16(base.sub(5 * src_stride).cast()),
                        vld1q_u16(base.sub(6 * src_stride).cast()),
                        vld1q_u16(base.sub(7 * src_stride).cast()),
                    ];
                    let t = transpose_u16_8x8(r);
                    let mut d = dst_band
                        .as_mut_ptr()
                        .add((dy0 - start) * dst_stride + dx0 * 2);
                    for v in t {
                        vst1q_u16(d.cast(), v);
                        d = d.add(dst_stride);
                    }
                }
                dx0 += 8;
            }
        }
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile(src, src_h, src_stride, dst_stride, dst_band, start, dy0, tile_h, dx0, tile_w);
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// # Safety
/// NEON must be available (AArch64 baseline); slices must satisfy the band bounds.
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate270_ccw_rgb565_band_neon(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
    scalar_tile: fn(&[u8], usize, usize, usize, &mut [u8], usize, usize, usize, usize, usize),
) {
    let start = y_range.start;
    let end = y_range.end;
    let full_cols = src_h & !7;
    let mut dy0 = start;

    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let sx_lo = src_w - (dy0 + tile_h);
        let mut dx0 = 0usize;
        if tile_h == 8 {
            while dx0 < full_cols {
                // SAFETY: caller verified full 8x8 u16 tile is in bounds for `src` and `dst_band`.
                unsafe {
                    let base = src.as_ptr().add(dx0 * src_stride + sx_lo * 2);
                    let r = [
                        vld1q_u16(base.cast()),
                        vld1q_u16(base.add(src_stride).cast()),
                        vld1q_u16(base.add(2 * src_stride).cast()),
                        vld1q_u16(base.add(3 * src_stride).cast()),
                        vld1q_u16(base.add(4 * src_stride).cast()),
                        vld1q_u16(base.add(5 * src_stride).cast()),
                        vld1q_u16(base.add(6 * src_stride).cast()),
                        vld1q_u16(base.add(7 * src_stride).cast()),
                    ];
                    let t = transpose_u16_8x8(r);
                    let mut d = dst_band
                        .as_mut_ptr()
                        .add((dy0 - start) * dst_stride + dx0 * 2);
                    for &v in t.iter().rev() {
                        vst1q_u16(d.cast(), v);
                        d = d.add(dst_stride);
                    }
                }
                dx0 += 8;
            }
        }
        while dx0 < src_h {
            let tile_w = (src_h - dx0).min(8);
            scalar_tile(src, src_stride, dst_stride, sx_lo, dst_band, start, dy0, tile_h, dx0, tile_w);
            dx0 += 8;
        }
        dy0 += 8;
    }
}

/// # Safety
/// NEON must be available; `src` and `dst` hold `width` bytes. Returns bytes flipped.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn flip_h_r8_neon(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    if blocks == 0 {
        return 0;
    }
    // SAFETY: NEON reverse across `blocks` 16-byte chunks inside `[..width]`.
    unsafe {
        let mut s_ptr = src.as_ptr().add(width);
        let mut d_ptr = dst.as_mut_ptr();
        for _ in 0..blocks {
            s_ptr = s_ptr.sub(16);
            let v = vld1q_u8(s_ptr);
            let r = vrev64q_u8(v);
            vst1q_u8(d_ptr, vextq_u8::<8>(r, r));
            d_ptr = d_ptr.add(16);
        }
    }
    blocks * 16
}

/// # Safety
/// NEON must be available; `src` and `dst` hold `width * 2` bytes. Returns pixels flipped.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn flip_h_rgb565_neon(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 8;
    if blocks == 0 {
        return 0;
    }
    // SAFETY: NEON reverse across `blocks` 8-pixel (16-byte) chunks inside `[..width * 2]`.
    unsafe {
        let mut s_ptr = src.as_ptr().add(width * 2);
        let mut d_ptr = dst.as_mut_ptr();
        for _ in 0..blocks {
            s_ptr = s_ptr.sub(16);
            let v = vld1q_u16(s_ptr.cast());
            let r = vrev64q_u16(v);
            vst1q_u16(d_ptr.cast(), vextq_u16::<4>(r, r));
            d_ptr = d_ptr.add(16);
        }
    }
    blocks * 8
}
