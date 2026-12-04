//! Per-camera background recording manager for `styx.record.*` Orion actions.
//!
//! Each recording opens a `styx_socket::Reader` on the camera's chosen stream socket (`raw`,
//! `isp0`, or `isp1`) and writes frames via [`styx_record::QueuedRecorder`] on a worker thread so
//! recording never stalls the control bridge or the camera's producer.

use std::collections::BTreeMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use orion::actions::Outcome;
use styx_controls::FrameMetadata;
use styx_record::{QueuedRecorder, RecordingHeader, SyncMode, WriteBehind};
use styx_service::control::CameraLine;
use styx_socket::{ReadError, Reader};

use crate::control::wire::{RecordStatusReply, StreamKind, code};

/// Default write-behind queue for recordings started through the Orion bridge (16 MiB).
const DEFAULT_QUEUE_BYTES: usize = 16 << 20;
/// Minimum write-behind queue accepted (512 KiB, enough for at least two 64 KiB chunks).
const MIN_QUEUE_BYTES: usize = 512 << 10;
/// How long `start` waits for the first frame to arrive on the socket to populate the header.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(3);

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

#[derive(Debug)]
struct SharedCounters {
    active: AtomicBool,
    frames: AtomicU64,
    frames_dropped: AtomicU64,
    written_bytes: AtomicU64,
    error: Mutex<Option<String>>,
}

impl SharedCounters {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(true),
            frames: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            written_bytes: AtomicU64::new(0),
            error: Mutex::new(None),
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

/// Manages active and last-finished recordings across cameras.
pub struct RecordingManager {
    active: BTreeMap<String, ActiveRecording>,
    finished: BTreeMap<String, RecordStatusReply>,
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
            active: BTreeMap::new(),
            finished: BTreeMap::new(),
        }
    }

    /// Whether `camera` currently has a live recording running.
    #[must_use]
    pub fn is_recording(&self, camera: &str) -> bool {
        self.active
            .get(camera)
            .is_some_and(|rec| rec.counters.active.load(Ordering::Acquire))
    }

    /// Starts recording `camera`'s `stream` socket into `path`.
    pub fn start(
        &mut self,
        camera_line: &CameraLine,
        stream: StreamKind,
        path: PathBuf,
        queue_bytes: Option<usize>,
    ) -> Result<RecordStatusReply, RecordActionError> {
        let camera = &camera_line.id;
        if path.as_os_str().is_empty() {
            return Err(RecordActionError::rejected(
                code::INVALID,
                "recording path must not be empty",
            ));
        }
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

        let mut recorder = QueuedRecorder::create(&path, &header, how).map_err(|e| {
            RecordActionError::failed(code::SERVICE, format!("create {}: {e}", path.display()))
        })?;

        record_socket_frame(&mut recorder, &first).map_err(|e| {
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
                record_loop(reader, recorder, &worker_stop, &worker_counters);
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
        for (cam, done) in &self.finished {
            if !self.active.contains_key(cam) {
                out.push(done.clone());
            }
        }
        Ok(out)
    }

    /// Stops and finishes every active recording cleanly.
    pub fn stop_all(&mut self) {
        let active = std::mem::take(&mut self.active);
        for (cam, rec) in active {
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

fn record_socket_frame(
    recorder: &mut QueuedRecorder,
    frame: &styx_socket::Frame,
) -> Result<(), String> {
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
                .map(|_| ())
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

fn record_loop(
    mut reader: Reader,
    mut recorder: QueuedRecorder,
    stop: &AtomicBool,
    counters: &SharedCounters,
) {
    while !stop.load(Ordering::Acquire) {
        match reader.next_frame() {
            Ok(Some(frame)) => {
                if let Err(err) = record_socket_frame(&mut recorder, &frame) {
                    counters.set_error(err);
                    break;
                }
                sync_counters(counters, &recorder);
            }
            Ok(None) => {
                let _ = reader.wait(Some(Duration::from_millis(25)));
            }
            Err(ReadError::Ended(end)) => {
                if !stop.load(Ordering::Acquire) {
                    counters.set_error(format!("stream ended: {end:?}"));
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
