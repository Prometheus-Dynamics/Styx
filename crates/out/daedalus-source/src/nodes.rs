//! `styx.source`, `styx.second`, and `styx.stereo_source` nodes exported as a Daedalus CPU
//! `cdylib` plugin.

use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_cpu_author::{Ctx, Fault};
use daedalus_registry::NodeRecord;
use styx_daedalus::{PairedFeed, StereoFeed, StyxFrame, fault, latest_value, next_value};
use styx_socket::{ReadError, Reader};

use crate::mjpeg::{HttpUrl, MjpegClient, OutputFormat};

/// How long after a try that failed at once the next one is. A camera's socket is on this machine,
/// so a try costs next to nothing, and the camera is back within this of its service.
const RETRY: Duration = Duration::from_millis(250);
/// A try that took this long held the graph's step, so those after it are further and further apart.
const SLOW: Duration = Duration::from_millis(100);
/// How far apart, at most (Styx failure rule: never give up, capped at 5 to 10 s).
const RETRY_CAP: Duration = Duration::from_secs(5);

struct Backoff {
    delay: Duration,
    next_try: Option<Instant>,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            delay: RETRY,
            next_try: None,
        }
    }
}

impl Backoff {
    fn reset(&mut self) {
        self.delay = RETRY;
        self.next_try = None;
    }

    /// After a try that failed, having taken `took`.
    fn schedule(&mut self, took: Duration) {
        if took < SLOW {
            self.delay = RETRY;
            self.next_try = Some(Instant::now() + RETRY);
            return;
        }
        let wait = self.delay;
        self.next_try = Some(Instant::now() + wait);
        self.delay = (wait * 2).min(RETRY_CAP);
    }

    /// Waits for the next try, for a step's `wait_ms` at most. Whether it is time for it: a step
    /// with no camera waits as one with no frame does.
    fn ready(&self, wait_ms: u64) -> bool {
        let Some(at) = self.next_try else {
            return true;
        };
        let left = at.saturating_duration_since(Instant::now());
        let wait = left.min(Duration::from_millis(step_wait_ms(wait_ms)));
        std::thread::sleep(wait);
        wait == left
    }
}

/// How long a camera's service may take to answer a connection. It answers at once; the graph's
/// step waits on this, so one that does not is tried again later.
const ANSWER: Duration = Duration::from_secs(1);

/// Reads from `feed`, waiting up to a step's `wait_ms` for something to read.
fn read_or_wait<F, T>(
    feed: &mut F,
    wait_ms: u64,
    mut read: impl FnMut(&mut F) -> Result<Option<T>, ReadError>,
    wait: impl Fn(&mut F, Duration) -> std::io::Result<()>,
) -> Result<Option<T>, ReadError> {
    if let Some(got) = read(feed)? {
        return Ok(Some(got));
    }
    let deadline = Instant::now() + Duration::from_millis(step_wait_ms(wait_ms));
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        let _ = wait(feed, deadline - now);
        if let Some(got) = read(feed)? {
            return Ok(Some(got));
        }
    }
}

fn connect_reader(path: &str) -> Option<Reader> {
    let stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(ANSWER)).ok()?;
    Reader::connect(stream).ok()
}

fn is_immediate_reconnect(err: &ReadError) -> bool {
    err.is_reconfigured() || matches!(err, ReadError::PoolChanged { .. })
}

/// Configuration for [`SOURCE_NODE`] (`styx.source`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("styx:source_config")]
pub struct SourceConfig {
    /// Path to the primary Styx frame socket (`isp0` or `raw`).
    #[port(
        default = "",
        description = "Path to the primary Styx frame socket (e.g. isp0 or raw)"
    )]
    pub socket: String,
    /// Optional path to the companion `isp1` frame socket. Empty uses single-stream mode;
    /// non-empty pairs `isp0` and `isp1` by frame id via `PairedFeed` (`styx:frame_second` v1).
    #[port(
        default = "",
        description = "Optional path to the companion isp1 frame socket for paired delivery"
    )]
    pub second_socket: String,
    /// When `true` (default), takes the newest frame (`latest_value`, skipping stale frames);
    /// when `false`, delivers every queued frame in FIFO order (`next_value`).
    #[port(
        default = true,
        description = "Deliver newest frame (true) or every queued frame in order (false)"
    )]
    pub latest: bool,
    /// Bounded wait on the ring doorbell in milliseconds when no frame is immediately ready. The
    /// doorbell ends the wait as soon as a frame comes, so a longer bound adds no delay. Zero is
    /// the default bound: a host that steps the graph in a loop must not spin a core.
    #[port(
        default = 20,
        min = 0,
        max = 5000,
        step = 1,
        unit = "ms",
        description = "Max ring doorbell wait when no frame is ready (0 = the default, 20)"
    )]
    pub wait_ms: u64,
}

/// The default `wait_ms` of the sources: above one 60 fps frame period (16.67 ms) so a 60 fps
/// stream wakes on the doorbell in a single step instead of timing out 0.67 ms early and doubling
/// the host step rate to 120/s. The doorbell wakes immediately on arrival, so 20 ms adds zero
/// latency at 60 fps or 120 fps.
const DEFAULT_WAIT_MS: u64 = 20;

/// The wait a step makes: `wait_ms`, or the default for 0. A source never returns at once with
/// nothing, since a host that steps the graph in a loop would then spin a core (DEV-ROUND-1:
/// 1.84 M steps/s, a whole core of Raze #2).
const fn step_wait_ms(wait_ms: u64) -> u64 {
    if wait_ms == 0 {
        DEFAULT_WAIT_MS
    } else {
        wait_ms
    }
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self {
            socket: String::new(),
            second_socket: String::new(),
            latest: true,
            wait_ms: DEFAULT_WAIT_MS,
        }
    }
}

enum Feed {
    Single(Box<Reader>),
    Paired(Box<PairedFeed>),
}

struct Connected {
    socket: String,
    second_socket: String,
    feed: Feed,
    /// Ring entry sequence number of the last emitted frame on this connection.
    last_ring_seq: Option<u64>,
    last_paired: u64,
    last_second_missing: u64,
}

/// Persistent per-node state for [`SOURCE_NODE`] (`styx.source`).
///
/// Holds the live shared-ring reader(s) across ticks so steady-state frame reads perform zero
/// pixel copies and zero heap allocations. Dropping this state closes the reader(s) and releases
/// all ring holds immediately.
#[derive(Default)]
pub struct SourceState {
    connected: Option<Connected>,
    backoff: Backoff,
    /// `(id, timestamp_ns)` of the last frame emitted on the active socket path, preventing
    /// `Start::Newest` from re-emitting an already-delivered frame across a reconnect.
    last_emitted_frame: Option<(u64, u64)>,
}

impl std::fmt::Debug for SourceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceState")
            .field("connected", &self.connected.is_some())
            .field("retry_delay", &self.backoff.delay)
            .finish_non_exhaustive()
    }
}

impl SourceState {
    fn connect(&mut self, config: &SourceConfig) -> bool {
        if !self.backoff.ready(config.wait_ms) {
            return false;
        }
        let began = Instant::now();
        let Some(reader0) = connect_reader(&config.socket) else {
            self.backoff.schedule(began.elapsed());
            return false;
        };
        let feed = if config.second_socket.is_empty() {
            Feed::Single(Box::new(reader0))
        } else {
            let Some(reader1) = connect_reader(&config.second_socket) else {
                self.backoff.schedule(began.elapsed());
                return false;
            };
            Feed::Paired(Box::new(PairedFeed::new(reader0, reader1)))
        };
        self.backoff.reset();
        self.connected = Some(Connected {
            socket: config.socket.clone(),
            second_socket: config.second_socket.clone(),
            feed,
            last_ring_seq: None,
            last_paired: 0,
            last_second_missing: 0,
        });
        true
    }
}

/// Reads the next/latest frame from a Styx camera frame socket (single or paired `isp0`+`isp1`)
/// as a zero-copy `styx:frame` foreign handle.
#[node(
    id = "styx.source",
    label = "Camera Input",
    summary = "Read frames from a Styx camera socket with zero copies",
    inputs(config = SourceConfig),
    outputs(frame),
    state(SourceState),
    metrics(
        delivered = "count",
        paired = "count",
        second_missing = "count",
        reconnects = "count"
    )
)]
fn source(
    config: &SourceConfig,
    state: &mut SourceState,
    ctx: &Ctx,
) -> Result<Option<StyxFrame>, Fault> {
    if config.socket.is_empty() {
        return Err(Fault {
            code: fault::FaultCode::Other as u32,
            reason: "styx.source: socket path is empty",
        });
    }

    // Reconnect immediately if config paths were patched at run time.
    let path_changed = state.connected.as_ref().is_some_and(|conn| {
        conn.socket != config.socket || conn.second_socket != config.second_socket
    });
    if path_changed {
        state.connected = None;
        state.last_emitted_frame = None;
        state.backoff.reset();
    }

    if state.connected.is_none() && !state.connect(config) {
        return Ok(None);
    }

    let read_once = |feed: &mut Feed, latest: bool| -> Result<Option<StyxFrame>, ReadError> {
        match feed {
            Feed::Single(reader) => {
                if latest {
                    latest_value(reader)
                } else {
                    next_value(reader)
                }
            }
            Feed::Paired(paired) => {
                if latest {
                    paired.latest_value()
                } else {
                    paired.next_value()
                }
            }
        }
    };

    let wait_once = |feed: &mut Feed, timeout: Duration| match feed {
        Feed::Single(reader) => reader.wait(Some(timeout)).map(|_| ()),
        Feed::Paired(paired) => paired.wait(Some(timeout)),
    };

    let conn = state.connected.as_mut().expect("connected above");
    let mut last_ring_seq = conn.last_ring_seq;
    let mut last_emitted_frame = state.last_emitted_frame;
    let result = read_or_wait(
        &mut conn.feed,
        config.wait_ms,
        |feed| loop {
            let Some(frame) = read_once(feed, config.latest)? else {
                return Ok(None);
            };
            let ring_seq = frame.ring_seq();
            let id_ts = (frame.id(), frame.timestamp_ns());
            let duplicate = match last_ring_seq {
                Some(prev_seq) => ring_seq.is_some_and(|seq| seq <= prev_seq),
                None => last_emitted_frame.is_some_and(|prev| prev == id_ts),
            };
            if duplicate {
                drop(frame);
                continue;
            }
            if let Some(seq) = ring_seq {
                last_ring_seq = Some(seq);
            }
            last_emitted_frame = Some(id_ts);
            return Ok(Some(frame));
        },
        wait_once,
    );
    conn.last_ring_seq = last_ring_seq;
    state.last_emitted_frame = last_emitted_frame;

    match result {
        Ok(Some(frame)) => {
            ctx.metric(SourceMetric::Delivered, 1);
            if let Feed::Paired(paired) = &conn.feed {
                let stats = paired.stats();
                let dp = stats.paired.saturating_sub(conn.last_paired);
                let dm = stats
                    .second_missing
                    .saturating_sub(conn.last_second_missing);
                conn.last_paired = stats.paired;
                conn.last_second_missing = stats.second_missing;
                if dp > 0 {
                    ctx.metric(SourceMetric::Paired, dp);
                }
                if dm > 0 {
                    ctx.metric(SourceMetric::SecondMissing, dm);
                }
            }
            Ok(Some(frame))
        }
        Ok(None) => Ok(None),
        Err(err) => {
            let immediate = is_immediate_reconnect(&err);
            state.connected = None;
            ctx.metric(SourceMetric::Reconnects, 1);
            if immediate {
                state.backoff.reset();
                // Try reattaching immediately when the producer reconfigured in place.
                let _ = state.connect(config);
            } else {
                state.backoff.schedule(Duration::ZERO);
            }
            Ok(None)
        }
    }
}

/// Extracts the paired `isp1` companion frame from a `styx:frame` (zero copies).
#[node(
    id = "styx.second",
    label = "Second Stream",
    summary = "Extract the paired isp1 companion frame without copying",
    inputs(frame),
    outputs(second)
)]
fn second(frame: &StyxFrame) -> Option<StyxFrame> {
    frame.second()
}

/// Default maximum timestamp skew for stereo pairing: 0, the limit follows the streams (half the
/// faster camera's frame period plus its own stamp jitter, `StereoFeed::max_skew_ns`). A fixed
/// limit under half that period (the old 4 ms beside a 120 fps camera's 4.17) refuses pairs as
/// close as the cameras can give.
const DEFAULT_MAX_SKEW_NS: u64 = 0;

/// Configuration for [`STEREO_SOURCE_NODE`] (`styx.stereo_source`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("styx:stereo_source_config")]
pub struct StereoSourceConfig {
    /// Path to the left camera's Styx frame socket (`isp0`, `isp1`, or `raw`).
    #[port(
        default = "",
        description = "Path to the left camera Styx frame socket"
    )]
    pub left_socket: String,
    /// Path to the right camera's Styx frame socket (`isp0`, `isp1`, or `raw`).
    #[port(
        default = "",
        description = "Path to the right camera Styx frame socket"
    )]
    pub right_socket: String,
    /// Maximum allowed `|t_left - t_right|` timestamp skew in nanoseconds to form a stereo pair.
    /// 0 (the default) follows the streams: half the faster camera's measured frame period plus
    /// its own stamp jitter, at most 20 ms (4 ms until a period is measured). The limit in force
    /// is the `max_skew_ns` metric.
    #[port(
        default = 0,
        min = 0,
        max = 500_000_000,
        step = 100_000,
        unit = "ns",
        description = "Max timestamp skew between left and right frames to form a stereo pair (0 = half the faster camera's frame period plus its jitter, at most 20 ms)"
    )]
    pub max_skew_ns: u64,
    /// When `true` (default), drops stale frames and delivers the newest aligned stereo pair;
    /// when `false`, delivers aligned stereo pairs in FIFO order.
    #[port(
        default = true,
        description = "Deliver newest aligned stereo pair (true) or every pair in FIFO order (false)"
    )]
    pub latest: bool,
    /// Bounded wait on the ring doorbells in milliseconds when no aligned pair is immediately
    /// ready. A doorbell ends the wait as soon as a frame comes. Zero is the default bound.
    #[port(
        default = 20,
        min = 0,
        max = 5000,
        step = 1,
        unit = "ms",
        description = "Max ring doorbell wait when no stereo pair is ready (0 = the default, 20)"
    )]
    pub wait_ms: u64,
    /// Partner frames each camera keeps frames waiting for (1 to 4). One pairs a partner that
    /// comes less than one of its frame periods late; a partner that skips frames needs 2. Each
    /// partner frame waited for keeps up to two frames, either side of its expected time, so the
    /// frame nearest the partner is kept even when its stamps are uneven (a USB camera's). Each
    /// waiting frame is a buffer held on that camera's ring, so the frames that wait are fitted
    /// to the ring's hold room, a partner frame's second frame given up first: the
    /// `left_wait_frames` and `right_wait_frames` metrics say how many, `history_clamped` when
    /// the room cut them.
    #[port(
        default = 1,
        min = 1,
        max = 4,
        step = 1,
        description = "Partner frames each camera keeps frames waiting for (2 for a partner that skips frames; up to two ring buffers held each, fitted to the ring)"
    )]
    pub history: u64,
}

impl Default for StereoSourceConfig {
    fn default() -> Self {
        Self {
            left_socket: String::new(),
            right_socket: String::new(),
            max_skew_ns: DEFAULT_MAX_SKEW_NS,
            latest: true,
            wait_ms: DEFAULT_WAIT_MS,
            history: 1,
        }
    }
}

struct ConnectedStereo {
    left_socket: String,
    right_socket: String,
    feed: StereoFeed,
    /// Ring entry sequence numbers of the last emitted stereo pair on this connection.
    last_left_ring_seq: Option<u64>,
    last_right_ring_seq: Option<u64>,
    last_left_dropped: u64,
    last_right_dropped: u64,
    last_superseded: u64,
    /// The jitter sums and counts already reported, per camera.
    last_jitter: [(u64, u64); 2],
}

/// Persistent per-node state for [`STEREO_SOURCE_NODE`] (`styx.stereo_source`).
///
/// Holds the live left and right shared-ring readers across ticks so steady-state stereo pairing
/// performs zero pixel copies and zero heap allocations. Dropping this state closes both readers
/// and releases all ring holds immediately.
#[derive(Default)]
pub struct StereoSourceState {
    connected: Option<ConnectedStereo>,
    backoff: Backoff,
    /// `((left_id, left_ts), (right_id, right_ts))` of the last stereo pair emitted on the active
    /// socket paths, preventing `Start::Newest` from re-emitting an already-delivered pair across
    /// a reconnect.
    last_emitted_pair: Option<((u64, u64), (u64, u64))>,
}

impl std::fmt::Debug for StereoSourceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StereoSourceState")
            .field("connected", &self.connected.is_some())
            .field("retry_delay", &self.backoff.delay)
            .finish_non_exhaustive()
    }
}

impl StereoSourceState {
    fn connect(&mut self, config: &StereoSourceConfig) -> bool {
        if !self.backoff.ready(config.wait_ms) {
            return false;
        }
        let began = Instant::now();
        let Some(reader_l) = connect_reader(&config.left_socket) else {
            self.backoff.schedule(began.elapsed());
            return false;
        };
        let Some(reader_r) = connect_reader(&config.right_socket) else {
            self.backoff.schedule(began.elapsed());
            return false;
        };
        self.backoff.reset();
        self.connected = Some(ConnectedStereo {
            left_socket: config.left_socket.clone(),
            right_socket: config.right_socket.clone(),
            feed: StereoFeed::new(reader_l, reader_r, config.max_skew_ns),
            last_left_ring_seq: None,
            last_right_ring_seq: None,
            last_left_dropped: 0,
            last_right_dropped: 0,
            last_superseded: 0,
            last_jitter: [(0, 0); 2],
        });
        true
    }
}

/// Reads timestamp-paired `(left, right)` frames from two Styx camera frame sockets within
/// `max_skew_ns` as zero-copy `styx:frame` foreign handles.
#[node(
    id = "styx.stereo_source",
    label = "Stereo Camera Input",
    summary = "Read timestamp-paired left and right frames from two Styx camera sockets with zero copies",
    inputs(config = StereoSourceConfig),
    outputs(left, right),
    state(StereoSourceState),
    metrics(
        delivered = "count",
        left_dropped = "count",
        right_dropped = "count",
        superseded = "count",
        skew_ns = "ns",
        reconnects = "count",
        left_reconnects = "count",
        right_reconnects = "count",
        left_cut_off = "count",
        right_cut_off = "count",
        left_jitter_ns = "ns",
        right_jitter_ns = "ns",
        max_skew_ns = "ns",
        left_wait_frames = "count",
        right_wait_frames = "count",
        history_clamped = "count"
    )
)]
fn stereo_source(
    config: &StereoSourceConfig,
    state: &mut StereoSourceState,
    ctx: &Ctx,
) -> Result<(Option<StyxFrame>, Option<StyxFrame>), Fault> {
    if config.left_socket.is_empty() || config.right_socket.is_empty() {
        return Err(Fault {
            code: fault::FaultCode::Other as u32,
            reason: "styx.stereo_source: left_socket and right_socket must be non-empty",
        });
    }

    let path_changed = state.connected.as_ref().is_some_and(|conn| {
        conn.left_socket != config.left_socket || conn.right_socket != config.right_socket
    });
    if path_changed {
        state.connected = None;
        state.last_emitted_pair = None;
        state.backoff.reset();
    }

    if state.connected.is_none() && !state.connect(config) {
        return Ok((None, None));
    }

    let read_once = |feed: &mut StereoFeed,
                     latest: bool|
     -> Result<Option<(StyxFrame, StyxFrame)>, ReadError> {
        if latest {
            feed.latest_pair()
        } else {
            feed.next_pair()
        }
    };

    let conn = state.connected.as_mut().expect("connected above");
    conn.feed.set_max_skew_ns(config.max_skew_ns);
    conn.feed
        .set_history(usize::try_from(config.history).unwrap_or(usize::MAX));
    let mut last_left_ring_seq = conn.last_left_ring_seq;
    let mut last_right_ring_seq = conn.last_right_ring_seq;
    let mut last_emitted_pair = state.last_emitted_pair;
    let result = read_or_wait(
        &mut conn.feed,
        config.wait_ms,
        |feed| loop {
            let Some((left, right)) = read_once(feed, config.latest)? else {
                return Ok(None);
            };
            let l_seq = left.ring_seq();
            let r_seq = right.ring_seq();
            let pair_id_ts = (
                (left.id(), left.timestamp_ns()),
                (right.id(), right.timestamp_ns()),
            );
            let duplicate = match (last_left_ring_seq, last_right_ring_seq) {
                (Some(prev_l), Some(prev_r)) => {
                    l_seq.is_some_and(|s| s <= prev_l) || r_seq.is_some_and(|s| s <= prev_r)
                }
                _ => last_emitted_pair.is_some_and(|prev| prev == pair_id_ts),
            };
            if duplicate {
                drop((left, right));
                continue;
            }
            if let Some(s) = l_seq {
                last_left_ring_seq = Some(s);
            }
            if let Some(s) = r_seq {
                last_right_ring_seq = Some(s);
            }
            last_emitted_pair = Some(pair_id_ts);
            return Ok(Some((left, right)));
        },
        |feed, timeout| feed.wait(Some(timeout)),
    );
    conn.last_left_ring_seq = last_left_ring_seq;
    conn.last_right_ring_seq = last_right_ring_seq;
    state.last_emitted_pair = last_emitted_pair;

    let stats = conn.feed.stats();
    let dl = stats.left_dropped.saturating_sub(conn.last_left_dropped);
    let dr = stats.right_dropped.saturating_sub(conn.last_right_dropped);
    let ds = stats.superseded.saturating_sub(conn.last_superseded);
    conn.last_left_dropped = stats.left_dropped;
    conn.last_right_dropped = stats.right_dropped;
    conn.last_superseded = stats.superseded;
    if dl > 0 {
        ctx.metric(StereoSourceMetric::LeftDropped, dl);
    }
    if dr > 0 {
        ctx.metric(StereoSourceMetric::RightDropped, dr);
    }
    if ds > 0 {
        ctx.metric(StereoSourceMetric::Superseded, ds);
    }
    // Each camera's frame-time jitter: the mean over the frames measured since the last step.
    let jitter = [
        (stats.left_jitter_sum_ns, stats.left_jitter_samples),
        (stats.right_jitter_sum_ns, stats.right_jitter_samples),
    ];
    for (k, (sum, samples)) in jitter.into_iter().enumerate() {
        let (last_sum, last_samples) = conn.last_jitter[k];
        if let Some(mean) = sum
            .saturating_sub(last_sum)
            .checked_div(samples.saturating_sub(last_samples))
        {
            let metric = if k == 0 {
                StereoSourceMetric::LeftJitterNs
            } else {
                StereoSourceMetric::RightJitterNs
            };
            ctx.metric(metric, mean);
        }
        conn.last_jitter[k] = (sum, samples);
    }

    match result {
        Ok(Some((left, right))) => {
            ctx.metric(StereoSourceMetric::Delivered, 1);
            ctx.metric(StereoSourceMetric::SkewNs, stats.last_skew_ns);
            // The limit and the waiting room in force, beside each pair.
            ctx.metric(StereoSourceMetric::MaxSkewNs, conn.feed.max_skew_ns());
            let (left_room, right_room) = conn.feed.waiting_room();
            ctx.metric(StereoSourceMetric::LeftWaitFrames, left_room as u64);
            ctx.metric(StereoSourceMetric::RightWaitFrames, right_room as u64);
            if conn.feed.history_clamped() {
                ctx.metric(StereoSourceMetric::HistoryClamped, 1);
            }
            Ok((Some(left), Some(right)))
        }
        Ok(None) => Ok((None, None)),
        Err(err) => {
            let immediate = is_immediate_reconnect(&err);
            if let Some(failure) = conn.feed.last_failure() {
                let (reconnect, cut) = if failure.left {
                    (
                        StereoSourceMetric::LeftReconnects,
                        StereoSourceMetric::LeftCutOff,
                    )
                } else {
                    (
                        StereoSourceMetric::RightReconnects,
                        StereoSourceMetric::RightCutOff,
                    )
                };
                ctx.metric(reconnect, 1);
                if failure.cut_off {
                    ctx.metric(cut, 1);
                }
            }
            state.connected = None;
            ctx.metric(StereoSourceMetric::Reconnects, 1);
            if immediate {
                state.backoff.reset();
                let _ = state.connect(config);
            } else {
                state.backoff.schedule(Duration::ZERO);
            }
            Ok((None, None))
        }
    }
}

/// Configuration for [`MJPEG_SOURCE_NODE`] (`styx.mjpeg_source`).
#[derive(Clone, Debug, PartialEq, Eq, NodeConfig, Type)]
#[type_key("styx:mjpeg_source_config")]
pub struct MjpegSourceConfig {
    /// HTTP/1.1 MJPEG stream URL (e.g. `http://host:5800` or `http://host:1182/stream.mjpg`).
    #[port(
        default = "",
        description = "HTTP/1.1 MJPEG stream URL (multipart/x-mixed-replace or JPEG snapshot)"
    )]
    pub url: String,
    /// Decoded pixel format: `"grey"` (`GREY`, default for fast vision) or `"rgb24"` (`RG24`).
    #[port(
        default = "grey",
        description = "Decoded output format: \"grey\" (default) or \"rgb24\""
    )]
    pub output_format: String,
    /// When `true` (default), drops older decoded frames and delivers the newest frame; when
    /// `false`, delivers decoded frames in FIFO order.
    #[port(
        default = true,
        description = "Deliver newest decoded frame (true) or FIFO queue (false)"
    )]
    pub latest: bool,
    /// Bounded wait in milliseconds when no decoded frame is immediately queued. Zero is the
    /// default bound.
    #[port(
        default = 20,
        min = 0,
        max = 5000,
        step = 1,
        unit = "ms",
        description = "Max wait when no decoded frame is ready (0 = the default, 20)"
    )]
    pub wait_ms: u64,
}

impl Default for MjpegSourceConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            output_format: "grey".to_string(),
            latest: true,
            wait_ms: DEFAULT_WAIT_MS,
        }
    }
}

struct ActiveMjpeg {
    url: String,
    raw_format: String,
    format: OutputFormat,
    client: MjpegClient,
    last_dropped: u64,
    last_decode_errors: u64,
    last_reconnects: u64,
}

/// Persistent per-node state for [`MJPEG_SOURCE_NODE`] (`styx.mjpeg_source`).
///
/// Owns the background HTTP reader and JPEG decoder thread. Dropping this state stops and joins
/// the reader thread and releases all pooled frames cleanly.
#[derive(Default)]
pub struct MjpegSourceState {
    active: Option<ActiveMjpeg>,
}

impl std::fmt::Debug for MjpegSourceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MjpegSourceState")
            .field("active", &self.active.is_some())
            .finish_non_exhaustive()
    }
}

/// Reads and decodes frames from a remote HTTP/1.1 MJPEG camera stream into pooled `styx:frame`
/// handles stamped with `CLOCK_MONOTONIC`, never blocking `step()` on network I/O.
#[node(
    id = "styx.mjpeg_source",
    label = "Network Camera Input",
    summary = "Read and decode an HTTP/1.1 MJPEG stream into pooled styx:frame handles",
    inputs(config = MjpegSourceConfig),
    outputs(frame),
    state(MjpegSourceState),
    metrics(
        delivered = "count",
        dropped = "count",
        decode_errors = "count",
        reconnects = "count"
    )
)]
fn mjpeg_source(
    config: &MjpegSourceConfig,
    state: &mut MjpegSourceState,
    ctx: &Ctx,
) -> Result<Option<StyxFrame>, Fault> {
    if config.url.trim().is_empty() {
        return Err(Fault {
            code: fault::FaultCode::Other as u32,
            reason: "styx.mjpeg_source: url is empty",
        });
    }

    // Fast path: skip URL and format parsing (and their String allocations) on steady-state steps
    // while `url` and `output_format` are unchanged.
    let needs_check = state
        .active
        .as_ref()
        .is_none_or(|a| a.url != config.url || a.raw_format != config.output_format);
    if needs_check {
        let format = OutputFormat::parse(&config.output_format).map_err(|reason| Fault {
            code: fault::FaultCode::Other as u32,
            reason,
        })?;
        let restart = state
            .active
            .as_ref()
            .is_none_or(|a| a.url != config.url || a.format != format);
        if restart {
            let parsed_url = HttpUrl::parse(&config.url).map_err(|reason| Fault {
                code: fault::FaultCode::Other as u32,
                reason,
            })?;
            // Drop any previous worker cleanly before starting the replacement.
            state.active = None;
            state.active = Some(ActiveMjpeg {
                url: config.url.clone(),
                raw_format: config.output_format.clone(),
                format,
                client: MjpegClient::start(parsed_url, format),
                last_dropped: 0,
                last_decode_errors: 0,
                last_reconnects: 0,
            });
        } else if let Some(active) = state.active.as_mut() {
            active.raw_format.clone_from(&config.output_format);
        }
    }

    let active = state.active.as_mut().expect("active initialized above");
    let (frame, stats) = active
        .client
        .pop(config.latest, step_wait_ms(config.wait_ms));
    let dd = stats.dropped.saturating_sub(active.last_dropped);
    let de = stats
        .decode_errors
        .saturating_sub(active.last_decode_errors);
    let dr = stats.reconnects.saturating_sub(active.last_reconnects);
    active.last_dropped = stats.dropped;
    active.last_decode_errors = stats.decode_errors;
    active.last_reconnects = stats.reconnects;
    if dd > 0 {
        ctx.metric(MjpegSourceMetric::Dropped, dd);
    }
    if de > 0 {
        ctx.metric(MjpegSourceMetric::DecodeErrors, de);
    }
    if dr > 0 {
        ctx.metric(MjpegSourceMetric::Reconnects, dr);
    }
    if frame.is_some() {
        ctx.metric(MjpegSourceMetric::Delivered, 1);
    }
    Ok(frame)
}

/// Every node exported by `styx-daedalus-source`.
pub const NODES: [&NodeRecord; 4] = [
    &SOURCE_NODE,
    &SECOND_NODE,
    &STEREO_SOURCE_NODE,
    &MJPEG_SOURCE_NODE,
];

daedalus_cpu_plugin::export_nodes!("styx-daedalus-source", NODES);

#[cfg(test)]
mod tests {
    use super::*;

    /// How long the source waits after each of `tries` failed connections to `socket`.
    fn waits(socket: &str, tries: usize) -> Vec<Duration> {
        let config = SourceConfig {
            socket: socket.into(),
            wait_ms: 5000,
            ..SourceConfig::default()
        };
        let mut state = SourceState::default();
        (0..tries)
            .map(|_| {
                assert!(!state.connect(&config), "nobody serves {socket}");
                let next = state.backoff.next_try.expect("another try");
                next.saturating_duration_since(Instant::now())
            })
            .collect()
    }

    #[test]
    fn an_absent_camera_is_tried_at_one_short_interval() {
        for wait in waits("/nowhere/at/all.sock", 6) {
            assert!(wait <= RETRY, "{wait:?}");
        }
    }

    /// A service that takes the connection and says nothing holds the step for its whole wait, so
    /// it is tried less and less often.
    #[test]
    fn a_camera_that_does_not_answer_is_tried_less_and_less() {
        let path = std::env::temp_dir().join(format!("styx-silent-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _silent = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        let got = waits(path.to_str().unwrap(), 2);
        std::fs::remove_file(&path).unwrap();
        assert!(got[1] > RETRY, "{got:?}");
    }
}
