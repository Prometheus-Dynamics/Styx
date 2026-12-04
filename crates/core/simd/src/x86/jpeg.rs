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

/// Exact 8x8 `i32` in-register transpose across eight 256-bit AVX2 vectors.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn transpose_8x8_i32(r: &mut [__m256i; 8]) {
    let t0 = _mm256_unpacklo_epi32(r[0], r[1]);
    let t1 = _mm256_unpackhi_epi32(r[0], r[1]);
    let t2 = _mm256_unpacklo_epi32(r[2], r[3]);
    let t3 = _mm256_unpackhi_epi32(r[2], r[3]);
    let t4 = _mm256_unpacklo_epi32(r[4], r[5]);
    let t5 = _mm256_unpackhi_epi32(r[4], r[5]);
    let t6 = _mm256_unpacklo_epi32(r[6], r[7]);
    let t7 = _mm256_unpackhi_epi32(r[6], r[7]);

    let s0 = _mm256_unpacklo_epi64(t0, t2);
    let s1 = _mm256_unpackhi_epi64(t0, t2);
    let s2 = _mm256_unpacklo_epi64(t1, t3);
    let s3 = _mm256_unpackhi_epi64(t1, t3);
    let s4 = _mm256_unpacklo_epi64(t4, t6);
    let s5 = _mm256_unpackhi_epi64(t4, t6);
    let s6 = _mm256_unpacklo_epi64(t5, t7);
    let s7 = _mm256_unpackhi_epi64(t5, t7);

    r[0] = _mm256_permute2x128_si256::<0x20>(s0, s4);
    r[1] = _mm256_permute2x128_si256::<0x20>(s1, s5);
    r[2] = _mm256_permute2x128_si256::<0x20>(s2, s6);
    r[3] = _mm256_permute2x128_si256::<0x20>(s3, s7);
    r[4] = _mm256_permute2x128_si256::<0x31>(s0, s4);
    r[5] = _mm256_permute2x128_si256::<0x31>(s1, s5);
    r[6] = _mm256_permute2x128_si256::<0x31>(s2, s6);
    r[7] = _mm256_permute2x128_si256::<0x31>(s3, s7);
}

/// 8-wide 1D FDCT butterfly in exact Q14 integer arithmetic, rounding half up with `bias` and
/// arithmetic-shifting right by `SHIFT`.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn fdct_1d<const SHIFT: i32>(x: [__m256i; 8], bias: __m256i) -> [__m256i; 8] {
    let c5793 = _mm256_set1_epi32(5793);
    let c7568 = _mm256_set1_epi32(7568);
    let c3135 = _mm256_set1_epi32(3135);
    let c8035 = _mm256_set1_epi32(8035);
    let c6811 = _mm256_set1_epi32(6811);
    let c4551 = _mm256_set1_epi32(4551);
    let c1598 = _mm256_set1_epi32(1598);

    let e0 = _mm256_add_epi32(x[0], x[7]);
    let e1 = _mm256_add_epi32(x[1], x[6]);
    let e2 = _mm256_add_epi32(x[2], x[5]);
    let e3 = _mm256_add_epi32(x[3], x[4]);

    let o0 = _mm256_sub_epi32(x[0], x[7]);
    let o1 = _mm256_sub_epi32(x[1], x[6]);
    let o2 = _mm256_sub_epi32(x[2], x[5]);
    let o3 = _mm256_sub_epi32(x[3], x[4]);

    let ee0 = _mm256_add_epi32(e0, e3);
    let ee1 = _mm256_add_epi32(e1, e2);
    let eo0 = _mm256_sub_epi32(e0, e3);
    let eo1 = _mm256_sub_epi32(e1, e2);

    let y0 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_mullo_epi32(c5793, _mm256_add_epi32(ee0, ee1)),
        bias,
    ));
    let y4 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_mullo_epi32(c5793, _mm256_sub_epi32(ee0, ee1)),
        bias,
    ));
    let y2 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_add_epi32(
            _mm256_mullo_epi32(c7568, eo0),
            _mm256_mullo_epi32(c3135, eo1),
        ),
        bias,
    ));
    let y6 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_sub_epi32(
            _mm256_mullo_epi32(c3135, eo0),
            _mm256_mullo_epi32(c7568, eo1),
        ),
        bias,
    ));

    let y1 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_add_epi32(
            _mm256_add_epi32(_mm256_mullo_epi32(c8035, o0), _mm256_mullo_epi32(c6811, o1)),
            _mm256_add_epi32(_mm256_mullo_epi32(c4551, o2), _mm256_mullo_epi32(c1598, o3)),
        ),
        bias,
    ));
    let y3 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_sub_epi32(
            _mm256_sub_epi32(_mm256_mullo_epi32(c6811, o0), _mm256_mullo_epi32(c1598, o1)),
            _mm256_add_epi32(_mm256_mullo_epi32(c8035, o2), _mm256_mullo_epi32(c4551, o3)),
        ),
        bias,
    ));
    let y5 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_add_epi32(
            _mm256_sub_epi32(_mm256_mullo_epi32(c4551, o0), _mm256_mullo_epi32(c8035, o1)),
            _mm256_add_epi32(_mm256_mullo_epi32(c1598, o2), _mm256_mullo_epi32(c6811, o3)),
        ),
        bias,
    ));
    let y7 = _mm256_srai_epi32::<SHIFT>(_mm256_add_epi32(
        _mm256_sub_epi32(
            _mm256_sub_epi32(_mm256_mullo_epi32(c1598, o0), _mm256_mullo_epi32(c4551, o1)),
            _mm256_sub_epi32(_mm256_mullo_epi32(c8035, o3), _mm256_mullo_epi32(c6811, o2)),
        ),
        bias,
    ));

    [y0, y1, y2, y3, y4, y5, y6, y7]
}

/// # Safety
/// AVX2 must be available; `band.len() >= 7 * stride + 8 * blocks`, `out.len() >= 64 * blocks`,
/// and every entry of `quant` is non-zero.
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn fdct_quant_avx2(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &[u16; 64],
    out: &mut [i16],
) {
    // Precompute exact 31-bit fixed-point reciprocals once per band.
    // Every FDCT output satisfies |F| <= 1025; for q > 2050 the rounded quotient is always 0.
    // For q in 1..=2050, (a + q/2) * ceil(2^31 / q) >> 31 is bit-exact for all a <= 1025.
    let mut half_rows = [_mm256_setzero_si256(); 8];
    let mut recip_even = [_mm256_setzero_si256(); 8];
    let mut recip_odd = [_mm256_setzero_si256(); 8];
    let mut h_arr = [0i32; 8];
    let mut r_arr = [0u32; 8];
    for v in 0..8 {
        for u in 0..8 {
            let q = quant[v * 8 + u];
            if q <= 2050 {
                h_arr[u] = i32::from(q >> 1);
                r_arr[u] = (((1u64 << 31) + u64::from(q) - 1) / u64::from(q)) as u32;
            } else {
                h_arr[u] = 0;
                r_arr[u] = 0;
            }
        }
        // SAFETY: local 8-element arrays are 32 bytes wide.
        unsafe {
            half_rows[v] = _mm256_loadu_si256(h_arr.as_ptr().cast());
            let r = _mm256_loadu_si256(r_arr.as_ptr().cast());
            recip_even[v] = r;
            recip_odd[v] = _mm256_srli_epi64::<32>(r);
        }
    }

    let c128 = _mm256_set1_epi32(128);
    let bias_row = _mm256_set1_epi32(1 << 10);
    let bias_col = _mm256_set1_epi32(1 << 16);
    let band_ptr = band.as_ptr();
    let out_ptr = out.as_mut_ptr();

    for i in 0..blocks {
        let mut r = [_mm256_setzero_si256(); 8];
        // SAFETY: caller asserted `band.len() >= 7 * stride + 8 * blocks`, so 8 bytes at
        // `row * stride + 8 * i` are readable for row in 0..8.
        unsafe {
            let base = band_ptr.add(8 * i);
            for (row, dst) in r.iter_mut().enumerate() {
                let bytes = _mm_loadl_epi64(base.add(row * stride).cast());
                *dst = _mm256_sub_epi32(_mm256_cvtepu8_epi32(bytes), c128);
            }
            // Transpose so r[c] holds column c across all 8 rows.
            transpose_8x8_i32(&mut r);
            // Row pass across all 8 rows in parallel.
            let mut t = fdct_1d::<11>(r, bias_row);
            // Transpose so t[row] holds row `row` across all 8 frequencies u=0..7.
            transpose_8x8_i32(&mut t);
            // Column pass across all 8 columns in parallel; output is natural row-major.
            let f = fdct_1d::<17>(t, bias_col);

            let dst_base = out_ptr.add(64 * i);
            for v in 0..8 {
                let fv = f[v];
                let sign = _mm256_srai_epi32::<31>(fv);
                let abs = _mm256_abs_epi32(fv);
                let n = _mm256_add_epi32(abs, half_rows[v]);
                let n_odd = _mm256_srli_epi64::<32>(n);
                let pe = _mm256_srli_epi64::<31>(_mm256_mul_epu32(n, recip_even[v]));
                let po = _mm256_srli_epi64::<31>(_mm256_mul_epu32(n_odd, recip_odd[v]));
                let mag = _mm256_blend_epi32::<0xAA>(pe, _mm256_slli_epi64::<32>(po));
                let q = _mm256_sub_epi32(_mm256_xor_si256(mag, sign), sign);
                let lo = _mm256_castsi256_si128(q);
                let hi = _mm256_extracti128_si256::<1>(q);
                let packed = _mm_packs_epi32(lo, hi);
                // SAFETY: caller asserted `out.len() >= 64 * blocks`; storing 8 i16s (16 bytes).
                _mm_storeu_si128(dst_base.add(8 * v).cast(), packed);
            }
        }
    }
}
