//! Pixel-accurate, format-aware frame cropping (zero-copy sub-plane layout math).

use core::fmt;
use core::num::NonZeroU32;

use styx_format::{
    ChromaSubsampling, LayoutError, MAX_PLANES, MediaFormat, PackedChannelOrder, Resolution,
    Storage, plane_geometry,
};

use crate::entry::FrameEntry;
use crate::layout::{Layouts, PlaneLayout};

/// A pixel rectangle within a frame (`x`, `y` from the top-left corner).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// Why a frame could not be cropped to a [`CropRect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropError {
    /// `width` or `height` is zero.
    Empty,
    /// The rectangle extends past the frame's dimensions.
    OutOfBounds {
        frame_width: u32,
        frame_height: u32,
        rect: CropRect,
    },
    /// The rectangle's origin or size does not meet the format's alignment requirement (2x2 Bayer
    /// mosaic, chroma subsampling block, packed YUV 4:2:2 macropixel, or CSI-2 bit group).
    Misaligned {
        x_align: u32,
        y_align: u32,
        width_align: u32,
        height_align: u32,
    },
    /// The frame's plane layouts do not match its format (wrong plane count, stride, or length).
    InvalidLayout,
    /// Unknown or compressed format, or size overflow.
    Layout(LayoutError),
}

impl fmt::Display for CropError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("crop rectangle has zero width or height"),
            Self::OutOfBounds {
                frame_width,
                frame_height,
                rect,
            } => write!(
                f,
                "crop {}x{}+{}+{} is outside {}x{} frame",
                rect.width, rect.height, rect.x, rect.y, frame_width, frame_height
            ),
            Self::Misaligned {
                x_align,
                y_align,
                width_align,
                height_align,
            } => write!(
                f,
                "crop rectangle is not aligned to origin ({x_align}, {y_align}) and size ({width_align}, {height_align})"
            ),
            Self::InvalidLayout => f.write_str("frame plane layouts do not fit the crop"),
            Self::Layout(error) => write!(f, "{error}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for CropError {}

const fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

#[derive(Clone, Copy)]
struct Alignment {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Alignment {
    const fn check(self, rect: CropRect) -> Result<(), CropError> {
        if !rect.x.is_multiple_of(self.x)
            || !rect.y.is_multiple_of(self.y)
            || !rect.width.is_multiple_of(self.width)
            || !rect.height.is_multiple_of(self.height)
        {
            return Err(CropError::Misaligned {
                x_align: self.x,
                y_align: self.y,
                width_align: self.width,
                height_align: self.height,
            });
        }
        Ok(())
    }
}

/// Computes the byte offset `(x_bytes, y_rows)` within each plane for `rect`, after verifying
/// bounds and format alignment.
fn crop_entry(entry: &FrameEntry, rect: CropRect) -> Result<FrameEntry, CropError> {
    let Some(crop_w) = NonZeroU32::new(rect.width) else {
        return Err(CropError::Empty);
    };
    let Some(crop_h) = NonZeroU32::new(rect.height) else {
        return Err(CropError::Empty);
    };
    let frame_w = entry.format.resolution.width.get();
    let frame_h = entry.format.resolution.height.get();
    let end_x = rect.x.checked_add(rect.width);
    let end_y = rect.y.checked_add(rect.height);
    if !matches!((end_x, end_y), (Some(ex), Some(ey)) if ex <= frame_w && ey <= frame_h) {
        return Err(CropError::OutOfBounds {
            frame_width: frame_w,
            frame_height: frame_h,
            rect,
        });
    }

    let code = entry.format.code;
    let info = code
        .info()
        .ok_or(CropError::Layout(LayoutError::UnknownFormat(code)))?;
    if info.storage == Storage::Compressed {
        return Err(CropError::Layout(LayoutError::Compressed(code)));
    }

    let align = if let Some(packed) = info.packed {
        if matches!(
            packed.order,
            PackedChannelOrder::Yuyv
                | PackedChannelOrder::Uyvy
                | PackedChannelOrder::Yvyu
                | PackedChannelOrder::Vyuy
        ) {
            Alignment {
                x: 2,
                y: 1,
                width: 2,
                height: 1,
            }
        } else if info.cfa.is_some() {
            Alignment {
                x: 2,
                y: 2,
                width: 2,
                height: 2,
            }
        } else {
            Alignment {
                x: 1,
                y: 1,
                width: 1,
                height: 1,
            }
        }
    } else if let Some(bits) = info.csi2_bits {
        let group_px = 8 / gcd_u32(u32::from(bits), 8);
        let cfa = if info.cfa.is_some() { 2 } else { 1 };
        let h_align = group_px.max(cfa);
        Alignment {
            x: h_align,
            y: cfa,
            width: h_align,
            height: cfa,
        }
    } else {
        match (info.storage, info.subsampling) {
            (Storage::SemiPlanar | Storage::Planar, Some(ChromaSubsampling::Cs420)) => Alignment {
                x: 2,
                y: 2,
                width: 2,
                height: 2,
            },
            (Storage::SemiPlanar | Storage::Planar, Some(ChromaSubsampling::Cs422)) => Alignment {
                x: 2,
                y: 1,
                width: 2,
                height: 1,
            },
            (Storage::SemiPlanar | Storage::Planar, Some(ChromaSubsampling::Cs444) | None) => {
                Alignment {
                    x: 1,
                    y: 1,
                    width: 1,
                    height: 1,
                }
            }
            _ => return Err(CropError::Layout(LayoutError::UnknownFormat(code))),
        }
    };
    align.check(rect)?;

    let orig_geom = plane_geometry(code, frame_w, frame_h).map_err(CropError::Layout)?;
    let crop_geom = plane_geometry(code, rect.width, rect.height).map_err(CropError::Layout)?;
    if entry.layouts.len() != orig_geom.len() || crop_geom.len() != orig_geom.len() {
        return Err(CropError::InvalidLayout);
    }

    let mut planes = [PlaneLayout::default(); MAX_PLANES];
    for i in 0..orig_geom.len() {
        let orig = entry.layouts[i];
        let oshape = orig_geom[i];
        let cshape = crop_geom[i];
        if orig.stride < oshape.row_bytes || cshape.rows == 0 {
            return Err(CropError::InvalidLayout);
        }

        let (x_bytes, y_rows) = plane_origin(info, i, rect.x as usize, rect.y as usize)
            .ok_or(CropError::Layout(LayoutError::Overflow))?;
        let row_offset = y_rows
            .checked_mul(orig.stride)
            .ok_or(CropError::Layout(LayoutError::Overflow))?;
        let delta = row_offset
            .checked_add(x_bytes)
            .ok_or(CropError::Layout(LayoutError::Overflow))?;
        let new_offset = orig
            .offset
            .checked_add(delta)
            .ok_or(CropError::Layout(LayoutError::Overflow))?;

        // Exact span needed to address rows `0..cshape.rows`, each `cshape.row_bytes` wide, with
        // the original stride: `(rows - 1) * stride + row_bytes`. This never extends past the
        // original plane's end even when cropping to the bottom-right corner.
        let new_len = (cshape.rows - 1)
            .checked_mul(orig.stride)
            .and_then(|v| v.checked_add(cshape.row_bytes))
            .ok_or(CropError::Layout(LayoutError::Overflow))?;

        let orig_end = orig.end().ok_or(CropError::InvalidLayout)?;
        let new_end = new_offset
            .checked_add(new_len)
            .ok_or(CropError::InvalidLayout)?;
        if new_end > orig_end {
            return Err(CropError::InvalidLayout);
        }

        planes[i] = PlaneLayout::new(new_offset, orig.stride, new_len);
    }

    let layouts = Layouts::new(&planes[..orig_geom.len()]).ok_or(CropError::InvalidLayout)?;
    let format = MediaFormat::new(
        entry.format.code,
        Resolution {
            width: crop_w,
            height: crop_h,
        },
        entry.format.color,
        entry.format.range,
    );
    Ok(FrameEntry::new(
        entry.id,
        entry.timestamp_ns,
        format,
        layouts,
    ))
}

fn plane_origin(
    info: &styx_format::FormatInfo,
    plane: usize,
    x: usize,
    y: usize,
) -> Option<(usize, usize)> {
    if plane == 0 {
        if let Some(packed) = info.packed {
            return Some((x.checked_mul(usize::from(packed.bytes_per_pixel))?, y));
        }
        if let Some(bits) = info.csi2_bits {
            return Some((x.checked_mul(usize::from(bits))? / 8, y));
        }
        return Some((x, y));
    }

    match (info.storage, info.subsampling) {
        (Storage::SemiPlanar, Some(ChromaSubsampling::Cs420)) => Some((x, y / 2)),
        (Storage::SemiPlanar, Some(ChromaSubsampling::Cs422)) => Some((x, y)),
        (Storage::SemiPlanar, Some(ChromaSubsampling::Cs444)) => Some((x.checked_mul(2)?, y)),
        (Storage::Planar, Some(ChromaSubsampling::Cs420)) => Some((x / 2, y / 2)),
        (Storage::Planar, Some(ChromaSubsampling::Cs422)) => Some((x / 2, y)),
        (Storage::Planar, Some(ChromaSubsampling::Cs444)) => Some((x, y)),
        _ => None,
    }
}

impl FrameEntry {
    /// Returns a new [`FrameEntry`] describing the sub-rectangle `rect` within the same buffer,
    /// keeping the original strides and advancing each plane's offset. Allocates nothing and
    /// copies nothing.
    pub fn cropped(&self, rect: CropRect) -> Result<FrameEntry, CropError> {
        crop_entry(self, rect)
    }
}
