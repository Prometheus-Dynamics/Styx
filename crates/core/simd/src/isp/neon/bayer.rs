//! NEON mosaic-domain kernels: unpacking, front end, demosaic, luma, quads. Each processes
//! whole vectors from the start of the row and returns the pixels it wrote.

use core::arch::aarch64::*;

use crate::isp::RowKind;
use styx_format::CfaOrder;

#[inline(always)]
unsafe fn ld(p: &[u16], i: usize) -> uint16x8_t {
    // SAFETY: the callers keep `i + 8` within `p`.
    unsafe { vld1q_u16(p.as_ptr().add(i)) }
}

#[inline(always)]
unsafe fn st(p: &mut [u16], i: usize, v: uint16x8_t) {
    // SAFETY: the callers keep `i + 8` within `p`.
    unsafe { vst1q_u16(p.as_mut_ptr().add(i), v) }
}

/// A 16-bit pair `(lo, hi)` in every 32-bit lane.
#[inline(always)]
unsafe fn pair(lo: u16, hi: u16) -> uint16x8_t {
    // SAFETY: register-only NEON vector instruction; NEON enabled by caller.
    unsafe { vreinterpretq_u16_u32(vdupq_n_u32(lo as u32 | (hi as u32) << 16)) }
}

#[inline(always)]
unsafe fn green_mask(kind: RowKind) -> uint16x8_t {
    // SAFETY: register-only NEON vector instruction via `pair`; NEON enabled by caller.
    unsafe {
        if kind.green_even {
            pair(0xFFFF, 0)
        } else {
            pair(0, 0xFFFF)
        }
    }
}

const RAW10_HIGH: [u8; 16] = [
    0, 0xFF, 1, 0xFF, 2, 0xFF, 3, 0xFF, 5, 0xFF, 6, 0xFF, 7, 0xFF, 8, 0xFF,
];
const RAW10_HIGH_HI: [u8; 16] = [
    0xFF, 0, 0xFF, 1, 0xFF, 2, 0xFF, 3, 0xFF, 5, 0xFF, 6, 0xFF, 7, 0xFF, 8,
];
const RAW10_LOW: [u8; 16] = [
    4, 0xFF, 4, 0xFF, 4, 0xFF, 4, 0xFF, 9, 0xFF, 9, 0xFF, 9, 0xFF, 9, 0xFF,
];
const RAW10_SHIFT: [i16; 8] = [0, -2, -4, -6, 0, -2, -4, -6];
const RAW10_HI_SHIFT: [i16; 8] = [6, 4, 2, 0, 6, 4, 2, 0];
const RAW12_HIGH: [u8; 16] = [
    0, 0xFF, 1, 0xFF, 3, 0xFF, 4, 0xFF, 6, 0xFF, 7, 0xFF, 9, 0xFF, 10, 0xFF,
];
const RAW12_LOW: [u8; 16] = [
    2, 0xFF, 2, 0xFF, 5, 0xFF, 5, 0xFF, 8, 0xFF, 8, 0xFF, 11, 0xFF, 11, 0xFF,
];
const RAW12_SHIFT: [i16; 8] = [0, -4, 0, -4, 0, -4, 0, -4];

/// # Safety
/// NEON must be available (always on AArch64); `dst` holds `width` samples.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn unpack(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
    raw12: bool,
) -> usize {
    let (step, high_bits, hi_t, lo_t, sh, low_mask) = if raw12 {
        (12, 4, &RAW12_HIGH, &RAW12_LOW, &RAW12_SHIFT, 0xF)
    } else {
        (10, 2, &RAW10_HIGH, &RAW10_LOW, &RAW10_SHIFT, 3)
    };
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off` and 8 samples written at `x`, both checked.
    unsafe {
        let (hi_t, lo_t) = (vld1q_u8(hi_t.as_ptr()), vld1q_u8(lo_t.as_ptr()));
        let sh = vld1q_s16(sh.as_ptr());
        let high_sh = vdupq_n_s16(high_bits);
        let mask = vdupq_n_u16(low_mask);
        while x + 8 <= width && off + 16 <= src.len() {
            let v = vld1q_u8(src.as_ptr().add(off));
            let high = vshlq_u16(vreinterpretq_u16_u8(vqtbl1q_u8(v, hi_t)), high_sh);
            let low = vshlq_u16(vreinterpretq_u16_u8(vqtbl1q_u8(v, lo_t)), sh);
            st(dst, x, vorrq_u16(high, vandq_u16(low, mask)));
            x += 8;
            off += step;
        }
    }
    x
}

/// # Safety
/// NEON must be available (always on AArch64); `dst` holds `width * 2` bytes.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn unpack_raw10_hi_le(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off` and 16 bytes (8 pixels) written at `2 * x`, both checked.
    unsafe {
        let hi_t = vld1q_u8(RAW10_HIGH_HI.as_ptr());
        let lo_t = vld1q_u8(RAW10_LOW.as_ptr());
        let sh = vld1q_s16(RAW10_HI_SHIFT.as_ptr());
        let mask = vdupq_n_u16(0x00C0);
        while x + 8 <= width && off + 16 <= src.len() {
            let v = vld1q_u8(src.as_ptr().add(off));
            let high = vreinterpretq_u16_u8(vqtbl1q_u8(v, hi_t));
            let low = vshlq_u16(vreinterpretq_u16_u8(vqtbl1q_u8(v, lo_t)), sh);
            let out = vreinterpretq_u8_u16(vorrq_u16(high, vandq_u16(low, mask)));
            vst1q_u8(dst.as_mut_ptr().add(x * 2), out);
            x += 8;
            off += 10;
        }
    }
    x
}

/// # Safety
/// NEON must be available (always on AArch64); `src` holds `width` bytes, `dst` `width * 2` bytes.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn widen_u8_hi(src: &[u8], dst: &mut [u8], width: usize) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes read at `x` and 32 bytes written at `2 * x`, `x + 16 <= width`.
    unsafe {
        let zero = vdupq_n_u8(0);
        while x + 16 <= width {
            let v = vld1q_u8(src.as_ptr().add(x));
            let lo = vzip1q_u8(zero, v);
            let hi = vzip2q_u8(zero, v);
            vst1q_u8(dst.as_mut_ptr().add(x * 2), lo);
            vst1q_u8(dst.as_mut_ptr().add(x * 2 + 16), hi);
            x += 16;
        }
    }
    x
}

/// # Safety
/// NEON must be available (always on AArch64); `src` holds `width` samples, `dst` `width * 2` bytes.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn shl_u16_le(
    src: &[u16],
    dst: &mut [u8],
    shift: u32,
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 8 u16 samples read at `x` and 16 bytes written at `2 * x`, `x + 8 <= width`.
    unsafe {
        let sh = vdupq_n_s16((shift & 15) as i16);
        while x + 8 <= width {
            let v = vshlq_u16(ld(src, x), sh);
            vst1q_u8(dst.as_mut_ptr().add(x * 2), vreinterpretq_u8_u16(v));
            x += 8;
        }
    }
    x
}

/// # Safety
/// As [`unpack`]; `row` and `gains` hold `width` samples.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn front(
    row: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    shift: u32,
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 8 lanes at `x`, `x + 8 <= width`.
    unsafe {
        let bl = pair(black[0], black[1]);
        let sh = vdupq_n_s16(shift as i16);
        let max = vdupq_n_u16(4095);
        while x + 8 <= width {
            let v = vshlq_u16(vqsubq_u16(ld(row, x), bl), sh);
            let g = ld(gains, x);
            let lo = vmull_u16(vget_low_u16(v), vget_low_u16(g));
            let hi = vmull_high_u16(v, g);
            let v = vcombine_u16(vshrn_n_u32::<16>(lo), vshrn_n_u32::<16>(hi));
            st(row, x, vminq_u16(v, max));
            x += 8;
        }
    }
    x
}

#[inline]
#[target_feature(enable = "neon")]
#[allow(clippy::too_many_arguments)]
unsafe fn front_raw10_8(
    v: uint8x16_t,
    hi_t: uint8x16_t,
    lo_t: uint8x16_t,
    sh: int16x8_t,
    low_mask: uint16x8_t,
    bl: uint16x8_t,
    max: uint16x8_t,
    g: uint16x8_t,
) -> uint16x8_t {
    let high = vreinterpretq_u16_u8(vqtbl1q_u8(v, hi_t));
    let low = vshlq_u16(vreinterpretq_u16_u8(vqtbl1q_u8(v, lo_t)), sh);
    let raw = vsliq_n_u16::<2>(vandq_u16(low, low_mask), high);
    let shifted = vshlq_n_u16::<6>(vqsubq_u16(raw, bl));
    let lo = vmull_u16(vget_low_u16(shifted), vget_low_u16(g));
    let hi = vmull_high_u16(shifted, g);
    let out = vshrn_high_n_u32::<16>(vshrn_n_u32::<16>(lo), hi);
    vminq_u16(out, max)
}

/// Fused CSI-2 RAW10 unpack + [`front`] (`shift = 6`) into `dst[..width]`.
///
/// # Safety
/// NEON must be available (always on AArch64); `src` holds at least `raw10_bytes(width)` bytes,
/// `dst` and `gains` hold `width` samples.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn front_raw10(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> usize {
    let (mut x, mut off) = (0, 0);
    // SAFETY: 16 bytes read at `off`, 8 samples read from `gains` and written to `dst` at `x`.
    unsafe {
        let hi_t = vld1q_u8(RAW10_HIGH.as_ptr());
        let lo_t = vld1q_u8(RAW10_LOW.as_ptr());
        let sh = vld1q_s16(RAW10_SHIFT.as_ptr());
        let low_mask = vdupq_n_u16(3);
        let bl = pair(black[0], black[1]);
        let max = vdupq_n_u16(4095);
        while x + 16 <= width && off + 26 <= src.len() {
            let sp = src.as_ptr().add(off);
            let v0 = vld1q_u8(sp);
            let v1 = vld1q_u8(sp.add(10));
            let g0 = ld(gains, x);
            let g1 = ld(gains, x + 8);
            st(dst, x, front_raw10_8(v0, hi_t, lo_t, sh, low_mask, bl, max, g0));
            st(
                dst,
                x + 8,
                front_raw10_8(v1, hi_t, lo_t, sh, low_mask, bl, max, g1),
            );
            x += 16;
            off += 20;
        }
        while x + 8 <= width && off + 16 <= src.len() {
            let v = vld1q_u8(src.as_ptr().add(off));
            let g = ld(gains, x);
            st(dst, x, front_raw10_8(v, hi_t, lo_t, sh, low_mask, bl, max, g));
            x += 8;
            off += 10;
        }
        if x + 8 <= width && off + 10 <= src.len() {
            let mut tail = [0u8; 16];
            let rem = src.len() - off;
            tail[..rem].copy_from_slice(&src[off..]);
            let v = vld1q_u8(tail.as_ptr());
            let g = ld(gains, x);
            st(dst, x, front_raw10_8(v, hi_t, lo_t, sh, low_mask, bl, max, g));
            x += 8;
        }
    }
    x
}

/// Fused 8-bit unpack + [`front`] (`shift = 8`) into `dst[..width]`, 16 pixels per iteration.
///
/// # Safety
/// NEON must be available (always on AArch64); `src`, `dst`, and `gains` hold `width` samples.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn front_u8(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> usize {
    let mut x = 0;
    // SAFETY: 16 bytes read from `src`, 16 samples read from `gains` and written to `dst` at `x`.
    unsafe {
        let bl = pair(black[0], black[1]);
        let max = vdupq_n_u16(4095);
        let front8 = |raw: uint16x8_t, g: uint16x8_t| {
            let v = vshlq_n_u16::<8>(vqsubq_u16(raw, bl));
            let lo = vmull_u16(vget_low_u16(v), vget_low_u16(g));
            let hi = vmull_high_u16(v, g);
            vminq_u16(
                vcombine_u16(vshrn_n_u32::<16>(lo), vshrn_n_u32::<16>(hi)),
                max,
            )
        };
        while x + 16 <= width {
            let bytes = vld1q_u8(src.as_ptr().add(x));
            let raw_lo = vmovl_u8(vget_low_u8(bytes));
            let raw_hi = vmovl_high_u8(bytes);
            let g_lo = ld(gains, x);
            let g_hi = ld(gains, x + 8);
            st(dst, x, front8(raw_lo, g_lo));
            st(dst, x + 8, front8(raw_hi, g_hi));
            x += 16;
        }
        if x + 8 <= width {
            let bytes = vld1_u8(src.as_ptr().add(x));
            let raw = vmovl_u8(bytes);
            let g = ld(gains, x);
            st(dst, x, front8(raw, g));
            x += 8;
        }
    }
    x
}

#[inline(always)]
unsafe fn store_rgb(
    out: &mut [&mut [u16]; 3],
    x: usize,
    kind: RowKind,
    g: uint16x8_t,
    xv: uint16x8_t,
    yv: uint16x8_t,
) {
    let (r, b) = if kind.x_is_red { (xv, yv) } else { (yv, xv) };
    // SAFETY: the callers keep `x + 8` within the output rows.
    unsafe {
        st(out[0], x, r);
        st(out[1], x, g);
        st(out[2], x, b);
    }
}

/// Bilinear demosaic of the 8 pixels at `x` from preloaded sliding-window registers
/// holding `row[x..x+8]` (`cur`) and `row[x+8..x+16]` (`next`, only lanes 0..2 used):
/// returns `(green, X, Y)` (see [`RowKind`]).
#[inline(always)]
unsafe fn bilinear8_win(
    [up0, c0, dn0]: [uint16x8_t; 3],
    [up1, c1, dn1]: [uint16x8_t; 3],
    mask: uint16x8_t,
) -> (uint16x8_t, uint16x8_t, uint16x8_t) {
    // SAFETY: register-only NEON vector instructions; NEON enabled by caller.
    unsafe {
        let (l, c, r) = (c0, vextq_u16::<1>(c0, c1), vextq_u16::<2>(c0, c1));
        let (u_l, u, u_r) = (up0, vextq_u16::<1>(up0, up1), vextq_u16::<2>(up0, up1));
        let (d_l, d, d_r) = (dn0, vextq_u16::<1>(dn0, dn1), vextq_u16::<2>(dn0, dn1));
        let h = vaddq_u16(l, r);
        let v = vaddq_u16(u, d);
        let diag = vaddq_u16(vaddq_u16(u_l, u_r), vaddq_u16(d_l, d_r));
        let g_cross = vrshrq_n_u16::<2>(vaddq_u16(h, v));
        let g = vbslq_u16(mask, c, g_cross);
        let xv = vbslq_u16(mask, vrhaddq_u16(l, r), c);
        let yv = vbslq_u16(mask, vrhaddq_u16(u, d), vrshrq_n_u16::<2>(diag));
        (g, xv, yv)
    }
}

/// Bilinear demosaic of the 8 pixels at `x`: `(green, X, Y)` (see [`RowKind`]).
///
/// # Safety
/// Rows hold `x + 10` samples.
#[inline(always)]
pub(in crate::isp) unsafe fn bilinear8_row_win(
    [up0, c0, dn0]: [uint16x8_t; 3],
    [up1, c1, dn1]: [uint16x8_t; 3],
    mask: uint16x8_t,
    x_is_red: bool,
) -> (uint16x8_t, uint16x8_t, uint16x8_t) {
    // SAFETY: register-only NEON vector instructions; NEON enabled by caller.
    unsafe {
        let (g, xv, yv) = bilinear8_win([up0, c0, dn0], [up1, c1, dn1], mask);
        if x_is_red { (xv, g, yv) } else { (yv, g, xv) }
    }
}

/// # Safety
/// As [`unpack`]; input rows hold `width + 2` samples, outputs `width`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn demosaic_bilinear(
    rows: [&[u16]; 3],
    mut out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> usize {
    let mut x = 0;
    if width < 8 {
        return 0;
    }
    let [up, cur, dn] = rows;
    // SAFETY: `width >= 8` and input rows hold `width + 2` samples.
    // Steady state issues 3 `vld1q_u16` loads per 8 pixels (1 per row) with `vextq_u16`.
    unsafe {
        let mask = green_mask(kind);
        let mut cur_win = [ld(up, 0), ld(cur, 0), ld(dn, 0)];
        while x + 16 <= width {
            let next_win = [ld(up, x + 8), ld(cur, x + 8), ld(dn, x + 8)];
            let (g, xv, yv) = bilinear8_win(cur_win, next_win, mask);
            store_rgb(&mut out, x, kind, g, xv, yv);
            cur_win = next_win;
            x += 8;
        }
        // Final 8-pixel block: only 2 trailing samples exist at `x + 8..x + 10`.
        if x + 8 <= width {
            let tail = |row: &[u16]| -> uint16x8_t {
                let pair32 = row.as_ptr().add(x + 8).cast::<u32>().read_unaligned();
                vreinterpretq_u16_u32(vdupq_n_u32(pair32))
            };
            let next_win = [tail(up), tail(cur), tail(dn)];
            let (g, xv, yv) = bilinear8_win(cur_win, next_win, mask);
            store_rgb(&mut out, x, kind, g, xv, yv);
            x += 8;
        }
    }
    x
}

/// Malvar-He-Cutler demosaic of the 8 pixels at `x`: `(green, X, Y)`.
///
/// Deinterleaves green vs non-green sites into 4-lane halves so each pixel computes only the
/// two formulas its site uses (9 widening multiplies instead of 32; `gs` uses shifts/adds only).
///
/// # Safety
/// Rows hold `x + 12` samples.
#[inline(always)]
unsafe fn mhc8(
    rows: [&[u16]; 5],
    x: usize,
    green_even: bool,
) -> (uint16x8_t, uint16x8_t, uint16x8_t) {
    let [u2, u1, c0, d1, d2] = rows;
    // SAFETY: the caller keeps `x + 12` within the rows.
    unsafe {
        let cap = vdup_n_u16(4095);
        // Load `c0[x..x+12]` with 2 vector loads and synthesize the 5 shifted views in registers.
        let c0_lo = ld(c0, x);
        let c0_hi = ld(c0, x + 4);
        let c0_tail = vcombine_u16(vget_high_u16(c0_hi), vget_high_u16(c0_hi));
        let c = vextq_u16::<2>(c0_lo, c0_tail);
        let far_h = vaddq_u16(c0_lo, c0_hi);
        let near_h = vaddq_u16(
            vextq_u16::<1>(c0_lo, c0_tail),
            vextq_u16::<3>(c0_lo, c0_tail),
        );
        let far_v = vaddq_u16(ld(u2, x + 2), ld(d2, x + 2));
        let near_v = vaddq_u16(ld(u1, x + 2), ld(d1, x + 2));
        let diag = vaddq_u16(
            vaddq_u16(ld(u1, x + 1), ld(u1, x + 3)),
            vaddq_u16(ld(d1, x + 1), ld(d1, x + 3)),
        );
        let split = |v: uint16x8_t| {
            let e = vget_low_u16(vuzp1q_u16(v, v));
            let o = vget_low_u16(vuzp2q_u16(v, v));
            if green_even { (e, o) } else { (o, e) }
        };
        let (cg, cn) = split(c);
        let (nhg, nhn) = split(near_h);
        let (nvg, nvn) = split(near_v);
        let (fhg, fhn) = split(far_h);
        let (fvg, fvn) = split(far_v);
        let (dg, dn) = split(diag);
        let s = vreinterpret_s16_u16;

        // Green sites: xs = (10*c + 8*near_h - 2*(far_h + diag) + far_v + 8) >> 4,
        //              ys = (10*c + 8*near_v - 2*(far_v + diag) + far_h + 8) >> 4.
        let c10 = vmull_n_s16(s(cg), 10);
        let xs_acc = vaddw_s16(
            vmlal_n_s16(
                vmlal_n_s16(c10, s(nhg), 8),
                s(vadd_u16(fhg, dg)),
                -2,
            ),
            s(fvg),
        );
        let ys_acc = vaddw_s16(
            vmlal_n_s16(
                vmlal_n_s16(c10, s(nvg), 8),
                s(vadd_u16(fvg, dg)),
                -2,
            ),
            s(fhg),
        );
        let xs = vmin_u16(vqrshrun_n_s32::<4>(xs_acc), cap);
        let ys = vmin_u16(vqrshrun_n_s32::<4>(ys_acc), cap);

        // Non-green sites: gs = (4*c + 2*(near_h + near_v) - (far_h + far_v) + 4) >> 3 (no muls),
        //                  y2 = (12*c + 4*diag - 3*(far_h + far_v) + 8) >> 4.
        let nhvn = vadd_u16(nhn, nvn);
        let fhvn = vadd_u16(fhn, fvn);
        let gs_acc = vreinterpretq_s32_u32(vsubw_u16(
            vshll_n_u16::<1>(vadd_u16(vshl_n_u16::<1>(cn), nhvn)),
            fhvn,
        ));
        let gs = vmin_u16(vqrshrun_n_s32::<3>(gs_acc), cap);
        let y2_acc = vmlal_n_s16(
            vmlal_n_s16(vmull_n_s16(s(cn), 12), s(dn), 4),
            s(fhvn),
            -3,
        );
        let y2 = vmin_u16(vqrshrun_n_s32::<4>(y2_acc), cap);

        let zip = |g_part: uint16x4_t, n_part: uint16x4_t| {
            let (a, b) = if green_even {
                (g_part, n_part)
            } else {
                (n_part, g_part)
            };
            vzip1q_u16(vcombine_u16(a, a), vcombine_u16(b, b))
        };
        (zip(cg, gs), zip(xs, cn), zip(ys, y2))
    }
}

/// # Safety
/// As [`unpack`]; input rows hold `width + 4` samples, outputs `width`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn demosaic_mhc(
    rows: [&[u16]; 5],
    mut out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> usize {
    let mut x = 0;
    // SAFETY: loads at `x + 4` of 8 lanes stay inside the `width + 4` rows while `x + 8 <= width`.
    unsafe {
        while x + 8 <= width {
            let (g, xv, yv) = mhc8(rows, x, kind.green_even);
            store_rgb(&mut out, x, kind, g, xv, yv);
            x += 8;
        }
    }
    x
}

/// The opposite colour's offset at a red or blue site, as in the x86 kernel: its quarter-unit
/// value plus this fits 16 unsigned bits.
const EDGE_OFFSET: u16 = 24576;

/// `a` where `lt`, `b` where `gt`, `mean` where neither.
#[inline(always)]
unsafe fn pick(
    lt: uint16x8_t,
    gt: uint16x8_t,
    a: uint16x8_t,
    b: uint16x8_t,
    mean: uint16x8_t,
) -> uint16x8_t {
    // SAFETY: register-only NEON vector instruction; NEON enabled by caller.
    unsafe { vbslq_u16(lt, a, vbslq_u16(gt, b, mean)) }
}

/// Quarter units (signed) to a sample: `clamp((v + 2) >> 2, 0, 4095)`.
#[inline(always)]
unsafe fn quarter(v: int16x8_t) -> uint16x8_t {
    // SAFETY: register-only NEON vector instructions; NEON enabled by caller.
    unsafe {
        let q = vrshrq_n_s16::<2>(v);
        vreinterpretq_u16_s16(vminq_s16(vmaxq_s16(q, vdupq_n_s16(0)), vdupq_n_s16(4095)))
    }
}

/// # Safety
/// As [`demosaic_mhc`]. See [`crate::isp::scalar::demosaic_edge_row`]; 16-bit lanes as the
/// x86 kernel carries them (`vhadd` is the floor mean, `vrshr #2` adds the 2).
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn demosaic_edge(
    rows: [&[u16]; 5],
    mut out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> usize {
    let [u2, u1, c0, d1, d2] = rows;
    let mut x = 0;
    // SAFETY: as `demosaic_mhc`.
    unsafe {
        let mask = green_mask(kind);
        let s = vreinterpretq_s16_u16;
        while x + 8 <= width {
            let c = ld(c0, x + 2);
            let (w2, w1, e1, e2) = (ld(c0, x), ld(c0, x + 1), ld(c0, x + 3), ld(c0, x + 4));
            let (n2, n1, s1, s2) = (ld(u2, x + 2), ld(u1, x + 2), ld(d1, x + 2), ld(d2, x + 2));
            let c2 = vshlq_n_u16::<1>(c);
            let gh4 = vsubq_u16(
                vaddq_u16(vshlq_n_u16::<1>(vaddq_u16(w1, e1)), c2),
                vaddq_u16(w2, e2),
            );
            let gv4 = vsubq_u16(
                vaddq_u16(vshlq_n_u16::<1>(vaddq_u16(n1, s1)), c2),
                vaddq_u16(n2, s2),
            );
            let dh = vaddq_u16(
                vaddq_u16(vabdq_u16(w2, c), vabdq_u16(e2, c)),
                vabdq_u16(w1, e1),
            );
            let dv = vaddq_u16(
                vaddq_u16(vabdq_u16(n2, c), vabdq_u16(s2, c)),
                vabdq_u16(n1, s1),
            );
            let mean = vreinterpretq_u16_s16(vhaddq_s16(s(gh4), s(gv4)));
            let g4 = pick(vcltq_u16(dh, dv), vcltq_u16(dv, dh), gh4, gv4, mean);
            let (nw1, ne1, sw1, se1) = (ld(u1, x + 1), ld(u1, x + 3), ld(d1, x + 1), ld(d1, x + 3));
            let g_sum = vaddq_u16(vaddq_u16(w1, e1), vaddq_u16(n1, s1));
            let base = vsubq_u16(vaddq_u16(g4, vdupq_n_u16(EDGE_OFFSET)), g_sum);
            let y1 = vaddq_u16(base, vshlq_n_u16::<1>(vaddq_u16(nw1, se1)));
            let y2 = vaddq_u16(base, vshlq_n_u16::<1>(vaddq_u16(ne1, sw1)));
            let d_1 = vaddq_u16(
                vshlq_n_u16::<1>(vabdq_u16(nw1, se1)),
                vabdq_u16(vaddq_u16(w1, n1), vaddq_u16(e1, s1)),
            );
            let d_2 = vaddq_u16(
                vshlq_n_u16::<1>(vabdq_u16(ne1, sw1)),
                vabdq_u16(vaddq_u16(e1, n1), vaddq_u16(w1, s1)),
            );
            let y4 = pick(
                vcltq_u16(d_1, d_2),
                vcltq_u16(d_2, d_1),
                y1,
                y2,
                vhaddq_u16(y1, y2),
            );
            let yq = vminq_u16(
                vqsubq_u16(vrshrq_n_u16::<2>(y4), vdupq_n_u16(EDGE_OFFSET / 4)),
                vdupq_n_u16(4095),
            );
            let g = vbslq_u16(mask, c, quarter(s(g4)));
            let xv = vbslq_u16(mask, quarter(s(gh4)), c);
            let yv = vbslq_u16(mask, quarter(s(gv4)), yq);
            store_rgb(&mut out, x, kind, g, xv, yv);
            x += 8;
        }
    }
    x
}

/// # Safety
/// As [`demosaic_bilinear`], with one output row.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn bayer_luma(rows: [&[u16]; 3], dst: &mut [u16], width: usize) -> usize {
    let [up, cur, dn] = rows;
    let mut x = 0;
    // SAFETY: as `demosaic_bilinear`.
    unsafe {
        let vs = |i: usize| {
            vaddq_u16(
                vaddq_u16(ld(up, i), ld(dn, i)),
                vshlq_n_u16::<1>(ld(cur, i)),
            )
        };
        while x + 8 <= width {
            let s = vaddq_u16(vaddq_u16(vs(x), vs(x + 2)), vshlq_n_u16::<1>(vs(x + 1)));
            st(dst, x, vrshrq_n_u16::<4>(s));
            x += 8;
        }
    }
    x
}

/// # Safety
/// As [`unpack`]; inputs hold `2 * width` samples, outputs `width`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn quad_rgb(
    top: &[u16],
    bottom: &[u16],
    out: [&mut [u16]; 3],
    width: usize,
    pattern: CfaOrder,
) -> usize {
    let [r, g, b] = out;
    let mut i = 0;
    // SAFETY: 16 samples of each input at `2i` and 8 outputs at `i`, `i + 8 <= width`.
    unsafe {
        while i + 8 <= width {
            let t = vld2q_u16(top.as_ptr().add(2 * i));
            let bt = vld2q_u16(bottom.as_ptr().add(2 * i));
            let (te, to, be, bo) = (t.0, t.1, bt.0, bt.1);
            let (rv, gv, bv) = match pattern {
                CfaOrder::Rggb => (te, vrhaddq_u16(to, be), bo),
                CfaOrder::Bggr => (bo, vrhaddq_u16(to, be), te),
                CfaOrder::Grbg => (to, vrhaddq_u16(te, bo), be),
                CfaOrder::Gbrg => (be, vrhaddq_u16(te, bo), to),
            };
            st(r, i, rv);
            st(g, i, gv);
            st(b, i, bv);
            i += 8;
        }
    }
    i
}

/// # Safety
/// As [`quad_rgb`], with one output row.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn quad_luma(
    top: &[u16],
    bottom: &[u16],
    dst: &mut [u16],
    width: usize,
) -> usize {
    let mut i = 0;
    // SAFETY: as `quad_rgb`.
    unsafe {
        while i + 8 <= width {
            let t = vld2q_u16(top.as_ptr().add(2 * i));
            let b = vld2q_u16(bottom.as_ptr().add(2 * i));
            let s = vaddq_u16(vaddq_u16(t.0, t.1), vaddq_u16(b.0, b.1));
            st(dst, i, vrshrq_n_u16::<2>(s));
            i += 8;
        }
    }
    i
}

/// Luma of 8-bit source rows for output columns `base .. base + dst.len()` (see
/// `scalar::bayer_luma_u8_interior`): the column sums of the three rows, widened as they are
/// added, then the 1-2-1 weights across the row.
///
/// # Safety
/// `rows` are the frame's rows (`width` bytes each) and `base >= 1`, `base + dst.len() < width`
/// (so every 8-byte load at `base + i - 1 ..= base + i + 8` with `i + 8 <= dst.len()` is inside
/// the rows). Returns the outputs written, a multiple of 8, from the start.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn bayer_luma_u8(
    rows: [&[u8]; 3],
    base: usize,
    dst: &mut [u16],
) -> usize {
    let [up, cur, dn] = rows;
    let m = dst.len();
    let mut i = 0;
    // The column sum of 8 lanes starting at column `c`: up + 2 cur + dn, in 16 bits.
    let col = |row_up: *const u8, row_cur: *const u8, row_dn: *const u8, c: usize| {
        // SAFETY: as the function's contract, `c + 8 <= base + m + 1`, so all loads are in bounds.
        unsafe {
            let two = vdup_n_u8(2);
            let acc = vaddl_u8(vld1_u8(row_up.add(c)), vld1_u8(row_dn.add(c)));
            vmlal_u8(acc, vld1_u8(row_cur.add(c)), two)
        }
    };
    // SAFETY: see above; the pointers are into `up`, `cur` and `dn`, which have `width` bytes.
    unsafe {
        let (pu, pc, pd) = (up.as_ptr(), cur.as_ptr(), dn.as_ptr());
        while i + 8 <= m {
            let c = base + i;
            let left = col(pu, pc, pd, c - 1);
            let centre = col(pu, pc, pd, c);
            let right = col(pu, pc, pd, c + 1);
            let s = vaddq_u16(vaddq_u16(left, right), vshlq_n_u16::<1>(centre));
            vst1q_u16(dst.as_mut_ptr().add(i), s);
            i += 8;
        }
    }
    i
}

/// Quad luma of 8-bit rows: `4 V` for the byte sum `V` of each quad (see
/// `scalar::quad_luma_u8_row`).
///
/// # Safety
/// `top` and `bottom` hold `2 * width` bytes and `dst` `width` values. Returns the outputs
/// written, a multiple of 8, from the start.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn quad_luma_u8(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u16],
    width: usize,
) -> usize {
    let mut i = 0;
    // SAFETY: 16 bytes of each input at `2i` and 8 outputs at `i`, with `i + 8 <= width`.
    unsafe {
        while i + 8 <= width {
            // Even and odd bytes of each row (the quad's left and right columns).
            let t = vld2_u8(top.as_ptr().add(2 * i));
            let b = vld2_u8(bottom.as_ptr().add(2 * i));
            let s = vaddq_u16(vaddl_u8(t.0, t.1), vaddl_u8(b.0, b.1));
            vst1q_u16(dst.as_mut_ptr().add(i), vshlq_n_u16::<2>(s));
            i += 8;
        }
    }
    i
}

/// # Safety
/// As [`unpack`]; the rows hold `width` 12-bit samples. Returns the quads done and their sums.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn zone_sums(
    rgb: [&[u16]; 3],
    width: usize,
    sat: u16,
) -> (usize, [u32; 5]) {
    let mut i = 0;
    // SAFETY: 16 (or 8) lanes of each row at `i`; `vhaddq_u16(r, b)` followed by
    // `vrhaddq_u16(_, g)` equals `(r + 2g + b + 2) >> 2` bit-for-bit for all `u16` inputs.
    unsafe {
        let z = vdupq_n_u32(0);
        let (mut rs0, mut gs0, mut bs0, mut ls0) = (z, z, z, z);
        let (mut rs1, mut gs1, mut bs1, mut ls1) = (z, z, z, z);
        let (mut n0, mut n1) = (vdupq_n_s32(0), vdupq_n_s32(0));
        let sat = vdupq_n_u16(sat);
        let (pr, pg, pb) = (rgb[0].as_ptr(), rgb[1].as_ptr(), rgb[2].as_ptr());
        while i + 16 <= width {
            let (r0, g0, b0) = (
                vld1q_u16(pr.add(i)),
                vld1q_u16(pg.add(i)),
                vld1q_u16(pb.add(i)),
            );
            let (r1, g1, b1) = (
                vld1q_u16(pr.add(i + 8)),
                vld1q_u16(pg.add(i + 8)),
                vld1q_u16(pb.add(i + 8)),
            );
            let keep0 = vcltq_u16(vmaxq_u16(vmaxq_u16(r0, g0), b0), sat);
            let keep1 = vcltq_u16(vmaxq_u16(vmaxq_u16(r1, g1), b1), sat);
            rs0 = vpadalq_u16(rs0, vandq_u16(r0, keep0));
            gs0 = vpadalq_u16(gs0, vandq_u16(g0, keep0));
            bs0 = vpadalq_u16(bs0, vandq_u16(b0, keep0));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep0));
            let y0 = vrhaddq_u16(vhaddq_u16(r0, b0), g0);
            ls0 = vpadalq_u16(ls0, y0);

            rs1 = vpadalq_u16(rs1, vandq_u16(r1, keep1));
            gs1 = vpadalq_u16(gs1, vandq_u16(g1, keep1));
            bs1 = vpadalq_u16(bs1, vandq_u16(b1, keep1));
            n1 = vpadalq_s16(n1, vreinterpretq_s16_u16(keep1));
            let y1 = vrhaddq_u16(vhaddq_u16(r1, b1), g1);
            ls1 = vpadalq_u16(ls1, y1);
            i += 16;
        }
        if i + 8 <= width {
            let (r, g, b) = (ld(rgb[0], i), ld(rgb[1], i), ld(rgb[2], i));
            let keep = vcltq_u16(vmaxq_u16(vmaxq_u16(r, g), b), sat);
            rs0 = vpadalq_u16(rs0, vandq_u16(r, keep));
            gs0 = vpadalq_u16(gs0, vandq_u16(g, keep));
            bs0 = vpadalq_u16(bs0, vandq_u16(b, keep));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep));
            let y = vrhaddq_u16(vhaddq_u16(r, b), g);
            ls0 = vpadalq_u16(ls0, y);
            i += 8;
        }
        (
            i,
            [
                vaddvq_u32(vaddq_u32(rs0, rs1)),
                vaddvq_u32(vaddq_u32(gs0, gs1)),
                vaddvq_u32(vaddq_u32(bs0, bs1)),
                vaddvq_s32(vaddq_s32(n0, n1)).wrapping_neg() as u32,
                vaddvq_u32(vaddq_u32(ls0, ls1)),
            ],
        )
    }
}

/// Fused [`zone_sums`] + [`luma_bins`]: loads R, G, B once and computes luma once.
///
/// # Safety
/// NEON must be available; `rgb` planes and `dst_bins` hold `width` 12-bit samples, and
/// `bins <= 4096`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn zone_sums_and_bins(
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 5]) {
    let mut i = 0;
    // SAFETY: 16 (or 8) lanes of each row and `dst_bins` at `i`.
    // For 12-bit `y <= 4095` and `bins <= 4096`, `y << 3 <= 32760` fits in positive `i16` and
    // `sqdmulh(y << 3, bins) == (2 * (y * 8) * bins) >> 16 == (y * bins) >> 12` bit-for-bit.
    unsafe {
        let z = vdupq_n_u32(0);
        let (mut rs0, mut gs0, mut bs0, mut ls0) = (z, z, z, z);
        let (mut rs1, mut gs1, mut bs1, mut ls1) = (z, z, z, z);
        let (mut n0, mut n1) = (vdupq_n_s32(0), vdupq_n_s32(0));
        let sat = vdupq_n_u16(sat);
        let k = vdupq_n_s16(bins as i16);
        let (pr, pg, pb) = (rgb[0].as_ptr(), rgb[1].as_ptr(), rgb[2].as_ptr());
        let pd = dst_bins.as_mut_ptr();
        while i + 16 <= width {
            let (r0, g0, b0) = (
                vld1q_u16(pr.add(i)),
                vld1q_u16(pg.add(i)),
                vld1q_u16(pb.add(i)),
            );
            let (r1, g1, b1) = (
                vld1q_u16(pr.add(i + 8)),
                vld1q_u16(pg.add(i + 8)),
                vld1q_u16(pb.add(i + 8)),
            );
            let keep0 = vcltq_u16(vmaxq_u16(vmaxq_u16(r0, g0), b0), sat);
            let keep1 = vcltq_u16(vmaxq_u16(vmaxq_u16(r1, g1), b1), sat);
            rs0 = vpadalq_u16(rs0, vandq_u16(r0, keep0));
            gs0 = vpadalq_u16(gs0, vandq_u16(g0, keep0));
            bs0 = vpadalq_u16(bs0, vandq_u16(b0, keep0));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep0));
            let y0 = vrhaddq_u16(vhaddq_u16(r0, b0), g0);
            ls0 = vpadalq_u16(ls0, y0);
            let bin0 = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y0)), k);
            vst1q_u16(pd.add(i), vreinterpretq_u16_s16(bin0));

            rs1 = vpadalq_u16(rs1, vandq_u16(r1, keep1));
            gs1 = vpadalq_u16(gs1, vandq_u16(g1, keep1));
            bs1 = vpadalq_u16(bs1, vandq_u16(b1, keep1));
            n1 = vpadalq_s16(n1, vreinterpretq_s16_u16(keep1));
            let y1 = vrhaddq_u16(vhaddq_u16(r1, b1), g1);
            ls1 = vpadalq_u16(ls1, y1);
            let bin1 = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y1)), k);
            vst1q_u16(pd.add(i + 8), vreinterpretq_u16_s16(bin1));
            i += 16;
        }
        if i + 8 <= width {
            let (r, g, b) = (ld(rgb[0], i), ld(rgb[1], i), ld(rgb[2], i));
            let keep = vcltq_u16(vmaxq_u16(vmaxq_u16(r, g), b), sat);
            rs0 = vpadalq_u16(rs0, vandq_u16(r, keep));
            gs0 = vpadalq_u16(gs0, vandq_u16(g, keep));
            bs0 = vpadalq_u16(bs0, vandq_u16(b, keep));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep));
            let y = vrhaddq_u16(vhaddq_u16(r, b), g);
            ls0 = vpadalq_u16(ls0, y);
            let bin = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y)), k);
            st(dst_bins, i, vreinterpretq_u16_s16(bin));
            i += 8;
        }
        (
            i,
            [
                vaddvq_u32(vaddq_u32(rs0, rs1)),
                vaddvq_u32(vaddq_u32(gs0, gs1)),
                vaddvq_u32(vaddq_u32(bs0, bs1)),
                vaddvq_s32(vaddq_s32(n0, n1)).wrapping_neg() as u32,
                vaddvq_u32(vaddq_u32(ls0, ls1)),
            ],
        )
    }
}

/// Fused [`mono_zone_sums`] + [`mono_luma_bins`]: loads `luma` once.
///
/// # Safety
/// NEON must be available; `luma` and `dst_bins` hold `width` 12-bit samples, and `bins <= 4096`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn mono_zone_sums_and_bins(
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> (usize, [u32; 3]) {
    let mut i = 0;
    // SAFETY: 16 (or 8) lanes of `luma` and `dst_bins` at `i`.
    // `sqdmulh(y << 3, bins) == (y * bins) >> 12` for all `y <= 4095`, `bins <= 4096`.
    unsafe {
        let z = vdupq_n_u32(0);
        let (mut ks0, mut ls0) = (z, z);
        let (mut ks1, mut ls1) = (z, z);
        let (mut n0, mut n1) = (vdupq_n_s32(0), vdupq_n_s32(0));
        let sat = vdupq_n_u16(sat);
        let k = vdupq_n_s16(bins as i16);
        let pl = luma.as_ptr();
        let pd = dst_bins.as_mut_ptr();
        while i + 16 <= width {
            let y0 = vld1q_u16(pl.add(i));
            let y1 = vld1q_u16(pl.add(i + 8));
            let keep0 = vcltq_u16(y0, sat);
            let keep1 = vcltq_u16(y1, sat);
            ks0 = vpadalq_u16(ks0, vandq_u16(y0, keep0));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep0));
            ls0 = vpadalq_u16(ls0, y0);
            let bin0 = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y0)), k);
            vst1q_u16(pd.add(i), vreinterpretq_u16_s16(bin0));

            ks1 = vpadalq_u16(ks1, vandq_u16(y1, keep1));
            n1 = vpadalq_s16(n1, vreinterpretq_s16_u16(keep1));
            ls1 = vpadalq_u16(ls1, y1);
            let bin1 = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y1)), k);
            vst1q_u16(pd.add(i + 8), vreinterpretq_u16_s16(bin1));
            i += 16;
        }
        if i + 8 <= width {
            let y = ld(luma, i);
            let keep = vcltq_u16(y, sat);
            ks0 = vpadalq_u16(ks0, vandq_u16(y, keep));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep));
            ls0 = vpadalq_u16(ls0, y);
            let bin = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y)), k);
            st(dst_bins, i, vreinterpretq_u16_s16(bin));
            i += 8;
        }
        (
            i,
            [
                vaddvq_u32(vaddq_u32(ks0, ks1)),
                vaddvq_s32(vaddq_s32(n0, n1)).wrapping_neg() as u32,
                vaddvq_u32(vaddq_u32(ls0, ls1)),
            ],
        )
    }
}

/// # Safety
/// As [`unpack`]; the rows hold `width` 12-bit samples, `dst` `width`, and `bins <= 4096`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn luma_bins(
    rgb: [&[u16]; 3],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> usize {
    let mut i = 0;
    // SAFETY: 8 lanes of each row at `i`, `i + 8 <= width`.
    unsafe {
        let k = vdupq_n_s16(bins as i16);
        while i + 8 <= width {
            let (r, g, b) = (ld(rgb[0], i), ld(rgb[1], i), ld(rgb[2], i));
            let y = vrhaddq_u16(vhaddq_u16(r, b), g);
            let bin = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y)), k);
            st(dst, i, vreinterpretq_u16_s16(bin));
            i += 8;
        }
    }
    i
}

/// # Safety
/// NEON must be available; `luma` holds `width` 12-bit samples. Returns quads done and sums.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn mono_zone_sums(
    luma: &[u16],
    width: usize,
    sat: u16,
) -> (usize, [u32; 3]) {
    let mut i = 0;
    // SAFETY: 16 (or 8) lanes of `luma` read at `i`.
    unsafe {
        let z = vdupq_n_u32(0);
        let (mut ks0, mut ls0) = (z, z);
        let (mut ks1, mut ls1) = (z, z);
        let (mut n0, mut n1) = (vdupq_n_s32(0), vdupq_n_s32(0));
        let sat = vdupq_n_u16(sat);
        let pl = luma.as_ptr();
        while i + 16 <= width {
            let y0 = vld1q_u16(pl.add(i));
            let y1 = vld1q_u16(pl.add(i + 8));
            let keep0 = vcltq_u16(y0, sat);
            let keep1 = vcltq_u16(y1, sat);
            ks0 = vpadalq_u16(ks0, vandq_u16(y0, keep0));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep0));
            ls0 = vpadalq_u16(ls0, y0);
            ks1 = vpadalq_u16(ks1, vandq_u16(y1, keep1));
            n1 = vpadalq_s16(n1, vreinterpretq_s16_u16(keep1));
            ls1 = vpadalq_u16(ls1, y1);
            i += 16;
        }
        if i + 8 <= width {
            let y = ld(luma, i);
            let keep = vcltq_u16(y, sat);
            ks0 = vpadalq_u16(ks0, vandq_u16(y, keep));
            n0 = vpadalq_s16(n0, vreinterpretq_s16_u16(keep));
            ls0 = vpadalq_u16(ls0, y);
            i += 8;
        }
        (
            i,
            [
                vaddvq_u32(vaddq_u32(ks0, ks1)),
                vaddvq_s32(vaddq_s32(n0, n1)).wrapping_neg() as u32,
                vaddvq_u32(vaddq_u32(ls0, ls1)),
            ],
        )
    }
}

/// # Safety
/// NEON must be available; `luma` and `dst` hold `width` 12-bit samples, and `bins <= 4096`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn mono_luma_bins(
    luma: &[u16],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> usize {
    let mut i = 0;
    // SAFETY: 8 lanes of `luma` read and 8 lanes written to `dst` at `i`, `i + 8 <= width`.
    unsafe {
        let k = vdupq_n_s16(bins as i16);
        while i + 8 <= width {
            let y = ld(luma, i);
            let bin = vqdmulhq_s16(vreinterpretq_s16_u16(vshlq_n_u16::<3>(y)), k);
            st(dst, i, vreinterpretq_u16_s16(bin));
            i += 8;
        }
    }
    i
}

/// # Safety
/// NEON must be available; `a`, `b`, and `dst` hold `width` samples, and `f_q15 <= 32767`.
#[target_feature(enable = "neon")]
pub(in crate::isp) unsafe fn lsc_lerp(
    a: &[u16],
    b: &[u16],
    dst: &mut [u16],
    f_q15: u16,
    width: usize,
) -> usize {
    let mut i = 0;
    // SAFETY: 8 lanes of `a` and `b` read and 8 lanes written to `dst` at `i`, `i + 8 <= width`.
    unsafe {
        let w0 = vdup_n_u16(32768 - f_q15);
        let w1 = vdup_n_u16(f_q15);
        while i + 8 <= width {
            let va = ld(a, i);
            let vb = ld(b, i);
            let lo = vshrn_n_u32::<15>(vmlal_u16(
                vmull_u16(vget_low_u16(va), w0),
                vget_low_u16(vb),
                w1,
            ));
            let hi = vshrn_n_u32::<15>(vmlal_u16(
                vmull_u16(vget_high_u16(va), w0),
                vget_high_u16(vb),
                w1,
            ));
            st(dst, i, vcombine_u16(lo, hi));
            i += 8;
        }
    }
    i
}
