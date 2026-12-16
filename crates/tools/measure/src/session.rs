//! One reader of a camera's frame socket: connects, takes frames, decodes their metadata, runs
//! the optional ISP, and keeps the counts. [`Session::run`] is the read loop.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use styx_controls::{FrameMetadata, Hop, MadeBy};
use styx_socket::{
    Carried, Frame, Next, ProducerState, ReadError, Reader, ReaderStats, SocketError, Start,
    StreamEnd,
};

use crate::clock::monotonic_ns;
use crate::decode::{DecodeError, DecodeRunner};
use crate::isp::{IspError, IspRunner};
use crate::stats::FrameStats;

/// How long the loop waits for a frame before it asks the socket again.
const POLL: Duration = Duration::from_millis(50);

/// Why a session ended or failed.
#[derive(Debug)]
pub enum SessionError {
    /// The frame socket could not be reached.
    Connect { socket: PathBuf, error: io::Error },
    /// The handshake or the buffer table failed; the socket's own error, typed (a layout or a
    /// version refusal names its values).
    Handshake(SocketError),
    /// The producer cut this reader off, or replaced its pool.
    Read(ReadError),
    /// The wait for frames failed.
    Wait(io::Error),
    /// The soft ISP failed to set up (a frame is not processed).
    Isp(IspError),
    /// The decoder failed to set up (the frames are not JPEG, or no such decoder).
    Decode(DecodeError),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Connect { socket, error } => {
                write!(f, "connect {}: {error}", socket.display())
            }
            SessionError::Handshake(e) => write!(f, "handshake: {e}"),
            SessionError::Read(e) => write!(f, "{e}"),
            SessionError::Wait(e) => write!(f, "waiting for frames: {e}"),
            SessionError::Isp(e) => write!(f, "{e}"),
            SessionError::Decode(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Why [`Session::run`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The frame count asked for was reached.
    Frames,
    /// The time asked for ran out.
    Time,
    /// No frame came for [`Session::IDLE`]: the camera stopped or left.
    Idle,
}

/// A reader of one camera's frames, with its measurements.
#[derive(Debug)]
pub struct Session {
    socket: PathBuf,
    reader: Reader,
    pub stats: FrameStats,
    pub metadata: Option<FrameMetadata>,
    /// Frames this reader keeps and never gives back (`--hold N`): the first N it reads. The room is
    /// taken once by [`Session::hold_first`]. For checking the producer's reserve rule from outside.
    held: Vec<Frame>,
    /// The newest frames this reader keeps (`--keep N`): each new frame is kept and the oldest past
    /// `keep` is let go, so between frames it holds `keep`, and `keep + 1` while it takes the next. Zero: none kept past the step.
    kept: VecDeque<Frame>,
    keep: usize,
    /// After this many frames read (all of them kept), the reader stops reading and stays attached
    /// (`--stall-after N`): a stalled reader, for the reserve rule. It still sees its own cut-off.
    stall_after: Option<usize>,
    isp: Option<IspRunner>,
    /// The MJPEG decoder run on each frame (`--decode`), when asked.
    decode: Option<DecodeRunner>,
    /// The region whose mean each traced frame records (`--roi`), when asked.
    roi: Option<Roi>,
    /// The ring's frame counts when the session started, so the report can show this run only.
    reader_start: ReaderStats,
    /// Producer stall edges seen: the camera retried, and came back. Each is printed when seen.
    pub stalls: u64,
    /// Producer resume edges seen (the camera running again after a stall this reader was told of).
    pub resumes: u64,
    /// Resumes that were a device rebind (the same stall may end `Lost`), each a discontinuity of
    /// the sequence.
    pub lost_resumes: u64,
    /// When the stall in force began (the monotonic time its edge was seen), while one is.
    stall_started: Option<u64>,
    /// The time the camera spent stalled, summed over the stalls seen, in ns.
    pub stall_ns_total: u64,
}

impl Session {
    /// How long without a frame before the loop stops.
    pub const IDLE: Duration = Duration::from_secs(30);

    /// Connects to the camera's frame socket at `socket` and takes the producer's handshake.
    pub fn connect(socket: &Path, isp: Option<IspRunner>) -> Result<Self, SessionError> {
        Self::connect_with(socket, isp, Start::default())
    }

    /// As [`Session::connect`], with the reader's start chosen: the newest kept frame at once,
    /// or only frames published after the attach.
    pub fn connect_with(
        socket: &Path,
        isp: Option<IspRunner>,
        start: Start,
    ) -> Result<Self, SessionError> {
        let stream = UnixStream::connect(socket).map_err(|error| SessionError::Connect {
            socket: socket.to_path_buf(),
            error,
        })?;
        let reader = Reader::connect_with(stream, start).map_err(SessionError::Handshake)?;
        let reader_start = reader.stats();
        Ok(Self {
            socket: socket.to_path_buf(),
            reader,
            stats: FrameStats::new(),
            held: Vec::new(),
            kept: VecDeque::new(),
            keep: 0,
            stall_after: None,
            metadata: None,
            isp,
            decode: None,
            roi: None,
            reader_start,
            stalls: 0,
            resumes: 0,
            lost_resumes: 0,
            stall_started: None,
            stall_ns_total: 0,
        })
    }

    /// Keeps the first `frames` frames read and never releases them while the session lives.
    pub fn hold_first(&mut self, frames: usize) {
        self.held = Vec::with_capacity(frames);
    }

    /// Keeps the newest `frames` frames: on each frame read the oldest past `frames` is let go.
    pub fn keep_newest(&mut self, frames: usize) {
        self.keep = frames;
        self.kept = VecDeque::with_capacity(frames + 1);
    }

    /// Reads `frames` frames, keeps them all, then stops reading and stays attached until the run
    /// ends or the producer cuts this reader off.
    pub fn stall_after(&mut self, frames: usize) {
        self.stall_after = Some(frames);
        self.hold_first(frames);
    }

    /// Frames this reader holds now, by [`Session::hold_first`] or [`Session::keep_newest`].
    pub fn held(&self) -> usize {
        self.held.len() + self.kept.len()
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The reader's counts for this session (the ring's skips and holds).
    pub fn reader_stats(&self) -> ReaderStats {
        self.reader.stats()
    }

    /// The reader's counts when the session started.
    pub fn reader_start(&self) -> ReaderStats {
        self.reader_start
    }

    /// Records the mean byte of `roi` in plane 0 on each traced frame (`--roi`).
    pub fn trace_roi(&mut self, roi: Roi) {
        self.roi = Some(roi);
    }

    /// Decodes every frame read as MJPEG with `runner` (`--decode`).
    pub fn decode_with(&mut self, runner: DecodeRunner) {
        self.decode = Some(runner);
    }

    /// The decoder's counts, when one runs.
    pub fn decode_stats(&self) -> Option<crate::stats::IspStats> {
        self.decode.as_ref().map(DecodeRunner::stats)
    }

    /// The ISP's counts, when one runs.
    pub fn isp_stats(&self) -> Option<crate::stats::IspStats> {
        self.isp.as_ref().map(|isp| isp.stats())
    }

    /// Takes frames until `done` says stop, the time runs out, or no frame comes for
    /// [`Self::IDLE`]. `done` sees the counts after each frame.
    pub fn run(
        &mut self,
        time: Option<Duration>,
        mut done: impl FnMut(&FrameStats) -> bool,
    ) -> Result<Stop, SessionError> {
        let started = monotonic_ns();
        let mut last_frame = started;
        loop {
            match self.reader.next_event().map_err(SessionError::Read)? {
                Next::Frame(frame) => {
                    last_frame = monotonic_ns();
                    self.handle(&frame)?;
                    if self.held.len() < self.held.capacity() {
                        self.held.push(frame);
                    } else if self.keep > 0 {
                        self.kept.push_back(frame);
                        if self.kept.len() > self.keep {
                            self.kept.pop_front();
                        }
                    }
                    if done(&self.stats) {
                        return Ok(Stop::Frames);
                    }
                    if self.stall_after.is_some_and(|n| self.held.len() >= n) {
                        return self.stalled(started, time);
                    }
                }
                Next::Stalled(state) => self.stall_edge(state),
                Next::Resumed { state } => self.resume_edge(state),
                Next::Idle => {
                    let now = monotonic_ns();
                    if let Some(limit) = time
                        && now.saturating_sub(started) >= limit.as_nanos() as u64
                    {
                        return Ok(Stop::Time);
                    }
                    if now.saturating_sub(last_frame) >= Self::IDLE.as_nanos() as u64 {
                        return Ok(Stop::Idle);
                    }
                    self.reader.wait(Some(POLL)).map_err(SessionError::Wait)?;
                }
            }
        }
    }

    /// The stalled reader's wait: it reads nothing more and holds its frames until the time runs
    /// out, or until the producer cuts it off (seen through the pool page, without a read).
    fn stalled(&mut self, started: u64, time: Option<Duration>) -> Result<Stop, SessionError> {
        // One line when the stall starts, so a caller can start another reader only once this one
        // holds its frames (the frames it holds are then older than any the other one reads).
        eprintln!(
            "reader stalled: holding {} frames (newest id {}), until the time runs out or a cut",
            self.held.len(),
            self.held.last().map_or(0, |frame| frame.lease().id())
        );
        loop {
            if self.reader.cut_reason() != 0 {
                return Err(SessionError::Read(ReadError::Ended(
                    StreamEnd::ConsumerFault,
                )));
            }
            let now = monotonic_ns();
            if let Some(limit) = time
                && now.saturating_sub(started) >= limit.as_nanos() as u64
            {
                return Ok(Stop::Time);
            }
            std::thread::sleep(POLL);
        }
    }

    /// A stall edge: the camera retries. Printed with the time it was seen and the time it began.
    fn stall_edge(&mut self, state: ProducerState) {
        self.stalls += 1;
        self.stall_started.get_or_insert_with(monotonic_ns);
        let (word, since) = match state {
            ProducerState::Retrying { since_ns } => ("retrying", since_ns),
            ProducerState::Held { since_ns } => ("held", since_ns),
            _ => ("stopped", 0),
        };
        eprintln!(
            "producer stalled: seen at {} ns, {word} since {since} ns (edge {})",
            monotonic_ns(),
            self.stalls
        );
    }

    /// A resume edge: the camera runs again. Printed with the time it was seen and its kind.
    fn resume_edge(&mut self, state: Carried) {
        self.resumes += 1;
        let now = monotonic_ns();
        let stalled_ns = self
            .stall_started
            .take()
            .map_or(0, |start| now.saturating_sub(start));
        self.stall_ns_total += stalled_ns;
        let lost = matches!(state, Carried::Lost);
        if lost {
            self.lost_resumes += 1;
        }
        // The frames after the stall are a new run of ids, or go on from the last one: either way the
        // stall is not a gap in them (see `FrameStats::across_stall`).
        self.stats.across_stall();
        eprintln!(
            "producer resumed: seen at {now} ns, {} (edge {}), stalled {} ms",
            if lost {
                "lost: rebound, a new sequence"
            } else {
                "kept: same driver instance"
            },
            self.resumes,
            stalled_ns as f64 / 1e6
        );
    }

    /// One frame in hand: its times and metadata are read, then the ISP runs on it. The frame
    /// goes back to the producer when `frame` drops at the end of the caller's step.
    fn handle(&mut self, frame: &Frame) -> Result<(), SessionError> {
        let now = monotonic_ns();
        let lease = frame.lease();
        // Version 1 and version 2 metadata both read; anything else is refused and counted.
        let meta = FrameMetadata::from_bytes(frame.user());
        let metadata_ok = meta.is_some();
        if let Some(meta) = meta {
            self.metadata = Some(meta);
        }
        self.stats
            .record(lease.id(), lease.timestamp_ns(), now, metadata_ok);
        if let Some(row) = self.stats.traced_last() {
            if let Some(meta) = &self.metadata
                && metadata_ok
            {
                row.sensor_ns = meta.hops.get(Hop::Sensor).unwrap_or(0);
                row.exposure_us = meta.exposure_us;
            }
            row.roi_mean_milli = self.roi.and_then(|roi| roi.mean_milli(lease));
        }
        self.stats
            .record_made_by(MadeBy::of(frame.user()), lease.timestamp_ns(), now);
        if let Some(isp) = self.isp.as_mut() {
            // A stage error is counted by the ISP; the frame is not processed and the run goes on.
            if let Err(e) = isp.process(lease)
                && matches!(e, IspError::Setup(_) | IspError::Pool(_))
            {
                return Err(SessionError::Isp(e));
            }
        }
        if let Some(decode) = self.decode.as_mut() {
            // A frame that does not decode is counted; the run goes on.
            if let Err(e) = decode.process(lease)
                && matches!(e, DecodeError::Setup(_) | DecodeError::Pool(_))
            {
                return Err(SessionError::Decode(e));
            }
        }
        Ok(())
    }
}

/// A region of a frame's plane 0, in bytes across and rows down (`--roi x,y,w,h`): for a raw
/// frame, a patch whose mean byte follows the light on it (a packed format's bytes are not its
/// pixels, but their mean still rises with the light).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roi {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl std::str::FromStr for Roi {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bad = || format!("--roi {text}: expected x,y,width,height (bytes across, rows down)");
        let mut parts = text.split(',').map(|p| p.trim().parse::<usize>());
        let mut next = || parts.next().and_then(Result::ok).ok_or_else(bad);
        let roi = Self {
            x: next()?,
            y: next()?,
            width: next()?,
            height: next()?,
        };
        if parts.next().is_some() || roi.width == 0 || roi.height == 0 {
            return Err(bad());
        }
        Ok(roi)
    }
}

impl Roi {
    /// The mean byte of the region in `lease`'s plane 0, in thousandths. `None` when the frame
    /// cannot be read by the CPU or the region is not inside the plane.
    pub fn mean_milli(&self, lease: &styx_frame::FrameLease<()>) -> Option<u64> {
        let read = lease.read()?;
        let plane = read.plane(0)?;
        let mut sum = 0u64;
        for row in self.y..self.y.checked_add(self.height)? {
            let bytes = plane.row_bytes(row, self.x.checked_add(self.width)?)?;
            sum += bytes[self.x..].iter().map(|&b| u64::from(b)).sum::<u64>();
        }
        let count = u64::try_from(self.width * self.height).ok()?;
        Some(sum * 1_000 / count)
    }
}
