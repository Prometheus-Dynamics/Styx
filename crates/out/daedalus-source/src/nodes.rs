//! `styx.source`, `styx.second`, and `styx.stereo_source` nodes exported as a Daedalus CPU
//! `cdylib` plugin.

use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_cpu_author::{Ctx, Fault};
use daedalus_registry::NodeRecord;
use styx_daedalus::{PairedFeed, StereoFeed, StyxFrame, fault, latest_value, next_value};
use styx_socket::{ReadError, Reader};

/// Initial reconnect delay when a camera socket is absent or refused.
const RETRY_FIRST: Duration = Duration::from_millis(250);
/// Maximum reconnect delay (Styx failure rule: never give up, capped at 5 to 10 s).
const RETRY_CAP: Duration = Duration::from_secs(5);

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
    /// Bounded wait on the ring doorbell in milliseconds when no frame is immediately ready.
    /// Zero polls non-blockingly.
    #[port(
        default = 0,
        min = 0,
        max = 5000,
        unit = "ms",
        description = "Max ring doorbell wait when no frame is ready (0 = non-blocking)"
    )]
    pub wait_ms: u64,
}

impl Default for SourceConfig {
    fn default() -> Self {
        Self {
            socket: String::new(),
            second_socket: String::new(),
            latest: true,
            wait_ms: 0,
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
    last_paired: u64,
    last_second_missing: u64,
}

/// Persistent per-node state for [`SOURCE_NODE`] (`styx.source`).
///
/// Holds the live shared-ring reader(s) across ticks so steady-state frame reads perform zero
/// pixel copies and zero heap allocations. Dropping this state closes the reader(s) and releases
/// all ring holds immediately.
pub struct SourceState {
    connected: Option<Connected>,
    retry_delay: Duration,
    next_try: Option<Instant>,
}

impl std::fmt::Debug for SourceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceState")
            .field("connected", &self.connected.is_some())
            .field("retry_delay", &self.retry_delay)
            .finish_non_exhaustive()
    }
}

impl Default for SourceState {
    fn default() -> Self {
        Self {
            connected: None,
            retry_delay: RETRY_FIRST,
            next_try: None,
        }
    }
}

impl SourceState {
    fn reset_backoff(&mut self) {
        self.retry_delay = RETRY_FIRST;
        self.next_try = None;
    }

    fn schedule_retry(&mut self) {
        let wait = self.retry_delay;
        self.next_try = Some(Instant::now() + wait);
        self.retry_delay = (wait * 2).min(RETRY_CAP);
    }

    fn connect(&mut self, config: &SourceConfig) -> bool {
        if let Some(at) = self.next_try
            && Instant::now() < at
        {
            return false;
        }
        let Ok(stream0) = UnixStream::connect(&config.socket) else {
            self.schedule_retry();
            return false;
        };
        let Ok(reader0) = Reader::connect(stream0) else {
            self.schedule_retry();
            return false;
        };
        let feed = if config.second_socket.is_empty() {
            Feed::Single(Box::new(reader0))
        } else {
            let Ok(stream1) = UnixStream::connect(&config.second_socket) else {
                self.schedule_retry();
                return false;
            };
            let Ok(reader1) = Reader::connect(stream1) else {
                self.schedule_retry();
                return false;
            };
            Feed::Paired(Box::new(PairedFeed::new(reader0, reader1)))
        };
        self.reset_backoff();
        self.connected = Some(Connected {
            socket: config.socket.clone(),
            second_socket: config.second_socket.clone(),
            feed,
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
        state.reset_backoff();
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
        Feed::Single(reader) => {
            let _ = reader.wait(Some(timeout));
        }
        Feed::Paired(paired) => {
            let _ = paired.wait(Some(timeout));
        }
    };

    let conn = state.connected.as_mut().expect("connected above");
    let mut result = read_once(&mut conn.feed, config.latest);
    if matches!(result, Ok(None)) && config.wait_ms > 0 {
        wait_once(&mut conn.feed, Duration::from_millis(config.wait_ms));
        result = read_once(&mut conn.feed, config.latest);
    }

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
            let immediate = err.is_reconfigured() || matches!(err, ReadError::PoolChanged { .. });
            state.connected = None;
            ctx.metric(SourceMetric::Reconnects, 1);
            if immediate {
                state.reset_backoff();
                // Try reattaching immediately when the producer reconfigured in place.
                let _ = state.connect(config);
            } else {
                state.schedule_retry();
            }
            Ok(None)
        }
    }
}

/// Extracts the paired `isp1` companion frame from a `styx:frame` (zero copies).
#[node(
    id = "styx.second",
    summary = "Extract the paired isp1 companion frame without copying",
    inputs(frame),
    outputs(second)
)]
fn second(frame: &StyxFrame) -> Option<StyxFrame> {
    frame.second()
}

/// Default maximum timestamp skew for stereo pairing (4 ms: under half a 120 fps frame period,
/// preventing off-by-one frame mismatches while tolerating normal hardware/PiSP jitter).
const DEFAULT_MAX_SKEW_NS: u64 = 4_000_000;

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
    #[port(
        default = 4_000_000,
        min = 0,
        max = 500_000_000,
        unit = "ns",
        description = "Max timestamp skew between left and right frames to form a stereo pair"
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
    /// ready. Zero polls non-blockingly.
    #[port(
        default = 0,
        min = 0,
        max = 5000,
        unit = "ms",
        description = "Max ring doorbell wait when no stereo pair is ready (0 = non-blocking)"
    )]
    pub wait_ms: u64,
}

impl Default for StereoSourceConfig {
    fn default() -> Self {
        Self {
            left_socket: String::new(),
            right_socket: String::new(),
            max_skew_ns: DEFAULT_MAX_SKEW_NS,
            latest: true,
            wait_ms: 0,
        }
    }
}

struct ConnectedStereo {
    left_socket: String,
    right_socket: String,
    feed: StereoFeed,
    last_left_dropped: u64,
    last_right_dropped: u64,
    last_superseded: u64,
}

/// Persistent per-node state for [`STEREO_SOURCE_NODE`] (`styx.stereo_source`).
///
/// Holds the live left and right shared-ring readers across ticks so steady-state stereo pairing
/// performs zero pixel copies and zero heap allocations. Dropping this state closes both readers
/// and releases all ring holds immediately.
pub struct StereoSourceState {
    connected: Option<ConnectedStereo>,
    retry_delay: Duration,
    next_try: Option<Instant>,
}

impl std::fmt::Debug for StereoSourceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StereoSourceState")
            .field("connected", &self.connected.is_some())
            .field("retry_delay", &self.retry_delay)
            .finish_non_exhaustive()
    }
}

impl Default for StereoSourceState {
    fn default() -> Self {
        Self {
            connected: None,
            retry_delay: RETRY_FIRST,
            next_try: None,
        }
    }
}

impl StereoSourceState {
    fn reset_backoff(&mut self) {
        self.retry_delay = RETRY_FIRST;
        self.next_try = None;
    }

    fn schedule_retry(&mut self) {
        let wait = self.retry_delay;
        self.next_try = Some(Instant::now() + wait);
        self.retry_delay = (wait * 2).min(RETRY_CAP);
    }

    fn connect(&mut self, config: &StereoSourceConfig) -> bool {
        if let Some(at) = self.next_try
            && Instant::now() < at
        {
            return false;
        }
        let Ok(stream_l) = UnixStream::connect(&config.left_socket) else {
            self.schedule_retry();
            return false;
        };
        let Ok(reader_l) = Reader::connect(stream_l) else {
            self.schedule_retry();
            return false;
        };
        let Ok(stream_r) = UnixStream::connect(&config.right_socket) else {
            self.schedule_retry();
            return false;
        };
        let Ok(reader_r) = Reader::connect(stream_r) else {
            self.schedule_retry();
            return false;
        };
        self.reset_backoff();
        self.connected = Some(ConnectedStereo {
            left_socket: config.left_socket.clone(),
            right_socket: config.right_socket.clone(),
            feed: StereoFeed::new(reader_l, reader_r, config.max_skew_ns),
            last_left_dropped: 0,
            last_right_dropped: 0,
            last_superseded: 0,
        });
        true
    }
}

/// Reads timestamp-paired `(left, right)` frames from two Styx camera frame sockets within
/// `max_skew_ns` as zero-copy `styx:frame` foreign handles.
#[node(
    id = "styx.stereo_source",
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
        reconnects = "count"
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
        state.reset_backoff();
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
    let mut result = read_once(&mut conn.feed, config.latest);
    if matches!(result, Ok(None)) && config.wait_ms > 0 {
        let deadline = Instant::now() + Duration::from_millis(config.wait_ms);
        while matches!(result, Ok(None)) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let _ = conn.feed.wait(Some(remaining));
            result = read_once(&mut conn.feed, config.latest);
        }
    }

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

    match result {
        Ok(Some((left, right))) => {
            ctx.metric(StereoSourceMetric::Delivered, 1);
            ctx.metric(StereoSourceMetric::SkewNs, stats.last_skew_ns);
            Ok((Some(left), Some(right)))
        }
        Ok(None) => Ok((None, None)),
        Err(err) => {
            let immediate = err.is_reconfigured() || matches!(err, ReadError::PoolChanged { .. });
            state.connected = None;
            ctx.metric(StereoSourceMetric::Reconnects, 1);
            if immediate {
                state.reset_backoff();
                let _ = state.connect(config);
            } else {
                state.schedule_retry();
            }
            Ok((None, None))
        }
    }
}

/// Every node exported by `styx-daedalus-source`.
pub const NODES: [&NodeRecord; 3] = [&SOURCE_NODE, &SECOND_NODE, &STEREO_SOURCE_NODE];

daedalus_cpu_plugin::export_nodes!("styx-daedalus-source", NODES);
