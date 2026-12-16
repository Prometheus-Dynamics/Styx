//! One source frame to one published JPEG: the planes are read in place (or scaled into the
//! preview's planes, made once), the JPEG is written straight into a buffer of the output, and the
//! buffer is published. No copy of the source.

use styx_format::FourCc;
#[cfg(target_os = "linux")]
use styx_format::{MediaFormat, Resolution};
use styx_frame::FrameLease;
#[cfg(target_os = "linux")]
use styx_frame::{FrameEntry, Layouts, PlaneLayout};
#[cfg(target_os = "linux")]
use styx_jpeg::JpegEncoder;
use styx_jpeg::PlanarInput;
#[cfg(target_os = "linux")]
use styx_socket::{BeginError, Producer};

use crate::scale::Downscale;
#[cfg(target_os = "linux")]
use crate::scale::dims;

/// Why one frame did not reach the output.
#[derive(Debug)]
pub(crate) enum Failure {
    /// Every buffer of the output ring is in use: the frame is dropped and counted.
    #[cfg(target_os = "linux")]
    NoBuffer,
    /// The frame's format or planes are not ones the encoder takes.
    Refused,
    /// The output's buffer could not be written.
    #[cfg(target_os = "linux")]
    Encode,
    /// The JPEG did not fit the output's buffer or size limit. (The only way the encoder fails:
    /// a frame it cannot take was refused on offer.)
    TooBig,
    /// The output refused the frame.
    Publish,
}

/// Runs `f` on the frame's planes as the encoder takes them, scaled by `scale` when the frame is
/// wider than the preview.
pub(crate) fn with_input<M, R>(
    frame: &FrameLease<M>,
    scale: &mut Downscale,
    f: impl FnOnce(&PlanarInput<'_>) -> Result<R, Failure>,
) -> Result<R, Failure> {
    let format = *frame.format();
    let width = format.resolution.width.get() as usize;
    let height = format.resolution.height.get() as usize;
    let read = frame.read().ok_or(Failure::Refused)?;
    let plane = |index: usize| read.plane(index).ok_or(Failure::Refused);
    let input = match format.code {
        FourCc::I420 | FourCc::YU12 => {
            let (y, u, v) = (plane(0)?, plane(1)?, plane(2)?);
            PlanarInput::I420 {
                y: y.data,
                u: u.data,
                v: v.data,
                width,
                height,
                y_stride: y.stride,
                c_stride: u.stride,
            }
        }
        FourCc::NV12 => {
            let (y, uv) = (plane(0)?, plane(1)?);
            PlanarInput::Nv12 {
                y: y.data,
                uv: uv.data,
                width,
                height,
                y_stride: y.stride,
                uv_stride: uv.stride,
            }
        }
        FourCc::GREY | FourCc::R8 => {
            let y = plane(0)?;
            PlanarInput::Gray {
                y: y.data,
                width,
                height,
                stride: y.stride,
            }
        }
        FourCc::YUYV => {
            let yuyv = plane(0)?;
            let scaled = scale
                .yuyv_to_i420(yuyv.data, yuyv.stride, width, height)
                .ok_or(Failure::Refused)?;
            return f(&scaled);
        }
        _ => return Err(Failure::Refused),
    };
    match scale.apply(&input) {
        Some(scaled) => f(&scaled),
        None => f(&input),
    }
}

/// Copies an already-encoded `MJPG` frame directly into `dst` with zero re-encoding.
/// Returns `((width, height), jpeg_len)`.
pub(crate) fn passthrough_mjpeg<M>(
    frame: &FrameLease<M>,
    dst: &mut [u8],
) -> Result<((usize, usize), usize), Failure> {
    let format = *frame.format();
    let width = format.resolution.width.get() as usize;
    let height = format.resolution.height.get() as usize;
    let read = frame.read().ok_or(Failure::Refused)?;
    let src = read.plane(0).ok_or(Failure::Refused)?.data;
    if src.is_empty() {
        return Err(Failure::Refused);
    }
    if src.len() > dst.len() {
        return Err(Failure::TooBig);
    }
    dst[..src.len()].copy_from_slice(src);
    Ok(((width, height), src.len()))
}

/// Encodes `frame` into a buffer of `producer`'s ring and publishes it. The bytes written.
#[cfg(target_os = "linux")]
pub(crate) fn encode_publish<M>(
    producer: &mut Producer,
    encoder: &mut JpegEncoder,
    scale: &mut Downscale,
    frame: &FrameLease<M>,
    capacity: usize,
) -> Result<usize, Failure> {
    let format = *frame.format();
    if format.code == FourCc::MJPG {
        let jpeg = |len| {
            let layouts = Layouts::new(&[PlaneLayout::new(0, len, len)]).ok_or(Failure::Encode)?;
            Ok(FrameEntry::new(
                frame.id(),
                frame.timestamp_ns(),
                MediaFormat::new(FourCc::MJPG, format.resolution, format.color, format.range),
                layouts,
            ))
        };
        let mut out = producer.begin(jpeg(capacity)?).map_err(|err| match err {
            BeginError::NoFreeBuffer => Failure::NoBuffer,
            BeginError::Frame(_) => Failure::Refused,
        })?;
        let len = {
            let mut planes = out.write().ok_or(Failure::Encode)?;
            let dst = planes.plane(0).ok_or(Failure::Encode)?;
            passthrough_mjpeg(frame, dst.data)?.1
        };
        out.set_entry(jpeg(len)?).map_err(|_| Failure::Encode)?;
        producer.publish(out).map_err(|_| Failure::Publish)?;
        return Ok(len);
    }
    encoder.set_source(format.color, format.range);
    with_input(frame, scale, |input| {
        let (w, h) = dims(input);
        let resolution = Resolution::new(w as u32, h as u32).ok_or(Failure::Refused)?;
        let jpeg = |len| {
            let layouts = Layouts::new(&[PlaneLayout::new(0, len, len)]).ok_or(Failure::Encode)?;
            Ok(FrameEntry::new(
                frame.id(),
                frame.timestamp_ns(),
                MediaFormat::with_defaults(FourCc::MJPG, resolution),
                layouts,
            ))
        };
        let mut out = producer.begin(jpeg(capacity)?).map_err(|err| match err {
            BeginError::NoFreeBuffer => Failure::NoBuffer,
            BeginError::Frame(_) => Failure::Refused,
        })?;
        let len = {
            let mut planes = out.write().ok_or(Failure::Encode)?;
            let dst = planes.plane(0).ok_or(Failure::Encode)?;
            encoder
                .encode_fixed(input, dst.data)
                .map_err(|_| Failure::TooBig)?
        };
        out.set_entry(jpeg(len)?).map_err(|_| Failure::Encode)?;
        producer.publish(out).map_err(|_| Failure::Publish)?;
        Ok(len)
    })
}
