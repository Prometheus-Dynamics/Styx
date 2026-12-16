//! The preview's downscale: a frame wider than the preview's width is averaged down by a whole
//! factor (a box filter: each output sample is the mean of a k x k block) into planes made once,
//! sized for the largest frame the preview takes. A frame that already fits is encoded as it is.
//! Its own few lines, not `styx-scale`: that crate brings the Lemnos scaler contract, and
//! application builds take `styx-preview` standalone.

use styx_jpeg::PlanarInput;

/// The whole factor a `width`-wide frame is divided by to fit `max` (1: it fits, or `max` is 0).
fn factor(width: usize, max: usize) -> usize {
    if max == 0 || width <= max {
        1
    } else {
        width.div_ceil(max)
    }
}

/// The size a `width` x `height` frame is encoded at for a preview `max` pixels wide: the frame's
/// own when it fits, else divided by the smallest whole factor that fits, rounded down to even.
pub(crate) fn target((width, height): (usize, usize), max: usize) -> (usize, usize) {
    let k = factor(width, max);
    if k == 1 {
        return (width, height);
    }
    (((width / k) & !1).max(2), ((height / k) & !1).max(2))
}

/// Averages `src` (`ch` interleaved bytes per sample, rows `stride` apart) down by `k` into the
/// packed `dw` x `dh` plane `dst`.
///
/// Dispatches `k == 2` to `styx-simd` (AArch64 NEON, ARMv7 NEON, RISC-V RVV, x86 AVX2/SSE2, or
/// 32-bit SWAR), `k == 4` to shift-only box averaging, and `k <= 16` to fixed-point reciprocal
/// multiplication (zero per-pixel integer division).
#[allow(clippy::too_many_arguments)]
fn resample(
    src: &[u8],
    stride: usize,
    k: usize,
    ch: usize,
    dst: &mut [u8],
    (dw, dh): (usize, usize),
) {
    if k == 2 && ch == 1 {
        for oy in 0..dh {
            let top = &src[(oy * 2) * stride..];
            let bot = &src[(oy * 2 + 1) * stride..];
            let out = &mut dst[oy * dw..(oy + 1) * dw];
            styx_simd::box2_row(top, bot, out, dw);
        }
        return;
    }
    if k == 2 && ch == 2 {
        for oy in 0..dh {
            let top = &src[(oy * 2) * stride..];
            let bot = &src[(oy * 2 + 1) * stride..];
            let out = &mut dst[oy * dw * 2..(oy + 1) * dw * 2];
            styx_simd::box2_uv_row(top, bot, out, dw);
        }
        return;
    }
    if k == 4 && ch == 1 {
        for oy in 0..dh {
            let r0 = &src[(oy * 4) * stride..];
            let r1 = &src[(oy * 4 + 1) * stride..];
            let r2 = &src[(oy * 4 + 2) * stride..];
            let r3 = &src[(oy * 4 + 3) * stride..];
            let out = &mut dst[oy * dw..(oy + 1) * dw];
            for (ox, d) in out.iter_mut().enumerate() {
                let x = ox * 4;
                let s0 = u32::from(r0[x])
                    + u32::from(r0[x + 1])
                    + u32::from(r0[x + 2])
                    + u32::from(r0[x + 3]);
                let s1 = u32::from(r1[x])
                    + u32::from(r1[x + 1])
                    + u32::from(r1[x + 2])
                    + u32::from(r1[x + 3]);
                let s2 = u32::from(r2[x])
                    + u32::from(r2[x + 1])
                    + u32::from(r2[x + 2])
                    + u32::from(r2[x + 3]);
                let s3 = u32::from(r3[x])
                    + u32::from(r3[x + 1])
                    + u32::from(r3[x + 2])
                    + u32::from(r3[x + 3]);
                *d = ((s0 + s1 + s2 + s3 + 8) >> 4) as u8;
            }
        }
        return;
    }
    if k == 4 && ch == 2 {
        for oy in 0..dh {
            let r0 = &src[(oy * 4) * stride..];
            let r1 = &src[(oy * 4 + 1) * stride..];
            let r2 = &src[(oy * 4 + 2) * stride..];
            let r3 = &src[(oy * 4 + 3) * stride..];
            let out = &mut dst[oy * dw * 2..(oy + 1) * dw * 2];
            for (ox, d) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let x = ox * 8;
                let su = u32::from(r0[x])
                    + u32::from(r0[x + 2])
                    + u32::from(r0[x + 4])
                    + u32::from(r0[x + 6])
                    + u32::from(r1[x])
                    + u32::from(r1[x + 2])
                    + u32::from(r1[x + 4])
                    + u32::from(r1[x + 6])
                    + u32::from(r2[x])
                    + u32::from(r2[x + 2])
                    + u32::from(r2[x + 4])
                    + u32::from(r2[x + 6])
                    + u32::from(r3[x])
                    + u32::from(r3[x + 2])
                    + u32::from(r3[x + 4])
                    + u32::from(r3[x + 6]);
                let sv = u32::from(r0[x + 1])
                    + u32::from(r0[x + 3])
                    + u32::from(r0[x + 5])
                    + u32::from(r0[x + 7])
                    + u32::from(r1[x + 1])
                    + u32::from(r1[x + 3])
                    + u32::from(r1[x + 5])
                    + u32::from(r1[x + 7])
                    + u32::from(r2[x + 1])
                    + u32::from(r2[x + 3])
                    + u32::from(r2[x + 5])
                    + u32::from(r2[x + 7])
                    + u32::from(r3[x + 1])
                    + u32::from(r3[x + 3])
                    + u32::from(r3[x + 5])
                    + u32::from(r3[x + 7]);
                d[0] = ((su + 8) >> 4) as u8;
                d[1] = ((sv + 8) >> 4) as u8;
            }
        }
        return;
    }
    let area = (k * k) as u32;
    let half = area / 2;
    // Exact fixed-point reciprocal for k <= 16 (area <= 256): n < 256 * area and rem < area so
    // n * rem < 256 * area^2 <= 2^24, giving bit-exact floor((sum + half) / area) with zero div.
    let recip = if k <= 16 {
        ((1_u64 << 24) + u64::from(area) - 1) / u64::from(area)
    } else {
        0
    };
    for oy in 0..dh {
        for ox in 0..dw {
            for c in 0..ch {
                let mut sum = 0_u32;
                for dy in 0..k {
                    let row = &src[(oy * k + dy) * stride..];
                    for dx in 0..k {
                        sum += u32::from(row[(ox * k + dx) * ch + c]);
                    }
                }
                dst[(oy * dw + ox) * ch + c] = if recip != 0 {
                    ((u64::from(sum + half) * recip) >> 24) as u8
                } else {
                    ((sum + half) / area) as u8
                };
            }
        }
    }
}

/// Planes for the scaled frame, made once for the largest frame the preview takes.
#[derive(Debug)]
pub(crate) struct Downscale {
    max: usize,
    luma: Vec<u8>,
    chroma_u: Vec<u8>,
    chroma_v: Vec<u8>,
    /// Reusable single-row scratch buffers for SIMD YUYV luma/chroma conversion (grown at most once).
    yuyv_row0: Vec<u8>,
    yuyv_row1: Vec<u8>,
    yuyv_uv: Vec<u8>,
}

impl Downscale {
    /// Planes for frames up to `max_width` x `max_height` scaled to `max` pixels wide (`0`: no
    /// scaling, and no planes).
    pub(crate) fn new(max: usize, max_width: usize, max_height: usize) -> Self {
        let scales = max != 0 && max_width > max;
        // Any frame that is scaled is divided by 2 or more: at most `max` wide and half the
        // largest height tall, whatever its shape.
        let (dw, dh) = if scales {
            (max, max_height / 2)
        } else {
            (0, 0)
        };
        // NV12's interleaved chroma (dw x dh/2 bytes) or I420's U and V planes (dw/2 x dh/2 each).
        Self {
            max,
            luma: vec![0; dw * dh],
            chroma_u: vec![0; dw * dh / 2],
            chroma_v: vec![0; dw * dh / 4],
            yuyv_row0: Vec::new(),
            yuyv_row1: Vec::new(),
            yuyv_uv: Vec::new(),
        }
    }

    /// Updates the maximum preview width (`0`: no scaling). Only grows the scratch planes when
    /// the new width needs more bytes than already allocated (control-path only, never in steady
    /// state).
    pub(crate) fn set_max(&mut self, max: usize, max_width: usize, max_height: usize) {
        self.max = max;
        if max == 0 || max_width <= max {
            return;
        }
        let need = max * (max_height / 2);
        if self.luma.len() < need {
            self.luma.resize(need, 0);
            self.chroma_u.resize(need / 2, 0);
            self.chroma_v.resize(need / 4, 0);
        }
    }

    /// `input` scaled to the preview's width, in these planes, or `None` when it already fits.
    /// Allocates nothing.
    pub(crate) fn apply<'a>(&'a mut self, input: &PlanarInput<'_>) -> Option<PlanarInput<'a>> {
        let (sw, sh) = dims(input);
        let (dw, dh) = target((sw, sh), self.max);
        if (dw, dh) == (sw, sh) || self.luma.len() < dw * dh {
            return None;
        }
        let k = factor(sw, self.max);
        let (cw, ch) = (dw / 2, dh / 2);
        match *input {
            PlanarInput::Gray { y, stride, .. } => {
                let luma = &mut self.luma[..dw * dh];
                resample(y, stride, k, 1, luma, (dw, dh));
                Some(PlanarInput::Gray {
                    y: luma,
                    width: dw,
                    height: dh,
                    stride: dw,
                })
            }
            PlanarInput::Nv12 {
                y,
                uv,
                y_stride,
                uv_stride,
                ..
            } => {
                let luma = &mut self.luma[..dw * dh];
                resample(y, y_stride, k, 1, luma, (dw, dh));
                if k == 2 {
                    // Box-average and deinterleave UV straight into planar U/V (I420) so the JPEG
                    // encoder reads planar chroma directly without a second deinterleave pass.
                    let cu = &mut self.chroma_u[..cw * ch];
                    let cv = &mut self.chroma_v[..cw * ch];
                    for oy in 0..ch {
                        let top = &uv[(oy * 2) * uv_stride..];
                        let bot = &uv[(oy * 2 + 1) * uv_stride..];
                        styx_simd::box2_uv_planar_row(
                            top,
                            bot,
                            &mut cu[oy * cw..(oy + 1) * cw],
                            &mut cv[oy * cw..(oy + 1) * cw],
                            cw,
                        );
                    }
                    return Some(PlanarInput::I420 {
                        y: luma,
                        u: cu,
                        v: cv,
                        width: dw,
                        height: dh,
                        y_stride: dw,
                        c_stride: cw,
                    });
                }
                let chroma = &mut self.chroma_u[..cw * ch * 2];
                resample(uv, uv_stride, k, 2, chroma, (cw, ch));
                Some(PlanarInput::Nv12 {
                    y: luma,
                    uv: chroma,
                    width: dw,
                    height: dh,
                    y_stride: dw,
                    uv_stride: cw * 2,
                })
            }
            PlanarInput::I420 {
                y,
                u,
                v,
                y_stride,
                c_stride,
                ..
            } => {
                let luma = &mut self.luma[..dw * dh];
                resample(y, y_stride, k, 1, luma, (dw, dh));
                let cu = &mut self.chroma_u[..cw * ch];
                resample(u, c_stride, k, 1, cu, (cw, ch));
                let cv = &mut self.chroma_v[..cw * ch];
                resample(v, c_stride, k, 1, cv, (cw, ch));
                Some(PlanarInput::I420 {
                    y: luma,
                    u: cu,
                    v: cv,
                    width: dw,
                    height: dh,
                    y_stride: dw,
                    c_stride: cw,
                })
            }
        }
    }

    /// Converts packed 4:2:2 `YUYV` (`Y0 U Y1 V`) into planar `I420` in these scratch planes,
    /// downscaling by the preview's width factor in the same pass. Grows the scratch planes at
    /// most once if needed; steady-state frames allocate nothing.
    pub(crate) fn yuyv_to_i420<'a>(
        &'a mut self,
        data: &[u8],
        stride: usize,
        width: usize,
        height: usize,
    ) -> Option<PlanarInput<'a>> {
        if width < 2 || height < 2 || stride < width * 2 {
            return None;
        }
        let need_src = (height - 1).checked_mul(stride)?.checked_add(width * 2)?;
        if data.len() < need_src {
            return None;
        }
        let k = factor(width, self.max);
        let (dw, dh) = if k == 1 {
            (width & !1, height & !1)
        } else {
            target((width, height), self.max)
        };
        if dw < 2 || dh < 2 {
            return None;
        }
        let cw = dw / 2;
        let ch = dh / 2;
        if self.luma.len() < dw * dh {
            self.luma.resize(dw * dh, 0);
        }
        if self.chroma_u.len() < cw * ch {
            self.chroma_u.resize(cw * ch, 0);
        }
        if self.chroma_v.len() < cw * ch {
            self.chroma_v.resize(cw * ch, 0);
        }
        let luma = &mut self.luma[..dw * dh];
        let cu = &mut self.chroma_u[..cw * ch];
        let cv = &mut self.chroma_v[..cw * ch];

        if k == 1 {
            if self.yuyv_uv.len() < dw {
                self.yuyv_uv.resize(dw, 0);
            }
            let uv_row = &mut self.yuyv_uv[..dw];
            for cy in 0..ch {
                let r0 = &data[(cy * 2) * stride..];
                let r1 = &data[(cy * 2 + 1) * stride..];
                let y_off0 = (cy * 2) * dw;
                let y_off1 = (cy * 2 + 1) * dw;
                let c_off = cy * cw;
                styx_simd::yuyv_luma_row(r0, &mut luma[y_off0..y_off0 + dw], dw);
                styx_simd::yuyv_luma_row(r1, &mut luma[y_off1..y_off1 + dw], dw);
                styx_simd::yuyv_chroma_row(r0, r1, uv_row, dw);
                styx_simd::deinterleave_uv_row(
                    uv_row,
                    &mut cu[c_off..c_off + cw],
                    &mut cv[c_off..c_off + cw],
                    cw,
                );
            }
        } else if k == 2 {
            let src_y = dw * 2;
            if self.yuyv_row0.len() < src_y {
                self.yuyv_row0.resize(src_y, 0);
            }
            if self.yuyv_row1.len() < src_y {
                self.yuyv_row1.resize(src_y, 0);
            }
            let y0 = &mut self.yuyv_row0[..src_y];
            let y1 = &mut self.yuyv_row1[..src_y];
            for oy in 0..dh {
                let r0 = &data[(oy * 2) * stride..];
                let r1 = &data[(oy * 2 + 1) * stride..];
                styx_simd::yuyv_luma_row(r0, y0, src_y);
                styx_simd::yuyv_luma_row(r1, y1, src_y);
                styx_simd::box2_row(y0, y1, &mut luma[oy * dw..(oy + 1) * dw], dw);
            }
            // Shift-only 4-row x 2-macropixel chroma box average (`area = 8`, `(sum + 4) >> 3`).
            let row_bytes = cw * 8;
            for cy in 0..ch {
                let r0 = &data[(cy * 4) * stride..][..row_bytes];
                let r1 = &data[(cy * 4 + 1) * stride..][..row_bytes];
                let r2 = &data[(cy * 4 + 2) * stride..][..row_bytes];
                let r3 = &data[(cy * 4 + 3) * stride..][..row_bytes];
                let u_row = &mut cu[cy * cw..(cy + 1) * cw];
                let v_row = &mut cv[cy * cw..(cy + 1) * cw];
                for (((((du, dv), s0), s1), s2), s3) in u_row
                    .iter_mut()
                    .zip(v_row.iter_mut())
                    .zip(r0.as_chunks::<8>().0)
                    .zip(r1.as_chunks::<8>().0)
                    .zip(r2.as_chunks::<8>().0)
                    .zip(r3.as_chunks::<8>().0)
                {
                    let sum_u = u16::from(s0[1])
                        + u16::from(s0[5])
                        + u16::from(s1[1])
                        + u16::from(s1[5])
                        + u16::from(s2[1])
                        + u16::from(s2[5])
                        + u16::from(s3[1])
                        + u16::from(s3[5]);
                    let sum_v = u16::from(s0[3])
                        + u16::from(s0[7])
                        + u16::from(s1[3])
                        + u16::from(s1[7])
                        + u16::from(s2[3])
                        + u16::from(s2[7])
                        + u16::from(s3[3])
                        + u16::from(s3[7]);
                    *du = ((sum_u + 4) >> 3) as u8;
                    *dv = ((sum_v + 4) >> 3) as u8;
                }
            }
        } else {
            let y_area = (k * k) as u32;
            let y_half = y_area / 2;
            let y_recip = if k <= 16 {
                ((1_u64 << 24) + u64::from(y_area) - 1) / u64::from(y_area)
            } else {
                0
            };
            for oy in 0..dh {
                let dst_row = &mut luma[oy * dw..(oy + 1) * dw];
                for (ox, dst) in dst_row.iter_mut().enumerate() {
                    let mut sum = 0_u32;
                    for dy in 0..k {
                        let row = &data[(oy * k + dy) * stride..];
                        for dx in 0..k {
                            sum += u32::from(row[(ox * k + dx) * 2]);
                        }
                    }
                    *dst = if y_recip != 0 {
                        ((u64::from(sum + y_half) * y_recip) >> 24) as u8
                    } else {
                        ((sum + y_half) / y_area) as u8
                    };
                }
            }
            // Each output chroma sample spans `2*k` source rows and `k` YUYV macropixels (`2*k`
            // luma pixels, `k` U/V pairs per row).
            let c_area = (2 * k * k) as u32;
            let c_half = c_area / 2;
            let c_recip = if k <= 11 {
                ((1_u64 << 24) + u64::from(c_area) - 1) / u64::from(c_area)
            } else {
                0
            };
            for cy in 0..ch {
                let u_row = &mut cu[cy * cw..(cy + 1) * cw];
                let v_row = &mut cv[cy * cw..(cy + 1) * cw];
                for cx in 0..cw {
                    let mut sum_u = 0_u32;
                    let mut sum_v = 0_u32;
                    for dy in 0..(2 * k) {
                        let row = &data[(cy * 2 * k + dy) * stride..];
                        for dx in 0..k {
                            let s = (cx * k + dx) * 4;
                            sum_u += u32::from(row[s + 1]);
                            sum_v += u32::from(row[s + 3]);
                        }
                    }
                    u_row[cx] = if c_recip != 0 {
                        ((u64::from(sum_u + c_half) * c_recip) >> 24) as u8
                    } else {
                        ((sum_u + c_half) / c_area) as u8
                    };
                    v_row[cx] = if c_recip != 0 {
                        ((u64::from(sum_v + c_half) * c_recip) >> 24) as u8
                    } else {
                        ((sum_v + c_half) / c_area) as u8
                    };
                }
            }
        }

        Some(PlanarInput::I420 {
            y: luma,
            u: cu,
            v: cv,
            width: dw,
            height: dh,
            y_stride: dw,
            c_stride: cw,
        })
    }
}

/// The width and height of `input`.
pub(crate) fn dims(input: &PlanarInput<'_>) -> (usize, usize) {
    match *input {
        PlanarInput::Gray { width, height, .. }
        | PlanarInput::Nv12 { width, height, .. }
        | PlanarInput::I420 { width, height, .. } => (width, height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_that_fits_keeps_its_size_and_a_wider_one_keeps_its_shape() {
        assert_eq!(target((640, 400), 640), (640, 400));
        assert_eq!(target((320, 200), 640), (320, 200));
        assert_eq!(target((1280, 800), 640), (640, 400));
        assert_eq!(target((1280, 720), 640), (640, 360));
        assert_eq!(target((1280, 800), 0), (1280, 800));
        assert_eq!(target((1920, 1080), 640), (640, 360));
        // Odd sizes come out even, so the 4:2:0 chroma is whole.
        assert_eq!(target((1282, 802), 641), (640, 400));
    }

    #[test]
    fn a_grey_frame_is_scaled_into_the_planes_made_once() {
        let (w, h) = (1280, 800);
        let src = vec![100_u8; w * h];
        let mut scale = Downscale::new(640, w, h);
        let input = PlanarInput::Gray {
            y: &src,
            width: w,
            height: h,
            stride: w,
        };
        let out = scale.apply(&input).expect("scaled");
        assert_eq!(dims(&out), (640, 400));
        let PlanarInput::Gray { y, .. } = out else {
            panic!("grey stays grey")
        };
        assert!(y.iter().all(|&p| p == 100));
    }

    #[test]
    fn a_tall_narrow_frame_fits_the_planes_made_for_the_largest() {
        let (w, h) = (642, 1600);
        let src = vec![7_u8; w * h];
        let mut scale = Downscale::new(640, 1280, 1600);
        let input = PlanarInput::Gray {
            y: &src,
            width: w,
            height: h,
            stride: w,
        };
        let out = scale.apply(&input).expect("scaled");
        assert_eq!(dims(&out), (320, 800));
    }

    #[test]
    fn an_nv12_frame_scales_both_planes() {
        let (w, h) = (1280, 720);
        let y = vec![50_u8; w * h];
        let uv = vec![128_u8; w * h / 2];
        let mut scale = Downscale::new(640, 1280, 800);
        let input = PlanarInput::Nv12 {
            y: &y,
            uv: &uv,
            width: w,
            height: h,
            y_stride: w,
            uv_stride: w,
        };
        let out = scale.apply(&input).expect("scaled");
        assert_eq!(dims(&out), (640, 360));
        let PlanarInput::I420 { u, v, c_stride, .. } = out else {
            panic!("2x NV12 downscale emits planar I420 directly")
        };
        assert_eq!(c_stride, 320);
        assert_eq!(u.len(), 320 * 180);
        assert_eq!(v.len(), 320 * 180);
        assert!(u.iter().all(|&p| p == 128));
        assert!(v.iter().all(|&p| p == 128));
    }

    #[test]
    fn simd_and_reciprocal_resample_match_naive_oracle() {
        for ch in [1usize, 2] {
            for k in [2usize, 3, 4, 5] {
                let (dw, dh) = (37, 11);
                let sw = dw * k;
                let sh = dh * k;
                let stride = sw * ch + 7;
                let mut src = vec![0u8; sh * stride];
                for y in 0..sh {
                    for x in 0..sw * ch {
                        src[y * stride + x] = ((x * 53 + y * 97 + k * 13) & 0xFF) as u8;
                    }
                }
                let mut got = vec![0xAAu8; dw * dh * ch];
                resample(&src, stride, k, ch, &mut got, (dw, dh));
                let area = (k * k) as u32;
                let mut want = vec![0u8; dw * dh * ch];
                for oy in 0..dh {
                    for ox in 0..dw {
                        for c in 0..ch {
                            let mut sum = 0u32;
                            for dy in 0..k {
                                let row = &src[(oy * k + dy) * stride..];
                                for dx in 0..k {
                                    sum += u32::from(row[(ox * k + dx) * ch + c]);
                                }
                            }
                            want[(oy * dw + ox) * ch + c] = ((sum + area / 2) / area) as u8;
                        }
                    }
                }
                assert_eq!(got, want, "mismatch ch={ch} k={k}");
            }
        }
    }

    #[test]
    fn yuyv_to_i420_converts_at_unit_scale_and_downscales_cleanly() {
        // 8x4 uniform YUYV: Y=180, U=90, V=200.
        let (w, h) = (8usize, 4usize);
        let stride = w * 2;
        let mut src = vec![0u8; h * stride];
        for row in 0..h {
            for pair in 0..(w / 2) {
                let s = row * stride + pair * 4;
                src[s] = 180;
                src[s + 1] = 90;
                src[s + 2] = 180;
                src[s + 3] = 200;
            }
        }
        // k = 1 (max = 8): keeps 8x4.
        let mut scale = Downscale::new(8, 16, 16);
        let PlanarInput::I420 {
            y,
            u,
            v,
            width,
            height,
            y_stride,
            c_stride,
        } = scale.yuyv_to_i420(&src, stride, w, h).expect("k=1")
        else {
            panic!("expected I420");
        };
        assert_eq!((width, height, y_stride, c_stride), (8, 4, 8, 4));
        assert!(y.iter().all(|&b| b == 180));
        assert!(u.iter().all(|&b| b == 90));
        assert!(v.iter().all(|&b| b == 200));

        // k = 2 (max = 4): scales 8x4 -> 4x2.
        let mut scale2 = Downscale::new(4, 16, 16);
        let PlanarInput::I420 {
            y,
            u,
            v,
            width,
            height,
            ..
        } = scale2.yuyv_to_i420(&src, stride, w, h).expect("k=2")
        else {
            panic!("expected I420");
        };
        assert_eq!((width, height), (4, 2));
        assert!(y.iter().all(|&b| b == 180));
        assert!(u.iter().all(|&b| b == 90));
        assert!(v.iter().all(|&b| b == 200));
    }
}
