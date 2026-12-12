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
//! Passes: every pass of a repeating replay has the same ids, moved by a whole number of passes.
//! Its ids per pass, `N`, are the folder's images, or a recording's ids from its first frame to its
//! last (gaps it has included), known when the first pass ends; the camera lists them as
//! `replay_frames`. Pass `k` starts at id `k·N` and its frames are `k·N + i`, `i` the frame's place
//! in the pass, so `id % N == 0` is the first frame of a pass: a consumer that must start over on
//! each pass (a map, a track) starts over there. A frame skipped in a pass (every buffer held)
//! leaves its id unused, and the next pass still starts on its multiple of `N`.
//!
//! A replay that falls behind (its camera thread paused past [`LATE_NS`] or two frame spacings)
//! does not catch up: the late frame comes out, and the frames after it are due from now on at
//! their recorded spacing, so a pause of any length costs one late frame, never a burst of every
//! frame due in it. Only their times move: their ids are kept, so a pause never moves a pass.
//!
//! A folder of JPEG images (`.jpg`, `.jpeg`) is an MJPEG camera (`styx_record::JpegFolder`): each
//! image's bytes are one `MJPG` frame, in file-name order at the camera's `fps_milli` (30 a second
//! without it), nothing decoded, as a USB camera in its MJPEG mode gives them. Any other folder
//! (with the `replay-png` feature) is a folder of PNG images (`styx_record::PngFolder`), one frame
//! each at the same rate, decoded at the source straight into the frame buffers. Without the
//! feature a folder of PNG images is refused by name.
//!
//! Frames come out of the replay's own pool, memfd buffers the camera's socket shares with its
//! readers, and a frame whose buffer is not free when it is read
//! (readers and the ring hold every buffer) is skipped, as a camera's would be.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use styx_controls::{FrameMetadata, Update};
use styx_format::MediaFormat;
use styx_frame::{BufferMemory, FdMemory, FrameLease};
use styx_record::{RecordError, Replay};
use styx_select::{Capture, CaptureError, ControlsInfo, RateReport, Status};

use crate::replay_device::{Device, Shared};

/// The read buffer for a recording, as `Replay::open` makes it.
const READ_BUFFER: usize = 1 << 20;
/// The spacing a repeat takes after a recording of one frame: 30 frames a second.
const ONE_FRAME_SPACING_NS: u64 = 33_333_333;
/// How late a frame may come out before the replay's timeline moves to now: past this, the camera
/// thread was paused (a slow reader, a mode switch, a stopped process), and the frames due in the
/// pause are not handed out back to back to catch up. Two frame spacings, at least this.
const LATE_NS: u64 = 50_000_000;

/// The rate of a folder of images whose config names none, in milli-fps.
pub(crate) const FOLDER_RATE: u32 = 30_000;

/// What a replay reads its frames from.
enum Frames {
    /// A `styxrec` recording. Both variants are boxed (made once, at the open): their states differ
    /// in size by hundreds of bytes.
    Recording(Box<Replay<BufReader<File>>>),
    /// A folder of JPEG images, an MJPEG camera.
    Jpeg(Box<styx_record::JpegFolder>),
    /// A folder of PNG images.
    #[cfg(feature = "replay-png")]
    Png(Box<styx_record::PngFolder>),
}

impl Frames {
    /// Opens `path`: a folder of JPEG or PNG images at `fps_milli`, or a recording.
    fn open(path: &Path, fps_milli: u32) -> Result<Self, String> {
        if path.is_dir() && styx_record::holds_jpeg(path) {
            return styx_record::JpegFolder::with_memory(path, fps_milli, memfd)
                .map(|folder| Frames::Jpeg(Box::new(folder)))
                .map_err(|e| describe(path, &e));
        }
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

    /// The frames' format, and the rate they were recorded at, in milli-fps, where it is known.
    fn describe(&self) -> (MediaFormat, Option<u32>) {
        match self {
            Frames::Recording(replay) => {
                let header = replay.header();
                let rate = header.interval.and_then(|every| {
                    let milli = u64::from(every.denominator.get()) * 1_000
                        / u64::from(every.numerator.get());
                    u32::try_from(milli).ok().filter(|milli| *milli > 0)
                });
                (header.format, rate)
            }
            Frames::Jpeg(folder) => (folder.format(), None),
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => (folder.format(), None),
        }
    }

    fn next_frame(&mut self) -> Result<Option<FrameLease<FrameMetadata>>, RecordError> {
        match self {
            Frames::Recording(replay) => replay.next_frame(),
            Frames::Jpeg(folder) => folder.next_frame(),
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
            Frames::Jpeg(folder) => {
                folder.restart();
                Ok(())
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
            Frames::Jpeg(folder) => folder.restamp_from(id, ns),
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => folder.restamp_from(id, ns),
        }
    }

    /// The frames read from here on move in time only, keeping their ids.
    fn retime_from(&mut self, ns: u64) {
        match self {
            Frames::Recording(replay) => replay.retime_from(ns),
            Frames::Jpeg(folder) => folder.retime_from(ns),
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => folder.retime_from(ns),
        }
    }

    /// The id the last frame read was given, handed out or skipped.
    fn last_stamped(&self) -> Option<u64> {
        match self {
            Frames::Recording(replay) => replay.last_stamped(),
            Frames::Jpeg(folder) => folder.last_stamped(),
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => folder.last_stamped(),
        }
    }

    /// The ids in one pass where they are known before the first pass ends: a folder's images.
    fn ids_per_pass(&self) -> Option<u64> {
        match self {
            Frames::Recording(_) => None,
            Frames::Jpeg(folder) => u64::try_from(folder.images()).ok().filter(|&n| n > 0),
            #[cfg(feature = "replay-png")]
            Frames::Png(folder) => u64::try_from(folder.images()).ok().filter(|&n| n > 0),
        }
    }
}

/// The format of the recording or folder at `path`, and its rate: `fps_milli`, or the recording's
/// own (`None` where it does not say; a folder without one runs at [`FOLDER_RATE`]).
pub(crate) fn probe(
    path: &Path,
    fps_milli: Option<u32>,
) -> Result<(MediaFormat, Option<u32>), String> {
    let (format, own) = Frames::open(path, fps_milli.unwrap_or(FOLDER_RATE))?.describe();
    let folder = path.is_dir().then_some(FOLDER_RATE);
    Ok((format, fps_milli.or(own).or(folder)))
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
    /// Times the timeline moved to now after a pause (see [`LATE_NS`]).
    caught_up: u64,
    /// The device the recording stands in for (`replay_device`).
    device: Option<Shared>,
    /// The rate the frames are handed out at, in place of their recorded spacing.
    rate_milli: Option<u32>,
    /// Ids in one pass (see the module documentation), once known.
    per_pass: Option<u64>,
    /// The id the pass being read starts at: a multiple of `per_pass`.
    pass_start: u64,
    /// Where `per_pass` is shown (the camera's `replay_frames`; 0 while unknown).
    shown: Option<Arc<AtomicU64>>,
}

/// The time between frames at `rate_milli`.
fn spacing(rate_milli: u32) -> u64 {
    1_000_000_000_000 / u64::from(rate_milli.max(1))
}

impl ReplayCapture {
    /// Opens the recording or folder at `path` (a folder's images at `fps_milli`); its first
    /// frame is due now.
    pub(crate) fn open(path: &Path, repeat: bool, fps_milli: u32) -> Result<Self, String> {
        let mut replay = Frames::open(path, fps_milli)?;
        replay.restamp_from(0, styx_socket::clock_ns());
        let per_pass = replay.ids_per_pass();
        Ok(Self {
            path: path.to_path_buf(),
            repeat,
            replay,
            pending: None,
            last: None,
            spacing_ns: ONE_FRAME_SPACING_NS,
            finished: false,
            stopped: false,
            caught_up: 0,
            device: None,
            rate_milli: None,
            per_pass,
            pass_start: 0,
            shown: None,
        })
    }

    /// Shows the ids per pass in `shown` (0 while unknown), now and when they become known.
    pub(crate) fn show_passes_in(mut self, shown: Arc<AtomicU64>) -> Self {
        shown.store(self.per_pass.unwrap_or(0), Ordering::Relaxed);
        self.shown = Some(shown);
        self
    }

    /// Ids in one pass, once known (see the module documentation).
    #[cfg(test)]
    pub(crate) fn ids_per_pass(&self) -> Option<u64> {
        self.per_pass
    }

    /// The capture as `device`'s, at `rate_milli` where one is given.
    pub(crate) fn with_device(mut self, device: Shared, rate_milli: Option<u32>) -> Self {
        if let Some(milli) = rate_milli {
            device
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .runs_at(milli);
        }
        self.device = Some(device);
        self.rate_milli = rate_milli;
        self
    }

    /// Runs `set` on the device the recording stands in for, and takes the frame rate it set.
    fn set_on_device(
        &mut self,
        unsupported: &'static str,
        set: impl FnOnce(&mut Device) -> Result<Option<u32>, CaptureError>,
    ) -> Result<(), CaptureError> {
        let device = self
            .device
            .as_ref()
            .ok_or(CaptureError::Unsupported(unsupported))?;
        let rate = set(&mut device.lock().unwrap_or_else(PoisonError::into_inner))?;
        if rate.is_some() {
            self.rate_milli = rate;
        }
        Ok(())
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
            // At a set rate the times are the rate's; the ids keep their place in the pass.
            if let Some(milli) = self.rate_milli
                && let Some((_, ns)) = self.last
            {
                self.replay.retime_from(ns.saturating_add(spacing(milli)));
            }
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
                    let Some((handed, ns)) = self.last else {
                        return Ok(None);
                    };
                    // The pass's last id, its frame handed out or skipped.
                    let id = self.replay.last_stamped().map_or(handed, |s| s.max(handed));
                    self.replay
                        .restart(&self.path)
                        .map_err(|e| CaptureError::Failed(describe(&self.path, &e)))?;
                    // The next pass starts on the next multiple of the ids per pass (the first
                    // pass's ids, when nothing said them sooner), never below an id read.
                    let first = self.pass_start;
                    let n = *self
                        .per_pass
                        .get_or_insert_with(|| id.saturating_sub(first).saturating_add(1));
                    if let Some(shown) = &self.shown {
                        shown.store(n, Ordering::Relaxed);
                    }
                    let next = first.saturating_add(n).max((id / n).saturating_add(1) * n);
                    self.pass_start = next;
                    self.last = Some((next - 1, ns));
                    self.replay
                        .restamp_from(next, ns.saturating_add(self.spacing_ns));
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
    /// A recording's frames come when it says, however far apart.
    fn expects_frames(&self) -> bool {
        false
    }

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
        } else if now - due > self.spacing_ns.saturating_mul(2).max(LATE_NS)
            && let Some((id, _)) = self.last
        {
            // Behind by a pause: the frames after this one are due from now, not from the
            // timeline the pause left behind. O(1), whatever the pause's length. Their ids are
            // kept: a pause moves no pass.
            self.replay.retime_from(now.saturating_add(self.spacing_ns));
            self.last = Some((id, now));
            self.caught_up += 1;
        }
        let mut frame = self.pending.take();
        if let Some(device) = &self.device
            && let Some(meta) = frame.as_mut().and_then(FrameLease::meta_mut)
        {
            device
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .stamp(meta);
            if let Some(milli) = self.rate_milli {
                meta.achieved_fps_milli = milli;
            }
        }
        Ok(frame)
    }

    fn set_controls(&mut self, updates: &[Update]) -> Result<(), CaptureError> {
        self.set_on_device("controls on a replayed recording", |device| {
            device.set(updates)
        })
    }

    fn set_device(&mut self, id: u32, value: i64) -> Result<(), CaptureError> {
        self.set_on_device("device controls on a replayed recording", |device| {
            device.set_device(id, value)
        })
    }

    fn controls_info(&self) -> ControlsInfo {
        self.device
            .as_ref()
            .map_or_else(ControlsInfo::unreported, |device| {
                device
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .info()
                    .clone()
            })
    }

    fn controls_generation(&self) -> u64 {
        self.device.as_ref().map_or(0, |device| {
            device
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .generation()
        })
    }

    fn rate(&self) -> RateReport {
        RateReport {
            achieved_milli: self.rate_milli,
            clamped: false,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use styx_format::{FourCc, Resolution};
    use styx_frame::{BufferSize, FrameEntry, FramePool, packed_layouts};
    use styx_record::{Recorder, RecordingHeader};

    const SPACING_NS: u64 = 10_000_000;

    fn write(path: &Path, frames: u64) {
        write_ids(path, &(0..frames).collect::<Vec<_>>());
    }

    /// A recording of frames with these ids, each at its id's place on a 10 ms grid.
    fn write_ids(path: &Path, ids: &[u64]) {
        let code = FourCc::GREY;
        let layouts = packed_layouts(code, 16, 8, None, None).expect("layouts");
        let format = MediaFormat::with_defaults(code, Resolution::new(16, 8).expect("size"));
        let span = layouts.span().expect("span");
        let header = RecordingHeader {
            device: "test".into(),
            keys: Vec::new(),
            backend: "test".into(),
            format,
            interval: None,
            payload: span as u64,
        };
        let pool: FramePool<FrameMetadata> =
            FramePool::host(2, BufferSize::new(span, 0)).expect("pool");
        let mut recorder = Recorder::create(path, &header).expect("recorder");
        for &i in ids {
            let entry = FrameEntry::new(i, 1_000_000_000 + i * SPACING_NS, format, layouts);
            let lease = pool.acquire(entry).expect("a buffer");
            recorder.record(&lease).expect("record");
        }
        recorder.finish().expect("finish");
    }

    /// Frames handed out with no wait at all: the burst a pause leaves.
    fn burst(capture: &mut ReplayCapture) -> u64 {
        let mut n = 0;
        while let Some(lease) = capture.next_frame(Duration::ZERO).expect("a frame") {
            drop(lease);
            n += 1;
        }
        n
    }

    /// The camera thread paused for 600 ms (60 frame spacings): one late frame comes out, not the
    /// 60 due in the pause, and the frames after it keep their recorded spacing from now on.
    #[test]
    fn a_replay_paused_for_a_while_hands_out_one_late_frame_not_every_frame_due_in_the_pause() {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let path = dir.path().join("r.styxrec");
        write(&path, 200);
        let mut capture = ReplayCapture::open(&path, false, 0).expect("open");
        // In step first: a frame each spacing.
        for _ in 0..5 {
            let lease = capture
                .next_frame(Duration::from_secs(1))
                .expect("a frame")
                .expect("in time");
            drop(lease);
        }
        std::thread::sleep(Duration::from_millis(600));
        let late = burst(&mut capture);
        assert_eq!(
            late, 1,
            "one late frame after the pause, not the ones due in it"
        );
        assert_eq!(capture.caught_up, 1);
        // Paced again: the next frame is one spacing away.
        let started = Instant::now();
        let lease = capture
            .next_frame(Duration::from_secs(1))
            .expect("a frame")
            .expect("in time");
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(5) && waited < Duration::from_millis(200),
            "the next frame keeps its spacing: {waited:?}"
        );
        let now = styx_socket::clock_ns();
        assert!(
            lease.timestamp_ns() <= now && now - lease.timestamp_ns() < 200_000_000,
            "its time is now, not the timeline the pause left behind"
        );
    }

    /// A repeating recording whose ids have a gap (3 was dropped when it was recorded): pass `k`
    /// is ids `6k + i` for each recorded place `i`, so `id % 6 == 0` is each pass's first frame.
    /// A pause in the first pass (the replay catches up) moves times, never ids.
    #[test]
    fn a_repeating_replay_numbers_each_pass_from_a_multiple_of_its_ids_per_pass() {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let path = dir.path().join("r.styxrec");
        write_ids(&path, &[0, 1, 2, 4, 5]);
        let shown = Arc::new(AtomicU64::new(u64::MAX));
        let mut capture = ReplayCapture::open(&path, true, 0)
            .expect("open")
            .show_passes_in(Arc::clone(&shown));
        assert_eq!(
            shown.load(Ordering::Relaxed),
            0,
            "unknown before a pass ends"
        );
        let next = |capture: &mut ReplayCapture| {
            capture
                .next_frame(Duration::from_secs(1))
                .expect("a frame")
                .expect("in time")
                .id()
        };
        let mut ids = vec![next(&mut capture), next(&mut capture)];
        std::thread::sleep(Duration::from_millis(600));
        while ids.len() < 15 {
            ids.push(next(&mut capture));
        }
        assert!(capture.caught_up >= 1, "the pause was caught up");
        assert_eq!(
            ids,
            [0, 1, 2, 4, 5, 6, 7, 8, 10, 11, 12, 13, 14, 16, 17],
            "each pass from a multiple of 6, its gap kept"
        );
        assert_eq!(capture.ids_per_pass(), Some(6));
        assert_eq!(shown.load(Ordering::Relaxed), 6);
    }
}
