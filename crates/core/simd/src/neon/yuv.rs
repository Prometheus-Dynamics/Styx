//! NEON rows for YUV to RGB24: 16 pixels a step, in the scalar kernel's own 32-bit sums.

use core::arch::aarch64::*;

use crate::YuvMatrix;

/// What one matrix needs, once a row.
struct Factors {
    black: uint8x16_t,
    luma: u16,
    /// `[r_v, g_u, g_v, b_u]`.
    chroma: int16x4_t,
}

impl Factors {
    #[inline]
    #[target_feature(enable = "neon")]
    fn of(m: &YuvMatrix) -> Self {
        let k = [m.r_v, m.g_u, m.g_v, m.b_u].map(u16::cast_signed);
        Self {
            black: vdupq_n_u8(m.y_offset),
            luma: m.y_scale,
            // SAFETY: four words of an array.
            chroma: unsafe { vld1_s16(k.as_ptr()) },
        }
    }
}

/// Four sums out of 8 bits of fraction, clamped at 0 (the bytes' narrowing clamps the top).
#[inline]
#[target_feature(enable = "neon")]
fn eight(a: int32x4_t, b: int32x4_t) -> uint8x8_t {
    vqmovn_u16(vqshrun_high_n_s32::<8>(vqshrun_n_s32::<8>(a), b))
}

/// Writes 16 pixels at `dst`, from 16 lumas and 8 of each chroma.
///
/// # Safety
/// `dst` takes 48 bytes.
#[inline]
#[target_feature(enable = "neon")]
unsafe fn step(y: uint8x16_t, u: uint8x8_t, v: uint8x8_t, dst: *mut u8, f: &Factors) {
    let y = vqsubq_u8(y, f.black);
    let (yl, yh) = (vmovl_u8(vget_low_u8(y)), vmovl_high_u8(y));
    let half = vdupq_n_u32(128);
    let luma = [
        vmlal_n_u16(half, vget_low_u16(yl), f.luma),
        vmlal_high_n_u16(half, yl, f.luma),
        vmlal_n_u16(half, vget_low_u16(yh), f.luma),
        vmlal_high_n_u16(half, yh, f.luma),
    ];
    let luma = luma.map(|v| vreinterpretq_s32_u32(v));
    let mid = vdup_n_u8(128);
    let d = vreinterpretq_s16_u16(vsubl_u8(u, mid));
    let e = vreinterpretq_s16_u16(vsubl_u8(v, mid));
    let k = f.chroma;
    // Each chroma sample's under its two pixels.
    let channel = |a: int32x4_t, b: int32x4_t| {
        vcombine_u8(
            eight(
                vaddq_s32(luma[0], vzip1q_s32(a, a)),
                vaddq_s32(luma[1], vzip2q_s32(a, a)),
            ),
            eight(
                vaddq_s32(luma[2], vzip1q_s32(b, b)),
                vaddq_s32(luma[3], vzip2q_s32(b, b)),
            ),
        )
    };
    let red = channel(
        vmull_lane_s16::<0>(vget_low_s16(e), k),
        vmull_high_lane_s16::<0>(e, k),
    );
    let green = channel(
        vnegq_s32(vmlal_lane_s16::<2>(
            vmull_lane_s16::<1>(vget_low_s16(d), k),
            vget_low_s16(e),
            k,
        )),
        vnegq_s32(vmlal_high_lane_s16::<2>(
            vmull_high_lane_s16::<1>(d, k),
            e,
            k,
        )),
    );
    let blue = channel(
        vmull_lane_s16::<3>(vget_low_s16(d), k),
        vmull_high_lane_s16::<3>(d, k),
    );
    // SAFETY: the caller has 48 bytes at `dst`.
    unsafe { vst3q_u8(dst, uint8x16x3_t(red, green, blue)) };
}

/// # Safety
/// NEON must be available; the rows hold `width` pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn nv12_rgb(
    y: &[u8],
    uv: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 16 bytes of `y` and of `uv`, 48 of `dst`.
        unsafe {
            let c = vld2_u8(uv.as_ptr().add(16 * i));
            let luma = vld1q_u8(y.as_ptr().add(16 * i));
            step(luma, c.0, c.1, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// # Safety
/// NEON must be available; the rows hold `width` pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn i420_rgb(
    y: &[u8],
    u: &[u8],
    v: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 16 bytes of `y`, 8 of `u` and `v`, 48 of `dst`.
        unsafe {
            let (cb, cr) = (
                vld1_u8(u.as_ptr().add(8 * i)),
                vld1_u8(v.as_ptr().add(8 * i)),
            );
            let luma = vld1q_u8(y.as_ptr().add(16 * i));
            step(luma, cb, cr, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// # Safety
/// NEON must be available; the rows hold `width` pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn yuyv_rgb(src: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 32 bytes of `src`, 48 of `dst`.
        unsafe {
            let p = vld4_u8(src.as_ptr().add(32 * i));
            let luma = vzipq_u8(
                vcombine_u8(p.0, vdup_n_u8(0)),
                vcombine_u8(p.2, vdup_n_u8(0)),
            );
            step(luma.0, p.1, p.3, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// # Safety
/// NEON must be available; the rows hold `width` pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn nv21_rgb(
    y: &[u8],
    vu: &[u8],
    dst: &mut [u8],
    width: usize,
    m: &YuvMatrix,
) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 16 bytes of `y` and of `vu`, 48 of `dst`.
        unsafe {
            let c = vld2_u8(vu.as_ptr().add(16 * i));
            let luma = vld1q_u8(y.as_ptr().add(16 * i));
            step(luma, c.1, c.0, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}

/// # Safety
/// NEON must be available; the rows hold `width` pixels.
#[target_feature(enable = "neon")]
pub(crate) unsafe fn yvyu_rgb(src: &[u8], dst: &mut [u8], width: usize, m: &YuvMatrix) -> usize {
    let f = Factors::of(m);
    for i in 0..width / 16 {
        // SAFETY: step `i` is pixels 16i..16i+16: 32 bytes of `src`, 48 of `dst`.
        unsafe {
            let p = vld4_u8(src.as_ptr().add(32 * i));
            let luma = vzipq_u8(
                vcombine_u8(p.0, vdup_n_u8(0)),
                vcombine_u8(p.2, vdup_n_u8(0)),
            );
            step(luma.0, p.3, p.1, dst.as_mut_ptr().add(48 * i), &f);
        }
    }
    width / 16 * 16
}
