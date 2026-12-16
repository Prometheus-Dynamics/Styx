//! AVX2 rows for [`crate::jfif`]: 16 samples a step, in 32-bit sums.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use crate::jfif::JfifMatrix;

/// Two factors as `pmaddwd` takes them: `a` for the even words, `b` for the odd.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn pair(a: i16, b: i16) -> __m256i {
    _mm256_unpacklo_epi16(_mm256_set1_epi16(a), _mm256_set1_epi16(b))
}

/// The eight 32-bit sums of each, shifted right by `SHIFT`, as 16 words in the lane order of
/// [`bytes`].
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn words<const SHIFT: i32>(lo: __m256i, hi: __m256i) -> __m256i {
    _mm256_packs_epi32(
        _mm256_srai_epi32::<SHIFT>(lo),
        _mm256_srai_epi32::<SHIFT>(hi),
    )
}

/// 16 words, clamped to bytes.
#[inline]
#[target_feature(enable = "avx2")]
pub(super) fn bytes(v: __m256i) -> __m128i {
    let v = _mm256_packus_epi16(v, v);
    _mm256_castsi256_si128(_mm256_permute4x64_epi64::<0b1000>(v))
}

/// # Safety
/// AVX2 must be available; `src` and `dst` hold the same number of samples; `cb` and `cr` hold a
/// sample for each two of `src`, or the matrix takes no chroma into luma.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn luma_into_avx2(
    src: &[u8],
    dst: &mut [u8],
    cb: &[u8],
    cr: &[u8],
    m: &JfifMatrix,
) -> usize {
    let [k, ku, kv] = m.y;
    let (black, one) = (_mm256_set1_epi16(i16::from(m.offset)), _mm256_set1_epi16(1));
    let scale = pair(k, 1 << 13);
    let steps = src.len() / 16;
    if m.luma_needs_chroma() {
        let (mid, chroma) = (_mm_set1_epi16(128), pair(ku, kv));
        for i in 0..steps {
            // SAFETY: 16 bytes at `16 i` of `src`/`dst`, and 8 at `8 i` of each chroma row.
            unsafe {
                let v = _mm256_sub_epi16(
                    _mm256_cvtepu8_epi16(_mm_loadu_si128(src.as_ptr().add(16 * i).cast())),
                    black,
                );
                let mut lo = _mm256_madd_epi16(_mm256_unpacklo_epi16(v, one), scale);
                let mut hi = _mm256_madd_epi16(_mm256_unpackhi_epi16(v, one), scale);
                let half = |row: &[u8]| {
                    let v = _mm_loadl_epi64(row.as_ptr().add(8 * i).cast());
                    _mm_sub_epi16(_mm_cvtepu8_epi16(v), mid)
                };
                let (u, v) = (half(cb), half(cr));
                let pairs = _mm256_set_m128i(_mm_unpackhi_epi16(u, v), _mm_unpacklo_epi16(u, v));
                let sum = _mm256_madd_epi16(pairs, chroma);
                lo = _mm256_add_epi32(lo, _mm256_unpacklo_epi32(sum, sum));
                hi = _mm256_add_epi32(hi, _mm256_unpackhi_epi32(sum, sum));
                _mm_storeu_si128(
                    dst.as_mut_ptr().add(16 * i).cast(),
                    bytes(words::<14>(lo, hi)),
                );
            }
        }
    } else {
        for i in 0..steps {
            // SAFETY: 16 bytes at `16 i` of `src`/`dst`.
            unsafe {
                let v = _mm256_sub_epi16(
                    _mm256_cvtepu8_epi16(_mm_loadu_si128(src.as_ptr().add(16 * i).cast())),
                    black,
                );
                let lo = _mm256_madd_epi16(_mm256_unpacklo_epi16(v, one), scale);
                let hi = _mm256_madd_epi16(_mm256_unpackhi_epi16(v, one), scale);
                _mm_storeu_si128(
                    dst.as_mut_ptr().add(16 * i).cast(),
                    bytes(words::<14>(lo, hi)),
                );
            }
        }
    }
    steps * 16
}

/// # Safety
/// AVX2 must be available; `cb` and `cr` hold a sample for each two of `y`, or the matrix takes
/// no chroma into luma.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn luma_avx2(y: &mut [u8], cb: &[u8], cr: &[u8], m: &JfifMatrix) -> usize {
    let [k, ku, kv] = m.y;
    let (black, one) = (_mm256_set1_epi16(i16::from(m.offset)), _mm256_set1_epi16(1));
    // Each luma word is beside a 1, so the sum takes the rounding with it.
    let scale = pair(k, 1 << 13);
    let steps = y.len() / 16;
    if m.luma_needs_chroma() {
        let (mid, chroma) = (_mm_set1_epi16(128), pair(ku, kv));
        for i in 0..steps {
            // SAFETY: 16 bytes at `16 i` of `y`, and 8 at `8 i` of each chroma row.
            unsafe {
                let at = y.as_mut_ptr().add(16 * i);
                let v = _mm256_sub_epi16(_mm256_cvtepu8_epi16(_mm_loadu_si128(at.cast())), black);
                let mut lo = _mm256_madd_epi16(_mm256_unpacklo_epi16(v, one), scale);
                let mut hi = _mm256_madd_epi16(_mm256_unpackhi_epi16(v, one), scale);
                let half = |row: &[u8]| {
                    let v = _mm_loadl_epi64(row.as_ptr().add(8 * i).cast());
                    _mm_sub_epi16(_mm_cvtepu8_epi16(v), mid)
                };
                let (u, v) = (half(cb), half(cr));
                let pairs = _mm256_set_m128i(_mm_unpackhi_epi16(u, v), _mm_unpacklo_epi16(u, v));
                let sum = _mm256_madd_epi16(pairs, chroma);
                // Each chroma sample under its two luma ones, in the words' lane order.
                lo = _mm256_add_epi32(lo, _mm256_unpacklo_epi32(sum, sum));
                hi = _mm256_add_epi32(hi, _mm256_unpackhi_epi32(sum, sum));
                _mm_storeu_si128(at.cast(), bytes(words::<14>(lo, hi)));
            }
        }
    } else {
        for i in 0..steps {
            // SAFETY: 16 bytes at `16 i` of `y`.
            unsafe {
                let at = y.as_mut_ptr().add(16 * i);
                let v = _mm256_sub_epi16(_mm256_cvtepu8_epi16(_mm_loadu_si128(at.cast())), black);
                let lo = _mm256_madd_epi16(_mm256_unpacklo_epi16(v, one), scale);
                let hi = _mm256_madd_epi16(_mm256_unpackhi_epi16(v, one), scale);
                _mm_storeu_si128(at.cast(), bytes(words::<14>(lo, hi)));
            }
        }
    }
    steps * 16
}

/// # Safety
/// AVX2 must be available; all four slices hold at least `u_src.len()` samples.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn chroma_into_avx2(
    u_src: &[u8],
    v_src: &[u8],
    cb_dst: &mut [u8],
    cr_dst: &mut [u8],
    m: &JfifMatrix,
) -> usize {
    let mid = _mm256_set1_epi16(128);
    let half = _mm256_set1_epi32(1 << 13);
    let (to_cb, to_cr) = (pair(m.cb[0], m.cb[1]), pair(m.cr[0], m.cr[1]));
    let steps = u_src.len() / 16;
    for i in 0..steps {
        // SAFETY: 16 bytes at `16 i` of each row.
        unsafe {
            let load = |p: *const u8| {
                _mm256_sub_epi16(_mm256_cvtepu8_epi16(_mm_loadu_si128(p.cast())), mid)
            };
            let (u, v) = (
                load(u_src.as_ptr().add(16 * i)),
                load(v_src.as_ptr().add(16 * i)),
            );
            let (lo, hi) = (_mm256_unpacklo_epi16(u, v), _mm256_unpackhi_epi16(u, v));
            let to = |k: __m256i| {
                let sum = |p: __m256i| _mm256_add_epi32(_mm256_madd_epi16(p, k), half);
                bytes(_mm256_add_epi16(words::<14>(sum(lo), sum(hi)), mid))
            };
            _mm_storeu_si128(cb_dst.as_mut_ptr().add(16 * i).cast(), to(to_cb));
            _mm_storeu_si128(cr_dst.as_mut_ptr().add(16 * i).cast(), to(to_cr));
        }
    }
    steps * 16
}

/// # Safety
/// AVX2 must be available; `cr` holds as many samples as `cb`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn chroma_avx2(cb: &mut [u8], cr: &mut [u8], m: &JfifMatrix) -> usize {
    let mid = _mm256_set1_epi16(128);
    let half = _mm256_set1_epi32(1 << 13);
    let (to_cb, to_cr) = (pair(m.cb[0], m.cb[1]), pair(m.cr[0], m.cr[1]));
    let steps = cb.len() / 16;
    for i in 0..steps {
        // SAFETY: 16 bytes at `16 i` of each row.
        unsafe {
            let (pu, pv) = (cb.as_mut_ptr().add(16 * i), cr.as_mut_ptr().add(16 * i));
            let load =
                |p: *mut u8| _mm256_sub_epi16(_mm256_cvtepu8_epi16(_mm_loadu_si128(p.cast())), mid);
            let (u, v) = (load(pu), load(pv));
            let (lo, hi) = (_mm256_unpacklo_epi16(u, v), _mm256_unpackhi_epi16(u, v));
            let to = |k: __m256i| {
                let sum = |p: __m256i| _mm256_add_epi32(_mm256_madd_epi16(p, k), half);
                bytes(_mm256_add_epi16(words::<14>(sum(lo), sum(hi)), mid))
            };
            _mm_storeu_si128(pu.cast(), to(to_cb));
            _mm_storeu_si128(pv.cast(), to(to_cr));
        }
    }
    steps * 16
}
