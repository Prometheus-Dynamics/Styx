//! x86 leaves, chosen per call from the given CPU features (AVX-512 VBMI for the tone table,
//! AVX2, then SSSE3 or SSE2). The
//! dispatchers pass the detected features; tests pass restricted sets to reach every leaf. Each
//! returns the pixels it handled; the dispatcher finishes the row with the scalar kernel.

mod bayer;
mod color;
pub(super) mod tone;
mod tone512;
mod vec;

use super::{RowKind, SimdBackend, X86FeatureSet, YuvCoeffs};
use styx_format::CfaOrder;

fn done(backend: SimdBackend, pixels: usize) -> Option<(SimdBackend, usize)> {
    (pixels > 0).then_some((backend, pixels))
}

/// Run the AVX2 leaf when available and the row holds at least `avx_min` pixels, else the
/// SSE2 one.
macro_rules! pick {
    ($f:expr, $width:expr, $avx_min:expr, $avx:expr, $sse:expr) => {{
        // SAFETY (every leaf): the feature it needs was detected; the dispatcher sized the
        // slices for `width` pixels.
        if $f.avx2 && $width >= $avx_min {
            // SAFETY: the feature this leaf needs was detected by the dispatcher, and the rows are sized for the width.
            done(SimdBackend::X86Avx2, unsafe { $avx })
        } else if $f.sse2 {
            // SAFETY: the feature this leaf needs was detected by the dispatcher, and the rows are sized for the width.
            done(SimdBackend::X86Sse2, unsafe { $sse })
        } else {
            None
        }
    }};
}

mod post;
pub(super) use post::*;

fn unpack(
    f: X86FeatureSet,
    src: &[u8],
    dst: &mut [u16],
    width: usize,
    raw12: bool,
) -> Option<(SimdBackend, usize)> {
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected; the leaf bounds-checks its loads against `src`.
        return done(SimdBackend::X86Avx2, unsafe {
            color::unpack_avx2(src, dst, width, raw12)
        });
    }
    if f.ssse3 {
        // SAFETY: SSSE3 detected; as above.
        return done(SimdBackend::X86Ssse3, unsafe {
            color::unpack_ssse3(src, dst, width, raw12)
        });
    }
    None
}

pub(super) fn unpack_raw10_row(
    f: X86FeatureSet,
    src: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    unpack(f, src, dst, width, false)
}

pub(super) fn front_raw10_row(
    f: X86FeatureSet,
    src: &[u8],
    dst: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected; leaf bounds-checks `src` and slices are sized for `width`.
        return done(SimdBackend::X86Avx2, unsafe {
            color::front_raw10_avx2(src, dst, black, gains, width)
        });
    }
    if f.ssse3 {
        // SAFETY: SSSE3 detected; as above.
        return done(SimdBackend::X86Ssse3, unsafe {
            color::front_raw10_ssse3(src, dst, black, gains, width)
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn quad_rgb_narrow_yuv_rows(
    f: X86FeatureSet,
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
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected; dispatcher sized all slices for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            color::quad_rgb_narrow_yuv_avx2(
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
        });
    }
    None
}

pub(super) fn unpack_raw10_hi_le_row(
    f: X86FeatureSet,
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected; the leaf bounds-checks its loads against `src`.
        return done(SimdBackend::X86Avx2, unsafe {
            color::unpack_raw10_hi_le_avx2(src, dst, width)
        });
    }
    if f.ssse3 {
        // SAFETY: SSSE3 detected; as above.
        return done(SimdBackend::X86Ssse3, unsafe {
            color::unpack_raw10_hi_le_ssse3(src, dst, width)
        });
    }
    None
}

pub(super) fn widen_u8_hi_row(
    f: X86FeatureSet,
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        color::widen_u8_hi_avx2(src, dst, width),
        color::widen_u8_hi_sse2(src, dst, width)
    )
}

pub(super) fn shl_u16_le_row(
    f: X86FeatureSet,
    src: &[u16],
    dst: &mut [u8],
    shift: u32,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        color::shl_u16_le_avx2(src, dst, shift, width),
        color::shl_u16_le_sse2(src, dst, shift, width)
    )
}

pub(super) fn unpack_raw12_row(
    f: X86FeatureSet,
    src: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    unpack(f, src, dst, width, true)
}

pub(super) fn front_row(
    f: X86FeatureSet,
    row: &mut [u16],
    black: [u16; 2],
    gains: &[u16],
    shift: u32,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::front_avx2(row, black, gains, shift, width),
        bayer::front_sse2(row, black, gains, shift, width)
    )
}

pub(super) fn demosaic_bilinear_row(
    f: X86FeatureSet,
    rows: [&[u16]; 3],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::demosaic_bilinear_avx2(rows, out, width, kind),
        bayer::demosaic_bilinear_sse2(rows, out, width, kind)
    )
}

pub(super) fn demosaic_mhc_row(
    f: X86FeatureSet,
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::demosaic_mhc_avx2(rows, out, width, kind),
        bayer::demosaic_mhc_sse2(rows, out, width, kind)
    )
}

pub(super) fn demosaic_edge_row(
    f: X86FeatureSet,
    rows: [&[u16]; 5],
    out: [&mut [u16]; 3],
    width: usize,
    kind: RowKind,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::demosaic_edge_avx2(rows, out, width, kind),
        bayer::demosaic_edge_sse2(rows, out, width, kind)
    )
}

pub(super) fn bayer_luma_row(
    f: X86FeatureSet,
    rows: [&[u16]; 3],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::bayer_luma_avx2(rows, dst, width),
        bayer::bayer_luma_sse2(rows, dst, width)
    )
}

pub(super) fn quad_rgb_row(
    f: X86FeatureSet,
    top: &[u16],
    bottom: &[u16],
    out: [&mut [u16]; 3],
    width: usize,
    pattern: CfaOrder,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::quad_rgb_avx2(top, bottom, out, width, pattern),
        bayer::quad_rgb_sse2(top, bottom, out, width, pattern)
    )
}

pub(super) fn luma_bins_row(
    f: X86FeatureSet,
    rgb: [&[u16]; 3],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::luma_bins_avx2(rgb, dst, bins, width),
        bayer::luma_bins_sse2(rgb, dst, bins, width)
    )
}

pub(super) fn zone_sums_and_bins(
    f: X86FeatureSet,
    rgb: [&[u16]; 3],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 5])> {
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected above and slices hold `width` 12-bit samples.
        let (mut done, mut sums) =
            unsafe { bayer::zone_sums_and_bins_avx2(rgb, dst_bins, bins, width, sat) };
        if width - done >= 8 {
            // SAFETY: SSE2 is guaranteed with AVX2 and slices hold `width` 12-bit samples.
            let (d2, s2) = unsafe {
                bayer::zone_sums_and_bins_sse2(
                    [&rgb[0][done..], &rgb[1][done..], &rgb[2][done..]],
                    &mut dst_bins[done..],
                    bins,
                    width - done,
                    sat,
                )
            };
            done += d2;
            sums[0] += s2[0];
            sums[1] += s2[1];
            sums[2] += s2[2];
            sums[3] += s2[3];
            sums[4] += s2[4];
        }
        return Some((SimdBackend::X86Avx2, done, sums));
    }
    if f.sse2 && width >= 8 {
        // SAFETY: SSE2 detected above and slices hold `width` 12-bit samples.
        let (done, sums) = unsafe { bayer::zone_sums_and_bins_sse2(rgb, dst_bins, bins, width, sat) };
        return Some((SimdBackend::X86Sse2, done, sums));
    }
    None
}

pub(super) fn mono_zone_sums_and_bins(
    f: X86FeatureSet,
    luma: &[u16],
    dst_bins: &mut [u16],
    bins: u16,
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 3])> {
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected above and slices hold `width` 12-bit samples.
        let (mut done, mut sums) =
            unsafe { bayer::mono_zone_sums_and_bins_avx2(luma, dst_bins, bins, width, sat) };
        if width - done >= 8 {
            // SAFETY: SSE2 is guaranteed with AVX2 and slices hold `width` 12-bit samples.
            let (d2, s2) = unsafe {
                bayer::mono_zone_sums_and_bins_sse2(
                    &luma[done..],
                    &mut dst_bins[done..],
                    bins,
                    width - done,
                    sat,
                )
            };
            done += d2;
            sums[0] += s2[0];
            sums[1] += s2[1];
            sums[2] += s2[2];
        }
        return Some((SimdBackend::X86Avx2, done, sums));
    }
    if f.sse2 && width >= 8 {
        // SAFETY: SSE2 detected above and slices hold `width` 12-bit samples.
        let (done, sums) =
            unsafe { bayer::mono_zone_sums_and_bins_sse2(luma, dst_bins, bins, width, sat) };
        return Some((SimdBackend::X86Sse2, done, sums));
    }
    None
}

pub(super) fn mono_luma_bins_row(
    f: X86FeatureSet,
    luma: &[u16],
    dst: &mut [u16],
    bins: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::mono_luma_bins_avx2(luma, dst, bins, width),
        bayer::mono_luma_bins_sse2(luma, dst, bins, width)
    )
}

pub(super) fn lsc_lerp_row(
    f: X86FeatureSet,
    a: &[u16],
    b: &[u16],
    dst: &mut [u16],
    f_q15: u16,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::lsc_lerp_avx2(a, b, dst, f_q15, width),
        bayer::lsc_lerp_sse2(a, b, dst, f_q15, width)
    )
}

/// See `scalar::bayer_luma_u8_row`: SSE2 leaf (the 8-bit luma of the interior columns).
pub(super) fn bayer_luma_u8_row(
    f: X86FeatureSet,
    rows: [&[u8]; 3],
    base: usize,
    dst: &mut [u16],
) -> Option<(SimdBackend, usize)> {
    if f.avx2 && dst.len() >= 16 {
        // SAFETY: AVX2 was detected above; the dispatcher sized the rows for the interior columns.
        let n = unsafe { bayer::bayer_luma_u8_avx2(rows, base, dst) };
        return (n > 0).then_some((SimdBackend::X86Avx2, n));
    }
    if !f.sse2 {
        return None;
    }
    // SAFETY: SSE2 was detected above; the dispatcher sized the rows for the interior columns.
    let n = unsafe { bayer::bayer_luma_u8_sse2(rows, base, dst) };
    (n > 0).then_some((SimdBackend::X86Sse2, n))
}

/// See `scalar::quad_luma_u8_row`: SSE2 leaf.
pub(super) fn quad_luma_u8_row(
    f: X86FeatureSet,
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 was detected above; the dispatcher sized the rows for `width` quads.
        let n = unsafe { bayer::quad_luma_u8_avx2(top, bottom, dst, width) };
        return (n > 0).then_some((SimdBackend::X86Avx2, n));
    }
    if !f.sse2 {
        return None;
    }
    // SAFETY: SSE2 was detected above; the dispatcher sized the rows for `width` quads.
    let n = unsafe { bayer::quad_luma_u8_sse2(top, bottom, dst, width) };
    (n > 0).then_some((SimdBackend::X86Sse2, n))
}

pub(super) fn quad_luma_row(
    f: X86FeatureSet,
    top: &[u16],
    bottom: &[u16],
    dst: &mut [u16],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        bayer::quad_luma_avx2(top, bottom, dst, width),
        bayer::quad_luma_sse2(top, bottom, dst, width)
    )
}

pub(super) fn ccm_row(
    f: X86FeatureSet,
    planes: [&mut [u16]; 3],
    m: &[i16; 9],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the feature each leaf needs was detected; the dispatcher sized the planes.
    if f.avx2 && width >= 16 {
        // SAFETY: the feature this leaf needs was detected by the dispatcher, and the rows are sized for the width.
        return done(SimdBackend::X86Avx2, unsafe {
            color::ccm_avx2(planes, m, width)
        });
    }
    if f.ssse3 {
        // SAFETY: the feature this leaf needs was detected by the dispatcher, and the rows are sized for the width.
        return done(SimdBackend::X86Ssse3, unsafe {
            color::ccm_ssse3(planes, m, width)
        });
    }
    None
}

pub(super) fn narrow_row(
    f: X86FeatureSet,
    src: &[u16],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        32,
        color::narrow_avx2(src, dst, width),
        color::narrow_sse2(src, dst, width)
    )
}

pub(super) fn lut_row(
    f: X86FeatureSet,
    src: &[u16],
    dst: &mut [u8],
    lut: &super::ToneLut,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    if f.avx512vbmi && width >= 64 {
        // SAFETY: AVX-512 F, BW and VBMI detected; the slices hold `width` pixels.
        return done(SimdBackend::X86Avx512Vbmi, unsafe {
            tone512::lut_avx512vbmi(src, dst, &lut.nodes, width)
        });
    }
    if !f.avx2 {
        return None;
    }
    // SAFETY: AVX2 detected; the dispatcher sized the slices for `width` pixels.
    done(SimdBackend::X86Avx2, unsafe {
        tone::lut_avx2(src, dst, &lut.cascades, width)
    })
}

pub(super) fn poly_row(
    f: X86FeatureSet,
    src: &[u16],
    dst: &mut [u8],
    poly: &super::poly::PolyTone,
    width: usize,
) -> Option<(SimdBackend, usize)> {
    if !f.avx2 {
        return None;
    }
    // SAFETY: AVX2 detected; the dispatcher sized the slices for `width` pixels.
    done(SimdBackend::X86Avx2, unsafe {
        tone::poly_avx2(src, dst, &poly.c, width)
    })
}

pub(super) fn interleave_rgb_row(
    f: X86FeatureSet,
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: SSSE3 detected; the dispatcher sized the slices.
    f.ssse3
        .then(|| {
            // SAFETY: the feature this leaf needs was detected by the dispatcher, and the rows are sized for the width.
            done(SimdBackend::X86Ssse3, unsafe {
                color::interleave_rgb_ssse3(planes, dst, width)
            })
        })
        .flatten()
}

pub(super) fn rgb_to_y_row(
    f: X86FeatureSet,
    planes: [&[u8]; 3],
    dst: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        32,
        color::rgb_to_y_avx2(planes, dst, width, c),
        color::rgb_to_y_sse2(planes, dst, width, c)
    )
}

// Many borrowed rows, as the scalar oracle.
#[allow(clippy::too_many_arguments)]
pub(super) fn rgb_to_uv_row(
    f: X86FeatureSet,
    top: [&[u8]; 3],
    bottom: [&[u8]; 3],
    u: &mut [u8],
    v: &mut [u8],
    width: usize,
    c: &YuvCoeffs,
    interleaved: bool,
) -> Option<(SimdBackend, usize)> {
    pick!(
        f,
        width,
        16,
        color::rgb_to_uv_avx2(top, bottom, u, v, width, c, interleaved),
        color::rgb_to_uv_sse2(top, bottom, u, v, width, c, interleaved)
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rgb8_pair_to_yuv420_rows(
    f: X86FeatureSet,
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
    pick!(
        f,
        width,
        32,
        color::rgb8_pair_to_yuv420_avx2(top, bottom, y0, y1, u, v, width, c, interleaved),
        color::rgb8_pair_to_yuv420_sse2(top, bottom, y0, y1, u, v, width, c, interleaved)
    )
}

pub(super) fn zone_sums(
    f: X86FeatureSet,
    rgb: [&[u16]; 3],
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 5])> {
    // SAFETY: the feature each leaf needs was detected; the dispatcher sized the rows.
    let (backend, (done, sums)) = if f.avx2 && width >= 16 {
        // SAFETY: the feature this leaf needs was detected by the dispatcher, and the rows are sized for the width.
        (SimdBackend::X86Avx2, unsafe {
            bayer::zone_sums_avx2(rgb, width, sat)
        })
    } else if f.sse2 {
        // SAFETY: the feature this leaf needs was detected by the dispatcher, and the rows are sized for the width.
        (SimdBackend::X86Sse2, unsafe {
            bayer::zone_sums_sse2(rgb, width, sat)
        })
    } else {
        return None;
    };
    (done > 0).then_some((backend, done, sums))
}

pub(super) fn mono_zone_sums(
    f: X86FeatureSet,
    luma: &[u16],
    width: usize,
    sat: u16,
) -> Option<(SimdBackend, usize, [u32; 3])> {
    // SAFETY: the feature each leaf needs was detected; the dispatcher sized the row.
    let (backend, (done, sums)) = if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected by dispatcher, and `luma` is sized for `width`.
        (SimdBackend::X86Avx2, unsafe {
            bayer::mono_zone_sums_avx2(luma, width, sat)
        })
    } else if f.sse2 {
        // SAFETY: SSE2 detected by dispatcher, and `luma` is sized for `width`.
        (SimdBackend::X86Sse2, unsafe {
            bayer::mono_zone_sums_sse2(luma, width, sat)
        })
    } else {
        return None;
    };
    (done > 0).then_some((backend, done, sums))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn quad_rgb_lut_yuv_rows(
    f: X86FeatureSet,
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
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected; dispatcher sized all slices for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            color::quad_rgb_lut_yuv_avx2(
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
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bilinear_lut_yuv420_rows(
    f: X86FeatureSet,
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
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected; dispatcher sized all slices for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            color::bilinear_lut_yuv420_avx2(
                rows,
                y0,
                y1,
                u,
                v,
                width,
                kind0,
                lut,
                c,
                interleaved,
            )
        });
    }
    None
}
