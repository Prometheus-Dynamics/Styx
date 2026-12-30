//! Colour-domain kernel bodies (matrix, narrowing, YCbCr) over [`Vx`], instantiated for SSE2 and
//! AVX2, plus the SSSE3 byte-shuffle kernels (RGB interleave, packed RAW unpacking).

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use super::vec::Vx;
use crate::isp::YuvCoeffs;
use styx_format::CfaOrder;

#[inline(always)]
unsafe fn pair<V: Vx>(lo: i16, hi: i16) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe { V::splat32((lo as u16 as u32 | (hi as u16 as u32) << 16) as i32) }
}

#[inline(always)]
pub(super) unsafe fn ccm<V: Vx>(planes: [&mut [u16]; 3], m: &[i16; 9], width: usize) -> usize {
    let [r, g, b] = planes;
    let n = V::BYTES / 2;
    let mut x = 0;
    // SAFETY: loads and stores of `n` lanes at `x` with `x + n <= width`.
    unsafe {
        // No closures, `array::from_fn` or `map` in these bodies: they do not inherit the
        // wrapper's `#[target_feature]`, so intrinsics inside them can stay out-of-line calls.
        let k = [
            V::splat16(m[0]),
            V::splat16(m[1]),
            V::splat16(m[2]),
            V::splat16(m[3]),
            V::splat16(m[4]),
            V::splat16(m[5]),
            V::splat16(m[6]),
            V::splat16(m[7]),
            V::splat16(m[8]),
        ];
        let (lo, hi) = (V::zero(), V::splat16(4095));
        while x + n <= width {
            let px = [
                V::slli16::<3>(V::load(r.as_ptr().add(x).cast())),
                V::slli16::<3>(V::load(g.as_ptr().add(x).cast())),
                V::slli16::<3>(V::load(b.as_ptr().add(x).cast())),
            ];
            let o0 = ccm_out(px, [k[0], k[1], k[2]], lo, hi);
            let o1 = ccm_out(px, [k[3], k[4], k[5]], lo, hi);
            let o2 = ccm_out(px, [k[6], k[7], k[8]], lo, hi);
            V::store(r.as_mut_ptr().add(x).cast(), o0);
            V::store(g.as_mut_ptr().add(x).cast(), o1);
            V::store(b.as_mut_ptr().add(x).cast(), o2);
            x += n;
        }
    }
    x
}

/// One output channel: rounding high-half products, saturating sums, clamped.
#[inline(always)]
unsafe fn ccm_out<V: Vx>(px: [V; 3], k: [V; 3], lo: V, hi: V) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe {
        let s = V::adds_i16(
            V::adds_i16(V::mulhrs(px[0], k[0]), V::mulhrs(px[1], k[1])),
            V::mulhrs(px[2], k[2]),
        );
        V::min_i16(V::max_i16(s, lo), hi)
    }
}

/// `sum(p[i] k[i]) + round` in 16-bit lanes, then `>> 8` (logical) plus `off`, or `>> 7`
/// (arithmetic) plus `off` when `signed`.
#[inline(always)]
unsafe fn dot3<V: Vx>(p: [V; 3], k: &[V; 3], round: V, off: V, signed: bool) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe {
        let s = V::add16(
            V::add16(V::mullo16(p[0], k[0]), V::mullo16(p[1], k[1])),
            V::add16(V::mullo16(p[2], k[2]), round),
        );
        let s = if signed {
            V::srai16::<7>(s)
        } else {
            V::srli16::<8>(s)
        };
        V::add16(s, off)
    }
}

/// Rounded means of 2x2 blocks of bytes from two already-loaded vectors, as 16-bit lanes.
#[inline(always)]
unsafe fn mean4_vecs<V: Vx>(t: V, b: V, low: V, two: V) -> V {
    // SAFETY: a register-only vector operation; feature checked by caller.
    unsafe {
        let s = V::add16(
            V::add16(V::and(t, low), V::srli16::<8>(t)),
            V::add16(V::add16(V::and(b, low), V::srli16::<8>(b)), two),
        );
        V::srli16::<2>(s)
    }
}

/// Rounded means of 2x2 blocks of bytes from two rows, as 16-bit lanes.
#[inline(always)]
unsafe fn mean4<V: Vx>(top: *const u8, bottom: *const u8, low: V, two: V) -> V {
    // SAFETY: the callers guarantee a vector of bytes at both pointers.
    unsafe { mean4_vecs(V::load(top), V::load(bottom), low, two) }
}

/// Luma of `V::BYTES` planar RGB pixels already in registers.
#[inline(always)]
unsafe fn luma_vecs<V: Vx>(px: [V; 3], k: &[V; 3], round: V, off: V, z: V) -> V {
    // SAFETY: a register-only vector operation; feature checked by caller.
    unsafe {
        let lo = [
            V::unpacklo8(px[0], z),
            V::unpacklo8(px[1], z),
            V::unpacklo8(px[2], z),
        ];
        let hi = [
            V::unpackhi8(px[0], z),
            V::unpackhi8(px[1], z),
            V::unpackhi8(px[2], z),
        ];
        V::packus16(
            dot3(lo, k, round, off, false),
            dot3(hi, k, round, off, false),
        )
    }
}

#[inline(always)]
pub(super) unsafe fn narrow<V: Vx>(src: &[u16], dst: &mut [u8], width: usize) -> usize {
    let n = V::BYTES;
    let mut x = 0;
    // SAFETY: `n` samples (two vectors) read and `n` bytes written at `x`, `x + n <= width`.
    unsafe {
        while x + n <= width {
            let a = V::srli16::<4>(V::load(src.as_ptr().add(x).cast()));
            let b = V::srli16::<4>(V::load(src.as_ptr().add(x + n / 2).cast()));
            V::store(dst.as_mut_ptr().add(x), V::fix_pack(V::packus16(a, b)));
            x += n;
        }
    }
    x
}

#[inline(always)]
pub(super) unsafe fn rgb_to_y<V: Vx>(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> usize {
    let n = V::BYTES;
    let mut x = 0;
    // SAFETY: `n` bytes of each plane read and written at `x`, `x + n <= width`.
    unsafe {
        let z = V::zero();
        let k = [
            V::splat16(c.y[0] as i16),
            V::splat16(c.y[1] as i16),
            V::splat16(c.y[2] as i16),
        ];
        let round = V::splat16(128);
        let off = V::splat16(c.y_offset as i16);
        while x + n <= width {
            let px = [
                V::load(planes[0].as_ptr().add(x)),
                V::load(planes[1].as_ptr().add(x)),
                V::load(planes[2].as_ptr().add(x)),
            ];
            V::store(dst.as_mut_ptr().add(x), luma_vecs(px, &k, round, off, z));
            x += n;
        }
    }
    x
}

// Many borrowed rows; grouping them would only rename the scalar oracle's arguments.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(super) unsafe fn rgb_to_uv<V: Vx>(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    let n = V::BYTES / 2;
    let mut i = 0;
    // SAFETY: `2n` bytes of each input row read at `2i`; `2n` (interleaved) or `n` bytes written
    // at `2i` / `i`, with `i + n <= width`.
    unsafe {
        let low = V::splat16(0xFF);
        let two = V::splat16(2);
        let ku = [V::splat16(c.u[0]), V::splat16(c.u[1]), V::splat16(c.u[2])];
        let kv = [V::splat16(c.v[0]), V::splat16(c.v[1]), V::splat16(c.v[2])];
        let (r64, c128) = (V::splat16(64), V::splat16(128));
        while i + n <= width {
            let at = |p: &[u8]| p.as_ptr().add(2 * i);
            let mean = [
                mean4(at(top[0]), at(bottom[0]), low, two),
                mean4(at(top[1]), at(bottom[1]), low, two),
                mean4(at(top[2]), at(bottom[2]), low, two),
            ];
            let cu = dot3(mean, &ku, r64, c128, true);
            let cv = dot3(mean, &kv, r64, c128, true);
            let (cu, cv) = (V::packus16(cu, cu), V::packus16(cv, cv));
            if interleaved {
                V::store(u.as_mut_ptr().add(2 * i), V::unpacklo8(cu, cv));
            } else {
                V::store_half(u.as_mut_ptr().add(i), V::fix_pack(cu));
                V::store_half(v.as_mut_ptr().add(i), V::fix_pack(cv));
            }
            i += n;
        }
    }
    i
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
pub(super) unsafe fn rgb8_pair_to_yuv420<V: Vx>(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    let n = V::BYTES;
    let mut x = 0;
    // SAFETY: `n` bytes of each input row and `y0`/`y1` at `x`; `n` (interleaved) or `n / 2`
    // bytes written to `u`/`v`, with `x + n <= width`.
    unsafe {
        let z = V::zero();
        let ky = [
            V::splat16(c.y[0] as i16),
            V::splat16(c.y[1] as i16),
            V::splat16(c.y[2] as i16),
        ];
        let ku = [V::splat16(c.u[0]), V::splat16(c.u[1]), V::splat16(c.u[2])];
        let kv = [V::splat16(c.v[0]), V::splat16(c.v[1]), V::splat16(c.v[2])];
        let (r128, y_off) = (V::splat16(128), V::splat16(c.y_offset as i16));
        let (low, two) = (V::splat16(0xFF), V::splat16(2));
        let (r64, c128) = (V::splat16(64), V::splat16(128));
        while x + n <= width {
            let t = [
                V::load(top[0].as_ptr().add(x)),
                V::load(top[1].as_ptr().add(x)),
                V::load(top[2].as_ptr().add(x)),
            ];
            let b = [
                V::load(bottom[0].as_ptr().add(x)),
                V::load(bottom[1].as_ptr().add(x)),
                V::load(bottom[2].as_ptr().add(x)),
            ];
            V::store(y0.as_mut_ptr().add(x), luma_vecs(t, &ky, r128, y_off, z));
            V::store(y1.as_mut_ptr().add(x), luma_vecs(b, &ky, r128, y_off, z));
            let mean = [
                mean4_vecs(t[0], b[0], low, two),
                mean4_vecs(t[1], b[1], low, two),
                mean4_vecs(t[2], b[2], low, two),
            ];
            let cu = dot3(mean, &ku, r64, c128, true);
            let cv = dot3(mean, &kv, r64, c128, true);
            let (cu, cv) = (V::packus16(cu, cu), V::packus16(cv, cv));
            if interleaved {
                V::store(u.as_mut_ptr().add(x), V::unpacklo8(cu, cv));
            } else {
                V::store_half(u.as_mut_ptr().add(x / 2), V::fix_pack(cu));
                V::store_half(v.as_mut_ptr().add(x / 2), V::fix_pack(cv));
            }
            x += n;
        }
    }
    x
}

macro_rules! instantiate {
    ($($body:ident => $sse:ident, $avx:ident ($($arg:ident: $ty:ty),*);)*) => {$(
        /// # Safety
        /// SSE2 must be available; slices sized as the dispatcher does.
        #[allow(clippy::too_many_arguments)]
        #[target_feature(enable = "sse2")]
        pub(in crate::isp) unsafe fn $sse($($arg: $ty),*) -> usize {
            // SAFETY: forwarded from the caller.
            unsafe { $body::<__m128i>($($arg),*) }
        }
        /// # Safety
        /// AVX2 must be available; slices sized as the dispatcher does.
        #[allow(clippy::too_many_arguments)]
        #[target_feature(enable = "avx2")]
        pub(in crate::isp) unsafe fn $avx($($arg: $ty),*) -> usize {
            // SAFETY: forwarded from the caller.
            unsafe { $body::<__m256i>($($arg),*) }
        }
    )*};
}

instantiate! {
    narrow => narrow_sse2, narrow_avx2(src: &[u16], dst: &mut [u8], width: usize);
    rgb_to_y => rgb_to_y_sse2, rgb_to_y_avx2(
        planes: [&[u8]; 3], dst: &mut [u8], width: usize, c: &YuvCoeffs);
    rgb_to_uv => rgb_to_uv_sse2, rgb_to_uv_avx2(
        top: [&[u8]; 3], bottom: [&[u8]; 3], u: &mut [u8], v: &mut [u8], width: usize,
        c: &YuvCoeffs, interleaved: bool);
    rgb8_pair_to_yuv420 => rgb8_pair_to_yuv420_sse2, rgb8_pair_to_yuv420_avx2(
        top: [&[u8]; 3], bottom: [&[u8]; 3], y0: &mut [u8], y1: &mut [u8],
        u: &mut [u8], v: &mut [u8], width: usize, c: &YuvCoeffs, interleaved: bool);
}

/// # Safety
/// SSSE3 must be available; planes hold `width` samples.
#[target_feature(enable = "ssse3")]
pub(in crate::isp) unsafe fn ccm_ssse3(
    planes: [&mut [u16]; 3],
    m: &[i16; 9],
    width: usize,
) -> usize {
    // SAFETY: forwarded from the caller.
    unsafe { ccm::<__m128i>(planes, m, width) }
}

/// # Safety
/// AVX2 must be available; planes hold `width` samples.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn ccm_avx2(
    planes: [&mut [u16]; 3],
    m: &[i16; 9],
    width: usize,
) -> usize {
    // SAFETY: forwarded from the caller.
    unsafe { ccm::<__m256i>(planes, m, width) }
}

/// Shuffle masks taking channel `ch` of 16 planar pixels into output block `block` (0..3) of
/// packed RGB24.
const fn interleave_mask(block: usize, ch: usize) -> [u8; 16] {
    let mut m = [0x80u8; 16];
    let mut j = 0;
    while j < 16 {
        let n = block * 16 + j;
        if n % 3 == ch {
            m[j] = (n / 3) as u8;
        }
        j += 1;
    }
    m
}

const INTERLEAVE: [[[u8; 16]; 3]; 3] = {
    let mut t = [[[0u8; 16]; 3]; 3];
    let mut block = 0;
    while block < 3 {
        let mut ch = 0;
        while ch < 3 {
            t[block][ch] = interleave_mask(block, ch);
            ch += 1;
        }
        block += 1;
    }
    t
};

#[inline(always)]
unsafe fn mask(m: &[u8; 16]) -> __m128i {
    // SAFETY: an unaligned 16-byte load of a constant.
    unsafe { _mm_loadu_si128(m.as_ptr().cast()) }
}

/// # Safety
/// SSSE3 must be available; planes hold `width` bytes, `dst` `3 * width`.
#[target_feature(enable = "ssse3")]
pub(in crate::isp) unsafe fn interleave_rgb_ssse3(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes of each plane at `x` and 48 output bytes at `3x`, `x + 16 <= width`.
    unsafe {
        while x + 16 <= width {
            let px = [
                _mm_loadu_si128(planes[0].as_ptr().add(x).cast()),
                _mm_loadu_si128(planes[1].as_ptr().add(x).cast()),
                _mm_loadu_si128(planes[2].as_ptr().add(x).cast()),
            ];
            for (block, masks) in INTERLEAVE.iter().enumerate() {
                let v = _mm_or_si128(
                    _mm_or_si128(
                        _mm_shuffle_epi8(px[0], mask(&masks[0])),
                        _mm_shuffle_epi8(px[1], mask(&masks[1])),
                    ),
                    _mm_shuffle_epi8(px[2], mask(&masks[2])),
                );
                _mm_storeu_si128(dst.as_mut_ptr().add(3 * x + 16 * block).cast(), v);
            }
            x += 16;
        }
    }
    x
}

/// RAW10: byte indexes of each pixel's high bits and of its group's low-bits byte, as 16-bit
/// lanes; the low bits are then isolated by multiplying by `4^(3 - lane)` and shifting.
const RAW10_HIGH: [u8; 16] = [
    0, 0x80, 1, 0x80, 2, 0x80, 3, 0x80, 5, 0x80, 6, 0x80, 7, 0x80, 8, 0x80,
];
const RAW10_HIGH_HI: [u8; 16] = [
    0x80, 0, 0x80, 1, 0x80, 2, 0x80, 3, 0x80, 5, 0x80, 6, 0x80, 7, 0x80, 8,
];
const RAW10_LOW: [u8; 16] = [
    4, 0x80, 4, 0x80, 4, 0x80, 4, 0x80, 9, 0x80, 9, 0x80, 9, 0x80, 9, 0x80,
];
const RAW12_HIGH: [u8; 16] = [
    0, 0x80, 1, 0x80, 3, 0x80, 4, 0x80, 6, 0x80, 7, 0x80, 9, 0x80, 10, 0x80,
];
const RAW12_LOW: [u8; 16] = [
    2, 0x80, 2, 0x80, 5, 0x80, 5, 0x80, 8, 0x80, 8, 0x80, 11, 0x80, 11, 0x80,
];

/// Eight pixels from one 16-byte load (bytes `[0, 10)` or `[0, 12)` used), per 128-bit half.
#[inline(always)]
unsafe fn unpack8<V: Vx>(v: V, raw12: bool) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe {
        if raw12 {
            let high = V::slli16::<4>(V::shuffle_bytes(v, &RAW12_HIGH));
            let low = V::srli16::<4>(V::mullo16(V::shuffle_bytes(v, &RAW12_LOW), pair(16, 1)));
            V::or(high, V::and(low, V::splat16(0xF)))
        } else {
            let high = V::slli16::<2>(V::shuffle_bytes(v, &RAW10_HIGH));
            let low = V::mullo16(
                V::shuffle_bytes(v, &RAW10_LOW),
                V::splat64(64 | 16 << 16 | 4 << 32 | 1 << 48),
            );
            V::or(high, V::and(V::srli16::<6>(low), V::splat16(3)))
        }
    }
}

/// # Safety
/// SSSE3 must be available; `src` holds the packed row, `dst` `width` samples.
#[target_feature(enable = "ssse3")]
pub(in crate::isp) unsafe fn unpack_ssse3(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
    raw12: bool,
) -> usize {
    let step = if raw12 { 12 } else { 10 };
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off` and 8 samples written at `x`, both checked.
    unsafe {
        while x + 8 <= width && off + 16 <= src.len() {
            let v = unpack8::<__m128i>(_mm_loadu_si128(src.as_ptr().add(off).cast()), raw12);
            _mm_storeu_si128(dst.as_mut_ptr().add(x).cast(), v);
            x += 8;
            off += step;
        }
    }
    x
}

/// # Safety
/// AVX2 must be available; as [`unpack_ssse3`].
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn unpack_avx2(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
    raw12: bool,
) -> usize {
    let step = if raw12 { 12 } else { 10 };
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off` and at `off + step`, 16 samples written at `x`.
    unsafe {
        while x + 16 <= width && off + step + 16 <= src.len() {
            let p = src.as_ptr().add(off);
            let v = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(p.cast())),
                _mm_loadu_si128(p.add(step).cast()),
            );
            _mm256_storeu_si256(dst.as_mut_ptr().add(x).cast(), unpack8::<__m256i>(v, raw12));
            x += 16;
            off += 2 * step;
        }
    }
    x
}

/// # Safety
/// SSSE3 must be available; `src` holds the packed RAW10 row, `dst` and `gains` hold `width`
/// samples.
#[target_feature(enable = "ssse3")]
pub(in crate::isp) unsafe fn front_raw10_ssse3(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> usize {
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off`, 8 samples read from `gains` and written to `dst` at `x`.
    unsafe {
        let bl = pair::<__m128i>(black[0] as i16, black[1] as i16);
        while x + 8 <= width && off + 16 <= src.len() {
            let raw = unpack8::<__m128i>(_mm_loadu_si128(src.as_ptr().add(off).cast()), false);
            let shifted = _mm_slli_epi16::<6>(_mm_subs_epu16(raw, bl));
            let g = _mm_loadu_si128(gains.as_ptr().add(x).cast());
            let v = <__m128i as Vx>::min_u16(_mm_mulhi_epu16(shifted, g), 4095);
            _mm_storeu_si128(dst.as_mut_ptr().add(x).cast(), v);
            x += 8;
            off += 10;
        }
    }
    x
}

/// # Safety
/// AVX2 must be available; as [`front_raw10_ssse3`].
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn front_raw10_avx2(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> usize {
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off` and `off + 10`, 16 samples read from `gains` and written to
    // `dst` at `x`.
    unsafe {
        let bl = pair::<__m256i>(black[0] as i16, black[1] as i16);
        let max_work = _mm256_set1_epi16(4095);
        while x + 16 <= width && off + 26 <= src.len() {
            let p = src.as_ptr().add(off);
            let v = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(p.cast())),
                _mm_loadu_si128(p.add(10).cast()),
            );
            let raw = unpack8::<__m256i>(v, false);
            let shifted = _mm256_slli_epi16::<6>(_mm256_subs_epu16(raw, bl));
            let g = _mm256_loadu_si256(gains.as_ptr().add(x).cast());
            let out = _mm256_min_epu16(_mm256_mulhi_epu16(shifted, g), max_work);
            _mm256_storeu_si256(dst.as_mut_ptr().add(x).cast(), out);
            x += 16;
            off += 20;
        }
    }
    x
}

/// Even and odd `u16` samples from 32 samples at `p[0..32]` in lane-local order
/// `[0..4, 8..12 | 4..8, 12..16]` (saves 2 cross-lane `vpermq` per call; adjacent pairs stay intact).
#[inline(always)]
unsafe fn deinterleave_u16x16_lane(p: *const u16) -> (__m256i, __m256i) {
    // SAFETY: caller ensures 32 `u16` samples are readable at `p`.
    unsafe {
        let a = _mm256_loadu_si256(p.cast());
        let b = _mm256_loadu_si256(p.add(16).cast());
        let low = _mm256_set1_epi32(0x0000_FFFF);
        let even = _mm256_packs_epi32(_mm256_and_si256(a, low), _mm256_and_si256(b, low));
        let odd = _mm256_packs_epi32(_mm256_srai_epi32::<16>(a), _mm256_srai_epi32::<16>(b));
        (even, odd)
    }
}

/// Fused half-scale 4:2:0 output for two quad rows (`quad_rgb` + `narrow` + `rgb_to_y` + `rgb_to_uv`).
///
/// # Safety
/// AVX2 must be available; `top0`, `bot0`, `top1`, `bot1` hold `2 * width` 12-bit samples, `y0` and
/// `y1` hold `width` bytes, and `u`/`v` hold `width` (if `interleaved`) or `width / 2` bytes.
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
pub(in crate::isp) unsafe fn quad_rgb_narrow_yuv_avx2(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    // SAFETY: caller guarantees AVX2 and slice lengths.
    unsafe {
        match (pattern, interleaved) {
            (CfaOrder::Rggb, true) => {
                quad_rgb_narrow_yuv_avx2_impl::<0, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Rggb, false) => {
                quad_rgb_narrow_yuv_avx2_impl::<0, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Bggr, true) => {
                quad_rgb_narrow_yuv_avx2_impl::<1, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Bggr, false) => {
                quad_rgb_narrow_yuv_avx2_impl::<1, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Grbg, true) => {
                quad_rgb_narrow_yuv_avx2_impl::<2, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Grbg, false) => {
                quad_rgb_narrow_yuv_avx2_impl::<2, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Gbrg, true) => {
                quad_rgb_narrow_yuv_avx2_impl::<3, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
            (CfaOrder::Gbrg, false) => {
                quad_rgb_narrow_yuv_avx2_impl::<3, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, c)
            }
        }
    }
}

#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn quad_rgb_narrow_yuv_avx2_impl<const CFA: u8, const INTERLEAVED: bool>(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> usize {
    let mut x = 0usize;
    // SAFETY: `x + 16 <= width` keeps 32 `u16` reads in `top0/bot0/top1/bot1`, 16 byte writes in
    // `y0/y1`, and 16 (interleaved) or 8 byte writes in `u/v`.
    unsafe {
        let ky = [
            _mm256_set1_epi16(c.y[0] as i16),
            _mm256_set1_epi16(c.y[1] as i16),
            _mm256_set1_epi16(c.y[2] as i16),
        ];
        let kuv = [
            _mm256_set_m128i(_mm_set1_epi16(c.v[0]), _mm_set1_epi16(c.u[0])),
            _mm256_set_m128i(_mm_set1_epi16(c.v[1]), _mm_set1_epi16(c.u[1])),
            _mm256_set_m128i(_mm_set1_epi16(c.v[2]), _mm_set1_epi16(c.u[2])),
        ];
        let r128 = _mm256_set1_epi16(128);
        let y_off = _mm256_set1_epi16(c.y_offset as i16);
        let max4095 = _mm256_set1_epi16(4095);
        let ones = _mm256_set1_epi16(1);
        let two32 = _mm256_set1_epi32(2);
        let r64 = _mm256_set1_epi16(64);

        let y_perm = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        let uv_shuf = _mm256_setr_epi8(
            0, 1, 4, 5, 2, 3, 6, 7, -1, -1, -1, -1, -1, -1, -1, -1,
            0, 1, 4, 5, 2, 3, 6, 7, -1, -1, -1, -1, -1, -1, -1, -1,
        );

        while x + 16 <= width {
            let (te0, to0) = deinterleave_u16x16_lane(top0.as_ptr().add(2 * x));
            let (be0, bo0) = deinterleave_u16x16_lane(bot0.as_ptr().add(2 * x));
            // Clamp to 4095 before `>> 4` so `_mm256_avg_epu16` keeps its `vpavgw` lowering and the
            // shifted 8-bit lanes stay in `0..=255` without a second `min(..., 255)`.
            let (r0_16, g0_16, b0_16) = match CFA {
                0 => (te0, _mm256_avg_epu16(to0, be0), bo0),
                1 => (bo0, _mm256_avg_epu16(to0, be0), te0),
                2 => (to0, _mm256_avg_epu16(te0, bo0), be0),
                _ => (be0, _mm256_avg_epu16(te0, bo0), to0),
            };
            let r0 = _mm256_srli_epi16::<4>(_mm256_min_epu16(r0_16, max4095));
            let g0 = _mm256_srli_epi16::<4>(_mm256_min_epu16(g0_16, max4095));
            let b0 = _mm256_srli_epi16::<4>(_mm256_min_epu16(b0_16, max4095));

            let (te1, to1) = deinterleave_u16x16_lane(top1.as_ptr().add(2 * x));
            let (be1, bo1) = deinterleave_u16x16_lane(bot1.as_ptr().add(2 * x));
            let (r1_16, g1_16, b1_16) = match CFA {
                0 => (te1, _mm256_avg_epu16(to1, be1), bo1),
                1 => (bo1, _mm256_avg_epu16(to1, be1), te1),
                2 => (to1, _mm256_avg_epu16(te1, bo1), be1),
                _ => (be1, _mm256_avg_epu16(te1, bo1), to1),
            };
            let r1 = _mm256_srli_epi16::<4>(_mm256_min_epu16(r1_16, max4095));
            let g1 = _mm256_srli_epi16::<4>(_mm256_min_epu16(g1_16, max4095));
            let b1 = _mm256_srli_epi16::<4>(_mm256_min_epu16(b1_16, max4095));

            let y0_16 = dot3::<__m256i>([r0, g0, b0], &ky, r128, y_off, false);
            let y1_16 = dot3::<__m256i>([r1, g1, b1], &ky, r128, y_off, false);
            let y_pack = _mm256_permutevar8x32_epi32(_mm256_packus_epi16(y0_16, y1_16), y_perm);
            _mm_storeu_si128(y0.as_mut_ptr().add(x).cast(), _mm256_castsi256_si128(y_pack));
            _mm_storeu_si128(
                y1.as_mut_ptr().add(x).cast(),
                _mm256_extracti128_si256::<1>(y_pack),
            );

            let rm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(r0, r1), ones),
                two32,
            ));
            let gm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(g0, g1), ones),
                two32,
            ));
            let bm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(b0, b1), ones),
                two32,
            ));
            // `vpermq 0xD8` after `packs_epi32(x, x)` mirrors all 8 words across both 128-bit lanes,
            // letting a single 256-bit `dot3` compute U in lane 0 and V in lane 1 simultaneously.
            let rm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(rm32, rm32));
            let gm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(gm32, gm32));
            let bm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(bm32, bm32));

            let uv16 = dot3::<__m256i>([rm_dup, gm_dup, bm_dup], &kuv, r64, r128, true);
            let uv_pack = _mm256_shuffle_epi8(_mm256_packus_epi16(uv16, uv16), uv_shuf);
            let cu = _mm256_castsi256_si128(uv_pack);
            let cv = _mm256_extracti128_si256::<1>(uv_pack);
            if INTERLEAVED {
                _mm_storeu_si128(u.as_mut_ptr().add(x).cast(), _mm_unpacklo_epi8(cu, cv));
            } else {
                _mm_storel_epi64(u.as_mut_ptr().add(x / 2).cast(), cu);
                _mm_storel_epi64(v.as_mut_ptr().add(x / 2).cast(), cv);
            }
            x += 16;
        }
    }
    x
}

/// Applies a 4096-entry `u8` tone LUT to 16 `u16` lanes clamped to `0..=4095` (zero OOB risk).
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn lookup16_avx2(v: __m256i, lut: &[u8; 4096]) -> __m256i {
    let mut idx = [0u16; 16];
    let mut out = [0u16; 16];
    // SAFETY: `idx` holds 16 `u16` lanes; clamping to 4095 guarantees `lut[idx]` is in bounds.
    unsafe {
        let clamped = _mm256_min_epu16(v, _mm256_set1_epi16(4095));
        _mm256_storeu_si256(idx.as_mut_ptr().cast(), clamped);
        for k in 0..16 {
            out[k] = u16::from(lut[idx[k] as usize]);
        }
        _mm256_loadu_si256(out.as_ptr().cast())
    }
}

/// # Safety
/// AVX2 must be available; `top0/bot0/top1/bot1` hold `2 * width` samples, `y0/y1` hold `width`
/// bytes, and `u/v` hold `width` (interleaved) or `width / 2` bytes.
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
pub(in crate::isp) unsafe fn quad_rgb_lut_yuv_avx2(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    pattern: CfaOrder,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    // SAFETY: caller guarantees AVX2 and slice lengths.
    unsafe {
        match (pattern, interleaved) {
            (CfaOrder::Rggb, true) => {
                quad_rgb_lut_yuv_avx2_impl::<0, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
            (CfaOrder::Rggb, false) => {
                quad_rgb_lut_yuv_avx2_impl::<0, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
            (CfaOrder::Bggr, true) => {
                quad_rgb_lut_yuv_avx2_impl::<1, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
            (CfaOrder::Bggr, false) => {
                quad_rgb_lut_yuv_avx2_impl::<1, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
            (CfaOrder::Grbg, true) => {
                quad_rgb_lut_yuv_avx2_impl::<2, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
            (CfaOrder::Grbg, false) => {
                quad_rgb_lut_yuv_avx2_impl::<2, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
            (CfaOrder::Gbrg, true) => {
                quad_rgb_lut_yuv_avx2_impl::<3, true>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
            (CfaOrder::Gbrg, false) => {
                quad_rgb_lut_yuv_avx2_impl::<3, false>(top0, bot0, top1, bot1, y0, y1, u, v, width, lut, c)
            }
        }
    }
}

#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn quad_rgb_lut_yuv_avx2_impl<const CFA: u8, const INTERLEAVED: bool>(
    top0: &[u16],
    bot0: &[u16],
    top1: &[u16],
    bot1: &[u16],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
) -> usize {
    let mut x = 0usize;
    // SAFETY: `x + 16 <= width` keeps 32 `u16` reads in `top0/bot0/top1/bot1`, 16 byte writes in
    // `y0/y1`, and 16 (interleaved) or 8 byte writes in `u/v`.
    unsafe {
        let ky = [
            _mm256_set1_epi16(c.y[0] as i16),
            _mm256_set1_epi16(c.y[1] as i16),
            _mm256_set1_epi16(c.y[2] as i16),
        ];
        let kuv = [
            _mm256_set_m128i(_mm_set1_epi16(c.v[0]), _mm_set1_epi16(c.u[0])),
            _mm256_set_m128i(_mm_set1_epi16(c.v[1]), _mm_set1_epi16(c.u[1])),
            _mm256_set_m128i(_mm_set1_epi16(c.v[2]), _mm_set1_epi16(c.u[2])),
        ];
        let r128 = _mm256_set1_epi16(128);
        let y_off = _mm256_set1_epi16(c.y_offset as i16);
        let ones = _mm256_set1_epi16(1);
        let two32 = _mm256_set1_epi32(2);
        let r64 = _mm256_set1_epi16(64);
        let y_perm = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        let uv_shuf = _mm256_setr_epi8(
            0, 1, 4, 5, 2, 3, 6, 7, -1, -1, -1, -1, -1, -1, -1, -1,
            0, 1, 4, 5, 2, 3, 6, 7, -1, -1, -1, -1, -1, -1, -1, -1,
        );

        while x + 16 <= width {
            let (te0, to0) = deinterleave_u16x16_lane(top0.as_ptr().add(2 * x));
            let (be0, bo0) = deinterleave_u16x16_lane(bot0.as_ptr().add(2 * x));
            let (r0_16, g0_16, b0_16) = match CFA {
                0 => (te0, _mm256_avg_epu16(to0, be0), bo0),
                1 => (bo0, _mm256_avg_epu16(to0, be0), te0),
                2 => (to0, _mm256_avg_epu16(te0, bo0), be0),
                _ => (be0, _mm256_avg_epu16(te0, bo0), to0),
            };
            let r0 = lookup16_avx2(r0_16, lut);
            let g0 = lookup16_avx2(g0_16, lut);
            let b0 = lookup16_avx2(b0_16, lut);

            let (te1, to1) = deinterleave_u16x16_lane(top1.as_ptr().add(2 * x));
            let (be1, bo1) = deinterleave_u16x16_lane(bot1.as_ptr().add(2 * x));
            let (r1_16, g1_16, b1_16) = match CFA {
                0 => (te1, _mm256_avg_epu16(to1, be1), bo1),
                1 => (bo1, _mm256_avg_epu16(to1, be1), te1),
                2 => (to1, _mm256_avg_epu16(te1, bo1), be1),
                _ => (be1, _mm256_avg_epu16(te1, bo1), to1),
            };
            let r1 = lookup16_avx2(r1_16, lut);
            let g1 = lookup16_avx2(g1_16, lut);
            let b1 = lookup16_avx2(b1_16, lut);

            let y0_16 = dot3::<__m256i>([r0, g0, b0], &ky, r128, y_off, false);
            let y1_16 = dot3::<__m256i>([r1, g1, b1], &ky, r128, y_off, false);
            let y_pack = _mm256_permutevar8x32_epi32(_mm256_packus_epi16(y0_16, y1_16), y_perm);
            _mm_storeu_si128(y0.as_mut_ptr().add(x).cast(), _mm256_castsi256_si128(y_pack));
            _mm_storeu_si128(
                y1.as_mut_ptr().add(x).cast(),
                _mm256_extracti128_si256::<1>(y_pack),
            );

            let rm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(r0, r1), ones),
                two32,
            ));
            let gm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(g0, g1), ones),
                two32,
            ));
            let bm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(b0, b1), ones),
                two32,
            ));
            let rm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(rm32, rm32));
            let gm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(gm32, gm32));
            let bm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(bm32, bm32));

            let uv16 = dot3::<__m256i>([rm_dup, gm_dup, bm_dup], &kuv, r64, r128, true);
            let uv_pack = _mm256_shuffle_epi8(_mm256_packus_epi16(uv16, uv16), uv_shuf);
            let cu = _mm256_castsi256_si128(uv_pack);
            let cv = _mm256_extracti128_si256::<1>(uv_pack);
            if INTERLEAVED {
                _mm_storeu_si128(u.as_mut_ptr().add(x).cast(), _mm_unpacklo_epi8(cu, cv));
            } else {
                _mm_storel_epi64(u.as_mut_ptr().add(x / 2).cast(), cu);
                _mm_storel_epi64(v.as_mut_ptr().add(x / 2).cast(), cv);
            }
            x += 16;
        }
    }
    x
}

/// Fused full-scale bilinear demosaic + 4096-entry tone LUT + 4:2:0 YUV output (16 pixels/iter).
///
/// # Safety
/// AVX2 must be available; each row in `rows` holds `width + 2` samples, `y0/y1` hold `width`
/// bytes, and `u/v` hold `width` (interleaved) or `width / 2` bytes.
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
pub(in crate::isp) unsafe fn bilinear_lut_yuv420_avx2(
    rows: [&[u16]; 4],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    kind0: crate::isp::RowKind,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) -> usize {
    let [r0, r1, r2, r3] = rows;
    let mut x = 0usize;
    // SAFETY: `x + 16 <= width` keeps reads at `x..x+18` within `width + 2`.
    unsafe {
        let ky = [
            _mm256_set1_epi16(c.y[0] as i16),
            _mm256_set1_epi16(c.y[1] as i16),
            _mm256_set1_epi16(c.y[2] as i16),
        ];
        let kuv = [
            _mm256_set_m128i(_mm_set1_epi16(c.v[0]), _mm_set1_epi16(c.u[0])),
            _mm256_set_m128i(_mm_set1_epi16(c.v[1]), _mm_set1_epi16(c.u[1])),
            _mm256_set_m128i(_mm_set1_epi16(c.v[2]), _mm_set1_epi16(c.u[2])),
        ];
        let r128 = _mm256_set1_epi16(128);
        let y_off = _mm256_set1_epi16(c.y_offset as i16);
        let ones = _mm256_set1_epi16(1);
        let two32 = _mm256_set1_epi32(2);
        let r64 = _mm256_set1_epi16(64);
        // Sequential pixel order: `packus_epi16(y0, y1)` yields `[y0[0..8], y1[0..8] | y0[8..16], y1[8..16]]`.
        let y_perm = _mm256_setr_epi32(0, 1, 4, 5, 2, 3, 6, 7);
        let uv_shuf = _mm256_setr_epi8(
            0, 1, 2, 3, 4, 5, 6, 7, -1, -1, -1, -1, -1, -1, -1, -1,
            0, 1, 2, 3, 4, 5, 6, 7, -1, -1, -1, -1, -1, -1, -1, -1,
        );
        // Alternating mask selecting even lanes (0xFFFF) vs odd lanes (0x0000).
        let even_mask = _mm256_set1_epi32(0x0000_FFFF);
        let gmask0 = if kind0.green_even {
            even_mask
        } else {
            _mm256_set1_epi32(0xFFFF_0000u32 as i32)
        };
        let gmask1 = _mm256_xor_si256(gmask0, _mm256_set1_epi32(-1));

        let demosaic_row = |up: *const u16, cur: *const u16, dn: *const u16, gmask: __m256i, x_is_red: bool| {
            let ul = _mm256_loadu_si256(up.cast());
            let uc = _mm256_loadu_si256(up.add(1).cast());
            let ur = _mm256_loadu_si256(up.add(2).cast());
            let cl = _mm256_loadu_si256(cur.cast());
            let cc = _mm256_loadu_si256(cur.add(1).cast());
            let cr = _mm256_loadu_si256(cur.add(2).cast());
            let dl = _mm256_loadu_si256(dn.cast());
            let dc = _mm256_loadu_si256(dn.add(1).cast());
            let dr = _mm256_loadu_si256(dn.add(2).cast());

            let h_avg = _mm256_avg_epu16(cl, cr);
            let v_avg = _mm256_avg_epu16(uc, dc);
            // Exact `(h + vv + 2) >> 2`: `((cl + cr) + (uc + dc) + 2) >> 2` in u16 (values <= 4095 => sum <= 16382).
            let hv_avg = _mm256_srli_epi16::<2>(_mm256_add_epi16(
                _mm256_add_epi16(_mm256_add_epi16(cl, cr), _mm256_add_epi16(uc, dc)),
                _mm256_set1_epi16(2),
            ));
            let d_avg = _mm256_srli_epi16::<2>(_mm256_add_epi16(
                _mm256_add_epi16(_mm256_add_epi16(ul, ur), _mm256_add_epi16(dl, dr)),
                _mm256_set1_epi16(2),
            ));
            let gv = _mm256_blendv_epi8(hv_avg, cc, gmask);
            let xv = _mm256_blendv_epi8(cc, h_avg, gmask);
            let yv = _mm256_blendv_epi8(d_avg, v_avg, gmask);
            let (rv, bv) = if x_is_red { (xv, yv) } else { (yv, xv) };
            (
                lookup16_avx2(rv, lut),
                lookup16_avx2(gv, lut),
                lookup16_avx2(bv, lut),
            )
        };

        while x + 16 <= width {
            let (ra, ga, ba) = demosaic_row(
                r0.as_ptr().add(x),
                r1.as_ptr().add(x),
                r2.as_ptr().add(x),
                gmask0,
                kind0.x_is_red,
            );
            let (rb, gb, bb) = demosaic_row(
                r1.as_ptr().add(x),
                r2.as_ptr().add(x),
                r3.as_ptr().add(x),
                gmask1,
                !kind0.x_is_red,
            );

            let y0_16 = dot3::<__m256i>([ra, ga, ba], &ky, r128, y_off, false);
            let y1_16 = dot3::<__m256i>([rb, gb, bb], &ky, r128, y_off, false);
            let y_pack = _mm256_permutevar8x32_epi32(_mm256_packus_epi16(y0_16, y1_16), y_perm);
            _mm_storeu_si128(y0.as_mut_ptr().add(x).cast(), _mm256_castsi256_si128(y_pack));
            _mm_storeu_si128(
                y1.as_mut_ptr().add(x).cast(),
                _mm256_extracti128_si256::<1>(y_pack),
            );

            let rm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(ra, rb), ones),
                two32,
            ));
            let gm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(ga, gb), ones),
                two32,
            ));
            let bm32 = _mm256_srli_epi32::<2>(_mm256_add_epi32(
                _mm256_madd_epi16(_mm256_add_epi16(ba, bb), ones),
                two32,
            ));
            let rm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(rm32, rm32));
            let gm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(gm32, gm32));
            let bm_dup = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(bm32, bm32));

            let uv16 = dot3::<__m256i>([rm_dup, gm_dup, bm_dup], &kuv, r64, r128, true);
            let uv_pack = _mm256_shuffle_epi8(_mm256_packus_epi16(uv16, uv16), uv_shuf);
            let cu = _mm256_castsi256_si128(uv_pack);
            let cv = _mm256_extracti128_si256::<1>(uv_pack);
            if interleaved {
                _mm_storeu_si128(u.as_mut_ptr().add(x).cast(), _mm_unpacklo_epi8(cu, cv));
            } else {
                _mm_storel_epi64(u.as_mut_ptr().add(x / 2).cast(), cu);
                _mm_storel_epi64(v.as_mut_ptr().add(x / 2).cast(), cv);
            }
            x += 16;
        }
    }
    x
}

/// Eight RAW10 pixels unpacked directly into top-aligned 16-bit LE (`sample << 6`), per 128-bit
/// half: high bytes land straight in bits 15..8 and low 2 bits land straight in bits 7..6.
#[inline(always)]
unsafe fn unpack8_raw10_hi<V: Vx>(v: V) -> V {
    // SAFETY: a register-only vector operation; feature checked by caller.
    unsafe {
        let high = V::shuffle_bytes(v, &RAW10_HIGH_HI);
        let low = V::mullo16(
            V::shuffle_bytes(v, &RAW10_LOW),
            V::splat64(64 | 16 << 16 | 4 << 32 | 1 << 48),
        );
        V::or(high, V::and(low, V::splat16(0x00C0)))
    }
}

/// # Safety
/// SSSE3 must be available; `src` holds the packed row, `dst` `width * 2` bytes.
#[target_feature(enable = "ssse3")]
pub(in crate::isp) unsafe fn unpack_raw10_hi_le_ssse3(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> usize {
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off` and 16 bytes written at `2 * x`, both checked.
    unsafe {
        while x + 8 <= width && off + 16 <= src.len() {
            let v = unpack8_raw10_hi::<__m128i>(_mm_loadu_si128(src.as_ptr().add(off).cast()));
            _mm_storeu_si128(dst.as_mut_ptr().add(x * 2).cast(), v);
            x += 8;
            off += 10;
        }
    }
    x
}

/// # Safety
/// AVX2 must be available; as [`unpack_raw10_hi_le_ssse3`].
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn unpack_raw10_hi_le_avx2(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> usize {
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off` and `off + 10`, 32 bytes written at `2 * x`, all checked.
    unsafe {
        while x + 16 <= width && off + 26 <= src.len() {
            let p = src.as_ptr().add(off);
            let v = _mm256_inserti128_si256::<1>(
                _mm256_castsi128_si256(_mm_loadu_si128(p.cast())),
                _mm_loadu_si128(p.add(10).cast()),
            );
            _mm256_storeu_si256(
                dst.as_mut_ptr().add(x * 2).cast(),
                unpack8_raw10_hi::<__m256i>(v),
            );
            x += 16;
            off += 20;
        }
    }
    x
}

/// # Safety
/// SSE2 must be available; `src` holds `width` bytes, `dst` `width * 2` bytes.
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn widen_u8_hi_sse2(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes read at `x` and 32 bytes written at `2 * x`, `x + 16 <= width`.
    unsafe {
        let zero = _mm_setzero_si128();
        while x + 16 <= width {
            let v = _mm_loadu_si128(src.as_ptr().add(x).cast());
            _mm_storeu_si128(
                dst.as_mut_ptr().add(x * 2).cast(),
                _mm_unpacklo_epi8(zero, v),
            );
            _mm_storeu_si128(
                dst.as_mut_ptr().add(x * 2 + 16).cast(),
                _mm_unpackhi_epi8(zero, v),
            );
            x += 16;
        }
    }
    x
}

/// # Safety
/// AVX2 must be available; `src` holds `width` bytes, `dst` `width * 2` bytes.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn widen_u8_hi_avx2(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes read at `x` and 32 bytes written at `2 * x`, `x + 16 <= width`.
    unsafe {
        while x + 16 <= width {
            let v = _mm_loadu_si128(src.as_ptr().add(x).cast());
            let wide = _mm256_slli_epi16::<8>(_mm256_cvtepu8_epi16(v));
            _mm256_storeu_si256(dst.as_mut_ptr().add(x * 2).cast(), wide);
            x += 16;
        }
    }
    x
}

#[inline(always)]
unsafe fn shl_u16_le<V: Vx>(src: &[u16], dst: &mut [u8], shift: u32, width: usize) -> usize {
    let n = V::BYTES / 2;
    let mut x = 0;
    // SAFETY: `n` samples read at `x` and `2 * n` bytes written at `2 * x`, `x + n <= width`.
    unsafe {
        let count = _mm_cvtsi32_si128((shift & 15) as i32);
        while x + n <= width {
            let v = V::sll16(V::load(src.as_ptr().add(x).cast()), count);
            V::store(dst.as_mut_ptr().add(x * 2), v);
            x += n;
        }
    }
    x
}

/// # Safety
/// SSE2 must be available; `src` holds `width` samples, `dst` `width * 2` bytes.
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn shl_u16_le_sse2(
    src: &[u16],
    dst: &mut [u8],
    shift: u32,
    width: usize,
) -> usize {
    // SAFETY: forwarded from the caller.
    unsafe { shl_u16_le::<__m128i>(src, dst, shift, width) }
}

/// # Safety
/// AVX2 must be available; `src` holds `width` samples, `dst` `width * 2` bytes.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn shl_u16_le_avx2(
    src: &[u16],
    dst: &mut [u8],
    shift: u32,
    width: usize,
) -> usize {
    // SAFETY: forwarded from the caller.
    unsafe { shl_u16_le::<__m256i>(src, dst, shift, width) }
}
