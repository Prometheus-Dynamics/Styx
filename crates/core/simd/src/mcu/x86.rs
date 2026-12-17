//! x86 SSE2 / AVX2 kernels for `mcu` 90°/270° tile transpose and 180° horizontal row reversal.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;
use core::ops::Range;

#[inline]
#[target_feature(enable = "sse2")]
unsafe fn store_r8_pair(dst_ptr: *mut u8, dst_stride: usize, v: __m128i) {
    // SAFETY: caller guarantees `dst_ptr` and `dst_ptr.add(dst_stride)` have 8 writable bytes.
    unsafe {
        _mm_storel_epi64(dst_ptr.cast(), v);
        _mm_storel_epi64(dst_ptr.add(dst_stride).cast(), _mm_srli_si128::<8>(v));
    }
}

#[inline]
#[target_feature(enable = "sse2")]
unsafe fn store_r8_pair_rev(dst_ptr: *mut u8, dst_stride: usize, v: __m128i) {
    // SAFETY: caller guarantees `dst_ptr` and `dst_ptr.add(dst_stride)` have 8 writable bytes.
    unsafe {
        _mm_storel_epi64(dst_ptr.cast(), _mm_srli_si128::<8>(v));
        _mm_storel_epi64(dst_ptr.add(dst_stride).cast(), v);
    }
}

#[inline]
#[allow(unused_unsafe)]
#[target_feature(enable = "sse2")]
unsafe fn transpose_r8_16x8(r: [__m128i; 8]) -> [__m128i; 8] {
    // SAFETY: SSE2 enabled via target_feature; register-only intrinsics.
    unsafe {
        let a0 = _mm_unpacklo_epi8(r[0], r[1]);
        let a1 = _mm_unpacklo_epi8(r[2], r[3]);
        let a2 = _mm_unpacklo_epi8(r[4], r[5]);
        let a3 = _mm_unpacklo_epi8(r[6], r[7]);
        let a4 = _mm_unpackhi_epi8(r[0], r[1]);
        let a5 = _mm_unpackhi_epi8(r[2], r[3]);
        let a6 = _mm_unpackhi_epi8(r[4], r[5]);
        let a7 = _mm_unpackhi_epi8(r[6], r[7]);

        let b0 = _mm_unpacklo_epi16(a0, a1);
        let b1 = _mm_unpackhi_epi16(a0, a1);
        let b2 = _mm_unpacklo_epi16(a2, a3);
        let b3 = _mm_unpackhi_epi16(a2, a3);
        let b4 = _mm_unpacklo_epi16(a4, a5);
        let b5 = _mm_unpackhi_epi16(a4, a5);
        let b6 = _mm_unpacklo_epi16(a6, a7);
        let b7 = _mm_unpackhi_epi16(a6, a7);

        [
            _mm_unpacklo_epi32(b0, b2),
            _mm_unpackhi_epi32(b0, b2),
            _mm_unpacklo_epi32(b1, b3),
            _mm_unpackhi_epi32(b1, b3),
            _mm_unpacklo_epi32(b4, b6),
            _mm_unpackhi_epi32(b4, b6),
            _mm_unpacklo_epi32(b5, b7),
            _mm_unpackhi_epi32(b5, b7),
        ]
    }
}

#[inline]
#[allow(unused_unsafe)]
#[target_feature(enable = "sse2")]
unsafe fn transpose_r8_8x8(r: [__m128i; 8]) -> [__m128i; 4] {
    // SAFETY: SSE2 enabled via target_feature; register-only intrinsics.
    unsafe {
        let a0 = _mm_unpacklo_epi8(r[0], r[1]);
        let a1 = _mm_unpacklo_epi8(r[2], r[3]);
        let a2 = _mm_unpacklo_epi8(r[4], r[5]);
        let a3 = _mm_unpacklo_epi8(r[6], r[7]);

        let b0 = _mm_unpacklo_epi16(a0, a1);
        let b1 = _mm_unpackhi_epi16(a0, a1);
        let b2 = _mm_unpacklo_epi16(a2, a3);
        let b3 = _mm_unpackhi_epi16(a2, a3);

        [
            _mm_unpacklo_epi32(b0, b2),
            _mm_unpackhi_epi32(b0, b2),
            _mm_unpacklo_epi32(b1, b3),
            _mm_unpackhi_epi32(b1, b3),
        ]
    }
}

#[inline]
#[allow(unused_unsafe)]
#[target_feature(enable = "sse2")]
unsafe fn transpose_u16_8x8(r: [__m128i; 8]) -> [__m128i; 8] {
    // SAFETY: SSE2 enabled via target_feature; register-only intrinsics.
    unsafe {
        let t0 = _mm_unpacklo_epi16(r[0], r[1]);
        let t1 = _mm_unpackhi_epi16(r[0], r[1]);
        let t2 = _mm_unpacklo_epi16(r[2], r[3]);
        let t3 = _mm_unpackhi_epi16(r[2], r[3]);
        let t4 = _mm_unpacklo_epi16(r[4], r[5]);
        let t5 = _mm_unpackhi_epi16(r[4], r[5]);
        let t6 = _mm_unpacklo_epi16(r[6], r[7]);
        let t7 = _mm_unpackhi_epi16(r[6], r[7]);

        let u0 = _mm_unpacklo_epi32(t0, t2);
        let u1 = _mm_unpackhi_epi32(t0, t2);
        let u2 = _mm_unpacklo_epi32(t1, t3);
        let u3 = _mm_unpackhi_epi32(t1, t3);
        let u4 = _mm_unpacklo_epi32(t4, t6);
        let u5 = _mm_unpackhi_epi32(t4, t6);
        let u6 = _mm_unpacklo_epi32(t5, t7);
        let u7 = _mm_unpackhi_epi32(t5, t7);

        [
            _mm_unpacklo_epi64(u0, u4),
            _mm_unpackhi_epi64(u0, u4),
            _mm_unpacklo_epi64(u1, u5),
            _mm_unpackhi_epi64(u1, u5),
            _mm_unpacklo_epi64(u2, u6),
            _mm_unpackhi_epi64(u2, u6),
            _mm_unpacklo_epi64(u3, u7),
            _mm_unpackhi_epi64(u3, u7),
        ]
    }
}

#[inline]
#[target_feature(enable = "sse2")]
unsafe fn load_128_8_cw(
    src: &[u8],
    src_stride: usize,
    sy_top_down_start: usize,
    x_byte_off: usize,
) -> [__m128i; 8] {
    // SAFETY: caller verified all 8 rows `sy_top_down_start - 0..=7` and 16 bytes at `x_byte_off` are in bounds.
    unsafe {
        let base = src.as_ptr().add(sy_top_down_start * src_stride + x_byte_off);
        [
            _mm_loadu_si128(base.cast()),
            _mm_loadu_si128(base.sub(src_stride).cast()),
            _mm_loadu_si128(base.sub(2 * src_stride).cast()),
            _mm_loadu_si128(base.sub(3 * src_stride).cast()),
            _mm_loadu_si128(base.sub(4 * src_stride).cast()),
            _mm_loadu_si128(base.sub(5 * src_stride).cast()),
            _mm_loadu_si128(base.sub(6 * src_stride).cast()),
            _mm_loadu_si128(base.sub(7 * src_stride).cast()),
        ]
    }
}

#[inline]
#[target_feature(enable = "sse2")]
unsafe fn load_128_8_ccw(
    src: &[u8],
    src_stride: usize,
    sy_start: usize,
    x_byte_off: usize,
) -> [__m128i; 8] {
    // SAFETY: caller verified all 8 rows `sy_start + 0..=7` and 16 bytes at `x_byte_off` are in bounds.
    unsafe {
        let base = src.as_ptr().add(sy_start * src_stride + x_byte_off);
        [
            _mm_loadu_si128(base.cast()),
            _mm_loadu_si128(base.add(src_stride).cast()),
            _mm_loadu_si128(base.add(2 * src_stride).cast()),
            _mm_loadu_si128(base.add(3 * src_stride).cast()),
            _mm_loadu_si128(base.add(4 * src_stride).cast()),
            _mm_loadu_si128(base.add(5 * src_stride).cast()),
            _mm_loadu_si128(base.add(6 * src_stride).cast()),
            _mm_loadu_si128(base.add(7 * src_stride).cast()),
        ]
    }
}

/// # Safety
/// SSE2 must be available; `src` holds at least `src_h` rows of `src_w` bytes at `src_stride`,
/// and `dst_band` holds `y_range.len()` rows of `src_h` bytes at `dst_stride`.
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate90_cw_r8_band_sse2(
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

    while dy0 + 16 <= end {
        let mut dx0 = 0usize;
        while dx0 < full_cols {
            let sy_bot = src_h - 1 - dx0;
            // SAFETY: `sy_bot >= 7`, `dy0 + 16 <= src_w`, and `dx0 + 8 <= src_h`.
            unsafe {
                let r = load_128_8_cw(src, src_stride, sy_bot, dy0);
                let c = transpose_r8_16x8(r);
                let mut d = dst_band
                    .as_mut_ptr()
                    .add((dy0 - start) * dst_stride + dx0);
                for v in c {
                    store_r8_pair(d, dst_stride, v);
                    d = d.add(2 * dst_stride);
                }
            }
            dx0 += 8;
        }
        if dx0 < src_h {
            scalar_tile(src, src_h, src_stride, dst_stride, dst_band, start, dy0, 8, dx0, src_h - dx0);
            scalar_tile(src, src_h, src_stride, dst_stride, dst_band, start, dy0 + 8, 8, dx0, src_h - dx0);
        }
        dy0 += 16;
    }

    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let mut dx0 = 0usize;
        if tile_h == 8 {
            while dx0 < full_cols {
                let sy_bot = src_h - 1 - dx0;
                // SAFETY: `sy_bot >= 7`, `dy0 + 8 <= src_w`, and `dx0 + 8 <= src_h`.
                unsafe {
                    let base = src.as_ptr().add(sy_bot * src_stride + dy0);
                    let r = [
                        _mm_loadl_epi64(base.cast()),
                        _mm_loadl_epi64(base.sub(src_stride).cast()),
                        _mm_loadl_epi64(base.sub(2 * src_stride).cast()),
                        _mm_loadl_epi64(base.sub(3 * src_stride).cast()),
                        _mm_loadl_epi64(base.sub(4 * src_stride).cast()),
                        _mm_loadl_epi64(base.sub(5 * src_stride).cast()),
                        _mm_loadl_epi64(base.sub(6 * src_stride).cast()),
                        _mm_loadl_epi64(base.sub(7 * src_stride).cast()),
                    ];
                    let c = transpose_r8_8x8(r);
                    let mut d = dst_band
                        .as_mut_ptr()
                        .add((dy0 - start) * dst_stride + dx0);
                    for v in c {
                        store_r8_pair(d, dst_stride, v);
                        d = d.add(2 * dst_stride);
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
    let _ = src_w;
}

/// # Safety
/// Same bounds and SSE2 invariants as [`rotate90_cw_r8_band_sse2`].
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate270_ccw_r8_band_sse2(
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

    while dy0 + 16 <= end {
        let sx_lo = src_w - (dy0 + 16);
        let mut dx0 = 0usize;
        while dx0 < full_cols {
            // SAFETY: `dx0 + 8 <= src_h` and `sx_lo + 16 <= src_w`.
            unsafe {
                let r = load_128_8_ccw(src, src_stride, dx0, sx_lo);
                let c = transpose_r8_16x8(r);
                let mut d = dst_band
                    .as_mut_ptr()
                    .add((dy0 - start) * dst_stride + dx0);
                for &v in c.iter().rev() {
                    store_r8_pair_rev(d, dst_stride, v);
                    d = d.add(2 * dst_stride);
                }
            }
            dx0 += 8;
        }
        if dx0 < src_h {
            let sx_lo_0 = src_w - (dy0 + 8);
            let sx_lo_1 = src_w - (dy0 + 16);
            scalar_tile(src, src_stride, dst_stride, sx_lo_0, dst_band, start, dy0, 8, dx0, src_h - dx0);
            scalar_tile(src, src_stride, dst_stride, sx_lo_1, dst_band, start, dy0 + 8, 8, dx0, src_h - dx0);
        }
        dy0 += 16;
    }

    while dy0 < end {
        let tile_h = (end - dy0).min(8);
        let sx_lo = src_w - (dy0 + tile_h);
        let mut dx0 = 0usize;
        if tile_h == 8 {
            while dx0 < full_cols {
                // SAFETY: `dx0 + 8 <= src_h` and `sx_lo + 8 <= src_w`.
                unsafe {
                    let base = src.as_ptr().add(dx0 * src_stride + sx_lo);
                    let r = [
                        _mm_loadl_epi64(base.cast()),
                        _mm_loadl_epi64(base.add(src_stride).cast()),
                        _mm_loadl_epi64(base.add(2 * src_stride).cast()),
                        _mm_loadl_epi64(base.add(3 * src_stride).cast()),
                        _mm_loadl_epi64(base.add(4 * src_stride).cast()),
                        _mm_loadl_epi64(base.add(5 * src_stride).cast()),
                        _mm_loadl_epi64(base.add(6 * src_stride).cast()),
                        _mm_loadl_epi64(base.add(7 * src_stride).cast()),
                    ];
                    let c = transpose_r8_8x8(r);
                    let mut d = dst_band
                        .as_mut_ptr()
                        .add((dy0 - start) * dst_stride + dx0);
                    for &v in c.iter().rev() {
                        store_r8_pair_rev(d, dst_stride, v);
                        d = d.add(2 * dst_stride);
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
/// SSE2 must be available; `src` holds `src_h` rows of `src_w * 2` bytes at `src_stride`,
/// and `dst_band` holds `y_range.len()` rows of `src_h * 2` bytes at `dst_stride`.
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate90_cw_rgb565_band_sse2(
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
                // SAFETY: `sy_bot >= 7`, 16 bytes at `dy0 * 2`, and 16 writable bytes at `dx0 * 2`.
                unsafe {
                    let r = load_128_8_cw(src, src_stride, sy_bot, dy0 * 2);
                    let d_rows = transpose_u16_8x8(r);
                    let mut d = dst_band
                        .as_mut_ptr()
                        .add((dy0 - start) * dst_stride + dx0 * 2);
                    for v in d_rows {
                        _mm_storeu_si128(d.cast(), v);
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
/// Same bounds and SSE2 invariants as [`rotate90_cw_rgb565_band_sse2`].
#[target_feature(enable = "sse2")]
#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn rotate270_ccw_rgb565_band_sse2(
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
                // SAFETY: `dx0 + 8 <= src_h`, 16 bytes at `sx_lo * 2`, and 16 writable bytes at `dx0 * 2`.
                unsafe {
                    let r = load_128_8_ccw(src, src_stride, dx0, sx_lo * 2);
                    let d_rows = transpose_u16_8x8(r);
                    let mut d = dst_band
                        .as_mut_ptr()
                        .add((dy0 - start) * dst_stride + dx0 * 2);
                    for &v in d_rows.iter().rev() {
                        _mm_storeu_si128(d.cast(), v);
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

const REV16_U8: [u8; 32] = [
    15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
    15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
];

const REV16_U16: [u8; 32] = [
    14, 15, 12, 13, 10, 11, 8, 9, 6, 7, 4, 5, 2, 3, 0, 1,
    14, 15, 12, 13, 10, 11, 8, 9, 6, 7, 4, 5, 2, 3, 0, 1,
];

/// # Safety
/// AVX2 must be available; `src` and `dst` hold at least `width` bytes. Returns bytes flipped.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn flip_h_r8_avx2(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 32;
    if blocks == 0 {
        return 0;
    }
    // SAFETY: AVX2 load/store/permute across `blocks` 32-byte chunks inside `[..width]`.
    unsafe {
        let mask = _mm256_loadu_si256(REV16_U8.as_ptr().cast());
        let mut s_ptr = src.as_ptr().add(width);
        let mut d_ptr = dst.as_mut_ptr();
        for _ in 0..blocks {
            s_ptr = s_ptr.sub(32);
            let v = _mm256_loadu_si256(s_ptr.cast());
            let shuf = _mm256_shuffle_epi8(v, mask);
            let swapped = _mm256_permute2x128_si256::<0x01>(shuf, shuf);
            _mm256_storeu_si256(d_ptr.cast(), swapped);
            d_ptr = d_ptr.add(32);
        }
    }
    blocks * 32
}

/// # Safety
/// AVX2 must be available; `src` and `dst` hold at least `width * 2` bytes. Returns pixels flipped.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn flip_h_rgb565_avx2(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let blocks = width / 16;
    if blocks == 0 {
        return 0;
    }
    // SAFETY: AVX2 load/store/permute across `blocks` 32-byte (16-pixel) chunks inside `[..width * 2]`.
    unsafe {
        let mask = _mm256_loadu_si256(REV16_U16.as_ptr().cast());
        let mut s_ptr = src.as_ptr().add(width * 2);
        let mut d_ptr = dst.as_mut_ptr();
        for _ in 0..blocks {
            s_ptr = s_ptr.sub(32);
            let v = _mm256_loadu_si256(s_ptr.cast());
            let shuf = _mm256_shuffle_epi8(v, mask);
            let swapped = _mm256_permute2x128_si256::<0x01>(shuf, shuf);
            _mm256_storeu_si256(d_ptr.cast(), swapped);
            d_ptr = d_ptr.add(32);
        }
    }
    blocks * 16
}
