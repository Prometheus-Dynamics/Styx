//! A recording across format changes: one `styxrec` file per stretch of one format.
//!
//! A `styxrec` header names the stream's format and the payload every frame fits in, so one file
//! never holds two modes. A camera service that switches mode at run time ends its frame socket
//! as reconfigured (`styx_socket::StreamEnd::Reconfigured`) and goes on in the new format on the
//! same socket path. [`Segments`] follows it: the segment open is finished at its last whole frame
//! ([`Segments::cut`], or on its own when a frame of another format or a larger span comes), and
//! the next frame opens the next file, `<prefix>.<n>.styxrec`, with that frame's format in its
//! header.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use styx_controls::FrameMetadata;
use styx_format::MediaFormat;
use styx_frame::{FrameEntry, FrameLease};

use crate::error::RecordError;
use crate::format::RecordingHeader;
use crate::recorder::Recorder;

/// What every segment's header carries besides its format and payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSource {
    pub device: String,
    pub keys: Vec<String>,
    pub backend: String,
}

/// One segment being written: its recorder, format and payload.
#[derive(Debug)]
struct Open {
    recorder: Recorder<BufWriter<File>>,
    format: MediaFormat,
    payload: u64,
}

/// Writes a recording as segments, one per format. See the module.
#[derive(Debug)]
pub struct Segments {
    prefix: PathBuf,
    source: SegmentSource,
    open: Option<Open>,
    paths: Vec<PathBuf>,
}

impl Segments {
    /// Segments named `<prefix>.<n>.styxrec`, from `n = 0`. Nothing is written before the first
    /// frame.
    pub fn new(prefix: impl Into<PathBuf>, source: SegmentSource) -> Self {
        Self {
            prefix: prefix.into(),
            source,
            open: None,
            paths: Vec::new(),
        }
    }

    /// The segments made so far, the open one last.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Records a frame from its lease (see [`Recorder::record`]).
    pub fn record(&mut self, lease: &FrameLease<FrameMetadata>) -> Result<(), RecordError> {
        self.open_for(lease.entry())?;
        match self.open.as_mut() {
            Some(open) => open.recorder.record(lease),
            None => Err(RecordError::Frame("no segment open".into())),
        }
    }

    /// Records a frame from its parts (see [`Recorder::record_frame`]).
    pub fn record_frame(
        &mut self,
        entry: &FrameEntry,
        meta: &FrameMetadata,
        data: &[u8],
    ) -> Result<(), RecordError> {
        self.open_for(entry)?;
        match self.open.as_mut() {
            Some(open) => open.recorder.record_frame(entry, meta, data),
            None => Err(RecordError::Frame("no segment open".into())),
        }
    }

    /// Finishes the open segment at its last whole frame: the stream it was recording ended
    /// (a reconfigured end, or any other). The next frame opens a new one. Returns the finished
    /// segment's path, `None` when none was open.
    pub fn cut(&mut self) -> Result<Option<&Path>, RecordError> {
        let Some(open) = self.open.take() else {
            return Ok(None);
        };
        open.recorder.finish()?;
        Ok(self.paths.last().map(PathBuf::as_path))
    }

    /// Finishes the open segment and returns every segment's path.
    pub fn finish(mut self) -> Result<Vec<PathBuf>, RecordError> {
        self.cut()?;
        Ok(self.paths)
    }

    /// Makes sure a segment fits `entry`: one of its format and with room for its span. Another
    /// format, or a span past the payload, finishes the open segment and opens the next.
    fn open_for(&mut self, entry: &FrameEntry) -> Result<(), RecordError> {
        let span = entry
            .layouts
            .span()
            .ok_or_else(|| RecordError::Frame("plane layout overflows".into()))?
            as u64;
        if let Some(open) = &self.open
            && open.format == entry.format
            && span <= open.payload
        {
            return Ok(());
        }
        self.cut()?;
        let path = PathBuf::from(format!(
            "{}.{}.styxrec",
            self.prefix.display(),
            self.paths.len()
        ));
        let header = RecordingHeader {
            device: self.source.device.clone(),
            keys: self.source.keys.clone(),
            backend: self.source.backend.clone(),
            format: entry.format,
            interval: None,
            payload: span.max(1),
        };
        let recorder = Recorder::create(&path, &header)?;
        self.paths.push(path);
        self.open = Some(Open {
            recorder,
            format: entry.format,
            payload: header.payload,
        });
        Ok(())
    }
}
