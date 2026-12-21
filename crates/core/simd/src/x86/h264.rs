//! x86 SSE2 / AVX2 leaves for the H.264 encoder kernels (`crate::h264`).
//!
//! Every kernel produces bit-for-bit identical output to its scalar oracle.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use crate::h264::{LEVEL_MAX, Quant4};

/// Sum of absolute differences of two 16x16 blocks.
///
/// # Safety
/// SSE2 must be available; `a` and `b` must each hold at least `15 * stride + 16` readable bytes.
#[target_feature(enable = "sse2")]
pub(crate) unsafe fn sad16_sse2(a: &[u8], a_stride: usize, b: &[u8], b_stride: usize) -> u32 {
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    let mut acc0 = _mm_setzero_si128();
    let mut acc1 = _mm_setzero_si128();
    for _ in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            acc0 = _mm_add_epi64(
                acc0,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = _mm_add_epi64(
                acc1,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc0 = _mm_add_epi64(
                acc0,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = _mm_add_epi64(
                acc1,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
        }
    }
    let acc = _mm_add_epi64(acc0, acc1);
    let hi = _mm_unpackhi_epi64(acc, acc);
    _mm_cvtsi128_si32(_mm_add_epi64(acc, hi)) as u32
}

/// Early-exit 16x16 SAD: checks `acc >= limit` after rows 4, 8, and 12.
///
/// # Safety
/// SSE2 must be available; `a` and `b` must each hold at least `15 * stride + 16` readable bytes.
#[target_feature(enable = "sse2")]
pub(crate) unsafe fn sad16_limit_sse2(
    mut ap: *const u8,
    a_stride: usize,
    mut bp: *const u8,
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut acc0 = _mm_setzero_si128();
    let mut acc1 = _mm_setzero_si128();
    for step in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            acc0 = _mm_add_epi64(
                acc0,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = _mm_add_epi64(
                acc1,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc0 = _mm_add_epi64(
                acc0,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            acc1 = _mm_add_epi64(
                acc1,
                _mm_sad_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast())),
            );
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
        }
        if step < 3 {
            let acc = _mm_add_epi64(acc0, acc1);
            let hi = _mm_unpackhi_epi64(acc, acc);
            let s = _mm_cvtsi128_si32(_mm_add_epi64(acc, hi)) as u32;
            if s >= limit {
                return s;
            }
        }
    }
    let acc = _mm_add_epi64(acc0, acc1);
    let hi = _mm_unpackhi_epi64(acc, acc);
    _mm_cvtsi128_si32(_mm_add_epi64(acc, hi)) as u32
}

/// Early-exit 16x16 SAD using AVX2 `vpsadbw` (2 rows per instruction).
///
/// # Safety
/// AVX2 must be available; `a` and `b` must each hold at least `15 * stride + 16` readable bytes.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn sad16_limit_avx2(
    mut ap: *const u8,
    a_stride: usize,
    mut bp: *const u8,
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut acc = _mm256_setzero_si256();
    let a2 = a_stride * 2;
    let b2 = b_stride * 2;
    for step in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            let av0 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(ap.cast())),
                _mm_loadu_si128(ap.add(a_stride).cast()),
            );
            let bv0 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(bp.cast())),
                _mm_loadu_si128(bp.add(b_stride).cast()),
            );
            acc = _mm256_add_epi64(acc, _mm256_sad_epu8(av0, bv0));
            ap = ap.add(a2);
            bp = bp.add(b2);

            let av1 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(ap.cast())),
                _mm_loadu_si128(ap.add(a_stride).cast()),
            );
            let bv1 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(bp.cast())),
                _mm_loadu_si128(bp.add(b_stride).cast()),
            );
            acc = _mm256_add_epi64(acc, _mm256_sad_epu8(av1, bv1));
            ap = ap.add(a2);
            bp = bp.add(b2);
        }
        if step < 3 {
            let h = _mm_add_epi64(
                _mm256_castsi256_si128(acc),
                _mm256_extracti128_si256::<1>(acc),
            );
            let s = _mm_cvtsi128_si32(_mm_add_epi64(h, _mm_unpackhi_epi64(h, h))) as u32;
            if s >= limit {
                return s;
            }
        }
    }
    let h = _mm_add_epi64(
        _mm256_castsi256_si128(acc),
        _mm256_extracti128_si256::<1>(acc),
    );
    _mm_cvtsi128_si32(_mm_add_epi64(h, _mm_unpackhi_epi64(h, h))) as u32
}

/// Rounded-up mean `(a + b + 1) >> 1` of two 16x16 blocks into `out`.
///
/// # Safety
/// SSE2 must be available; `a` and `b` must each hold at least `15 * stride + 16` readable bytes.
#[target_feature(enable = "sse2")]
pub(crate) unsafe fn avg16_sse2(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    out: &mut [u8; 256],
) {
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    let mut op = out.as_mut_ptr();
    for _ in 0..16 {
        // SAFETY: caller verified 16 readable bytes per row in `a`/`b`; `out` is 256 bytes.
        unsafe {
            let va = _mm_loadu_si128(ap.cast());
            let vb = _mm_loadu_si128(bp.cast());
            _mm_storeu_si128(op.cast(), _mm_avg_epu8(va, vb));
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
            op = op.add(16);
        }
    }
}

/// Fused SAD of `src` against the rounded-up mean `(a + b + 1) >> 1` of two 16x16 blocks.
///
/// # Safety
/// SSE2 must be available; `src`, `a`, and `b` must each hold at least `15 * stride + 16`
/// readable bytes.
#[target_feature(enable = "sse2")]
pub(crate) unsafe fn sad_avg16_sse2(
    src: &[u8],
    src_stride: usize,
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
) -> u32 {
    let mut sp = src.as_ptr();
    let mut ap = a.as_ptr();
    let mut bp = b.as_ptr();
    let mut acc0 = _mm_setzero_si128();
    let mut acc1 = _mm_setzero_si128();
    for _ in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            let s0 = _mm_loadu_si128(sp.cast());
            let avg0 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc0 = _mm_add_epi64(acc0, _mm_sad_epu8(s0, avg0));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);

            let s1 = _mm_loadu_si128(sp.cast());
            let avg1 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc1 = _mm_add_epi64(acc1, _mm_sad_epu8(s1, avg1));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);

            let s2 = _mm_loadu_si128(sp.cast());
            let avg2 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc0 = _mm_add_epi64(acc0, _mm_sad_epu8(s2, avg2));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);

            let s3 = _mm_loadu_si128(sp.cast());
            let avg3 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc1 = _mm_add_epi64(acc1, _mm_sad_epu8(s3, avg3));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
        }
    }
    let acc = _mm_add_epi64(acc0, acc1);
    let hi = _mm_unpackhi_epi64(acc, acc);
    _mm_cvtsi128_si32(_mm_add_epi64(acc, hi)) as u32
}

/// Early-exit fused SAD of `src` against `(a + b + 1) >> 1`: checks `acc >= limit` after rows 4, 8, and 12.
///
/// # Safety
/// SSE2 must be available; `src`, `a`, and `b` must each hold at least `15 * stride + 16`
/// readable bytes.
#[target_feature(enable = "sse2")]
pub(crate) unsafe fn sad_avg16_limit_sse2(
    mut sp: *const u8,
    src_stride: usize,
    mut ap: *const u8,
    a_stride: usize,
    mut bp: *const u8,
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut acc0 = _mm_setzero_si128();
    let mut acc1 = _mm_setzero_si128();
    for step in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            let s0 = _mm_loadu_si128(sp.cast());
            let avg0 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc0 = _mm_add_epi64(acc0, _mm_sad_epu8(s0, avg0));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);

            let s1 = _mm_loadu_si128(sp.cast());
            let avg1 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc1 = _mm_add_epi64(acc1, _mm_sad_epu8(s1, avg1));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);

            let s2 = _mm_loadu_si128(sp.cast());
            let avg2 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc0 = _mm_add_epi64(acc0, _mm_sad_epu8(s2, avg2));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);

            let s3 = _mm_loadu_si128(sp.cast());
            let avg3 = _mm_avg_epu8(_mm_loadu_si128(ap.cast()), _mm_loadu_si128(bp.cast()));
            acc1 = _mm_add_epi64(acc1, _mm_sad_epu8(s3, avg3));
            sp = sp.add(src_stride);
            ap = ap.add(a_stride);
            bp = bp.add(b_stride);
        }
        if step < 3 {
            let acc = _mm_add_epi64(acc0, acc1);
            let hi = _mm_unpackhi_epi64(acc, acc);
            let s = _mm_cvtsi128_si32(_mm_add_epi64(acc, hi)) as u32;
            if s >= limit {
                return s;
            }
        }
    }
    let acc = _mm_add_epi64(acc0, acc1);
    let hi = _mm_unpackhi_epi64(acc, acc);
    _mm_cvtsi128_si32(_mm_add_epi64(acc, hi)) as u32
}

/// Early-exit fused SAD of `src` against `(a + b + 1) >> 1` using AVX2 `vpavgb`/`vpsadbw`
/// (2 rows per instruction).
///
/// # Safety
/// AVX2 must be available; `src`, `a`, and `b` must each hold at least `15 * stride + 16`
/// readable bytes.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn sad_avg16_limit_avx2(
    mut sp: *const u8,
    src_stride: usize,
    mut ap: *const u8,
    a_stride: usize,
    mut bp: *const u8,
    b_stride: usize,
    limit: u32,
) -> u32 {
    let mut acc = _mm256_setzero_si256();
    let s2 = src_stride * 2;
    let a2 = a_stride * 2;
    let b2 = b_stride * 2;
    for step in 0..4 {
        // SAFETY: caller verified 16 readable bytes in each of the 16 rows.
        unsafe {
            let sv0 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(sp.cast())),
                _mm_loadu_si128(sp.add(src_stride).cast()),
            );
            let av0 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(ap.cast())),
                _mm_loadu_si128(ap.add(a_stride).cast()),
            );
            let bv0 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(bp.cast())),
                _mm_loadu_si128(bp.add(b_stride).cast()),
            );
            acc = _mm256_add_epi64(acc, _mm256_sad_epu8(sv0, _mm256_avg_epu8(av0, bv0)));
            sp = sp.add(s2);
            ap = ap.add(a2);
            bp = bp.add(b2);

            let sv1 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(sp.cast())),
                _mm_loadu_si128(sp.add(src_stride).cast()),
            );
            let av1 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(ap.cast())),
                _mm_loadu_si128(ap.add(a_stride).cast()),
            );
            let bv1 = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(bp.cast())),
                _mm_loadu_si128(bp.add(b_stride).cast()),
            );
            acc = _mm256_add_epi64(acc, _mm256_sad_epu8(sv1, _mm256_avg_epu8(av1, bv1)));
            sp = sp.add(s2);
            ap = ap.add(a2);
            bp = bp.add(b2);
        }
        if step < 3 {
            let h = _mm_add_epi64(
                _mm256_castsi256_si128(acc),
                _mm256_extracti128_si256::<1>(acc),
            );
            let s = _mm_cvtsi128_si32(_mm_add_epi64(h, _mm_unpackhi_epi64(h, h))) as u32;
            if s >= limit {
                return s;
            }
        }
    }
    let h = _mm_add_epi64(
        _mm256_castsi256_si128(acc),
        _mm256_extracti128_si256::<1>(acc),
    );
    _mm_cvtsi128_si32(_mm_add_epi64(h, _mm_unpackhi_epi64(h, h))) as u32
}

/// Horizontal six-tap filter `p0 + p5 - 5*(p1 + p4) + 20*(p2 + p3)` on 16 bytes at a time
/// using SSSE3/AVX2 `pmaddubsw` (zero `cvtepu8` widening).
///
/// # Safety
/// AVX2 must be available; `src.len() >= sums.len() + 5` and `half.len() >= sums.len()`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn hpel_h_avx2(src: &[u8], sums: &mut [i16], half: &mut [u8]) -> usize {
    let n = sums.len();
    let n16 = n / 16;
    let c16 = _mm256_set1_epi16(16);
    let k01 = _mm_set1_epi16(((-5i8) as u8 as i16) << 8 | 1);
    let k23 = _mm_set1_epi16((20i16 << 8) | 20);
    let k45 = _mm_set1_epi16((1i16 << 8) | ((-5i8) as u8 as i16));
    let sp = src.as_ptr();
    let sum_p = sums.as_mut_ptr();
    let half_p = half.as_mut_ptr();
    for i in 0..n16 {
        let x = i * 16;
        // SAFETY: `x + 16 <= n` and `src.len() >= n + 5`, so `x + 21 <= src.len()`.
        // `lo` covers `[x..x+16)`, `tail` covers `[x+16..x+21)` in its low 5 bytes.
        unsafe {
            let lo = _mm_loadu_si128(sp.add(x).cast());
            let tail = _mm_srli_si128::<3>(_mm_loadl_epi64(sp.add(x + 13).cast()));
            let e01 = lo;
            let e23 = _mm_alignr_epi8::<2>(tail, lo);
            let e45 = _mm_alignr_epi8::<4>(tail, lo);
            let o01 = _mm_alignr_epi8::<1>(tail, lo);
            let o23 = _mm_alignr_epi8::<3>(tail, lo);
            let o45 = _mm_alignr_epi8::<5>(tail, lo);
            let even = _mm_add_epi16(
                _mm_add_epi16(_mm_maddubs_epi16(e01, k01), _mm_maddubs_epi16(e23, k23)),
                _mm_maddubs_epi16(e45, k45),
            );
            let odd = _mm_add_epi16(
                _mm_add_epi16(_mm_maddubs_epi16(o01, k01), _mm_maddubs_epi16(o23, k23)),
                _mm_maddubs_epi16(o45, k45),
            );
            let v = _mm256_set_m128i(
                _mm_unpackhi_epi16(even, odd),
                _mm_unpacklo_epi16(even, odd),
            );
            _mm256_storeu_si256(sum_p.add(x).cast(), v);
            let h = _mm256_srai_epi16::<5>(_mm256_add_epi16(v, c16));
            let packed = _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi16(h, h));
            _mm_storeu_si128(half_p.add(x).cast(), _mm256_castsi256_si128(packed));
        }
    }
    n16 * 16
}

/// Vertical six-tap filter across 6 byte rows, 32 bytes at a time using 256-bit AVX2 `vpmaddubsw`
/// (with a 16-byte tail).
///
/// # Safety
/// AVX2 must be available; each row must hold at least `out.len()` readable bytes.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn hpel_v_avx2(rows: [&[u8]; 6], out: &mut [u8]) -> usize {
    let n = out.len();
    let c16_256 = _mm256_set1_epi16(16);
    let k05_256 = _mm256_set1_epi16((1i16 << 8) | 1);
    let k14_256 = _mm256_set1_epi16(((-5i8) as u8 as i16) << 8 | ((-5i8) as u8 as i16));
    let k23_256 = _mm256_set1_epi16((20i16 << 8) | 20);
    let op = out.as_mut_ptr();
    let r0 = rows[0].as_ptr();
    let r1 = rows[1].as_ptr();
    let r2 = rows[2].as_ptr();
    let r3 = rows[3].as_ptr();
    let r4 = rows[4].as_ptr();
    let r5 = rows[5].as_ptr();
    let mut x = 0usize;
    while x + 32 <= n {
        // SAFETY: `x + 32 <= n` and all rows have length `>= n`.
        unsafe {
            let p0 = _mm256_loadu_si256(r0.add(x).cast());
            let p1 = _mm256_loadu_si256(r1.add(x).cast());
            let p2 = _mm256_loadu_si256(r2.add(x).cast());
            let p3 = _mm256_loadu_si256(r3.add(x).cast());
            let p4 = _mm256_loadu_si256(r4.add(x).cast());
            let p5 = _mm256_loadu_si256(r5.add(x).cast());
            let lo = _mm256_add_epi16(
                _mm256_add_epi16(
                    _mm256_maddubs_epi16(_mm256_unpacklo_epi8(p0, p5), k05_256),
                    _mm256_maddubs_epi16(_mm256_unpacklo_epi8(p1, p4), k14_256),
                ),
                _mm256_maddubs_epi16(_mm256_unpacklo_epi8(p2, p3), k23_256),
            );
            let hi = _mm256_add_epi16(
                _mm256_add_epi16(
                    _mm256_maddubs_epi16(_mm256_unpackhi_epi8(p0, p5), k05_256),
                    _mm256_maddubs_epi16(_mm256_unpackhi_epi8(p1, p4), k14_256),
                ),
                _mm256_maddubs_epi16(_mm256_unpackhi_epi8(p2, p3), k23_256),
            );
            let h_lo = _mm256_srai_epi16::<5>(_mm256_add_epi16(lo, c16_256));
            let h_hi = _mm256_srai_epi16::<5>(_mm256_add_epi16(hi, c16_256));
            _mm256_storeu_si256(op.add(x).cast(), _mm256_packus_epi16(h_lo, h_hi));
        }
        x += 32;
    }
    if x + 16 <= n {
        let c16 = _mm_set1_epi16(16);
        let k05 = _mm_set1_epi16((1i16 << 8) | 1);
        let k14 = _mm_set1_epi16(((-5i8) as u8 as i16) << 8 | ((-5i8) as u8 as i16));
        let k23 = _mm_set1_epi16((20i16 << 8) | 20);
        // SAFETY: `x + 16 <= n` and all rows have length `>= n`.
        unsafe {
            let p0 = _mm_loadu_si128(r0.add(x).cast());
            let p1 = _mm_loadu_si128(r1.add(x).cast());
            let p2 = _mm_loadu_si128(r2.add(x).cast());
            let p3 = _mm_loadu_si128(r3.add(x).cast());
            let p4 = _mm_loadu_si128(r4.add(x).cast());
            let p5 = _mm_loadu_si128(r5.add(x).cast());
            let lo = _mm_add_epi16(
                _mm_add_epi16(
                    _mm_maddubs_epi16(_mm_unpacklo_epi8(p0, p5), k05),
                    _mm_maddubs_epi16(_mm_unpacklo_epi8(p1, p4), k14),
                ),
                _mm_maddubs_epi16(_mm_unpacklo_epi8(p2, p3), k23),
            );
            let hi = _mm_add_epi16(
                _mm_add_epi16(
                    _mm_maddubs_epi16(_mm_unpackhi_epi8(p0, p5), k05),
                    _mm_maddubs_epi16(_mm_unpackhi_epi8(p1, p4), k14),
                ),
                _mm_maddubs_epi16(_mm_unpackhi_epi8(p2, p3), k23),
            );
            let h_lo = _mm_srai_epi16::<5>(_mm_add_epi16(lo, c16));
            let h_hi = _mm_srai_epi16::<5>(_mm_add_epi16(hi, c16));
            _mm_storeu_si128(op.add(x).cast(), _mm_packus_epi16(h_lo, h_hi));
        }
        x += 16;
    }
    x
}

/// Centre six-tap filter across 6 `i16` sum rows, 16 samples at a time using `vpmaddwd`.
///
/// Each input lies in `[-2550, 10710]`, so symmetric sums `p0+p5`, `p1+p4`, `p2+p3` fit signed
/// `i16` (`[-5100, 21420]`). Pairing them into `_mm256_madd_epi16` produces exact `i32` sums
/// `[-209100, 453900]` with ~3x fewer instructions than full `i32` widening.
///
/// # Safety
/// AVX2 must be available; each row must hold at least `out.len()` readable `i16` elements.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn hpel_j_avx2(rows: [&[i16]; 6], out: &mut [u8]) -> usize {
    let n = out.len();
    let n16 = n / 16;
    let c1 = _mm256_set1_epi16(1);
    let k_1_512 = _mm256_set1_epi32((512 << 16) | 1);
    let k_n5_20 = _mm256_set1_epi32((20 << 16) | ((-5i16) as u16 as i32));
    let op = out.as_mut_ptr();
    let r0 = rows[0].as_ptr();
    let r1 = rows[1].as_ptr();
    let r2 = rows[2].as_ptr();
    let r3 = rows[3].as_ptr();
    let r4 = rows[4].as_ptr();
    let r5 = rows[5].as_ptr();
    for i in 0..n16 {
        let x = i * 16;
        // SAFETY: `x + 16 <= n` and all rows have length `>= n`.
        unsafe {
            let e05 = _mm256_add_epi16(
                _mm256_loadu_si256(r0.add(x).cast()),
                _mm256_loadu_si256(r5.add(x).cast()),
            );
            let e14 = _mm256_add_epi16(
                _mm256_loadu_si256(r1.add(x).cast()),
                _mm256_loadu_si256(r4.add(x).cast()),
            );
            let e23 = _mm256_add_epi16(
                _mm256_loadu_si256(r2.add(x).cast()),
                _mm256_loadu_si256(r3.add(x).cast()),
            );
            let lo = _mm256_srai_epi32::<10>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_unpacklo_epi16(e05, c1), k_1_512),
                _mm256_madd_epi16(_mm256_unpacklo_epi16(e14, e23), k_n5_20),
            ));
            let hi = _mm256_srai_epi32::<10>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_unpackhi_epi16(e05, c1), k_1_512),
                _mm256_madd_epi16(_mm256_unpackhi_epi16(e14, e23), k_n5_20),
            ));
            // `packs_epi32(lo, hi)` restores sequential `[0..8 | 8..16]` across lanes with no permute.
            let p16 = _mm256_packs_epi32(lo, hi);
            let p8 = _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi16(p16, p16));
            _mm_storeu_si128(op.add(x).cast(), _mm256_castsi256_si128(p8));
        }
    }
    n16 * 16
}

/// Exact 4x4 `i16` transpose in the low 4x4 of four `__m128i` registers.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn transpose_4x4_i16(r: [__m128i; 4]) -> [__m128i; 4] {
    let t0 = _mm_unpacklo_epi16(r[0], r[1]); // [r00,r10, r01,r11, r02,r12, r03,r13]
    let t1 = _mm_unpacklo_epi16(r[2], r[3]); // [r20,r30, r21,r31, r22,r32, r23,r33]
    let u01 = _mm_unpacklo_epi32(t0, t1); // [col0 | col1]
    let u23 = _mm_unpackhi_epi32(t0, t1); // [col2 | col3]
    [
        u01,
        _mm_srli_si128::<8>(u01),
        u23,
        _mm_srli_si128::<8>(u23),
    ]
}

/// Exact 4x4 `i16` transpose in the low 64 bits of each 128-bit lane (2 blocks in parallel).
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn transpose_4x4_i16_x2(r: [__m256i; 4]) -> [__m256i; 4] {
    let t0 = _mm256_unpacklo_epi16(r[0], r[1]);
    let t1 = _mm256_unpacklo_epi16(r[2], r[3]);
    let u01 = _mm256_unpacklo_epi32(t0, t1);
    let u23 = _mm256_unpackhi_epi32(t0, t1);
    [
        u01,
        _mm256_srli_si256::<8>(u01),
        u23,
        _mm256_srli_si256::<8>(u23),
    ]
}

/// Exact 4x4 `i32` transpose across four `__m128i` registers.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn transpose_4x4_i32(r: [__m128i; 4]) -> [__m128i; 4] {
    let t0 = _mm_unpacklo_epi32(r[0], r[1]);
    let t1 = _mm_unpackhi_epi32(r[0], r[1]);
    let t2 = _mm_unpacklo_epi32(r[2], r[3]);
    let t3 = _mm_unpackhi_epi32(r[2], r[3]);
    [
        _mm_unpacklo_epi64(t0, t2),
        _mm_unpackhi_epi64(t0, t2),
        _mm_unpacklo_epi64(t1, t3),
        _mm_unpackhi_epi64(t1, t3),
    ]
}

/// 4x4 H.264 residual FDCT + deadzone quantisation using AVX2/SSE4.1.
///
/// # Safety
/// AVX2 must be available; caller guarantees `check_grid` passed for `src` and `pred`,
/// `dc.len() >= bw * bh`, `levels.len() >= bw * bh`, and `15 <= q.qbits <= 23`.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn residual_quant_avx2(
    src: &[u8],
    src_stride: usize,
    pred: &[u8],
    pred_stride: usize,
    (bw, bh): (usize, usize),
    q: &Quant4,
    thr: &[u16; 16],
    ac_only: bool,
    dc: &mut [i32],
    levels: &mut [[i32; 16]],
    mut masks: Option<&mut [u16]>,
) {
    let sp = src.as_ptr();
    let pp = pred.as_ptr();
    // SAFETY: `q.mf` has 16 `i32` elements.
    let (mf0, mf1) = unsafe {
        (
            _mm256_loadu_si256(q.mf.as_ptr().cast()),
            _mm256_loadu_si256(q.mf.as_ptr().add(8).cast()),
        )
    };
    let fv = _mm256_set1_epi32(q.f);
    let max_v = _mm256_set1_epi32(LEVEL_MAX);
    let shift = _mm_cvtsi32_si128(q.qbits as i32);
    let zero = _mm_setzero_si128();
    let zero256 = _mm256_setzero_si256();
    // SAFETY: `thr` holds 16 `u16` elements = two 128-bit lanes.
    let (thr0, thr1) = unsafe {
        (
            _mm_loadu_si128(thr.as_ptr().cast()),
            _mm_loadu_si128(thr.as_ptr().add(8).cast()),
        )
    };

    macro_rules! q8 {
        ($v:expr, $mf:expr) => {{
            let v = $v;
            let sign = _mm256_srai_epi32::<31>(v);
            let mag = _mm256_add_epi32(_mm256_mullo_epi32(_mm256_abs_epi32(v), $mf), fv);
            let l = _mm256_min_epi32(_mm256_sra_epi32(mag, shift), max_v);
            _mm256_sub_epi32(_mm256_xor_si256(l, sign), sign)
        }};
    }

    macro_rules! nz_mask16 {
        ($lo:expr, $hi:expr) => {{
            let z0 = _mm256_cmpeq_epi32($lo, zero256);
            let z1 = _mm256_cmpeq_epi32($hi, zero256);
            let m0 = !(_mm256_movemask_ps(_mm256_castsi256_ps(z0)) as u32) & 0xFF;
            let m1 = !(_mm256_movemask_ps(_mm256_castsi256_ps(z1)) as u32) & 0xFF;
            let m = (m0 | (m1 << 8)) as u16;
            if ac_only { m & !1 } else { m }
        }};
    }

    let mut b = 0usize;
    for by in 0..bh {
        let sy_base = by * 4 * src_stride;
        let py_base = by * 4 * pred_stride;
        let mut bx = 0usize;
        while bx + 1 < bw {
            let sx = sy_base + bx * 4;
            let px = py_base + bx * 4;
            // SAFETY: `check_grid` ensures 8 readable bytes per row (two adjacent 4x4 blocks).
            unsafe {
                macro_rules! load_pair {
                    ($row:expr) => {{
                        let s8 = _mm_loadl_epi64(sp.add(sx + $row * src_stride).cast());
                        let p8 = _mm_loadl_epi64(pp.add(px + $row * pred_stride).cast());
                        let s_lo = _mm_unpacklo_epi8(s8, zero);
                        let p_lo = _mm_unpacklo_epi8(p8, zero);
                        let d = _mm_sub_epi16(s_lo, p_lo);
                        // Low 64 bits (block 0) into lane 0, high 64 bits (block 1) into lane 1.
                        _mm256_set_m128i(_mm_srli_si128::<8>(d), d)
                    }};
                }
                let r = [load_pair!(0), load_pair!(1), load_pair!(2), load_pair!(3)];
                let a = _mm256_add_epi16(r[0], r[3]);
                let bb = _mm256_add_epi16(r[1], r[2]);
                let c = _mm256_sub_epi16(r[1], r[2]);
                let d = _mm256_sub_epi16(r[0], r[3]);
                let t = [
                    _mm256_add_epi16(a, bb),
                    _mm256_add_epi16(_mm256_slli_epi16::<1>(d), c),
                    _mm256_sub_epi16(a, bb),
                    _mm256_sub_epi16(d, _mm256_slli_epi16::<1>(c)),
                ];
                let u = transpose_4x4_i16_x2(t);
                let a = _mm256_add_epi16(u[0], u[3]);
                let bb = _mm256_add_epi16(u[1], u[2]);
                let c = _mm256_sub_epi16(u[1], u[2]);
                let d = _mm256_sub_epi16(u[0], u[3]);
                let co_t = [
                    _mm256_add_epi16(a, bb),
                    _mm256_add_epi16(_mm256_slli_epi16::<1>(d), c),
                    _mm256_sub_epi16(a, bb),
                    _mm256_sub_epi16(d, _mm256_slli_epi16::<1>(c)),
                ];
                let co = transpose_4x4_i16_x2(co_t);
                let r01 = _mm256_unpacklo_epi64(co[0], co[1]);
                let r23 = _mm256_unpacklo_epi64(co[2], co[3]);

                // Block 0 (low 128-bit lane).
                let c0_01 = _mm256_castsi256_si128(r01);
                let c0_23 = _mm256_castsi256_si128(r23);
                *dc.get_unchecked_mut(b) = _mm_extract_epi16::<0>(c0_01) as i16 as i32;
                let dst0 = levels.get_unchecked_mut(b).as_mut_ptr();
                let z0 = _mm_or_si128(
                    _mm_subs_epu16(_mm_abs_epi16(c0_01), thr0),
                    _mm_subs_epu16(_mm_abs_epi16(c0_23), thr1),
                );
                if _mm_testz_si128(z0, z0) != 0 {
                    _mm256_storeu_si256(dst0.cast(), zero256);
                    _mm256_storeu_si256(dst0.add(8).cast(), zero256);
                    if let Some(m) = masks.as_deref_mut() {
                        *m.get_unchecked_mut(b) = 0;
                    }
                } else {
                    let l0a = q8!(_mm256_cvtepi16_epi32(c0_01), mf0);
                    let l0b = q8!(_mm256_cvtepi16_epi32(c0_23), mf1);
                    _mm256_storeu_si256(dst0.cast(), l0a);
                    _mm256_storeu_si256(dst0.add(8).cast(), l0b);
                    if ac_only {
                        *dst0 = 0;
                    }
                    if let Some(m) = masks.as_deref_mut() {
                        *m.get_unchecked_mut(b) = nz_mask16!(l0a, l0b);
                    }
                }

                // Block 1 (high 128-bit lane).
                let c1_01 = _mm256_extracti128_si256::<1>(r01);
                let c1_23 = _mm256_extracti128_si256::<1>(r23);
                *dc.get_unchecked_mut(b + 1) = _mm_extract_epi16::<0>(c1_01) as i16 as i32;
                let dst1 = levels.get_unchecked_mut(b + 1).as_mut_ptr();
                let z1 = _mm_or_si128(
                    _mm_subs_epu16(_mm_abs_epi16(c1_01), thr0),
                    _mm_subs_epu16(_mm_abs_epi16(c1_23), thr1),
                );
                if _mm_testz_si128(z1, z1) != 0 {
                    _mm256_storeu_si256(dst1.cast(), zero256);
                    _mm256_storeu_si256(dst1.add(8).cast(), zero256);
                    if let Some(m) = masks.as_deref_mut() {
                        *m.get_unchecked_mut(b + 1) = 0;
                    }
                } else {
                    let l1a = q8!(_mm256_cvtepi16_epi32(c1_01), mf0);
                    let l1b = q8!(_mm256_cvtepi16_epi32(c1_23), mf1);
                    _mm256_storeu_si256(dst1.cast(), l1a);
                    _mm256_storeu_si256(dst1.add(8).cast(), l1b);
                    if ac_only {
                        *dst1 = 0;
                    }
                    if let Some(m) = masks.as_deref_mut() {
                        *m.get_unchecked_mut(b + 1) = nz_mask16!(l1a, l1b);
                    }
                }
            }
            b += 2;
            bx += 2;
        }
        if bx < bw {
            let sx = sy_base + bx * 4;
            let px = py_base + bx * 4;
            // SAFETY: `check_grid` ensures 4 readable bytes per row for all 4 rows.
            unsafe {
                macro_rules! load_row {
                    ($row:expr) => {{
                        let s4 = _mm_cvtsi32_si128((sp.add(sx + $row * src_stride).cast::<i32>()).read_unaligned());
                        let p4 = _mm_cvtsi32_si128((pp.add(px + $row * pred_stride).cast::<i32>()).read_unaligned());
                        _mm_sub_epi16(_mm_unpacklo_epi8(s4, zero), _mm_unpacklo_epi8(p4, zero))
                    }};
                }
                let r = [load_row!(0), load_row!(1), load_row!(2), load_row!(3)];
                // Column butterfly (exact `i16`, max magnitude 9180).
                let a = _mm_add_epi16(r[0], r[3]);
                let bb = _mm_add_epi16(r[1], r[2]);
                let c = _mm_sub_epi16(r[1], r[2]);
                let d = _mm_sub_epi16(r[0], r[3]);
                let t = [
                    _mm_add_epi16(a, bb),
                    _mm_add_epi16(_mm_slli_epi16::<1>(d), c),
                    _mm_sub_epi16(a, bb),
                    _mm_sub_epi16(d, _mm_slli_epi16::<1>(c)),
                ];
                let u = transpose_4x4_i16(t);
                // Row butterfly (producing transposed output `out[col][row]`).
                let a = _mm_add_epi16(u[0], u[3]);
                let bb = _mm_add_epi16(u[1], u[2]);
                let c = _mm_sub_epi16(u[1], u[2]);
                let d = _mm_sub_epi16(u[0], u[3]);
                let co_t = [
                    _mm_add_epi16(a, bb),
                    _mm_add_epi16(_mm_slli_epi16::<1>(d), c),
                    _mm_sub_epi16(a, bb),
                    _mm_sub_epi16(d, _mm_slli_epi16::<1>(c)),
                ];
                let co = transpose_4x4_i16(co_t);
                let dc_val = _mm_extract_epi16::<0>(co[0]) as i16 as i32;
                *dc.get_unchecked_mut(b) = dc_val;

                // Pack rows `[0, 1]` and `[2, 3]` into two 128-bit registers, widen to `i32` in AVX2.
                let r01 = _mm_unpacklo_epi64(co[0], co[1]);
                let r23 = _mm_unpacklo_epi64(co[2], co[3]);
                let l0 = q8!(_mm256_cvtepi16_epi32(r01), mf0);
                let l1 = q8!(_mm256_cvtepi16_epi32(r23), mf1);
                let dst_ptr = levels.get_unchecked_mut(b).as_mut_ptr();
                _mm256_storeu_si256(dst_ptr.cast(), l0);
                _mm256_storeu_si256(dst_ptr.add(8).cast(), l1);
                if ac_only {
                    *dst_ptr = 0;
                }
                if let Some(m) = masks.as_deref_mut() {
                    *m.get_unchecked_mut(b) = nz_mask16!(l0, l1);
                }
            }
            b += 1;
        }
    }
}

/// 4x4 H.264 inverse transform + reconstruction using AVX2/SSE4.1.
///
/// # Safety
/// AVX2 must be available; caller guarantees `check_grid` passed for `pred` and `dst`,
/// `levels.len() >= bw * bh`, and `dc` (when `Some`) has length `>= bw * bh`.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn recon_avx2(
    levels: &[[i32; 16]],
    scale: &[i32; 16],
    dc: Option<&[i32]>,
    pred: &[u8],
    pred_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    (bw, bh): (usize, usize),
) {
    let pp = pred.as_ptr();
    let dp = dst.as_mut_ptr();
    // SAFETY: `scale` has 16 `i32` elements.
    let (sc0, sc1, sc2, sc3) = unsafe {
        (
            _mm_loadu_si128(scale.as_ptr().cast()),
            _mm_loadu_si128(scale.as_ptr().add(4).cast()),
            _mm_loadu_si128(scale.as_ptr().add(8).cast()),
            _mm_loadu_si128(scale.as_ptr().add(12).cast()),
        )
    };
    let c32 = _mm_set1_epi32(32);
    let zero = _mm_setzero_si128();

    let mut b = 0usize;
    for by in 0..bh {
        let py_base = by * 4 * pred_stride;
        let dy_base = by * 4 * dst_stride;
        for bx in 0..bw {
            let px = py_base + bx * 4;
            let dx = dy_base + bx * 4;
            // SAFETY: `check_grid` ensures 4 readable/writable bytes per row for all 4 rows.
            unsafe {
                let lp = levels.get_unchecked(b).as_ptr();
                let lv0 = _mm_loadu_si128(lp.cast());
                let lv1 = _mm_loadu_si128(lp.add(4).cast());
                let lv2 = _mm_loadu_si128(lp.add(8).cast());
                let lv3 = _mm_loadu_si128(lp.add(12).cast());
                let any = _mm_or_si128(_mm_or_si128(lv0, lv1), _mm_or_si128(lv2, lv3));
                if _mm_testz_si128(any, any) != 0 {
                    match dc {
                        None => {
                            for row in 0..4 {
                                let v = pp.add(px + row * pred_stride).cast::<i32>().read_unaligned();
                                dp.add(dx + row * dst_stride).cast::<i32>().write_unaligned(v);
                            }
                        }
                        Some(dcs) => {
                            let off = ((*dcs.get_unchecked(b) + 32) >> 6).clamp(-255, 255) as i16;
                            let off_v = _mm_set1_epi16(off);
                            for row in 0..4 {
                                let p4 = _mm_cvtsi32_si128(
                                    pp.add(px + row * pred_stride).cast::<i32>().read_unaligned(),
                                );
                                let pv = _mm_unpacklo_epi8(p4, zero);
                                let packed = _mm_packus_epi16(_mm_add_epi16(pv, off_v), zero);
                                dp.add(dx + row * dst_stride)
                                    .cast::<i32>()
                                    .write_unaligned(_mm_cvtsi128_si32(packed));
                            }
                        }
                    }
                    b += 1;
                    continue;
                }
                let mut r0 = _mm_mullo_epi32(lv0, sc0);
                let r1 = _mm_mullo_epi32(lv1, sc1);
                let r2 = _mm_mullo_epi32(lv2, sc2);
                let r3 = _mm_mullo_epi32(lv3, sc3);
                if let Some(dcs) = dc {
                    r0 = _mm_insert_epi32::<0>(r0, *dcs.get_unchecked(b));
                }
                // Exact row-then-column order (`>> 1` does not commute across dimensions).
                let d_t = transpose_4x4_i32([r0, r1, r2, r3]);
                let e0 = _mm_add_epi32(d_t[0], d_t[2]);
                let e1 = _mm_sub_epi32(d_t[0], d_t[2]);
                let e2 = _mm_sub_epi32(_mm_srai_epi32::<1>(d_t[1]), d_t[3]);
                let e3 = _mm_add_epi32(d_t[1], _mm_srai_epi32::<1>(d_t[3]));
                let t_t = [
                    _mm_add_epi32(e0, e3),
                    _mm_add_epi32(e1, e2),
                    _mm_sub_epi32(e1, e2),
                    _mm_sub_epi32(e0, e3),
                ];
                let t = transpose_4x4_i32(t_t);
                // Column inverse butterfly.
                let e0 = _mm_add_epi32(t[0], t[2]);
                let e1 = _mm_sub_epi32(t[0], t[2]);
                let e2 = _mm_sub_epi32(_mm_srai_epi32::<1>(t[1]), t[3]);
                let e3 = _mm_add_epi32(t[1], _mm_srai_epi32::<1>(t[3]));
                let o = [
                    _mm_srai_epi32::<6>(_mm_add_epi32(_mm_add_epi32(e0, e3), c32)),
                    _mm_srai_epi32::<6>(_mm_add_epi32(_mm_add_epi32(e1, e2), c32)),
                    _mm_srai_epi32::<6>(_mm_add_epi32(_mm_sub_epi32(e1, e2), c32)),
                    _mm_srai_epi32::<6>(_mm_add_epi32(_mm_sub_epi32(e0, e3), c32)),
                ];
                for (row, &rv) in o.iter().enumerate() {
                    let p4 = _mm_cvtsi32_si128((pp.add(px + row * pred_stride).cast::<i32>()).read_unaligned());
                    let pv = _mm_unpacklo_epi16(_mm_unpacklo_epi8(p4, zero), zero);
                    let sum = _mm_add_epi32(pv, rv);
                    let packed = _mm_packus_epi16(_mm_packs_epi32(sum, sum), zero);
                    (dp.add(dx + row * dst_stride).cast::<i32>()).write_unaligned(_mm_cvtsi128_si32(packed));
                }
            }
            b += 1;
        }
    }
}
