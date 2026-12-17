//! Shared directory scan, pool setup, and restamping state for image-folder replayers.

use std::io;
use std::path::{Path, PathBuf};

use styx_controls::FrameMetadata;
use styx_format::MediaFormat;
use styx_frame::{
    AcquireError, BufferMemory, BufferSize, FrameEntry, FrameLease, FramePool, HostMemory, Layouts,
};

use crate::error::RecordError;
use crate::replay::{LOOKAHEAD_FRAMES, REPLAY_BUFFERS, Restamp};

/// Shared playback cursor, pool, and restamping state for [`crate::JpegFolder`] and
/// [`crate::PngFolder`].
#[derive(Debug)]
pub(crate) struct FolderReplay {
    pub folder: PathBuf,
    pub next: usize,
    pub format: MediaFormat,
    pub interval_ns: u64,
    pub pool: FramePool<FrameMetadata>,
    pub read: u64,
    pub delivered: u64,
    pub dropped: u64,
    pub last_stamped: Option<u64>,
    pub restamp: Restamp,
}

impl FolderReplay {
    pub(crate) fn new(
        folder: PathBuf,
        format: MediaFormat,
        interval_ns: u64,
        pool: FramePool<FrameMetadata>,
    ) -> Self {
        Self {
            folder,
            next: 0,
            format,
            interval_ns,
            pool,
            read: 0,
            delivered: 0,
            dropped: 0,
            last_stamped: None,
            restamp: Restamp::Recorded,
        }
    }

    pub(crate) fn restart(&mut self) {
        self.next = 0;
        self.read = 0;
        self.restamp = Restamp::Recorded;
    }

    pub(crate) fn restamp_from(&mut self, first_id: u64, first_ns: u64) {
        self.restamp = Restamp::From {
            id: first_id,
            ns: first_ns,
        };
    }

    pub(crate) fn retime_from(&mut self, first_ns: u64) {
        self.restamp.retime(first_ns);
    }

    pub(crate) fn next_frame(
        &mut self,
        count: usize,
        mut layout_at: impl FnMut(usize) -> Result<Layouts, RecordError>,
        mut write_at: impl FnMut(usize, &mut FrameLease<FrameMetadata>) -> Result<(), RecordError>,
    ) -> Result<Option<FrameLease<FrameMetadata>>, RecordError> {
        while self.next < count {
            let idx = self.next;
            self.next += 1;
            let n = self.read;
            self.read += 1;
            let layouts = layout_at(idx)?;
            let mut entry = FrameEntry::new(n, n * self.interval_ns, self.format, layouts);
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
            write_at(idx, &mut lease)?;
            *lease
                .meta_mut()
                .ok_or_else(|| RecordError::Frame("a new frame's metadata is shared".into()))? =
                meta;
            self.delivered += 1;
            return Ok(Some(lease));
        }
        Ok(None)
    }
}

/// A failure, naming the file.
pub(crate) fn image_error(path: &Path, what: impl std::fmt::Display) -> RecordError {
    RecordError::Frame(format!("{}: {what}", path.display()))
}

pub(crate) fn interval_ns(frame_rate_milli: u32) -> Result<u64, RecordError> {
    if frame_rate_milli == 0 {
        return Err(RecordError::Frame("a frame rate of 0".to_string()));
    }
    Ok(1_000_000_000_000 / u64::from(frame_rate_milli))
}

pub(crate) fn collect_images(
    folder: &Path,
    matches: fn(&Path) -> bool,
    empty_msg: &str,
) -> Result<Vec<PathBuf>, RecordError> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(folder)
        .map_err(|e| image_error(folder, e))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| matches(p))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(image_error(folder, empty_msg));
    }
    Ok(files)
}

pub(crate) fn make_pool(
    span: usize,
    make: &mut dyn FnMut(usize) -> io::Result<Box<dyn BufferMemory>>,
) -> Result<FramePool<FrameMetadata>, RecordError> {
    let size = BufferSize::new(span, 0);
    let len = size.allocation().ok_or(RecordError::TooLarge("image"))?;
    let memories = (0..REPLAY_BUFFERS + LOOKAHEAD_FRAMES)
        .map(|_| make(len))
        .collect::<io::Result<Vec<_>>>()?;
    FramePool::new(size, memories).map_err(|e| RecordError::Frame(e.to_string()))
}

pub(crate) fn heap_memory(len: usize) -> io::Result<Box<dyn BufferMemory>> {
    Ok(Box::new(HostMemory::new(len)))
}
