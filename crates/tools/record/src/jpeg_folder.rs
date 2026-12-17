//! A folder of JPEG images replayed as an MJPEG camera: each image's bytes are one `MJPG` frame,
//! as a USB camera in its MJPEG mode hands them out. Nothing is decoded.
//!
//! The images (`.jpg` or `.jpeg`, any case) are read in file-name order. The first image's size
//! (from its frame header) is the frames' size; a later image of another size is refused by name
//! when the folder is opened. Each frame is one plane of the image's own bytes, as the V4L2
//! backend lays out a compressed frame, in a buffer as large as the largest image.
//!
//! The images are read into memory once, when the folder is opened (at most
//! [`JPEG_FOLDER_MAX_BYTES`] in all), and each frame is one copy of an image's bytes into a frame
//! buffer: the replay's stand-in for a camera's transfer into the buffer. Reading a frame opens
//! no file and allocates nothing.
//!
//! Frame `n` (counted from 0 in each play) has id `n` and time `n` frame intervals from 0, at the
//! rate the caller gives; [`JpegFolder::restamp_from`] moves both, as [`crate::PngFolder`] does.
//! The frames carry no metadata.

use std::io;
use std::path::Path;

use styx_controls::FrameMetadata;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{BufferMemory, FrameLease, FramePool, Layouts, PlaneLayout};

use crate::error::RecordError;
use crate::folder::{FolderReplay, collect_images, heap_memory, image_error, interval_ns, make_pool};

/// The most image bytes a folder may hold in all: they are kept in memory.
pub const JPEG_FOLDER_MAX_BYTES: usize = 256 << 20;

/// Frames of a folder of JPEG images, in file-name order (see the module docs).
#[derive(Debug)]
pub struct JpegFolder {
    replay: FolderReplay,
    images: Vec<Vec<u8>>,
}

/// Whether `path` names a JPEG image (`.jpg` or `.jpeg`, any case).
pub fn is_jpeg_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
}

/// Whether `folder` holds a JPEG image: then it is replayed as an MJPEG camera.
pub fn holds_jpeg(folder: &Path) -> bool {
    std::fs::read_dir(folder).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|entry| is_jpeg_file(&entry.path()))
    })
}

/// The width and height a JPEG's frame header (`SOFn`) gives, or why there is none.
pub fn jpeg_size(bytes: &[u8]) -> Result<(u32, u32), &'static str> {
    if bytes.get(..2) != Some(&[0xFF, 0xD8]) {
        return Err("not a JPEG (no start-of-image marker)");
    }
    let mut at = 2;
    loop {
        // Fill bytes (0xFF) may come before a marker.
        while bytes.get(at) == Some(&0xFF) && bytes.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        let (Some(&0xFF), Some(&marker)) = (bytes.get(at), bytes.get(at + 1)) else {
            return Err("a JPEG marker expected");
        };
        at += 2;
        match marker {
            // Markers with no length: TEM, RSTn.
            0x01 | 0xD0..=0xD7 => continue,
            0xD9 | 0xDA => return Err("no frame header before the image data"),
            _ => {}
        }
        let len = match bytes.get(at..at + 2) {
            Some(&[hi, lo]) => usize::from(u16::from_be_bytes([hi, lo])),
            _ => return Err("a JPEG segment cut short"),
        };
        if len < 2 {
            return Err("a JPEG segment of no length");
        }
        // SOF0..SOF15, but DHT (C4), JPG (C8) and DAC (CC) share the range.
        if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            return match bytes.get(at + 3..at + 7) {
                Some(&[h1, h0, w1, w0]) => {
                    let (h, w) = (u16::from_be_bytes([h1, h0]), u16::from_be_bytes([w1, w0]));
                    if w == 0 || h == 0 {
                        Err("a JPEG frame header of no size")
                    } else {
                        Ok((u32::from(w), u32::from(h)))
                    }
                }
                _ => Err("a JPEG frame header cut short"),
            };
        }
        at += len;
    }
}

impl JpegFolder {
    /// The JPEG images in `folder`, at `frame_rate_milli` thousandths of a frame a second, in heap
    /// buffers.
    pub fn open(folder: impl AsRef<Path>, frame_rate_milli: u32) -> Result<Self, RecordError> {
        Self::with_memory(folder, frame_rate_milli, heap_memory)
    }

    /// As [`JpegFolder::open`], its buffers made by `make`, called once per buffer with the bytes
    /// each must hold at least (as [`crate::Replay::with_memory`]).
    pub fn with_memory(
        folder: impl AsRef<Path>,
        frame_rate_milli: u32,
        mut make: impl FnMut(usize) -> io::Result<Box<dyn BufferMemory>>,
    ) -> Result<Self, RecordError> {
        let folder = folder.as_ref();
        let interval_ns = interval_ns(frame_rate_milli)?;
        let files = collect_images(folder, is_jpeg_file, "no JPEG images")?;
        let mut images = Vec::with_capacity(files.len());
        let mut total = 0usize;
        let mut size = None;
        for path in &files {
            let bytes = std::fs::read(path).map_err(|e| image_error(path, e))?;
            total = total.saturating_add(bytes.len());
            if total > JPEG_FOLDER_MAX_BYTES {
                return Err(image_error(
                    folder,
                    format!("more than {JPEG_FOLDER_MAX_BYTES} bytes of images"),
                ));
            }
            let got = jpeg_size(&bytes).map_err(|why| image_error(path, why))?;
            match size {
                None => size = Some(got),
                Some(first) if first != got => {
                    return Err(image_error(
                        path,
                        format!(
                            "{}x{}, the folder's frames are {}x{}",
                            got.0, got.1, first.0, first.1
                        ),
                    ));
                }
                Some(_) => {}
            }
            images.push(bytes);
        }
        let (width, height) = size.expect("one image at least");
        let resolution = Resolution::new(width, height)
            .ok_or_else(|| image_error(&files[0], "an empty image"))?;
        let format = MediaFormat::with_defaults(FourCc::MJPG, resolution);
        let largest = images.iter().map(Vec::len).max().unwrap_or(0);
        let pool = make_pool(largest, &mut make)?;
        Ok(Self {
            replay: FolderReplay::new(folder.to_path_buf(), format, interval_ns, pool),
            images,
        })
    }

    /// The frames' format: `MJPG`, the first image's size.
    pub fn format(&self) -> MediaFormat {
        self.replay.format
    }

    /// The folder.
    pub fn folder(&self) -> &Path {
        &self.replay.folder
    }

    /// The images, one frame each.
    pub fn images(&self) -> usize {
        self.images.len()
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

    /// The id the last image read was given, handed out or skipped.
    pub fn last_stamped(&self) -> Option<u64> {
        self.replay.last_stamped
    }

    /// Plays the folder again from its first image (as [`crate::PngFolder::restart`]).
    pub fn restart(&mut self) {
        self.replay.restart();
    }

    /// Stamps the frames read from here on onto another timeline (as
    /// [`crate::PngFolder::restamp_from`]).
    pub fn restamp_from(&mut self, first_id: u64, first_ns: u64) {
        self.replay.restamp_from(first_id, first_ns);
    }

    /// Moves the frames read from here on in time only (as [`crate::PngFolder::retime_from`]).
    pub fn retime_from(&mut self, first_ns: u64) {
        self.replay.retime_from(first_ns);
    }

    /// The next image as a frame, or `None` after the last one. An image whose buffer is not free
    /// (every buffer is held) is skipped and counted in [`JpegFolder::dropped`].
    pub fn next_frame(&mut self) -> Result<Option<FrameLease<FrameMetadata>>, RecordError> {
        let images = &self.images;
        self.replay.next_frame(
            images.len(),
            |idx| {
                let len = images[idx].len();
                Layouts::new(&[PlaneLayout::new(0, len, len)])
                    .ok_or_else(|| RecordError::Frame("one plane has no layout".into()))
            },
            |idx, lease| {
                let image = &images[idx];
                let mut write = lease
                    .write()
                    .ok_or_else(|| RecordError::Frame("a new frame is shared".into()))?;
                write.bytes()[..image.len()].copy_from_slice(image);
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::jpeg_size;

    /// SOI, an APP0 of 16 bytes, a DQT-sized filler, then SOF0 for 320x200.
    fn header(sof: u8) -> Vec<u8> {
        let mut b = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        b.extend_from_slice(&[0u8; 14]);
        b.extend_from_slice(&[0xFF, 0xFF, sof, 0x00, 0x11, 8, 0x00, 200, 0x01, 0x40, 3]);
        b.extend_from_slice(&[0u8; 9]);
        b
    }

    #[test]
    fn a_frame_header_gives_the_size() {
        assert_eq!(jpeg_size(&header(0xC0)), Ok((320, 200)));
        assert_eq!(jpeg_size(&header(0xC2)), Ok((320, 200)));
    }

    #[test]
    fn a_table_in_the_sof_range_is_not_a_frame_header() {
        // A DHT where a SOF could be: skipped by its length, then no frame header.
        let mut b = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x04, 0, 0, 0xFF, 0xD9];
        assert!(jpeg_size(&b).is_err());
        b.truncate(1);
        assert!(jpeg_size(&b).is_err());
        assert!(jpeg_size(b"not a jpeg").is_err());
    }
}
