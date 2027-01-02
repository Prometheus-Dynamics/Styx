//! A camera's processed outputs turned: `isp_rotation` in the config, `rotation` on the control
//! socket (`set <id> rotation <0|90|180|270> 0`, or `isp <id> rotation=<degrees>`).
//!
//! The ISP makes each picture as it always does; when the rotation is not 0, the picture is turned
//! clockwise in one pass into a buffer of the output's own and that buffer is published, so every
//! reader of the processed sockets and the preview see the turned picture. The pass is a copy, and
//! it is counted at [`ROTATE`] (`copy` lines of `list`). At 0 nothing is turned and nothing copied.
//! A quarter turn swaps the output's width and height.
//!
//! Turned formats: NV12, I420 (`YU12`) and GREY, the formats the preview shows. The turns are the
//! cache-tiled kernels of `styx_simd::mcu`: 8-bit planes, and NV12's interleaved chroma as 16-bit
//! pairs.

use std::fmt;

use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{CopyCounter, FrameLease, Layouts};
#[cfg(feature = "simd")]
use styx_simd::mcu;

/// Every picture turned, and the bytes written.
pub static ROTATE: CopyCounter = CopyCounter::new("styx-service: rotate");

/// A clockwise turn of the processed pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    /// As made: no pass.
    #[default]
    R0,
    R90,
    R180,
    R270,
}

impl Rotation {
    /// The values `rotation` takes, as the `controls` answer lists them.
    pub const MENU: &'static str = "0|90|180|270";

    /// From degrees: 0, 90, 180 or 270.
    pub fn from_degrees(degrees: u32) -> Option<Self> {
        match degrees {
            0 => Some(Self::R0),
            90 => Some(Self::R90),
            180 => Some(Self::R180),
            270 => Some(Self::R270),
            _ => None,
        }
    }

    /// From its text: `0`, `90`, `180` or `270`.
    pub fn parse(text: &str) -> Option<Self> {
        text.trim().parse().ok().and_then(Self::from_degrees)
    }

    pub const fn degrees(self) -> u32 {
        match self {
            Self::R0 => 0,
            Self::R90 => 90,
            Self::R180 => 180,
            Self::R270 => 270,
        }
    }

    /// A quarter turn: width and height swap.
    pub const fn swaps(self) -> bool {
        matches!(self, Self::R90 | Self::R270)
    }
}

impl fmt::Display for Rotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.degrees())
    }
}

/// How a format's planes are turned: per plane, (width divisor, height divisor, bytes a sample).
fn planes_of(code: FourCc) -> Option<&'static [(usize, usize, usize)]> {
    match code {
        FourCc::GREY => Some(&[(1, 1, 1)]),
        FourCc::NV12 => Some(&[(1, 1, 1), (2, 2, 2)]),
        FourCc::YU12 | FourCc::I420 => Some(&[(1, 1, 1), (2, 2, 1), (2, 2, 1)]),
        _ => None,
    }
}

/// Whether pictures of `code` are turned.
pub fn turns(code: FourCc) -> bool {
    planes_of(code).is_some()
}

/// `media` turned by `rotation`: its width and height swapped for a quarter turn.
pub fn turned(media: MediaFormat, rotation: Rotation) -> Option<MediaFormat> {
    if !rotation.swaps() {
        return Some(media);
    }
    let r = media.resolution;
    let resolution = Resolution::new(r.height.get(), r.width.get())?;
    Some(MediaFormat {
        resolution,
        ..media
    })
}

/// Turns the picture in `src` (its own format and layouts) into `dst` (the turned format and
/// `dst_layouts`), trying `blitter` first when supplied (for 90°/180°/270° turns on
/// `k230-gsdma` / RGA) and falling back transparently to the SIMD CPU kernel.
pub fn turn_with_blitter(
    src: &FrameLease<()>,
    dst: &mut FrameLease<()>,
    dst_layouts: &Layouts,
    rotation: Rotation,
    blitter: Option<&mut crate::blitter::Blitter>,
) -> Result<(), String> {
    if rotation != Rotation::R0
        && let Some(blitter) = blitter
        && blitter.has_hw()
        && blitter
            .blit(crate::blitter::BlitOp::Rotate(rotation), src, dst)
            .is_ok()
    {
        return Ok(());
    }
    turn(src, dst, dst_layouts, rotation)
}

/// Turns the picture in `src` (its own format and layouts) into `dst` (the turned format and
/// `dst_layouts`) and counts the pass. `dst` must be writable (sole holder).
pub fn turn(
    src: &FrameLease<()>,
    dst: &mut FrameLease<()>,
    dst_layouts: &Layouts,
    rotation: Rotation,
) -> Result<(), String> {
    let media = *src.format();
    let planes =
        planes_of(media.code).ok_or_else(|| format!("rotate: {} is not turned", media.code))?;
    let (w, h) = (
        media.resolution.width.get() as usize,
        media.resolution.height.get() as usize,
    );
    let read = src.read().ok_or("rotate: the picture cannot be read")?;
    if read.planes() < planes.len() || dst_layouts.len() < planes.len() {
        return Err("rotate: the picture has fewer planes than its format".to_string());
    }
    let mut write = dst
        .write()
        .ok_or("rotate: the turned buffer is not writable")?;
    let mut written = 0;
    for (i, &(wd, hd, bytes)) in planes.iter().enumerate() {
        let from = read.plane(i).ok_or("rotate: a plane is missing")?;
        let to = write.plane(i).ok_or("rotate: a turned plane is missing")?;
        let (pw, ph) = (w / wd, h / hd);
        let need_src = (ph.saturating_sub(1)) * from.stride + pw * bytes;
        let (tw, th) = if rotation.swaps() { (ph, pw) } else { (pw, ph) };
        let need_dst = (th.saturating_sub(1)) * to.stride + tw * bytes;
        if from.data.len() < need_src || to.data.len() < need_dst {
            return Err("rotate: a plane is smaller than its size".to_string());
        }
        let (s, ss, d, ds) = (from.data, from.stride, &mut *to.data, to.stride);
        #[cfg(feature = "simd")]
        match (rotation, bytes) {
            (Rotation::R0, _) => {
                for row in 0..ph {
                    d[row * ds..row * ds + pw * bytes]
                        .copy_from_slice(&s[row * ss..row * ss + pw * bytes]);
                }
            }
            (Rotation::R90, 1) => mcu::rotate90_cw_r8(s, pw, ph, ss, d, ds),
            (Rotation::R270, 1) => mcu::rotate270_ccw_r8(s, pw, ph, ss, d, ds),
            (Rotation::R180, 1) => mcu::rotate180_r8(s, ss, d, ds, pw, ph),
            (Rotation::R90, _) => mcu::rotate90_cw_rgb565(s, pw, ph, ss, d, ds),
            (Rotation::R270, _) => mcu::rotate270_ccw_rgb565(s, pw, ph, ss, d, ds),
            (Rotation::R180, _) => mcu::rotate180_rgb565(s, ss, d, ds, pw, ph),
        }
        #[cfg(not(feature = "simd"))]
        match rotation {
            Rotation::R0 => {
                for row in 0..ph {
                    d[row * ds..row * ds + pw * bytes]
                        .copy_from_slice(&s[row * ss..row * ss + pw * bytes]);
                }
            }
            Rotation::R90 | Rotation::R180 | Rotation::R270 => {
                for y in 0..ph {
                    for x in 0..pw {
                        let (dx, dy) = match rotation {
                            Rotation::R90 => (ph - 1 - y, x),
                            Rotation::R180 => (pw - 1 - x, ph - 1 - y),
                            Rotation::R270 => (y, pw - 1 - x),
                            Rotation::R0 => unreachable!(),
                        };
                        let si = y * ss + x * bytes;
                        let di = dy * ds + dx * bytes;
                        d[di..di + bytes].copy_from_slice(&s[si..si + bytes]);
                    }
                }
            }
        }
        written += tw * th * bytes;
    }
    ROTATE.record(written);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degrees_round_trip_and_others_are_refused() {
        for d in [0, 90, 180, 270] {
            let r = Rotation::from_degrees(d).expect("a turn");
            assert_eq!(r.degrees(), d);
            assert_eq!(Rotation::parse(&r.to_string()), Some(r));
        }
        assert_eq!(Rotation::parse("45"), None);
        assert_eq!(Rotation::parse("-90"), None);
        assert_eq!(Rotation::parse("ninety"), None);
    }

    use styx_frame::{BufferMemory, BufferSize, FdMemory, FrameEntry, FramePool, PlaneLayout};

    /// A writable lease of an NV12 picture `w` x `h` with rows padded to `stride`.
    fn nv12(w: u32, h: u32, stride: usize) -> FrameLease<()> {
        let rows = h as usize;
        let layouts = Layouts::new(&[
            PlaneLayout::new(0, stride, stride * rows),
            PlaneLayout::new(stride * rows, stride, stride * rows / 2),
        ])
        .expect("layouts");
        let span = layouts.span().expect("a span");
        let fd = shm_ring::sealed_memfd(span).expect("memfd");
        let memory = FdMemory::memfd(fd, span, true).expect("mapped");
        let pool = FramePool::new(
            BufferSize::new(span, 0),
            vec![Box::new(memory) as Box<dyn BufferMemory>],
        )
        .expect("a pool");
        let media = MediaFormat::with_defaults(
            "NV12".parse().expect("fourcc"),
            Resolution::new(w, h).expect("size"),
        );
        pool.acquire_at(0, FrameEntry::new(1, 1, media, layouts))
            .expect("a lease")
    }

    /// Y at (x, y) and the chroma pair at (cx, cy).
    fn y_at(l: &FrameLease<()>, x: usize, y: usize) -> u8 {
        let read = l.read().expect("read");
        let plane = read.plane(0).expect("Y");
        plane.data[y * plane.stride + x]
    }

    fn uv_at(l: &FrameLease<()>, cx: usize, cy: usize) -> (u8, u8) {
        let read = l.read().expect("read");
        let plane = read.plane(1).expect("UV");
        let at = cy * plane.stride + cx * 2;
        (plane.data[at], plane.data[at + 1])
    }

    #[test]
    fn every_turn_moves_each_sample_where_a_clockwise_turn_puts_it() {
        let (w, h) = (8_usize, 4_usize);
        let mut src = nv12(w as u32, h as u32, 16);
        {
            let mut write = src.write().expect("writable");
            let y = write.plane(0).expect("Y");
            for row in 0..h {
                for col in 0..w {
                    y.data[row * y.stride + col] = (row * w + col) as u8;
                }
            }
            let uv = write.plane(1).expect("UV");
            for row in 0..h / 2 {
                for col in 0..w / 2 {
                    uv.data[row * uv.stride + col * 2] = (100 + row * 10 + col) as u8;
                    uv.data[row * uv.stride + col * 2 + 1] = (200 + row * 10 + col) as u8;
                }
            }
        }
        for rotation in [Rotation::R90, Rotation::R180, Rotation::R270] {
            let (tw, th) = if rotation.swaps() { (h, w) } else { (w, h) };
            let mut dst = nv12(tw as u32, th as u32, 32);
            let layouts = *dst.layouts();
            turn(&src, &mut dst, &layouts, rotation).expect("turned");
            // Where a clockwise turn puts source (x, y) of a `cw` x `ch` plane.
            let to = |x: usize, y: usize, cw: usize, ch: usize| match rotation {
                Rotation::R90 => (ch - 1 - y, x),
                Rotation::R180 => (cw - 1 - x, ch - 1 - y),
                Rotation::R270 => (y, cw - 1 - x),
                Rotation::R0 => (x, y),
            };
            for y in 0..h {
                for x in 0..w {
                    let (dx, dy) = to(x, y, w, h);
                    assert_eq!(
                        y_at(&dst, dx, dy),
                        y_at(&src, x, y),
                        "{rotation} Y ({x},{y})"
                    );
                }
            }
            for cy in 0..h / 2 {
                for cx in 0..w / 2 {
                    let (dx, dy) = to(cx, cy, w / 2, h / 2);
                    assert_eq!(
                        uv_at(&dst, dx, dy),
                        uv_at(&src, cx, cy),
                        "{rotation} UV ({cx},{cy})"
                    );
                }
            }
        }
    }

    #[test]
    fn a_quarter_turn_swaps_the_size_and_a_half_does_not() {
        let media = MediaFormat::with_defaults(
            "NV12".parse().expect("fourcc"),
            Resolution::new(64, 40).expect("size"),
        );
        let quarter = turned(media, Rotation::R90).expect("turned");
        assert_eq!(
            (
                quarter.resolution.width.get(),
                quarter.resolution.height.get()
            ),
            (40, 64)
        );
        assert_eq!(turned(media, Rotation::R180), Some(media));
        assert!(turns(media.code));
        assert!(!turns("RGB3".parse().expect("fourcc")));
    }

    #[test]
    fn turn_with_blitter_falls_back_to_simd_rotation() {
        let (w, h) = (8_usize, 4_usize);
        let mut src = nv12(w as u32, h as u32, 16);
        {
            let mut write = src.write().expect("writable");
            let y = write.plane(0).expect("Y");
            for row in 0..h {
                for col in 0..w {
                    y.data[row * y.stride + col] = (row * w + col + 1) as u8;
                }
            }
            let uv = write.plane(1).expect("UV");
            for row in 0..h / 2 {
                for col in 0..w / 2 {
                    uv.data[row * uv.stride + col * 2] = (50 + row * 8 + col) as u8;
                    uv.data[row * uv.stride + col * 2 + 1] = (150 + row * 8 + col) as u8;
                }
            }
        }
        let mut blitter = crate::blitter::Blitter::software_only(FourCc::NV12, FourCc::NV12);
        for rotation in [Rotation::R90, Rotation::R180, Rotation::R270] {
            let (tw, th) = if rotation.swaps() { (h, w) } else { (w, h) };
            let mut dst_blitter = nv12(tw as u32, th as u32, 32);
            let mut dst_ref = nv12(tw as u32, th as u32, 32);
            let layouts = *dst_blitter.layouts();
            turn_with_blitter(&src, &mut dst_blitter, &layouts, rotation, Some(&mut blitter))
                .expect("turn_with_blitter");
            turn(&src, &mut dst_ref, &layouts, rotation).expect("ref turn");
            assert_eq!(
                dst_blitter.read().unwrap().plane(0).unwrap().data,
                dst_ref.read().unwrap().plane(0).unwrap().data,
                "Y mismatch for {rotation}"
            );
            assert_eq!(
                dst_blitter.read().unwrap().plane(1).unwrap().data,
                dst_ref.read().unwrap().plane(1).unwrap().data,
                "UV mismatch for {rotation}"
            );
            // Direct Blitter::blit with non-zero Rotate must refuse rather than running a 0° resize.
            let res = blitter.blit(crate::blitter::BlitOp::Rotate(rotation), &src, &mut dst_blitter);
            assert!(res.is_err(), "direct Rotate({rotation}) must not invoke scaler fallback");
        }
    }
}
