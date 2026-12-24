//! RISC-V vector (RVV 1.0) leaves, for CPUs whose kernel reports the V extension: the vector
//! length is the hardware's, chosen per strip by `vsetvli`, so a leaf covers whole rows. Inline assembly that enables the extension itself (Rust's RVV
//! intrinsics, `target_feature = "v"` and its detection are unstable), so the same binary
//! runs on cores without it, on the scalar kernels. Each must produce exactly the scalar
//! result.

pub(super) mod h264;
pub(super) mod h264_hpel;
pub(super) mod jpeg;
pub(super) mod rows;

use std::sync::OnceLock;

use super::{ColorLayout, SimdBackend, YuvMatrix};

/// Whether the CPU has the V extension (`AT_HWCAP` bit `'V' - 'A'`), asked once.
pub(super) fn available() -> bool {
    static HAS_V: OnceLock<bool> = OnceLock::new();
    // SAFETY: getauxval only reads the process's auxiliary vector.
    crate::vector_enabled()
        && *HAS_V
            .get_or_init(|| unsafe { libc::getauxval(libc::AT_HWCAP) } & (1 << (b'V' - b'A')) != 0)
}

/// Run `leaf` on the whole row when the CPU has vectors.
fn whole(width: usize, leaf: impl FnOnce()) -> Option<(SimdBackend, usize)> {
    if width == 0 || !available() {
        return None;
    }
    leaf();
    Some((SimdBackend::Rvv, width))
}

// SAFETY: `whole` runs it only with the V extension, and the dispatcher
// sized both rows for `width`.

pub(super) fn swap_rb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::swap_rb24(src, dst, width) })
}

pub(super) fn swap_rb32_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::swap_rb32(src, dst, width) })
}

pub(super) fn x32_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    swap: bool,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe {
        rows::x32_to_rgb24(src, dst, width, swap)
    })
}

pub(super) fn rgb_to_luma_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    layout: ColorLayout,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe {
        rows::rgb_to_luma(src, dst, width, layout)
    })
}

pub(super) fn rgb24_to_rgba_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::rgb24_to_rgba(src, dst, width) })
}

pub(super) fn gray8_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::gray8_to_rgb24(src, dst, width) })
}

pub(super) fn gray16le_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe {
        rows::gray16le_to_rgb24(src, dst, width)
    })
}

pub(super) fn rgb48le_to_rgb24_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    swap: bool,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe {
        rows::rgb48le_to_rgb24(src, dst, width, swap)
    })
}

pub(super) fn yuyv_luma_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::yuyv_luma(src, dst, width) })
}

/// YUYV chroma of two rows.
pub(super) fn yuyv_chroma_row(
    a: &[u8],
    b: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::yuyv_chroma(a, b, dst, width) })
}

/// 2x2 box average.
pub(super) fn box2_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::box2(top, bottom, dst, width) })
}

/// 2x2 box average of interleaved 2-byte `(U, V)` pairs.
pub(super) fn box2_uv_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `pairs` pairs.
    whole(pairs, || unsafe { rows::box2_uv(top, bottom, dst, pairs) })
}

pub(super) fn box2_uv_planar_row(
    top: &[u8],
    bottom: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `pairs`.
    whole(pairs, || unsafe {
        rows::box2_uv_planar(top, bottom, u_dst, v_dst, pairs)
    })
}

pub(super) fn yuyv_box2_luma_row(
    top: &[u8],
    bottom: &[u8],
    dst: &mut [u8],
    width: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width`.
    whole(width, || unsafe {
        rows::yuyv_box2_luma(top, bottom, dst, width)
    })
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
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `pairs`.
    whole(pairs, || unsafe {
        rows::yuyv_box2_chroma(r0, r1, r2, r3, u_dst, v_dst, pairs)
    })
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
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `pairs`.
    whole(pairs, || unsafe {
        rows::yuyv_to_i420_pair(r0, r1, y0_dst, y1_dst, u_dst, v_dst, pairs)
    })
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
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `pairs`.
    whole(pairs, || unsafe {
        rows::yuyv_box2_i420_quad(r0, r1, r2, r3, y0_dst, y1_dst, u_dst, v_dst, pairs)
    })
}

pub(super) fn deinterleave_uv_row(
    src: &[u8],
    u: &mut [u8],
    v: &mut [u8],
    pairs: usize,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `pairs`.
    whole(pairs, || unsafe {
        rows::deinterleave_uv(src, u, v, pairs)
    })
}

pub(super) fn reverse_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    bpp: usize,
) -> Option<(SimdBackend, core::ops::Range<usize>)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    whole(width, || unsafe { rows::reverse(src, dst, width, bpp) })
        .map(|(backend, done)| (backend, 0..done))
}

/// Run `leaf` on the row's whole pixel pairs when the CPU has vectors.
fn pairs(width: usize, leaf: impl FnOnce(usize)) -> Option<(SimdBackend, usize)> {
    let pairs = width / 2;
    if pairs == 0 || !available() {
        return None;
    }
    leaf(pairs);
    Some((SimdBackend::Rvv, pairs * 2))
}

pub(super) fn nv12_rgb_row(
    y: &[u8],
    uv: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    pairs(width, |n| unsafe { rows::nv12_rgb(y, uv, dst, n, m) })
}

pub(super) fn i420_rgb_row(
    y: &[u8],
    u: &[u8],
    v: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    pairs(width, |n| unsafe { rows::i420_rgb(y, u, v, dst, n, m) })
}

pub(super) fn yuyv_rgb_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    pairs(width, |n| unsafe { rows::yuyv_rgb(src, dst, n, m) })
}

pub(super) fn nv21_rgb_row(
    y: &[u8],
    vu: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    pairs(width, |n| unsafe { rows::nv21_rgb(y, vu, dst, n, m) })
}

pub(super) fn yvyu_rgb_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> Option<(SimdBackend, usize)> {
    // SAFETY: the V extension was detected before this leaf runs, and the rows are sized for `width` pixels.
    pairs(width, |n| unsafe { rows::yvyu_rgb(src, dst, n, m) })
}
