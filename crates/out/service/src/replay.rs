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
//! Frames come out of the replay's own pool, memfd buffers the camera's socket shares with its
//! readers, and a frame whose buffer is not free when it is read
//! (readers and the ring hold every buffer) is skipped, as a camera's would be.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::Duration;

use styx_controls::{FrameMetadata, Update};
use styx_frame::{BufferMemory, FdMemory, FrameLease};
use styx_record::Replay;
use styx_select::{Capture, CaptureError, Status};

/// The read buffer for a recording, as `Replay::open` makes it.
const READ_BUFFER: usize = 1 << 20;
/// The spacing a repeat takes after a recording of one frame: 30 frames a second.
const ONE_FRAME_SPACING_NS: u64 = 33_333_333;

/// A recording read as a camera.
pub(crate) struct ReplayCapture {
    path: PathBuf,
    repeat: bool,
    replay: Replay<BufReader<File>>,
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
    /// Opens the recording at `path`; its first frame is due now.
    pub(crate) fn open(path: &Path, repeat: bool) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| describe(path, &e))?;
        let mut replay = Replay::with_memory(BufReader::with_capacity(READ_BUFFER, file), memfd)
            .map_err(|e| describe(path, &e))?;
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
                    let file = File::open(&self.path)
                        .map_err(|e| CaptureError::Failed(describe(&self.path, &e)))?;
                    self.replay
                        .restart(BufReader::with_capacity(READ_BUFFER, file))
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
