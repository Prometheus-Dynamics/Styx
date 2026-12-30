//! x86 leaves, chosen per call from the CPU's features (AVX2, then SSSE3, then SSE2). Each
//! returns the pixels it handled; the dispatcher finishes the row with the scalar kernel.

pub(super) mod h264;
pub(super) mod jfif;
pub(super) mod jpeg;
pub(super) mod rows;
pub(super) mod yuv;

use super::{SimdBackend, X86FeatureSet};

fn done(backend: SimdBackend, pixels: usize) -> Option<(SimdBackend, usize)> {
    (pixels > 0).then_some((backend, pixels))
}

pub(super) fn swap_rb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    // SAFETY: the feature each needs was detected; the dispatcher sized
    // the rows for `width` pixels.
    if f.avx2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::swap_rb24_avx2(src, dst, width)
        });
    }
    if f.ssse3 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::swap_rb24_ssse3(src, dst, width)
        });
    }
    None
}

pub(super) fn swap_rb32_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && width >= 8 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::swap_rb32_avx2(src, dst, width)
        });
    }
    if f.ssse3 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::swap_rb32_ssse3(src, dst, width)
        });
    }
    if f.sse2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::swap_rb32_sse2(src, dst, width)
        });
    }
    None
}

pub(super) fn x32_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    swap: bool,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::x32_to_rgb24_avx2(src, dst, width, swap)
        });
    }
    if f.ssse3 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::x32_to_rgb24_ssse3(src, dst, width, swap)
        });
    }
    None
}

pub(super) fn rgb_to_luma_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    layout: super::ColorLayout,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().ssse3 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::rgb_to_luma_ssse3(src, dst, width, layout)
        });
    }
    None
}

pub(super) fn rgb24_to_rgba_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().ssse3 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::rgb24_to_rgba_ssse3(src, dst, width)
        });
    }
    None
}

pub(super) fn gray8_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::gray8_to_rgb24_avx2(src, dst, width)
        });
    }
    if f.ssse3 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::gray8_to_rgb24_ssse3(src, dst, width)
        });
    }
    None
}

pub(super) fn gray16le_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().ssse3 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::gray16le_to_rgb24_ssse3(src, dst, width)
        });
    }
    None
}

pub(super) fn rgb48le_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    swap: bool,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if swap {
        return f
            .ssse3
            .then(|| {
                // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
                (SimdBackend::X86Ssse3, unsafe {
                    rows::rgb48le_to_rgb24_swap_ssse3(src, dst, width)
                })
            })
            .filter(|(_, n)| *n > 0);
    }
    if f.sse2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::rgb48le_to_rgb24_sse2(src, dst, width)
        });
    }
    None
}

pub(super) fn yuyv_luma_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && width >= 32 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::yuyv_luma_avx2(src, dst, width)
        });
    }
    if f.sse2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::yuyv_luma_sse2(src, dst, width)
        });
    }
    None
}

pub(super) fn yuyv_chroma_row(
    a: &[u8],
    b: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && width >= 32 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::yuyv_chroma_avx2(a, b, dst, width)
        });
    }
    if f.sse2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::yuyv_chroma_sse2(a, b, dst, width)
        });
    }
    None
}

pub(super) fn box2_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && width >= 32 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::box2_avx2(top, bottom, dst, width)
        });
    }
    if f.sse2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::box2_sse2(top, bottom, dst, width)
        });
    }
    None
}

pub(super) fn box2_uv_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && pairs >= 16 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `pairs` pairs.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::box2_uv_avx2(top, bottom, dst, pairs)
        });
    }
    if f.sse2 {
        // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `pairs` pairs.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::box2_uv_sse2(top, bottom, dst, pairs)
        });
    }
    None
}

pub(super) fn box2_uv_planar_row(
    top: &[u8],
    bottom: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && pairs >= 16 {
        // SAFETY: AVX2 detected above; caller sized slices for `pairs`.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::box2_uv_planar_avx2(top, bottom, u_dst, v_dst, pairs)
        });
    }
    if f.sse2 && pairs >= 8 {
        // SAFETY: SSE2 detected above; caller sized slices for `pairs`.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::box2_uv_planar_sse2(top, bottom, u_dst, v_dst, pairs)
        });
    }
    None
}

pub(super) fn yuyv_box2_luma_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && width >= 16 {
        // SAFETY: AVX2 detected above; caller sized slices for `width`.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::yuyv_box2_luma_avx2(top, bottom, dst, width)
        });
    }
    if f.sse2 && width >= 8 {
        // SAFETY: SSE2 detected above; caller sized slices for `width`.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::yuyv_box2_luma_sse2(top, bottom, dst, width)
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn yuyv_box2_chroma_row(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && pairs >= 8 {
        // SAFETY: AVX2 detected above; caller sized slices for `pairs`.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::yuyv_box2_chroma_avx2(r0, r1, r2, r3, u_dst, v_dst, pairs)
        });
    }
    if f.sse2 && pairs >= 4 {
        // SAFETY: SSE2 detected above; caller sized slices for `pairs`.
        return done(SimdBackend::X86Sse2, unsafe {
            rows::yuyv_box2_chroma_sse2(r0, r1, r2, r3, u_dst, v_dst, pairs)
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn yuyv_to_i420_pair_row(
    r0: &[u8],
    r1: &[u8],
    y0_dst: &mut [u8],
    y1_dst: &mut [u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && pairs >= 16 {
        // SAFETY: AVX2 detected; dispatcher sized all slices for `pairs`.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::yuyv_to_i420_pair_avx2(r0, r1, y0_dst, y1_dst, u_dst, v_dst, pairs)
        });
    }
    if f.ssse3 && pairs >= 8 {
        // SAFETY: SSSE3 detected; dispatcher sized all slices for `pairs`.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::yuyv_to_i420_pair_ssse3(r0, r1, y0_dst, y1_dst, u_dst, v_dst, pairs)
        });
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn yuyv_box2_i420_quad_row(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    y0_dst: &mut [u8],
    y1_dst: &mut [u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && pairs >= 8 {
        // SAFETY: AVX2 detected; dispatcher sized all slices for `pairs`.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::yuyv_box2_i420_quad_avx2(
                r0, r1, r2, r3, y0_dst, y1_dst, u_dst, v_dst, pairs,
            )
        });
    }
    None
}

pub(super) fn deinterleave_uv_row(
    src: &[u8],
    u: &mut [u8],
    v: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    let f = X86FeatureSet::detect();
    if f.avx2 && pairs >= 32 {
        // SAFETY: AVX2 detected above; caller sized slices for `pairs`.
        return done(SimdBackend::X86Avx2, unsafe {
            rows::deinterleave_uv_avx2(src, u, v, pairs)
        });
    }
    if f.ssse3 && pairs >= 16 {
        // SAFETY: SSSE3 detected above; caller sized slices for `pairs`.
        return done(SimdBackend::X86Ssse3, unsafe {
            rows::deinterleave_uv_ssse3(src, u, v, pairs)
        });
    }
    None
}

pub(super) fn reverse_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    bpp: usize,
) -> Option<(SimdBackend, core::ops::Range<usize>)> {
    let f = X86FeatureSet::detect();
    let (backend, range) = match bpp {
        1 if f.ssse3 => (
            SimdBackend::X86Ssse3,
            // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
            0..unsafe { rows::reverse_u8_ssse3(src, dst, width) },
        ),
        3 if f.ssse3 => {
            // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
            let (start, end) = unsafe { rows::reverse_rgb_ssse3(src, dst, width) };
            (SimdBackend::X86Ssse3, start..end)
        }
        1 | 2 | 4 if f.sse2 => (
            SimdBackend::X86Sse2,
            // SAFETY: the feature this leaf needs was detected above, and the dispatcher sized the rows for `width` pixels.
            0..unsafe { rows::reverse_sse2(src, dst, width, bpp) },
        ),
        _ => return None,
    };
    (!range.is_empty()).then_some((backend, range))
}

pub(super) fn fdct_quant_band(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &super::jpeg::FdctQuant,
    out: &mut [i16],
    masks: Option<&mut [u64]>,
) -> Option<SimdBackend> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above; caller asserted band/out/masks sizes.
        unsafe { jpeg::fdct_quant_avx2(band, stride, blocks, quant, out, masks) };
        return Some(SimdBackend::X86Avx2);
    }
    None
}

pub(super) fn fdct_quant_zigzag_band(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &super::jpeg::FdctQuant,
    out: &mut [i16],
    masks: &mut [u64],
) -> Option<SimdBackend> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above; caller asserted band/out/masks sizes.
        unsafe { jpeg::fdct_quant_zigzag_avx2(band, stride, blocks, quant, out, masks) };
        return Some(SimdBackend::X86Avx2);
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fdct_quant_nv12_chroma_zigzag_band(
    uv: &[u8],
    uv_stride: usize,
    blocks: usize,
    quant: &super::jpeg::FdctQuant,
    out_cb: &mut [i16],
    masks_cb: &mut [u64],
    out_cr: &mut [i16],
    masks_cr: &mut [u64],
) -> Option<SimdBackend> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above; caller asserted uv/out/masks sizes.
        unsafe {
            jpeg::fdct_quant_nv12_chroma_zigzag_avx2(
                uv, uv_stride, blocks, quant, out_cb, masks_cb, out_cr, masks_cr,
            )
        };
        return Some(SimdBackend::X86Avx2);
    }
    None
}

pub(super) fn nonzero_mask_64(coefs: &[i16; 64]) -> Option<u64> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above.
        return Some(unsafe { jpeg::nonzero_mask_64_avx2(coefs) });
    }
    None
}

pub(super) fn jfif_luma_row(
    y: &mut [u8],
    cb: &[u8],
    cr: &[u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above; the dispatcher sized the chroma for the luma.
        return done(SimdBackend::X86Avx2, unsafe {
            jfif::luma_avx2(y, cb, cr, m)
        });
    }
    None
}

pub(super) fn jfif_luma_row_into(
    src: &[u8],
    dst: &mut [u8],
    cb: &[u8],
    cr: &[u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above; the dispatcher sized all slices.
        return done(SimdBackend::X86Avx2, unsafe {
            jfif::luma_into_avx2(src, dst, cb, cr, m)
        });
    }
    None
}

pub(super) fn jfif_chroma_row(
    cb: &mut [u8],
    cr: &mut [u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above; the dispatcher sized both rows alike.
        return done(SimdBackend::X86Avx2, unsafe {
            jfif::chroma_avx2(cb, cr, m)
        });
    }
    None
}

pub(super) fn jfif_chroma_row_into(
    u_src: &[u8],
    v_src: &[u8],
    cb_dst: &mut [u8],
    cr_dst: &mut [u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above; the dispatcher sized all four rows alike.
        return done(SimdBackend::X86Avx2, unsafe {
            jfif::chroma_into_avx2(u_src, v_src, cb_dst, cr_dst, m)
        });
    }
    None
}

pub(super) fn nv12_rgb_row(
    y: &[u8],
    uv: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            yuv::nv12_rgb_avx2(y, uv, dst, width, m)
        });
    }
    None
}

pub(super) fn i420_rgb_row(
    y: &[u8],
    u: &[u8],
    v: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            yuv::i420_rgb_avx2(y, u, v, dst, width, m)
        });
    }
    None
}

pub(super) fn yuyv_rgb_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            yuv::yuyv_rgb_avx2(src, dst, width, m)
        });
    }
    None
}

pub(super) fn nv21_rgb_row(
    y: &[u8],
    vu: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            yuv::nv21_rgb_avx2(y, vu, dst, width, m)
        });
    }
    None
}

pub(super) fn yvyu_rgb_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above, and the dispatcher sized the rows for `width` pixels.
        return done(SimdBackend::X86Avx2, unsafe {
            yuv::yvyu_rgb_avx2(src, dst, width, m)
        });
    }
    None
}

/// The pixel pairs done.
#[allow(clippy::too_many_arguments)]
pub(super) fn rgb_ycc420(
    top: &[u8],
    bottom: &[u8],
    y_top: &mut [u8],
    y_bottom: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
    layout: super::ColorLayout,
) -> Option<(SimdBackend, usize)> {
    if X86FeatureSet::detect().avx2 {
        // SAFETY: AVX2 was detected above, and the dispatcher sized the rows for `width` pixels.
        let pixels =
            unsafe { jpeg::rgb_ycc420_avx2(top, bottom, y_top, y_bottom, cb, cr, width, layout) };
        return done(SimdBackend::X86Avx2, pixels / 2);
    }
    None
}
