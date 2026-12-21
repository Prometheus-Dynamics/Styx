//! Mosaic-domain kernel bodies (front end, demosaic, luma, quads), written once over [`Vx`] and
//! instantiated for SSE2 and AVX2. Each returns the pixels it wrote, a multiple of the lane
//! count, from the start of the row; slices are sized by the dispatcher.

#[cfg(target_arch = "x86")]
use core::arch::x86::*;
#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::*;

use super::vec::Vx;
use crate::isp::RowKind;
use styx_format::CfaOrder;

/// u16 lanes per vector.
const fn lanes<V: Vx>() -> usize {
    V::BYTES / 2
}

#[inline(always)]
unsafe fn ld<V: Vx>(p: &[u16], i: usize) -> V {
    // SAFETY: the callers keep `i + lanes` within `p`.
    unsafe { V::load(p.as_ptr().add(i).cast()) }
}

#[inline(always)]
unsafe fn st<V: Vx>(p: &mut [u16], i: usize, v: V) {
    // SAFETY: the callers keep `i + lanes` within `p`.
    unsafe { V::store(p.as_mut_ptr().add(i).cast(), v) }
}

/// A 16-bit pair `(lo, hi)` broadcast to every 32-bit lane.
#[inline(always)]
unsafe fn pair<V: Vx>(lo: i16, hi: i16) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe { V::splat32((lo as u16 as u32 | (hi as u16 as u32) << 16) as i32) }
}

/// All-ones in the lanes of green columns (lane parity equals column parity: x starts even).
#[inline(always)]
unsafe fn green_mask<V: Vx>(kind: RowKind) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe {
        if kind.green_even {
            pair(-1, 0)
        } else {
            pair(0, -1)
        }
    }
}

#[inline(always)]
pub(super) unsafe fn front<V: Vx>(
    row: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    shift: u32,
    width: usize,
) -> usize {
    let n = lanes::<V>();
    let mut x = 0;
    // SAFETY: loads and stores of `n` lanes at `x`, with `x + n <= width`.
    unsafe {
        let bl = pair::<V>(black[0] as i16, black[1] as i16);
        let count = _mm_cvtsi32_si128(shift as i32);
        while x + n <= width {
            let v = V::sll16(V::subs_u16(ld(row, x), bl), count);
            let v = V::min_u16(V::mulhi_u16(v, ld(gains, x)), 4095);
            st(row, x, v);
            x += n;
        }
    }
    x
}

#[inline(always)]
unsafe fn store_rgb<V: Vx>(out: &mut [&mut [u16]; 3], x: usize, kind: RowKind, g: V, xv: V, yv: V) {
    let (r, b) = if kind.x_is_red { (xv, yv) } else { (yv, xv) };
    // SAFETY: the callers keep `x + lanes` within the output rows.
    unsafe {
        st(out[0], x, r);
        st(out[1], x, g);
        st(out[2], x, b);
    }
}

#[inline(always)]
pub(super) unsafe fn demosaic_bilinear<V: Vx>(
    rows: [&[u16]; 3],
    mut out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> usize {
    let [up, cur, dn] = rows;
    let n = lanes::<V>();
    let mut x = 0;
    // SAFETY: input rows hold `width + 2` samples, so loads at `x + 2` of `n` lanes stay inside
    // while `x + n <= width`; outputs hold `width`.
    unsafe {
        let mask = green_mask::<V>(kind);
        let two = V::splat16(2);
        while x + n <= width {
            let (l, c, r) = (ld::<V>(cur, x), ld::<V>(cur, x + 1), ld::<V>(cur, x + 2));
            let (u, d) = (ld::<V>(up, x + 1), ld::<V>(dn, x + 1));
            let h = V::add16(l, r);
            let v = V::add16(u, d);
            let diag = V::add16(
                V::add16(ld(up, x), ld(up, x + 2)),
                V::add16(ld(dn, x), ld(dn, x + 2)),
            );
            let g_cross = V::srli16::<2>(V::add16(V::add16(h, v), two));
            let y_diag = V::srli16::<2>(V::add16(diag, two));
            let g = V::select(mask, c, g_cross);
            let xv = V::select(mask, V::avg_u16(l, r), c);
            let yv = V::select(mask, V::avg_u16(u, d), y_diag);
            store_rgb(&mut out, x, kind, g, xv, yv);
            x += n;
        }
    }
    x
}

/// `clamp((a0 wa0 + a1 wa1 + b0 wb0 + b1 wb1 + 8) >> 4, 0, 4095)` per 16-bit lane, in 32 bits.
#[inline(always)]
unsafe fn mix<V: Vx>(a: (V, V), wa: V, b: (V, V), wb: V) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe {
        let eight = V::splat32(8);
        let lo = V::add32(
            V::add32(
                V::madd16(V::unpacklo16(a.0, a.1), wa),
                V::madd16(V::unpacklo16(b.0, b.1), wb),
            ),
            eight,
        );
        let hi = V::add32(
            V::add32(
                V::madd16(V::unpackhi16(a.0, a.1), wa),
                V::madd16(V::unpackhi16(b.0, b.1), wb),
            ),
            eight,
        );
        let v = V::packs32(V::srai32::<4>(lo), V::srai32::<4>(hi));
        V::min_i16(V::max_i16(v, V::zero()), V::splat16(4095))
    }
}

#[inline(always)]
pub(super) unsafe fn demosaic_mhc<V: Vx>(
    rows: [&[u16]; 5],
    mut out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> usize {
    let [u2, u1, c0, d1, d2] = rows;
    let n = lanes::<V>();
    let mut x = 0;
    // SAFETY: input rows hold `width + 4` samples, so loads at `x + 4` of `n` lanes stay inside
    // while `x + n <= width`; outputs hold `width`.
    unsafe {
        let mask = green_mask::<V>(kind);
        let zero = V::zero();
        while x + n <= width {
            let c = ld::<V>(c0, x + 2);
            let far_h = V::add16(ld(c0, x), ld(c0, x + 4));
            let far_v = V::add16(ld(u2, x + 2), ld(d2, x + 2));
            let near_h = V::add16(ld(c0, x + 1), ld(c0, x + 3));
            let near_v = V::add16(ld(u1, x + 2), ld(d1, x + 2));
            let diag = V::add16(
                V::add16(ld(u1, x + 1), ld(u1, x + 3)),
                V::add16(ld(d1, x + 1), ld(d1, x + 3)),
            );
            // Green sites: X along the row, Y across it.
            let xs = mix(
                (c, near_h),
                pair(10, 8),
                (V::add16(far_h, diag), far_v),
                pair(-2, 1),
            );
            let ys = mix(
                (c, near_v),
                pair(10, 8),
                (V::add16(far_v, diag), far_h),
                pair(-2, 1),
            );
            // Red / blue sites: green, and the opposite colour from the diagonals.
            let far = V::add16(far_h, far_v);
            let gs = mix(
                (c, V::add16(near_h, near_v)),
                pair(8, 4),
                (far, zero),
                pair(-2, 0),
            );
            let y2 = mix((c, diag), pair(12, 4), (far, zero), pair(-3, 0));
            let g = V::select(mask, c, gs);
            let xv = V::select(mask, xs, c);
            let yv = V::select(mask, ys, y2);
            store_rgb(&mut out, x, kind, g, xv, yv);
            x += n;
        }
    }
    x
}

/// The opposite colour's offset at a red or blue site (a multiple of four): its quarter-unit
/// value lies in -24570..=40950, which plus this fits 16 unsigned bits, so wrapping 16-bit
/// arithmetic carries it exactly.
const EDGE_OFFSET: i16 = 24576;

/// `|a - b|` of signed 16-bit lanes whose difference fits.
#[inline(always)]
unsafe fn absdiff<V: Vx>(a: V, b: V) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe { V::sub16(V::max_i16(a, b), V::min_i16(a, b)) }
}

/// `(a + b) >> 1` without the sum: `(a >> 1) + (b >> 1) + (a & b & 1)`, arithmetic shifts.
#[inline(always)]
unsafe fn floor_avg<V: Vx>(a: V, b: V) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe {
        let carry = V::and(V::and(a, b), V::splat16(1));
        V::add16(V::add16(V::srai16::<1>(a), V::srai16::<1>(b)), carry)
    }
}

/// `a` where `lt`, `b` where `gt`, their floor mean where neither (the scalar's three-way pick).
#[inline(always)]
unsafe fn pick<V: Vx>(lt: V, gt: V, a: V, b: V, mean: V) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe { V::select(lt, a, V::select(gt, b, mean)) }
}

/// Quarter units to a sample: `clamp((v + 2) >> 2, 0, 4095)`.
#[inline(always)]
unsafe fn quarter<V: Vx>(v: V) -> V {
    // SAFETY: a register-only vector operation; the feature it needs is the one the calling leaf was entered under, checked by the dispatcher.
    unsafe {
        let q = V::srai16::<2>(V::add16(v, V::splat16(2)));
        V::min_i16(V::max_i16(q, V::zero()), V::splat16(4095))
    }
}

/// See [`crate::isp::scalar::demosaic_edge_row`]: the same integers in 16-bit lanes. The
/// green and gradient terms fit signed 16 bits; the opposite colour carries
/// [`EDGE_OFFSET`], its mean of two is the unsigned floor mean and its quarter loses
/// `EDGE_OFFSET / 4` with unsigned saturation, which is the clamp at 0.
#[inline(always)]
pub(super) unsafe fn demosaic_edge<V: Vx>(
    rows: [&[u16]; 5],
    mut out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> usize {
    let [u2, u1, c0, d1, d2] = rows;
    let n = lanes::<V>();
    let mut x = 0;
    // SAFETY: as `demosaic_mhc`.
    unsafe {
        let mask = green_mask::<V>(kind);
        let one = V::splat16(1);
        while x + n <= width {
            let c = ld::<V>(c0, x + 2);
            let (w2, w1, e1, e2) = (ld::<V>(c0, x), ld(c0, x + 1), ld(c0, x + 3), ld(c0, x + 4));
            let (n2, n1, s1, s2) = (
                ld::<V>(u2, x + 2),
                ld(u1, x + 2),
                ld(d1, x + 2),
                ld(d2, x + 2),
            );
            let c2 = V::slli16::<1>(c);
            let gh4 = V::sub16(
                V::add16(V::slli16::<1>(V::add16(w1, e1)), c2),
                V::add16(w2, e2),
            );
            let gv4 = V::sub16(
                V::add16(V::slli16::<1>(V::add16(n1, s1)), c2),
                V::add16(n2, s2),
            );
            let dh = V::add16(V::add16(absdiff(w2, c), absdiff(e2, c)), absdiff(w1, e1));
            let dv = V::add16(V::add16(absdiff(n2, c), absdiff(s2, c)), absdiff(n1, s1));
            let g4 = pick(
                V::cmplt_i16(dh, dv),
                V::cmplt_i16(dv, dh),
                gh4,
                gv4,
                floor_avg(gh4, gv4),
            );
            let (nw1, ne1, sw1, se1) = (
                ld::<V>(u1, x + 1),
                ld(u1, x + 3),
                ld(d1, x + 1),
                ld(d1, x + 3),
            );
            let g_sum = V::add16(V::add16(w1, e1), V::add16(n1, s1));
            let base = V::sub16(V::add16(g4, V::splat16(EDGE_OFFSET)), g_sum);
            let y1 = V::add16(base, V::slli16::<1>(V::add16(nw1, se1)));
            let y2 = V::add16(base, V::slli16::<1>(V::add16(ne1, sw1)));
            let d_1 = V::add16(
                V::slli16::<1>(absdiff(nw1, se1)),
                absdiff(V::add16(w1, n1), V::add16(e1, s1)),
            );
            let d_2 = V::add16(
                V::slli16::<1>(absdiff(ne1, sw1)),
                absdiff(V::add16(e1, n1), V::add16(w1, s1)),
            );
            let mean = V::add16(
                V::add16(V::srli16::<1>(y1), V::srli16::<1>(y2)),
                V::and(V::and(y1, y2), one),
            );
            let y4 = pick(V::cmplt_i16(d_1, d_2), V::cmplt_i16(d_2, d_1), y1, y2, mean);
            let q = V::srli16::<2>(V::add16(y4, V::splat16(2)));
            let yq = V::min_i16(
                V::subs_u16(q, V::splat16(EDGE_OFFSET / 4)),
                V::splat16(4095),
            );
            let g = V::select(mask, c, quarter(g4));
            let xv = V::select(mask, quarter(gh4), c);
            let yv = V::select(mask, quarter(gv4), yq);
            store_rgb(&mut out, x, kind, g, xv, yv);
            x += n;
        }
    }
    x
}

/// `up + 2 cur + dn` at `i`.
#[inline(always)]
unsafe fn vsum<V: Vx>([up, cur, dn]: [&[u16]; 3], i: usize) -> V {
    // SAFETY: the callers keep `i + lanes` within the rows.
    unsafe {
        V::add16(
            V::add16(ld::<V>(up, i), ld::<V>(dn, i)),
            V::slli16::<1>(ld::<V>(cur, i)),
        )
    }
}

/// Rounded quarter of the quad sums of `lanes` samples of `top` and `bottom` at `j`, in 32 bits.
#[inline(always)]
unsafe fn quad_sums<V: Vx>(top: &[u16], bottom: &[u16], j: usize) -> V {
    // SAFETY: the callers keep `j + lanes` within both rows.
    unsafe {
        let ones = V::splat16(1);
        let s = V::add32(
            V::madd16(ld::<V>(top, j), ones),
            V::madd16(ld::<V>(bottom, j), ones),
        );
        V::srai32::<2>(V::add32(s, V::splat32(2)))
    }
}

#[inline(always)]
pub(super) unsafe fn bayer_luma<V: Vx>(rows: [&[u16]; 3], dst: &mut [u16], width: usize) -> usize {
    let n = lanes::<V>();
    let mut x = 0;
    // SAFETY: as `demosaic_bilinear`.
    unsafe {
        let eight = V::splat16(8);
        while x + n <= width {
            let (a, b, c) = (
                vsum::<V>(rows, x),
                vsum::<V>(rows, x + 1),
                vsum::<V>(rows, x + 2),
            );
            let s = V::add16(V::add16(a, c), V::slli16::<1>(b));
            st(dst, x, V::srli16::<4>(V::add16(s, eight)));
            x += n;
        }
    }
    x
}

/// Even and odd samples of `2 * lanes` samples at `i`, each in sample order.
#[inline(always)]
unsafe fn deinterleave<V: Vx>(p: &[u16], i: usize) -> (V, V) {
    // SAFETY: the callers keep `i + 2 * lanes` within `p`; samples are 12-bit, so the signed
    // packs never saturate.
    unsafe {
        let (a, b) = (ld::<V>(p, i), ld::<V>(p, i + lanes::<V>()));
        let low = pair::<V>(-1, 0);
        let even = V::fix_pack(V::packs32(V::and(a, low), V::and(b, low)));
        let odd = V::fix_pack(V::packs32(V::srai32::<16>(a), V::srai32::<16>(b)));
        (even, odd)
    }
}

#[inline(always)]
pub(super) unsafe fn quad_rgb<V: Vx>(
    top: &[u16],
    bottom: &[u16],
    out: [&mut [u16]; 3],
    width: usize,
    pattern: CfaOrder,
) -> usize {
    let [r, g, b] = out;
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: inputs hold `2 * width` samples, outputs `width`; `i + n <= width`.
    unsafe {
        while i + n <= width {
            let (te, to) = deinterleave::<V>(top, 2 * i);
            let (be, bo) = deinterleave::<V>(bottom, 2 * i);
            let (rv, gv, bv) = match pattern {
                CfaOrder::Rggb => (te, V::avg_u16(to, be), bo),
                CfaOrder::Bggr => (bo, V::avg_u16(to, be), te),
                CfaOrder::Grbg => (to, V::avg_u16(te, bo), be),
                CfaOrder::Gbrg => (be, V::avg_u16(te, bo), to),
            };
            st(r, i, rv);
            st(g, i, gv);
            st(b, i, bv);
            i += n;
        }
    }
    i
}

#[inline(always)]
pub(super) unsafe fn quad_luma<V: Vx>(
    top: &[u16],
    bottom: &[u16],
    dst: &mut [u16],
    width: usize,
) -> usize {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: as `quad_rgb`.
    unsafe {
        while i + n <= width {
            let (a, b) = (
                quad_sums::<V>(top, bottom, 2 * i),
                quad_sums::<V>(top, bottom, 2 * i + n),
            );
            let v = V::fix_pack(V::packs32(a, b));
            st(dst, i, v);
            i += n;
        }
    }
    i
}

/// Histogram bins of quad luma, `(y << 4) * bins >> 16` (`y << 4` fits 16 bits for 12-bit
/// samples).
#[inline(always)]
pub(super) unsafe fn luma_bins<V: Vx>(
    rgb: [&[u16]; 3],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> usize {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: `n` lanes of each row at `i`, `i + n <= width`.
    unsafe {
        let (two, k) = (V::splat16(2), V::splat16(bins as i16));
        while i + n <= width {
            let (r, g, b) = (ld::<V>(rgb[0], i), ld::<V>(rgb[1], i), ld::<V>(rgb[2], i));
            let y = V::srli16::<2>(V::add16(V::add16(r, b), V::add16(V::slli16::<1>(g), two)));
            st(dst, i, V::mulhi_u16(V::slli16::<4>(y), k));
            i += n;
        }
    }
    i
}

/// Histogram bins of monochrome quad luma, `(y << 4) * bins >> 16` (`y << 4` fits 16 bits for
/// 12-bit samples).
#[inline(always)]
pub(super) unsafe fn mono_luma_bins<V: Vx>(
    luma: &[u16],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> usize {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: `n` lanes of `luma` read and written to `dst` at `i`, `i + n <= width`.
    unsafe {
        let k = V::splat16(bins as i16);
        while i + n <= width {
            let y = ld::<V>(luma, i);
            st(dst, i, V::mulhi_u16(V::slli16::<4>(y), k));
            i += n;
        }
    }
    i
}

/// Q15 vertical lens-shading gain interpolation: `a[i] + (((b[i] - a[i]) * f_q15) >> 15)` for
/// `1 <= f_q15 <= 32767` (values are biased by `-32768` so signed `_mm*_madd_epi16` covers full
/// unsigned `u16` range without overflow).
#[inline(always)]
pub(super) unsafe fn lsc_lerp<V: Vx>(
    a: &[u16],
    b: &[u16],
    dst: &mut [u16],
    f_q15: u16,
    width: usize,
) -> usize {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: `n` lanes of `a` and `b` read and written to `dst` at `i`, `i + n <= width`.
    unsafe {
        let weights = pair::<V>((32768 - f_q15) as i16, f_q15 as i16);
        let bias = V::splat16(i16::MIN);
        while i + n <= width {
            let va = V::sub16(ld::<V>(a, i), bias);
            let vb = V::sub16(ld::<V>(b, i), bias);
            let lo = V::srai32::<15>(V::madd16(V::unpacklo16(va, vb), weights));
            let hi = V::srai32::<15>(V::madd16(V::unpackhi16(va, vb), weights));
            st(dst, i, V::add16(V::packs32(lo, hi), bias));
            i += n;
        }
    }
    i
}

/// Sums of the 32-bit lanes of `v`.
#[inline(always)]
unsafe fn hsum32<V: Vx>(v: V) -> u32 {
    let mut lanes = [0u32; 8];
    // SAFETY: `lanes` holds 32 bytes, at least one vector.
    unsafe { V::store(lanes.as_mut_ptr().cast(), v) };
    lanes[..V::BYTES / 4]
        .iter()
        .fold(0u32, |a, &b| a.wrapping_add(b))
}

#[inline(always)]
unsafe fn zone_sums<V: Vx>(rgb: [&[u16]; 3], width: usize, sat: u16) -> (usize, [u32; 5]) {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: `n` lanes of each row at `i`, `i + n <= width`; samples are 12-bit, so signed
    // 16-bit compares and pair sums are exact.
    unsafe {
        let ones = V::splat16(1);
        let (sat, two) = (V::splat16(sat as i16), V::splat16(2));
        let z = V::zero();
        let (mut rs, mut gs, mut bs, mut cnt, mut ls) = (z, z, z, z, z);
        while i + n <= width {
            let (r, g, b) = (ld::<V>(rgb[0], i), ld::<V>(rgb[1], i), ld::<V>(rgb[2], i));
            let max = V::max_i16(V::max_i16(r, g), b);
            let keep = V::cmplt_i16(max, sat);
            rs = V::add32(rs, V::madd16(V::and(r, keep), ones));
            gs = V::add32(gs, V::madd16(V::and(g, keep), ones));
            bs = V::add32(bs, V::madd16(V::and(b, keep), ones));
            cnt = V::add32(cnt, V::madd16(V::and(keep, ones), ones));
            let y = V::srli16::<2>(V::add16(V::add16(r, b), V::add16(V::slli16::<1>(g), two)));
            ls = V::add32(ls, V::madd16(y, ones));
            i += n;
        }
        (
            i,
            [hsum32(rs), hsum32(gs), hsum32(bs), hsum32(cnt), hsum32(ls)],
        )
    }
}

/// # Safety
/// SSE2 must be available; rows hold `width` 12-bit samples.
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn zone_sums_sse2(
    rgb: [&[u16]; 3],
    width: usize,
    sat: u16,
) -> (usize, [u32; 5]) {
    // SAFETY: forwarded from the caller.
    unsafe { zone_sums::<__m128i>(rgb, width, sat) }
}

/// # Safety
/// AVX2 must be available; rows hold `width` 12-bit samples.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn zone_sums_avx2(
    rgb: [&[u16]; 3],
    width: usize,
    sat: u16,
) -> (usize, [u32; 5]) {
    // SAFETY: forwarded from the caller.
    unsafe { zone_sums::<__m256i>(rgb, width, sat) }
}

#[inline(always)]
unsafe fn zone_sums_and_bins<V: Vx>(
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 5]) {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: `n` lanes of each row and `dst_bins` at `i`, `i + n <= width`; samples are 12-bit,
    // so signed 16-bit compares and pair sums are exact, and `(y << 4) * bins >> 16 == (y * bins) >> 12`
    // for all `y <= 4095` and `bins <= 4096`.
    unsafe {
        let ones = V::splat16(1);
        let (sat, two) = (V::splat16(sat as i16), V::splat16(2));
        let k = V::splat16(bins as i16);
        let z = V::zero();
        let (mut rs, mut gs, mut bs, mut cnt, mut ls) = (z, z, z, z, z);
        while i + n <= width {
            let (r, g, b) = (ld::<V>(rgb[0], i), ld::<V>(rgb[1], i), ld::<V>(rgb[2], i));
            let max = V::max_i16(V::max_i16(r, g), b);
            let keep = V::cmplt_i16(max, sat);
            rs = V::add32(rs, V::madd16(V::and(r, keep), ones));
            gs = V::add32(gs, V::madd16(V::and(g, keep), ones));
            bs = V::add32(bs, V::madd16(V::and(b, keep), ones));
            cnt = V::add32(cnt, V::madd16(V::and(keep, ones), ones));
            let y = V::srli16::<2>(V::add16(V::add16(r, b), V::add16(V::slli16::<1>(g), two)));
            ls = V::add32(ls, V::madd16(y, ones));
            st(dst_bins, i, V::mulhi_u16(V::slli16::<4>(y), k));
            i += n;
        }
        (
            i,
            [hsum32(rs), hsum32(gs), hsum32(bs), hsum32(cnt), hsum32(ls)],
        )
    }
}

/// # Safety
/// SSE2 must be available; rows and `dst_bins` hold `width` 12-bit samples.
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn zone_sums_and_bins_sse2(
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 5]) {
    // SAFETY: forwarded from the caller.
    unsafe { zone_sums_and_bins::<__m128i>(rgb, dst_bins, bins, width, sat) }
}

/// # Safety
/// AVX2 must be available; rows and `dst_bins` hold `width` 12-bit samples.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn zone_sums_and_bins_avx2(
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 5]) {
    // SAFETY: forwarded from the caller.
    unsafe { zone_sums_and_bins::<__m256i>(rgb, dst_bins, bins, width, sat) }
}

#[inline(always)]
unsafe fn mono_zone_sums_and_bins<V: Vx>(
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 3]) {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: `n` lanes of `luma` and `dst_bins` at `i`, `i + n <= width`.
    unsafe {
        let ones = V::splat16(1);
        let sat = V::splat16(sat as i16);
        let k = V::splat16(bins as i16);
        let z = V::zero();
        let (mut ks, mut cnt, mut ls) = (z, z, z);
        while i + n <= width {
            let y = ld::<V>(luma, i);
            let keep = V::cmplt_i16(y, sat);
            ks = V::add32(ks, V::madd16(V::and(y, keep), ones));
            cnt = V::add32(cnt, V::madd16(V::and(keep, ones), ones));
            ls = V::add32(ls, V::madd16(y, ones));
            st(dst_bins, i, V::mulhi_u16(V::slli16::<4>(y), k));
            i += n;
        }
        (i, [hsum32(ks), hsum32(cnt), hsum32(ls)])
    }
}

/// # Safety
/// SSE2 must be available; `luma` and `dst_bins` hold `width` 12-bit samples.
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn mono_zone_sums_and_bins_sse2(
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 3]) {
    // SAFETY: forwarded from the caller.
    unsafe { mono_zone_sums_and_bins::<__m128i>(luma, dst_bins, bins, width, sat) }
}

/// # Safety
/// AVX2 must be available; `luma` and `dst_bins` hold `width` 12-bit samples.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn mono_zone_sums_and_bins_avx2(
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 3]) {
    // SAFETY: forwarded from the caller.
    unsafe { mono_zone_sums_and_bins::<__m256i>(luma, dst_bins, bins, width, sat) }
}

#[inline(always)]
unsafe fn mono_zone_sums<V: Vx>(luma: &[u16], width: usize, sat: u16) -> (usize, [u32; 3]) {
    let n = lanes::<V>();
    let mut i = 0;
    // SAFETY: `n` lanes of `luma` at `i`, `i + n <= width`; samples are 12-bit, so signed 16-bit
    // compares and pair sums are exact.
    unsafe {
        let ones = V::splat16(1);
        let sat = V::splat16(sat as i16);
        let z = V::zero();
        let (mut ks, mut cnt, mut ls) = (z, z, z);
        while i + n <= width {
            let y = ld::<V>(luma, i);
            let keep = V::cmplt_i16(y, sat);
            ks = V::add32(ks, V::madd16(V::and(y, keep), ones));
            cnt = V::add32(cnt, V::madd16(V::and(keep, ones), ones));
            ls = V::add32(ls, V::madd16(y, ones));
            i += n;
        }
        (i, [hsum32(ks), hsum32(cnt), hsum32(ls)])
    }
}

/// # Safety
/// SSE2 must be available; `luma` holds `width` 12-bit samples.
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn mono_zone_sums_sse2(
    luma: &[u16],
    width: usize,
    sat: u16,
) -> (usize, [u32; 3]) {
    // SAFETY: forwarded from the caller.
    unsafe { mono_zone_sums::<__m128i>(luma, width, sat) }
}

/// # Safety
/// AVX2 must be available; `luma` holds `width` 12-bit samples.
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn mono_zone_sums_avx2(
    luma: &[u16],
    width: usize,
    sat: u16,
) -> (usize, [u32; 3]) {
    // SAFETY: forwarded from the caller.
    unsafe { mono_zone_sums::<__m256i>(luma, width, sat) }
}

macro_rules! instantiate {
    ($($body:ident => $sse:ident, $avx:ident ($($arg:ident: $ty:ty),*);)*) => {$(
        /// # Safety
        /// SSE2 must be available; slices sized as the dispatcher does.
        #[target_feature(enable = "sse2")]
        pub(in crate::isp) unsafe fn $sse($($arg: $ty),*) -> usize {
            // SAFETY: forwarded from the caller.
            unsafe { $body::<__m128i>($($arg),*) }
        }
        /// # Safety
        /// AVX2 must be available; slices sized as the dispatcher does.
        #[target_feature(enable = "avx2")]
        pub(in crate::isp) unsafe fn $avx($($arg: $ty),*) -> usize {
            // SAFETY: forwarded from the caller.
            unsafe { $body::<__m256i>($($arg),*) }
        }
    )*};
}

instantiate! {
    front => front_sse2, front_avx2(
        row: &mut [u16], black: [u16; 2], gains: &[u16], shift: u32, width: usize);
    demosaic_bilinear => demosaic_bilinear_sse2, demosaic_bilinear_avx2(
        rows: [&[u16]; 3], out: [&mut [u16]; 3], width: usize, kind: RowKind);
    demosaic_mhc => demosaic_mhc_sse2, demosaic_mhc_avx2(
        rows: [&[u16]; 5], out: [&mut [u16]; 3], width: usize, kind: RowKind);
    demosaic_edge => demosaic_edge_sse2, demosaic_edge_avx2(
        rows: [&[u16]; 5], out: [&mut [u16]; 3], width: usize, kind: RowKind);
    bayer_luma => bayer_luma_sse2, bayer_luma_avx2(
        rows: [&[u16]; 3], dst: &mut [u16], width: usize);
    quad_rgb => quad_rgb_sse2, quad_rgb_avx2(
        top: &[u16], bottom: &[u16], out: [&mut [u16]; 3], width: usize, pattern: CfaOrder);
    quad_luma => quad_luma_sse2, quad_luma_avx2(
        top: &[u16], bottom: &[u16], dst: &mut [u16], width: usize);
    luma_bins => luma_bins_sse2, luma_bins_avx2(
        rgb: [&[u16]; 3], dst: &mut [u16], bins: u16, width: usize);
    mono_luma_bins => mono_luma_bins_sse2, mono_luma_bins_avx2(
        luma: &[u16], dst: &mut [u16], bins: u16, width: usize);
    lsc_lerp => lsc_lerp_sse2, lsc_lerp_avx2(
        a: &[u16], b: &[u16], dst: &mut [u16], f_q15: u16, width: usize);
}

/// Luma of 8-bit source rows for output columns `base .. base + dst.len()`, as the NEON leaf
/// (`super::super::neon::bayer_luma_u8`): 8 outputs a step.
///
/// # Safety
/// As the NEON leaf's contract; SSE2 must be available (the caller checked it).
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn bayer_luma_u8_sse2(
    rows: [&[u8]; 3],
    base: usize,
    dst: &mut [u16],
) -> usize {
    let [up, cur, dn] = rows;
    let m = dst.len();
    let mut i = 0;
    let zero = _mm_setzero_si128();
    // SAFETY: 8 bytes loaded at each column of the contract (the loads read `c ..= c + 7`, all
    // inside the rows); 8 outputs stored at `i`, `i + 8 <= m`.
    unsafe {
        // Column sums of 8 lanes from column `c`, widened: up + 2 cur + dn.
        let col = |p_up: *const u8, p_cur: *const u8, p_dn: *const u8, c: usize| {
            let u = _mm_unpacklo_epi8(_mm_loadl_epi64(p_up.add(c).cast()), zero);
            let d = _mm_unpacklo_epi8(_mm_loadl_epi64(p_dn.add(c).cast()), zero);
            let r = _mm_unpacklo_epi8(_mm_loadl_epi64(p_cur.add(c).cast()), zero);
            _mm_add_epi16(_mm_add_epi16(u, d), _mm_slli_epi16::<1>(r))
        };
        let (pu, pc, pd) = (up.as_ptr(), cur.as_ptr(), dn.as_ptr());
        while i + 8 <= m {
            let c = base + i;
            let left = col(pu, pc, pd, c - 1);
            let centre = col(pu, pc, pd, c);
            let right = col(pu, pc, pd, c + 1);
            let s = _mm_add_epi16(_mm_add_epi16(left, right), _mm_slli_epi16::<1>(centre));
            _mm_storeu_si128(dst.as_mut_ptr().add(i).cast(), s);
            i += 8;
        }
    }
    i
}

/// Quad luma of 8-bit rows: `4 V` per quad (see `scalar::quad_luma_u8_row`), 8 a step.
///
/// # Safety
/// `top` and `bottom` hold `2 * width` bytes and `dst` `width` values; SSE2 is available.
#[target_feature(enable = "sse2")]
pub(in crate::isp) unsafe fn quad_luma_u8_sse2(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u16],
    width: usize,
) -> usize {
    let mut i = 0;
    let low = _mm_set1_epi16(0x00FF);
    // SAFETY: 16 bytes of each input at `2 i` and 8 outputs at `i`, with `i + 8 <= width`.
    unsafe {
        while i + 8 <= width {
            let t = _mm_loadu_si128(top.as_ptr().add(2 * i).cast());
            let b = _mm_loadu_si128(bottom.as_ptr().add(2 * i).cast());
            // Even bytes (left column) and odd bytes (right column) as 16-bit lanes.
            let sum = |v: __m128i| _mm_add_epi16(_mm_and_si128(v, low), _mm_srli_epi16::<8>(v));
            let s = _mm_add_epi16(sum(t), sum(b));
            _mm_storeu_si128(dst.as_mut_ptr().add(i).cast(), _mm_slli_epi16::<2>(s));
            i += 8;
        }
    }
    i
}

/// [`bayer_luma_u8_sse2`] with 256-bit vectors (16 outputs a step; the bytes widen with
/// `vpmovzxbw`).
///
/// # Safety
/// As [`bayer_luma_u8_sse2`]; AVX2 must be available (the caller checked it).
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn bayer_luma_u8_avx2(
    rows: [&[u8]; 3],
    base: usize,
    dst: &mut [u16],
) -> usize {
    let [up, cur, dn] = rows;
    let m = dst.len();
    let mut i = 0;
    // SAFETY: 16 bytes loaded at each column of the contract (`c ..= c + 15`, inside the rows);
    // 16 outputs stored at `i`, `i + 16 <= m`.
    unsafe {
        let col = |p_up: *const u8, p_cur: *const u8, p_dn: *const u8, c: usize| {
            let u = _mm256_cvtepu8_epi16(_mm_loadu_si128(p_up.add(c).cast()));
            let d = _mm256_cvtepu8_epi16(_mm_loadu_si128(p_dn.add(c).cast()));
            let r = _mm256_cvtepu8_epi16(_mm_loadu_si128(p_cur.add(c).cast()));
            _mm256_add_epi16(_mm256_add_epi16(u, d), _mm256_slli_epi16::<1>(r))
        };
        let (pu, pc, pd) = (up.as_ptr(), cur.as_ptr(), dn.as_ptr());
        while i + 16 <= m {
            let c = base + i;
            let left = col(pu, pc, pd, c - 1);
            let centre = col(pu, pc, pd, c);
            let right = col(pu, pc, pd, c + 1);
            let s = _mm256_add_epi16(
                _mm256_add_epi16(left, right),
                _mm256_slli_epi16::<1>(centre),
            );
            _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), s);
            i += 16;
        }
    }
    i
}

/// [`quad_luma_u8_sse2`] with 256-bit vectors: 16 quads a step.
///
/// # Safety
/// As [`quad_luma_u8_sse2`]; AVX2 must be available (the caller checked it).
#[target_feature(enable = "avx2")]
pub(in crate::isp) unsafe fn quad_luma_u8_avx2(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u16],
    width: usize,
) -> usize {
    let mut i = 0;
    let low = _mm256_set1_epi16(0x00FF);
    // SAFETY: 32 bytes of each input at `2 i` and 16 outputs at `i`, with `i + 16 <= width`.
    unsafe {
        while i + 16 <= width {
            let t = _mm256_loadu_si256(top.as_ptr().add(2 * i).cast());
            let b = _mm256_loadu_si256(bottom.as_ptr().add(2 * i).cast());
            // Each 16-bit lane holds one quad row's pair: left byte and right byte.
            let sum =
                |v: __m256i| _mm256_add_epi16(_mm256_and_si256(v, low), _mm256_srli_epi16::<8>(v));
            let s = _mm256_add_epi16(sum(t), sum(b));
            _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), _mm256_slli_epi16::<2>(s));
            i += 16;
        }
    }
    i
}
