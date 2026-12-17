//! Camera previews for user interfaces.
//!
//! A [`Preview`] is a consumer of a camera's frames, the way an application's vision code is. It
//! takes a share of a frame (no copy, no allocation), keeps the newest one only, encodes it to a
//! small JPEG with `styx-jpeg` on its own thread, and publishes the JPEG frames as its own shared
//! ring with `styx-socket`: each reader gets the ring's buffers once, over a Unix socket, then one
//! ring entry per JPEG (one plane, the JPEG's length).
//!
//! What the preview does to the camera's consumers:
//!
//! - **Its call costs the reader a few instructions and a lock.** [`Preview::offer`] checks the
//!   rate cap on the frame's timestamp, then swaps a share into a one-frame slot. The JPEG is made
//!   on the preview's thread, never on the caller's.
//! - **Frames from a shared ring keep their hold.** A reader of `styx-socket` must keep its
//!   `Frame` (its hold marks) for as long as the preview holds the frame, or the producer reuses
//!   the buffer under the preview's share and the reader's next frame is malformed. Use
//!   [`Preview::offer_held`] with the `Frame` itself; in process, [`Preview::offer`].
//! - **Rate first.** Frames over `max_fps` are dropped on arrival, evenly spread. Nothing else is
//!   done with them.
//! - **Latest frame only.** A frame that is still waiting when a newer one arrives is replaced
//!   and counted ([`PreviewStats::replaced`]). The share it held is released at once.
//! - **It never waits and never restarts anything.** A preview with no free output buffer drops
//!   the frame and counts it. The queued frame and the one being encoded keep source buffers, so
//!   the source needs spare buffers beyond its own in-flight frames.
//!
//! Serving to a browser (MJPEG, WebSocket) is the application's job: a reader of the ring gets the
//! JPEG bytes in place.
//!
//! On Linux, [`Preview::new`] publishes to a shared-memory ring (`styx-socket`). On all
//! platforms, the header codec ([`PreviewHeader`], [`FrameMeta`]) and the Orion topic preview
//! (feature `orion`, [`Preview::orion`]) are available.

#[cfg(any(target_os = "linux", feature = "orion"))]
mod encode;
mod header;
mod rate;
#[cfg(any(target_os = "linux", feature = "orion"))]
mod scale;
#[cfg(feature = "orion")]
mod topic;
#[cfg(any(target_os = "linux", feature = "orion"))]
mod worker;

#[cfg(feature = "orion")]
pub use ::orion::Address as OrionAddress;
pub use header::{FrameMeta, HEADER_LEN, MAGIC, PreviewHeader, VERSION};
#[cfg(feature = "orion")]
pub use topic::{MAX_JPEG_BYTES, OrionTarget};

use std::fmt;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
#[cfg(any(target_os = "linux", feature = "orion"))]
use std::thread;
use std::thread::JoinHandle;

use styx_frame::FrameLease;
#[cfg(target_os = "linux")]
use styx_jpeg::JpegEncoder;
#[cfg(target_os = "linux")]
use styx_socket::{Producer, ProducerConfig, SocketError};

use rate::RateCap;

/// What a preview is made with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewConfig {
    /// The largest source frame offered, in pixels. The JPEG buffers are sized for it, so
    /// larger frames are refused.
    pub max_width: u32,
    /// See [`Self::max_width`].
    pub max_height: u32,
    /// Frames per second the preview encodes at most. Default 15.
    pub max_fps: f64,
    /// JPEG quality, 1 to 100. Default 70.
    pub quality: u8,
    /// Buffers in the output ring (one memfd each). Default 4.
    pub buffers: usize,
    /// Ring entries kept for readers. A reader further behind than this loses frames. Default 8.
    pub history: u32,
    /// The JPEG's width at most: a wider frame is averaged down by the smallest whole factor that
    /// fits (aspect kept, even sizes). `0`: frames are encoded at their own size. Default 0.
    pub scale_width: u32,
}

impl PreviewConfig {
    /// A preview of frames up to `max_width` by `max_height`, with the defaults.
    pub const fn new(max_width: u32, max_height: u32) -> Self {
        Self {
            max_width,
            max_height,
            max_fps: 15.0,
            quality: 70,
            buffers: 4,
            history: 8,
            scale_width: 0,
        }
    }

    /// Sets the JPEG's largest width (see [`Self::scale_width`]).
    #[must_use]
    pub const fn scale_width(mut self, width: u32) -> Self {
        self.scale_width = width;
        self
    }

    /// The pixels the largest JPEG this preview makes can have, as a width and height: the
    /// largest frame's when nothing is scaled; else `scale_width` by half the largest height (a
    /// scaled frame is divided by 2 or more, whatever its shape).
    #[must_use]
    pub const fn jpeg_size(&self) -> (u32, u32) {
        if self.scale_width == 0 || self.max_width <= self.scale_width {
            (self.max_width, self.max_height)
        } else {
            (self.scale_width, self.max_height / 2)
        }
    }

    /// Caps the encoded frame rate.
    #[must_use]
    pub const fn max_fps(mut self, fps: f64) -> Self {
        self.max_fps = fps;
        self
    }

    /// Sets the JPEG quality.
    #[must_use]
    pub const fn quality(mut self, quality: u8) -> Self {
        self.quality = quality;
        self
    }

    /// Sets the number of output buffers.
    #[must_use]
    pub const fn buffers(mut self, buffers: usize) -> Self {
        self.buffers = buffers;
        self
    }

    /// Sets the number of ring entries kept.
    #[must_use]
    pub const fn history(mut self, history: u32) -> Self {
        self.history = history;
        self
    }
}

/// Why a preview could not be made.
#[derive(Debug)]
pub enum PreviewError {
    /// The configuration is not usable (the reason says which value).
    Config(&'static str),
    /// The output ring could not be made.
    #[cfg(target_os = "linux")]
    Ring(SocketError),
    /// The worker thread could not start.
    Thread(std::io::Error),
}

impl fmt::Display for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(why) => write!(f, "preview configuration: {why}"),
            #[cfg(target_os = "linux")]
            Self::Ring(err) => write!(f, "preview ring: {err}"),
            Self::Thread(err) => write!(f, "preview thread: {err}"),
        }
    }
}

impl std::error::Error for PreviewError {}

/// Whether `code` can be previewed (encoded to JPEG or passed through as JPEG).
#[must_use]
pub fn accepts(code: styx_format::FourCc) -> bool {
    styx_jpeg::INPUTS.contains(&code)
        || matches!(code, styx_format::FourCc::YUYV | styx_format::FourCc::MJPG)
}

/// What [`Preview::offer`] did with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// The frame is the newest waiting for the encoder.
    Queued,
    /// Over the rate cap: dropped on arrival.
    RateCapped,
    /// Not a frame this preview can encode, or larger than its configured size.
    Refused,
}

/// Counts for a preview, for reporting. Every offered frame is counted once in `offered` and
/// once in one of the outcomes below it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewStats {
    /// Frames offered.
    pub offered: u64,
    /// Frames dropped by the rate cap.
    pub rate_capped: u64,
    /// Frames refused (format, size).
    pub refused: u64,
    /// Queued frames replaced by a newer one before the encoder took them.
    pub replaced: u64,
    /// JPEG frames published.
    pub published: u64,
    /// Frames dropped because no output buffer was free.
    pub no_buffer: u64,
    /// Frames that failed to encode or publish.
    pub failed: u64,
    /// Frames dropped unencoded because nobody took previews then (an output with subscribers).
    pub idle: u64,
    /// Frames whose JPEG did not fit the output's size limit (the quality is lowered after one).
    pub too_big: u64,
    /// JPEG bytes published.
    pub jpeg_bytes: u64,
    /// Encode time summed over published frames, in nanoseconds.
    pub encode_ns: u64,
    /// Readers connected to the output ring now.
    pub readers: usize,
    /// Live windowed preview throughput, in bytes per second (`0` when idle or fewer than two
    /// recent frames).
    pub bytes_per_sec: u64,
    /// Mean published JPEG size over the live window, in bytes (`0` when idle).
    pub avg_frame_bytes: u32,
    /// Live windowed preview publish rate, in milli-fps (`0` when idle).
    pub achieved_fps_milli: u32,
}

/// Fixed-size zero-allocation circular window tracking published preview frames over the last
/// second so live bandwidth (`bytes_per_sec`), mean frame size, and achieved FPS are computed
/// without touching the heap in steady state.
const BW_WINDOW: usize = 128;
const BW_SPAN_NS: u64 = 1_000_000_000;
const BW_STALE_NS: u64 = 1_500_000_000;

#[derive(Debug)]
struct BandwidthWindow {
    origin: std::time::Instant,
    samples: [(u64, u32); BW_WINDOW],
    count: u64,
}

impl BandwidthWindow {
    fn new() -> Self {
        Self {
            origin: std::time::Instant::now(),
            samples: [(0, 0); BW_WINDOW],
            count: 0,
        }
    }

    fn now_ns(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }

    fn push(&mut self, bytes: u32) {
        let now = self.now_ns();
        self.samples[(self.count % BW_WINDOW as u64) as usize] = (now, bytes);
        self.count += 1;
    }

    /// Returns `(bytes_per_sec, avg_frame_bytes, achieved_fps_milli)` over recent samples.
    fn metrics(&self) -> (u64, u32, u32) {
        let total = self.count.min(BW_WINDOW as u64) as usize;
        if total == 0 {
            return (0, 0, 0);
        }
        let now = self.now_ns();
        let newest = self.samples[((self.count - 1) % BW_WINDOW as u64) as usize];
        if now.saturating_sub(newest.0) > BW_STALE_NS {
            return (0, 0, 0);
        }
        let cutoff = newest.0.saturating_sub(BW_SPAN_NS);
        // Walk backwards from newest to oldest while samples fall inside the 1s window.
        let mut oldest_t = newest.0;
        let mut in_window = 0usize;
        let mut total_bytes = 0u64;
        let mut oldest_bytes = 0u32;
        for back in 0..total {
            let idx = ((self.count - 1 - back as u64) % BW_WINDOW as u64) as usize;
            let (t, b) = self.samples[idx];
            if back > 0 && t < cutoff {
                // Keep at least two samples when the stream is slower than 1 fps (but still fresh).
                if in_window >= 2 {
                    break;
                }
            }
            oldest_t = t;
            oldest_bytes = b;
            total_bytes += u64::from(b);
            in_window += 1;
        }
        let avg_bytes = (total_bytes / in_window as u64) as u32;
        if in_window < 2 {
            return (0, avg_bytes, 0);
        }
        let span_ns = newest.0.saturating_sub(oldest_t);
        if span_ns == 0 {
            return (0, avg_bytes, 0);
        }
        // Exclude the oldest sample's bytes from the interval sum to match `(in_window - 1)`
        // inter-frame periods without fencepost bias.
        let span_bytes = total_bytes.saturating_sub(u64::from(oldest_bytes));
        let bytes_per_sec = (u128::from(span_bytes) * 1_000_000_000 / u128::from(span_ns))
            .min(u128::from(u64::MAX)) as u64;
        let achieved_fps_milli = (u128::from((in_window - 1) as u64) * 1_000_000_000_000
            / u128::from(span_ns))
        .min(u128::from(u32::MAX)) as u32;
        (bytes_per_sec, avg_bytes, achieved_fps_milli)
    }
}

/// The state the offering thread and the worker share.
#[derive(Debug)]
struct Shared<M, K> {
    state: Mutex<State<M, K>>,
    wake: Condvar,
    /// Immutable source size bounds from [`PreviewConfig`], checked lock-free on the idle path.
    max_width: u32,
    max_height: u32,
    /// Whether the worker's output currently wants frames (`true` for a ring output,
    /// `subscribers > 0` for Orion). While `false`, `offer_held_meta` drops frames lock-free
    /// without sharing buffers or waking the worker thread.
    wanted: AtomicBool,
    /// Valid frames dropped lock-free while `wanted == false` (counted in `offered` and `idle`).
    idle_fast: AtomicU64,
    /// Invalid frames refused lock-free (counted in `offered` and `refused`).
    refused_fast: AtomicU64,
    /// Valid frames dropped lock-free by the rate cap (counted in `offered` and `rate_capped`).
    rate_capped_fast: AtomicU64,
    /// Lock-free mirror of `state.cap.next_due_ns` (`0` = not yet initialized / first frame due).
    next_due_ns: AtomicU64,
    /// Lock-free mirror of `state.cap.tolerance_ns`.
    tolerance_ns: AtomicU64,
}

#[derive(Debug)]
struct State<M, K> {
    /// The newest frame not yet taken by the worker, with what keeps it alive.
    latest: Option<(FrameLease<M>, K, FrameMeta)>,
    /// Readers handed to the worker, to be accepted between frames.
    #[cfg(target_os = "linux")]
    attach: Vec<UnixStream>,
    cap: RateCap,
    max_width: u32,
    max_height: u32,
    pending_scale_width: Option<u32>,
    pending_quality: Option<u8>,
    closing: bool,
    stats: PreviewStats,
    bw: BandwidthWindow,
}

/// A camera preview: offer frames, attach readers, read JPEG frames from the ring.
///
/// Dropping it stops the worker thread and closes the output ring for its readers.
///
/// `K` is what a frame must keep alive while the preview holds it: `()` for in-process frames,
/// the reader's `styx_socket::Frame` for frames read from a shared ring.
#[derive(Debug)]
pub struct Preview<M: Send + Sync + 'static, K: Send + 'static = ()> {
    shared: Arc<Shared<M, K>>,
    worker: Option<JoinHandle<()>>,
}

impl<M: Send + Sync + 'static, K: Send + 'static> Preview<M, K> {
    /// A preview with `config`, its output ring made and its worker thread started.
    ///
    /// # Errors
    ///
    /// [`PreviewError::Config`] for a value out of range, [`PreviewError::Ring`] if the ring can't
    /// be made, [`PreviewError::Thread`] if the thread can't start.
    #[cfg(target_os = "linux")]
    pub fn new(config: PreviewConfig) -> Result<Self, PreviewError> {
        check(&config)?;
        let (jpeg_width, jpeg_height) = config.jpeg_size();
        let capacity = jpeg_capacity(jpeg_width, jpeg_height);
        let producer = Producer::new(ProducerConfig {
            payload: capacity,
            buffers: config.buffers,
            history: config.history,
        })
        .map_err(PreviewError::Ring)?;
        let output = worker::Ring {
            producer,
            encoder: JpegEncoder::new(config.quality),
            scale: scale::Downscale::new(
                config.scale_width as usize,
                config.max_width as usize,
                config.max_height as usize,
            ),
            capacity,
        };
        Self::start(&config, false, move || output)
    }

    /// A preview published as the Orion topic `target` (see the `topic` module): one sample per
    /// JPEG, a [`PreviewHeader`] then the JPEG, encoded only while the topic has subscribers.
    /// Returns at once; the preview's thread connects, and keeps trying until it is dropped.
    /// [`Self::attach`] does nothing on it.
    ///
    /// # Errors
    ///
    /// [`PreviewError::Config`] for a value out of range (`target.max_bytes` above
    /// [`MAX_JPEG_BYTES`] or zero included), [`PreviewError::Thread`] if the thread can't start.
    #[cfg(feature = "orion")]
    pub fn orion(config: PreviewConfig, target: OrionTarget) -> Result<Self, PreviewError> {
        check(&config)?;
        if !(1..=MAX_JPEG_BYTES).contains(&target.max_bytes) {
            return Err(PreviewError::Config("max_bytes is 1 to 98304"));
        }
        if ::orion::types::TopicName::new(&target.topic).is_err() {
            return Err(PreviewError::Config(
                "the topic name is 1 to 63 of A-Z a-z 0-9 . _ - :",
            ));
        }
        let scale = scale::Downscale::new(
            config.scale_width as usize,
            config.max_width as usize,
            config.max_height as usize,
        );
        let quality = config.quality;
        Self::start(&config, false, move || {
            topic::OrionOut::new(target, quality, scale)
        })
    }

    /// The shared state and the worker thread, which makes its output with `make` (an output
    /// need not be `Send`: it lives on that thread).
    #[cfg(any(target_os = "linux", feature = "orion"))]
    fn start<O: worker::Output>(
        config: &PreviewConfig,
        initially_wanted: bool,
        make: impl FnOnce() -> O + Send + 'static,
    ) -> Result<Self, PreviewError> {
        let cap = RateCap::new(config.max_fps);
        let tolerance_ns = cap.tolerance_ns();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                latest: None,
                #[cfg(target_os = "linux")]
                attach: Vec::new(),
                cap,
                max_width: config.max_width,
                max_height: config.max_height,
                pending_scale_width: None,
                pending_quality: None,
                closing: false,
                stats: PreviewStats::default(),
                bw: BandwidthWindow::new(),
            }),
            wake: Condvar::new(),
            max_width: config.max_width,
            max_height: config.max_height,
            wanted: AtomicBool::new(initially_wanted),
            idle_fast: AtomicU64::new(0),
            refused_fast: AtomicU64::new(0),
            rate_capped_fast: AtomicU64::new(0),
            next_due_ns: AtomicU64::new(0),
            tolerance_ns: AtomicU64::new(tolerance_ns),
        });
        let worker = thread::Builder::new()
            .name("styx-preview".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || worker::run(&shared, make())
            })
            .map_err(PreviewError::Thread)?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// Offers a frame, keeping `keep` alive for as long as the preview holds the frame. Returns at
    /// once: the frame's rate cap is checked, and a share of the frame (no copy) becomes the newest
    /// one waiting, replacing any older one (and its `keep`).
    pub fn offer_held(&self, keep: K, frame: &FrameLease<M>) -> Offer {
        self.offer_held_meta(keep, frame, FrameMeta::default())
    }

    /// Whether the preview output currently wants frames (lock-free atomic load).
    #[must_use]
    pub fn is_wanted(&self) -> bool {
        self.shared.wanted.load(Ordering::Acquire)
    }

    /// Whether the preview output currently has viewers AND a frame at `timestamp_ns` is due
    /// under the rate cap (lock-free atomic loads). Callers on high-rate capture/ISP threads can
    /// skip taking a `FrameLease::share()` on idle or rate-capped frames while still recording
    /// stats lock-free via [`Self::offer_held_meta`].
    #[must_use]
    pub fn wants_at(&self, timestamp_ns: u64) -> bool {
        if !self.shared.wanted.load(Ordering::Acquire) {
            return false;
        }
        let due = self.shared.next_due_ns.load(Ordering::Acquire);
        if due != 0 {
            let tol = self.shared.tolerance_ns.load(Ordering::Relaxed);
            if timestamp_ns.saturating_add(tol) < due {
                return false;
            }
        }
        true
    }

    /// [`Self::offer_held`], with what the camera says about the frame for the preview's header.
    pub fn offer_held_meta(&self, keep: K, frame: &FrameLease<M>, meta: FrameMeta) -> Offer {
        let format = frame.format();
        let fits = format.resolution.width.get() <= self.shared.max_width
            && format.resolution.height.get() <= self.shared.max_height;
        if !fits || !accepts(format.code) {
            self.shared.refused_fast.fetch_add(1, Ordering::Relaxed);
            return Offer::Refused;
        }
        if !self.shared.wanted.load(Ordering::Acquire) {
            self.shared.idle_fast.fetch_add(1, Ordering::Relaxed);
            return Offer::Queued;
        }
        let ts = frame.timestamp_ns();
        let due = self.shared.next_due_ns.load(Ordering::Acquire);
        if due != 0 {
            let tol = self.shared.tolerance_ns.load(Ordering::Relaxed);
            if ts.saturating_add(tol) < due {
                self.shared.rate_capped_fast.fetch_add(1, Ordering::Relaxed);
                return Offer::RateCapped;
            }
        }
        let replaced = {
            let mut state = lock(&self.shared.state);
            state.stats.offered += 1;
            if !state.cap.admit(ts) {
                state.stats.rate_capped += 1;
                return Offer::RateCapped;
            }
            if let Some(next_due) = state.cap.next_due_ns() {
                self.shared
                    .next_due_ns
                    .store(next_due.max(1), Ordering::Release);
            }
            let prev = state.latest.replace((frame.share(), keep, meta));
            if prev.is_some() {
                state.stats.replaced += 1;
            }
            prev
        };
        // Drop any replaced FrameLease/keep outside the mutex so the worker thread is never
        // blocked during buffer release.
        drop(replaced);
        self.shared.wake.notify_one();
        Offer::Queued
    }

    /// Hands a reader's socket to the output ring. The worker runs the handshake between frames
    /// (the reader must be connecting on its end, see `styx_socket::Reader::connect`); a reader
    /// that does not answer holds the worker for up to five seconds.
    #[cfg(target_os = "linux")]
    pub fn attach(&self, socket: UnixStream) {
        let mut state = lock(&self.shared.state);
        state.attach.push(socket);
        self.shared.wanted.store(true, Ordering::Release);
        drop(state);
        self.shared.wake.notify_one();
    }

    /// Counts, now.
    pub fn stats(&self) -> PreviewStats {
        let state = lock(&self.shared.state);
        let mut stats = state.stats;
        let idle_fast = self.shared.idle_fast.load(Ordering::Relaxed);
        let refused_fast = self.shared.refused_fast.load(Ordering::Relaxed);
        let rate_capped_fast = self.shared.rate_capped_fast.load(Ordering::Relaxed);
        stats.offered = stats
            .offered
            .saturating_add(idle_fast + refused_fast + rate_capped_fast);
        stats.idle = stats.idle.saturating_add(idle_fast);
        stats.refused = stats.refused.saturating_add(refused_fast);
        stats.rate_capped = stats.rate_capped.saturating_add(rate_capped_fast);
        let (bytes_per_sec, avg_frame_bytes, achieved_fps_milli) = state.bw.metrics();
        stats.bytes_per_sec = bytes_per_sec;
        stats.avg_frame_bytes = avg_frame_bytes;
        stats.achieved_fps_milli = achieved_fps_milli;
        stats
    }

    /// The interval the rate cap enforces, in nanoseconds.
    pub fn interval_ns(&self) -> u64 {
        lock(&self.shared.state).cap.interval_ns()
    }

    /// Updates runtime preview pacing (`max_fps`), downscale target width (`scale_width`, `0` =
    /// no downscale), and/or JPEG `quality` (`1..=100`) without restarting the preview or
    /// dropping connected subscribers.
    ///
    /// # Errors
    ///
    /// [`PreviewError::Config`] if `max_fps` is not finite and positive or `quality` is outside
    /// `1..=100`.
    pub fn set_params(
        &self,
        max_fps: Option<f64>,
        scale_width: Option<u32>,
        quality: Option<u8>,
    ) -> Result<(), PreviewError> {
        if let Some(fps) = max_fps
            && !(fps.is_finite() && fps > 0.0)
        {
            return Err(PreviewError::Config(
                "max_fps must be finite and above zero",
            ));
        }
        if let Some(q) = quality
            && !(1..=100).contains(&q)
        {
            return Err(PreviewError::Config("quality is 1 to 100"));
        }
        let mut state = lock(&self.shared.state);
        if let Some(fps) = max_fps {
            let cap = RateCap::new(fps);
            self.shared
                .tolerance_ns
                .store(cap.tolerance_ns(), Ordering::Relaxed);
            self.shared.next_due_ns.store(0, Ordering::Release);
            state.cap = cap;
        }
        if let Some(w) = scale_width {
            state.pending_scale_width = Some(w);
        }
        if let Some(q) = quality {
            state.pending_quality = Some(q);
        }
        let wake = scale_width.is_some() || quality.is_some();
        drop(state);
        if wake {
            self.shared.wake.notify_one();
        }
        Ok(())
    }
}

impl<M: Send + Sync + 'static> Preview<M, ()> {
    /// Offers a frame that needs nothing kept alive beyond the frame itself (see
    /// [`Preview::offer_held`]).
    pub fn offer(&self, frame: &FrameLease<M>) -> Offer {
        self.offer_held((), frame)
    }

    /// [`Self::offer`], with what the camera says about the frame for the preview's header.
    pub fn offer_meta(&self, frame: &FrameLease<M>, meta: FrameMeta) -> Offer {
        self.offer_held_meta((), frame, meta)
    }
}

impl<M: Send + Sync + 'static, K: Send + 'static> Drop for Preview<M, K> {
    fn drop(&mut self) {
        lock(&self.shared.state).closing = true;
        self.shared.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// The values a preview of any output refuses.
#[cfg(any(target_os = "linux", feature = "orion"))]
fn check(config: &PreviewConfig) -> Result<(), PreviewError> {
    if config.max_width == 0 || config.max_height == 0 {
        return Err(PreviewError::Config("the largest frame has no pixels"));
    }
    if !(config.max_fps.is_finite() && config.max_fps > 0.0) {
        return Err(PreviewError::Config(
            "max_fps must be finite and above zero",
        ));
    }
    if !(1..=100).contains(&config.quality) {
        return Err(PreviewError::Config("quality is 1 to 100"));
    }
    Ok(())
}

/// The payload of one output buffer for frames up to `width` by `height`: three bytes per pixel
/// covers a JPEG at any quality with room to spare.
#[cfg(target_os = "linux")]
fn jpeg_capacity(width: u32, height: u32) -> usize {
    (width as usize * height as usize * 3).max(1) + 4096
}

fn lock<M, K>(state: &Mutex<State<M, K>>) -> MutexGuard<'_, State<M, K>> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
