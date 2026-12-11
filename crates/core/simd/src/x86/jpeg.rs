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
