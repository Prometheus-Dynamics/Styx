//! One camera's shared state: what the worker thread reports and what the control socket reads.

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use styx_control_proto::CutReader;
#[cfg(test)]
use styx_controls::FrameMetadata;
use styx_controls::{Control, ControlValue, Update};
#[cfg(test)]
use styx_frame::FrameLease;
use styx_lemnos::LayoutRefusal;
use styx_native_run::{ExposureReport, Selection};
use styx_select::{Backend, ControlsInfo, RateReport, Selected};
use styx_socket::{Accepted, HandshakePlan};

use crate::claims::Claim;
use crate::config::{CameraConfig, IspMode};
use crate::isp::IspSocket;

/// One processed output's ring: its buffers, the reserve the camera keeps of them, and the
/// readers cut off for that reserve (`isp_buffers=`, `isp_reserve=`, `isp_reserve_cuts=`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IspRing {
    pub buffers: usize,
    pub reserve: usize,
    pub reserve_cuts: u64,
}

/// A camera's processed stream, as the status shows it (see `isp`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IspStatus {
    /// The config's `isp` (`none` when absent: no processed stream).
    pub asked: IspMode,
    /// The ISP that made the last processed frame (`none` before one, and while the processed
    /// stream is down).
    pub active: Option<styx_socket::IspActive>,
    /// Why the ISP in force is not the one asked for, or the last refusal; `None` before any.
    pub reason: Option<String>,
    /// When `reason` was noted, CLOCK_MONOTONIC nanoseconds.
    pub reason_at_ns: u64,
    /// Back-end jobs refused (or that ended for a reason), since the service started.
    pub refused: u64,
    /// Raw frames the processed stream has no picture for: the hand-off was full, or no ISP made
    /// the frame (no free buffer, or a refusal with no soft fallback).
    pub skipped: u64,
    /// Raw frames an ISP made a picture for, since the service started. With `skipped`, the
    /// frames asked for are `made + skipped` (`isp_made=<made>/<asked>`).
    pub made: u64,
    /// Of `skipped`, those of an attempt's start: skipped before its ISP thread made its first
    /// picture, while it opens the ISP (`isp_start_skipped=`). A count of every frame made from
    /// the start leaves these out: it expects `made + skipped - start_skipped` pictures.
    pub start_skipped: u64,
    /// An ISP made a picture this attempt (skips after it are not the start's).
    pub pictured: bool,
    /// Why frames are going without a picture now, with the ISP's measured time a frame against
    /// the camera's frame interval (`isp_short=`); `None` while every frame gets one.
    pub short: Option<String>,
    /// Set while `isp = "auto"` runs the soft ISP because the back end refused the settings
    /// (`isp_fallback=`): the refusal, so a fallback is never only in `isp_reason`.
    pub fallback: Option<String>,
    /// Settings the ISP in force does not apply, each with why (`isp_left_out=`); the frames are
    /// made with everything else.
    pub left_out: Option<String>,
    /// Switches to the soft ISP, and back to the back end, this attempt.
    pub to_soft: u64,
    pub to_pisp: u64,
    /// Frames published on each processed socket, and those dropped (no free ring entry or
    /// buffer).
    pub published: [u64; 2],
    pub dropped: [u64; 2],
    /// Readers on each processed socket now.
    pub readers: [usize; 2],
    /// Each processed socket, once made.
    pub sockets: [Option<PathBuf>; 2],
    /// Each processed output's ring while its stream is up.
    pub rings: [Option<IspRing>; 2],
    /// How raw frames go into the back end's input (`raw10-unpack-to-bayer16`, ...), while the
    /// back end is open.
    pub input_form: Option<&'static str>,
    /// While a soft ISP frame is held up by its helper threads past `styx_soft::STALL_AFTER`:
    /// who holds it, in which band, for how long (`soft ISP helper 2 in band 7 for 2000 ms`).
    /// `None` otherwise. The journal says when it begins and ends; the status's `isp_short=`
    /// carries it while it lasts.
    pub stall: Option<String>,
    /// The transfer the processed pictures carry (`tone <id>`), unknown before the stream is up.
    pub transfer: styx_format::Transfer,
    /// For [`styx_format::Transfer::Curve`], the curve, as each processed socket's state page
    /// carries it.
    pub tone: Option<styx_format::ToneCurve>,
    /// Times the transfer or the curve changed since the service started.
    pub tone_changes: u64,
}

/// Whether a camera's frames go to readers in other processes, and why not when they don't.
/// A camera's preview (`[camera.<id>.preview]`): its topic and counts, all zero without one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PreviewStatus {
    /// The Orion topic, `None` without a preview.
    pub topic: Option<String>,
    /// JPEGs published.
    pub sent: u64,
    /// Frames dropped unencoded while the topic had no subscribers (or no comm core yet).
    pub idle: u64,
    /// JPEGs over `max_bytes`, not published.
    pub too_big: u64,
    /// Frames refused (format, size) or that failed to encode or publish.
    pub failed: u64,
    /// The topic's subscribers now.
    pub viewers: u64,
    /// Encode time summed over the JPEGs published, ns.
    pub encode_ns: u64,
    /// Live windowed preview throughput, in bytes per second (`0` when idle).
    pub bytes_per_sec: u64,
    /// Mean published JPEG size over the live window, in bytes (`0` when idle).
    pub avg_frame_bytes: u32,
    /// Live windowed preview publish rate, in milli-fps (`0` when idle).
    pub achieved_fps_milli: u32,
    /// Why the config's preview could not be made.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Publish {
    /// Not streaming yet: no frame has come to publish.
    Waiting,
    /// Frames are published on the camera's socket.
    Publishing,
    /// The camera's frames cannot go to readers without a copy (not fd-backed, or the socket could
    /// not be made). Frames still reach the outlet and the status; nothing is copied to publish.
    NotPublishable(String),
}

impl fmt::Display for Publish {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Publish::Waiting => f.write_str("waiting"),
            Publish::Publishing => f.write_str("publishing"),
            Publish::NotPublishable(why) => write!(f, "not-publishable ({why})"),
        }
    }
}

/// A camera's health as its backend reports it. Native cameras report it (the sensor's health
/// and reason, read when the camera is opened); the other backends do not yet, so theirs stays
/// `Unknown`. `Degraded` is a usable camera with a reason, never a refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    /// No backend has reported health for this camera.
    Unknown,
    /// The backend reports the camera fine.
    Healthy,
    /// The backend reports the camera working, with a reason it is not fully healthy. Served.
    Degraded(String),
    /// The backend reports the device failed, with its reason. The service keeps trying.
    Failed(String),
}

impl fmt::Display for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Health::Unknown => f.write_str("unknown"),
            Health::Healthy => f.write_str("healthy"),
            Health::Degraded(why) => write!(f, "degraded ({why})"),
            Health::Failed(why) => write!(f, "failed ({why})"),
        }
    }
}

/// Where a camera's worker is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Listed by no backend right now: its worker waits for it to come back.
    Absent,
    /// Frames flow.
    Streaming,
    /// Raw frames flow and the processed stream asked for does not: its ISP has made no picture
    /// for a while (the health says why, and the ISP is tried again).
    RawOnly,
    /// The backend is retrying on its own (its own message is in `last_error`).
    Retrying,
    /// Stopped because its consumers keep every buffer it could fill (`last_error` says since
    /// when). Nothing failed: frames go on once buffers are given back.
    Held,
    /// Waiting before the next attempt. `next_delay` is the wait.
    Backoff,
    /// Stopped by a control request. Waits for `start`.
    Stopped,
    /// Turned off by the configured `auto_off_after` policy. Waits for `start`.
    Off,
    /// Listed and closed because nobody reads it (`close_unread_after_ms`): it opens when a reader
    /// connects or a preview viewer comes.
    Idle,
}

impl State {
    /// The state once a frame comes. One taken just before a failure or a hold was told does not
    /// end it: the camera's return does.
    const fn on_frame(self) -> Self {
        match self {
            Self::Retrying | Self::Held => self,
            _ => Self::Streaming,
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            State::Absent => "absent",
            State::Streaming => "streaming",
            State::RawOnly => "raw-only",
            State::Retrying => "retrying",
            State::Held => "held",
            State::Backoff => "backoff",
            State::Stopped => "stopped",
            State::Idle => "idle",
            State::Off => "off",
        })
    }
}

/// The frames the measured rate is taken over: the last this many capture timestamps.
pub const RATE_WINDOW: usize = 32;

/// The capture timestamps of the last [`RATE_WINDOW`] frames, in a fixed array: the measured rate
/// is computed from them with no allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateWindow {
    stamps: [u64; RATE_WINDOW],
    /// Frames pushed so far (the array is filled from index 0, then wraps).
    count: u64,
}

impl RateWindow {
    pub const fn new() -> Self {
        Self {
            stamps: [0; RATE_WINDOW],
            count: 0,
        }
    }

    /// Adds a frame's capture timestamp, `CLOCK_MONOTONIC` nanoseconds.
    pub fn push(&mut self, timestamp_ns: u64) {
        self.stamps[(self.count % RATE_WINDOW as u64) as usize] = timestamp_ns;
        self.count += 1;
    }

    /// The rate over the window, in thousandths of a frame per second: the frames after the
    /// oldest one, over the time from it to the newest. `None` with fewer than two frames, or with
    /// no time between them.
    pub fn measured_milli(&self) -> Option<u32> {
        let n = self.count.min(RATE_WINDOW as u64);
        if n < 2 {
            return None;
        }
        let newest = self.stamps[((self.count - 1) % RATE_WINDOW as u64) as usize];
        let oldest = self.stamps[((self.count - n) % RATE_WINDOW as u64) as usize];
        let span = newest.checked_sub(oldest).filter(|span| *span > 0)?;
        // (n - 1) frames over `span` ns, in milli-fps: (n - 1) * 1e12 / span.
        let milli = u128::from(n - 1) * 1_000_000_000_000 / u128::from(span);
        u32::try_from(milli).ok()
    }
}

impl Default for RateWindow {
    fn default() -> Self {
        Self::new()
    }
}

/// The frame ring's window for a camera: how many of the newest frames are kept for readers, the
/// pool's buffers, the hardware reserve, and the frames given back after leaving the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeepWindow {
    /// The keep window in force (0 until the camera publishes).
    pub keep: usize,
    /// Buffers in the camera's pool (0 until the camera publishes).
    pub buffers: usize,
    /// Buffers the camera keeps for itself to stream (0 until the camera publishes).
    pub hardware_reserve: usize,
    /// Frames given back to the pool after leaving the window.
    pub reclaimed: u64,
    /// Readers cut off because they held frames past the window while the camera needed its
    /// buffers (the reserve; see `styx_socket::Producer::reclaim`).
    pub reserve_cuts: u64,
    /// The keep window in force now: at most `keep`, smaller while readers hold older frames.
    pub kept: usize,
    /// Publishes on which the reserve could not be kept even after every holder of the frame was
    /// cut off, adopters included (`styx_socket::ProducerStats::bound_unmet`). Zero on a working ring.
    pub bound_unmet: u64,
}

/// The last frame a camera delivered: its identity and the metadata in force on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSummary {
    pub id: u64,
    pub timestamp_ns: u64,
    pub exposure_us: u32,
    pub gain_milli: u32,
    pub controls: [ControlValue; Control::COUNT],
}

/// The fault code of a frame stream whose shared layout is another build's: the Daedalus fault
/// table's `LayoutRefused` (crates/out/daedalus/src/fault.rs), the same number for the same cause.
pub const FAULT_LAYOUT_REFUSED: u32 = 1;
/// The fault code of a device switched off for good: the Daedalus fault table's `DeviceFailed`.
pub const FAULT_DEVICE_FAILED: u32 = 6;
/// The fault code of a camera whose device contract is another build's than this Styx's: the Daedalus
/// fault table's `ContractMismatch` (crates/out/daedalus/src/fault.rs), the same number for the same cause.
pub const FAULT_CONTRACT_MISMATCH: u32 = 12;

/// What the service knows about one camera. Cloned out for the control socket.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraStatus {
    /// The camera's id (its best stable anchor, for example `lemnos:sensor0`).
    pub id: String,
    /// Who the camera is claimed for, by the name the claim gave.
    pub claimed_by: Option<String>,
    /// The camera's socket for readers in other processes.
    pub socket: Option<PathBuf>,
    /// Whether and how the camera's frames are published.
    pub publish: Publish,
    /// Readers connected to the camera's socket now.
    pub readers: usize,
    /// Frames published to readers, since the service started.
    pub published: u64,
    /// Frames not published because the ring had no free buffer for them.
    pub publish_dropped: u64,
    /// The camera's health, as its backend reports it (`Unknown` until a backend does).
    pub health: Health,
    /// The backend that owns the camera now, if a scan has listed it.
    pub owner: Option<Backend>,
    /// The camera is a recording the service replays (`replay`), not a device: no scan lists it
    /// and no backend owns it.
    pub replay: bool,
    /// The camera's `label` from the config: a name for people.
    pub label: Option<String>,
    /// A repeating replay's ids per pass (`crate::replay`), once known.
    pub replay_frames: Option<u64>,
    /// The phase lock's state, on a camera whose config allows one (`phase_lock`).
    pub phase: Option<styx_select::PhaseStatus>,
    /// Why that backend owns it, in one line (the chooser's reason).
    pub reason: Option<String>,
    pub state: State,
    /// Times the camera started streaming.
    pub starts: u64,
    /// Failures in a row (reset by a delivered frame, a start, or a manual `start`).
    pub failures: u32,
    /// Failures since the service started.
    pub total_failures: u64,
    /// The wait before the next attempt, while in `Backoff`.
    pub next_delay: Option<Duration>,
    /// The last failure's message, or the backend's last retry message.
    pub last_error: Option<String>,
    /// The frame stream's shared-layout refusal, while it is the cause of the camera's retry, as
    /// its values. `None` while the camera runs.
    pub layout_refused: Option<LayoutRefusal>,
    /// The device contract another build's that the board's Lemnos refuses, by name, while the camera
    /// cannot be opened for it (`contract_mismatch=<name>`; `None` when there is none). The status
    /// sentence is the camera's `last_error`.
    pub contract_mismatch: Option<String>,
    /// The fault code of the camera's last failure, the Daedalus fault table's number (see
    /// [`FAULT_LAYOUT_REFUSED`] and [`FAULT_DEVICE_FAILED`]); `None` when it has none.
    pub fault: Option<u32>,
    /// While the camera is retrying after a failure: when the retry began (CLOCK_MONOTONIC
    /// nanoseconds). Readers on its socket are told the same; `None` while the camera runs.
    pub producer_since_ns: Option<u64>,
    /// Times the service stopped a sensor and receiver a previous owner left started, since the
    /// service started (see `worker`).
    pub recoveries: u64,
    /// The last such stop: what was stopped, or what refused.
    pub last_recovery: Option<String>,
    /// Frames delivered since the service started.
    pub frames: u64,
    /// Frame identities skipped (a gap in the stream), since the service started.
    pub skipped: u64,
    /// Sequence restarts (a device bound again on the same frame stream), since the service
    /// started. A restart is a discontinuity, not a gap: `skipped` does not count it.
    pub discontinuities: u64,
    /// Frames the camera's own Lemnos stream reader was too late for, since the service started
    /// (`FrameStream::skipped`: overwritten or taken back before a read). Set from the capture.
    pub lemnos_skipped: u64,
    /// Reads that found the camera's own Lemnos stream reader at its declared hold, since the service
    /// started (Lemnos's `AtLimit`: no frame read because the service held every buffer it
    /// declared). Lemnos prints no such count; this is the reader's own. Set from the capture.
    pub lemnos_at_limit: u64,
    /// The last frame delivered.
    pub last_frame: Option<FrameSummary>,
    /// The frame rate asked for, in milli-fps: the config's `fps_milli`, or the last frame-rate
    /// control accepted. `None` when nothing asks for one.
    pub requested_milli: Option<u32>,
    /// The rate the backend reports its frames run at, in milli-fps (`None` when it does not know).
    pub achieved_milli: Option<u32>,
    /// Whether the backend clamped the rate asked for to the sensor mode's limit.
    pub rate_clamped: bool,
    /// The achieved rate in the last frame's metadata, in milli-fps (`None` before a frame, or
    /// when the metadata does not carry one).
    pub achieved_meta_milli: Option<u32>,
    /// The rate measured from the capture timestamps of the last [`RATE_WINDOW`] frames.
    pub measured_milli: Option<u32>,
    /// The frame ring's keep window, pool size, hardware reserve and reclaimed count.
    pub keep: KeepWindow,
    /// The last reader cut off for holding frames the camera needed, since the service started.
    pub cut_reader: Option<CutReader>,
    /// The capture timestamps the measured rate is taken over.
    pub rate_window: RateWindow,
    /// The sensor mode a native camera runs in, and why it was chosen (`None` for the other
    /// backends, and before a native camera starts).
    pub mode: Option<Selection>,
    /// The mode asked at run time (`mode`), `None` while the config's holds.
    pub mode_asked: Option<crate::mode::ModeAsk>,
    /// Run-time mode switches that started their new mode, since the service started.
    pub switches: u64,
    /// The processed outputs in force (`None` before the processed stream first opens).
    pub isp_outputs: Option<crate::config::IspOutputs>,
    /// Whether they were set at run time (`isp`), not the config's.
    pub isp_outputs_asked: bool,
    /// Run-time changes of the processed outputs that took, since the service started.
    pub isp_changes: u64,
    /// Frames the backend delivered with zero bytes (every plane of the frame's layout is empty),
    /// since the service started. The frame is still counted in `frames` and given on.
    pub empty_frames: u64,
    /// The exposure a native camera has: asked, applied, and the clamp with its reason (`None` for
    /// the other backends, and before a native camera starts).
    pub exposure: Option<ExposureReport>,
    /// The camera's controls as its backend reports them (`styx_select::ControlsInfo`): the
    /// standard ones with this camera's ranges, and every device control. Before a camera opens, a
    /// backend that reports nothing: every standard control, nothing known.
    pub controls: Arc<ControlsInfo>,
    /// Moves on every change to the controls: a value any client set (one move per set), a range that
    /// changed, the camera opened again. A client reads `controls` only when it moves.
    pub controls_seq: u64,
    /// The processed stream (`isp`), when the config asks for one.
    pub isp: IspStatus,
    /// The 3A loop (`aaa`), when the config asks for it: what runs, and what it settled on.
    pub aaa: crate::aaa::AaaStatus,
    /// The preview (`preview`), filled in when the status is read.
    pub preview: PreviewStatus,
}

impl CameraStatus {
    /// Why a camera's rate may differ from the one asked.
    pub(crate) fn rate_why(&self) -> &'static str {
        if self.owner == Some(Backend::V4l2) {
            "the driver's rate nearest it"
        } else if self.rate_clamped {
            "clamped to the sensor mode's frame length limit"
        } else {
            "the frame length is whole lines, so the rate rounds"
        }
    }

    /// Why the achieved rate is not the requested one, in one line, when it is not. `None` when
    /// they agree, or when there is nothing to compare.
    pub fn rate_reason(&self) -> Option<String> {
        match (self.requested_milli, self.achieved_milli) {
            (None, _) => None,
            (Some(asked), Some(got)) if asked != got => {
                let why = self.rate_why();
                Some(format!("asked {asked} milli-fps, runs at {got}: {why}"))
            }
            (Some(_), None) => Some("the backend does not report its rate".to_string()),
            _ => None,
        }
    }
}

/// User-requested native sensor controls and tuning metadata kept across mode switches and
/// restarts until the service stops.
#[derive(Debug, Clone, Default, PartialEq)]
struct NativePrefs {
    flips: (bool, bool),
    test_pattern: u16,
    manual_exposure_us: Option<u32>,
    manual_gain_milli: Option<u32>,
    test_pattern_labels: Vec<String>,
    /// The value each control was last set to (`Auto`: none, or left to the camera).
    asked: Vec<(usize, ControlValue)>,
    /// The grid the phase lock puts the frames on (`phase`), if one is set.
    phase_target: Option<styx_select::PhaseTarget>,
}

/// A device control's id and value.
type DeviceValue = (u32, i64);

/// The values of a device that keeps what is set on it.
#[derive(Debug, Default)]
struct DeviceValues {
    /// As they were before the first set, while one stands.
    before: Option<Vec<DeviceValue>>,
    /// To set at the camera's next open.
    restore: Option<Vec<DeviceValue>>,
}

/// One camera's slot: its settings, its current selection, its status and its command queue.
/// Lock-free per-frame ISP counters updated on the 120 Hz ISP and capture threads so they never
/// contend with `Slot::status` mutex acquisitions from control-socket `list` snapshots.
#[derive(Debug, Default)]
struct IspHotCounters {
    made: AtomicU64,
    skipped: AtomicU64,
    start_skipped: AtomicU64,
    pictured: AtomicBool,
    published: [AtomicU64; 2],
    dropped: [AtomicU64; 2],
    readers: [AtomicUsize; 2],
    /// Each processed output's readers cut off for the reserve, stored only when it changes.
    reserve_cuts: [AtomicU64; 2],
    /// Each processed output's ring buffers (0: not up) and reserve, stored only when they change.
    ring_buffers: [AtomicUsize; 2],
    ring_reserve: [AtomicUsize; 2],
    /// Lock-free per-frame raw-ring publish counts updated on the 120 Hz capture thread.
    raw_published: AtomicU64,
    raw_publish_dropped: AtomicU64,
    raw_readers: AtomicUsize,
    raw_reclaimed: AtomicU64,
    /// When the 3A loop last showed it is alive (`CLOCK_MONOTONIC` ns): the stream's start, the
    /// ISP stage's open, each step on counted statistics. 0: not asked for yet.
    aaa_alive_ns: AtomicU64,
    /// When the last frame arrived (`CLOCK_MONOTONIC` ns), stamped by the capture thread.
    frame_at_ns: AtomicU64,
    /// When the frame last made into a processed picture came, or pictures came due (0: no
    /// processed stream asked for, or no frame yet).
    picture_at_ns: AtomicU64,
}

/// The longest silence a streaming camera's health accepts before it says `failed`: the larger of
/// this and [`SILENT_PERIODS`] frame periods.
pub const SILENT_MIN_NS: u64 = 2_000_000_000;
pub const SILENT_PERIODS: u64 = 10;
/// The longest a 3A loop asked for may go without a step on counted statistics before the health
/// names it: the larger of this and [`AAA_SILENT_PERIODS`] frame periods (statistics may come every
/// few frames).
pub const AAA_SILENT_MIN_NS: u64 = 2_000_000_000;
pub const AAA_SILENT_PERIODS: u64 = 30;

#[derive(Debug)]
pub struct Slot {
    pub id: String,
    pub settings: CameraConfig,
    /// The backend's listing for this camera, `None` while no scan lists it.
    pub selection: Mutex<Option<Selected>>,
    pub status: Mutex<CameraStatus>,
    isp_hot: IspHotCounters,
    /// [`IspStatus::stall`], written by the ISP thread's soft-ISP stall report (a callback that
    /// outlives the borrow of this slot, hence its own `Arc`).
    pub(crate) isp_stall: Arc<Mutex<Option<String>>>,
    /// Who the camera is claimed for.
    claim: Mutex<Option<Claim>>,
    /// The account whose settings may stand: the one that claimed the camera last, until it is given
    /// back (`unclaim`). It outlasts a claim that ends with its connection.
    last_claimer: Mutex<Option<u32>>,
    /// The device's own values, which outlast an open (a V4L2 node's).
    device_values: Mutex<DeviceValues>,
    /// Health says held ([`Self::held`]) until the camera's return.
    held: AtomicBool,
    pub commands: Sender<Command>,
    /// Set to end a backoff wait early (a control request, or shutdown).
    pub wake: AtomicBool,
    /// The camera's ISP thread, while one runs: where its processed sockets send their readers.
    pub(crate) isp_route: Mutex<Option<Sender<IspSocket>>>,
    /// The 3A loop's controls and requests, shared by the control socket, the capture thread and
    /// the ISP thread (`aaa`).
    pub(crate) aaa: crate::aaa::Link,
    /// `isp_short`'s text buffer while the status shows none: kept, not dropped, so the next
    /// short frame writes into it instead of allocating on the ISP thread. Locked only with
    /// `status` held.
    isp_short_spare: Mutex<String>,
    /// The sensor's modes, read each time a native camera opens (empty before, and for the other
    /// backends).
    pub(crate) modes: Mutex<Vec<crate::mode::ModeLine>>,
    /// A V4L2 node's formats and sizes, probed each time the camera opens (empty before, and for
    /// the other backends).
    pub(crate) sizes: Mutex<Vec<crate::mode::SizeLine>>,
    /// A run-time mode switch or output change is in progress: set by the control socket as it
    /// asks, cleared by the worker or the ISP thread as it answers. A second is refused while it
    /// is set.
    pub(crate) switching: AtomicBool,
    /// The processed pictures in luma only (the `colour` control set to `mono`): the ISP's colour
    /// matrix gives every channel the picture's luma, so its YUV has neutral chroma. No copy.
    pub(crate) mono: AtomicBool,
    /// The processed outputs set at run time (`isp`), `None` while the config's hold. Kept
    /// through failures and returns, until the service restarts.
    pub(crate) isp_outputs: Mutex<Option<crate::config::IspOutputs>>,
    /// User-set native sensor controls and tuning-supplied menu labels, kept across mode switches.
    native_prefs: Mutex<NativePrefs>,
    /// Changes to [`NativePrefs::phase_target`] so far.
    phase_seq: AtomicU64,
    /// The camera's preview (`preview`), made with the slot.
    #[cfg(feature = "preview")]
    pub(crate) preview: Option<crate::preview::CameraPreview>,
    /// The device a recording stands in for (`replay_device`), with what was set on it.
    #[cfg(feature = "replay")]
    pub(crate) replay_device: Option<crate::replay_device::Shared>,
    /// A repeating replay's ids per pass, as the replay found them (0 while unknown).
    pub(crate) replay_frames: Arc<AtomicU64>,
    /// Readers that connected to any of the camera's sockets, raw or processed, since the service
    /// started: one more is someone asking for frames (`close_unread_after_ms`).
    pub(crate) asked: AtomicU64,
    /// [`Self::asked`] as the worker last looked: a count past it is a reader it has not seen.
    pub(crate) asked_seen: AtomicU64,
    /// The camera is closed for want of readers, or opening for one, until its first frame is
    /// published: a processed socket's reader waits for the ISP then instead of being turned away.
    pub(crate) opening: AtomicBool,
    /// The camera is closed when unread (`close_unread_after_ms`): its producers look for readers
    /// that left every [`crate::worker::REAP_EVERY_NS`], so their counts are current.
    pub(crate) watch_readers: AtomicBool,
    /// Raw readers that connected while the camera was closed for want of readers: answered when
    /// the camera it opens for publishes, so the reader that opened it is not turned away.
    waiting: Mutex<Vec<HandshakeReply>>,
}

/// Where a reader's handshake plan is sent: the producer's generation and the plan, or `None`.
pub(crate) type HandshakeReply = Sender<Option<(u64, HandshakePlan)>>;

/// The most raw readers kept waiting for a closed camera to open; more are closed and connect
/// again.
const MAX_WAITING: usize = 32;

/// A request to a camera's worker thread.
#[derive(Debug)]
pub enum Command {
    /// Start a stopped or turned-off camera again.
    Start,
    /// Stop the camera until `Start`.
    Stop,
    /// Post controls to the running camera. The reply is the backend's answer.
    Set {
        updates: Vec<Update>,
        reply: Sender<Result<(), String>>,
    },
    /// Set device control `id` to `value`, in the device's own units. The reply is the backend's
    /// answer.
    SetDevice {
        id: u32,
        value: i64,
        reply: Sender<Result<(), String>>,
    },
    /// Set real (`DeviceKind::Float`) device control `id` to `value`. The reply is the backend's
    /// answer.
    SetDeviceReal {
        id: u32,
        value: f32,
        reply: Sender<Result<(), String>>,
    },
    /// A reader connected to the camera's socket asks for its handshake plan. The reply is the
    /// publisher's generation and the plan, or `None` when the camera is not publishing right now
    /// (the reader is closed, and connects again).
    Handshake(Sender<Option<(u64, HandshakePlan)>>),
    /// A reader answered its handshake: attach it to the publisher of the generation it was
    /// planned on. Any other generation is closed.
    Attach(u64, Accepted),
    /// Switch the sensor mode at run time (`mode`). The control socket has checked it against the
    /// listed modes and set [`Slot::switching`]; the worker answers and clears it.
    Mode(crate::mode::Switch),
    /// Put the camera back to what the config starts it with, opening it again if anything set at
    /// run time stands. The reply comes once nothing does.
    Reset(Sender<()>),
    /// A reader connected while the camera is closed for want of one: look again now. Nothing
    /// else; a running or stopped camera ignores it.
    Wake,
}

impl Slot {
    /// A reader connected to one of the camera's sockets.
    pub(crate) fn reader_asked(&self) {
        self.asked.fetch_add(1, Ordering::AcqRel);
        self.wake.store(true, Ordering::Release);
        if self.opening.load(Ordering::Acquire) {
            let _ = self.commands.send(Command::Wake);
        }
    }

    /// Whether a reader connected since the worker last looked; the look is taken.
    pub(crate) fn newly_asked(&self) -> bool {
        let asked = self.asked.load(Ordering::Acquire);
        self.asked_seen.swap(asked, Ordering::AcqRel) != asked
    }

    /// Keeps raw reader `reply` until the camera, opening for it, publishes. Given back when too
    /// many wait already (the caller closes it).
    pub(crate) fn wait_for_open(&self, reply: HandshakeReply) -> Result<(), HandshakeReply> {
        let mut waiting = lock(&self.waiting);
        if waiting.len() >= MAX_WAITING {
            return Err(reply);
        }
        waiting.push(reply);
        Ok(())
    }

    /// The raw readers kept waiting for the camera to open, handed to the attempt that opens it.
    pub(crate) fn take_waiting(&self, into: &mut Vec<HandshakeReply>) {
        into.append(&mut lock(&self.waiting));
    }

    /// Whether anyone besides the raw socket's readers takes the camera's frames now: a processed
    /// socket's readers (as the ISP thread last counted them) or the preview's viewers.
    pub(crate) fn read_elsewhere(&self) -> bool {
        let isp = self
            .isp_hot
            .readers
            .iter()
            .any(|readers| readers.load(Ordering::Relaxed) > 0);
        #[cfg(feature = "preview")]
        let preview = self
            .preview
            .as_ref()
            .is_some_and(crate::preview::CameraPreview::wanted);
        #[cfg(not(feature = "preview"))]
        let preview = false;
        isp || preview
    }
}

/// Writes `text` into `slot`, reusing its buffer.
fn set_text(slot: &mut Option<String>, text: &str) {
    match slot {
        Some(have) => {
            have.clear();
            have.push_str(text);
        }
        None => *slot = Some(text.to_string()),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn clone_opt_str(dst: &mut Option<String>, src: &Option<String>) {
    match (dst, src) {
        (Some(d), Some(s)) => d.clone_from(s),
        (d, s) => *d = s.clone(),
    }
}

fn clone_opt_path(dst: &mut Option<PathBuf>, src: &Option<PathBuf>) {
    match (dst, src) {
        (Some(d), Some(s)) => d.clone_from(s),
        (d, s) => *d = s.clone(),
    }
}

fn copy_camera_status(dst: &mut CameraStatus, src: &CameraStatus) {
    let CameraStatus {
        id,
        claimed_by,
        socket,
        publish,
        readers,
        published,
        publish_dropped,
        health,
        owner,
        replay,
        label,
        replay_frames,
        phase,
        reason,
        state,
        starts,
        failures,
        total_failures,
        next_delay,
        last_error,
        layout_refused,
        contract_mismatch,
        fault,
        producer_since_ns,
        recoveries,
        last_recovery,
        frames,
        skipped,
        discontinuities,
        lemnos_skipped,
        lemnos_at_limit,
        last_frame,
        requested_milli,
        achieved_milli,
        rate_clamped,
        achieved_meta_milli,
        measured_milli,
        keep,
        cut_reader,
        rate_window,
        mode,
        mode_asked,
        switches,
        isp_outputs,
        isp_outputs_asked,
        isp_changes,
        empty_frames,
        exposure,
        controls,
        controls_seq,
        isp,
        aaa,
        preview,
    } = src;

    dst.id.clone_from(id);
    clone_opt_str(&mut dst.claimed_by, claimed_by);
    clone_opt_path(&mut dst.socket, socket);
    match (&mut dst.publish, publish) {
        (Publish::NotPublishable(d), Publish::NotPublishable(s)) => d.clone_from(s),
        (d, s) => *d = s.clone(),
    }
    dst.readers = *readers;
    dst.published = *published;
    dst.publish_dropped = *publish_dropped;
    match (&mut dst.health, health) {
        (Health::Degraded(d), Health::Degraded(s))
        | (Health::Failed(d), Health::Failed(s)) => d.clone_from(s),
        (d, s) => *d = s.clone(),
    }
    dst.owner = *owner;
    dst.replay = *replay;
    clone_opt_str(&mut dst.label, label);
    dst.replay_frames = *replay_frames;
    dst.phase = *phase;
    clone_opt_str(&mut dst.reason, reason);
    dst.state = *state;
    dst.starts = *starts;
    dst.failures = *failures;
    dst.total_failures = *total_failures;
    dst.next_delay = *next_delay;
    clone_opt_str(&mut dst.last_error, last_error);
    dst.layout_refused = *layout_refused;
    clone_opt_str(&mut dst.contract_mismatch, contract_mismatch);
    dst.fault = *fault;
    dst.producer_since_ns = *producer_since_ns;
    dst.recoveries = *recoveries;
    clone_opt_str(&mut dst.last_recovery, last_recovery);
    dst.frames = *frames;
    dst.skipped = *skipped;
    dst.discontinuities = *discontinuities;
    dst.lemnos_skipped = *lemnos_skipped;
    dst.lemnos_at_limit = *lemnos_at_limit;
    dst.last_frame = *last_frame;
    dst.requested_milli = *requested_milli;
    dst.achieved_milli = *achieved_milli;
    dst.rate_clamped = *rate_clamped;
    dst.achieved_meta_milli = *achieved_meta_milli;
    dst.measured_milli = *measured_milli;
    dst.keep = *keep;
    dst.cut_reader.clone_from(cut_reader);
    dst.rate_window = *rate_window;
    if dst.mode != *mode {
        dst.mode.clone_from(mode);
    }
    dst.mode_asked = *mode_asked;
    dst.switches = *switches;
    dst.isp_outputs = *isp_outputs;
    dst.isp_outputs_asked = *isp_outputs_asked;
    dst.isp_changes = *isp_changes;
    dst.empty_frames = *empty_frames;
    if dst.exposure != *exposure {
        dst.exposure.clone_from(exposure);
    }
    if !Arc::ptr_eq(&dst.controls, controls) {
        dst.controls = Arc::clone(controls);
    }
    dst.controls_seq = *controls_seq;
    dst.isp.asked = isp.asked;
    dst.isp.active = isp.active;
    clone_opt_str(&mut dst.isp.reason, &isp.reason);
    dst.isp.reason_at_ns = isp.reason_at_ns;
    dst.isp.refused = isp.refused;
    dst.isp.skipped = isp.skipped;
    dst.isp.made = isp.made;
    dst.isp.start_skipped = isp.start_skipped;
    dst.isp.pictured = isp.pictured;
    clone_opt_str(&mut dst.isp.short, &isp.short);
    clone_opt_str(&mut dst.isp.fallback, &isp.fallback);
    clone_opt_str(&mut dst.isp.left_out, &isp.left_out);
    dst.isp.to_soft = isp.to_soft;
    dst.isp.to_pisp = isp.to_pisp;
    dst.isp.published = isp.published;
    dst.isp.dropped = isp.dropped;
    dst.isp.readers = isp.readers;
    clone_opt_path(&mut dst.isp.sockets[0], &isp.sockets[0]);
    clone_opt_path(&mut dst.isp.sockets[1], &isp.sockets[1]);
    dst.isp.rings = isp.rings;
    dst.isp.input_form = isp.input_form;
    clone_opt_str(&mut dst.isp.stall, &isp.stall);
    dst.isp.transfer = isp.transfer;
    dst.isp.tone = isp.tone;
    dst.isp.tone_changes = isp.tone_changes;
    if dst.aaa != *aaa {
        dst.aaa.clone_from(aaa);
    }
    clone_opt_str(&mut dst.preview.topic, &preview.topic);
    dst.preview.sent = preview.sent;
    dst.preview.idle = preview.idle;
    dst.preview.too_big = preview.too_big;
    dst.preview.failed = preview.failed;
    dst.preview.viewers = preview.viewers;
    dst.preview.encode_ns = preview.encode_ns;
    dst.preview.bytes_per_sec = preview.bytes_per_sec;
    dst.preview.avg_frame_bytes = preview.avg_frame_bytes;
    dst.preview.achieved_fps_milli = preview.achieved_fps_milli;
    clone_opt_str(&mut dst.preview.reason, &preview.reason);
}

impl Slot {
    pub fn new(id: String, settings: CameraConfig, commands: Sender<Command>) -> Self {
        #[cfg_attr(not(feature = "preview"), allow(unused_mut))]
        let mut status = CameraStatus {
            id: id.clone(),
            claimed_by: None,
            socket: None,
            publish: Publish::Waiting,
            readers: 0,
            published: 0,
            publish_dropped: 0,
            health: Health::Unknown,
            owner: None,
            replay: settings.replay.is_some(),
            phase: (settings.phase_lock == Some(true)).then(styx_select::PhaseStatus::default),
            reason: settings
                .replay
                .as_ref()
                .map(|path| format!("replay of {}", path.display())),
            state: State::Absent,
            starts: 0,
            failures: 0,
            total_failures: 0,
            next_delay: None,
            last_error: None,
            label: settings.label.clone(),
            replay_frames: None,
            producer_since_ns: None,
            layout_refused: None,
            contract_mismatch: None,
            fault: None,
            recoveries: 0,
            last_recovery: None,
            frames: 0,
            skipped: 0,
            discontinuities: 0,
            lemnos_skipped: 0,
            lemnos_at_limit: 0,
            last_frame: None,
            requested_milli: settings.fps_milli,
            achieved_milli: None,
            rate_clamped: false,
            achieved_meta_milli: None,
            measured_milli: None,
            keep: KeepWindow::default(),
            cut_reader: None,
            rate_window: RateWindow::new(),
            mode: None,
            mode_asked: None,
            switches: 0,
            isp_outputs: None,
            isp_outputs_asked: false,
            isp_changes: 0,
            empty_frames: 0,
            exposure: None,
            controls: Arc::new(ControlsInfo::unreported()),
            controls_seq: 0,
            isp: IspStatus {
                asked: settings.isp.unwrap_or_default(),
                ..IspStatus::default()
            },
            aaa: crate::aaa::AaaStatus::default(),
            preview: PreviewStatus::default(),
        };
        // Checked when the config was read: what is left is a thread that could not start.
        #[cfg(feature = "preview")]
        let preview = crate::preview::CameraPreview::open(&id, &settings).unwrap_or_else(|why| {
            status.preview.reason = Some(why);
            None
        });
        // The config was checked at start: a declaration that cannot be used is none here.
        #[cfg(feature = "replay")]
        let replay_device = settings
            .replay_device
            .as_ref()
            .and_then(|declared| crate::replay_device::Device::new(declared).ok())
            .map(|device| Arc::new(Mutex::new(device)));
        Self {
            id,
            settings,
            selection: Mutex::new(None),
            status: Mutex::new(status),
            isp_hot: IspHotCounters::default(),
            isp_stall: Arc::default(),
            claim: Mutex::new(None),
            last_claimer: Mutex::new(None),
            device_values: Mutex::default(),
            held: AtomicBool::new(false),
            commands,
            wake: AtomicBool::new(false),
            isp_route: Mutex::new(None),
            aaa: crate::aaa::Link::default(),
            isp_short_spare: Mutex::new(String::with_capacity(crate::isp::SHORT_TEXT_ROOM)),
            modes: Mutex::new(Vec::new()),
            sizes: Mutex::new(Vec::new()),
            switching: AtomicBool::new(false),
            mono: AtomicBool::new(false),
            isp_outputs: Mutex::new(None),
            native_prefs: Mutex::new(NativePrefs::default()),
            phase_seq: AtomicU64::new(0),
            #[cfg(feature = "preview")]
            preview,
            #[cfg(feature = "replay")]
            replay_device,
            replay_frames: Arc::default(),
            asked: AtomicU64::new(0),
            asked_seen: AtomicU64::new(0),
            opening: AtomicBool::new(false),
            watch_readers: AtomicBool::new(false),
            waiting: Mutex::new(Vec::new()),
        }
    }

    /// The claim on the camera.
    pub(crate) fn claim(&self) -> Option<Claim> {
        lock(&self.claim).clone()
    }

    /// Whether the claim on the camera was made by `connection`.
    pub(crate) fn claimed_on(&self, connection: u64) -> bool {
        lock(&self.claim)
            .as_ref()
            .is_some_and(|claim| claim.connection == connection)
    }

    /// Claims the camera. Whether another account's settings may stand, which never gave it back.
    pub(crate) fn set_claim(&self, claim: Claim) -> bool {
        let mut held = lock(&self.claim);
        let uid = claim.uid;
        self.change_claim(&mut held, Some(claim));
        let last = lock(&self.last_claimer).replace(uid);
        last.is_some_and(|was| was != uid)
    }

    /// Ends the camera's claim. Whether it was given back: it was claimed, or the settings of a
    /// claim that ended with its connection stand.
    pub(crate) fn unclaim(&self) -> bool {
        let mut held = lock(&self.claim);
        self.change_claim(&mut held, None);
        lock(&self.last_claimer).take().is_some()
    }

    /// Ends the claim `connection` made, if it is the one on the camera.
    pub(crate) fn release_claim(&self, connection: u64) {
        let mut held = lock(&self.claim);
        if held.as_ref().is_some_and(|c| c.connection == connection) {
            self.change_claim(&mut held, None);
        }
    }

    fn change_claim(&self, held: &mut Option<Claim>, claim: Option<Claim>) {
        match (&claim, held.as_ref()) {
            (Some(new), _) => eprintln!(
                "styx-service: camera {}: claimed by {} (uid {})",
                self.id, new.name, new.uid
            ),
            (None, Some(was)) => eprintln!(
                "styx-service: camera {}: no longer claimed by {} (uid {})",
                self.id, was.name, was.uid
            ),
            (None, None) => {}
        }
        lock(&self.status).claimed_by = claim.as_ref().map(|claim| claim.name.clone());
        *held = claim;
    }

    /// A copy of the camera's status.
    pub fn snapshot(&self) -> CameraStatus {
        let mut status = lock(&self.status).clone();
        self.finish_snapshot(&mut status);
        status
    }

    /// Reads the camera's status into `scratch`, reusing existing heap capacities across polls.
    pub fn snapshot_into<'a>(&self, scratch: &'a mut Option<CameraStatus>) -> &'a CameraStatus {
        let status = match scratch {
            Some(dst) => {
                let guard = lock(&self.status);
                copy_camera_status(dst, &guard);
                dst
            }
            None => {
                let status = lock(&self.status).clone();
                scratch.insert(status)
            }
        };
        self.finish_snapshot(status);
        status
    }

    fn finish_snapshot(&self, status: &mut CameraStatus) {
        status.measured_milli = status.rate_window.measured_milli();
        self.judge(status, styx_socket::clock_ns());
        status.replay_frames = Some(self.replay_frames.load(Ordering::Relaxed)).filter(|&n| n > 0);
        status.published = self.isp_hot.raw_published.load(Ordering::Relaxed);
        status.publish_dropped = self.isp_hot.raw_publish_dropped.load(Ordering::Relaxed);
        status.readers = self.isp_hot.raw_readers.load(Ordering::Relaxed);
        status.keep.reclaimed = self.isp_hot.raw_reclaimed.load(Ordering::Relaxed);
        status.isp.made = self.isp_hot.made.load(Ordering::Relaxed);
        status.isp.skipped = self.isp_hot.skipped.load(Ordering::Relaxed);
        status.isp.start_skipped = self.isp_hot.start_skipped.load(Ordering::Relaxed);
        status.isp.pictured = self.isp_hot.pictured.load(Ordering::Relaxed);
        {
            let stall = lock(&self.isp_stall);
            clone_opt_str(&mut status.isp.stall, &stall);
        }
        // A frame held up in the ISP is why frames go without a picture now (`isp_short=`); the
        // ISP thread cannot say so itself while it waits.
        if let Some(stall) = &status.isp.stall {
            status.isp.short = Some(format!("held up: {stall}"));
        }
        for k in 0..2 {
            status.isp.published[k] = self.isp_hot.published[k].load(Ordering::Relaxed);
            status.isp.dropped[k] = self.isp_hot.dropped[k].load(Ordering::Relaxed);
            status.isp.readers[k] = self.isp_hot.readers[k].load(Ordering::Relaxed);
            let buffers = self.isp_hot.ring_buffers[k].load(Ordering::Relaxed);
            status.isp.rings[k] = (buffers > 0).then(|| IspRing {
                buffers,
                reserve: self.isp_hot.ring_reserve[k].load(Ordering::Relaxed),
                reserve_cuts: self.isp_hot.reserve_cuts[k].load(Ordering::Relaxed),
            });
        }
        #[cfg(feature = "preview")]
        if let Some(preview) = &self.preview {
            status.preview = preview.status();
        }
    }

    /// Health from progress, at `now_ns`: a streaming camera whose last frame is older than its
    /// bound is `failed (no frame for N ms since frame X)`, whatever its backend last said (a
    /// worker held in a call cannot say); a camera whose 3A loop was asked for and has not stepped
    /// on counted statistics within its bound is `degraded (3A asked for and not running: ..)`.
    /// One whose raw frames flow with no processed picture within the same bound, where one was
    /// asked for, is [`State::RawOnly`].
    /// The worker's own health stands otherwise. Plain arithmetic on the snapshot: no lock held.
    pub(crate) fn judge(&self, status: &mut CameraStatus, now_ns: u64) {
        if status.state != State::Streaming {
            return;
        }
        let period_ns = status
            .measured_milli
            .or(status.requested_milli)
            .filter(|&milli| milli != 0)
            .map_or(0, |milli| 1_000_000_000_000 / u64::from(milli));
        let frame_at = self.isp_hot.frame_at_ns.load(Ordering::Relaxed);
        if frame_at != 0
            && let Some(last) = status.last_frame
        {
            let silent = now_ns.saturating_sub(frame_at);
            if silent > SILENT_MIN_NS.max(SILENT_PERIODS * period_ns) {
                status.health = Health::Failed(format!(
                    "no frame for {} ms since frame {}",
                    silent / 1_000_000,
                    last.id
                ));
                return;
            }
        }
        let picture_at = self.isp_hot.picture_at_ns.load(Ordering::Relaxed);
        let unseen = frame_at.saturating_sub(picture_at);
        if picture_at != 0 && unseen > SILENT_MIN_NS.max(SILENT_PERIODS * period_ns) {
            status.state = State::RawOnly;
            if !matches!(status.health, Health::Failed(_)) {
                let reason = status.isp.reason.as_deref();
                status.health = Health::Degraded(format!(
                    "no processed picture for {} ms: {}",
                    unseen / 1_000_000,
                    reason.unwrap_or("the ISP gives no reason")
                ));
            }
            return;
        }
        if let Some(why) = self.aaa_not_running(status, now_ns, period_ns)
            && !matches!(status.health, Health::Failed(_))
        {
            status.health = Health::Degraded(why);
        }
    }

    /// Why the 3A loop asked for is not running, at `now_ns`, if it is not: no step on counted
    /// statistics within its bound since the stream started, with the loop's or the ISP's reason.
    fn aaa_not_running(
        &self,
        status: &CameraStatus,
        now_ns: u64,
        period_ns: u64,
    ) -> Option<String> {
        if self.settings.aaa != Some(true) {
            return None;
        }
        let alive = self.isp_hot.aaa_alive_ns.load(Ordering::Relaxed);
        if alive == 0 {
            return None;
        }
        let quiet = now_ns.saturating_sub(alive);
        if quiet <= AAA_SILENT_MIN_NS.max(AAA_SILENT_PERIODS * period_ns) {
            return None;
        }
        let reason = status
            .aaa
            .reason
            .as_deref()
            .or(status.isp.reason.as_deref())
            .unwrap_or("no statistics from the ISP");
        Some(format!(
            "3A asked for and not running: no step for {} ms: {reason}",
            quiet / 1_000_000
        ))
    }

    /// The 3A loop's state now, for a `set` of one of its controls: `Err` with the reason when it
    /// was asked for and is not running ([`Slot::judge`]).
    pub(crate) fn aaa_running_now(&self) -> Result<(), String> {
        let status = self.snapshot();
        if !matches!(status.state, State::Streaming | State::RawOnly) {
            return Ok(());
        }
        let period_ns = status
            .measured_milli
            .or(status.requested_milli)
            .filter(|&milli| milli != 0)
            .map_or(0, |milli| 1_000_000_000_000 / u64::from(milli));
        match self.aaa_not_running(&status, styx_socket::clock_ns(), period_ns) {
            Some(why) => Err(why),
            None => Ok(()),
        }
    }

    /// The 3A loop showed it is alive now: the stream started, its ISP stage opened, or it stepped
    /// on counted statistics.
    pub(crate) fn aaa_alive(&self, now_ns: u64) {
        self.isp_hot
            .aaa_alive_ns
            .store(now_ns.max(1), Ordering::Relaxed);
    }

    /// The current selection.
    pub fn selected(&self) -> Option<Selected> {
        lock(&self.selection).clone()
    }

    /// Records a scan's answer: the owner and reason, or `None` when no scan lists it.
    pub fn set_selection(&self, selection: Option<&Selected>) {
        *lock(&self.selection) = selection.cloned();
        let mut status = lock(&self.status);
        match selection {
            Some(sel) => {
                status.owner = Some(sel.owner);
                status.reason = Some(sel.reason.to_string());
            }
            None => {
                status.reason = None;
                if status.state == State::Streaming {
                    status.state = State::Absent;
                }
            }
        }
    }

    pub(crate) fn set_state(&self, state: State) {
        let mut status = lock(&self.status);
        status.state = state;
        if state != State::Backoff {
            status.next_delay = None;
        }
    }

    pub(crate) fn started(&self) {
        let mut status = lock(&self.status);
        status.state = State::Streaming;
        status.starts += 1;
        status.next_delay = None;
    }

    pub(crate) fn retrying(&self, reason: String) {
        let mut status = lock(&self.status);
        status.state = State::Retrying;
        status.last_error = Some(reason);
    }

    pub(crate) fn resumed(&self) {
        self.isp_picture_again();
        let mut status = lock(&self.status);
        if matches!(status.state, State::Retrying | State::Held) {
            status.state = State::Streaming;
        }
    }

    /// Clears transient layout/contract refusal state and transitions `Retrying` back to
    /// `Streaming` under a single lock acquisition.
    pub(crate) fn streaming_clean(&self) {
        if lock(&self.status).state == State::Retrying {
            self.isp_picture_again();
        }
        let mut status = lock(&self.status);
        status.layout_refused = None;
        status.contract_mismatch = None;
        if matches!(
            status.fault,
            Some(FAULT_LAYOUT_REFUSED | FAULT_CONTRACT_MISMATCH)
        ) {
            status.fault = None;
        }
        if status.state == State::Retrying {
            status.state = State::Streaming;
        }
    }

    /// The camera failed and retries from `since_ns`: its readers stay attached, told `Retrying`.
    pub(crate) fn stalled(&self, since_ns: u64) {
        lock(&self.status).producer_since_ns = Some(since_ns);
    }

    /// The layout refusal in force (`None` clears it). A layout refusal is fault code
    /// [`FAULT_LAYOUT_REFUSED`]; a refusal that ends makes the fault `None` again.
    pub(crate) fn layout_refused(&self, layout: Option<LayoutRefusal>) {
        let mut status = lock(&self.status);
        status.layout_refused = layout;
        status.fault = match (layout, status.fault) {
            (Some(_), _) => Some(FAULT_LAYOUT_REFUSED),
            (None, Some(FAULT_LAYOUT_REFUSED)) => None,
            (None, other) => other,
        };
    }

    /// The contract another build's that the board's Lemnos refuses, in force (`None` clears it). It
    /// sets the fault code [`FAULT_CONTRACT_MISMATCH`]; clearing it removes that code again.
    pub(crate) fn set_contract(&self, contract: Option<String>) {
        let mut status = lock(&self.status);
        match contract {
            Some(_) => status.fault = Some(FAULT_CONTRACT_MISMATCH),
            None if status.fault == Some(FAULT_CONTRACT_MISMATCH) => status.fault = None,
            None => {}
        }
        status.contract_mismatch = contract;
    }

    /// Sets the fault code of the camera's last failure.
    pub(crate) fn set_fault(&self, code: u32) {
        lock(&self.status).fault = Some(code);
    }

    /// No stall in force: the camera's producer was ended (stopped, or turned off for good).
    pub(crate) fn clear_stall(&self) {
        lock(&self.status).producer_since_ns = None;
    }

    /// The camera runs again after a stall (a new attempt delivered a frame).
    pub(crate) fn camera_back(&self) {
        let mut status = lock(&self.status);
        status.producer_since_ns = None;
        status.last_error = Some("camera back".to_string());
    }

    pub(crate) fn failed(&self, reason: String, failures: u32) {
        let mut status = lock(&self.status);
        status.failures = failures;
        status.total_failures += 1;
        status.last_error = Some(reason);
    }

    /// The frame sequence restarted: the next frame starts a new count, with no gap counted.
    pub(crate) fn discontinuity(&self) {
        let mut status = lock(&self.status);
        status.discontinuities += 1;
        status.last_frame = None;
    }

    pub(crate) fn backing_off(&self, delay: Duration) {
        let mut status = lock(&self.status);
        status.state = State::Backoff;
        status.next_delay = Some(delay);
    }

    /// Records a stop of the devices a previous owner left started, and what it reported.
    pub(crate) fn recovered(&self, note: String) {
        let mut status = lock(&self.status);
        status.recoveries += 1;
        status.last_recovery = Some(note);
    }

    pub(crate) fn reset_failures(&self) {
        lock(&self.status).failures = 0;
    }

    pub(crate) fn set_socket(&self, socket: Option<PathBuf>, publish: Publish) {
        let mut status = lock(&self.status);
        // A socket bound after the worker's producer started (a source that opens at once, as a
        // replay does) leaves its `publishing` standing: the producer is what publishes.
        let started = socket.is_some()
            && matches!(publish, Publish::Waiting)
            && matches!(status.publish, Publish::Publishing);
        status.socket = socket;
        if !started {
            status.publish = publish;
        }
    }

    pub(crate) fn set_publish(&self, publish: Publish) {
        let mut status = lock(&self.status);
        // With no socket there is nothing to publish on: the reason the socket could not be
        // made stays in the status until a socket exists.
        if status.socket.is_none() && matches!(status.publish, Publish::NotPublishable(_)) {
            return;
        }
        status.publish = publish;
    }

    /// The camera is failed in its own recovery: its health says so, with the stall's text. A stall
    /// is health, not a refusal: the camera stays served.
    pub(crate) fn stall_health(&self, text: &str) {
        lock(&self.status).health = Health::Failed(text.to_string());
    }

    /// The camera came back from a stall: a health that said failed, or held, is healthy again.
    /// A degraded health for another reason (one the camera works with) is left as it was.
    pub(crate) fn return_health(&self) {
        let held = self.held.swap(false, Ordering::Relaxed);
        let mut status = lock(&self.status);
        if matches!(status.health, Health::Failed(_)) || held {
            status.health = Health::Healthy;
        }
    }

    /// Frames came after the camera was reopened for a silence: a health that says so is over.
    pub(crate) fn silence_over(&self) {
        let mut status = lock(&self.status);
        if matches!(&status.health, Health::Failed(why) if why.starts_with(crate::silence::SILENT))
        {
            status.health = Health::Healthy;
        }
    }

    /// The camera is stopped by its consumer's hold ([`crate::worker`]'s `Edge::Held`): held, its
    /// health degraded with `text` (`held by the consumer since <ns>: <reason>`), and the text is
    /// the last error. Not a failure: no count, nothing retried.
    pub(crate) fn held(&self, text: String) {
        self.held.store(true, Ordering::Relaxed);
        let mut status = lock(&self.status);
        status.state = State::Held;
        status.health = Health::Degraded(text.clone());
        status.last_error = Some(text);
    }

    pub(crate) fn set_health(&self, health: Health) {
        lock(&self.status).health = health;
    }

    pub(crate) fn set_readers(&self, readers: usize) {
        self.isp_hot.raw_readers.store(readers, Ordering::Relaxed);
    }

    pub(crate) fn set_requested(&self, milli: Option<u32>) {
        lock(&self.status).requested_milli = milli;
    }

    /// The Lemnos reader's skipped-frame and at-limit counts, as the capture reports them.
    pub(crate) fn set_lemnos_counts(&self, skipped: u64, at_limit: u64) {
        let mut status = lock(&self.status);
        status.lemnos_skipped = skipped;
        status.lemnos_at_limit = at_limit;
    }

    /// The mode asked at run time; `None` for the config's.
    pub(crate) fn mode_asked(&self) -> Option<crate::mode::ModeAsk> {
        lock(&self.status).mode_asked
    }

    pub(crate) fn set_mode_asked(&self, ask: Option<crate::mode::ModeAsk>) {
        lock(&self.status).mode_asked = ask;
    }

    /// Notes `text` as the last error, with no failure counted.
    pub(crate) fn note_error(&self, text: String) {
        lock(&self.status).last_error = Some(text);
    }

    /// The processed outputs set at run time, `None` for the config's.
    pub(crate) fn isp_outputs_asked(&self) -> Option<crate::config::IspOutputs> {
        *lock(&self.isp_outputs)
    }

    /// Sets the run-time processed outputs (`None`: the config's again).
    pub(crate) fn set_isp_outputs_asked(&self, outputs: Option<crate::config::IspOutputs>) {
        *lock(&self.isp_outputs) = outputs;
        lock(&self.status).isp_outputs_asked = outputs.is_some();
    }

    /// The processed outputs the ISP opened with; `changed` when a run-time change took.
    pub(crate) fn isp_outputs_in_force(&self, outputs: crate::config::IspOutputs, changed: bool) {
        let mut status = lock(&self.status);
        status.isp_outputs = Some(outputs);
        if changed {
            status.isp_changes += 1;
        }
    }

    /// A switch started its new mode.
    pub(crate) fn switched(&self) {
        lock(&self.status).switches += 1;
    }

    /// The sensor's modes, as the camera listed them when it last opened.
    pub(crate) fn set_modes(&self, modes: Vec<crate::mode::ModeLine>) {
        *lock(&self.modes) = modes;
    }

    pub(crate) fn modes(&self) -> Vec<crate::mode::ModeLine> {
        lock(&self.modes).clone()
    }

    /// A V4L2 node's sizes, as its probe listed them when the camera last opened.
    pub(crate) fn set_sizes(&self, sizes: Vec<crate::mode::SizeLine>) {
        *lock(&self.sizes) = sizes;
    }

    pub(crate) fn sizes(&self) -> Vec<crate::mode::SizeLine> {
        lock(&self.sizes).clone()
    }

    /// The mode choice a native camera started with.
    pub(crate) fn set_mode(&self, mode: Selection) {
        lock(&self.status).mode = Some(mode);
    }

    /// The exposure a native camera has now.
    pub(crate) fn set_exposure(&self, exposure: ExposureReport) {
        lock(&self.status).exposure = Some(exposure);
    }

    pub(crate) fn set_keep(&self, keep: KeepWindow) {
        self.isp_hot
            .raw_reclaimed
            .store(keep.reclaimed, Ordering::Relaxed);
        lock(&self.status).keep = keep;
    }

    /// Called once per delivered frame on the capture thread, before the frame reaches any
    /// reader: frame counters, rate window, the last frame (what `controls` answers from) and the
    /// backend rate, under one status lock acquisition (zero allocations). A reader that has the
    /// frame and asks for the camera's controls is answered from this frame or a later one, never
    /// the one before (the capi proof's `get exposure` read back the frame before under load
    /// while the summary was written after the publish). The publish outcome follows in
    /// [`Self::record_published`].
    pub(crate) fn record_frame_at(
        &self,
        summary: FrameSummary,
        empty: bool,
        achieved_meta_milli: u32,
        rate: RateReport,
        now_ns: u64,
    ) {
        self.isp_hot.frame_at_ns.store(now_ns, Ordering::Relaxed);
        let mut status = lock(&self.status);
        if let Some(last) = status.last_frame
            && summary.id > last.id + 1
        {
            status.skipped += summary.id - last.id - 1;
        }
        status.frames += 1;
        if empty {
            status.empty_frames += 1;
        }
        status.rate_window.push(summary.timestamp_ns);
        status.achieved_meta_milli = (achieved_meta_milli != 0).then_some(achieved_meta_milli);
        status.last_frame = Some(summary);
        status.state = status.state.on_frame();
        status.achieved_milli = rate.achieved_milli;
        status.rate_clamped = rate.clamped;
    }

    /// After [`Self::record_frame`], when the frame was offered to the ring: updates publish,
    /// reader and reclaim counters lock-free, acquiring `status` only on a structural keep-window
    /// change (zero locks and zero allocations in steady state).
    pub(crate) fn record_published(
        &self,
        dropped: bool,
        readers: usize,
        reclaimed: u64,
        keep: Option<KeepWindow>,
    ) {
        if dropped {
            self.isp_hot
                .raw_publish_dropped
                .fetch_add(1, Ordering::Relaxed);
        } else {
            self.isp_hot.raw_published.fetch_add(1, Ordering::Relaxed);
        }
        self.isp_hot.raw_readers.store(readers, Ordering::Relaxed);
        self.isp_hot
            .raw_reclaimed
            .store(reclaimed, Ordering::Relaxed);
        if let Some(window) = keep {
            lock(&self.status).keep = window;
        }
    }

    /// Called for every frame. Takes the status lock and writes numbers; nothing is allocated.
    #[cfg(test)]
    pub(crate) fn frame(&self, lease: &FrameLease<FrameMetadata>) {
        let id = lease.id();
        let meta = lease.meta();
        let mut status = lock(&self.status);
        if let Some(last) = status.last_frame
            && id > last.id + 1
        {
            status.skipped += id - last.id - 1;
        }
        status.frames += 1;
        if lease.layouts().iter().all(|plane| plane.len == 0) {
            status.empty_frames += 1;
        }
        status.rate_window.push(lease.timestamp_ns());
        status.achieved_meta_milli =
            (meta.achieved_fps_milli != 0).then_some(meta.achieved_fps_milli);
        status.last_frame = Some(FrameSummary {
            id,
            timestamp_ns: lease.timestamp_ns(),
            exposure_us: meta.exposure_us,
            gain_milli: meta.analogue_gain_milli,
            controls: meta.controls,
        });
        status.state = status.state.on_frame();
    }

    pub(crate) fn set_isp_route(&self, route: Option<Sender<IspSocket>>) {
        *lock(&self.isp_route) = route;
    }

    /// Sends a processed socket's reader to the ISP thread. `false` when none runs.
    pub(crate) fn route_isp(&self, message: IspSocket) -> bool {
        lock(&self.isp_route)
            .as_ref()
            .is_some_and(|tx| tx.send(message).is_ok())
    }

    pub(crate) fn set_isp_socket(&self, k: usize, socket: Option<PathBuf>) {
        if let Some(slot) = lock(&self.status).isp.sockets.get_mut(k) {
            *slot = socket;
        }
    }

    /// An attempt's ISP thread starts: this attempt's switches start from zero.
    pub(crate) fn isp_starting(&self, asked: IspMode) {
        self.isp_hot.pictured.store(false, Ordering::Release);
        self.isp_hot.picture_at_ns.store(0, Ordering::Relaxed);
        let mut status = lock(&self.status);
        status.isp.asked = asked;
        status.isp.active = None;
        status.isp.to_soft = 0;
        status.isp.to_pisp = 0;
        status.isp.pictured = false;
        status.isp.input_form = None;
        self.keep_isp_short(&mut status);
        status.isp.fallback = None;
        status.isp.left_out = None;
    }

    /// The processed stream is asked for and raw frames flow from `at_ns`: pictures are due.
    pub(crate) fn isp_picture_expected(&self, at_ns: u64) {
        let _ = self.isp_hot.picture_at_ns.compare_exchange(
            0,
            at_ns,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// A processed picture was made of the frame that came at `at_ns`.
    pub(crate) fn isp_picture(&self, at_ns: u64) {
        self.isp_hot.picture_at_ns.store(at_ns, Ordering::Relaxed);
    }

    /// The camera came back from a stall: pictures are due from now, if any are.
    fn isp_picture_again(&self) {
        if self.isp_hot.picture_at_ns.load(Ordering::Relaxed) != 0 {
            self.isp_picture(styx_socket::clock_ns());
        }
    }

    /// No processed stream, for `reason`.
    pub(crate) fn isp_down(&self, reason: &str, at_ns: u64) {
        self.isp_picture_expected(at_ns);
        let mut status = lock(&self.status);
        status.isp.active = None;
        set_text(&mut status.isp.reason, reason);
        status.isp.reason_at_ns = at_ns;
    }

    pub(crate) fn isp_stopped(&self) {
        self.isp_hot.readers[0].store(0, Ordering::Relaxed);
        self.isp_hot.readers[1].store(0, Ordering::Relaxed);
        self.isp_hot.ring_buffers[0].store(0, Ordering::Relaxed);
        self.isp_hot.ring_buffers[1].store(0, Ordering::Relaxed);
        let mut status = lock(&self.status);
        status.isp.active = None;
        status.isp.readers = [0; 2];
        status.isp.input_form = None;
        status.aaa.running = false;
    }

    /// The 3A loop's status, when it changed.
    pub(crate) fn set_aaa(&self, aaa: &crate::aaa::AaaStatus) {
        let mut status = lock(&self.status);
        if status.aaa == *aaa {
            return;
        }
        // Field by field, the text into its own buffers: a status that moves every frame (the
        // gains as AWB settles) allocates nothing.
        let s = &mut status.aaa;
        s.running = aaa.running;
        s.ae = aaa.ae;
        s.awb = aaa.awb;
        s.flicker = aaa.flicker;
        s.ae_settled = aaa.ae_settled;
        s.wb_milli = aaa.wb_milli;
        s.colour_temperature = aaa.colour_temperature;
        s.awb_outside_milli = aaa.awb_outside_milli;
        s.stats_every = aaa.stats_every;
        s.stats_rows = aaa.stats_rows;
        match &aaa.tuning {
            Some(text) => set_text(&mut s.tuning, text),
            None => s.tuning = None,
        }
        match &aaa.reason {
            Some(text) => set_text(&mut s.reason, text),
            None => s.reason = None,
        }
    }

    /// The backend refused a request of the 3A loop: why, as the loop's reason.
    pub(crate) fn aaa_refused(&self, why: &str) {
        let mut status = lock(&self.status);
        set_text(&mut status.aaa.reason, why);
    }

    /// Output `k`'s readers cut off for the reserve: the ISP thread calls it only when the count
    /// moves.
    pub(crate) fn isp_reserve_cuts(&self, k: usize, cuts: u64) {
        if let Some(at) = self.isp_hot.reserve_cuts.get(k) {
            at.store(cuts, Ordering::Relaxed);
        }
    }

    /// A reader cut off for the reserve, from `ring` (`raw`, `isp0` or `isp1`). Called only when
    /// one is: it reads the reader's name.
    pub(crate) fn cut_reader(&self, ring: &'static str, cut: styx_socket::CutReader) {
        let name = cut
            .pid
            .and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
            .unwrap_or_default();
        lock(&self.status).cut_reader = Some(CutReader {
            ring: ring.to_string(),
            pid: cut.pid,
            held: cut.held as u64,
            room: cut.room as u64,
            name: name.trim().to_string(),
        });
    }

    /// The processed outputs' ring buffers and reserve, `None` for an output that is not up. The
    /// ISP thread calls it only when they change: when it makes its outputs, and when the back
    /// end's share moves.
    pub(crate) fn isp_ring_shapes(&self, shapes: [Option<(usize, usize)>; 2]) {
        for (k, shape) in shapes.into_iter().enumerate() {
            let (buffers, reserve) = shape.unwrap_or((0, 0));
            self.isp_hot.ring_reserve[k].store(reserve, Ordering::Relaxed);
            self.isp_hot.ring_buffers[k].store(buffers, Ordering::Relaxed);
        }
    }

    pub(crate) fn isp_skipped(&self) {
        self.isp_hot.skipped.fetch_add(1, Ordering::Relaxed);
        if !self.isp_hot.pictured.load(Ordering::Acquire) {
            self.isp_hot.start_skipped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one raw frame through the ISP thread together with any output publication outcomes
    /// (`[output 0, output 1]` as `Some((dropped, readers))`) completely lock-free via atomics.
    pub(crate) fn isp_record_frame(&self, made: bool, published: [Option<(bool, usize)>; 2]) {
        for (k, outcome) in published.into_iter().enumerate() {
            if let Some((dropped, readers)) = outcome {
                if dropped {
                    self.isp_hot.dropped[k].fetch_add(1, Ordering::Relaxed);
                } else {
                    self.isp_hot.published[k].fetch_add(1, Ordering::Relaxed);
                }
                self.isp_hot.readers[k].store(readers, Ordering::Relaxed);
            }
        }
        if made {
            self.isp_hot.made.fetch_add(1, Ordering::Relaxed);
            if !self.isp_hot.pictured.load(Ordering::Relaxed) {
                self.isp_hot.pictured.store(true, Ordering::Release);
            }
        } else {
            self.isp_hot.skipped.fetch_add(1, Ordering::Relaxed);
            if !self.isp_hot.pictured.load(Ordering::Acquire) {
                self.isp_hot.start_skipped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn isp_frame(&self, made: bool) {
        self.isp_record_frame(made, [None, None]);
    }

    /// Why frames go without a picture (`None`: every frame gets one again).
    /// The text goes into the buffer it had before (`isp_short_spare` while none is shown): a
    /// frame that goes short after a clear allocates nothing.
    pub(crate) fn isp_short(&self, why: Option<&str>) {
        let mut status = lock(&self.status);
        match why {
            Some(text) => {
                let shown = status
                    .isp
                    .short
                    .get_or_insert_with(|| std::mem::take(&mut *lock(&self.isp_short_spare)));
                shown.clear();
                shown.push_str(text);
            }
            None => self.keep_isp_short(&mut status),
        }
    }

    /// Clears the shown `isp_short`, keeping its buffer for the next.
    fn keep_isp_short(&self, status: &mut CameraStatus) {
        if let Some(text) = status.isp.short.take() {
            *lock(&self.isp_short_spare) = text;
        }
    }

    /// The soft fallback of `isp = "auto"` (`None`: the back end makes the frames again).
    pub(crate) fn isp_fallback(&self, why: Option<&str>) {
        let mut status = lock(&self.status);
        match why {
            Some(text) => set_text(&mut status.isp.fallback, text),
            None => status.isp.fallback = None,
        }
    }

    /// The settings the ISP in force leaves out (`None`: it applies them all).
    pub(crate) fn isp_left_out(&self, what: Option<&str>) {
        let mut status = lock(&self.status);
        match what {
            Some(text) => set_text(&mut status.isp.left_out, text),
            None => status.isp.left_out = None,
        }
    }

    pub(crate) fn isp_refused(&self) {
        lock(&self.status).isp.refused += 1;
    }

    /// The transfer and curve the processed pictures carry from now on.
    pub(crate) fn isp_tone(
        &self,
        transfer: styx_format::Transfer,
        curve: Option<&styx_format::ToneCurve>,
    ) {
        let mut status = lock(&self.status);
        status.isp.transfer = transfer;
        status.isp.tone = curve.copied();
        status.isp.tone_changes += 1;
    }

    pub(crate) fn isp_form(&self, form: &'static str) {
        lock(&self.status).isp.input_form = Some(form);
    }

    /// The ISP in force, the switches and the last reason (refusals are counted by
    /// [`Self::isp_refused`]). Nothing is allocated once the reason has grown to its longest.
    pub(crate) fn isp_state(
        &self,
        active: styx_socket::IspActive,
        (to_soft, to_pisp): (u64, u64),
        _refused: u64,
        reason: &str,
        reason_at_ns: u64,
    ) {
        let mut status = lock(&self.status);
        status.isp.active = Some(active);
        status.isp.to_soft = to_soft;
        status.isp.to_pisp = to_pisp;
        if !reason.is_empty() {
            set_text(&mut status.isp.reason, reason);
            status.isp.reason_at_ns = reason_at_ns;
        }
    }

    /// The camera's controls as last reported, and the count that moves with them.
    pub fn controls_info(&self) -> (Arc<ControlsInfo>, u64) {
        let status = lock(&self.status);
        (Arc::clone(&status.controls), status.controls_seq)
    }

    /// Records the controls the backend reports now, and moves the count once.
    pub fn set_controls_info(&self, info: ControlsInfo) {
        let mut status = lock(&self.status);
        status.controls = Arc::new(info);
        status.controls_seq += 1;
    }

    /// A value was set and the backend's report did not change with it (a standard value is in
    /// the frames' metadata): the count moves once.
    pub fn controls_changed(&self) {
        lock(&self.status).controls_seq += 1;
    }

    /// The last frame's control values, for `controls`.
    pub fn current_controls(&self) -> Option<[ControlValue; Control::COUNT]> {
        lock(&self.status).last_frame.map(|f| f.controls)
    }

    /// Sets the phase lock's grid (`phase`), or takes it away (`None`); the worker gives it to the
    /// camera from its next frame, and again after each open.
    pub(crate) fn set_phase_target(&self, target: Option<styx_select::PhaseTarget>) {
        lock(&self.native_prefs).phase_target = target;
        self.phase_seq.fetch_add(1, Ordering::AcqRel);
    }

    /// The phase lock's grid, and the count of changes to it (for the worker to see a new one).
    pub(crate) fn phase_target(&self) -> (u64, Option<styx_select::PhaseTarget>) {
        let target = lock(&self.native_prefs).phase_target;
        (self.phase_seq.load(Ordering::Acquire), target)
    }

    /// Changes to the phase lock's grid so far: one load, for each frame.
    pub(crate) fn phase_seq(&self) -> u64 {
        self.phase_seq.load(Ordering::Acquire)
    }

    /// The phase lock's state, from the camera (each frame, on a camera with `phase_lock`).
    pub(crate) fn set_phase_status(&self, phase: Option<styx_select::PhaseStatus>) {
        lock(&self.status).phase = phase;
    }

    /// Horizontal and vertical sensor flip flags asked for at run time.
    pub(crate) fn flips(&self) -> (bool, bool) {
        lock(&self.native_prefs).flips
    }

    pub(crate) fn set_h_flip(&self, on: bool) {
        lock(&self.native_prefs).flips.0 = on;
    }

    pub(crate) fn set_v_flip(&self, on: bool) {
        lock(&self.native_prefs).flips.1 = on;
    }

    /// Native test pattern code asked for at run time (`0`: none).
    pub(crate) fn test_pattern(&self) -> u16 {
        lock(&self.native_prefs).test_pattern
    }

    pub(crate) fn set_test_pattern(&self, code: u16) {
        lock(&self.native_prefs).test_pattern = code;
    }

    /// Manual exposure (us) and gain (milli) set while 3A is off, kept across mode switches.
    pub(crate) fn manual_exposure_gain(&self) -> (Option<u32>, Option<u32>) {
        let p = lock(&self.native_prefs);
        (p.manual_exposure_us, p.manual_gain_milli)
    }

    /// Notes that `control` was set to `value`.
    pub(crate) fn note_asked(&self, control: Control, value: ControlValue) {
        let idx = control.index();
        let mut prefs = lock(&self.native_prefs);
        if let Some((_, slot)) = prefs.asked.iter_mut().find(|(k, _)| *k == idx) {
            *slot = value;
        } else {
            prefs.asked.push((idx, value));
        }
    }

    /// The value asked of `control`, when it is not `in_force`: a camera takes the nearest value
    /// it can, and keeps it until it can do better or is asked for another. `None` for a control
    /// left to the camera, and one nobody set.
    pub(crate) fn asked(&self, control: Control, in_force: ControlValue) -> Option<ControlValue> {
        let idx = control.index();
        let set = lock(&self.native_prefs)
            .asked
            .iter()
            .find(|(k, _)| *k == idx)
            .map(|(_, v)| *v);
        let asked = match control {
            Control::FrameRate => lock(&self.status).requested_milli.map(ControlValue::Manual),
            // Not set, they run as configured: the native camera says what that asked.
            Control::Exposure | Control::Gain if self.settings.aaa != Some(true) => {
                let status = lock(&self.status);
                let report = status.exposure.as_ref();
                set.or(report.map(|r| {
                    ControlValue::Manual(match control {
                        Control::Exposure => r.requested_us,
                        _ => r.gain_requested_milli,
                    })
                }))
            }
            _ => set,
        };
        asked.filter(|&asked| asked != ControlValue::Auto && asked != in_force)
    }

    /// Whether anything set at run time stands: the mode, the controls, the 3A loop's, the
    /// processed outputs (the rotation is one) or the colour. Not the preview's: it is the
    /// viewer's own picture.
    pub(crate) fn is_changed(&self) -> bool {
        let prefs = {
            let prefs = lock(&self.native_prefs);
            *prefs
                != NativePrefs {
                    test_pattern_labels: prefs.test_pattern_labels.clone(),
                    ..NativePrefs::default()
                }
        };
        prefs
            || self.mode_asked().is_some()
            || self.isp_outputs_asked().is_some()
            || self.mono.load(Ordering::Relaxed)
            || self.aaa.is_changed()
            || lock(&self.device_values).before.is_some()
    }

    /// Forgets everything set at run time ([`Self::is_changed`]): the camera's next open starts it
    /// as the config does.
    pub(crate) fn forget_changes(&self) {
        {
            let mut prefs = lock(&self.native_prefs);
            *prefs = NativePrefs {
                test_pattern_labels: std::mem::take(&mut prefs.test_pattern_labels),
                ..NativePrefs::default()
            };
        }
        self.phase_seq.fetch_add(1, Ordering::AcqRel);
        self.set_mode_asked(None);
        self.set_requested(self.settings.fps_milli);
        self.set_isp_outputs_asked(None);
        self.mono.store(false, Ordering::Relaxed);
        self.aaa.forget_changes();
        {
            let mut values = lock(&self.device_values);
            if let Some(before) = values.before.take() {
                values.restore = Some(before);
            }
        }
        #[cfg(feature = "replay")]
        if let (Some(device), Some(declared)) = (&self.replay_device, &self.settings.replay_device)
        {
            lock(device).start_again(declared);
        }
        self.controls_changed();
    }

    /// Before a set on a device that keeps its values: keeps them as they are, if none are kept.
    pub(crate) fn keep_device_values(&self) {
        let mut values = lock(&self.device_values);
        if values.before.is_none() {
            let (info, _) = self.controls_info();
            let values_of = |d: &styx_select::DeviceInfo| Some((d.id, d.value?));
            values.before = Some(info.device.iter().filter_map(values_of).collect());
        }
    }

    /// The device's values to set again, once.
    pub(crate) fn take_device_restore(&self) -> Option<Vec<DeviceValue>> {
        lock(&self.device_values).restore.take()
    }

    pub(crate) fn set_manual_exposure(&self, us: Option<u32>) {
        lock(&self.native_prefs).manual_exposure_us = us;
    }

    pub(crate) fn set_manual_gain(&self, milli: Option<u32>) {
        lock(&self.native_prefs).manual_gain_milli = milli;
    }

    /// Tuning-supplied labels for native test pattern menu entries, indexed by code.
    pub(crate) fn test_pattern_labels(&self) -> Vec<String> {
        lock(&self.native_prefs).test_pattern_labels.clone()
    }

    /// Records tuning-supplied test pattern labels. Returns `true` if they changed.
    pub(crate) fn set_test_pattern_labels(&self, labels: Vec<String>) -> bool {
        let mut p = lock(&self.native_prefs);
        if p.test_pattern_labels == labels {
            return false;
        }
        p.test_pattern_labels = labels;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styx_format::{FourCc, MediaFormat, Resolution};
    use styx_frame::{BufferSize, FrameEntry, FramePool, Layouts, PlaneLayout};

    fn status(requested: Option<u32>, achieved: Option<u32>, clamped: bool) -> CameraStatus {
        let mut s = Slot::new(
            "cam".to_string(),
            CameraConfig::default(),
            std::sync::mpsc::channel().0,
        )
        .snapshot();
        s.requested_milli = requested;
        s.achieved_milli = achieved;
        s.rate_clamped = clamped;
        s
    }

    /// Each thing a claim's holder can set at run time is known to be set, and goes.
    #[test]
    fn everything_set_at_run_time_is_known_and_forgotten() {
        let settings = CameraConfig {
            isp: Some(crate::config::IspMode::Soft),
            aaa: Some(true),
            fps_milli: Some(60_000),
            ..CameraConfig::default()
        };
        let slot = Slot::new("cam".to_string(), settings, std::sync::mpsc::channel().0);
        slot.set_test_pattern_labels(vec!["Off".to_string()]);
        assert!(!slot.is_changed(), "as the config starts it");
        let outputs = slot.settings.isp_plan().expect("a plan").expect("an ISP");
        type Set<'a> = (&'a str, Box<dyn Fn(&Slot) + 'a>);
        let sets: Vec<Set<'_>> = vec![
            (
                "mode",
                Box::new(|s| {
                    s.set_mode_asked(crate::mode::ModeAsk::parse("640x400@268", None).ok());
                }),
            ),
            (
                "rotation",
                Box::new(|s| {
                    s.set_isp_outputs_asked(Some(crate::config::IspOutputs {
                        rotation: crate::turn::Rotation::parse("180").expect("a rotation"),
                        ..outputs.outputs()
                    }));
                }),
            ),
            (
                "colour",
                Box::new(|s| s.mono.store(true, Ordering::Relaxed)),
            ),
            ("ev", Box::new(|s| s.aaa.set("ev", "1").expect("ev"))),
            (
                "sharpness",
                Box::new(|s| s.aaa.set("sharpness", "2").expect("sharpness")),
            ),
            (
                "exposure under the 3A loop",
                Box::new(|s| {
                    s.aaa
                        .manual(Control::Exposure, ControlValue::Manual(20), 0)
                        .map(drop)
                        .expect("exposure");
                }),
            ),
            (
                "gain under the 3A loop",
                Box::new(|s| {
                    s.aaa
                        .manual(Control::Gain, ControlValue::Manual(2_000), 0)
                        .map(drop)
                        .expect("gain");
                }),
            ),
            ("exposure", Box::new(|s| s.set_manual_exposure(Some(20)))),
            ("gain", Box::new(|s| s.set_manual_gain(Some(2_000)))),
            ("flip", Box::new(|s| s.set_h_flip(true))),
            ("test pattern", Box::new(|s| s.set_test_pattern(1))),
            (
                "frame rate",
                Box::new(|s| {
                    s.set_requested(Some(30_000));
                    s.note_asked(Control::FrameRate, ControlValue::Manual(30_000));
                }),
            ),
            ("a device's control", Box::new(Slot::keep_device_values)),
        ];
        for (what, set) in sets {
            set(&slot);
            assert!(slot.is_changed(), "{what}");
            slot.forget_changes();
            assert!(!slot.is_changed(), "{what} is forgotten");
        }
        assert_eq!(slot.aaa.manual_values(), (None, None));
        assert_eq!(slot.snapshot().requested_milli, Some(60_000));
        assert_eq!(slot.test_pattern_labels(), ["Off"], "the tuning's, not set");
    }

    /// The Raze #2 hang (2026-12-10): frames stopped at 235645 and the list still said
    /// `health=healthy`, because only the worker, held in a call, could say otherwise. The health
    /// now follows the last frame's age, judged by whoever reads it.
    #[test]
    fn a_streaming_camera_whose_frames_stopped_is_failed_with_the_age_and_the_last_frame() {
        let slot = Slot::new(
            "cam".to_string(),
            CameraConfig::default(),
            std::sync::mpsc::channel().0,
        );
        {
            let mut status = lock(&slot.status);
            status.state = State::Streaming;
            status.health = Health::Healthy;
            status.requested_milli = Some(120_000);
            status.last_frame = Some(FrameSummary {
                id: 235_645,
                timestamp_ns: 0,
                exposure_us: 0,
                gain_milli: 0,
                controls: [ControlValue::Auto; Control::COUNT],
            });
        }
        let at = 10_000_000_000;
        slot.isp_hot.frame_at_ns.store(at, Ordering::Relaxed);
        let mut status = lock(&slot.status).clone();
        // Inside the bound (2 s; ten 120 fps periods are less): healthy.
        slot.judge(&mut status, at + 1_900_000_000);
        assert_eq!(status.health, Health::Healthy);
        slot.judge(&mut status, at + 2_500_000_000);
        assert_eq!(
            status.health,
            Health::Failed("no frame for 2500 ms since frame 235645".to_string())
        );
        // A camera retrying says why itself: the age is not judged.
        let mut status = lock(&slot.status).clone();
        status.state = State::Retrying;
        slot.judge(&mut status, at + 60_000_000_000);
        assert_eq!(status.health, Health::Healthy);
    }

    /// HeliOS's ask (2026-12-10): a worker that streamed without 3A after lemnosd's lane went bad
    /// said nothing. A loop asked for with no step on counted statistics within its bound is a
    /// named state, and its controls refuse a set.
    #[test]
    fn a_3a_loop_asked_for_without_a_step_is_degraded_with_the_reason() {
        let settings = CameraConfig {
            aaa: Some(true),
            ..CameraConfig::default()
        };
        let slot = Slot::new("cam".to_string(), settings, std::sync::mpsc::channel().0);
        let at = 10_000_000_000;
        {
            let mut status = lock(&slot.status);
            status.state = State::Streaming;
            status.health = Health::Healthy;
            status.requested_milli = Some(120_000);
            status.isp.reason = Some("isp0: the back end did not answer".to_string());
        }
        slot.aaa_alive(at);
        slot.isp_hot
            .frame_at_ns
            .store(at + 2_900_000_000, Ordering::Relaxed);
        let mut status = lock(&slot.status).clone();
        slot.judge(&mut status, at + 1_000_000_000);
        assert_eq!(status.health, Health::Healthy);
        slot.judge(&mut status, at + 3_000_000_000);
        assert_eq!(
            status.health,
            Health::Degraded(
                "3A asked for and not running: no step for 3000 ms: isp0: the back end did not answer"
                    .to_string()
            )
        );
        // A step brings it back.
        slot.aaa_alive(at + 3_000_000_000);
        let mut status = lock(&slot.status).clone();
        slot.judge(&mut status, at + 3_100_000_000);
        assert_eq!(status.health, Health::Healthy);
    }

    #[test]
    fn the_measured_rate_is_over_the_window_of_capture_timestamps() {
        let mut window = RateWindow::new();
        assert_eq!(window.measured_milli(), None);
        // 120 fps: a frame each 8 333 333 ns, more frames than the window holds.
        for i in 0..(RATE_WINDOW as u64 * 3) {
            window.push(1_000_000_000 + i * 8_333_333);
        }
        let measured = window.measured_milli().expect("a rate");
        // (n - 1) frames over the span: 31 intervals of 8 333 333 ns is 119.9999 fps.
        assert!(
            (measured as i64 - 120_000).abs() < 10,
            "measured {measured}"
        );
    }

    #[test]
    fn a_window_with_no_time_between_frames_has_no_rate() {
        let mut window = RateWindow::new();
        window.push(5);
        window.push(5);
        assert_eq!(window.measured_milli(), None);
    }

    #[test]
    fn the_reason_names_a_clamp_and_is_absent_when_the_rates_agree() {
        assert_eq!(status(None, Some(119_880), true).rate_reason(), None);
        assert_eq!(
            status(Some(120_000), Some(120_000), false).rate_reason(),
            None
        );
        let clamped = status(Some(120_000), Some(114_800), true)
            .rate_reason()
            .expect("a reason");
        assert!(
            clamped.contains("clamped to the sensor mode's frame length limit"),
            "{clamped}"
        );
        assert!(
            clamped.contains("asked 120000") && clamped.contains("114800"),
            "{clamped}"
        );
        let rounded = status(Some(120_000), Some(119_984), false)
            .rate_reason()
            .expect("a reason");
        assert!(rounded.contains("whole lines"), "{rounded}");
        assert_eq!(
            status(Some(120_000), None, false).rate_reason().as_deref(),
            Some("the backend does not report its rate")
        );
    }

    /// A frame of `id` whose layout has the given plane lengths, from a pool made for the test.
    fn lease(
        pool: &FramePool<FrameMetadata>,
        id: u64,
        planes: &[usize],
    ) -> FrameLease<FrameMetadata> {
        let layouts: Vec<PlaneLayout> = planes
            .iter()
            .map(|&len| PlaneLayout::new(0, 8, len))
            .collect();
        let format =
            MediaFormat::with_defaults(FourCc::GREY, Resolution::new(8, 8).expect("a resolution"));
        let entry = FrameEntry::new(
            id,
            1_000 + id,
            format,
            Layouts::new(&layouts).expect("planes"),
        );
        pool.acquire(entry).expect("a free buffer")
    }

    #[test]
    fn a_frame_with_no_bytes_is_counted_as_empty_and_others_are_not() {
        let pool = FramePool::<FrameMetadata>::host(4, BufferSize::new(64, 0)).expect("a pool");
        let slot = Slot::new(
            "cam".to_string(),
            CameraConfig::default(),
            std::sync::mpsc::channel().0,
        );
        slot.frame(&lease(&pool, 1, &[64]));
        slot.frame(&lease(&pool, 2, &[0]));
        slot.frame(&lease(&pool, 3, &[]));
        slot.frame(&lease(&pool, 4, &[32, 0]));
        let status = slot.snapshot();
        assert_eq!(status.frames, 4);
        assert_eq!(status.empty_frames, 2);
        assert_eq!(status.last_frame.map(|f| f.id), Some(4));
    }

    #[test]
    fn skips_before_an_attempts_first_picture_are_the_starts_and_later_ones_are_not() {
        let slot = Slot::new(
            "cam".to_string(),
            CameraConfig::default(),
            std::sync::mpsc::channel().0,
        );
        // Attempt 1: the hand-off full twice and one frame no ISP made while the ISP opens, then
        // pictures, then a skip in steady state.
        slot.isp_starting(IspMode::default());
        slot.isp_skipped();
        slot.isp_skipped();
        slot.isp_frame(false);
        slot.isp_frame(true);
        slot.isp_frame(true);
        slot.isp_skipped();
        slot.isp_frame(false);
        let isp = slot.snapshot().isp;
        assert_eq!((isp.made, isp.skipped, isp.start_skipped), (2, 5, 3));
        // Attempt 2: its start's skips are counted again, on top.
        slot.isp_starting(IspMode::default());
        slot.isp_skipped();
        slot.isp_frame(true);
        slot.isp_skipped();
        let isp = slot.snapshot().isp;
        assert_eq!((isp.made, isp.skipped, isp.start_skipped), (3, 7, 4));
        // What a count of every frame made from the start expects.
        assert_eq!(isp.made + isp.skipped - isp.start_skipped, 6);
    }
}
