//! AArch64 NEON leaves (NEON is part of the AArch64 baseline). Each returns the pixels it
//! handled; the dispatcher finishes the row with the scalar kernel.
//!
//! SAFETY (every leaf call below): NEON is always available on AArch64, and the dispatcher
//! sized the slices for `width` pixels as each leaf documents.

mod bayer;
pub(super) mod color;
pub(super) mod half;
mod post;
pub(super) use post::*;

use super::{RowKind, SimdBackend, YuvCoeffs};
use styx_format::CfaOrder;

fn done(pixels: usize) -> Option<(SimdBackend, usize)> {
    (pixels > 0).then_some((SimdBackend::Neon, pixels))
}

pub(super) fn unpack_raw10_row(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `src` and `dst` for `width`.
    done(unsafe { bayer::unpack(src, dst, width, false) })
}

pub(super) fn unpack_raw10_hi_le_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized `src`/`dst` for `width`.
    done(unsafe { bayer::unpack_raw10_hi_le(src, dst, width) })
}

pub(super) fn widen_u8_hi_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized `src`/`dst` for `width`.
    done(unsafe { bayer::widen_u8_hi(src, dst, width) })
}

pub(super) fn shl_u16_le_row(
    src: &[u16],
    dst: &mut [u8],
    shift: u32,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized `src`/`dst` for `width`.
    done(unsafe { bayer::shl_u16_le(src, dst, shift, width) })
}

pub(super) fn unpack_raw12_row(
    src: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `src` and `dst` for `width`.
    done(unsafe { bayer::unpack(src, dst, width, true) })
}

pub(super) fn front_row(
    row: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    shift: u32,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `row` and `gains` for `width`.
    done(unsafe { bayer::front(row, black, gains, shift, width) })
}

pub(super) fn front_raw10_row(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized slices for `width`.
    done(unsafe { bayer::front_raw10(src, dst, black, gains, width) })
}

pub(super) fn front_u8_row(
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized slices for `width`.
    done(unsafe { bayer::front_u8(src, dst, black, gains, width) })
}

pub(super) fn demosaic_bilinear_row(
    rows: [&[u16]; 3],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { bayer::demosaic_bilinear(rows, out, width, kind) })
}

pub(super) fn demosaic_mhc_row(
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { bayer::demosaic_mhc(rows, out, width, kind) })
}

pub(super) fn demosaic_edge_row(
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { bayer::demosaic_edge(rows, out, width, kind) })
}

pub(super) fn bayer_luma_row(
    rows: [&[u16]; 3],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { bayer::bayer_luma(rows, dst, width) })
}

pub(super) fn bayer_luma_u8_row(
    rows: [&[u8]; 3],
    base: usize,
    dst: &mut [u16],
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized interior columns for `dst`.
    done(unsafe { bayer::bayer_luma_u8(rows, base, dst) })
}

pub(super) fn quad_luma_u8_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { bayer::quad_luma_u8(top, bottom, dst, width) })
}

pub(super) fn quad_rgb_row(
    top: &[u16],
    bottom: &[u16],
    out: [&mut [u16]; 3],
    width: usize,
    pattern: CfaOrder,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { bayer::quad_rgb(top, bottom, out, width, pattern) })
}

pub(super) fn quad_luma_row(
    top: &[u16],
    bottom: &[u16],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { bayer::quad_luma(top, bottom, dst, width) })
}

pub(super) fn ccm_row(
    planes: [&mut [u16]; 3],
    m: &[i16; 9],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `planes` for `width`.
    done(unsafe { color::ccm(planes, m, width) })
}

pub(super) fn narrow_row(
    src: &[u16],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `src` and `dst` for `width`.
    done(unsafe { color::narrow(src, dst, width) })
}

pub(super) fn lut_row(
    src: &[u16],
    dst: &mut [u8],
    lut: &super::ToneLut,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `src` and `dst` for `width`.
    done(unsafe { color::lut(src, dst, lut.full(), width) })
}

pub(super) fn poly_row(
    src: &[u16],
    dst: &mut [u8],
    poly: &super::poly::PolyTone,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `src` and `dst` for `width`.
    done(unsafe { color::poly(src, dst, &poly.c, width) })
}

pub(super) fn interleave_rgb_row(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `planes` and `dst` for `width`.
    done(unsafe { color::interleave_rgb(planes, dst, width) })
}

pub(super) fn rgb_to_y_row(
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `planes` and `dst` for `width`.
    done(unsafe { color::rgb_to_y(planes, dst, width, c) })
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
    // SAFETY: NEON is AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe { color::rgb_to_uv(top, bottom, u, v, width, c, interleaved) })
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
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe {
        color::quad_rgb_narrow_yuv(
            top0,
            bot0,
            top1,
            bot1,
            y0,
            y1,
            u,
            v,
            width,
            pattern,
            c,
            interleaved,
        )
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bilinear_lut_yuv420_rows(
    rows: [&[u16]; 4],
    y0: &mut [u8],
    y1: &mut [u8],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    kind0: RowKind,
    lut: &[u8; 4096],
    c: &YuvCoeffs,
    interleaved: bool,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe {
        color::bilinear_lut_yuv420(rows, y0, y1, u, v, width, kind0, lut, c, interleaved)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn quad_rgb_lut_yuv_rows(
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
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe {
        color::quad_rgb_lut_yuv(
            top0,
            bot0,
            top1,
            bot1,
            y0,
            y1,
            u,
            v,
            width,
            pattern,
            lut,
            c,
            interleaved,
        )
    })
}

pub(super) fn zone_sums(
    rgb: [&[u16]; 3],
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 5])> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `rgb` for `width`.
    let (done, sums) = unsafe { bayer::zone_sums(rgb, width, sat) };
    (done > 0).then_some((SimdBackend::Neon, done, sums))
}

pub(super) fn zone_sums_and_bins(
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 5])> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `rgb` and `dst_bins` for `width`.
    let (done, sums) = unsafe { bayer::zone_sums_and_bins(rgb, dst_bins, bins, width, sat) };
    (done > 0).then_some((SimdBackend::Neon, done, sums))
}

pub(super) fn mono_zone_sums_and_bins(
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 3])> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `luma` and `dst_bins` for `width`.
    let (done, sums) = unsafe { bayer::mono_zone_sums_and_bins(luma, dst_bins, bins, width, sat) };
    (done > 0).then_some((SimdBackend::Neon, done, sums))
}

pub(super) fn luma_bins_row(
    rgb: [&[u16]; 3],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is AArch64 baseline; dispatcher sized `rgb` and `dst` for `width`.
    done(unsafe { bayer::luma_bins(rgb, dst, bins, width) })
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
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized all slices for `width`.
    done(unsafe {
        color::rgb8_pair_to_yuv420(top, bottom, y0, y1, u, v, width, c, interleaved)
    })
}

pub(super) fn mono_zone_sums(
    luma: &[u16],
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 3])> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized `luma` for `width`.
    let (done, sums) = unsafe { bayer::mono_zone_sums(luma, width, sat) };
    (done > 0).then_some((SimdBackend::Neon, done, sums))
}

pub(super) fn mono_luma_bins_row(
    luma: &[u16],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized slices for `width`.
    done(unsafe { bayer::mono_luma_bins(luma, dst, bins, width) })
}

pub(super) fn lsc_lerp_row(
    a: &[u16],
    b: &[u16],
    dst: &mut [u16],
    f_q15: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of AArch64 baseline; dispatcher sized slices for `width`.
    done(unsafe { bayer::lsc_lerp(a, b, dst, f_q15, width) })
}
