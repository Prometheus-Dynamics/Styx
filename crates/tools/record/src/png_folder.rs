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
use styx_frame::{
    AcquireError, BufferMemory, BufferSize, FrameEntry, FrameLease, FramePool, Layouts,
    packed_layouts,
};

use crate::error::RecordError;
use crate::replay::{LOOKAHEAD_FRAMES, REPLAY_BUFFERS, Restamp};

/// The read buffer for one image file.
const READ_BUFFER: usize = 256 * 1024;

/// Frames of a folder of PNG images, in file-name order (see the module docs).
#[derive(Debug)]
pub struct PngFolder {
    folder: PathBuf,
    files: Vec<PathBuf>,
    next: usize,
    format: MediaFormat,
    layouts: Layouts,
    /// Bytes a frame row holds: width times the channels of the frame's form.
    row_bytes: usize,
    /// The frames' channels: 1 (`GREY`) or 3 (`RGB3`).
    channels: usize,
    interval_ns: u64,
    pool: FramePool<FrameMetadata>,
    /// An image's decoded rows, when its form is not the frame's.
    scratch: Vec<u8>,
    /// Frames read in this play, so the next one's id.
    read: u64,
    delivered: u64,
    dropped: u64,
    /// The id the last frame read was given (handed out or skipped), since the start.
    last_stamped: Option<u64>,
    restamp: Restamp,
}

/// What an image decodes to: its size, and its channels and the bytes of its rows.
struct Decoded {
    width: u32,
    height: u32,
    channels: usize,
}

/// A decoding failure, naming the file.
fn image_error(path: &Path, what: impl std::fmt::Display) -> RecordError {
    RecordError::Frame(format!("{}: {what}", path.display()))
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
        Self::with_memory(folder, frame_rate_milli, |len| {
            Ok(Box::new(styx_frame::HostMemory::new(len)))
        })
    }

    /// As [`PngFolder::open`], its buffers made by `make`, called once per buffer with the bytes
    /// each must hold at least (as [`crate::Replay::with_memory`]).
    pub fn with_memory(
        folder: impl AsRef<Path>,
        frame_rate_milli: u32,
        mut make: impl FnMut(usize) -> io::Result<Box<dyn BufferMemory>>,
    ) -> Result<Self, RecordError> {
        let folder = folder.as_ref();
        if frame_rate_milli == 0 {
            return Err(RecordError::Frame("a frame rate of 0".to_string()));
        }
        let mut files: Vec<PathBuf> = std::fs::read_dir(folder)
            .map_err(|e| image_error(folder, e))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("png"))
            })
            .collect();
        files.sort();
        let Some(first) = files.first() else {
            return Err(image_error(folder, "no PNG images"));
        };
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
        let size = BufferSize::new(span, 0);
        let len = size.allocation().ok_or(RecordError::TooLarge("image"))?;
        let memories = (0..REPLAY_BUFFERS + LOOKAHEAD_FRAMES)
            .map(|_| make(len))
            .collect::<io::Result<Vec<_>>>()?;
        let pool = FramePool::new(size, memories).map_err(|e| RecordError::Frame(e.to_string()))?;
        Ok(Self {
            folder: folder.to_path_buf(),
            files,
            next: 0,
            format,
            layouts,
            row_bytes: decoded.width as usize * channels,
            channels,
            interval_ns: 1_000_000_000_000 / u64::from(frame_rate_milli),
            pool,
            scratch: Vec::new(),
            read: 0,
            delivered: 0,
            dropped: 0,
            last_stamped: None,
            restamp: Restamp::Recorded,
        })
    }

    /// The frames' format: `GREY` or `RGB3`, the first image's size.
    pub fn format(&self) -> MediaFormat {
        self.format
    }

    /// The folder.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The images, one frame each.
    pub fn images(&self) -> usize {
        self.files.len()
    }

    /// The pool the frames come from.
    pub fn pool(&self) -> &FramePool<FrameMetadata> {
        &self.pool
    }

    /// Frames handed out, in every play.
    pub fn delivered(&self) -> u64 {
        self.delivered
    }

    /// Images skipped because every buffer was held, in every play.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The id the last image read was given, handed out or skipped (as
    /// [`crate::Replay::last_stamped`]).
    pub fn last_stamped(&self) -> Option<u64> {
        self.last_stamped
    }

    /// Plays the folder again from its first image, from the same pool (the frames handed out
    /// stay valid). The ids and times start from 0 again, and so does the stamping
    /// ([`PngFolder::restamp_from`]).
    pub fn restart(&mut self) {
        self.next = 0;
        self.read = 0;
        self.restamp = Restamp::Recorded;
    }

    /// Stamps the frames read from here on onto another timeline: the next frame read gets id
    /// `first_id` and time `first_ns`, and every frame after it keeps the spacing from it.
    pub fn restamp_from(&mut self, first_id: u64, first_ns: u64) {
        self.restamp = Restamp::From {
            id: first_id,
            ns: first_ns,
        };
    }

    /// Moves the frames read from here on in time only, their ids keeping the offset they have
    /// (as [`crate::Replay::retime_from`]).
    pub fn retime_from(&mut self, first_ns: u64) {
        self.restamp.retime(first_ns);
    }

    /// The next image as a frame, or `None` after the last one. An image whose buffer is not free
    /// (every buffer is held) is skipped and counted in [`PngFolder::dropped`].
    pub fn next_frame(&mut self) -> Result<Option<FrameLease<FrameMetadata>>, RecordError> {
        while let Some(path) = self.files.get(self.next).cloned() {
            self.next += 1;
            let n = self.read;
            self.read += 1;
            let mut entry = FrameEntry::new(n, n * self.interval_ns, self.format, self.layouts);
            let mut meta = FrameMetadata::default();
            self.restamp.apply(&mut entry, &mut meta);
            self.last_stamped = Some(entry.id);
            let mut lease = match self.pool.acquire(entry) {
                Ok(lease) => lease,
                Err(AcquireError::Exhausted) => {
                    self.dropped += 1;
                    continue;
                }
                Err(e) => return Err(RecordError::Frame(e.to_string())),
            };
            self.decode_into(&path, &mut lease)?;
            *lease
                .meta_mut()
                .ok_or_else(|| RecordError::Frame("a new frame's metadata is shared".into()))? =
                meta;
            self.delivered += 1;
            return Ok(Some(lease));
        }
        Ok(None)
    }

    /// Decodes the image at `path` into `lease`'s buffer.
    fn decode_into(
        &mut self,
        path: &Path,
        lease: &mut FrameLease<FrameMetadata>,
    ) -> Result<(), RecordError> {
        let (mut reader, decoded) = reader(path)?;
        let (width, height) = (
            self.format.resolution.width.get(),
            self.format.resolution.height.get(),
        );
        if (decoded.width, decoded.height) != (width, height) {
            return Err(image_error(
                path,
                format!(
                    "{}x{}, the folder's frames are {width}x{height}",
                    decoded.width, decoded.height
                ),
            ));
        }
        if self.channels == 1 && decoded.channels > 2 {
            return Err(image_error(
                path,
                "a colour image, the folder's frames are grey",
            ));
        }
        let mut write = lease
            .write()
            .ok_or_else(|| RecordError::Frame("a new frame is shared".into()))?;
        let frame = &mut write.bytes()[..self.row_bytes * height as usize];
        if decoded.channels == self.channels {
            reader.next_frame(frame).map_err(|e| image_error(path, e))?;
            return Ok(());
        }
        let len = reader
            .output_buffer_size()
            .ok_or_else(|| image_error(path, "too large"))?;
        if self.scratch.len() < len {
            self.scratch.resize(len, 0);
        }
        let info = reader
            .next_frame(&mut self.scratch[..len])
            .map_err(|e| image_error(path, e))?;
        let from = decoded.channels;
        for (row, out) in self.scratch[..len]
            .chunks_exact(info.line_size)
            .zip(frame.chunks_exact_mut(self.row_bytes))
        {
            for (px, out) in row
                .chunks_exact(from)
                .zip(out.chunks_exact_mut(self.channels))
            {
                match (from, self.channels) {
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
}
