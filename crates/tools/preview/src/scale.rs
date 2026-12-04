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
        let PlanarInput::Nv12 { uv, uv_stride, .. } = out else {
            panic!("NV12 stays NV12")
        };
        assert_eq!(uv_stride, 640);
        assert_eq!(uv.len(), 640 * 180);
        assert!(uv.iter().all(|&p| p == 128));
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
}
