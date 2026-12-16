//! AVX2 rows for YUV to RGB24: 16 pixels a step, in the scalar kernel's own 32-bit sums.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use super::jfif::{bytes, pair, words};
use crate::YuvMatrix;

/// `SPREAD[o][c]`: the shuffle that puts channel `c` of 16 pixels where it goes in the `o`th 16
/// bytes of their RGB24.
const SPREAD: [[[u8; 16]; 3]; 3] = {
    let mut spread = [[[0x80; 16]; 3]; 3];
    let mut i = 0;
    while i < 48 {
        spread[i / 16][i % 3][i % 16] = (i / 3) as u8;
        i += 1;
    }
    spread
};

/// What one matrix needs, once a row.
struct Factors {
    black: __m128i,
    luma: __m256i,
    /// Of (U, V), for red, green and blue.
    chroma: [__m256i; 3],
}

impl Factors {
    #[inline]
    #[target_feature(enable = "avx2")]
    fn of(m: &YuvMatrix) -> Self {
        let [rv, gu, gv, bu] = [m.r_v, m.g_u, m.g_v, m.b_u].map(u16::cast_signed);
        Self {
            black: _mm_set1_epi8(m.y_offset.cast_signed()),
            // Each luma word is beside a 1, so the sum takes the rounding with it.
            luma: pair(m.y_scale.cast_signed(), 128),
            chroma: [pair(0, rv), pair(-gu, -gv), pair(bu, 0)],
        }
    }
}

/// Writes 16 pixels at `dst`, from 16 lumas and 8 (U, V) pairs.
///
/// # Safety
/// `dst` takes 48 bytes.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn step(y: __m128i, uv: __m128i, dst: *mut u8, f: &Factors) {
    let one = _mm256_set1_epi16(1);
    let y = _mm256_cvtepu8_epi16(_mm_subs_epu8(y, f.black));
    let lo = _mm256_madd_epi16(_mm256_unpacklo_epi16(y, one), f.luma);
    let hi = _mm256_madd_epi16(_mm256_unpackhi_epi16(y, one), f.luma);
    let uv = _mm256_sub_epi16(_mm256_cvtepu8_epi16(uv), _mm256_set1_epi16(128));
    let channel = |factors: __m256i| {
        let c = _mm256_madd_epi16(uv, factors);
        // Each pair's under its two pixels, in the words' lane order.
        bytes(words::<8>(
            _mm256_add_epi32(lo, _mm256_unpacklo_epi32(c, c)),
            _mm256_add_epi32(hi, _mm256_unpackhi_epi32(c, c)),
        ))
    };
    let rgb = f.chroma.map(channel);
    for (o, masks) in SPREAD.iter().enumerate() {
        // SAFETY: a 16-byte array loaded, and 16 of `dst`'s 48 bytes stored.
        unsafe {
            let put =
                |c: usize| _mm_shuffle_epi8(rgb[c], _mm_loadu_si128(masks[c].as_ptr().cast()));
            let v = _mm_or_si128(_mm_or_si128(put(0), put(1)), put(2));
            _mm_storeu_si128(dst.add(16 * o).cast(), v);
        }
    }
}

/// # Safety
/// AVX2 must be available; the rows hold `width` pixels.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn nv12_rgb_avx2(
    y: &[u8],
    uv: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 16 bytes of `y` and of `uv`, 48 of `dst`.
        unsafe {
            let luma = _mm_loadu_si128(y.as_ptr().add(16 * i).cast());
            let chroma = _mm_loadu_si128(uv.as_ptr().add(16 * i).cast());
            step(luma, chroma, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// # Safety
/// AVX2 must be available; the rows hold `width` pixels.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn i420_rgb_avx2(
    y: &[u8],
    u: &[u8],
    v: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 16 bytes of `y`, 8 of `u` and `v`, 48 of `dst`.
        unsafe {
            let luma = _mm_loadu_si128(y.as_ptr().add(16 * i).cast());
            let half = |row: &[u8]| _mm_loadl_epi64(row.as_ptr().add(8 * i).cast());
            let chroma = _mm_unpacklo_epi8(half(u), half(v));
            step(luma, chroma, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// # Safety
/// AVX2 must be available; the rows hold `width` pixels.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn yuyv_rgb_avx2(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    let even = _mm_set1_epi16(0xFF);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 32 bytes of `src`, 48 of `dst`.
        unsafe {
            let a = _mm_loadu_si128(src.as_ptr().add(32 * i).cast());
            let b = _mm_loadu_si128(src.as_ptr().add(32 * i + 16).cast());
            let luma = _mm_packus_epi16(_mm_and_si128(a, even), _mm_and_si128(b, even));
            let chroma = _mm_packus_epi16(_mm_srli_epi16::<8>(a), _mm_srli_epi16::<8>(b));
            step(luma, chroma, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// The bytes of each pair, swapped.
#[inline]
#[target_feature(enable = "avx2")]
fn swapped(v: __m128i) -> __m128i {
    _mm_or_si128(_mm_slli_epi16::<8>(v), _mm_srli_epi16::<8>(v))
}

/// # Safety
/// AVX2 must be available; the rows hold `width` pixels.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn nv21_rgb_avx2(
    y: &[u8],
    vu: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 16 bytes of `y` and of `vu`, 48 of `dst`.
        unsafe {
            let luma = _mm_loadu_si128(y.as_ptr().add(16 * i).cast());
            let chroma = _mm_loadu_si128(vu.as_ptr().add(16 * i).cast());
            step(luma, swapped(chroma), dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// # Safety
/// AVX2 must be available; the rows hold `width` pixels.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn yvyu_rgb_avx2(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    let even = _mm_set1_epi16(0xFF);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 32 bytes of `src`, 48 of `dst`.
        unsafe {
            let a = _mm_loadu_si128(src.as_ptr().add(32 * i).cast());
            let b = _mm_loadu_si128(src.as_ptr().add(32 * i + 16).cast());
            let luma = _mm_packus_epi16(_mm_and_si128(a, even), _mm_and_si128(b, even));
            let chroma = _mm_packus_epi16(_mm_srli_epi16::<8>(a), _mm_srli_epi16::<8>(b));
            step(luma, swapped(chroma), dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}
