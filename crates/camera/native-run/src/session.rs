//! One camera's native session: the start order, the stop order, and the failure rule.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crate::phase::{PhaseLock, PhaseStatus, PhaseTarget};
use lemnos_client::{Client, RemoteCaller};
use lemnos_contract_camera_receiver::{
    CameraReceiver, FrameLayout, LinkConfig, MAX_STREAM_NAME, Packing,
};
use lemnos_contract_camera_sensor::{CameraSensor, Mode};
use lemnos_core::Bound;
use styx_controls::{FrameMetadata, Hop, Update};
use styx_lemnos::{
    Carried, Event as FrameEvent, Geometry, LayoutRefusal, StreamEnd, open_frames_at,
};
use styx_native::Camera;
use styx_native_controls::{
    ExposureReport, ExposureTiming, FrameRate, Initial, Landings, NativeControls, Ranges,
};

use crate::backoff::{AutoOff, Policy};
use crate::clock::Clock;
use crate::frames::{Frames, Lease};
use crate::modes::{ModeError, Request, Selection, fourcc_for_packing, select_mode};

type Sensor = Bound<dyn CameraSensor, RemoteCaller>;
type Receiver = Bound<dyn CameraReceiver, RemoteCaller>;

/// Where a session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Not running, by request. [`Session::start`] brings it up.
    Stopped,
    /// Frames flow.
    Streaming,
    /// A failure; waiting out the backoff before the next attempt.
    Backoff,
    /// The policy's auto-off gave up after repeated failures. [`Session::start`] tries again.
    Off,
}

/// What a session can show about itself, read through [`Session::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    /// The sensor mode the session runs, while it streams.
    pub mode: Option<u16>,
    /// The mode choice the session runs with, while it streams: the mode, its format and depth,
    /// and the rate asked and given, with the reason (see [`Selection`]).
    pub selection: Option<Selection>,
    /// Successful starts.
    pub starts: u64,
    /// Failures in a row, from the last successful start.
    pub consecutive_failures: u32,
    /// Failures since the session was made.
    pub total_failures: u64,
    /// The last failure, as text.
    pub last_error: Option<String>,
    /// The last shared-layout refusal of the frame stream, as its values (the text of it is in
    /// `last_error` too). Cleared by a successful start.
    pub layout: Option<LayoutRefusal>,
    /// The device contract the board's Lemnos lays out another way than this build, when a device
    /// open was refused for it (the sentence is in `last_error` too). The session keeps retrying, as
    /// for any failure. Cleared by a successful start.
    pub contract: Option<String>,
    /// The wait before the next attempt, while in backoff.
    pub next_delay: Option<Duration>,
    /// When the next attempt is due, on the session clock's timeline.
    pub retry_at: Option<Duration>,
    /// While the camera is stalled (its device failed and is being retried, and the stream stays
    /// attached): `camera failed, retrying since <ns>: <reason>`, or `no frame for <ms>` when the
    /// stream has been silent past its bound (see [`Session::next_event`]). `None` while it runs.
    pub stall: Option<String>,
    /// While the camera is stopped by its consumer's hold ([`Event::Held`]): `held by the consumer
    /// since <ns>: <reason>`. Not a stall: no silence is named while it stands. `None` otherwise.
    pub held: Option<String>,
    /// Silences the report named, since the session was made.
    pub silences: u64,
}

impl Status {
    fn new() -> Self {
        Self {
            state: State::Stopped,
            mode: None,
            selection: None,
            starts: 0,
            consecutive_failures: 0,
            total_failures: 0,
            last_error: None,
            layout: None,
            contract: None,
            next_delay: None,
            retry_at: None,
            stall: None,
            held: None,
            silences: 0,
        }
    }
}

/// What one wait on a running session found: [`Session::next_event`].
#[derive(Debug)]
pub enum Event {
    /// A frame, with its metadata.
    Frame(Lease),
    /// No frame in time, and nothing else to say.
    Idle,
    /// The camera failed and is being retried. Health, not a fault: the session stays, and the
    /// status says so. `text` is the status line: `camera failed, retrying since <ns>: <reason>`.
    /// Once for each failure the stream sees, and before any frame after it.
    Stalled { since_ns: u64, text: String },
    /// The camera stopped because the consumer holds every buffer of its stream (Lemnos's
    /// `HeldByConsumer`): nothing failed, nothing is reopened, and frames resume with a
    /// `Resumed(Kept)` once buffers go back. `text` is the status line: `held by the consumer since
    /// <ns>: <reason>`. Once for each hold.
    Held { since_ns: u64, text: String },
    /// The camera is back. `Kept`: the same device carried on. `Lost`: the device was bound again;
    /// the session selected its mode, posted its controls and started again on the same frame
    /// stream, so the frame sequence restarts (a discontinuity, not a gap).
    Resumed(Carried),
}

/// Why a session call did not give frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Stopped by [`Session::stop`] or a [`StopHandle`].
    Stopped,
    /// The policy turned the session off after `failures` failures in a row.
    AutoOff { failures: u32, last_error: String },
    /// [`Session::next_frame`] was called while the session is not streaming.
    NotStreaming,
    /// The frame stream ended for good: the session is stopped and its devices halted. `text` says
    /// why (for [`StreamEnd::ConsumerFault`], that it is a bug in Styx). The owner reopens it.
    StreamEnded { end: StreamEnd, text: String },
    /// No sensor mode fits the request. Retrying cannot fix this, so [`Session::start`] returns it
    /// at once.
    Mode(ModeError),
    /// A device refused to stop. Both were asked to stop.
    Device(String),
    /// The session has no controls configured: [`Session::with_controls`] gives the sensor's
    /// initial values. Retrying cannot fix this, so [`Session::start`] returns it at once.
    NoControls,
    /// The native controls refused: the mode cannot take them (for example a gain range with no
    /// unity code), or a request was refused (see `styx_native_controls::Error`).
    Controls(styx_native_controls::Error),
    /// A device refused a call: the call and the device's status.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped by request"),
            Self::AutoOff {
                failures,
                last_error,
            } => write!(
                f,
                "turned off after {failures} failures in a row: {last_error}"
            ),
            Self::NotStreaming => write!(f, "no session is streaming"),
            Self::StreamEnded { text, .. } => write!(f, "{text}"),
            Self::Mode(e) => write!(f, "no usable sensor mode: {e}"),
            Self::Device(text) => write!(f, "{text}"),
            Self::NoControls => write!(
                f,
                "no controls configured: call with_controls with the sensor's initial values"
            ),
            Self::Controls(e) => write!(f, "controls: {e}"),
            Self::Refused(text) => write!(f, "{text}"),
        }
    }
}

impl std::error::Error for Error {}

/// Asks a session to stop from another thread.
#[derive(Debug, Clone)]
pub struct StopHandle(Arc<AtomicBool>);

impl StopHandle {
    /// A backoff in progress ends at once and the session call returns [`Error::Stopped`]; no
    /// restart follows. A streaming session keeps streaming until its owner calls [`Session::stop`].
    pub fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// One attempt that did not stream: a retry, or a request no retry can fix.
enum Fault {
    Retry(String),
    /// A frame stream's shared layout is another build's: a retry, with the refusal's values.
    Layout {
        refusal: LayoutRefusal,
        text: String,
    },
    /// A device's contract is another build's than this Styx's: a retry (the board's Lemnos may be
    /// replaced), with the contract named.
    Contract {
        contract: String,
        text: String,
    },
    Permanent(ModeError),
    /// The session's settings cannot run on this camera. Retrying cannot fix it.
    Config(Error),
}

/// A frame stream's error as an attempt's fault: a layout refusal keeps its values, anything
/// else is text.
fn stream_fault(error: styx_lemnos::Error, call: &str) -> Fault {
    match error.layout_refusal() {
        Some(refusal) => Fault::Layout {
            refusal,
            text: format!("{call}: {error}"),
        },
        None => Fault::Retry(format!("{call}: {error}")),
    }
}

/// A device open's error as an attempt's fault: a contract another build's keeps its name and the
/// Lemnos error's sentence (the same words discovery gives); anything else is text.
fn open_fault(device: &str, error: lemnos_client::Error) -> Fault {
    let error = styx_lemnos::Error::from_client(error);
    match error.contract_mismatch() {
        Some(contract) => Fault::Contract {
            contract: contract.to_string(),
            text: format!("open {device}: {error}"),
        },
        None => Fault::Retry(format!("open {device}: {error}")),
    }
}

/// A lemnos call's refusal, as text for the status.
fn refused<T>(result: lemnos_core::Result<T>, call: &str) -> Result<T, Fault> {
    result.map_err(|status| Fault::Retry(format!("{call} refused: {status:?}")))
}

/// A restart's failure. `NotYet`: the rebound device is not bound or ready yet (`NO_DEVICE` or
/// `STALE_HANDLE`, or its handle is gone): the restart is retried on the next call, and the stall
/// stays in force. `Failed` is a real refusal, which faults the session.
enum Restart {
    NotYet,
    Failed(String),
}

/// Maps a restart step's status: a device not yet there is `NotYet`, anything else a refusal.
fn restart_status(status: lemnos_core::Status, call: &str) -> Restart {
    if status == lemnos_core::Status::NO_DEVICE || status == lemnos_core::Status::STALE_HANDLE {
        Restart::NotYet
    } else {
        Restart::Failed(format!("{call} refused: {status:?}"))
    }
}

/// How long a call waits before a restart that is not yet possible is tried again.
const RESTART_RETRY: Duration = Duration::from_millis(10);

/// How long a sensor call is retried when the sensor answers `BUSY` (for example settling after
/// software reset or power-up). Long enough for a 5 ms reset or 15 ms power-up + reset settle
/// with scheduling slack, and short enough that a sensor left streaming by a previous owner still
/// fails promptly so the service can stop it.
const BUSY_SETTLE_BOUND: Duration = Duration::from_millis(50);

/// Step between retries while waiting out a sensor's `BUSY` settle.
const BUSY_RETRY_STEP: Duration = Duration::from_millis(2);

fn status_is_busy(status: &lemnos_core::Status) -> bool {
    *status == lemnos_core::Status::BUSY
}

fn controls_is_busy(error: &styx_native_controls::Error) -> bool {
    matches!(
        error,
        styx_native_controls::Error::Sensor(status) if *status == lemnos_core::Status::BUSY
    )
}

/// Retries `op` while it returns a `BUSY` error, up to [`BUSY_SETTLE_BOUND`] (ending early if
/// `stop` is raised). Any other error is returned at once.
///
/// The bound runs from the first `BUSY` answer, and only an `op` begun after it ends the retries.
/// An answer that is slow to come (a busy machine) says nothing of how long the sensor settled.
fn retry_busy<T, E>(
    stop: &AtomicBool,
    is_busy: impl Fn(&E) -> bool,
    op: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    retry_busy_with(stop, BUSY_SETTLE_BOUND, BUSY_RETRY_STEP, is_busy, op)
}

fn retry_busy_with<T, E>(
    stop: &AtomicBool,
    bound: Duration,
    step: Duration,
    is_busy: impl Fn(&E) -> bool,
    mut op: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let mut deadline = None;
    loop {
        let asked = Instant::now();
        match op() {
            Ok(value) => return Ok(value),
            Err(err) if is_busy(&err) => {
                if stop.load(Ordering::Acquire) {
                    return Err(err);
                }
                if asked >= *deadline.get_or_insert_with(|| Instant::now() + bound) {
                    return Err(err);
                }
                std::thread::sleep(step);
            }
            Err(err) => return Err(err),
        }
    }
}

/// The devices of a streaming camera, and its frames.
struct Running {
    sensor: Sensor,
    receiver: Receiver,
    frames: Frames,
    /// The connection to Lemnos this was opened on ([`Client::generation`]).
    connection: u64,
    mode: u16,
    selection: Selection,
    controls: NativeControls,
    /// The sensor's test pattern codes (`SensorInfo::test_patterns`; 0 is no pattern).
    test_patterns: u16,
    /// Whether the sensor supports `CameraSensor::set_flips` (probed at start).
    flips_supported: bool,
}

impl Running {
    /// Writes the initial values, starts the receiver, then the sensor, then drops the mode's first
    /// frames. On a failure the caller stops both devices.
    fn start(
        &mut self,
        drop_frames: u8,
        frame_timeout: Duration,
        stop: &AtomicBool,
    ) -> Result<(), Fault> {
        retry_busy(stop, controls_is_busy, || {
            self.controls.prepare(&mut self.sensor)
        })
        .map_err(|e| Fault::Retry(format!("initial controls: {e}")))?;
        refused(self.receiver.start(), "receiver.start")?;
        refused(
            retry_busy(stop, status_is_busy, || self.sensor.start()),
            "sensor.start",
        )?;
        for dropped in 0..drop_frames {
            match self.frames.next(frame_timeout) {
                Ok(Some(lease)) => {
                    // A dropped frame is still a frame the sensor made: it counts toward the frame
                    // the next value is written on.
                    self.controls
                        .frame_start(&mut self.sensor, lease.id())
                        .map_err(|e| Fault::Retry(format!("controls: {e}")))?;
                    drop(lease);
                }
                Ok(None) => {
                    return Err(Fault::Retry(format!(
                        "no frame while dropping the first {drop_frames} ({dropped} seen)"
                    )));
                }
                Err(e) => return Err(stream_fault(e, "frame stream")),
            }
        }
        Ok(())
    }
}

/// Stops the receiver, then the sensor, then closes the frame stream, which gives it back to Lemnos.
/// Each is tried even when an earlier one refuses.
///
/// Receiver first, on purpose; do not swap it back. A receiver confirms its DMA stopped with the
/// end of the frame in flight, which arrives within about one frame while the sensor still
/// streams. Sensor first leaves no frame to end: the receiver waits out its bound (at least
/// 250 ms on Lemnos's CSI-2 receiver driver) and, before Lemnos's fix, called the DMA not stopped
/// and pinned its buffers until a reboot. On a board (2026-11-22, Lemnos bbb3c420): sensor first,
/// two of two stops logged "DMA did not stop; buffers stay pinned until reboot", the next
/// `receiver.start` was refused with -EIO, 9 dma-bufs stayed attached; receiver first, two of two
/// stops were clean (no line, 0 dma-bufs, receiver errors 0) and the camera started again. With
/// Lemnos's fix either order is safe, and receiver first stays the fast stop.
fn halt(mut running: Running) -> Result<(), String> {
    let receiver = running
        .receiver
        .stop()
        .map_err(|status| format!("receiver.stop refused: {status:?}"));
    let sensor = running
        .sensor
        .stop()
        .map_err(|status| format!("sensor.stop refused: {status:?}"));
    let closed = running
        .frames
        .close()
        .map_err(|e| format!("closing the frame stream: {e}"));
    receiver.and(sensor).and(closed)
}

/// Stops what started, then reports the fault, with the stop's refusal if there was one.
fn unwind(running: Running, fault: Fault) -> Fault {
    match (halt(running), fault) {
        (Ok(()), fault) => fault,
        (Err(stop), Fault::Retry(text)) => Fault::Retry(format!("{text}; {stop}")),
        (Err(stop), Fault::Layout { refusal, text }) => Fault::Layout {
            refusal,
            text: format!("{text}; {stop}"),
        },
        (Err(_), permanent) => permanent,
    }
}

/// One camera's native session.
///
/// Sessions are made over a Lemnos client and a camera from [`styx_native`]. Nothing runs until
/// [`Session::start`].
pub struct Session<'a, C: Clock> {
    client: &'a Client,
    camera: &'a Camera,
    request: Request,
    policy: Policy,
    clock: C,
    stop: Arc<AtomicBool>,
    running: Option<Running>,
    /// Frames the readers of earlier runs were too late for (`Frames::skipped`), summed over the
    /// runs this session has stopped.
    skipped_done: u64,
    /// Reads that found the reader at its declared hold (`Frames::at_limit`), summed over the runs
    /// this session has stopped.
    at_limit_done: u64,
    /// When the last frame came (the session clock), or when the session started running: the
    /// silence the no-frame report measures from.
    last_frame_at: Option<Duration>,
    /// A silence the report has named, until a frame comes.
    silenced: bool,
    /// A stall told before the sensor's device entry gave its reason (the host posts the stall to
    /// the stream and the reason to the entry separately): the time it began, until the reason is
    /// read on a later wait or the camera is back.
    stall_without_reason: Option<u64>,
    /// The device was bound again (a Lost return) and the restart is not possible yet: it is tried
    /// again on each call, and the return is given once it has happened.
    restart_owed: bool,
    /// A frame that came in with the return from a silence: given out on the next call, after the
    /// `Resumed` event that says the camera is back.
    parked: Option<Lease>,
    status: Status,
    /// The sensor's initial values, for each run's native controls.
    settings: Option<Initial>,
    /// Where each successful start's mode choice is sent, if someone listens.
    selections: Option<Sender<Selection>>,
    /// Where the exposure is sent when it changes, if someone listens.
    exposures: Option<Sender<ExposureReport>>,
    /// The exposure last sent, so a change alone is sent.
    exposure_sent: Option<ExposureReport>,
    /// The test pattern asked for (0: none), written at each start.
    test_pattern: u16,
    /// Horizontal and vertical flip flags asked for, written at each start when supported.
    flips: (bool, bool),
    /// Where the sensor's exposure sits against the receiver's stamp, given to each run's controls
    /// ([`Session::with_exposure_timing`]).
    exposure_timing: Option<ExposureTiming>,
    /// The phase lock ([`Session::set_phase_target`]): off until a target is set.
    phase: PhaseLock,
}

/// A dropped session stops its devices. Its frames are released with the stream.
impl<C: Clock> Drop for Session<'_, C> {
    fn drop(&mut self) {
        if let Some(running) = self.take_running() {
            let _ = halt(running);
        }
    }
}

impl<C: Clock> fmt::Debug for Session<'_, C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("camera", &self.camera.name())
            .field("status", &self.status)
            .finish()
    }
}

impl<'a, C: Clock> Session<'a, C> {
    /// A session for `camera` that runs the mode `request` picks, under `policy`, timed by `clock`.
    pub fn new(
        client: &'a Client,
        camera: &'a Camera,
        request: Request,
        policy: Policy,
        clock: C,
    ) -> Self {
        Self {
            client,
            camera,
            request,
            policy,
            clock,
            stop: Arc::new(AtomicBool::new(false)),
            running: None,
            skipped_done: 0,
            at_limit_done: 0,
            last_frame_at: None,
            silenced: false,
            stall_without_reason: None,
            restart_owed: false,
            parked: None,
            status: Status::new(),
            settings: None,
            selections: None,
            exposures: None,
            exposure_sent: None,
            test_pattern: 0,
            flips: (false, false),
            exposure_timing: None,
            phase: PhaseLock::default(),
        }
    }

    /// Sends each successful start's [`Selection`] to `sink`, so the owner can show the mode the
    /// camera runs in. A send to a dropped receiver is ignored.
    #[must_use]
    pub fn with_selection_sink(mut self, sink: Sender<Selection>) -> Self {
        self.selections = Some(sink);
        self
    }

    /// Sends the exposure to `sink` each time it changes: at each start, and after each control
    /// request that moves it (the value asked, the value applied, and the clamp with its reason).
    /// A send to a dropped receiver is ignored.
    #[must_use]
    pub fn with_exposure_sink(mut self, sink: Sender<ExposureReport>) -> Self {
        self.exposures = Some(sink);
        self
    }

    /// The mode choice the running camera started with: the mode, its format and depth, and the
    /// rate asked and given. `None` while the session is not running.
    pub fn selection(&self) -> Option<&Selection> {
        self.running.as_ref().map(|running| &running.selection)
    }

    /// The exposure the running camera has: the value asked for last, the value applied, and the
    /// clamp of the last decision, with its reason. `None` while the session is not running.
    pub fn exposure(&self) -> Option<ExposureReport> {
        self.running
            .as_ref()
            .map(|running| running.controls.exposure_report())
    }

    /// Sets the sensor's initial values for the native controls of each run. Every frame the
    /// session delivers then carries its [`FrameMetadata`], and [`Session::request_controls`] posts
    /// changes. Without it the session does not start. Gain converts by the sensor's own gain law
    /// (the contract's), and a frame rate the sensor cannot take is clamped and reported.
    #[must_use]
    pub fn with_controls(mut self, initial: Initial) -> Self {
        self.settings = Some(initial);
        self
    }

    /// Sets where the sensor's exposure sits against the receiver's frame-start stamp (the
    /// sensor's timing facts). With it, each frame whose time is the receiver's own takes the middle
    /// of its exposure as its time: the lease's time and the metadata's `sensor_timestamp_ns` and
    /// [`Hop::Exposure`] are that middle, and [`Hop::Sensor`] keeps the receiver's stamp, so the
    /// metadata's `exposure_offset_ns` is the step. Without it (`None`, the default) the frame's
    /// time is the receiver's stamp.
    #[must_use]
    pub fn with_exposure_timing(mut self, timing: Option<ExposureTiming>) -> Self {
        self.exposure_timing = timing;
        self
    }

    /// Puts the camera's frames on `target`'s grid (stereo from two boards), or lets them run at
    /// their own phase (`None`). Each frame whose time is the receiver's own is compared with the
    /// grid, and single frames are lengthened or shortened by whole lines to close the error
    /// ([`crate::phase`]). Holds across the session's restarts.
    pub fn set_phase_target(&mut self, target: Option<PhaseTarget>) {
        self.phase.set_target(target);
    }

    /// The phase lock's state.
    pub fn phase_status(&self) -> PhaseStatus {
        self.phase.status()
    }

    /// Sets the test pattern written at each start (`0`: none).
    #[must_use]
    pub fn with_test_pattern(mut self, code: u16) -> Self {
        self.test_pattern = code;
        self
    }

    /// Sets the horizontal and vertical flip flags written at each start when supported.
    #[must_use]
    pub fn with_flips(mut self, horizontal: bool, vertical: bool) -> Self {
        self.flips = (horizontal, vertical);
        self
    }

    /// Posts controls to the running camera, each for the frame it applies from. Returns where each
    /// is predicted to land. The frame a value is written on is the last frame the session
    /// delivered (see `styx_native_controls`): a value written after frame `n` is delivered with
    /// frame `n + delay`. A request that is refused posts nothing.
    ///
    /// A value the camera cannot take exactly is not refused: it is moved to the nearest value it
    /// can take, and [`Session::exposure`] says what was applied and why.
    pub fn request_controls(&mut self, updates: &[Update]) -> Result<Landings, Error> {
        let running = self.running.as_mut().ok_or(Error::NotStreaming)?;
        let landings = running
            .controls
            .request(&mut running.sensor, updates)
            .map_err(Error::Controls)?;
        self.report_exposure();
        Ok(landings)
    }

    /// Sends the exposure if it differs from the last one sent. Called every frame: the check
    /// compares in place, and a report (with its clamp text) is made only when it changed.
    fn report_exposure(&mut self) {
        let Some(running) = self.running.as_ref() else {
            return;
        };
        if self
            .exposure_sent
            .as_ref()
            .is_some_and(|sent| running.controls.exposure_report_is(sent))
        {
            return;
        }
        let report = running.controls.exposure_report();
        if let Some(sink) = &self.exposures {
            let _ = sink.send(report.clone());
        }
        self.exposure_sent = Some(report);
    }

    /// The frame rate the running camera started at, as the native controls give it: the frame
    /// length, the rate that length gives, and whether the sensor's limits clamped the request.
    /// `None` while the session is not running. Later requests change the frame length; the frame
    /// metadata carries the rate in force on each frame.
    pub fn frame_rate(&self) -> Option<FrameRate> {
        self.running
            .as_ref()
            .map(|running| running.controls.initial_rate())
    }

    /// The ranges the running camera's mode gives exposure, gain and frame rate
    /// (`styx_native_controls::Ranges`). `None` while the session is not running.
    pub fn ranges(&self) -> Option<Ranges> {
        self.running
            .as_ref()
            .map(|running| running.controls.ranges())
    }

    /// The running sensor's test pattern codes, numbered from 1 (0 is no pattern). `None` while the
    /// session is not running.
    pub fn test_patterns(&self) -> Option<u16> {
        self.running.as_ref().map(|running| running.test_patterns)
    }

    /// The test pattern asked for (0: none).
    pub fn test_pattern(&self) -> u16 {
        self.test_pattern
    }

    /// Asks the sensor for test pattern `code` (0 turns it off). Written now, and again at each
    /// start. A code past the sensor's patterns is refused by the sensor, and nothing is kept.
    pub fn set_test_pattern(&mut self, code: u16) -> Result<(), Error> {
        let stop = &self.stop;
        let running = self.running.as_mut().ok_or(Error::NotStreaming)?;
        retry_busy(stop, status_is_busy, || {
            running.sensor.set_test_pattern(code)
        })
        .map_err(|status| Error::Refused(format!("sensor.set_test_pattern refused: {status:?}")))?;
        self.test_pattern = code;
        Ok(())
    }

    /// Whether the running sensor supports horizontal and vertical flips
    /// (`CameraSensor::set_flips`). `false` while the session is not running or when the sensor
    /// answered `NOT_SUPPORTED`.
    pub fn flips_supported(&self) -> bool {
        self.running.as_ref().is_some_and(|r| r.flips_supported)
    }

    /// The horizontal and vertical flip flags currently asked for (`(h_flip, v_flip)`).
    pub fn flips(&self) -> (bool, bool) {
        self.flips
    }

    /// Sets horizontal and vertical sensor flips. Written now and reapplied across restarts.
    /// Refused when the session is not streaming or the sensor does not support flips.
    pub fn set_flips(&mut self, horizontal: bool, vertical: bool) -> Result<(), Error> {
        let stop = &self.stop;
        let running = self.running.as_mut().ok_or(Error::NotStreaming)?;
        if !running.flips_supported {
            return Err(Error::Refused("sensor does not support flips".to_string()));
        }
        retry_busy(stop, status_is_busy, || {
            running.sensor.set_flips(horizontal, vertical)
        })
        .map_err(|status| Error::Refused(format!("sensor.set_flips refused: {status:?}")))?;
        self.flips = (horizontal, vertical);
        Ok(())
    }

    /// What the session is doing, and the backoff if it is waiting.
    pub fn status(&self) -> &Status {
        &self.status
    }

    /// A handle that stops this session from another thread.
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle(Arc::clone(&self.stop))
    }

    /// Brings the camera up: selects the mode, configures the receiver, starts receiver then
    /// sensor, and drops the mode's first frames. A failed attempt is backed off and retried
    /// (see the module's failure rule) until it streams, the policy turns the session off, or a
    /// stop is requested.
    ///
    /// Only this first start waits out its backoffs in the call. A fault once streaming does not:
    /// [`Session::next_event`] makes one attempt per call when the backoff is out, so the owner's
    /// thread reads its commands and shows the `Backoff` state, with its reason, between attempts.
    ///
    /// Clears a stop request and the failure count, so a stopped or turned-off session can be
    /// started again.
    pub fn start(&mut self) -> Result<(), Error> {
        self.stop.store(false, Ordering::Release);
        if self.running.is_none() {
            self.status.consecutive_failures = 0;
        }
        loop {
            self.bring_up()?;
            if self.running.is_some() {
                return Ok(());
            }
            // The backoff just scheduled, waited whole.
            let delay = self.status.next_delay.unwrap_or_default();
            self.clock.wait(delay, &self.stop);
        }
    }

    /// Manual off: stops the receiver, then the sensor, and ends any backoff in progress.
    pub fn stop(&mut self) -> Result<(), Error> {
        self.stop.store(true, Ordering::Release);
        self.status.state = State::Stopped;
        self.status.mode = None;
        self.status.selection = None;
        self.status.next_delay = None;
        self.status.retry_at = None;
        self.exposure_sent = None;
        match self.take_running() {
            Some(running) => halt(running).map_err(Error::Device),
            None => Ok(()),
        }
    }

    /// The next frame, waiting up to `timeout`.
    ///
    /// `Ok(None)` means no frame this time (or a frame was dropped because its buffer was still
    /// held), and the caller calls again. A camera stall and its return are not frames: they are
    /// waited through here, and a caller that must see them uses [`Session::next_event`]. Errors
    /// are returned only for a stop, an auto-off, an ended stream, or no running session.
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<Lease>, Error> {
        let deadline = self.clock.now() + timeout;
        loop {
            let left = deadline.saturating_sub(self.clock.now());
            match self.next_event(left)? {
                Event::Frame(lease) => return Ok(Some(lease)),
                Event::Idle => return Ok(None),
                Event::Stalled { .. } | Event::Held { .. } | Event::Resumed(_) => {}
            }
        }
    }

    /// The next event, waiting up to `timeout`: a frame, nothing in time, a stall of the camera
    /// (once per failure) or its return (once, before the first frame after it).
    ///
    /// A stall is health: the session stays, its status says `camera failed, retrying since <ns>:
    /// <reason>`, and frames resume on the same stream when the camera is back. A return that
    /// lost what it was given selects, posts and starts again on the same stream. A stream that
    /// ends for good stops the session and returns [`Error::StreamEnded`]: the owner reopens it.
    /// Other faults halt the camera and schedule its next start (see `fault`): while it backs off,
    /// each call waits at most `timeout` and answers [`Event::Idle`], and the call that finds the
    /// backoff out makes one attempt. The state ([`Session::status`]) says `Backoff`, with the
    /// reason, meanwhile.
    pub fn next_event(&mut self, timeout: Duration) -> Result<Event, Error> {
        if let Some(lease) = self.parked.take() {
            return Ok(Event::Frame(lease));
        }
        if self.restart_owed {
            return self.resume_lost(timeout);
        }
        let polled = match self.running.as_mut() {
            Some(running) => running.frames.next_event(timeout),
            None => return self.retry_step(timeout),
        };
        match polled {
            Ok(FrameEvent::Frame(mut lease)) => {
                let running = self.running.as_mut().ok_or(Error::NotStreaming)?;
                let posted = running
                    .controls
                    .frame_start(&mut running.sensor, lease.id());
                match posted {
                    // The sensor is down (its device is being retried, or its handle is the old
                    // instance's): the frame is dropped, and the stall, or the return, comes from the
                    // stream as its edge. The session does not reopen for it.
                    Err(styx_native_controls::Error::Sensor(status))
                        if status == lemnos_core::Status::NO_DEVICE
                            || status == lemnos_core::Status::STALE_HANDLE =>
                    {
                        Ok(Event::Idle)
                    }
                    Ok(()) => {
                        stamp_frame(
                            &mut lease,
                            &mut running.controls,
                            &mut running.sensor,
                            &mut self.phase,
                            running.frames.time_from_producer(),
                            running.flips_supported.then_some(self.flips),
                            wall_less_monotonic_ns,
                        );
                        // The driver's report at this frame may show a landing (or a clamp) that no
                        // request announced: the status hears of it here.
                        self.report_exposure();
                        self.last_frame_at = Some(self.clock.now());
                        self.status.held = None;
                        if self.silenced {
                            // The frames are back after a named silence: the return is told first,
                            // and this frame is given on the next call.
                            self.silenced = false;
                            self.status.stall = None;
                            self.status.last_error = Some("camera back: frames resume".to_string());
                            self.parked = Some(lease);
                            return Ok(Event::Resumed(Carried::Kept));
                        }
                        Ok(Event::Frame(lease))
                    }
                    Err(e) => {
                        self.fault(format!("controls: {e}"))?;
                        Ok(Event::Idle)
                    }
                }
            }
            Ok(FrameEvent::TimedOut) => {
                // A camera that is retrying (a named stall) is already reported: nothing more here,
                // but the device's reason when the stall was told before the reason was.
                if self.status.stall.is_some() {
                    if let Some(since_ns) = self.stall_without_reason
                        && let Some(reason) = self.sensor_reason(since_ns)
                    {
                        self.stall_without_reason = None;
                        let text = format!("camera failed, retrying since {since_ns}: {reason}");
                        self.status.stall = Some(text.clone());
                        self.status.last_error = Some(text);
                    }
                    return Ok(Event::Idle);
                }
                // A camera held by its consumer is expected to be silent: no silence is named.
                if self.status.held.is_some() {
                    return Ok(Event::Idle);
                }
                // The no-frame report is report-only: it names the silence and tells the ring's
                // readers, and it never ends or reopens the session. The session reopens only on a
                // real end of the stream or a fault its own calls found; a silence that lasts is its
                // owner's to reopen ([`Session::expects_frames`] says whether it is one).
                let since = self.last_frame_at.unwrap_or_default();
                let silent_for = self.clock.now().saturating_sub(since);
                if self.silenced || silent_for <= self.silence_bound() {
                    return Ok(Event::Idle);
                }
                self.silenced = true;
                self.status.silences += 1;
                let text = format!("no frame for {} ms", silent_for.as_millis());
                self.status.stall = Some(text.clone());
                self.status.last_error = Some(text.clone());
                Ok(Event::Stalled { since_ns: 0, text })
            }
            Ok(FrameEvent::Stalled { since_ns }) => Ok(self.stalled(since_ns)),
            Ok(FrameEvent::Held { since_ns }) => Ok(self.held(since_ns)),
            Ok(FrameEvent::Resumed(Carried::Kept)) => {
                self.last_frame_at = Some(self.clock.now());
                self.silenced = false;
                self.stall_without_reason = None;
                self.status.stall = None;
                self.status.held = None;
                self.status.last_error = Some("camera back".to_string());
                Ok(Event::Resumed(Carried::Kept))
            }
            Ok(FrameEvent::Resumed(Carried::Lost)) => {
                self.restart_owed = true;
                self.resume_lost(timeout)
            }
            Ok(FrameEvent::Ended(end)) => self.ended(end),
            // A capture stream runs no jobs; a job's end on it says nothing about the camera.
            // Starts are not turned on for the session's frames (`Frames::with_starts`).
            Ok(FrameEvent::JobEnded { .. } | FrameEvent::Started(_))
            | Err(styx_lemnos::Error::Held(_)) => Ok(Event::Idle),
            Err(e) => {
                if let Some(refusal) = e.layout_refusal() {
                    self.status.layout = Some(refusal);
                }
                self.fault(format!("frame stream: {e}"))?;
                Ok(Event::Idle)
            }
        }
    }

    /// Whether a frame should be on its way now: the camera runs, and nothing but the session's own
    /// report of a silence says why none comes. Not while Lemnos retries the camera or binds its
    /// device again, nor while the consumer holds every buffer, nor in a backoff.
    pub fn expects_frames(&self) -> bool {
        self.running.is_some()
            && !self.restart_owed
            && self.status.held.is_none()
            && (self.status.stall.is_none() || self.silenced)
    }

    /// What the session knows of a camera that went silent, one fact a string: its own state, its
    /// frame stream's counters, and what the daemon answers now. The daemon is asked until a call
    /// fails, so this waits at most one call's deadline.
    pub fn diagnose(&self) -> Vec<String> {
        let s = &self.status;
        let mut out = vec![format!(
            "session: state {:?}, starts {}, silences {}, failures {}, stall {:?}, held {:?}, \
             exposure {:?}",
            s.state, s.starts, s.silences, s.total_failures, s.stall, s.held, self.exposure_sent
        )];
        if let Some(running) = &self.running {
            let frames = &running.frames;
            let pool = frames.stats();
            out.push(format!(
                "frame stream: generation {}, {} of {} buffers in use here (hold {:?}), {} frames \
                 taken, {} reads at the hold, {} frames too late, {} dropped held, {} too long",
                frames.generation(),
                pool.in_use,
                pool.buffers,
                frames.hold(),
                pool.acquired,
                frames.at_limit(),
                frames.skipped(),
                frames.held_drops(),
                frames.oversize_drops(),
            ));
        }
        // A connection lost and made again is open too, and the camera's stream went with the first.
        let open = match (self.client.is_connected(), &self.running) {
            (false, _) => "closed",
            (true, Some(running)) if running.connection != self.client.generation() => {
                "open, made again since the camera was opened"
            }
            (true, _) => "open",
        };
        let asked = std::time::Instant::now();
        let mut answer = |what: &str, answer: Result<String, String>| {
            let ms = asked.elapsed().as_millis();
            let failed = answer.is_err();
            let text = answer.unwrap_or_else(|e| format!("no answer: {e}"));
            out.push(format!("daemon {what} (after {ms} ms): {text}"));
            failed
        };
        if answer("connection", Ok(open.to_string()))
            || answer(
                "health",
                self.client
                    .health()
                    .map(|h| format!("{h:?}"))
                    .map_err(|e| e.to_string()),
            )
            || answer(
                "devices",
                self.client
                    .list()
                    .map(|devices| {
                        devices
                            .iter()
                            .map(|d| format!("{} {:?} {:?}", d.name, d.health, d.reason))
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .map_err(|e| e.to_string()),
            )
        {
            return out;
        }
        answer(
            "stalls",
            self.client
                .last_stalls()
                .map(|stalls| format!("{stalls:?}"))
                .map_err(|e| e.to_string()),
        );
        out
    }

    /// The longest silence the report accepts before it names one: the larger of one second and four
    /// frame periods in force plus 450 ms (the frame period from the rate the camera runs at).
    fn silence_bound(&self) -> Duration {
        let floor = Duration::from_secs(1);
        let period = self
            .frame_rate()
            .map(|rate| rate.achieved_milli)
            .filter(|milli| *milli > 0)
            .map_or(Duration::ZERO, |milli| {
                // A period in nanoseconds is 1e12 / (thousandths of a frame per second).
                Duration::from_nanos(1_000_000_000_000 / u64::from(milli))
            });
        floor.max(4 * period + Duration::from_millis(450))
    }

    /// Why the stall that began at `since_ns` happened: see [`stall_reason`].
    fn sensor_reason(&self, since_ns: u64) -> Option<String> {
        let devices = self.client.list().ok()?;
        let stalls = if since_ns == 0 {
            Vec::new()
        } else {
            self.client.last_stalls().unwrap_or_default()
        };
        stall_reason(&devices, &stalls, &self.camera.sensor().name, since_ns)
    }

    /// The camera failed and is retried since `since_ns`. The reason is the one Lemnos kept for
    /// that stall (see [`Session::sensor_reason`]); a stall without one yet is read again on later
    /// waits.
    fn stalled(&mut self, since_ns: u64) -> Event {
        let reason = self.sensor_reason(since_ns);
        self.stall_without_reason = reason.is_none().then_some(since_ns);
        let reason = reason.unwrap_or_else(|| "the device gave no reason".to_string());
        // A silence named before is this stall's now, and a hold it ended is over.
        self.silenced = false;
        self.status.held = None;
        let text = format!("camera failed, retrying since {since_ns}: {reason}");
        self.status.stall = Some(text.clone());
        self.status.last_error = Some(text.clone());
        Event::Stalled { since_ns, text }
    }

    /// The camera stopped because its consumer holds every buffer of the stream, since `since_ns`.
    /// The reason is the one Lemnos kept for it (`the consumer holds every buffer ...`). Not a
    /// failure: no failure is counted, the state stays, and nothing is reopened.
    fn held(&mut self, since_ns: u64) -> Event {
        let reason = self
            .sensor_reason(since_ns)
            .unwrap_or_else(|| "the consumer holds every buffer of the stream".to_string());
        // A silence or a failure named before is this hold's now.
        self.silenced = false;
        self.stall_without_reason = None;
        self.status.stall = None;
        let text = format!("held by the consumer since {since_ns}: {reason}");
        self.status.held = Some(text.clone());
        self.status.last_error = Some(text.clone());
        Event::Held { since_ns, text }
    }

    /// Restarts the stream on the device bound again and gives the return once it has happened. A
    /// device not yet there keeps the stall in force and is tried again on a later call (after a
    /// short wait, so a caller that loops does not spin). A real refusal is a fault.
    fn resume_lost(&mut self, timeout: Duration) -> Result<Event, Error> {
        match self.restart_same_stream() {
            Ok(()) => {
                self.restart_owed = false;
                self.last_frame_at = Some(self.clock.now());
                self.silenced = false;
                self.stall_without_reason = None;
                self.status.stall = None;
                self.status.last_error =
                    Some("camera back: its device was bound again".to_string());
                Ok(Event::Resumed(Carried::Lost))
            }
            Err(Restart::NotYet) => {
                self.restart_owed = true;
                std::thread::sleep(timeout.min(RESTART_RETRY));
                Ok(Event::Idle)
            }
            Err(Restart::Failed(text)) => {
                self.restart_owed = false;
                self.fault(text)?;
                Ok(Event::Idle)
            }
        }
    }

    /// The same stream, a device bound again: selects the mode again, configures the receiver,
    /// posts the controls the session last asked for (the native controls keep them), and starts.
    /// The frame stream and its buffers are kept, so no reopen is needed.
    fn restart_same_stream(&mut self) -> Result<(), Restart> {
        let sensor_name = self.camera.sensor().name.clone();
        let client = self.client;
        let test_pattern = self.test_pattern;
        let flips = self.flips;
        let stop = &self.stop;
        let running = self
            .running
            .as_mut()
            .ok_or_else(|| Restart::Failed("no running session to restart".to_string()))?;
        // The device was bound again: the handle the session had belongs to the old instance, so the
        // sensor is opened again. A device not yet bound does not open: tried again later.
        running.sensor = client
            .open::<dyn CameraSensor>(&sensor_name)
            .map_err(|error| match open_fault(&sensor_name, error) {
                // Another build's contract is not a device still binding: the session faults, and
                // its next start names the contract.
                Fault::Contract { text, .. } => Restart::Failed(text),
                _ => Restart::NotYet,
            })?;
        let index = running.mode;
        // The receiver is still running from before the bind: it is stopped, so it can be configured
        // and started again with the sensor. The frame stream stays attached. The sensor is already
        // gone here, so this is an idle stop (no frame in flight to end): its safety is Lemnos's
        // receiver fix (an idle stop confirmed after the full bound), not this order.
        running
            .receiver
            .stop()
            .map_err(|status| restart_status(status, "receiver.stop on restart"))?;
        let mode = running
            .sensor
            .mode(index)
            .map_err(|status| restart_status(status, "sensor.mode on restart"))?;
        retry_busy(stop, status_is_busy, || running.sensor.select_mode(index))
            .map_err(|status| restart_status(status, "sensor.select_mode"))?;
        if running.flips_supported {
            retry_busy(stop, status_is_busy, || {
                running.sensor.set_flips(flips.0, flips.1)
            })
            .map_err(|status| restart_status(status, "sensor.set_flips"))?;
        }
        if test_pattern != 0 {
            retry_busy(stop, status_is_busy, || {
                running.sensor.set_test_pattern(test_pattern)
            })
            .map_err(|status| restart_status(status, "sensor.set_test_pattern"))?;
        }
        configure_receiver(&mut running.receiver, mode.link)
            .map_err(|status| restart_status(status, "receiver.configure"))?;
        // The sequence restarts at zero: the controls forget the old one and post what was asked.
        running.controls.restart();
        retry_busy(stop, controls_is_busy, || {
            running.controls.prepare(&mut running.sensor)
        })
        .map_err(|e| match e {
            styx_native_controls::Error::Sensor(status) => {
                restart_status(status, "sensor.set_controls on restart")
            }
            other => Restart::Failed(format!("controls on restart: {other}")),
        })?;
        running
            .receiver
            .start()
            .map_err(|status| restart_status(status, "receiver.start"))?;
        retry_busy(stop, status_is_busy, || running.sensor.start())
            .map_err(|status| restart_status(status, "sensor.start"))?;
        Ok(())
    }

    /// The stream ended for good: the devices are halted, the session is stopped, and the end is
    /// returned as an error so the owner reopens it.
    fn ended(&mut self, end: StreamEnd) -> Result<Event, Error> {
        let text = end.to_string();
        let text = match self.take_running() {
            Some(running) => match halt(running) {
                Ok(()) => text,
                Err(stop) => format!("{text}; {stop}"),
            },
            None => text,
        };
        self.status.stall = None;
        self.status.held = None;
        self.silenced = false;
        self.parked = None;
        self.status.state = State::Stopped;
        self.status.mode = None;
        self.status.selection = None;
        self.status.total_failures += 1;
        self.status.consecutive_failures += 1;
        self.status.last_error = Some(text.clone());
        Err(Error::StreamEnded { end, text })
    }

    /// Takes the running devices out, keeping their skipped-frame count in `skipped_done`.
    fn take_running(&mut self) -> Option<Running> {
        let running = self.running.take()?;
        self.skipped_done += running.frames.skipped();
        self.at_limit_done += running.frames.at_limit();
        Some(running)
    }

    /// Frames this session's readers were too late for, in all: the Lemnos stream's own count
    /// (`FrameStream::skipped`) over every run so far. A reader that keeps up never counts one.
    pub fn skipped(&self) -> u64 {
        self.skipped_done + self.running.as_ref().map_or(0, |r| r.frames.skipped())
    }

    /// Reads that found this session's reader at its declared hold, in all (`Frames::at_limit`,
    /// Lemnos's `AtLimit`) over every run so far: no frame was read because every buffer the reader
    /// declared was still held. A reader that gives frames back in time never counts one.
    pub fn at_limit(&self) -> u64 {
        self.at_limit_done + self.running.as_ref().map_or(0, |r| r.frames.at_limit())
    }

    /// The buffers the running stream declared it holds at once, when it was taken
    /// (`styx_lemnos::consumer_hold`); `None` while no stream runs. Every lease out of the stream,
    /// shares included, counts against it.
    pub fn hold(&self) -> Option<u32> {
        self.running.as_ref().and_then(|r| r.frames.hold())
    }

    /// Stops the devices after a fault, backs off, and starts again.
    /// Halts the camera and schedules its next start (the backoff is waited out by
    /// [`Session::next_event`], a call at a time, never here).
    fn fault(&mut self, text: String) -> Result<(), Error> {
        self.silenced = false;
        self.parked = None;
        let text = match self.take_running() {
            Some(running) => match halt(running) {
                Ok(()) => text,
                Err(stop) => format!("{text}; {stop}"),
            },
            None => text,
        };
        self.backoff_after(text)
    }

    /// No camera running: in a backoff, waits for its end (at most `timeout`), then makes one
    /// attempt. `Idle` either way; the frames come on the next call.
    fn retry_step(&mut self, timeout: Duration) -> Result<Event, Error> {
        if self.stop.load(Ordering::Acquire) {
            self.status.state = State::Stopped;
            return Err(Error::Stopped);
        }
        if self.status.state != State::Backoff {
            return Err(Error::NotStreaming);
        }
        let now = self.clock.now();
        let at = self.status.retry_at.unwrap_or(now);
        if now < at {
            self.clock.wait((at - now).min(timeout), &self.stop);
            if self.clock.now() < at {
                return Ok(Event::Idle);
            }
        }
        self.bring_up()?;
        Ok(Event::Idle)
    }

    /// One attempt to start the camera (see [`Session::start`]).
    fn bring_up(&mut self) -> Result<(), Error> {
        if self.running.is_some() {
            return Ok(());
        }
        {
            if self.stop.load(Ordering::Acquire) {
                self.status.state = State::Stopped;
                return Err(Error::Stopped);
            }
            match self.attempt() {
                Ok(running) => {
                    self.status.state = State::Streaming;
                    self.status.mode = Some(running.mode);
                    self.status.selection = Some(running.selection.clone());
                    if let Some(sink) = &self.selections {
                        let _ = sink.send(running.selection.clone());
                    }
                    self.status.starts += 1;
                    self.status.consecutive_failures = 0;
                    self.status.layout = None;
                    self.status.contract = None;
                    self.status.next_delay = None;
                    self.status.retry_at = None;
                    self.running = Some(running);
                    self.last_frame_at = Some(self.clock.now());
                    self.silenced = false;
                    self.exposure_sent = None;
                    self.report_exposure();
                    Ok(())
                }
                Err(Fault::Permanent(e)) => {
                    self.status.state = State::Stopped;
                    self.status.last_error = Some(e.to_string());
                    Err(Error::Mode(e))
                }
                Err(Fault::Retry(text)) => self.backoff_after(text),
                Err(Fault::Layout { refusal, text }) => {
                    self.status.layout = Some(refusal);
                    self.backoff_after(text)
                }
                Err(Fault::Contract { contract, text }) => {
                    self.status.contract = Some(contract);
                    self.backoff_after(text)
                }
                Err(Fault::Config(e)) => {
                    self.status.state = State::Stopped;
                    self.status.last_error = Some(e.to_string());
                    Err(e)
                }
            }
        }
    }

    /// Counts a failure, then either turns the session off (policy) or schedules the next attempt
    /// after the backoff (`retry_at`; [`Session::next_event`] waits it out a call at a time).
    fn backoff_after(&mut self, text: String) -> Result<(), Error> {
        self.status.total_failures += 1;
        self.status.consecutive_failures += 1;
        let failures = self.status.consecutive_failures;
        self.status.last_error = Some(text.clone());
        if let AutoOff::AfterFailures(limit) = self.policy.auto_off
            && failures >= limit.get()
        {
            self.status.state = State::Off;
            self.status.next_delay = None;
            self.status.retry_at = None;
            return Err(Error::AutoOff {
                failures,
                last_error: text,
            });
        }
        // A failed start has no frame stream to carry a stall: the devices are halted. The owner
        // learns of it from the state (`Backoff`), as the service does through its capture; the
        // hardware's own `Next::Stalled`/`Next::Resumed` arrive only on an attached stream and are
        // events of `next_event`.
        let delay = self.policy.backoff.delay(failures);
        self.status.state = State::Backoff;
        self.status.next_delay = Some(delay);
        self.status.retry_at = Some(self.clock.now() + delay);
        Ok(())
    }

    /// One start, in the order the Lemnos camera contracts set. Nothing is left running on a fault.
    fn attempt(&mut self) -> Result<Running, Fault> {
        let sensor_name = &self.camera.sensor().name;
        let receiver_name = &self.camera.receiver().name;
        let mut sensor: Sensor = self
            .client
            .open::<dyn CameraSensor>(sensor_name)
            .map_err(|e| open_fault(sensor_name, e))?;
        let mut receiver: Receiver = self
            .client
            .open::<dyn CameraReceiver>(receiver_name)
            .map_err(|e| open_fault(receiver_name, e))?;

        let info = refused(sensor.info(), "sensor.info")?;
        let mut modes: Vec<Mode> = Vec::with_capacity(usize::from(info.modes));
        for index in 0..info.modes {
            modes.push(refused(sensor.mode(index), "sensor.mode")?);
        }
        let mut selection = select_mode(&modes, &self.request).map_err(Fault::Permanent)?;
        let index = selection.mode;
        let mode = modes[usize::from(index)];
        let mut initial = self.settings.ok_or(Fault::Config(Error::NoControls))?;
        // No rate asked (0): the chosen mode's own, the rate its selection gives (its shortest
        // frame). The controls refuse a rate of 0.
        if initial.frame_rate_milli == 0 {
            initial.frame_rate_milli = selection.achieved_fps_milli;
        }
        let mut controls =
            NativeControls::new(&mode, initial).map_err(|e| Fault::Config(Error::Controls(e)))?;
        controls.set_exposure_timing(self.exposure_timing);

        refused(
            retry_busy(&self.stop, status_is_busy, || sensor.select_mode(index)),
            "sensor.select_mode",
        )?;
        let (h_flip, v_flip) = self.flips;
        let flips_supported = match retry_busy(&self.stop, status_is_busy, || {
            sensor.set_flips(h_flip, v_flip)
        }) {
            Ok(_) => true,
            Err(lemnos_core::Status::NOT_SUPPORTED) if !h_flip && !v_flip => false,
            Err(status) => {
                return Err(Fault::Retry(format!(
                    "sensor.set_flips refused: {status:?}"
                )));
            }
        };
        if self.test_pattern != 0 {
            let pattern = self.test_pattern;
            refused(
                retry_busy(&self.stop, status_is_busy, || {
                    sensor.set_test_pattern(pattern)
                }),
                "sensor.set_test_pattern",
            )?;
        }
        let layout = refused(
            configure_receiver(&mut receiver, mode.link),
            "receiver.configure",
        )?;
        let code = fourcc_for_packing(&mode, layout.packing).map_err(Fault::Permanent)?;
        selection.format = code;
        let mut name = [0u8; MAX_STREAM_NAME];
        let len = refused(receiver.frame_stream(&mut name), "receiver.frame_stream")?;
        let stream = name
            .get(..len)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .ok_or_else(|| Fault::Retry("receiver.frame_stream: name is not UTF-8".to_string()))?;
        // The receiver's own layout: its stride is what each frame's rows take in the buffer.
        let geometry = Geometry {
            code,
            width: layout.width,
            height: layout.height,
            stride: layout.stride,
        };
        let connection = self.client.generation();
        // The receiver's frames are the sensor's raw values: linear in light.
        let frames = open_frames_at(self.client, self.camera.receiver().index, stream, geometry)
            .map_err(|e| stream_fault(e, &format!("frame stream {stream}")))?
            .with_transfer(styx_format::Transfer::Linear);

        let mut running = Running {
            sensor,
            receiver,
            frames,
            connection,
            mode: index,
            selection,
            controls,
            test_patterns: info.test_patterns,
            flips_supported,
        };
        match running.start(mode.drop_frames, self.policy.frame_timeout, &self.stop) {
            Ok(()) => Ok(running),
            Err(fault) => Err(unwind(running, fault)),
        }
    }
}

/// Why the stall that began at `since_ns` on `sensor`'s stream happened: the reason Lemnos kept
/// for it on the sensor or a device its links lead to (a receiver's failure stalls the sensor's
/// stream too). A kept stall outlives the device's recovery, so a stall read after it ended still
/// has its reason. With no stall kept at that time (a service that keeps none, or a stall with no
/// time), the sensor's reason as its device entry gives it now. `None` when neither gives one.
fn stall_reason(
    devices: &[styx_lemnos::DeviceEntry],
    stalls: &[lemnos_client::Stall],
    sensor: &str,
    since_ns: u64,
) -> Option<String> {
    let chain = styx_lemnos::follow(devices, sensor);
    stalls
        .iter()
        .filter(|_| since_ns != 0)
        .find(|stall| stall.since_ns == since_ns && chain.iter().any(|d| d.index == stall.index))
        .map(|stall| stall.reason.clone())
        .filter(|reason| !reason.is_empty())
        .or_else(|| {
            chain
                .first()
                .map(|d| d.reason.clone())
                .filter(|reason| !reason.is_empty())
        })
}

#[cfg(test)]
mod stall_reason_tests {
    use lemnos_client::{DeviceHealth, DeviceState, Refusal, Stall};
    use styx_lemnos::DeviceEntry;

    use super::stall_reason;

    fn device(index: u32, name: &str, link: Option<&str>, reason: &str) -> DeviceEntry {
        DeviceEntry {
            index,
            name: name.to_string(),
            driver: String::new(),
            tags: Vec::new(),
            state: DeviceState::Running,
            health: DeviceHealth::Ok,
            reason: reason.to_string(),
            link: link.map(str::to_string),
            jobs: Vec::new(),
            refusal: Refusal::NONE,
        }
    }

    fn stall(index: u32, name: &str, since_ns: u64, ended_ns: Option<u64>, reason: &str) -> Stall {
        Stall {
            index,
            name: name.to_string(),
            since_ns,
            ended_ns,
            reason: reason.to_string(),
        }
    }

    fn chain(sensor_reason: &str) -> Vec<DeviceEntry> {
        vec![
            device(0, "sensor", Some("receiver"), sensor_reason),
            device(1, "receiver", None, ""),
            device(2, "elsewhere", None, ""),
        ]
    }

    #[test]
    fn a_stall_that_ended_keeps_its_reason() {
        // The sensor recovered: its entry's reason is cleared, the kept stall still has it.
        let stalls = [stall(0, "sensor", 500, Some(900), "bus error")];
        assert_eq!(
            stall_reason(&chain(""), &stalls, "sensor", 500).as_deref(),
            Some("bus error")
        );
    }

    #[test]
    fn a_linked_devices_stall_is_the_reason() {
        let stalls = [stall(1, "receiver", 500, None, "receiver overflow")];
        assert_eq!(
            stall_reason(&chain(""), &stalls, "sensor", 500).as_deref(),
            Some("receiver overflow")
        );
    }

    #[test]
    fn another_time_or_an_unlinked_device_is_not_the_reason() {
        let stalls = [
            stall(0, "sensor", 400, Some(450), "an older stall"),
            stall(2, "elsewhere", 500, None, "not this camera"),
        ];
        assert_eq!(stall_reason(&chain(""), &stalls, "sensor", 500), None);
        assert_eq!(
            stall_reason(&chain("failing now"), &stalls, "sensor", 500).as_deref(),
            Some("failing now")
        );
    }

    #[test]
    fn a_stall_with_no_time_takes_the_entrys_reason() {
        let stalls = [stall(0, "sensor", 0, None, "kept")];
        assert_eq!(
            stall_reason(&chain("now"), &stalls, "sensor", 0).as_deref(),
            Some("now")
        );
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use styx_lemnos::{LayoutRefusal, SharedLayout};

    #[test]
    fn a_layout_refusal_from_a_frame_stream_is_a_layout_fault_with_its_values() {
        let refusal = LayoutRefusal {
            which: SharedLayout::Marks,
            found: 1,
            expected: 2,
        };
        let error = styx_lemnos::Error::SharedLayout(refusal);
        match stream_fault(error, "frame stream cam") {
            Fault::Layout { refusal: got, text } => {
                assert_eq!(got, refusal);
                assert!(
                    text.contains("layout 1") && text.contains("layout 2"),
                    "{text}"
                );
            }
            _ => panic!("a layout refusal is a layout fault"),
        }
    }

    #[test]
    fn other_frame_stream_errors_stay_retries() {
        let error = styx_lemnos::Error::NoBuffers;
        assert!(matches!(
            stream_fault(error, "frame stream"),
            Fault::Retry(_)
        ));
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;

    fn mismatch() -> lemnos_client::Error {
        lemnos_client::Error::ContractMismatch {
            contract: "camera.sensor/1".to_string(),
            ours: 0x33b8_60b0_2987_233d,
            theirs: 0x4d6f_4b4b_ddf7_8636,
        }
    }

    #[test]
    fn a_contract_mismatch_at_a_device_open_is_a_contract_fault_with_discoverys_words() {
        match open_fault("cam0-sensor", mismatch()) {
            Fault::Contract { contract, text } => {
                assert_eq!(contract, "camera.sensor/1");
                // The same sentence discovery's refusal carries, after the device named.
                let words = styx_lemnos::Error::from_client(mismatch()).to_string();
                assert_eq!(text, format!("open cam0-sensor: {words}"));
            }
            _ => panic!("a contract mismatch must be a contract fault"),
        }
    }

    #[test]
    fn any_other_open_error_stays_a_retry() {
        let error = lemnos_client::Error::Disconnected;
        assert!(matches!(open_fault("cam0-sensor", error), Fault::Retry(_)));
    }
}

#[cfg(test)]
mod busy_tests {
    use super::*;

    #[test]
    fn transient_busy_settle_clears_and_succeeds() {
        let stop = AtomicBool::new(false);
        let settle_until = Instant::now() + Duration::from_millis(6);
        let mut attempts = 0usize;
        let result = retry_busy_with(
            &stop,
            Duration::from_millis(50),
            Duration::from_millis(1),
            status_is_busy,
            || {
                attempts += 1;
                if Instant::now() < settle_until {
                    Err(lemnos_core::Status::BUSY)
                } else {
                    Ok("ready")
                }
            },
        );
        assert_eq!(result, Ok("ready"));
        assert!(
            attempts >= 2,
            "should have retried across settle ({attempts})"
        );
    }

    #[test]
    fn persistent_busy_returns_busy_after_bound() {
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        let mut attempts = 0usize;
        let result: Result<(), lemnos_core::Status> = retry_busy_with(
            &stop,
            Duration::from_millis(10),
            Duration::from_millis(2),
            status_is_busy,
            || {
                attempts += 1;
                Err(lemnos_core::Status::BUSY)
            },
        );
        assert_eq!(result, Err(lemnos_core::Status::BUSY));
        assert!(attempts >= 2, "retried before giving up ({attempts})");
        assert!(start.elapsed() >= Duration::from_millis(10));
    }

    /// An answer slower than the whole bound (a machine with no processor time to give) is still
    /// followed by another try: the sensor has long settled by then.
    #[test]
    fn a_slow_busy_answer_is_tried_again() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0usize;
        let result = retry_busy_with(
            &stop,
            Duration::from_millis(5),
            Duration::from_millis(1),
            status_is_busy,
            || {
                attempts += 1;
                if attempts == 1 {
                    std::thread::sleep(Duration::from_millis(20));
                    return Err(lemnos_core::Status::BUSY);
                }
                Ok("ready")
            },
        );
        assert_eq!((result, attempts), (Ok("ready"), 2));
    }

    #[test]
    fn stop_cancels_busy_retry_at_once() {
        let stop = AtomicBool::new(true);
        let mut attempts = 0usize;
        let result: Result<(), lemnos_core::Status> = retry_busy_with(
            &stop,
            Duration::from_millis(500),
            Duration::from_millis(10),
            status_is_busy,
            || {
                attempts += 1;
                Err(lemnos_core::Status::BUSY)
            },
        );
        assert_eq!(result, Err(lemnos_core::Status::BUSY));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn non_busy_error_returns_without_retrying() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0usize;
        let result: Result<(), lemnos_core::Status> = retry_busy_with(
            &stop,
            Duration::from_millis(50),
            Duration::from_millis(2),
            status_is_busy,
            || {
                attempts += 1;
                Err(lemnos_core::Status::IO)
            },
        );
        assert_eq!(result, Err(lemnos_core::Status::IO));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn controls_is_busy_matches_only_sensor_busy() {
        assert!(controls_is_busy(&styx_native_controls::Error::Sensor(
            lemnos_core::Status::BUSY
        )));
        assert!(!controls_is_busy(&styx_native_controls::Error::Sensor(
            lemnos_core::Status::IO
        )));
        assert!(!controls_is_busy(
            &styx_native_controls::Error::NotStreaming
        ));
    }
}

/// Attach the controls for this frame and feed its timestamp back to the sensor.
/// Read the clock offset only when the camera is following a shared grid.
fn stamp_frame<S: CameraSensor + ?Sized>(
    lease: &mut Lease,
    controls: &mut NativeControls,
    sensor: &mut S,
    phase: &mut PhaseLock,
    from_producer: bool,
    flips: Option<(bool, bool)>,
    wall_offset_ns: impl FnOnce() -> i64,
) {
    let (id, timestamp_ns) = (lease.id(), lease.timestamp_ns());
    let (mut metadata, offset): (FrameMetadata, _) = controls.metadata_and_offset(id, timestamp_ns);
    if let Some((horizontal, vertical)) = flips {
        metadata.controls[styx_controls::Control::HFlip.index()] =
            styx_controls::ControlValue::Flag(horizontal);
        metadata.controls[styx_controls::Control::VFlip.index()] =
            styx_controls::ControlValue::Flag(vertical);
    }
    // Preserve the receiver stamp even when timing places the exposure's middle
    // elsewhere. A timestamp taken on arrival cannot drive phase lock.
    let mut moved = None;
    if from_producer {
        metadata.hops.set(Hop::Sensor, timestamp_ns);
        if let Some(offset) = offset {
            let middle = timestamp_ns.saturating_add_signed(-offset);
            metadata.sensor_timestamp_ns = middle;
            metadata.hops.set(Hop::Exposure, middle);
            moved = Some(middle);
        }
        // Feedback uses the same time as the lease. A busy sensor gets a fresh
        // correction from the next frame's error.
        let time = match phase.target() {
            Some(target) if target.shared => metadata
                .sensor_timestamp_ns
                .saturating_add_signed(wall_offset_ns()),
            _ => metadata.sensor_timestamp_ns,
        };
        if let Some((frame, lines)) = phase.step(
            id,
            time,
            controls.line_time_ps(),
            controls.frame_length_delay(),
        ) && let Ok((landing, taken)) = controls.nudge_frame_length(sensor, frame, lines)
        {
            phase.posted(landing, taken);
        }
    }
    metadata
        .hops
        .set(Hop::Dequeued, styx_lemnos::monotonic_ns());
    if let Some(meta) = lease.meta_mut() {
        *meta = metadata;
    }
    // The session still owns the lease exclusively until it hands the frame out.
    if let Some(middle) = moved {
        let entry = styx_frame::FrameEntry {
            timestamp_ns: middle,
            ..*lease.entry()
        };
        let _ = lease.set_entry(entry);
    }
}

#[cfg(test)]
#[path = "phase_pair.rs"]
mod phase_pair;

/// Configures the receiver, preferring packed link samples and falling back to 16-bit unpacked
/// words for 10/12/14-bit modes when the receiver rejects `Packing::Packed` with `INVALID_ARGUMENT`
/// (e.g. Allwinner DMA140).
fn configure_receiver(
    receiver: &mut Receiver,
    link: LinkConfig,
) -> Result<FrameLayout, lemnos_core::Status> {
    configure_receiver_with(link, |link, packing| receiver.configure(link, packing))
}

fn configure_receiver_with<T>(
    link: LinkConfig,
    mut configure: impl FnMut(LinkConfig, Packing) -> Result<T, lemnos_core::Status>,
) -> Result<T, lemnos_core::Status> {
    match configure(link, Packing::Packed) {
        Ok(layout) => Ok(layout),
        Err(lemnos_core::Status::INVALID_ARGUMENT) if matches!(link.bit_depth, 10 | 12 | 14) => {
            configure(link, Packing::Unpacked16)
        }
        Err(status) => Err(status),
    }
}

#[cfg(test)]
mod configure_receiver_tests {
    use super::*;

    fn link(bit_depth: u8) -> LinkConfig {
        LinkConfig {
            bit_depth,
            ..LinkConfig::default()
        }
    }

    #[test]
    fn falls_back_to_unpacked16_only_for_10_12_14_on_invalid_argument() {
        let mut seen = Vec::new();
        let got = configure_receiver_with(link(10), |_, packing| {
            seen.push(packing);
            Ok(packing)
        });
        assert_eq!(got, Ok(Packing::Packed));
        assert_eq!(seen, [Packing::Packed]);

        for bits in [10u8, 12, 14] {
            let mut seen = Vec::new();
            let got = configure_receiver_with(link(bits), |_, packing| {
                seen.push(packing);
                if packing == Packing::Packed {
                    Err(lemnos_core::Status::INVALID_ARGUMENT)
                } else {
                    Ok(packing)
                }
            });
            assert_eq!(got, Ok(Packing::Unpacked16));
            assert_eq!(seen, [Packing::Packed, Packing::Unpacked16]);
        }

        let mut seen = Vec::new();
        let got = configure_receiver_with(link(8), |_, packing| {
            seen.push(packing);
            Err::<Packing, _>(lemnos_core::Status::INVALID_ARGUMENT)
        });
        assert_eq!(got, Err(lemnos_core::Status::INVALID_ARGUMENT));
        assert_eq!(seen, [Packing::Packed]);

        let mut seen = Vec::new();
        let got = configure_receiver_with(link(10), |_, packing| {
            seen.push(packing);
            Err::<Packing, _>(lemnos_core::Status::BUSY)
        });
        assert_eq!(got, Err(lemnos_core::Status::BUSY));
        assert_eq!(seen, [Packing::Packed]);
    }
}

/// The wall clock less `CLOCK_MONOTONIC` now, ns: the monotonic clock read either side of the
/// wall clock and their middle taken. What moves a frame's time onto shared time (the wall clock
/// Orion's time sync keeps the same on every board).
fn wall_less_monotonic_ns() -> i64 {
    let before = styx_lemnos::monotonic_ns();
    let wall = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    let after = styx_lemnos::monotonic_ns();
    wall.saturating_sub(i64::try_from(before / 2 + after / 2).unwrap_or(i64::MAX))
}
