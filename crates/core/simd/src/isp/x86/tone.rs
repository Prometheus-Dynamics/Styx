//! The tone curve with AVX2 byte shuffles, bit for bit the table's result.
//!
//! The 4096-entry table interpolates 257 nodes: `out = (n[i] (16 - f) + n[i + 1] f + 8) >> 4`
//! with `i = x >> 4`, `f = x & 15`. Both node lookups are 256-entry byte lookups, done with
//! `vpshufb` (16 entries) in a cascade: sixteen-entry tables `T[k] ^ T[k - 1]` are looked up
//! with the index lowered by 16 at each step, so every step below the index's own block adds a
//! difference that telescopes to `T[block]` and every step above it has the index negative
//! (top bit set), which `vpshufb` turns into 0. The lower and upper 128 entries run as two
//! cascades (the upper one on `i ^ 0x80`) and a blend on the index's top bit picks between
//! them. The interpolation is one `vpmaddubsw` on the (`n[i]`, `n[i + 1]`) byte pairs with the
//! (`16 - f`, `f`) weight pairs. 37 shuffles per 32 pixels against 32 scalar table loads and
//! byte stores: 2x faster on Zen 3.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

/// Cascade tables of one 256-entry lookup: `[k]` holds the lower 128 entries' difference table
/// (`T[k] ^ T[k - 1]`) in the low 128-bit lane and the upper 128 entries' (`T[8 + k] ^ T[8 + k - 1]`)
/// in the high 128-bit lane. Packing both halves into one 256-bit register halves table storage
/// (256 B vs 512 B), removes the per-level `flip` XOR, and lets all 8 tables stay pinned in
/// `ymm` registers across an entire tile with zero table loads inside the pixel loop.
pub(in crate::isp) type Cascade = [[u8; 32]; 8];

/// The cascade tables of `table` (256 entries).
pub(in crate::isp) fn cascade(table: impl Fn(usize) -> u8) -> Cascade {
    core::array::from_fn(|k| {
        core::array::from_fn(|j| {
            let half = j / 16;
            let lane = j % 16;
            let at = |m: usize| table(128 * half + 16 * m + lane);
            if k == 0 { at(0) } else { at(k) ^ at(k - 1) }
        })
    })
}

/// Evaluates one 256-entry cascade table from pre-broadcast byte index vector `orig`
/// (`[i0..15 | i0..15]`), returning the 16 resulting `u8` bytes in sequential order.
///
/// # Safety
/// AVX2 must be available.
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn eval16_idx(
    orig: __m256i,
    t: [__m256i; 8],
    step: __m256i,
    flip_hi: __m256i,
) -> __m128i {
    let mut a = _mm256_xor_si256(orig, flip_hi);
    let mut acc = _mm256_shuffle_epi8(t[0], a);
    a = _mm256_sub_epi8(a, step);
    acc = _mm256_xor_si256(acc, _mm256_shuffle_epi8(t[1], a));
    a = _mm256_sub_epi8(a, step);
    acc = _mm256_xor_si256(acc, _mm256_shuffle_epi8(t[2], a));
    a = _mm256_sub_epi8(a, step);
    acc = _mm256_xor_si256(acc, _mm256_shuffle_epi8(t[3], a));
    a = _mm256_sub_epi8(a, step);
    acc = _mm256_xor_si256(acc, _mm256_shuffle_epi8(t[4], a));
    a = _mm256_sub_epi8(a, step);
    acc = _mm256_xor_si256(acc, _mm256_shuffle_epi8(t[5], a));
    a = _mm256_sub_epi8(a, step);
    acc = _mm256_xor_si256(acc, _mm256_shuffle_epi8(t[6], a));
    a = _mm256_sub_epi8(a, step);
    acc = _mm256_xor_si256(acc, _mm256_shuffle_epi8(t[7], a));
    _mm_blendv_epi8(
        _mm256_castsi256_si128(acc),
        _mm256_extracti128_si256::<1>(acc),
        _mm256_castsi256_si128(orig),
    )
}

/// Loads all 8 packed `[lo_k | hi_k]` cascade vectors for one node array into registers.
///
/// # Safety
/// AVX2 must be available.
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn load_cascade(c: &Cascade) -> [__m256i; 8] {
    let p = c.as_ptr() as *const __m256i;
    // SAFETY: `Cascade` holds 8 contiguous 32-byte vectors.
    unsafe {
        [
            _mm256_loadu_si256(p),
            _mm256_loadu_si256(p.add(1)),
            _mm256_loadu_si256(p.add(2)),
            _mm256_loadu_si256(p.add(3)),
            _mm256_loadu_si256(p.add(4)),
            _mm256_loadu_si256(p.add(5)),
            _mm256_loadu_si256(p.add(6)),
            _mm256_loadu_si256(p.add(7)),
        ]
    }
}

/// Pass 1: clamps `src`, computes byte indices `idx = min(src, 4095) >> 4`, saves them to
/// `idx_out`, and evaluates `nodes[0]` with all 8 cascade vectors pinned in `ymm` registers.
///
/// # Safety
/// AVX2 must be available; `src`, `idx_out`, and `out` hold at least `len` elements and `len % 16 == 0`.
#[target_feature(enable = "avx2")]
#[inline(never)]
unsafe fn eval_tile_first(
    src: *const u16,
    idx_out: *mut u8,
    out: *mut u8,
    c: &Cascade,
    len: usize,
) {
    // SAFETY: caller guarantees `src`, `idx_out`, and `out` hold `len` elements.
    unsafe {
        let step = _mm256_set1_epi8(16);
        let flip_hi = _mm256_set_m128i(_mm_set1_epi8(-128), _mm_setzero_si128());
        let max = _mm256_set1_epi16(4095);
        let t = load_cascade(c);
        let mut j = 0usize;
        while j < len {
            let x = _mm256_min_epu16(_mm256_loadu_si256(src.add(j).cast()), max);
            let i16 = _mm256_srli_epi16::<4>(x);
            let orig = _mm256_permute4x64_epi64::<0xD8>(_mm256_packus_epi16(i16, i16));
            _mm_storeu_si128(idx_out.add(j).cast(), _mm256_castsi256_si128(orig));
            let v = eval16_idx(orig, t, step, flip_hi);
            _mm_storeu_si128(out.add(j).cast(), v);
            j += 16;
        }
    }
}

/// Pass 2: evaluates `nodes[1]` directly from saved `u8` indices `idx_in` (skips `u16` reload,
/// clamp, shift, pack, and cross-lane permute).
///
/// # Safety
/// AVX2 must be available; `idx_in` and `out` hold at least `len` elements and `len % 16 == 0`.
#[target_feature(enable = "avx2")]
#[inline(never)]
unsafe fn eval_tile_idx(
    idx_in: *const u8,
    out: *mut u8,
    c: &Cascade,
    len: usize,
) {
    // SAFETY: caller guarantees `idx_in` and `out` hold `len` elements.
    unsafe {
        let step = _mm256_set1_epi8(16);
        let flip_hi = _mm256_set_m128i(_mm_set1_epi8(-128), _mm_setzero_si128());
        let t = load_cascade(c);
        let mut j = 0usize;
        while j < len {
            let orig = _mm256_broadcastsi128_si256(_mm_loadu_si128(idx_in.add(j).cast()));
            let v = eval16_idx(orig, t, step, flip_hi);
            _mm_storeu_si128(out.add(j).cast(), v);
            j += 16;
        }
    }
}

/// `dst[x] = table(src[x])` for 32 pixels at a time in 2048-pixel L1 tiles; returns pixels done.
///
/// Evaluates `n[i]` (caching byte indices) and `n[i + 1]` in separate spill-free passes with
/// all 8 packed `[lo | hi]` cascade vectors pinned in `ymm` registers (handling 640/1280/1920
/// rows in a single tile), then interpolates 32 pixels per iteration.
///
/// # Safety
/// AVX2 must be available; `src` and `dst` hold `width` samples.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn lut_avx2(
    src: &[u16],
    dst: &mut [u8],
    nodes: &[Cascade; 2],
    width: usize,
) -> usize {
    const TILE: usize = 2048;
    let n = width / 32 * 32;
    assert!(src.len() >= n && dst.len() >= n);
    let mut idx = [0u8; TILE];
    let mut n0 = [0u8; TILE];
    let mut n1 = [0u8; TILE];
    // SAFETY: loads and stores stay within `n <= src.len(), dst.len()` and `TILE`.
    unsafe {
        let max = _mm256_set1_epi16(4095);
        let low4 = _mm256_set1_epi16(15);
        let sixteen = _mm256_set1_epi16(16);
        let eight = _mm256_set1_epi16(8);

        let mut base = 0usize;
        while base < n {
            let len = (n - base).min(TILE);
            let s_base = src.as_ptr().add(base);
            let d_base = dst.as_mut_ptr().add(base);
            let idx_ptr = idx.as_mut_ptr();
            let n0_ptr = n0.as_mut_ptr();
            let n1_ptr = n1.as_mut_ptr();

            eval_tile_first(s_base, idx_ptr, n0_ptr, &nodes[0], len);
            eval_tile_idx(idx_ptr, n1_ptr, &nodes[1], len);

            let mut j = 0usize;
            while j < len {
                let x0 = _mm256_min_epu16(_mm256_loadu_si256(s_base.add(j).cast()), max);
                let x1 = _mm256_min_epu16(_mm256_loadu_si256(s_base.add(j + 16).cast()), max);
                let v0 = _mm256_loadu_si256(n0_ptr.add(j).cast());
                let v1 = _mm256_loadu_si256(n1_ptr.add(j).cast());
                // `v0`/`v1` are in sequential order `[0..15 | 16..31]`, so unpacklo/hi produce
                // `(n0, n1)` pairs aligned with `x0` (0..7, 16..23) and `x1` (8..15, 24..31).
                let p_lo = _mm256_unpacklo_epi8(v0, v1);
                let p_hi = _mm256_unpackhi_epi8(v0, v1);
                // Re-pair `x0` and `x1` as `[x0 0..7 | x0 8..15]` and `[x1 0..7 | x1 8..15]`.
                let f0 = _mm256_and_si256(x0, low4);
                let f1 = _mm256_and_si256(x1, low4);
                let f_lo = _mm256_permute2x128_si256::<0x20>(f0, f1);
                let f_hi = _mm256_permute2x128_si256::<0x31>(f0, f1);
                let w_lo =
                    _mm256_add_epi16(_mm256_sub_epi16(_mm256_slli_epi16::<8>(f_lo), f_lo), sixteen);
                let w_hi =
                    _mm256_add_epi16(_mm256_sub_epi16(_mm256_slli_epi16::<8>(f_hi), f_hi), sixteen);
                let o_lo = _mm256_srli_epi16::<4>(_mm256_add_epi16(
                    _mm256_maddubs_epi16(p_lo, w_lo),
                    eight,
                ));
                let o_hi = _mm256_srli_epi16::<4>(_mm256_add_epi16(
                    _mm256_maddubs_epi16(p_hi, w_hi),
                    eight,
                ));
                let out = _mm256_packus_epi16(o_lo, o_hi);
                _mm256_storeu_si256(d_base.add(j).cast(), out);
                j += 32;
            }

            base += len;
        }
    }
    n
}

/// Byte tables of the octave of `v = x + 32` (as `2 octave`, the low byte of a lookup into
/// 16-bit tables): by `v >> 4` below 256, by `v >> 8` from 256 (entry 0 is 4096 and up).
const OCTAVE_LO: [u8; 16] = [0, 0, 0, 0, 2, 2, 2, 2, 4, 4, 4, 4, 4, 4, 4, 4];
const OCTAVE_HI: [u8; 16] = [12, 6, 8, 8, 10, 10, 10, 10, 12, 12, 12, 12, 12, 12, 12, 12];
/// `2^(14 - e)` for octave `e - 5`.
const SCALE: [i16; 8] = [512, 256, 128, 64, 32, 16, 8, 0];

/// [`crate::isp::poly::PolyTone`] for 32 pixels at a time; returns the pixels done. Each
/// coefficient is a `vpshufb` per half octave and a blend.
///
/// # Safety
/// AVX2 must be available; `src` and `dst` hold `width` samples.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn poly_avx2(
    src: &[u16],
    dst: &mut [u8],
    c: &[[[i16; 8]; 2]; 3],
    width: usize,
) -> usize {
    let n = width / 32 * 32;
    assert!(src.len() >= n && dst.len() >= n);
    // No closures here: they would not inherit `target_feature`.
    // SAFETY: loads of 32 samples and stores of 32 bytes at `i` with `i + 32 <= n`; the
    // tables are 16 and 32 bytes.
    unsafe {
        let lo_t = _mm256_broadcastsi128_si256(_mm_loadu_si128(OCTAVE_LO.as_ptr().cast()));
        let hi_t = _mm256_broadcastsi128_si256(_mm_loadu_si128(OCTAVE_HI.as_ptr().cast()));
        let scale_t = _mm256_broadcastsi128_si256(_mm_loadu_si128(SCALE.as_ptr().cast()));
        // Each coefficient's tables by octave, for the first and the second half.
        let mut k = [[_mm256_setzero_si256(); 2]; 3];
        for (k, c) in k.iter_mut().zip(c) {
            for (k, c) in k.iter_mut().zip(c) {
                *k = _mm256_broadcastsi128_si256(_mm_loadu_si128(c.as_ptr().cast()));
            }
        }
        let max = _mm256_set1_epi16(4095);
        let offset = _mm256_set1_epi16(32);
        // High byte of a lookup index: a zero result.
        let zero_hi = _mm256_set1_epi16(-32768);
        let pair = _mm256_set1_epi16(0x0101);
        let odd = _mm256_set1_epi16(0x0100);
        let below256 = _mm256_set1_epi16(255);
        let one = _mm256_set1_epi16(1 << 14);
        let mid = _mm256_set1_epi16((1 << 13) - 1);
        let round = _mm256_set1_epi16(1024);
        for i in (0..n).step_by(32) {
            let mut r = [_mm256_setzero_si256(); 2];
            for (j, r) in r.iter_mut().enumerate() {
                let p = src.as_ptr().add(i + 16 * j) as *const __m256i;
                let v = _mm256_add_epi16(_mm256_min_epu16(_mm256_loadu_si256(p), max), offset);
                let lo = _mm256_or_si256(_mm256_srli_epi16(v, 4), zero_hi);
                let hi = _mm256_or_si256(_mm256_srli_epi16(v, 8), zero_hi);
                // 2 octave in the low byte.
                let k2 = _mm256_blendv_epi8(
                    _mm256_shuffle_epi8(lo_t, lo),
                    _mm256_shuffle_epi8(hi_t, hi),
                    _mm256_cmpgt_epi16(v, below256),
                );
                let at = _mm256_add_epi16(_mm256_mullo_epi16(k2, pair), odd);
                let scale = _mm256_shuffle_epi8(scale_t, at);
                let t = _mm256_sub_epi16(_mm256_mullo_epi16(v, scale), one);
                // The second half of the octave (t is at most 16632: a signed compare).
                let second = _mm256_cmpgt_epi16(t, mid);
                let mut kc = [_mm256_setzero_si256(); 3];
                for (kc, k) in kc.iter_mut().zip(&k) {
                    *kc = _mm256_blendv_epi8(
                        _mm256_shuffle_epi8(k[0], at),
                        _mm256_shuffle_epi8(k[1], at),
                        second,
                    );
                }
                let inner = _mm256_adds_epi16(kc[1], _mm256_mulhrs_epi16(kc[2], t));
                let y = _mm256_adds_epi16(kc[0], _mm256_mulhrs_epi16(inner, t));
                *r = _mm256_mulhrs_epi16(y, round);
            }
            // [r0 0..8, r1 0..8 | r0 8..16, r1 8..16] as bytes, clamped to 0..=255.
            let out = _mm256_permute4x64_epi64(_mm256_packus_epi16(r[0], r[1]), 0b11_01_10_00);
            _mm256_storeu_si256(dst.as_mut_ptr().add(i) as *mut __m256i, out);
        }
    }
    n
}
