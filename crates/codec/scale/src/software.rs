//! The software converter: resize, and channel or chroma-order conversion, on the CPU.

use styx_codec_api::{Backend, Codec, CodecDescriptor, CodecError, CodecKind, Converter};
use styx_format::FourCc;
use styx_frame::{CpuRead, FrameLease, Layouts, Plane, PlaneMut, PlanesMut};
use styx_simd::deinterleave_uv_row;

use crate::kernel::{HorizTable, Path, convert_pixels, resample_cached};
use crate::layout::{self, Kind, filter_for};

/// The name the software converter is registered and reported under.
pub const NAME: &str = "styx-scale-software";

/// A converter from `input` frames to `output` frames on the CPU. Scratch planes are kept across
/// calls, so a steady stream of one size allocates nothing after its first frame.
#[derive(Debug)]
pub struct Software {
    descriptor: CodecDescriptor,
    path: Path,
    luma: Vec<u8>,
    /// Chroma as interleaved U, V pairs, whatever the formats' order.
    chroma: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    luma_x: HorizTable,
    chroma_x: HorizTable,
}

impl Software {
    /// A converter from `input` to `output`, on `path`. Fails at [`Converter::convert`] for a pair
    /// that has no exact conversion; the registry only offers those that do.
    pub fn new(input: FourCc, output: FourCc, path: Path) -> Self {
        Self {
            descriptor: describe(input, output),
            path,
            luma: Vec::new(),
            chroma: Vec::new(),
            u: Vec::new(),
            v: Vec::new(),
            luma_x: HorizTable::default(),
            chroma_x: HorizTable::default(),
        }
    }

    /// The path this converter runs.
    pub fn path(&self) -> Path {
        self.path
    }
}

impl<M> Codec<M> for Software {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

/// The descriptor of the software converter from `input` to `output`.
pub fn describe(input: FourCc, output: FourCc) -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Converter,
        input,
        output,
        backend: Backend::Native,
        name: NAME,
    }
}

fn plane_fits(len: usize, stride: usize, row_bytes: usize, rows: usize) -> bool {
    rows == 0
        || (stride >= row_bytes
            && (rows - 1)
                .checked_mul(stride)
                .and_then(|o| o.checked_add(row_bytes))
                .is_some_and(|need| len >= need))
}

fn plane<'a, M>(
    read: &CpuRead<'a, M>,
    index: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<Plane<'a>, CodecError> {
    let p = read
        .plane(index)
        .ok_or_else(|| CodecError::Rejected(format!("the frame has no plane {index}")))?;
    if !plane_fits(p.data.len(), p.stride, row_bytes, rows) {
        return Err(CodecError::Rejected(format!(
            "input plane {index} is too small"
        )));
    }
    Ok(p)
}

fn plane_mut<'a>(
    out: &'a mut PlanesMut<'_>,
    index: usize,
    row_bytes: usize,
    rows: usize,
) -> Result<PlaneMut<'a>, CodecError> {
    let plane = out
        .plane(index)
        .ok_or_else(|| CodecError::Rejected(format!("the output has no plane {index}")))?;
    if !plane_fits(plane.data.len(), plane.stride, row_bytes, rows) {
        return Err(CodecError::Rejected(format!(
            "output plane {index} is too small"
        )));
    }
    Ok(plane)
}

fn put_plane(
    out: &mut PlanesMut<'_>,
    index: usize,
    packed: &[u8],
    row_bytes: usize,
    rows: usize,
) -> Result<(), CodecError> {
    let plane = plane_mut(out, index, row_bytes, rows)?;
    for r in 0..rows {
        plane.data[r * plane.stride..][..row_bytes]
            .copy_from_slice(&packed[r * row_bytes..][..row_bytes]);
    }
    Ok(())
}

fn disjoint_planar_uv<'a>(
    out: &'a mut PlanesMut<'_>,
    layouts: &Layouts,
    cw: usize,
    ch: usize,
) -> Result<Option<(PlaneMut<'a>, PlaneMut<'a>)>, CodecError> {
    let p1 = layouts
        .get(1)
        .ok_or_else(|| CodecError::Rejected("the output has no plane 1".to_string()))?;
    let p2 = layouts
        .get(2)
        .ok_or_else(|| CodecError::Rejected("the output has no plane 2".to_string()))?;
    let (Some(e1), Some(e2)) = (p1.end(), p2.end()) else {
        return Err(CodecError::Rejected("output plane layout overflows".to_string()));
    };
    let bytes = out.bytes();
    if e1 > bytes.len() || !plane_fits(p1.len, p1.stride, cw, ch) {
        return Err(CodecError::Rejected("output plane 1 is too small".to_string()));
    }
    if e2 > bytes.len() || !plane_fits(p2.len, p2.stride, cw, ch) {
        return Err(CodecError::Rejected("output plane 2 is too small".to_string()));
    }
    if e1 <= p2.offset {
        let (left, right) = bytes.split_at_mut(p2.offset);
        return Ok(Some((
            PlaneMut {
                data: &mut left[p1.offset..e1],
                stride: p1.stride,
            },
            PlaneMut {
                data: &mut right[..p2.len],
                stride: p2.stride,
            },
        )));
    }
    if e2 <= p1.offset {
        let (left, right) = bytes.split_at_mut(p1.offset);
        return Ok(Some((
            PlaneMut {
                data: &mut right[..p1.len],
                stride: p1.stride,
            },
            PlaneMut {
                data: &mut left[p2.offset..e2],
                stride: p2.stride,
            },
        )));
    }
    Ok(None)
}

fn size(buf: &mut Vec<u8>, len: usize) -> &mut [u8] {
    buf.resize(len, 0);
    &mut buf[..len]
}

impl<M> Converter<M> for Software {
    fn convert(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let (code_in, code_out) = (self.descriptor.input, self.descriptor.output);
        let (src, dst) = (input.format(), output.format());
        if src.code != code_in || dst.code != code_out {
            return Err(CodecError::Rejected(format!(
                "this converter takes {code_in} to {code_out}, got {} to {}",
                src.code, dst.code
            )));
        }
        let (sw, sh) = (
            src.resolution.width.get() as usize,
            src.resolution.height.get() as usize,
        );
        let (dw, dh) = (
            dst.resolution.width.get() as usize,
            dst.resolution.height.get() as usize,
        );
        if !layout::fits(code_in, sw, sh) || !layout::fits(code_out, dw, dh) {
            return Err(CodecError::Rejected(format!(
                "{sw}x{sh} to {dw}x{dh}: sides do not suit {code_in} or {code_out}"
            )));
        }
        let (Some(src_kind), Some(dst_kind)) = (layout::kind(code_in), layout::kind(code_out))
        else {
            return Err(CodecError::Rejected("format not handled".to_string()));
        };
        let filter = filter_for(sw, sh, dw, dh);
        let path = self.path;
        let out_layouts = *output.layouts();
        let read = input
            .read()
            .ok_or_else(|| CodecError::Failed("the input frame is not readable".to_string()))?;
        let mut out = output
            .write()
            .ok_or_else(|| CodecError::Failed("the output frame is not writable".to_string()))?;

        match (src_kind, dst_kind) {
            (Kind::Gray, Kind::Gray) => {
                let p = plane(&read, 0, sw, sh)?;
                let dst_plane = plane_mut(&mut out, 0, dw, dh)?;
                resample_cached(
                    path,
                    filter,
                    p.data,
                    p.stride,
                    (sw, sh),
                    1,
                    dst_plane.data,
                    dst_plane.stride,
                    (dw, dh),
                    &mut self.luma_x,
                );
            }
            (Kind::Rgb(from), Kind::Rgb(to)) => {
                let ch = from.bpp();
                let p = plane(&read, 0, sw * ch, sh)?;
                if from == to {
                    let dst_plane = plane_mut(&mut out, 0, dw * ch, dh)?;
                    resample_cached(
                        path,
                        filter,
                        p.data,
                        p.stride,
                        (sw, sh),
                        ch,
                        dst_plane.data,
                        dst_plane.stride,
                        (dw, dh),
                        &mut self.luma_x,
                    );
                } else if sw == dw && sh == dh {
                    let plane_out = plane_mut(&mut out, 0, dw * to.bpp(), dh)?;
                    for r in 0..dh {
                        convert_pixels(
                            path,
                            from,
                            to,
                            &p.data[r * p.stride..][..sw * ch],
                            &mut plane_out.data[r * plane_out.stride..][..dw * to.bpp()],
                            dw,
                        );
                    }
                } else {
                    let scaled = size(&mut self.luma, dw * dh * ch);
                    resample_cached(
                        path,
                        filter,
                        p.data,
                        p.stride,
                        (sw, sh),
                        ch,
                        scaled,
                        dw * ch,
                        (dw, dh),
                        &mut self.luma_x,
                    );
                    let plane_out = plane_mut(&mut out, 0, dw * to.bpp(), dh)?;
                    for r in 0..dh {
                        convert_pixels(
                            path,
                            from,
                            to,
                            &self.luma[r * dw * ch..],
                            &mut plane_out.data[r * plane_out.stride..][..dw * to.bpp()],
                            dw,
                        );
                    }
                }
            }
            (
                from @ (Kind::SemiPlanar { .. } | Kind::Planar),
                to @ (Kind::SemiPlanar { .. } | Kind::Planar),
            ) => {
                let (cw, ch_) = (dw / 2, dh / 2);
                let luma_in = plane(&read, 0, sw, sh)?;
                let luma_out = plane_mut(&mut out, 0, dw, dh)?;
                resample_cached(
                    path,
                    filter,
                    luma_in.data,
                    luma_in.stride,
                    (sw, sh),
                    1,
                    luma_out.data,
                    luma_out.stride,
                    (dw, dh),
                    &mut self.luma_x,
                );

                match (from, to) {
                    (Kind::Planar, Kind::Planar) => {
                        let u_src = plane(&read, 1, sw / 2, sh / 2)?;
                        let u_out = plane_mut(&mut out, 1, cw, ch_)?;
                        resample_cached(
                            path,
                            filter,
                            u_src.data,
                            u_src.stride,
                            (sw / 2, sh / 2),
                            1,
                            u_out.data,
                            u_out.stride,
                            (cw, ch_),
                            &mut self.chroma_x,
                        );
                        let v_src = plane(&read, 2, sw / 2, sh / 2)?;
                        let v_out = plane_mut(&mut out, 2, cw, ch_)?;
                        resample_cached(
                            path,
                            filter,
                            v_src.data,
                            v_src.stride,
                            (sw / 2, sh / 2),
                            1,
                            v_out.data,
                            v_out.stride,
                            (cw, ch_),
                            &mut self.chroma_x,
                        );
                    }
                    (Kind::SemiPlanar { vu: from_vu }, Kind::SemiPlanar { vu: to_vu }) => {
                        let c_in = plane(&read, 1, sw, sh / 2)?;
                        if from_vu == to_vu {
                            let c_out = plane_mut(&mut out, 1, dw, ch_)?;
                            resample_cached(
                                path,
                                filter,
                                c_in.data,
                                c_in.stride,
                                (sw / 2, sh / 2),
                                2,
                                c_out.data,
                                c_out.stride,
                                (cw, ch_),
                                &mut self.chroma_x,
                            );
                        } else {
                            let pairs = size(&mut self.chroma, cw * ch_ * 2);
                            resample_cached(
                                path,
                                filter,
                                c_in.data,
                                c_in.stride,
                                (sw / 2, sh / 2),
                                2,
                                pairs,
                                dw,
                                (cw, ch_),
                                &mut self.chroma_x,
                            );
                            let c_out = plane_mut(&mut out, 1, dw, ch_)?;
                            for r in 0..ch_ {
                                let dst_row = &mut c_out.data[r * c_out.stride..][..dw];
                                let src_row = &self.chroma[r * dw..][..dw];
                                for (dst_pair, src_pair) in dst_row
                                    .as_chunks_mut::<2>()
                                    .0
                                    .iter_mut()
                                    .zip(src_row.as_chunks::<2>().0)
                                {
                                    dst_pair[0] = src_pair[1];
                                    dst_pair[1] = src_pair[0];
                                }
                            }
                        }
                    }
                    (Kind::SemiPlanar { vu }, Kind::Planar) => {
                        let c_in = plane(&read, 1, sw, sh / 2)?;
                        let direct = sw == dw && sh == dh;
                        let (src_bytes, src_stride) = if direct {
                            (c_in.data, c_in.stride)
                        } else {
                            let pairs = size(&mut self.chroma, cw * ch_ * 2);
                            resample_cached(
                                path,
                                filter,
                                c_in.data,
                                c_in.stride,
                                (sw / 2, sh / 2),
                                2,
                                pairs,
                                dw,
                                (cw, ch_),
                                &mut self.chroma_x,
                            );
                            (&*self.chroma, dw)
                        };
                        if let Some((u_out, v_out)) =
                            disjoint_planar_uv(&mut out, &out_layouts, cw, ch_)?
                        {
                            for r in 0..ch_ {
                                let pairs = &src_bytes[r * src_stride..][..dw];
                                let u_row = &mut u_out.data[r * u_out.stride..][..cw];
                                let v_row = &mut v_out.data[r * v_out.stride..][..cw];
                                if vu {
                                    deinterleave_uv_row(pairs, v_row, u_row, cw);
                                } else {
                                    deinterleave_uv_row(pairs, u_row, v_row, cw);
                                }
                            }
                        } else {
                            let u_buf = size(&mut self.u, cw * ch_);
                            let v_buf = size(&mut self.v, cw * ch_);
                            for r in 0..ch_ {
                                let pairs = &src_bytes[r * src_stride..][..dw];
                                let u_row = &mut u_buf[r * cw..][..cw];
                                let v_row = &mut v_buf[r * cw..][..cw];
                                if vu {
                                    deinterleave_uv_row(pairs, v_row, u_row, cw);
                                } else {
                                    deinterleave_uv_row(pairs, u_row, v_row, cw);
                                }
                            }
                            put_plane(&mut out, 1, &self.u, cw, ch_)?;
                            put_plane(&mut out, 2, &self.v, cw, ch_)?;
                        }
                    }
                    (Kind::Planar, Kind::SemiPlanar { vu }) => {
                        let u_src = plane(&read, 1, sw / 2, sh / 2)?;
                        let v_src = plane(&read, 2, sw / 2, sh / 2)?;
                        let u = size(&mut self.u, cw * ch_);
                        resample_cached(
                            path,
                            filter,
                            u_src.data,
                            u_src.stride,
                            (sw / 2, sh / 2),
                            1,
                            u,
                            cw,
                            (cw, ch_),
                            &mut self.chroma_x,
                        );
                        let v = size(&mut self.v, cw * ch_);
                        resample_cached(
                            path,
                            filter,
                            v_src.data,
                            v_src.stride,
                            (sw / 2, sh / 2),
                            1,
                            v,
                            cw,
                            (cw, ch_),
                            &mut self.chroma_x,
                        );
                        let c_out = plane_mut(&mut out, 1, dw, ch_)?;
                        for r in 0..ch_ {
                            let dst_row = &mut c_out.data[r * c_out.stride..][..dw];
                            let u_row = &self.u[r * cw..][..cw];
                            let v_row = &self.v[r * cw..][..cw];
                            let (first, second) = if vu { (v_row, u_row) } else { (u_row, v_row) };
                            for (dst_pair, (&a, &b)) in dst_row
                                .as_chunks_mut::<2>()
                                .0
                                .iter_mut()
                                .zip(first.iter().zip(second))
                            {
                                dst_pair[0] = a;
                                dst_pair[1] = b;
                            }
                        }
                    }
                    _ => unreachable!("outer arm matches 4:2:0 kinds"),
                }
            }
            _ => {
                return Err(CodecError::Rejected(format!(
                    "{code_in} to {code_out} needs a colour conversion, which this converter does not do"
                )));
            }
        }
        Ok(())
    }
}
