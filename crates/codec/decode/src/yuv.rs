//! The YUV to RGB24 row kernels the converters run, with `styx-simd`'s matrix, which a frame's
//! colour label picks ([`YuvMatrix::for_color`]). `styx-simd` has the same rows with vector leaves
//! for 32-bit Arm and RISC-V; where it has none, these are the faster.

use styx_simd::YuvMatrix;

/// NV12 row to RGB24: `width` luma bytes and `width.div_ceil(2)` interleaved UV pairs.
pub fn nv12_rgb_row(y: &[u8], uv: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, px) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        *px = m.rgb(y[i], uv[i / 2 * 2], uv[i / 2 * 2 + 1]);
    }
}

/// I420 row to RGB24: `width` luma bytes and `width.div_ceil(2)` of each chroma.
pub fn i420_rgb_row(y: &[u8], u: &[u8], v: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, px) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        *px = m.rgb(y[i], u[i / 2], v[i / 2]);
    }
}

/// YUYV row to RGB24: `width.div_ceil(2)` four-byte Y0 U Y1 V groups.
pub fn yuyv_rgb_row(src: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) {
    for (i, px) in dst[..width * 3]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .enumerate()
    {
        let g = &src[i / 2 * 4..][..4];
        *px = m.rgb(g[i % 2 * 2], g[1], g[3]);
    }
}
