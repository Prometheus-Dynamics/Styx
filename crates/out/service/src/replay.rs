//! A recording served as a camera (`[camera.<id>] replay`): its frames handed to the worker as a
//! capture's, paced to their recorded spacing.
//!
//! The frames are restamped as they are read (`Replay::restamp_from`): the first one gets id 0 and
//! the time the replay opened, on `CLOCK_MONOTONIC` (the readers' clock), and every later one keeps
//! its recorded spacing from it. A frame is handed out when its time comes, not before: a wait
//! shorter than the frame's due time returns nothing and keeps the frame for the next wait. With
//! `replay_repeat` the recording is read again from its start at its end, from the same pool (so
//! the camera's publisher carries on), its first frame one recorded interval after the last one
//! and its ids carrying on. Without it the end of the recording ends the capture
//! ([`ReplayCapture::finished`]), which the worker takes as a stop.
//!
//! A folder (with the `replay-png` feature) is a folder of PNG images (`styx_record::PngFolder`),
//! one frame each in file-name order at the camera's `fps_milli` (30 a second without it), decoded
//! at the source straight into the frame buffers. Without the feature a folder is refused by name.
//!
//! Frames come out of the replay's own pool, memfd buffers the camera's socket shares with its
//! readers, and a frame whose buffer is not free when it is read
//! (readers and the ring hold every buffer) is skipped, as a camera's would be.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;

use styx_controls::{FrameMetadata, Update};
use styx_frame::{BufferMemory, FdMemory, FrameLease};
use styx_record::{RecordError, Replay};
use styx_select::{Capture, CaptureError, Status};

/// The read buffer for a recording, as `Replay::open` makes it.
const READ_BUFFER: usize = 1 << 20;
/// The spacing a repeat takes after a recording of one frame: 30 frames a second.
const ONE_FRAME_SPACING_NS: u64 = 33_333_333;

/// What a replay reads its frames from.
enum Frames {
    /// A `styxrec` recording. Both variants are boxed (made once, at the open): their states differ
    /// in size by hundreds of bytes.
    Recording(Box<Replay<BufReader<File>>>),
    /// A folder of PNG images.
    #[cfg(feature = "replay-png")]
    Png(Box<styx_record::PngFolder>),
}

impl Frames {
    /// Opens `path`: a folder of PNG images at `fps_milli`, or a recording.
    fn open(path: &Path, fps_milli: u32) -> Result<Self, String> {
        if path.is_dir() {
            #[cfg(feature = "replay-png")]
            return styx_record::PngFolder::with_memory(path, fps_milli, memfd)
                .map(|folder| Frames::Png(Box::new(folder)))
                .map_err(|e| describe(path, &e));
            #[cfg(not(feature = "replay-png"))]
            {
                let _ = fps_milli;
                return Err(describe(
                    path,
                    &"a folder of images needs a styx-service built with `replay-png`",
                ));
            }
        }
        let file = File::open(path).map_err(|e| describe(path, &e))?;
        Replay::with_memory(BufReader::with_capacity(READ_BUFFER, file), memfd)
            .map(|replay| Frames::Recording(Box::new(replay)))
            .map_err(|e| describe(path, &e))
    }

    fn next_frame(&mut self) -> Result<Option<FrameLease<FrameMetadata>>, RecordError> {
        match self {
            Frames::Recording(replay) => replay.next_frame(),
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => folder.next_frame(),
        }
    }

    /// Reads from the start again, from the same pool.
    fn restart(&mut self, path: &Path) -> Result<(), RecordError> {
        match self {
            Frames::Recording(replay) => {
                let file = File::open(path)?;
                replay.restart(BufReader::with_capacity(READ_BUFFER, file))
            }
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => {
                folder.restart();
                Ok(())
            }
        }
    }

    fn restamp_from(&mut self, id: u64, ns: u64) {
        match self {
            Frames::Recording(replay) => replay.restamp_from(id, ns),
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => folder.restamp_from(id, ns),
        }
    }
}

/// A recording, or a folder of images, read as a camera.
pub(crate) struct ReplayCapture {
    path: PathBuf,
    repeat: bool,
    replay: Frames,
    /// The next frame, read and restamped, waiting for its time.
    pending: Option<FrameLease<FrameMetadata>>,
    /// The last frame read: its id and time, as restamped.
    last: Option<(u64, u64)>,
    /// The time between the last two frames read, for the gap a repeat leaves.
    spacing_ns: u64,
    /// The recording ended and does not repeat.
    finished: bool,
    stopped: bool,
}

impl ReplayCapture {
    /// Opens the recording or folder at `path` (a folder's images at `fps_milli`); its first
    /// frame is due now.
    pub(crate) fn open(path: &Path, repeat: bool, fps_milli: u32) -> Result<Self, String> {
        let mut replay = Frames::open(path, fps_milli)?;
        replay.restamp_from(0, styx_socket::clock_ns());
        Ok(Self {
            path: path.to_path_buf(),
            repeat,
            replay,
            pending: None,
            last: None,
            spacing_ns: ONE_FRAME_SPACING_NS,
            finished: false,
            stopped: false,
        })
    }

    /// The recording ended and does not repeat: the camera is done, not failed.
    pub(crate) fn finished(&self) -> bool {
        self.finished
    }

    /// The next frame of the recording, read again from its start at its end when it repeats.
    /// `None` at an end that does not repeat, or when a repeat finds no frame at all.
    fn read(&mut self) -> Result<Option<FrameLease<FrameMetadata>>, CaptureError> {
        let mut restarted = false;
        loop {
            let read = self
                .replay
                .next_frame()
                .map_err(|e| CaptureError::Failed(describe(&self.path, &e)))?;
            match read {
                Some(lease) => {
                    let ns = lease.timestamp_ns();
                    if let Some((_, previous)) = self.last
                        && ns > previous
                    {
                        self.spacing_ns = ns - previous;
                    }
                    self.last = Some((lease.id(), ns));
                    return Ok(Some(lease));
                }
                None if self.repeat && !restarted => {
                    let Some((id, ns)) = self.last else {
                        return Ok(None);
                    };
                    self.replay
                        .restart(&self.path)
                        .map_err(|e| CaptureError::Failed(describe(&self.path, &e)))?;
                    self.replay
                        .restamp_from(id.saturating_add(1), ns.saturating_add(self.spacing_ns));
                    restarted = true;
                }
                None => return Ok(None),
            }
        }
    }
}

/// A buffer readers in other processes map: the camera's socket publishes from the replay's pool.
fn memfd(len: usize) -> std::io::Result<Box<dyn BufferMemory>> {
    let fd = shm_ring::sealed_memfd(len).map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(Box::new(FdMemory::memfd(fd, len, true)?))
}

/// A recording's error, naming the file.
fn describe(path: &Path, error: &dyn std::fmt::Display) -> String {
    format!("replay {}: {error}", path.display())
}

impl Capture for ReplayCapture {
    fn next_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<FrameLease<FrameMetadata>>, CaptureError> {
        if self.stopped || self.finished {
            return Err(CaptureError::Stopped);
        }
        if self.pending.is_none() {
            match self.read()? {
                Some(lease) => self.pending = Some(lease),
                None => {
                    self.finished = true;
                    return Err(CaptureError::Stopped);
                }
            }
        }
        let due = self.pending.as_ref().map_or(0, FrameLease::timestamp_ns);
        let now = styx_socket::clock_ns();
        if due > now {
            let wait = Duration::from_nanos(due - now);
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(None);
            }
            std::thread::sleep(wait);
        }
        Ok(self.pending.take())
    }

    fn set_controls(&mut self, _updates: &[Update]) -> Result<(), CaptureError> {
        Err(CaptureError::Unsupported(
            "controls on a replayed recording",
        ))
    }

    fn status(&self) -> Status {
        if self.stopped {
            Status::Stopped
        } else {
            Status::Streaming
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.pending = None;
    }
}
