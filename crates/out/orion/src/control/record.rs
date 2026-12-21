//! Per-camera background recording manager for `styx.record.*` Orion actions.
//!
//! Each recording opens a `styx_socket::Reader` on the camera's chosen stream socket (`raw`,
//! `isp0`, or `isp1`) and writes frames via [`styx_record::QueuedRecorder`] on a worker thread so
//! recording never stalls the control bridge or the camera's producer.
//!
//! A recording may stop by itself ([`RecordLimits`]): at a length of the camera's time, measured
//! on the frames' own timestamps from the first one, or before its frames' bytes would pass a
//! size. Its status then says which (`ended`), and the camera's `recording` goes false as for a
//! stop.
//!
//! Every recording is a file in one recordings directory ([`RecordingsDir`]): a path asked for
//! is taken relative to it (an absolute one must name a place in it), and the file is opened
//! beneath the directory's handle with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
//! RESOLVE_NO_MAGICLINKS)`, so neither `..` nor a symbolic link anywhere on the way leads out of
//! it, and nothing can be swapped between a check and the open. With no directory configured,
//! nothing is recorded.

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use orion::actions::Outcome;
use styx_control_proto::CameraLine;
use styx_controls::FrameMetadata;
use styx_record::{FileSink, Queued, QueuedRecorder, RecordingHeader, SyncMode, WriteBehind};
use styx_socket::{ReadError, Reader};

use crate::control::wire::{RecordStatusReply, StreamKind, code};

/// Default write-behind queue for recordings started through the Orion bridge (16 MiB).
const DEFAULT_QUEUE_BYTES: usize = 16 << 20;
/// Minimum write-behind queue accepted (512 KiB, enough for at least two 64 KiB chunks).
const MIN_QUEUE_BYTES: usize = 512 << 10;
/// How long `start` waits for the first frame to arrive on the socket to populate the header.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(3);

/// Where a recording stops by itself; `None` is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordLimits {
    /// Seconds of the camera's time, from the first frame's timestamp.
    pub seconds: Option<u64>,
    /// The frames' bytes: the frame that would pass it is not recorded.
    pub bytes: Option<u64>,
}

impl RecordLimits {
    /// The limit a frame of `span` bytes at `ns` reaches, given the first frame's time and the
    /// bytes taken so far: it is not recorded, and the recording ends.
    fn reached(&self, first_ns: u64, ns: u64, taken: u64, span: u64) -> Option<&'static str> {
        if self
            .seconds
            .is_some_and(|s| ns.saturating_sub(first_ns) >= s.saturating_mul(1_000_000_000))
        {
            return Some("max_seconds");
        }
        if self.bytes.is_some_and(|b| taken.saturating_add(span) > b) {
            return Some("max_bytes");
        }
        None
    }
}

/// Error returned by [`RecordingManager`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordActionError {
    pub outcome: Outcome,
    pub code: u32,
    pub detail: String,
}

impl RecordActionError {
    fn rejected(code: u32, detail: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Rejected,
            code,
            detail: detail.into(),
        }
    }

    fn failed(code: u32, detail: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Failed,
            code,
            detail: detail.into(),
        }
    }
}

/// The one directory recordings are written in, and the rule that keeps them there.
#[derive(Debug)]
pub struct RecordingsDir {
    root: PathBuf,
    dir: OwnedFd,
}

impl RecordingsDir {
    /// Opens `root`, which must be a directory (`root` itself may be reached through a link: it
    /// is configured, not asked for).
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags};
        let root = root.into();
        let dir = rustix::fs::open(
            &root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self { root, dir })
    }

    /// The directory, as configured.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `asked` as a path relative to the directory, or why it is refused: empty, absolute and
    /// not in the directory, naming the directory itself, or with a `..` (or any part that is not
    /// a plain name). Links are judged when the file is opened ([`RecordingsDir::create`]).
    pub fn relative(&self, asked: &Path) -> Result<PathBuf, String> {
        use std::path::Component;
        if asked.as_os_str().is_empty() {
            return Err("recording path must not be empty".to_owned());
        }
        let rel = if asked.is_absolute() {
            asked.strip_prefix(&self.root).map_err(|_| {
                format!(
                    "recording path {} is outside the recordings directory {}",
                    asked.display(),
                    self.root.display()
                )
            })?
        } else {
            asked
        };
        let mut out = PathBuf::new();
        for part in rel.components() {
            match part {
                Component::Normal(name) => out.push(name),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(format!(
                        "recording path {} has `..`: recordings stay in {}",
                        asked.display(),
                        self.root.display()
                    ));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(format!(
                        "recording path {} is outside the recordings directory {}",
                        asked.display(),
                        self.root.display()
                    ));
                }
            }
        }
        if out.as_os_str().is_empty() {
            return Err(format!(
                "recording path {} names the recordings directory, not a file in it",
                asked.display()
            ));
        }
        Ok(out)
    }

    /// Creates (or truncates) the recording file `asked` names in the directory, returning its
    /// full path and the open file. Refused, with the reason: what [`RecordingsDir::relative`]
    /// refuses, a symbolic link anywhere on the way (the file itself included), a way that leaves
    /// the directory, and an existing entry that is not a regular file. A kernel without
    /// `openat2` (before Linux 5.6) records only a file directly in the directory, opened with
    /// `O_NOFOLLOW`.
    pub fn create(&self, asked: &Path) -> Result<(PathBuf, File), RecordActionError> {
        use rustix::fs::{Mode, OFlags, ResolveFlags};
        let rel = self
            .relative(asked)
            .map_err(|why| RecordActionError::rejected(code::ACCESS, why))?;
        let full = self.root.join(&rel);
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::CLOEXEC | OFlags::NOCTTY;
        let mode = Mode::from_raw_mode(0o644);
        let opened = match rustix::fs::openat2(
            &self.dir,
            &rel,
            flags | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        ) {
            Err(rustix::io::Errno::NOSYS) => {
                if rel.components().count() != 1 {
                    return Err(RecordActionError::rejected(
                        code::UNSUPPORTED,
                        format!(
                            "recording path {}: this kernel has no openat2, so recordings go \
                             directly in {}, not in a folder of it",
                            asked.display(),
                            self.root.display()
                        ),
                    ));
                }
                rustix::fs::openat(
                    &self.dir,
                    &rel,
                    flags | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                    mode,
                )
            }
            other => other,
        };
        let fd = opened.map_err(|errno| {
            let why = match errno {
                rustix::io::Errno::LOOP => "goes through a symbolic link".to_owned(),
                rustix::io::Errno::XDEV => "leads out of the recordings directory".to_owned(),
                // A folder; a FIFO, socket or device nobody reads (O_NONBLOCK: never waits).
                rustix::io::Errno::ISDIR | rustix::io::Errno::NXIO => {
                    "is not a regular file".to_owned()
                }
                other => io::Error::from(other).to_string(),
            };
            let outcome = matches!(
                errno,
                rustix::io::Errno::LOOP
                    | rustix::io::Errno::XDEV
                    | rustix::io::Errno::ISDIR
                    | rustix::io::Errno::NXIO
            );
            let detail = format!(
                "recording path {}: {why} (recordings stay in {})",
                asked.display(),
                self.root.display()
            );
            if outcome {
                RecordActionError::rejected(code::ACCESS, detail)
            } else {
                RecordActionError::failed(code::SERVICE, format!("create {detail}"))
            }
        })?;
        let stat = rustix::fs::fstat(&fd).map_err(|e| {
            RecordActionError::failed(code::SERVICE, format!("stat {}: {e}", full.display()))
        })?;
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
            return Err(RecordActionError::rejected(
                code::ACCESS,
                format!("recording path {} is not a regular file", asked.display()),
            ));
        }
        // Regular: blocking writes from here, and the old contents go.
        rustix::fs::fcntl_setfl(&fd, OFlags::WRONLY)
            .and_then(|()| rustix::fs::ftruncate(&fd, 0))
            .map_err(|e| {
                RecordActionError::failed(code::SERVICE, format!("create {}: {e}", full.display()))
            })?;
        Ok((full, File::from(fd)))
    }
}

#[derive(Debug)]
struct SharedCounters {
    active: AtomicBool,
    frames: AtomicU64,
    frames_dropped: AtomicU64,
    written_bytes: AtomicU64,
    error: Mutex<Option<String>>,
    ended: Mutex<Option<&'static str>>,
}

impl SharedCounters {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(true),
            frames: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            written_bytes: AtomicU64::new(0),
            error: Mutex::new(None),
            ended: Mutex::new(None),
        }
    }

    fn set_error(&self, msg: String) {
        *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(msg);
    }

    fn snapshot(&self, camera: &str, stream: StreamKind, path: &Path) -> RecordStatusReply {
        RecordStatusReply {
            camera: camera.to_owned(),
            stream,
            path: path.display().to_string(),
            active: self.active.load(Ordering::Acquire),
            frames: self.frames.load(Ordering::Acquire),
            frames_dropped: self.frames_dropped.load(Ordering::Acquire),
            written_bytes: self.written_bytes.load(Ordering::Acquire),
            error: self
                .error
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            ended: self
                .ended
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .map(str::to_owned),
        }
    }
}

struct ActiveRecording {
    camera: String,
    stream: StreamKind,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    counters: Arc<SharedCounters>,
    thread: Option<JoinHandle<()>>,
}

impl ActiveRecording {
    fn status(&self) -> RecordStatusReply {
        self.counters
            .snapshot(&self.camera, self.stream, &self.path)
    }

    fn finish(mut self) -> RecordStatusReply {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        self.counters.active.store(false, Ordering::Release);
        self.status()
    }
}

/// Small sorted key-value list keyed by camera id, avoiding `BTreeMap<String, _>` bloat.
struct SortedList<V>(Vec<(String, V)>);

impl<V> SortedList<V> {
    const fn new() -> Self {
        Self(Vec::new())
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.0
            .binary_search_by(|(k, _)| k.as_str().cmp(key))
            .ok()
            .map(|i| &self.0[i].1)
    }

    fn contains_key(&self, key: &str) -> bool {
        self.0
            .binary_search_by(|(k, _)| k.as_str().cmp(key))
            .is_ok()
    }

    fn insert(&mut self, key: String, val: V) {
        match self.0.binary_search_by(|(k, _)| k.as_str().cmp(&key)) {
            Ok(i) => self.0[i].1 = val,
            Err(i) => self.0.insert(i, (key, val)),
        }
    }

    fn remove(&mut self, key: &str) -> Option<V> {
        self.0
            .binary_search_by(|(k, _)| k.as_str().cmp(key))
            .ok()
            .map(|i| self.0.remove(i).1)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn values(&self) -> impl Iterator<Item = &V> {
        self.0.iter().map(|(_, v)| v)
    }

    fn iter(&self) -> impl Iterator<Item = &(String, V)> {
        self.0.iter()
    }
}

impl<V> Default for SortedList<V> {
    fn default() -> Self {
        Self::new()
    }
}

/// Manages active and last-finished recordings across cameras.
pub struct RecordingManager {
    active: SortedList<ActiveRecording>,
    finished: SortedList<RecordStatusReply>,
}

impl std::fmt::Debug for RecordingManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordingManager")
            .field("active", &self.active.len())
            .field("finished", &self.finished.len())
            .finish()
    }
}

impl Default for RecordingManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: SortedList::new(),
            finished: SortedList::new(),
        }
    }

    /// Whether `camera` currently has a live recording running.
    #[must_use]
    pub fn is_recording(&self, camera: &str) -> bool {
        self.active
            .get(camera)
            .is_some_and(|rec| rec.counters.active.load(Ordering::Acquire))
    }

    /// Starts recording `camera`'s `stream` socket into `path`, a file in `recordings`
    /// ([`RecordingsDir::create`]); with no recordings directory, refused.
    pub fn start(
        &mut self,
        camera_line: &CameraLine,
        stream: StreamKind,
        path: PathBuf,
        queue_bytes: Option<usize>,
        limits: RecordLimits,
        recordings: Option<&Path>,
    ) -> Result<RecordStatusReply, RecordActionError> {
        let camera = &camera_line.id;
        if path.as_os_str().is_empty() {
            return Err(RecordActionError::rejected(
                code::INVALID,
                "recording path must not be empty",
            ));
        }
        let Some(root) = recordings else {
            return Err(RecordActionError::rejected(
                code::UNSUPPORTED,
                "no recordings directory: the bridge records only into one it is given \
                 (--recordings-dir, or STATE_DIRECTORY from systemd)",
            ));
        };
        let dir = RecordingsDir::open(root).map_err(|e| {
            RecordActionError::failed(
                code::SERVICE,
                format!("recordings directory {}: {e}", root.display()),
            )
        })?;
        // Judged before the camera is touched; the file is opened after the first frame.
        dir.relative(&path)
            .map_err(|why| RecordActionError::rejected(code::ACCESS, why))?;
        // Reap an ended thread if the previous recording exited on its own.
        if let Some(existing) = self.active.get(camera) {
            if existing.counters.active.load(Ordering::Acquire) {
                return Err(RecordActionError::rejected(
                    code::BUSY,
                    format!("camera {camera} is already recording"),
                ));
            }
            if let Some(ended) = self.active.remove(camera) {
                let final_status = ended.finish();
                self.finished.insert(camera.clone(), final_status);
            }
        }

        let socket_path = match stream {
            StreamKind::Raw => camera_line.socket.as_ref(),
            StreamKind::Isp0 => camera_line.isp_sockets[0].as_ref(),
            StreamKind::Isp1 => camera_line.isp_sockets[1].as_ref(),
        }
        .ok_or_else(|| {
            RecordActionError::rejected(
                code::STOPPED,
                format!("camera {camera} has no {} frame socket", stream.as_str()),
            )
        })?;

        let unix = UnixStream::connect(socket_path).map_err(|e| {
            RecordActionError::failed(
                code::SERVICE,
                format!("connect {}: {e}", socket_path.display()),
            )
        })?;
        let mut reader = Reader::connect(unix).map_err(|e| {
            RecordActionError::failed(
                code::SERVICE,
                format!("handshake {}: {e}", socket_path.display()),
            )
        })?;

        // Wait for the first frame so the recording header carries the real format and payload.
        let first = wait_first_frame(&mut reader, FIRST_FRAME_WAIT).map_err(|why| {
            RecordActionError::failed(
                code::STOPPED,
                format!("camera {camera} ({}): {why}", stream.as_str()),
            )
        })?;

        let entry = first.lease().entry();
        let payload = entry.layouts.span().ok_or_else(|| {
            RecordActionError::failed(code::SERVICE, "frame plane layout overflows")
        })?;
        if limits.bytes.is_some_and(|b| (payload as u64) > b) {
            return Err(RecordActionError::rejected(
                code::RANGE,
                format!("max_bytes is less than one frame ({payload} bytes)"),
            ));
        }
        let first_ns = entry.timestamp_ns;
        let header = RecordingHeader {
            device: camera.clone(),
            keys: vec![format!("{camera}:{}", stream.as_str())],
            backend: camera_line
                .owner
                .clone()
                .unwrap_or_else(|| "styx".to_owned()),
            format: entry.format,
            interval: None,
            payload: payload as u64,
        };

        let queue = queue_bytes
            .unwrap_or(DEFAULT_QUEUE_BYTES)
            .max(MIN_QUEUE_BYTES);
        let chunk = (queue / 8).clamp(64 << 10, 4 << 20);
        let mut how = WriteBehind::with_queue_bytes(queue);
        how.chunk_bytes = chunk;
        how.sync = SyncMode::Fdatasync {
            every_bytes: (chunk as u64 * 2).max(256 << 10),
        };

        let (path, file) = dir.create(&path)?;
        let mut recorder = QueuedRecorder::with_sink(FileSink::from_file(file), &header, how)
            .map_err(|e| {
                RecordActionError::failed(code::SERVICE, format!("create {}: {e}", path.display()))
            })?;

        let taken = record_socket_frame(&mut recorder, &first).map_err(|e| {
            RecordActionError::failed(code::SERVICE, format!("record first frame: {e}"))
        })?;
        drop(first);

        let counters = Arc::new(SharedCounters::new());
        sync_counters(&counters, &recorder);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_counters = Arc::clone(&counters);
        let worker_stop = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name(format!("styx-orion-rec:{camera}"))
            .spawn(move || {
                let limit = Limit {
                    limits,
                    first_ns,
                    taken,
                };
                record_loop(reader, recorder, limit, &worker_stop, &worker_counters);
            })
            .map_err(|e| {
                RecordActionError::failed(code::SERVICE, format!("spawn recorder thread: {e}"))
            })?;

        let active = ActiveRecording {
            camera: camera.clone(),
            stream,
            path,
            stop,
            counters,
            thread: Some(thread),
        };
        let status = active.status();
        self.active.insert(camera.clone(), active);
        Ok(status)
    }

    /// Stops an active recording for `camera`, flushes and closes the `.styxrec` file, and
    /// returns the final status.
    pub fn stop(&mut self, camera: &str) -> Result<RecordStatusReply, RecordActionError> {
        let Some(rec) = self.active.remove(camera) else {
            return Err(RecordActionError::rejected(
                code::NOT_FOUND,
                format!("camera {camera} is not recording"),
            ));
        };
        let status = rec.finish();
        self.finished.insert(camera.to_owned(), status.clone());
        Ok(status)
    }

    /// Current status of recordings: for one `camera` if specified, or all active + recently
    /// finished recordings if `None`.
    pub fn status(
        &mut self,
        camera: Option<&str>,
    ) -> Result<Vec<RecordStatusReply>, RecordActionError> {
        self.reap_ended();
        if let Some(cam) = camera.filter(|s| !s.is_empty()) {
            if let Some(active) = self.active.get(cam) {
                return Ok(vec![active.status()]);
            }
            if let Some(done) = self.finished.get(cam) {
                return Ok(vec![done.clone()]);
            }
            return Err(RecordActionError::rejected(
                code::NOT_FOUND,
                format!("no recording status for camera {cam}"),
            ));
        }
        let mut out = Vec::new();
        for rec in self.active.values() {
            out.push(rec.status());
        }
        for (cam, done) in self.finished.iter() {
            if !self.active.contains_key(cam) {
                out.push(done.clone());
            }
        }
        Ok(out)
    }

    /// Stops and finishes every active recording cleanly.
    pub fn stop_all(&mut self) {
        let active = std::mem::take(&mut self.active);
        for (cam, rec) in active.0 {
            let status = rec.finish();
            self.finished.insert(cam, status);
        }
    }

    fn reap_ended(&mut self) {
        let ended: Vec<String> = self
            .active
            .iter()
            .filter(|(_, rec)| !rec.counters.active.load(Ordering::Acquire))
            .map(|(cam, _)| cam.clone())
            .collect();
        for cam in ended {
            if let Some(rec) = self.active.remove(&cam) {
                let status = rec.finish();
                self.finished.insert(cam, status);
            }
        }
    }
}

impl Drop for RecordingManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn wait_first_frame(reader: &mut Reader, wait: Duration) -> Result<styx_socket::Frame, String> {
    let deadline = Instant::now() + wait;
    loop {
        match reader.next_frame() {
            Ok(Some(frame)) => return Ok(frame),
            Ok(None) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err("no frame arrived before timeout".to_owned());
                }
                let _ = reader.wait(Some(left.min(Duration::from_millis(50))));
            }
            Err(err) => return Err(err.to_string()),
        }
    }
}

/// Records `frame`; the bytes it adds to the recording (0 when the queue dropped it).
fn record_socket_frame(
    recorder: &mut QueuedRecorder,
    frame: &styx_socket::Frame,
) -> Result<u64, String> {
    let meta = FrameMetadata::from_bytes(frame.user()).unwrap_or_default();
    frame
        .read(|lease| {
            let span = lease
                .entry()
                .layouts
                .span()
                .ok_or_else(|| "frame plane layout overflows".to_owned())?;
            let read = lease
                .read()
                .ok_or_else(|| "frame memory is not CPU readable".to_owned())?;
            let data = read
                .bytes()
                .get(..span)
                .ok_or_else(|| "frame extends past its buffer".to_owned())?;
            recorder
                .record_frame(lease.entry(), &meta, data)
                .map(|queued| match queued {
                    Queued::Taken => span as u64,
                    Queued::Dropped => 0,
                })
                .map_err(|e| e.to_string())
        })
        .map_err(|torn| torn.to_string())?
}

fn sync_counters(counters: &SharedCounters, recorder: &QueuedRecorder) {
    let stats = recorder.stats();
    counters.frames.store(stats.frames, Ordering::Release);
    counters
        .frames_dropped
        .store(stats.frames_dropped, Ordering::Release);
    counters
        .written_bytes
        .store(stats.written_bytes, Ordering::Release);
}

/// A recording's limits, with what it has taken so far.
struct Limit {
    limits: RecordLimits,
    first_ns: u64,
    taken: u64,
}

fn record_loop(
    mut reader: Reader,
    mut recorder: QueuedRecorder,
    mut limit: Limit,
    stop: &AtomicBool,
    counters: &SharedCounters,
) {
    while !stop.load(Ordering::Acquire) {
        match reader.next_frame() {
            Ok(Some(frame)) => {
                let entry = frame.lease().entry();
                let span = entry.layouts.span().unwrap_or(0) as u64;
                if let Some(why) =
                    limit
                        .limits
                        .reached(limit.first_ns, entry.timestamp_ns, limit.taken, span)
                {
                    *counters
                        .ended
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(why);
                    break;
                }
                match record_socket_frame(&mut recorder, &frame) {
                    Ok(taken) => limit.taken = limit.taken.saturating_add(taken),
                    Err(err) => {
                        counters.set_error(err);
                        break;
                    }
                }
                sync_counters(counters, &recorder);
            }
            Ok(None) => {
                let _ = reader.wait(Some(Duration::from_millis(25)));
            }
            Err(err @ ReadError::Ended(_)) => {
                if !stop.load(Ordering::Acquire) {
                    counters.set_error(reader.why(err));
                }
                break;
            }
            Err(err) => {
                counters.set_error(err.to_string());
                break;
            }
        }
    }
    match recorder.finish() {
        Ok(stats) => {
            counters.frames.store(stats.frames, Ordering::Release);
            counters
                .frames_dropped
                .store(stats.frames_dropped, Ordering::Release);
            counters
                .written_bytes
                .store(stats.written_bytes, Ordering::Release);
        }
        Err(err) => {
            counters.set_error(err.to_string());
        }
    }
    counters.active.store(false, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn dirs() -> (tempfile::TempDir, tempfile::TempDir, RecordingsDir) {
        let root = tempfile::tempdir().expect("a recordings folder");
        let outside = tempfile::tempdir().expect("a folder outside it");
        let dir = RecordingsDir::open(root.path()).expect("opened");
        (root, outside, dir)
    }

    fn refused(dir: &RecordingsDir, asked: &str) -> RecordActionError {
        let err = dir.create(Path::new(asked)).expect_err(asked);
        assert_eq!(
            (err.outcome, err.code),
            (Outcome::Rejected, code::ACCESS),
            "{asked}: {err:?}"
        );
        err
    }

    #[test]
    fn a_recording_is_a_file_in_the_recordings_directory() {
        let (root, _outside, dir) = dirs();
        std::fs::create_dir(root.path().join("day")).expect("a folder in it");
        let (full, _) = dir.create(Path::new("a.styxrec")).expect("relative");
        assert_eq!(full, root.path().join("a.styxrec"));
        let inside = root.path().join("day/b.styxrec");
        let (full, _) = dir.create(&inside).expect("absolute, in it");
        assert_eq!(full, inside);
        assert!(inside.is_file());
        // An existing recording is written over.
        std::fs::write(&inside, b"old").expect("written");
        let (_, file) = dir.create(Path::new("./day/b.styxrec")).expect("again");
        drop(file);
        assert_eq!(std::fs::metadata(&inside).expect("there").len(), 0);
    }

    #[test]
    fn a_path_outside_the_recordings_directory_is_refused_with_its_reason() {
        let (root, outside, dir) = dirs();
        let elsewhere = outside.path().join("x.styxrec");
        let err = refused(&dir, elsewhere.to_str().expect("utf-8"));
        assert!(
            err.detail.contains("outside the recordings directory"),
            "{err:?}"
        );
        for asked in ["../x.styxrec", "a/../../x.styxrec", "a/../x.styxrec"] {
            let err = refused(&dir, asked);
            assert!(err.detail.contains("`..`"), "{asked}: {err:?}");
        }
        let through = format!("{}/../x.styxrec", root.path().display());
        assert!(refused(&dir, &through).detail.contains("`..`"));
        for asked in [".", "", root.path().to_str().expect("utf-8")] {
            let err = dir.create(Path::new(asked)).expect_err(asked);
            assert_eq!(err.outcome, Outcome::Rejected, "{asked}: {err:?}");
        }
        assert!(!elsewhere.exists() && !outside.path().join("x.styxrec").exists());
    }

    #[test]
    fn a_symbolic_link_out_of_the_recordings_directory_is_refused() {
        let (root, outside, dir) = dirs();
        // The file itself a link to a file outside; a folder in it a link to a folder outside.
        let target = outside.path().join("target.styxrec");
        std::fs::write(&target, b"keep").expect("a file outside");
        symlink(&target, root.path().join("link.styxrec")).expect("a link");
        symlink(outside.path(), root.path().join("out")).expect("a folder link");
        for asked in ["link.styxrec", "out/x.styxrec"] {
            let err = refused(&dir, asked);
            assert!(err.detail.contains("symbolic link"), "{asked}: {err:?}");
        }
        assert_eq!(std::fs::read(&target).expect("still there"), b"keep");
        assert!(!outside.path().join("x.styxrec").exists());
        // A link that stays inside is refused too: no link is followed.
        std::fs::write(root.path().join("real.styxrec"), b"").expect("a file");
        symlink("real.styxrec", root.path().join("alias.styxrec")).expect("a link inside");
        refused(&dir, "alias.styxrec");
    }

    #[test]
    fn an_entry_that_is_not_a_regular_file_is_refused() {
        let (root, _outside, dir) = dirs();
        std::fs::create_dir(root.path().join("folder.styxrec")).expect("a folder");
        let err = refused(&dir, "folder.styxrec");
        assert!(err.detail.contains("not a regular file"), "{err:?}");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            root.path().join("fifo.styxrec"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o644),
            0,
        )
        .expect("a fifo");
        let err = refused(&dir, "fifo.styxrec");
        assert!(err.detail.contains("not a regular file"), "{err:?}");
    }

    #[test]
    fn a_limit_is_reached_by_the_frame_that_would_pass_it() {
        let none = RecordLimits::default();
        assert_eq!(none.reached(0, u64::MAX, u64::MAX - 1, 1), None);
        let time = RecordLimits {
            seconds: Some(2),
            bytes: None,
        };
        assert_eq!(time.reached(10, 10 + 1_999_999_999, 0, 1), None);
        assert_eq!(
            time.reached(10, 10 + 2_000_000_000, 0, 1),
            Some("max_seconds")
        );
        let size = RecordLimits {
            seconds: None,
            bytes: Some(300),
        };
        assert_eq!(
            size.reached(0, 0, 200, 100),
            None,
            "exactly the limit is kept"
        );
        assert_eq!(size.reached(0, 0, 201, 100), Some("max_bytes"));
    }

    #[test]
    fn with_no_recordings_directory_nothing_is_recorded() {
        let line: CameraLine = CameraLine::default();
        let err = RecordingManager::new()
            .start(
                &line,
                StreamKind::Raw,
                PathBuf::from("a.styxrec"),
                None,
                RecordLimits::default(),
                None,
            )
            .expect_err("no directory");
        assert_eq!(
            (err.outcome, err.code),
            (Outcome::Rejected, code::UNSUPPORTED),
            "{err:?}"
        );
        assert!(err.detail.contains("no recordings directory"), "{err:?}");
    }
}
