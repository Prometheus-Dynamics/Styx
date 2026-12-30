//! x86 AVX2 leaf for the JPEG 8x8 forward DCT and quantisation ([`crate::jpeg::fdct_quant_band`]).
//!
//! Computes the exact integer arithmetic of [`crate::jpeg::fdct_quant_block`] using the even/odd
//! symmetric butterfly of [`crate::jpeg::FDCT`] and precomputed 32-bit fixed-point reciprocals
//! (zero integer divisions), processing all 8 rows and all 8 columns in parallel across 256-bit
//! lanes. Output is bit-for-bit identical to the scalar oracle for all inputs and all `q >= 1`.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use super::jfif::{bytes, pair, words};
use crate::ColorLayout;
use crate::jpeg::FdctQuant;

/// Exact in-lane 8x8 `i16` transpose for TWO independent blocks simultaneously (low 128-bit lane
/// = block 0, high 128-bit lane = block 1). 24 in-lane instructions total (zero cross-lane permutes).
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn transpose_8x8_i16_x2(r: &mut [__m256i; 8]) {
    let t0 = _mm256_unpacklo_epi16(r[0], r[1]);
    let t1 = _mm256_unpackhi_epi16(r[0], r[1]);
    let t2 = _mm256_unpacklo_epi16(r[2], r[3]);
    let t3 = _mm256_unpackhi_epi16(r[2], r[3]);
    let t4 = _mm256_unpacklo_epi16(r[4], r[5]);
    let t5 = _mm256_unpackhi_epi16(r[4], r[5]);
    let t6 = _mm256_unpacklo_epi16(r[6], r[7]);
    let t7 = _mm256_unpackhi_epi16(r[6], r[7]);

    let s0 = _mm256_unpacklo_epi32(t0, t2);
    let s1 = _mm256_unpackhi_epi32(t0, t2);
    let s2 = _mm256_unpacklo_epi32(t1, t3);
    let s3 = _mm256_unpackhi_epi32(t1, t3);
    let s4 = _mm256_unpacklo_epi32(t4, t6);
    let s5 = _mm256_unpackhi_epi32(t4, t6);
    let s6 = _mm256_unpacklo_epi32(t5, t7);
    let s7 = _mm256_unpackhi_epi32(t5, t7);

    r[0] = _mm256_unpacklo_epi64(s0, s4);
    r[1] = _mm256_unpackhi_epi64(s0, s4);
    r[2] = _mm256_unpacklo_epi64(s1, s5);
    r[3] = _mm256_unpackhi_epi64(s1, s5);
    r[4] = _mm256_unpacklo_epi64(s2, s6);
    r[5] = _mm256_unpackhi_epi64(s2, s6);
    r[6] = _mm256_unpacklo_epi64(s3, s7);
    r[7] = _mm256_unpackhi_epi64(s3, s7);
}

/// 16-wide (2 blocks × 8 lanes) 1D FDCT butterfly in exact Q14 `i16 -> i32` arithmetic via
/// `vpmaddwd`, returning eight `(lo, hi)` `i32` pairs already biased and shifted right by `SHIFT`:
/// `lo` holds `[block0[0..4] | block1[0..4]]` and `hi` holds `[block0[4..8] | block1[4..8]]`.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn fdct_1d_x2<const SHIFT: i32>(x: [__m256i; 8], bias: __m256i) -> [(__m256i, __m256i); 8] {
    let e0 = _mm256_add_epi16(x[0], x[7]);
    let e1 = _mm256_add_epi16(x[1], x[6]);
    let e2 = _mm256_add_epi16(x[2], x[5]);
    let e3 = _mm256_add_epi16(x[3], x[4]);

    let o0 = _mm256_sub_epi16(x[0], x[7]);
    let o1 = _mm256_sub_epi16(x[1], x[6]);
    let o2 = _mm256_sub_epi16(x[2], x[5]);
    let o3 = _mm256_sub_epi16(x[3], x[4]);

    let ee0 = _mm256_add_epi16(e0, e3);
    let ee1 = _mm256_add_epi16(e1, e2);
    let eo0 = _mm256_sub_epi16(e0, e3);
    let eo1 = _mm256_sub_epi16(e1, e2);

    let ee_lo = _mm256_unpacklo_epi16(ee0, ee1);
    let ee_hi = _mm256_unpackhi_epi16(ee0, ee1);
    let eo_lo = _mm256_unpacklo_epi16(eo0, eo1);
    let eo_hi = _mm256_unpackhi_epi16(eo0, eo1);
    let o01_lo = _mm256_unpacklo_epi16(o0, o1);
    let o01_hi = _mm256_unpackhi_epi16(o0, o1);
    let o23_lo = _mm256_unpacklo_epi16(o2, o3);
    let o23_hi = _mm256_unpackhi_epi16(o2, o3);

    let even2 = |lo: __m256i, hi: __m256i, k: __m256i| {
        (
            _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(_mm256_madd_epi16(lo, k), bias)),
            _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(_mm256_madd_epi16(hi, k), bias)),
        )
    };
    let odd4 = |k01: __m256i, k23: __m256i| {
        let lo = _mm256_add_epi32(
            _mm256_add_epi32(
                _mm256_madd_epi16(o01_lo, k01),
                _mm256_madd_epi16(o23_lo, k23),
            ),
            bias,
        );
        let hi = _mm256_add_epi32(
            _mm256_add_epi32(
                _mm256_madd_epi16(o01_hi, k01),
                _mm256_madd_epi16(o23_hi, k23),
            ),
            bias,
        );
        (
            _mm256_srai_epi32::<SHIFT>(lo),
            _mm256_srai_epi32::<SHIFT>(hi),
        )
    };

    let y0 = even2(ee_lo, ee_hi, pair(5793, 5793));
    let y4 = even2(ee_lo, ee_hi, pair(5793, -5793));
    let y2 = even2(eo_lo, eo_hi, pair(7568, 3135));
    let y6 = even2(eo_lo, eo_hi, pair(3135, -7568));

    let y1 = odd4(pair(8035, 6811), pair(4551, 1598));
    let y3 = odd4(pair(6811, -1598), pair(-8035, -4551));
    let y5 = odd4(pair(4551, -8035), pair(1598, 6811));
    let y7 = odd4(pair(1598, -4551), pair(6811, -8035));

    [y0, y1, y2, y3, y4, y5, y6, y7]
}

/// Quantises eight `i32` coefficients (4 from block 0 in low 128b, 4 from block 1 in high 128b).
///
/// For all `|f| <= 1025` and `q >= 1`, `n * recip31 < 2^42 << 2^63`, so shifting the odd product
/// left by 1 places `p >> 31` directly in the upper 32-bit lane selected by `blend_epi32::<0xAA>`.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn quant8_i32(
    fv: __m256i,
    half: __m256i,
    recip_even: __m256i,
    recip_odd: __m256i,
) -> __m256i {
    let sign = _mm256_srai_epi32::<31>(fv);
    let abs = _mm256_abs_epi32(fv);
    let n = _mm256_add_epi32(abs, half);
    let n_odd = _mm256_srli_epi64::<32>(n);
    let pe = _mm256_srli_epi64::<31>(_mm256_mul_epu32(n, recip_even));
    let po = _mm256_slli_epi64::<1>(_mm256_mul_epu32(n_odd, recip_odd));
    let mag = _mm256_blend_epi32::<0xAA>(pe, po);
    _mm256_sub_epi32(_mm256_xor_si256(mag, sign), sign)
}

/// Computes the 64-bit natural-order non-zero mask for one 8x8 `i16` block via 4 AVX2 comparisons.
///
/// # Safety
/// AVX2 must be available.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn nonzero_mask_64_avx2(coefs: &[i16; 64]) -> u64 {
    let zero = _mm256_setzero_si256();
    let ptr = coefs.as_ptr();
    // SAFETY: `coefs` holds 64 `i16`s = four 256-bit vectors.
    unsafe {
        let z0 = _mm256_cmpeq_epi16(_mm256_loadu_si256(ptr.cast()), zero);
        let z1 = _mm256_cmpeq_epi16(_mm256_loadu_si256(ptr.add(16).cast()), zero);
        let z2 = _mm256_cmpeq_epi16(_mm256_loadu_si256(ptr.add(32).cast()), zero);
        let z3 = _mm256_cmpeq_epi16(_mm256_loadu_si256(ptr.add(48).cast()), zero);
        // `_mm256_packs_epi16` packs within 128-bit lanes: `[a0, b0 | a1, b1]`, so permute 0xD8
        // restores sequential order `[a0, a1, b0, b1]` before `movemask`.
        let p01 = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi16(z0, z1));
        let p23 = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi16(z2, z3));
        let lo = !(_mm256_movemask_epi8(p01) as u32);
        let hi = !(_mm256_movemask_epi8(p23) as u32);
        u64::from(lo) | (u64::from(hi) << 32)
    }
}

const ZZ_MASKS: [[[u8; 32]; 8]; 8] = {
    let mut masks = [[[0x80u8; 32]; 8]; 8];
    let mut chunk = 0;
    while chunk < 8 {
        let mut lane = 0;
        while lane < 8 {
            let nat = crate::jpeg::ZIGZAG[8 * chunk + lane] as usize;
            let row = nat / 8;
            let col = nat % 8;
            let lo = (2 * col) as u8;
            let hi = (2 * col + 1) as u8;
            masks[chunk][row][2 * lane] = lo;
            masks[chunk][row][2 * lane + 1] = hi;
            masks[chunk][row][16 + 2 * lane] = lo;
            masks[chunk][row][16 + 2 * lane + 1] = hi;
            lane += 1;
        }
        chunk += 1;
    }
    masks
};

const ZZ_USED: [u8; 8] = {
    let mut used = [0u8; 8];
    let mut chunk = 0;
    while chunk < 8 {
        let mut lane = 0;
        while lane < 8 {
            let row = crate::jpeg::ZIGZAG[8 * chunk + lane] as usize / 8;
            used[chunk] |= 1u8 << row;
            lane += 1;
        }
        chunk += 1;
    }
    used
};

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn zz_chunk<const CHUNK: usize>(pv: &[__m256i; 8]) -> __m256i {
    let used = ZZ_USED[CHUNK];
    let mut acc = _mm256_setzero_si256();
    let mut first = true;
    let mut row = 0;
    while row < 8 {
        if (used & (1 << row)) != 0 {
            // SAFETY: `ZZ_MASKS[CHUNK][row]` is a 32-byte duplicated static array, so AVX2 folds
            // the load directly into `vpshufb`'s memory operand with no `vbroadcasti128`.
            let shuf = unsafe { _mm256_loadu_si256(ZZ_MASKS[CHUNK][row].as_ptr().cast()) };
            let part = _mm256_shuffle_epi8(pv[row], shuf);
            acc = if first {
                first = false;
                part
            } else {
                _mm256_or_si256(acc, part)
            };
        }
        row += 1;
    }
    acc
}

#[inline]
#[target_feature(enable = "avx2")]
unsafe fn quant_row_x2(
    col: (__m256i, __m256i),
    v: usize,
    half_ptr: *const u32,
    recip_ptr: *const u32,
) -> __m256i {
    // SAFETY: caller guarantees `half_ptr` and `recip_ptr` hold 64 `u32` elements and `v < 8`.
    unsafe {
        let hl = _mm256_broadcastsi128_si256(_mm_loadu_si128(half_ptr.add(8 * v).cast()));
        let hh = _mm256_broadcastsi128_si256(_mm_loadu_si128(half_ptr.add(8 * v + 4).cast()));
        let rl = _mm256_broadcastsi128_si256(_mm_loadu_si128(recip_ptr.add(8 * v).cast()));
        let rh = _mm256_broadcastsi128_si256(_mm_loadu_si128(recip_ptr.add(8 * v + 4).cast()));
        let qlo = quant8_i32(col.0, hl, rl, _mm256_srli_epi64::<32>(rl));
        let qhi = quant8_i32(col.1, hh, rh, _mm256_srli_epi64::<32>(rh));
        _mm256_packs_epi32(qlo, qhi)
    }
}

/// # Safety
/// AVX2 must be available; `band.len() >= 7 * stride + 8 * blocks`, `out.len() >= 64 * blocks`,
/// and `masks` (when `Some`) has at least `blocks` entries.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn fdct_quant_avx2(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    masks: Option<&mut [u64]>,
) {
    // SAFETY: forwarded from caller.
    unsafe {
        match masks {
            Some(m) => fdct_quant_avx2_inner::<true, false>(band, stride, blocks, quant, out, m),
            None => fdct_quant_avx2_inner::<false, false>(band, stride, blocks, quant, out, &mut []),
        }
    }
}

/// # Safety
/// AVX2 must be available; `band.len() >= 7 * stride + 8 * blocks`, `out.len() >= 64 * blocks`,
/// and `masks.len() >= blocks`.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn fdct_quant_zigzag_avx2(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    masks: &mut [u64],
) {
    // SAFETY: forwarded from caller.
    unsafe { fdct_quant_avx2_inner::<true, true>(band, stride, blocks, quant, out, masks) };
}

#[target_feature(enable = "avx2")]
unsafe fn fdct_quant_avx2_inner<const WITH_MASKS: bool, const ZIGZAG_OUT: bool>(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    masks: &mut [u64],
) {
    let half_ptr = quant.half.as_ptr();
    let recip_ptr = quant.recip31.as_ptr();

    let c128 = _mm256_set1_epi16(128);
    let bias_row = _mm256_set1_epi32(1 << 10);
    let bias_col = _mm256_set1_epi32(1 << 16);
    let zero = _mm256_setzero_si256();
    let band_ptr = band.as_ptr();
    let out_ptr = out.as_mut_ptr();

    let mut i = 0;
    while i + 1 < blocks {
        let mut r = [_mm256_setzero_si256(); 8];
        // SAFETY: `i + 1 < blocks` and caller asserted `band.len() >= 7 * stride + 8 * blocks`
        // and `out.len() >= 64 * blocks`, so 16 contiguous bytes at `row * stride + 8 * i` span
        // block `i` (low 8 bytes) and block `i + 1` (high 8 bytes).
        unsafe {
            let base = band_ptr.add(8 * i);
            for (row, dst) in r.iter_mut().enumerate() {
                let bytes = _mm_loadu_si128(base.add(row * stride).cast());
                *dst = _mm256_sub_epi16(_mm256_cvtepu8_epi16(bytes), c128);
            }
            transpose_8x8_i16_x2(&mut r);
            let row_out = fdct_1d_x2::<11>(r, bias_row);
            let mut t = [_mm256_setzero_si256(); 8];
            for u in 0..8 {
                t[u] = _mm256_packs_epi32(row_out[u].0, row_out[u].1);
            }
            transpose_8x8_i16_x2(&mut t);
            let col_out = fdct_1d_x2::<17>(t, bias_col);

            let dst0 = out_ptr.add(64 * i);
            let dst1 = out_ptr.add(64 * (i + 1));
            let mut m0 = 0u64;
            let mut m1 = 0u64;
            if ZIGZAG_OUT {
                let mut pv = [_mm256_setzero_si256(); 8];
                for v in 0..8 {
                    pv[v] = quant_row_x2(col_out[v], v, half_ptr, recip_ptr);
                }
                macro_rules! emit_zz_pair {
                    ($k:literal, $c0:literal, $c1:literal) => {{
                        let pv0 = zz_chunk::<$c0>(&pv);
                        let pv1 = zz_chunk::<$c1>(&pv);
                        _mm_storeu_si128(dst0.add(8 * $c0).cast(), _mm256_castsi256_si128(pv0));
                        _mm_storeu_si128(
                            dst1.add(8 * $c0).cast(),
                            _mm256_extracti128_si256::<1>(pv0),
                        );
                        _mm_storeu_si128(dst0.add(8 * $c1).cast(), _mm256_castsi256_si128(pv1));
                        _mm_storeu_si128(
                            dst1.add(8 * $c1).cast(),
                            _mm256_extracti128_si256::<1>(pv1),
                        );
                        if WITH_MASKS {
                            let z0 = _mm256_cmpeq_epi16(pv0, zero);
                            let z1 = _mm256_cmpeq_epi16(pv1, zero);
                            let m = !(_mm256_movemask_epi8(_mm256_packs_epi16(z0, z1)) as u32);
                            m0 |= u64::from(m & 0xFFFF) << (16 * $k);
                            m1 |= u64::from(m >> 16) << (16 * $k);
                        }
                    }};
                }
                emit_zz_pair!(0, 0, 1);
                emit_zz_pair!(1, 2, 3);
                emit_zz_pair!(2, 4, 5);
                emit_zz_pair!(3, 6, 7);
            } else {
                for k in 0..4 {
                    let v0 = 2 * k;
                    let v1 = v0 + 1;
                    let pv0 = quant_row_x2(col_out[v0], v0, half_ptr, recip_ptr);
                    let pv1 = quant_row_x2(col_out[v1], v1, half_ptr, recip_ptr);
                    _mm_storeu_si128(dst0.add(8 * v0).cast(), _mm256_castsi256_si128(pv0));
                    _mm_storeu_si128(dst1.add(8 * v0).cast(), _mm256_extracti128_si256::<1>(pv0));
                    _mm_storeu_si128(dst0.add(8 * v1).cast(), _mm256_castsi256_si128(pv1));
                    _mm_storeu_si128(dst1.add(8 * v1).cast(), _mm256_extracti128_si256::<1>(pv1));
                    if WITH_MASKS {
                        let z0 = _mm256_cmpeq_epi16(pv0, zero);
                        let z1 = _mm256_cmpeq_epi16(pv1, zero);
                        let m = !(_mm256_movemask_epi8(_mm256_packs_epi16(z0, z1)) as u32);
                        m0 |= u64::from(m & 0xFFFF) << (16 * k);
                        m1 |= u64::from(m >> 16) << (16 * k);
                    }
                }
            }
            if WITH_MASKS {
                masks[i] = m0;
                masks[i + 1] = m1;
            }
        }
        i += 2;
    }

    // Odd trailing block: reuse the exact 2-block kernel with the low lane populated.
    if i < blocks {
        let mut r = [_mm256_setzero_si256(); 8];
        // SAFETY: `i < blocks`, so 8 bytes at `row * stride + 8 * i` are readable and 64 `i16`s
        // at `64 * i` are writable.
        unsafe {
            let base = band_ptr.add(8 * i);
            for (row, dst) in r.iter_mut().enumerate() {
                let bytes = _mm_loadl_epi64(base.add(row * stride).cast());
                *dst = _mm256_sub_epi16(_mm256_cvtepu8_epi16(bytes), c128);
            }
            transpose_8x8_i16_x2(&mut r);
            let row_out = fdct_1d_x2::<11>(r, bias_row);
            let mut t = [_mm256_setzero_si256(); 8];
            for u in 0..8 {
                t[u] = _mm256_packs_epi32(row_out[u].0, row_out[u].1);
            }
            transpose_8x8_i16_x2(&mut t);
            let col_out = fdct_1d_x2::<17>(t, bias_col);

            let dst0 = out_ptr.add(64 * i);
            let mut m0 = 0u64;
            if ZIGZAG_OUT {
                let mut pv = [_mm256_setzero_si256(); 8];
                for v in 0..8 {
                    pv[v] = quant_row_x2(col_out[v], v, half_ptr, recip_ptr);
                }
                macro_rules! emit_zz_single {
                    ($k:literal, $c0:literal, $c1:literal) => {{
                        let pv0 = zz_chunk::<$c0>(&pv);
                        let pv1 = zz_chunk::<$c1>(&pv);
                        _mm_storeu_si128(dst0.add(8 * $c0).cast(), _mm256_castsi256_si128(pv0));
                        _mm_storeu_si128(dst0.add(8 * $c1).cast(), _mm256_castsi256_si128(pv1));
                        if WITH_MASKS {
                            let z0 = _mm256_cmpeq_epi16(pv0, zero);
                            let z1 = _mm256_cmpeq_epi16(pv1, zero);
                            let m = !(_mm256_movemask_epi8(_mm256_packs_epi16(z0, z1)) as u32);
                            m0 |= u64::from(m & 0xFFFF) << (16 * $k);
                        }
                    }};
                }
                emit_zz_single!(0, 0, 1);
                emit_zz_single!(1, 2, 3);
                emit_zz_single!(2, 4, 5);
                emit_zz_single!(3, 6, 7);
            } else {
                for k in 0..4 {
                    let v0 = 2 * k;
                    let v1 = v0 + 1;
                    let pv0 = quant_row_x2(col_out[v0], v0, half_ptr, recip_ptr);
                    let pv1 = quant_row_x2(col_out[v1], v1, half_ptr, recip_ptr);
                    _mm_storeu_si128(dst0.add(8 * v0).cast(), _mm256_castsi256_si128(pv0));
                    _mm_storeu_si128(dst0.add(8 * v1).cast(), _mm256_castsi256_si128(pv1));
                    if WITH_MASKS {
                        let z0 = _mm256_cmpeq_epi16(pv0, zero);
                        let z1 = _mm256_cmpeq_epi16(pv1, zero);
                        let m = !(_mm256_movemask_epi8(_mm256_packs_epi16(z0, z1)) as u32);
                        m0 |= u64::from(m & 0xFFFF) << (16 * k);
                    }
                }
            }
            if WITH_MASKS {
                masks[i] = m0;
            }
        }
    }
}

/// Fused NV12 interleaved chroma (`CbCr` byte pairs) deinterleave + 8x8 FDCT + quantisation +
/// JPEG zig-zag + non-zero bitmask for `blocks` chroma block pairs in an 8-row UV band using
/// `vpshufb` deinterleave straight into the 2-block `fdct_1d_x2` butterfly.
///
/// # Safety
/// AVX2 must be available; `uv.len() >= 7 * uv_stride + 16 * blocks`,
/// `out_cb.len() >= 64 * blocks`, `out_cr.len() >= 64 * blocks`,
/// `masks_cb.len() >= blocks`, `masks_cr.len() >= blocks`.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn fdct_quant_nv12_chroma_zigzag_avx2(
    uv: &[u8],
    uv_stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out_cb: &mut [i16],
    masks_cb: &mut [u64],
    out_cr: &mut [i16],
    masks_cr: &mut [u64],
) {
    let half_ptr = quant.half.as_ptr();
    let recip_ptr = quant.recip31.as_ptr();
    let c128 = _mm256_set1_epi16(128);
    let bias_row = _mm256_set1_epi32(1 << 10);
    let bias_col = _mm256_set1_epi32(1 << 16);
    let zero = _mm256_setzero_si256();
    // In-lane `vpshufb` masks: extract 8 even (Cb) or 8 odd (Cr) bytes into low 8 bytes of each
    // 128-bit lane, zeroing the upper 8 bytes so `_mm256_cvtepu8_epi16` / `unpacklo_epi8` widens
    // directly to `i16` for both block `i` (low lane) and block `i + 1` (high lane).
    let shuf_cb = _mm256_setr_epi8(
        0, -1, 2, -1, 4, -1, 6, -1, 8, -1, 10, -1, 12, -1, 14, -1,
        0, -1, 2, -1, 4, -1, 6, -1, 8, -1, 10, -1, 12, -1, 14, -1,
    );
    let shuf_cr = _mm256_setr_epi8(
        1, -1, 3, -1, 5, -1, 7, -1, 9, -1, 11, -1, 13, -1, 15, -1,
        1, -1, 3, -1, 5, -1, 7, -1, 9, -1, 11, -1, 13, -1, 15, -1,
    );

    let uv_ptr = uv.as_ptr();
    let cb_ptr = out_cb.as_mut_ptr();
    let cr_ptr = out_cr.as_mut_ptr();

    let mut i = 0;
    while i + 1 < blocks {
        let mut r_cb = [_mm256_setzero_si256(); 8];
        let mut r_cr = [_mm256_setzero_si256(); 8];
        // SAFETY: `i + 1 < blocks`, so 32 bytes at `row * uv_stride + 16 * i` hold 8 CbCr pairs
        // for block `i` (low 128b) and 8 CbCr pairs for block `i + 1` (high 128b).
        unsafe {
            let base = uv_ptr.add(16 * i);
            for row in 0..8 {
                let raw = _mm256_loadu_si256(base.add(row * uv_stride).cast());
                r_cb[row] = _mm256_sub_epi16(_mm256_shuffle_epi8(raw, shuf_cb), c128);
                r_cr[row] = _mm256_sub_epi16(_mm256_shuffle_epi8(raw, shuf_cr), c128);
            }
            for (mut r, dst_ptr, masks) in [
                (r_cb, cb_ptr, &mut *masks_cb),
                (r_cr, cr_ptr, &mut *masks_cr),
            ] {
                transpose_8x8_i16_x2(&mut r);
                let row_out = fdct_1d_x2::<11>(r, bias_row);
                let mut t = [_mm256_setzero_si256(); 8];
                for u in 0..8 {
                    t[u] = _mm256_packs_epi32(row_out[u].0, row_out[u].1);
                }
                transpose_8x8_i16_x2(&mut t);
                let col_out = fdct_1d_x2::<17>(t, bias_col);

                let mut pv = [_mm256_setzero_si256(); 8];
                for v in 0..8 {
                    pv[v] = quant_row_x2(col_out[v], v, half_ptr, recip_ptr);
                }
                let dst0 = dst_ptr.add(64 * i);
                let dst1 = dst_ptr.add(64 * (i + 1));
                let mut m0 = 0u64;
                let mut m1 = 0u64;
                macro_rules! emit_zz_pair {
                    ($k:literal, $c0:literal, $c1:literal) => {{
                        let pv0 = zz_chunk::<$c0>(&pv);
                        let pv1 = zz_chunk::<$c1>(&pv);
                        _mm_storeu_si128(dst0.add(8 * $c0).cast(), _mm256_castsi256_si128(pv0));
                        _mm_storeu_si128(
                            dst1.add(8 * $c0).cast(),
                            _mm256_extracti128_si256::<1>(pv0),
                        );
                        _mm_storeu_si128(dst0.add(8 * $c1).cast(), _mm256_castsi256_si128(pv1));
                        _mm_storeu_si128(
                            dst1.add(8 * $c1).cast(),
                            _mm256_extracti128_si256::<1>(pv1),
                        );
                        let z0 = _mm256_cmpeq_epi16(pv0, zero);
                        let z1 = _mm256_cmpeq_epi16(pv1, zero);
                        let m = !(_mm256_movemask_epi8(_mm256_packs_epi16(z0, z1)) as u32);
                        m0 |= u64::from(m & 0xFFFF) << (16 * $k);
                        m1 |= u64::from(m >> 16) << (16 * $k);
                    }};
                }
                emit_zz_pair!(0, 0, 1);
                emit_zz_pair!(1, 2, 3);
                emit_zz_pair!(2, 4, 5);
                emit_zz_pair!(3, 6, 7);
                masks[i] = m0;
                masks[i + 1] = m1;
            }
        }
        i += 2;
    }

    if i < blocks {
        let mut r_cb = [_mm256_setzero_si256(); 8];
        let mut r_cr = [_mm256_setzero_si256(); 8];
        // SAFETY: `i < blocks`, so 16 bytes at `row * uv_stride + 16 * i` hold 8 CbCr pairs.
        unsafe {
            let base = uv_ptr.add(16 * i);
            let shuf_cb128 = _mm256_castsi256_si128(shuf_cb);
            let shuf_cr128 = _mm256_castsi256_si128(shuf_cr);
            let c128_128 = _mm256_castsi256_si128(c128);
            for row in 0..8 {
                let raw = _mm_loadu_si128(base.add(row * uv_stride).cast());
                r_cb[row] = _mm256_castsi128_si256(_mm_sub_epi16(
                    _mm_shuffle_epi8(raw, shuf_cb128),
                    c128_128,
                ));
                r_cr[row] = _mm256_castsi128_si256(_mm_sub_epi16(
                    _mm_shuffle_epi8(raw, shuf_cr128),
                    c128_128,
                ));
            }
            for (mut r, dst_ptr, masks) in [
                (r_cb, cb_ptr, &mut *masks_cb),
                (r_cr, cr_ptr, &mut *masks_cr),
            ] {
                transpose_8x8_i16_x2(&mut r);
                let row_out = fdct_1d_x2::<11>(r, bias_row);
                let mut t = [_mm256_setzero_si256(); 8];
                for u in 0..8 {
                    t[u] = _mm256_packs_epi32(row_out[u].0, row_out[u].1);
                }
                transpose_8x8_i16_x2(&mut t);
                let col_out = fdct_1d_x2::<17>(t, bias_col);

                let mut pv = [_mm256_setzero_si256(); 8];
                for v in 0..8 {
                    pv[v] = quant_row_x2(col_out[v], v, half_ptr, recip_ptr);
                }
                let dst0 = dst_ptr.add(64 * i);
                let mut m0 = 0u64;
                macro_rules! emit_zz_single {
                    ($k:literal, $c0:literal, $c1:literal) => {{
                        let pv0 = zz_chunk::<$c0>(&pv);
                        let pv1 = zz_chunk::<$c1>(&pv);
                        _mm_storeu_si128(dst0.add(8 * $c0).cast(), _mm256_castsi256_si128(pv0));
                        _mm_storeu_si128(dst0.add(8 * $c1).cast(), _mm256_castsi256_si128(pv1));
                        let z0 = _mm256_cmpeq_epi16(pv0, zero);
                        let z1 = _mm256_cmpeq_epi16(pv1, zero);
                        let m = !(_mm256_movemask_epi8(_mm256_packs_epi16(z0, z1)) as u32);
                        m0 |= u64::from(m & 0xFFFF) << (16 * $k);
                    }};
                }
                emit_zz_single!(0, 0, 1);
                emit_zz_single!(1, 2, 3);
                emit_zz_single!(2, 4, 5);
                emit_zz_single!(3, 6, 7);
                masks[i] = m0;
            }
        }
    }
}

/// `GATHER[o][c]`: the shuffle that takes channel `c` of 16 pixels of `BPP` bytes from the `o`th
/// 16 of their bytes (nothing, from those past the pixels).
const fn gather(bpp: usize, offsets: [usize; 3]) -> [[[u8; 16]; 3]; 4] {
    let mut masks = [[[0x80; 16]; 3]; 4];
    let mut c = 0;
    while c < 3 {
        let mut i = 0;
        while i < 16 {
            let at = i * bpp + offsets[c];
            masks[at / 16][c][i] = (at % 16) as u8;
            i += 1;
        }
        c += 1;
    }
    masks
}

/// [`gather`] of each layout.
static GATHER: [[[[u8; 16]; 3]; 4]; 4] = {
    let layouts = [
        ColorLayout::Rgb24,
        ColorLayout::Bgr24,
        ColorLayout::Rgba32,
        ColorLayout::Bgra32,
    ];
    let mut all = [[[[0; 16]; 3]; 4]; 4];
    let mut i = 0;
    while i < 4 {
        all[i] = gather(layouts[i].bytes_per_pixel(), layouts[i].rgb_offsets());
        i += 1;
    }
    all
};

/// The R, G and B of 16 pixels of `bpp` bytes at `src`.
///
/// # Safety
/// `src` holds them.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn load(src: *const u8, bpp: usize, masks: &[[[u8; 16]; 3]; 4]) -> [__m128i; 3] {
    let mut rgb = [_mm_setzero_si128(); 3];
    for (o, masks) in masks[..bpp].iter().enumerate() {
        // SAFETY: the `o`th 16 of the pixels' `16 bpp` bytes, and 16-byte arrays.
        unsafe {
            let v = _mm_loadu_si128(src.add(16 * o).cast());
            for (c, m) in rgb.iter_mut().zip(masks) {
                let m = _mm_loadu_si128(m.as_ptr().cast());
                *c = _mm_or_si128(*c, _mm_shuffle_epi8(v, m));
            }
        }
    }
    rgb
}

/// The luma of 16 pixels ([`crate::jpeg::luma`]), green's factor in two halves.
#[inline]
#[target_feature(enable = "avx2")]
fn luma(rgb: [__m128i; 3]) -> __m128i {
    let [r, g, b] = rgb.map(|v| _mm256_cvtepu8_epi16(v));
    let (rg, gb) = (pair(19595, 19235), pair(19235, 7471));
    let half = _mm256_set1_epi32(1 << 15);
    let sum = |x: __m256i, y: __m256i| {
        let s = _mm256_add_epi32(_mm256_madd_epi16(x, rg), _mm256_madd_epi16(y, gb));
        _mm256_add_epi32(s, half)
    };
    bytes(words::<16>(
        sum(_mm256_unpacklo_epi16(r, g), _mm256_unpacklo_epi16(g, b)),
        sum(_mm256_unpackhi_epi16(r, g), _mm256_unpackhi_epi16(g, b)),
    ))
}

/// The eight 32-bit `a[i] x + b[i] y` of words `a` and `b`.
#[inline]
#[target_feature(enable = "avx2")]
fn weigh(a: __m128i, b: __m128i, (x, y): (i16, i16)) -> __m256i {
    let pairs = _mm256_set_m128i(_mm_unpackhi_epi16(a, b), _mm_unpacklo_epi16(a, b));
    _mm256_madd_epi16(pairs, pair(x, y))
}

/// Eight 32-bit sums with the chroma's bias, shifted right by 18, as bytes.
///
/// # Safety
/// `dst` takes 8 bytes.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn put_chroma(sum: __m256i, dst: *mut u8) {
    let bias = _mm256_set1_epi32((128 << 18) + (1 << 17) - 1);
    let v = _mm256_srai_epi32::<18>(_mm256_add_epi32(sum, bias));
    let v = _mm_packs_epi32(_mm256_castsi256_si128(v), _mm256_extracti128_si256::<1>(v));
    // SAFETY: the caller's 8 bytes.
    unsafe { _mm_storel_epi64(dst.cast(), _mm_packus_epi16(v, v)) };
}

/// [`crate::jpeg::rgb_ycc420_rows`], 16 pixels a step. Returns the pixels done.
///
/// # Safety
/// AVX2 must be available; the rows hold `width` pixels of `layout`, and the chroma rows half as
/// many.
#[allow(clippy::too_many_arguments)]
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn rgb_ycc420_avx2(
    top: &[u8],
    bottom: &[u8],
    y_top: &mut [u8],
    y_bottom: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
    layout: ColorLayout,
) -> usize {
    let bpp = layout.bytes_per_pixel();
    let masks = &GATHER[match layout {
        ColorLayout::Rgb24 => 0,
        ColorLayout::Bgr24 => 1,
        ColorLayout::Rgba32 => 2,
        ColorLayout::Bgra32 => 3,
    }];
    let ones = _mm_set1_epi8(1);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16 of each row, and 8 of each chroma row.
        unsafe {
            let above = load(top.as_ptr().add(16 * bpp * i), bpp, masks);
            let below = load(bottom.as_ptr().add(16 * bpp * i), bpp, masks);
            _mm_storeu_si128(y_top.as_mut_ptr().add(16 * i).cast(), luma(above));
            _mm_storeu_si128(y_bottom.as_mut_ptr().add(16 * i).cast(), luma(below));
            let sum = |c: usize| {
                _mm_add_epi16(
                    _mm_maddubs_epi16(above[c], ones),
                    _mm_maddubs_epi16(below[c], ones),
                )
            };
            let (r, g, b) = (sum(0), sum(1), sum(2));
            let zero = _mm_setzero_si128();
            // 2^15 does not fit a word: -2^15 of the sum's negative.
            let less = |v| _mm_sub_epi16(zero, v);
            let blue = weigh(less(b), zero, (i16::MIN, 0));
            let red = weigh(less(r), zero, (i16::MIN, 0));
            let cbs = _mm256_add_epi32(weigh(r, g, (-11059, -21709)), blue);
            let crs = _mm256_add_epi32(weigh(g, b, (-27439, -5329)), red);
            put_chroma(cbs, cb.as_mut_ptr().add(8 * i));
            put_chroma(crs, cr.as_mut_ptr().add(8 * i));
        }
    }
    width / 16 * 16
}
