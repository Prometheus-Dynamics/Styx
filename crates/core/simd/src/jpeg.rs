//! The arithmetic of a baseline JPEG encoder: JFIF colour (RGB to YCbCr 4:2:0) and the forward
//! DCT with quantisation of 8x8 blocks, in exact integer arithmetic. The scalar functions here
//! are the oracle; every vector leaf (NEON, AVX2, RVV) and the GPU's shader (`styx-gpuisp`) give the same
//! bytes and coefficients.
//!
//! Colour (full-range BT.601, as JFIF has it), with `Rs`, `Gs`, `Bs` the sums of a 2x2 block:
//!
//! ```text
//! Y  = (19595 R + 38470 G + 7471 B + 2^15) >> 16
//! Cb = (-11059 Rs - 21709 Gs + 32768 Bs + 128·2^18 + 2^17 - 1) >> 18
//! Cr = (32768 Rs - 27439 Gs - 5329 Bs + 128·2^18 + 2^17 - 1) >> 18
//! ```
//!
//! The chroma rounding is a half less one, so no sum reaches 256: no clamp is needed.
//!
//! DCT: `C[u][x] = round(2^14 · C(u)/2 · cos((2x + 1)uπ/16))` ([`FDCT`]). Rows first, then
//! columns, `>>` rounding half up:
//!
//! ```text
//! t[r][u] = (Σx C[u][x] · (s[r][x] - 128) + 2^10) >> 11
//! F[v][u] = (Σr C[v][r] · t[r][u] + 2^16) >> 17
//! q[v][u] = sign(F) · ((|F| + Q/2) / Q)
//! ```
//!
//! Every intermediate fits an `i32`: the rows reach 46344 · 128 before the shift, the columns
//! 46344 · 2897.

use super::{ColorLayout, SimdBackend};

#[cfg(feature = "jpeg-enc")]
pub use crate::jpeg_enc::{
    jpeg_restart_interval_mcus, jpeg_stitch_restart_bands, jpeg_write_headers_with_dri,
    r8_jpeg_encode_mcu_rows_2x_band, r8_jpeg_encode_mcu_rows_4x_band,
    r8_jpeg_encode_mcu_rows_8x_band, r8_jpeg_encode_mcu_rows_band,
    r8_jpeg_encode_mcu_rows_band_decimated, r8_to_jpeg, r8_to_jpeg_decimated,
    rgb565_jpeg_encode_mcu_rows_band, rgb565_jpeg_encode_mcu_rows_band_decimated,
    rgb565_le_jpeg_encode_mcu_rows_2x_band, rgb565_le_jpeg_encode_mcu_rows_4x_band,
    rgb565_le_jpeg_encode_mcu_rows_8x_band, rgb565_le_to_jpeg, rgb565_le_to_jpeg_decimated,
    uyvy_jpeg_encode_mcu_rows_2x_band, uyvy_jpeg_encode_mcu_rows_4x_band,
    uyvy_jpeg_encode_mcu_rows_8x_band, uyvy_jpeg_encode_mcu_rows_band, uyvy_to_jpeg,
    uyvy_to_jpeg_decimated, yuyv_jpeg_encode_mcu_rows_4x_band, yuyv_jpeg_encode_mcu_rows_8x_band,
};

/// The forward DCT's 8-point basis in Q14: `FDCT[u][x]`.
pub const FDCT: [[i32; 8]; 8] = [
    [5793, 5793, 5793, 5793, 5793, 5793, 5793, 5793],
    [8035, 6811, 4551, 1598, -1598, -4551, -6811, -8035],
    [7568, 3135, -3135, -7568, -7568, -3135, 3135, 7568],
    [6811, -1598, -8035, -4551, 4551, 8035, 1598, -6811],
    [5793, -5793, -5793, 5793, 5793, -5793, -5793, 5793],
    [4551, -8035, 1598, 6811, -6811, -1598, 8035, -4551],
    [3135, -7568, 7568, -3135, -3135, 7568, -7568, 3135],
    [1598, -4551, 6811, -8035, 8035, -6811, 4551, -1598],
];

/// Luma of one pixel.
#[inline]
pub const fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((19595 * r as u32 + 38470 * g as u32 + 7471 * b as u32 + (1 << 15)) >> 16) as u8
}

/// `(Cb, Cr)` of a 2x2 block from its channel sums (each at most 1020).
#[inline]
pub const fn chroma(rs: u32, gs: u32, bs: u32) -> (u8, u8) {
    let (r, g, b) = (rs as i32, gs as i32, bs as i32);
    let bias = (128 << 18) + (1 << 17) - 1;
    let cb = (-11059 * r - 21709 * g + 32768 * b + bias) >> 18;
    let cr = (32768 * r - 27439 * g - 5329 * b + bias) >> 18;
    (cb as u8, cr as u8)
}

/// Two rows of `width` colour pixels (`top`, `bottom`, laid out as `layout`) to two rows of
/// luma and one row of `width.div_ceil(2)` Cb and Cr. An odd last column counts its pixel
/// twice in the 2x2 sum.
#[allow(clippy::too_many_arguments)]
pub fn rgb_ycc420_rows(
    top: &[u8],
    bottom: &[u8],
    y_top: &mut [u8],
    y_bottom: &mut [u8],
    cb: &mut [u8],
    cr: &mut [u8],
    width: usize,
    layout: ColorLayout,
) -> SimdBackend {
    let bpp = layout.bytes_per_pixel();
    let (top, bottom) = (&top[..width * bpp], &bottom[..width * bpp]);
    let (y_top, y_bottom) = (&mut y_top[..width], &mut y_bottom[..width]);
    let (cb, cr) = (&mut cb[..width.div_ceil(2)], &mut cr[..width.div_ceil(2)]);
    // The pixel pairs a vector leaf did.
    #[allow(unused_mut)]
    let mut leaf: Option<(SimdBackend, usize)> = None;
    if super::vector_enabled() {
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            leaf = super::neon::rgb_ycc420(top, bottom, y_top, y_bottom, cb, cr, width, layout);
        }
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        {
            leaf = super::x86::rgb_ycc420(top, bottom, y_top, y_bottom, cb, cr, width, layout);
        }
        #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
        {
            let pairs = width / 2;
            leaf = super::rvv::jpeg::rgb_ycc420(
                &top[..pairs * 2 * bpp],
                &bottom[..pairs * 2 * bpp],
                &mut y_top[..pairs * 2],
                &mut y_bottom[..pairs * 2],
                &mut cb[..pairs],
                &mut cr[..pairs],
                pairs,
                layout,
            )
            .map(|b| (b, pairs));
        }
    }
    let (backend, done) = leaf.unwrap_or((SimdBackend::Scalar, 0));
    let [ro, go, bo] = layout.rgb_offsets();
    for i in done..width.div_ceil(2) {
        let (mut rs, mut gs, mut bs) = (0, 0, 0);
        for k in 0..2 {
            // The odd last column: its pixel stands for its missing neighbour.
            let x = (2 * i + k).min(width - 1);
            for (row, y) in [(top, &mut *y_top), (bottom, &mut *y_bottom)] {
                let p = &row[x * bpp..x * bpp + bpp];
                y[x] = luma(p[ro], p[go], p[bo]);
                (rs, gs, bs) = (rs + p[ro] as u32, gs + p[go] as u32, bs + p[bo] as u32);
            }
        }
        (cb[i], cr[i]) = chroma(rs, gs, bs);
    }
    backend
}

/// The scalar DCT and quantisation of one block of `samples` rows `stride` apart: `out` in
/// natural (row-major) order. `quant` in natural order too, each entry at least 1.
pub fn fdct_quant_block(samples: &[u8], stride: usize, quant: &[u16; 64], out: &mut [i16]) {
    let mut t = [[0i32; 8]; 8];
    for (r, row) in t.iter_mut().enumerate() {
        let s = &samples[r * stride..r * stride + 8];
        for (u, c) in FDCT.iter().enumerate() {
            let sum: i32 = c.iter().zip(s).map(|(&c, &s)| c * (s as i32 - 128)).sum();
            row[u] = (sum + (1 << 10)) >> 11;
        }
    }
    for (v, c) in FDCT.iter().enumerate() {
        for u in 0..8 {
            let sum: i32 = (0..8).map(|r| c[r] * t[r][u]).sum();
            out[v * 8 + u] = quantize((sum + (1 << 16)) >> 17, quant[v * 8 + u]);
        }
    }
}

/// `sign(f) · ((|f| + q/2) / q)`.
#[inline]
pub const fn quantize(f: i32, q: u16) -> i16 {
    let sign = f >> 31;
    let a = ((f ^ sign) - sign) as u32;
    let q = q as u32;
    let m = ((a + q / 2) / q) as i32;
    ((m ^ sign) - sign) as i16
}

/// Precomputed fixed-point quantisation factors for [`fdct_quant_band_prepared`], built once per
/// quality table instead of recomputing 64 divisions on every 8-row band.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdctQuant {
    quant: [u16; 64],
    pub(crate) half: [u32; 64],
    /// 31-bit fixed-point reciprocals for x86 / scalar (`ceil(2^31 / q)`).
    pub(crate) recip31: [u32; 64],
    /// 30-bit fixed-point reciprocals for legacy `i32` multiply-high (`ceil(2^30 / q)`).
    #[allow(dead_code)]
    pub(crate) recip30: [i32; 64],
    /// Half-divisor `q >> 1` for AArch64 NEON `i16` quantisation (`0` for `q == 1` or `q > 2050`).
    pub(crate) half16: [i16; 64],
    /// Shift-normalized fixed-point reciprocals `ceil(2^(15 + s) / q)` for NEON `vqdmulhq_s16`.
    pub(crate) recip15: [i16; 64],
    /// Negative right-shift `-s` (`-11..=0`) paired with `recip15` for `vshlq_s16`.
    pub(crate) neg_shift15: [i16; 64],
    /// `0xFFFF` where `q == 1` (exact pass-through), else `0`.
    pub(crate) q1_mask: [u16; 64],
}

impl FdctQuant {
    /// Precomputes fixed-point reciprocals for `quant` (natural order, every entry non-zero).
    pub fn new(quant: &[u16; 64]) -> Self {
        assert!(quant.iter().all(|&q| q > 0), "a quantiser of zero");
        let mut half = [0u32; 64];
        let mut recip31 = [0u32; 64];
        let mut recip30 = [0i32; 64];
        let mut half16 = [0i16; 64];
        let mut recip15 = [0i16; 64];
        let mut neg_shift15 = [0i16; 64];
        let mut q1_mask = [0u16; 64];
        for k in 0..64 {
            let q = quant[k];
            // Every 8-bit FDCT output satisfies |F| <= 1025; for q > 2050 the rounded quotient
            // is always 0.
            if q <= 2050 {
                half[k] = u32::from(q >> 1);
                recip31[k] = (((1u64 << 31) + u64::from(q) - 1) / u64::from(q)) as u32;
                recip30[k] = (((1u64 << 30) + u64::from(q) - 1) / u64::from(q)) as i32;
                if q == 1 {
                    q1_mask[k] = u16::MAX;
                } else {
                    let qu = u64::from(q);
                    let mut s = 0u32;
                    while s < 15 && ((1u64 << (15 + s + 1)) + qu - 1) / qu <= 32767 {
                        s += 1;
                    }
                    half16[k] = (q >> 1) as i16;
                    recip15[k] = (((1u64 << (15 + s)) + qu - 1) / qu) as i16;
                    neg_shift15[k] = -(s as i16);
                }
            }
        }
        Self {
            quant: *quant,
            half,
            recip31,
            recip30,
            half16,
            recip15,
            neg_shift15,
            q1_mask,
        }
    }

    /// The underlying quantisation table (natural order).
    pub const fn quant(&self) -> &[u16; 64] {
        &self.quant
    }
}

/// DCT and quantisation of `blocks` blocks side by side in an 8-row band (`band`, rows
/// `stride` apart, block `i` at columns `8i..8i + 8`): `out` gets 64 coefficients per block,
/// natural order.
pub fn fdct_quant_band(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &[u16; 64],
    out: &mut [i16],
) -> SimdBackend {
    let prepared = FdctQuant::new(quant);
    fdct_quant_band_prepared(band, stride, blocks, &prepared, out)
}

/// Like [`fdct_quant_band`], reusing a precomputed [`FdctQuant`] table with zero per-band
/// integer divisions.
pub fn fdct_quant_band_prepared(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
) -> SimdBackend {
    fdct_quant_band_inner(band, stride, blocks, quant, out, None)
}

/// Like [`fdct_quant_band_prepared`], and also writes each block's 64-bit natural-order non-zero
/// coefficient bitmask (`(mask >> k) & 1 == 1` iff `out[64 * b + k] != 0`) into `masks[..blocks]`
/// while the quantised coefficients are still in SIMD registers.
pub fn fdct_quant_band_with_masks(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    masks: &mut [u64],
) -> SimdBackend {
    assert!(masks.len() >= blocks);
    fdct_quant_band_inner(band, stride, blocks, quant, out, Some(&mut masks[..blocks]))
}

/// Natural (row-major) index of each coefficient in JPEG zig-zag scan order (ITU-T T.81 Fig. A.6).
pub(crate) const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Like [`fdct_quant_band_with_masks`], writing each block's quantised coefficients in JPEG
/// zig-zag scan order (`out[64 * b + k]` is coefficient `ZIGZAG[k]`) and each block's 64-bit
/// zig-zag-order non-zero bitmask into `masks[..blocks]`.
pub fn fdct_quant_zigzag_band_with_masks(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    masks: &mut [u64],
) -> SimdBackend {
    assert!(band.len() >= 7 * stride + 8 * blocks && out.len() >= 64 * blocks);
    assert!(masks.len() >= blocks);
    if blocks == 0 {
        return SimdBackend::Scalar;
    }
    if super::policy() == super::SimdPolicy::Auto {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        if let Some(b) = super::x86::fdct_quant_zigzag_band(
            band,
            stride,
            blocks,
            quant,
            out,
            &mut masks[..blocks],
        ) {
            return b;
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        if let Some(b) = super::neon::fdct_quant_zigzag_band(
            band,
            stride,
            blocks,
            quant,
            out,
            &mut masks[..blocks],
        ) {
            return b;
        }
        #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
        if let Some(b) = super::rvv::jpeg::fdct_quant_zigzag_band(
            band,
            stride,
            blocks,
            quant.quant(),
            out,
            &mut masks[..blocks],
        ) {
            return b;
        }
    }
    let backend = fdct_quant_band_inner(band, stride, blocks, quant, out, None);
    for (b, m) in masks.iter_mut().take(blocks).enumerate() {
        let blk = &mut out[64 * b..64 * b + 64];
        let mut nat = [0i16; 64];
        nat.copy_from_slice(blk);
        for (k, &idx) in ZIGZAG.iter().enumerate() {
            blk[k] = nat[usize::from(idx)];
        }
        let arr: &[i16; 64] = (&*blk).try_into().expect("64 coefficients");
        *m = nonzero_mask_64(arr);
    }
    backend
}

/// Fused NV12 interleaved chroma (`CbCr` byte pairs) deinterleave + 8x8 FDCT + quantisation +
/// JPEG zig-zag + non-zero bitmask for `blocks` chroma block pairs in an 8-row UV band
/// (`uv_stride` bytes per row, block pair `i` at byte offsets `16*i..16*i + 16`).
///
/// Eliminates the intermediate deinterleaved `Cb`/`Cr` strip buffers and pass on AArch64 NEON
/// via `vld2_u8`.
#[allow(clippy::too_many_arguments)]
pub fn fdct_quant_nv12_chroma_zigzag_band_with_masks(
    uv: &[u8],
    uv_stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out_cb: &mut [i16],
    masks_cb: &mut [u64],
    out_cr: &mut [i16],
    masks_cr: &mut [u64],
) -> SimdBackend {
    assert!(
        uv.len() >= 7 * uv_stride + 16 * blocks
            && out_cb.len() >= 64 * blocks
            && out_cr.len() >= 64 * blocks
            && masks_cb.len() >= blocks
            && masks_cr.len() >= blocks
    );
    if blocks == 0 {
        return SimdBackend::Scalar;
    }
    if super::policy() == super::SimdPolicy::Auto {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        if let Some(b) = super::x86::fdct_quant_nv12_chroma_zigzag_band(
            uv,
            uv_stride,
            blocks,
            quant,
            out_cb,
            &mut masks_cb[..blocks],
            out_cr,
            &mut masks_cr[..blocks],
        ) {
            return b;
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        if let Some(b) = super::neon::fdct_quant_nv12_chroma_zigzag_band(
            uv,
            uv_stride,
            blocks,
            quant,
            out_cb,
            &mut masks_cb[..blocks],
            out_cr,
            &mut masks_cr[..blocks],
        ) {
            return b;
        }
        #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
        if let Some(b) = super::rvv::jpeg::fdct_quant_nv12_chroma_zigzag_band(
            uv,
            uv_stride,
            blocks,
            quant.quant(),
            out_cb,
            &mut masks_cb[..blocks],
            out_cr,
            &mut masks_cr[..blocks],
        ) {
            return b;
        }
    }
    let mut cb_blk = [0u8; 64];
    let mut cr_blk = [0u8; 64];
    let mut backend = SimdBackend::Scalar;
    for i in 0..blocks {
        for r in 0..8 {
            let src = &uv[r * uv_stride + 16 * i..][..16];
            for c in 0..8 {
                cb_blk[r * 8 + c] = src[2 * c];
                cr_blk[r * 8 + c] = src[2 * c + 1];
            }
        }
        backend = fdct_quant_zigzag_band_with_masks(
            &cb_blk,
            8,
            1,
            quant,
            &mut out_cb[64 * i..64 * i + 64],
            &mut masks_cb[i..i + 1],
        );
        fdct_quant_zigzag_band_with_masks(
            &cr_blk,
            8,
            1,
            quant,
            &mut out_cr[64 * i..64 * i + 64],
            &mut masks_cr[i..i + 1],
        );
    }
    backend
}

/// 64-bit natural-order non-zero bitmask for one 8x8 coefficient block (`(mask >> k) & 1 == 1`
/// iff `coefs[k] != 0`).
#[inline]
pub fn nonzero_mask_64(coefs: &[i16; 64]) -> u64 {
    if super::policy() == super::SimdPolicy::Auto {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        if let Some(m) = super::x86::nonzero_mask_64(coefs) {
            return m;
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        {
            return super::neon::nonzero_mask_64(coefs);
        }
        #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
        if let Some(m) = super::rvv::jpeg::nonzero_mask_64(coefs) {
            return m;
        }
    }
    nonzero_mask_64_scalar(coefs)
}

#[inline]
pub(crate) fn nonzero_mask_64_scalar(coefs: &[i16; 64]) -> u64 {
    let mut mask = 0u64;
    for (base, four) in coefs.as_chunks::<4>().0.iter().enumerate() {
        if *four != [0; 4] {
            let shift = base * 4;
            mask |= u64::from(four[0] != 0) << shift;
            mask |= u64::from(four[1] != 0) << (shift + 1);
            mask |= u64::from(four[2] != 0) << (shift + 2);
            mask |= u64::from(four[3] != 0) << (shift + 3);
        }
    }
    mask
}

fn fdct_quant_band_inner(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    #[allow(unused_mut)] mut masks: Option<&mut [u64]>,
) -> SimdBackend {
    assert!(band.len() >= 7 * stride + 8 * blocks && out.len() >= 64 * blocks);
    if blocks == 0 {
        return SimdBackend::Scalar;
    }
    if super::policy() == super::SimdPolicy::Auto {
        #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
        if let Some(b) =
            super::x86::fdct_quant_band(band, stride, blocks, quant, out, masks.as_deref_mut())
        {
            return b;
        }
        #[cfg(all(feature = "neon", target_arch = "aarch64"))]
        if let Some(b) =
            super::neon::fdct_quant_band(band, stride, blocks, quant, out, masks.as_deref_mut())
        {
            return b;
        }
        #[cfg(all(feature = "neon", target_arch = "arm", target_os = "linux"))]
        if let Some(b) = super::neon32::jpeg::fdct_quant_band(
            band,
            stride,
            blocks,
            quant,
            out,
            masks.as_deref_mut(),
        ) {
            return b;
        }
        #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
        if let Some(b) = super::rvv::jpeg::fdct_quant(band, stride, blocks, quant.quant(), out) {
            if let Some(masks) = masks {
                for (b_idx, m) in masks.iter_mut().take(blocks).enumerate() {
                    let blk: &[i16; 64] = (&out[64 * b_idx..64 * b_idx + 64])
                        .try_into()
                        .expect("64 coefficients");
                    *m = nonzero_mask_64_scalar(blk);
                }
            }
            return b;
        }
    }
    fdct_quant_band_scalar(band, stride, blocks, quant, out, masks);
    SimdBackend::Scalar
}

/// Bit-exact scalar butterfly + precomputed reciprocal fallback for [`fdct_quant_band_prepared`].
fn fdct_quant_band_scalar(
    band: &[u8],
    stride: usize,
    blocks: usize,
    quant: &FdctQuant,
    out: &mut [i16],
    mut masks: Option<&mut [u64]>,
) {
    let half = &quant.half;
    let recip = &quant.recip31;
    for i in 0..blocks {
        let samples = &band[8 * i..];
        let mut t = [[0i32; 8]; 8];
        for (r, row) in t.iter_mut().enumerate() {
            let s = &samples[r * stride..r * stride + 8];
            let x0 = i32::from(s[0]) - 128;
            let x1 = i32::from(s[1]) - 128;
            let x2 = i32::from(s[2]) - 128;
            let x3 = i32::from(s[3]) - 128;
            let x4 = i32::from(s[4]) - 128;
            let x5 = i32::from(s[5]) - 128;
            let x6 = i32::from(s[6]) - 128;
            let x7 = i32::from(s[7]) - 128;
            let (e0, e1, e2, e3) = (x0 + x7, x1 + x6, x2 + x5, x3 + x4);
            let (o0, o1, o2, o3) = (x0 - x7, x1 - x6, x2 - x5, x3 - x4);
            let (ee0, ee1, eo0, eo1) = (e0 + e3, e1 + e2, e0 - e3, e1 - e2);
            row[0] = (5793 * (ee0 + ee1) + (1 << 10)) >> 11;
            row[4] = (5793 * (ee0 - ee1) + (1 << 10)) >> 11;
            row[2] = (7568 * eo0 + 3135 * eo1 + (1 << 10)) >> 11;
            row[6] = (3135 * eo0 - 7568 * eo1 + (1 << 10)) >> 11;
            row[1] = (8035 * o0 + 6811 * o1 + 4551 * o2 + 1598 * o3 + (1 << 10)) >> 11;
            row[3] = (6811 * o0 - 1598 * o1 - 8035 * o2 - 4551 * o3 + (1 << 10)) >> 11;
            row[5] = (4551 * o0 - 8035 * o1 + 1598 * o2 + 6811 * o3 + (1 << 10)) >> 11;
            row[7] = (1598 * o0 - 4551 * o1 + 6811 * o2 - 8035 * o3 + (1 << 10)) >> 11;
        }
        let dst = &mut out[64 * i..64 * i + 64];
        let mut nz = 0u64;
        for u in 0..8 {
            let x0 = t[0][u];
            let x1 = t[1][u];
            let x2 = t[2][u];
            let x3 = t[3][u];
            let x4 = t[4][u];
            let x5 = t[5][u];
            let x6 = t[6][u];
            let x7 = t[7][u];
            let (e0, e1, e2, e3) = (x0 + x7, x1 + x6, x2 + x5, x3 + x4);
            let (o0, o1, o2, o3) = (x0 - x7, x1 - x6, x2 - x5, x3 - x4);
            let (ee0, ee1, eo0, eo1) = (e0 + e3, e1 + e2, e0 - e3, e1 - e2);
            let f = [
                (5793 * (ee0 + ee1) + (1 << 16)) >> 17,
                (8035 * o0 + 6811 * o1 + 4551 * o2 + 1598 * o3 + (1 << 16)) >> 17,
                (7568 * eo0 + 3135 * eo1 + (1 << 16)) >> 17,
                (6811 * o0 - 1598 * o1 - 8035 * o2 - 4551 * o3 + (1 << 16)) >> 17,
                (5793 * (ee0 - ee1) + (1 << 16)) >> 17,
                (4551 * o0 - 8035 * o1 + 1598 * o2 + 6811 * o3 + (1 << 16)) >> 17,
                (3135 * eo0 - 7568 * eo1 + (1 << 16)) >> 17,
                (1598 * o0 - 4551 * o1 + 6811 * o2 - 8035 * o3 + (1 << 16)) >> 17,
            ];
            for (v, &fv) in f.iter().enumerate() {
                let k = v * 8 + u;
                let sign = fv >> 31;
                let a = ((fv ^ sign) - sign) as u32;
                let m = ((u64::from(a + half[k]) * u64::from(recip[k])) >> 31) as i32;
                let q = ((m ^ sign) - sign) as i16;
                dst[k] = q;
                nz |= u64::from(q != 0) << k;
            }
        }
        if let Some(masks) = masks.as_deref_mut() {
            masks[i] = nz;
        }
    }
}
