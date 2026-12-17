//! A folder of PNG images replayed as frames (the `png` feature).
//!
//! The images are read in file-name order, one frame each, decoded by the `png` crate straight
//! into a frame buffer of the folder's own pool. The first image fixes the frames' size and form:
//! grey images (grey, or grey with alpha) give `GREY` frames, colour images (RGB, RGBA, or a
//! palette) give `RGB3` frames, 8 bits a sample (16-bit samples keep their high byte, alpha is
//! dropped). A later image of another size, or a colour image in a grey folder, is refused by name.
//! A grey image in a colour folder is spread to its three channels.
//!
//! Frame `n` (counted from 0 in each play) has id `n` and time `n` frame intervals from 0, at the
//! rate the caller gives; [`PngFolder::restamp_from`] moves both, as
//! [`crate::Replay::restamp_from`] does for a recording. The frames carry no metadata.
//!
//! An image whose form is the frame's form is decoded straight into the frame buffer. Any other
//! goes through one row buffer of the folder (made once, at the first image that needs it) and
//! is converted into the frame buffer. The `png` decoder allocates its own state for each image
//! (its inflate window and line buffers): a PNG file carries no way to decode it into memory made
//! before it is opened, so each image read allocates there and nowhere else.

use std::fs::File;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use styx_controls::FrameMetadata;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{BufferMemory, FrameLease, FramePool, Layouts, packed_layouts};

use crate::error::RecordError;
use crate::folder::{FolderReplay, collect_images, heap_memory, image_error, interval_ns, make_pool};

/// The read buffer for one image file.
const READ_BUFFER: usize = 256 * 1024;

/// Frames of a folder of PNG images, in file-name order (see the module docs).
#[derive(Debug)]
pub struct PngFolder {
    replay: FolderReplay,
    files: Vec<PathBuf>,
    layouts: Layouts,
    /// Bytes a frame row holds: width times the channels of the frame's form.
    row_bytes: usize,
    /// The frames' channels: 1 (`GREY`) or 3 (`RGB3`).
    channels: usize,
    /// An image's decoded rows, when its form is not the frame's.
    scratch: Vec<u8>,
}

/// What an image decodes to: its size, and its channels and the bytes of its rows.
struct Decoded {
    width: u32,
    height: u32,
    channels: usize,
}

fn is_png_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
}

/// The decoder for the image at `path`, 8 bits a sample, palettes expanded.
fn reader(path: &Path) -> Result<(png::Reader<BufReader<File>>, Decoded), RecordError> {
    let file = File::open(path).map_err(|e| image_error(path, e))?;
    let mut decoder = png::Decoder::new(BufReader::with_capacity(READ_BUFFER, file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let reader = decoder.read_info().map_err(|e| image_error(path, e))?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    let channels = match reader.output_color_type().0 {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return Err(image_error(path, "a palette not expanded")),
    };
    Ok((
        reader,
        Decoded {
            width,
            height,
            channels,
        },
    ))
}

impl PngFolder {
    /// The PNG images (`.png`, any case) in `folder`, at `frame_rate_milli` thousandths of a frame a
    /// second, in heap buffers.
    pub fn open(folder: impl AsRef<Path>, frame_rate_milli: u32) -> Result<Self, RecordError> {
        Self::with_memory(folder, frame_rate_milli, heap_memory)
    }

    /// As [`PngFolder::open`], its buffers made by `make`, called once per buffer with the bytes
    /// each must hold at least (as [`crate::Replay::with_memory`]).
    pub fn with_memory(
        folder: impl AsRef<Path>,
        frame_rate_milli: u32,
        mut make: impl FnMut(usize) -> io::Result<Box<dyn BufferMemory>>,
    ) -> Result<Self, RecordError> {
        let folder = folder.as_ref();
        let interval_ns = interval_ns(frame_rate_milli)?;
        let files = collect_images(folder, is_png_file, "no PNG images")?;
        let first = &files[0];
        let (_, decoded) = reader(first)?;
        let (code, channels) = match decoded.channels {
            1 | 2 => (FourCc::GREY, 1),
            _ => (FourCc::RGB3, 3),
        };
        let resolution = Resolution::new(decoded.width, decoded.height)
            .ok_or_else(|| image_error(first, "an empty image"))?;
        let format = MediaFormat::with_defaults(code, resolution);
        let layouts = packed_layouts(code, decoded.width, decoded.height, None, None)
            .map_err(|e| image_error(first, format!("{e:?}")))?;
        let span = layouts.span().ok_or(RecordError::TooLarge("image"))?;
        let pool = make_pool(span, &mut make)?;
        Ok(Self {
            replay: FolderReplay::new(folder.to_path_buf(), format, interval_ns, pool),
            files,
            layouts,
            row_bytes: decoded.width as usize * channels,
            channels,
            scratch: Vec::new(),
        })
    }

    /// The frames' format: `GREY` or `RGB3`, the first image's size.
    pub fn format(&self) -> MediaFormat {
        self.replay.format
    }

    /// The folder.
    pub fn folder(&self) -> &Path {
        &self.replay.folder
    }

    /// The images, one frame each.
    pub fn images(&self) -> usize {
        self.files.len()
    }

    /// The pool the frames come from.
    pub fn pool(&self) -> &FramePool<FrameMetadata> {
        &self.replay.pool
    }

    /// Frames handed out, in every play.
    pub fn delivered(&self) -> u64 {
        self.replay.delivered
    }

    /// Images skipped because every buffer was held, in every play.
    pub fn dropped(&self) -> u64 {
        self.replay.dropped
    }

    /// The id the last image read was given, handed out or skipped (as
    /// [`crate::Replay::last_stamped`]).
    pub fn last_stamped(&self) -> Option<u64> {
        self.replay.last_stamped
    }

    /// Plays the folder again from its first image, from the same pool (the frames handed out
    /// stay valid). The ids and times start from 0 again, and so does the stamping
    /// ([`PngFolder::restamp_from`]).
    pub fn restart(&mut self) {
        self.replay.restart();
    }

    /// Stamps the frames read from here on onto another timeline: the next frame read gets id
    /// `first_id` and time `first_ns`, and every frame after it keeps the spacing from it.
    pub fn restamp_from(&mut self, first_id: u64, first_ns: u64) {
        self.replay.restamp_from(first_id, first_ns);
    }

    /// Moves the frames read from here on in time only, their ids keeping the offset they have
    /// (as [`crate::Replay::retime_from`]).
    pub fn retime_from(&mut self, first_ns: u64) {
        self.replay.retime_from(first_ns);
    }

    /// The next image as a frame, or `None` after the last one. An image whose buffer is not free
    /// (every buffer is held) is skipped and counted in [`PngFolder::dropped`].
    pub fn next_frame(&mut self) -> Result<Option<FrameLease<FrameMetadata>>, RecordError> {
        let layouts = self.layouts;
        let files = &self.files;
        let format = self.replay.format;
        let row_bytes = self.row_bytes;
        let channels = self.channels;
        let scratch = &mut self.scratch;
        self.replay.next_frame(
            files.len(),
            |_| Ok(layouts),
            |idx, lease| decode_into(&files[idx], format, row_bytes, channels, scratch, lease),
        )
    }
}

/// Decodes the image at `path` into `lease`'s buffer.
fn decode_into(
    path: &Path,
    format: MediaFormat,
    row_bytes: usize,
    channels: usize,
    scratch: &mut Vec<u8>,
    lease: &mut FrameLease<FrameMetadata>,
) -> Result<(), RecordError> {
    let (mut reader, decoded) = reader(path)?;
    let (width, height) = (format.resolution.width.get(), format.resolution.height.get());
    if (decoded.width, decoded.height) != (width, height) {
        return Err(image_error(
            path,
            format!(
                "{}x{}, the folder's frames are {width}x{height}",
                decoded.width, decoded.height
            ),
        ));
    }
    if channels == 1 && decoded.channels > 2 {
        return Err(image_error(
            path,
            "a colour image, the folder's frames are grey",
        ));
    }
    let mut write = lease
        .write()
        .ok_or_else(|| RecordError::Frame("a new frame is shared".into()))?;
    let frame = &mut write.bytes()[..row_bytes * height as usize];
    if decoded.channels == channels {
        reader.next_frame(frame).map_err(|e| image_error(path, e))?;
        return Ok(());
    }
    let len = reader
        .output_buffer_size()
        .ok_or_else(|| image_error(path, "too large"))?;
    if scratch.len() < len {
        scratch.resize(len, 0);
    }
    let info = reader
        .next_frame(&mut scratch[..len])
        .map_err(|e| image_error(path, e))?;
    let from = decoded.channels;
    for (row, out) in scratch[..len]
        .chunks_exact(info.line_size)
        .zip(frame.chunks_exact_mut(row_bytes))
    {
        for (px, out) in row.chunks_exact(from).zip(out.chunks_exact_mut(channels)) {
            match (from, channels) {
                // Grey with alpha: the grey.
                (2, 1) => out[0] = px[0],
                // Grey, with or without alpha, spread to three channels.
                (1 | 2, _) => out.fill(px[0]),
                // RGBA: the colour.
                _ => out.copy_from_slice(&px[..3]),
            }
        }
    }
    Ok(())
}
