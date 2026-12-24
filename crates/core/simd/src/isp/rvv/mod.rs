//! RISC-V vector (RVV 1.0) leaves of the software ISP, for CPUs whose kernel reports the V
//! extension (a RISC-V core with vectors; `crate::has_rvv`). Inline assembly that enables the
//! extension itself, so the same binary runs on cores without it, on the scalar kernels. Each
//! covers the whole row (the hardware picks the strip length) and must produce exactly the
//! scalar result.

mod bayer;
mod color;

use super::{RowKind, SimdBackend, YuvCoeffs};
use styx_format::CfaOrder;

/// One strip of assembly: `body` sets `{n}` with its `vsetvli` (the strip's pixels) and the
/// value is `n`. Every vector register is clobbered.
macro_rules! rvv {
    ([$($body:expr),* $(,)?], $($operands:tt)*) => {{
        let n: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v",
            $($body,)*
            ".option pop",
            n = out(reg) n,
            $($operands)*,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
            out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _,
            out("v12") _, out("v13") _, out("v14") _, out("v15") _, out("v16") _,
            out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _,
            out("v22") _, out("v23") _, out("v24") _, out("v25") _, out("v26") _,
            out("v27") _, out("v28") _, out("v29") _, out("v30") _, out("v31") _,
            options(nostack),
        );
        n
    }};
}
use rvv;

/// [`rvv!`] with Zvfh enabled for the assembler (half-precision vector arithmetic).
macro_rules! rvvh {
    ([$($body:expr),* $(,)?], $($operands:tt)*) => {{
        let n: usize;
        core::arch::asm!(
            ".option push",
            ".option arch, +v, +zvfh",
            $($body,)*
            ".option pop",
            n = out(reg) n,
            $($operands)*
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
            out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _,
            out("v12") _, out("v13") _, out("v14") _, out("v15") _, out("v16") _,
            out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _,
            out("v22") _, out("v23") _, out("v24") _, out("v25") _, out("v26") _,
            out("v27") _, out("v28") _, out("v29") _, out("v30") _, out("v31") _,
            options(nostack),
        );
        n
    }};
}
mod post;
pub(super) use post::*;
/// FP16 leaves (Zvfh).
pub(super) mod half;

/// Strips over `units`: `strip(done, left)` does some of the `left` units after the first
/// `done` and returns how many.
fn strips(units: usize, mut strip: impl FnMut(usize, usize) -> usize) {
    let mut done = 0;
    while done < units {
        done += strip(done, units - done);
    }
}

/// `Some((Rvv, done))` when the CPU has vectors and there is something to do.
fn run(done: usize, leaf: impl FnOnce()) -> Option<(SimdBackend, usize)> {
    if done == 0 || !crate::has_rvv() {
        return None;
    }
    leaf();
    Some((SimdBackend::Rvv, done))
}

// SAFETY (every leaf below): `run` calls it only with the V extension, for `done` pixels the
// dispatcher sized every row for.

pub(super) fn unpack_raw10_row(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width / 4` RAW10 groups.
    run(width / 4 * 4, || unsafe {
        bayer::unpack_raw10(src, dst, width / 4)
    })
}

pub(super) fn unpack_raw10_hi_le_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width / 4` RAW10 groups.
    run(width / 4 * 4, || unsafe {
        bayer::unpack_raw10_hi_le(src, dst, width / 4)
    })
}

pub(super) fn widen_u8_hi_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width` samples.
    run(width, || unsafe { bayer::widen_u8_hi(src, dst, width) })
}

pub(super) fn shl_u16_le_row(
    src: &[u16],
    dst: &mut [u8],
    shift: u32,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width` samples.
    run(width, || unsafe {
        bayer::shl_u16_le(src, dst, shift, width)
    })
}

pub(super) fn unpack_raw12_row(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width / 2` RAW12 pairs.
    run(width / 2 * 2, || unsafe {
        bayer::unpack_raw12(src, dst, width / 2)
    })
}

pub(super) fn front_row(
    row: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    shift: u32,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width / 2` pairs.
    run(width / 2 * 2, || unsafe {
        bayer::front(row, black, gains, shift, width / 2)
    })
}

pub(super) fn front_raw10_row(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width / 4` RAW10 groups.
    run(width / 4 * 4, || unsafe {
        bayer::front_raw10(src, dst, black, gains, width / 4)
    })
}

pub(super) fn demosaic_bilinear_row(
    rows: [&[u16]; 3],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized all slices for `width`.
    run(width, || unsafe {
        bayer::demosaic_bilinear(rows, out, width, kind)
    })
}

pub(super) fn demosaic_mhc_row(
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized all slices for `width`.
    run(width, || unsafe {
        bayer::demosaic_mhc(rows, out, width, kind)
    })
}

pub(super) fn demosaic_edge_row(
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized all slices for `width`.
    run(width, || unsafe {
        bayer::demosaic_edge(rows, out, width, kind)
    })
}

pub(super) fn bayer_luma_row(
    rows: [&[u16]; 3],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized all slices for `width`.
    run(width, || unsafe { bayer::bayer_luma(rows, dst, width) })
}

pub(super) fn quad_rgb_row(
    top: &[u16],
    bottom: &[u16],
    out: [&mut [u16]; 3],
    width: usize,
    pattern: CfaOrder,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized all slices for `width`.
    run(width, || unsafe {
        bayer::quad_rgb(top, bottom, out, width, pattern)
    })
}

pub(super) fn quad_luma_row(
    top: &[u16],
    bottom: &[u16],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized all slices for `width`.
    run(width, || unsafe {
        bayer::quad_luma(top, bottom, dst, width)
    })
}

pub(super) fn ccm_row(
    planes: [&mut [u16]; 3],
    m: &[i16; 9],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized `planes` for `width`.
    run(width, || unsafe { color::ccm(planes, m, width) })
}

pub(super) fn narrow_row(
    src: &[u16],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized `src` and `dst` for `width`.
    run(width, || unsafe { color::narrow(src, dst, width) })
}

pub(super) fn lut_row(
    src: &[u16],
    dst: &mut [u8],
    lut: &super::ToneLut,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized `src` and `dst` for `width`.
    run(width, || unsafe { color::lut(src, dst, lut.full(), width) })
}

pub(super) fn poly_row(
    src: &[u16],
    dst: &mut [u8],
    poly: &super::poly::PolyTone,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized `src` and `dst` for `width`.
    run(width, || unsafe { color::poly(src, dst, &poly.c, width) })
}

pub(super) fn interleave_rgb_row(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized `planes` and `dst` for `width`.
    run(width, || unsafe {
        color::interleave_rgb(planes, dst, width)
    })
}

pub(super) fn rgb_to_y_row(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized `planes` and `dst` for `width`.
    run(width, || unsafe { color::rgb_to_y(planes, dst, width, c) })
}

// Many borrowed rows, as the scalar oracle.
#[allow(clippy::too_many_arguments)]
pub(super) fn rgb_to_uv_row(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized all slices for `width`.
    run(width, || unsafe {
        color::rgb_to_uv(top, bottom, u, v, width, c, interleaved)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn quad_rgb_narrow_yuv_rows(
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
) -> Option<(SimdBackend, usize)> {
    const CHUNK: usize = 64;
    let even = width & !1;
    run(even, || {
        let mut q0 = [[0u16; CHUNK]; 3];
        let mut q1 = [[0u16; CHUNK]; 3];
        let mut top8 = [[0u8; CHUNK]; 3];
        let mut bot8 = [[0u8; CHUNK]; 3];
        let mut off = 0;
        while off < even {
            let n = (even - off).min(CHUNK);
            // SAFETY: `run` verified RVV availability; slices hold `2 * n` input samples and `n` outputs.
            unsafe {
                let [r0, g0, b0] = &mut q0;
                bayer::quad_rgb(
                    &top0[2 * off..],
                    &bot0[2 * off..],
                    [&mut r0[..n], &mut g0[..n], &mut b0[..n]],
                    n,
                    pattern,
                );
                let [r1, g1, b1] = &mut q1;
                bayer::quad_rgb(
                    &top1[2 * off..],
                    &bot1[2 * off..],
                    [&mut r1[..n], &mut g1[..n], &mut b1[..n]],
                    n,
                    pattern,
                );
                for ch in 0..3 {
                    color::narrow(&q0[ch][..n], &mut top8[ch][..n], n);
                    color::narrow(&q1[ch][..n], &mut bot8[ch][..n], n);
                }
                let t = [&top8[0][..n], &top8[1][..n], &top8[2][..n]];
                let b = [&bot8[0][..n], &bot8[1][..n], &bot8[2][..n]];
                color::rgb_to_y(t, &mut y0[off..], n, c);
                color::rgb_to_y(b, &mut y1[off..], n, c);
                let (cu, cv) = if interleaved {
                    (&mut u[off..], &mut [][..])
                } else {
                    (&mut u[off / 2..], &mut v[off / 2..])
                };
                color::rgb_to_uv(t, b, cu, cv, n / 2, c, interleaved);
            }
            off += n;
        }
    })
}

pub(super) fn zone_sums(
    rgb: [&[u16]; 3],
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 5])> {
    let mut sums = [0; 5];
    run(width, || {
        // SAFETY: `run` checks RVV availability and dispatcher sized `rgb` for `width`.
        sums = unsafe { bayer::zone_sums(rgb, width, sat) }
    })
    .map(|(backend, done)| (backend, done, sums))
}

pub(super) fn luma_bins_row(
    rgb: [&[u16]; 3],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and dispatcher sized `rgb` and `dst` for `width`.
    run(width, || unsafe { bayer::luma_bins(rgb, dst, bins, width) })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rgb8_pair_to_yuv420_rows(
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> Option<(SimdBackend, usize)> {
    let even = width & !1;
    // SAFETY: `run` checks RVV availability and slices hold `even` pixels.
    run(even, || unsafe {
        color::rgb_to_y(top, y0, even, c);
        color::rgb_to_y(bottom, y1, even, c);
        color::rgb_to_uv(top, bottom, u, v, even / 2, c, interleaved);
    })
}

pub(super) fn mono_luma_bins_row(
    luma: &[u16],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width` samples.
    run(width, || unsafe {
        bayer::mono_luma_bins(luma, dst, bins, width)
    })
}

pub(super) fn lsc_lerp_row(
    a: &[u16],
    b: &[u16],
    dst: &mut [u16],
    f_q15: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: `run` checks RVV availability and slices hold `width` samples.
    run(width, || unsafe {
        bayer::lsc_lerp(a, b, dst, f_q15, width)
    })
}
