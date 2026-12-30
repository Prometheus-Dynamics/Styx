//! AArch64 NEON leaves (NEON is part of the AArch64 baseline). Each returns the pixels it
//! handled; the dispatcher finishes the row with the scalar kernel.

pub(super) mod h264;
pub(super) mod jfif;
pub(super) mod jpeg;
pub(super) mod rows;
pub(super) mod yuv;

use super::SimdBackend;

/// `Some((Neon, done))` for a leaf that handled `done` pixels, `None` when it handled none.
fn done(pixels: usize) -> Option<(SimdBackend, usize)> {
    (pixels > 0).then_some((SimdBackend::Neon, pixels))
}

pub(super) fn swap_rb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized both rows for `width`.
    done(unsafe { rows::swap_rb24(src, dst, width) })
}

pub(super) fn swap_rb32_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::swap_rb32(src, dst, width) })
}

pub(super) fn x32_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    swap: bool,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::x32_to_rgb24(src, dst, width, swap) })
}

pub(super) fn rgb_to_luma_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    layout: super::ColorLayout,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::rgb_to_luma(src, dst, width, layout) })
}

pub(super) fn rgb24_to_rgba_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::rgb24_to_rgba(src, dst, width) })
}

pub(super) fn gray8_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::gray8_to_rgb24(src, dst, width) })
}

pub(super) fn gray16le_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::gray16le_to_rgb24(src, dst, width) })
}

pub(super) fn rgb48le_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    swap: bool,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::rgb48le_to_rgb24(src, dst, width, swap) })
}

pub(super) fn yuyv_luma_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::yuyv_luma(src, dst, width) })
}

pub(super) fn yuyv_chroma_row(
    a: &[u8],
    b: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::yuyv_chroma(a, b, dst, width) })
}

pub(super) fn box2_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::box2(top, bottom, dst, width) })
}

pub(super) fn box2_uv_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: as above.
    done(unsafe { rows::box2_uv(top, bottom, dst, pairs) })
}

pub(super) fn box2_uv_planar_row(
    top: &[u8],
    bottom: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; caller sized slices for `pairs`.
    done(unsafe { rows::box2_uv_planar(top, bottom, u_dst, v_dst, pairs) })
}

pub(super) fn yuyv_box2_luma_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; caller sized slices for `width`.
    done(unsafe { rows::yuyv_box2_luma(top, bottom, dst, width) })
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
    // SAFETY: NEON is always available on AArch64; caller sized slices for `pairs`.
    done(unsafe { rows::yuyv_box2_chroma(r0, r1, r2, r3, u_dst, v_dst, pairs) })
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
    // SAFETY: NEON is part of the AArch64 baseline; caller sized slices for `pairs`.
    done(unsafe { rows::yuyv_to_i420_pair(r0, r1, y0_dst, y1_dst, u_dst, v_dst, pairs) })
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
    // SAFETY: NEON is part of the AArch64 baseline; caller sized slices for `pairs`.
    done(unsafe {
        rows::yuyv_box2_i420_quad(r0, r1, r2, r3, y0_dst, y1_dst, u_dst, v_dst, pairs)
    })
}

pub(super) fn deinterleave_uv_row(
    src: &[u8],
    u: &mut [u8],
    v: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is part of the AArch64 baseline; caller sized slices for `pairs`.
    done(unsafe { rows::deinterleave_uv(src, u, v, pairs) })
}

pub(super) fn reverse_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    bpp: usize,
) -> Option<(SimdBackend, core::ops::Range<usize>)> {
    // SAFETY: as above.
    let end = unsafe { rows::reverse(src, dst, width, bpp) };
    (end > 0).then_some((SimdBackend::Neon, 0..end))
}

pub(super) fn fdct_quant_band(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &super::jpeg::FdctQuant,
    out: &mut [i16],
    masks: Option<&mut [u64]>,
) -> Option<SimdBackend> {
    // SAFETY: NEON is always available on AArch64; caller asserted band/out/masks sizes.
    unsafe { jpeg::fdct_quant_neon(band, stride, blocks, quant, out, masks) };
    Some(SimdBackend::Neon)
}

pub(super) fn fdct_quant_zigzag_band(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &super::jpeg::FdctQuant,
    out: &mut [i16],
    masks: &mut [u64],
) -> Option<SimdBackend> {
    // SAFETY: NEON is always available on AArch64; caller asserted band/out/masks sizes.
    unsafe { jpeg::fdct_quant_zigzag_neon(band, stride, blocks, quant, out, masks) };
    Some(SimdBackend::Neon)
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
    // SAFETY: NEON is always available on AArch64; caller asserted uv/out/masks sizes.
    unsafe {
        jpeg::fdct_quant_nv12_chroma_zigzag_neon(
            uv, uv_stride, blocks, quant, out_cb, masks_cb, out_cr, masks_cr,
        )
    };
    Some(SimdBackend::Neon)
}

pub(super) fn nonzero_mask_64(coefs: &[i16; 64]) -> u64 {
    // SAFETY: NEON is always available on AArch64.
    unsafe { jpeg::nonzero_mask_64_neon(coefs) }
}

pub(super) fn jfif_luma_row(
    y: &mut [u8],
    cb: &[u8],
    cr: &[u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized the chroma for the luma.
    done(unsafe { jfif::luma(y, cb, cr, m) })
}

pub(super) fn jfif_luma_row_into(
    src: &[u8],
    dst: &mut [u8],
    cb: &[u8],
    cr: &[u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized all slices.
    done(unsafe { jfif::luma_into(src, dst, cb, cr, m) })
}

pub(super) fn jfif_chroma_row(
    cb: &mut [u8],
    cr: &mut [u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized both rows alike.
    done(unsafe { jfif::chroma(cb, cr, m) })
}

pub(super) fn jfif_chroma_row_into(
    u_src: &[u8],
    v_src: &[u8],
    cb_dst: &mut [u8],
    cr_dst: &mut [u8],
    m: &super::JfifMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized all four rows alike.
    done(unsafe { jfif::chroma_into(u_src, v_src, cb_dst, cr_dst, m) })
}

pub(super) fn nv12_rgb_row(
    y: &[u8],
    uv: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized the rows for `width`.
    done(unsafe { yuv::nv12_rgb(y, uv, dst, width, m) })
}

pub(super) fn i420_rgb_row(
    y: &[u8],
    u: &[u8],
    v: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized the rows for `width`.
    done(unsafe { yuv::i420_rgb(y, u, v, dst, width, m) })
}

pub(super) fn yuyv_rgb_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized the rows for `width`.
    done(unsafe { yuv::yuyv_rgb(src, dst, width, m) })
}

pub(super) fn nv21_rgb_row(
    y: &[u8],
    vu: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized the rows for `width`.
    done(unsafe { yuv::nv21_rgb(y, vu, dst, width, m) })
}

pub(super) fn yvyu_rgb_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &super::YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: NEON is always available on AArch64; the dispatcher sized the rows for `width`.
    done(unsafe { yuv::yvyu_rgb(src, dst, width, m) })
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
    // SAFETY: NEON is always available on AArch64; the dispatcher sized the rows for `width`.
    let pixels = unsafe { jpeg::rgb_ycc420(top, bottom, y_top, y_bottom, cb, cr, width, layout) };
    done(pixels / 2)
}
