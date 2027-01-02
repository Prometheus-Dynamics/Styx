//! A camera's processed stream: raw frames through an ISP, published beside the raw stream.
//!
//! With `isp` set in a camera's config (see [`crate::config::CameraConfig::isp`]), each attempt at
//! the camera runs one more thread, the camera's ISP thread. The capture thread offers it each raw
//! frame through a hand-off of at most [`HANDOFF`] frames (see [`hold_for`]: fewer when the
//! camera's pool is small); a frame that finds the hand-off full is skipped for the ISP and counted
//! (`isp_skipped`), and the raw socket still publishes it. The status says how many frames got a
//! picture against how many were asked for (`isp_made`), and while frames go without one, why,
//! with the ISP's measured time a frame against the camera's interval (`isp_short`). The ISP thread
//! makes pictures with the PiSP back end ([`styx_pisp::LiveIsp`]) or the soft ISP
//! ([`styx_soft::SoftIspStage`]) and publishes output 0 on `<camera socket>.isp0.sock` and, when
//! `isp_second` is set, output 1 on `.isp1.sock`.
//!
//! - **The copy.** The back end does not read CSI-2 packed raw or uncompressed 8-bit Bayer, so
//!   each raw frame is put into a back-end input buffer in one pass ([`styx_pisp::input`]: 8-bit
//!   Bayer widened to 16-bit, or RAW10 unpacked to 16-bit), counted at site `pisp-be-input` with
//!   the bytes read and written. The outputs are not copied: they are published from the back
//!   end's own buffers.
//! - **One producer per output across a switch.** Each output's pool holds the back end's output
//!   buffers (mirrored by descriptor, read-only) and the soft ISP's own buffers, so a picture from
//!   either goes out on the same producer and its readers stay connected when the camera switches
//!   between them. A back-end buffer stays held (its lease kept here) until the producer and its
//!   readers have let the frame go.
//! - **Outputs of one ISP job share the entry id.** Every output's frame is entered with its raw
//!   frame's id and time (the ring entry's `id` and `timestamp_ns`), on the back end and on the
//!   soft ISP alike, so a reader of `.isp0.sock` and `.isp1.sock` pairs the two pictures of one job
//!   by `id` (a pyramid's levels). Each output publishes on its own: one may drop a frame the other
//!   published (no free buffer, a slow reader), so a pairing drops a frame with no partner and does
//!   not wait for it; a camera restart starts the ids again.
//! - **Which ISP made a frame.** Each frame's metadata says so ([`MadeBy`]); the producer's state
//!   page carries the ISP in force, the switches, the refusals and the last reason with its time;
//!   the camera's status line carries the same.
//! - **3A.** With `aaa = true` the camera's 3A loop runs on this thread after each frame is
//!   published (see `aaa`): its statistics come from the back end's input pass or the soft ISP's
//!   own, its settings go to the next frame, and its exposure and gain to the capture thread.
//!   Without it, exposure and gain stay as set and the ISP runs neutral settings (unity white
//!   balance, identity colour matrix, the sRGB curve).
//!
//! With `isp = "auto"` the [`Switcher`] picks the ISP per frame: a frame the back end refuses is
//! made by the soft ISP, so its readers lose no frame to the refusal.

#[cfg(feature = "pisp")]
use std::os::fd::{AsFd, BorrowedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(any(feature = "pisp", feature = "soft"))]
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use styx_controls::FrameMetadata;
#[cfg(any(feature = "pisp", feature = "soft"))]
use styx_controls::{Hop, MadeBy, WIRE_BYTES};
#[cfg(any(feature = "pisp", feature = "soft"))]
use styx_format::{MediaFormat, Resolution, ToneCurve, Transfer};
use styx_frame::FrameLease;
#[cfg(any(feature = "pisp", feature = "soft"))]
use styx_frame::{BufferMemory, BufferSize, FdMemory, FrameEntry, FramePool, Layouts};
#[cfg(feature = "pisp")]
use styx_frame::MemoryKind;
use styx_lemnos::DeviceEntry;
#[cfg(feature = "pisp")]
use styx_pisp::back_end::image_layouts;
#[cfg(feature = "pisp")]
use styx_pisp::{BackEndBuilder, Geometry, InputForm, Output};
#[cfg(any(feature = "pisp", feature = "soft"))]
use styx_settings::IspSettings;
use styx_socket::{Accepted, HandshakePlan};
#[cfg(any(feature = "pisp", feature = "soft"))]
use styx_socket::{IspActive, IspState, Producer, StreamEnd};
#[cfg(feature = "soft")]
use styx_soft::{Options, SoftIspStage, StatsConfig};

#[cfg(feature = "pisp")]
use crate::be_hub::BackEndHandle;
use crate::be_hub::BackEndHub;
#[cfg(any(feature = "pisp", feature = "soft"))]
use crate::config::IspMode;
use crate::config::{IspOutputs, IspPlan};
#[cfg(any(feature = "pisp", feature = "soft"))]
use crate::isp_switch::{Route, Switcher};
use crate::slot::Slot;
#[cfg(any(feature = "pisp", feature = "soft"))]
use crate::turn::Rotation;

#[cfg(all(not(feature = "pisp"), feature = "soft"))]
#[derive(Clone, Copy)]
struct Output {
    media: MediaFormat,
    stride_align: u32,
}

/// Raw frames waiting for the ISP thread at most.
pub(crate) const HANDOFF: usize = 1;
/// The fewest frames older than the newest that readers of the raw socket must be able to hold
/// while the ISP runs; a pool that cannot leave them that many refuses `isp`.
pub(crate) const RAW_READERS_MIN: usize = 1;

/// The ISP's share of a camera's pool: the hand-off depth, the reserve the raw producer keeps with
/// the ISP's frames in it, and what that leaves raw readers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IspHold {
    /// Raw frames that may wait for the ISP (1 or 2).
    pub depth: usize,
    /// The raw producer's reserve: the camera's own (`base`) plus the ISP's raw frames (the
    /// hand-off and the one it works on).
    pub reserve: usize,
    /// Frames older than the newest that raw readers together may hold
    /// (`buffers - reserve - 1`).
    pub readers: usize,
}

/// The ISP's share for a pool of `buffers` whose camera keeps `base` (the reserve without the ISP,
/// `worker::reserve_for`): the deepest hand-off, up to [`HANDOFF`], that still leaves raw readers
/// [`RAW_READERS_MIN`] frames. `Err` names `isp` and the numbers when even a hand-off of one
/// leaves them fewer: the service refuses the processed stream rather than starve the raw one.
pub(crate) fn hold_for(buffers: usize, base: usize) -> Result<IspHold, String> {
    // readers = buffers - (base + depth + 1) - 1 >= RAW_READERS_MIN
    let room = buffers.saturating_sub(base + 2 + RAW_READERS_MIN);
    let depth = room.min(HANDOFF);
    if depth == 0 {
        return Err(format!(
            "isp refused: the camera's pool has {buffers} buffers and keeps {base}; the ISP needs \
             2 more (a hand-off of 1 and the frame in hand), which would leave raw readers \
             {} frames, fewer than {RAW_READERS_MIN}",
            buffers.saturating_sub(base + 3)
        ));
    }
    let reserve = base + depth + 1;
    Ok(IspHold {
        depth,
        reserve,
        readers: buffers - reserve - 1,
    })
}
/// The soft ISP's buffers per output.
const SOFT_BUFFERS: usize = 4;
/// The ring's history, in entries, for each processed socket.
const HISTORY: u32 = 8;
/// Output rows are aligned to this many bytes, for the back end and the soft ISP alike: the back
/// end's own alignment (its input's too), so the size each output needs is the size the device
/// gives for it.
const STRIDE_ALIGN: u32 = 16;
/// How long the ISP thread waits for a frame before it looks at its readers again.
const FRAME_WAIT: Duration = Duration::from_millis(20);
/// Most readers held waiting for the first frame's [`Stage::open`] before excess ones are closed.
#[cfg(any(feature = "pisp", feature = "soft"))]
const MAX_PENDING_HANDSHAKES: usize = 32;
/// Room for `isp_short`'s text, made when the ISP thread starts: the longest says about 150 bytes,
/// so a frame that goes short under load never grows it on the ISP thread.
pub(crate) const SHORT_TEXT_ROOM: usize = 256;

type HandshakeReply = Sender<Option<(u64, HandshakePlan)>>;

/// A reader on a processed socket, routed to the ISP thread.
#[derive(Debug)]
pub(crate) enum IspSocket {
    /// A reader asks for its handshake plan on output `output`; `None` when nothing is published.
    Handshake {
        output: usize,
        reply: Sender<Option<(u64, HandshakePlan)>>,
    },
    /// A reader answered its handshake: attach it to that output's producer of `planned`.
    Attach {
        output: usize,
        planned: u64,
        accepted: Accepted,
    },
    /// Change the processed outputs at run time (`isp` on the control socket). The control
    /// socket has set [`Slot::switching`]; the ISP thread answers and clears it.
    Outputs {
        asked: IspOutputs,
        reply: crate::mode::SwitchReply,
    },
}

#[derive(Debug)]
struct HandoffSlot {
    pending: Option<FrameLease<FrameMetadata>>,
    feed_closed: bool,
    frames_closed: bool,
}

#[derive(Debug)]
struct HandoffShared {
    slot: Mutex<HandoffSlot>,
    wake: Condvar,
    /// Raw frames the ISP holds now: waiting in the hand-off or in hand.
    outstanding: AtomicUsize,
    /// Why `isp` is refused for this attempt ([`Feed::refuse`]); the ISP thread reports it and ends.
    refused: Mutex<Option<String>>,
}

/// The capture thread's side: offers raw frames to the ISP thread through a 1-slot latest-frame
/// hand-off that evicts any superseded older frame.
#[derive(Debug)]
pub(crate) struct Feed {
    shared: Arc<HandoffShared>,
    /// The hand-off depth for this attempt ([`hold_for`]); 0 until set, and while refused.
    depth: AtomicUsize,
}

impl Feed {
    /// Refuses `isp` for this attempt: nothing is offered, and the ISP thread puts `why` in the
    /// status and ends. The raw stream is unaffected.
    pub(crate) fn refuse(&self, why: String) {
        self.depth.store(0, Ordering::Release);
        *self
            .shared
            .refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(why);
        self.shared.wake.notify_all();
    }

    /// Raw frames the ISP holds now: waiting in the hand-off or in hand.
    pub(crate) fn outstanding(&self) -> usize {
        self.shared.outstanding.load(Ordering::Acquire)
    }

    /// Sets the hand-off depth once the pool is known; 0 sends the ISP nothing.
    pub(crate) fn set_depth(&self, depth: usize) {
        self.depth.store(depth.min(HANDOFF), Ordering::Release);
    }

    /// Offers `raw` to the ISP's 1-slot latest-frame hand-off. If a previous unconsumed frame is
    /// still waiting in the slot, it is evicted and counted (`isp_skipped`) so the ISP always gets
    /// the newest frame. Nothing is offered while the depth is 0.
    pub(crate) fn offer(&self, raw: &FrameLease<FrameMetadata>, slot: &Slot) {
        if self.depth.load(Ordering::Acquire) == 0 {
            return;
        }
        let evicted = {
            let mut guard = self
                .shared
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if guard.frames_closed {
                return;
            }
            let prev = guard.pending.replace(raw.share());
            if prev.is_none() {
                self.shared.outstanding.fetch_add(1, Ordering::AcqRel);
            }
            prev
        };
        self.shared.wake.notify_one();
        if let Some(evicted) = evicted {
            drop(evicted);
            slot.isp_skipped();
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        let mut guard = self
            .shared
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.feed_closed = true;
        drop(guard);
        self.shared.wake.notify_all();
    }
}

/// The hand-off between the capture thread and the ISP thread.
pub(crate) fn handoff() -> (Feed, Frames) {
    let shared = Arc::new(HandoffShared {
        slot: Mutex::new(HandoffSlot {
            pending: None,
            feed_closed: false,
            frames_closed: false,
        }),
        wake: Condvar::new(),
        outstanding: AtomicUsize::new(0),
        refused: Mutex::new(None),
    });
    (
        Feed {
            shared: Arc::clone(&shared),
            depth: AtomicUsize::new(0),
        },
        Frames { shared },
    )
}

/// The ISP thread's side of the hand-off. Each raw frame taken counts as held until it is let go
/// ([`Frames::done`]).
#[derive(Debug)]
pub(crate) struct Frames {
    shared: Arc<HandoffShared>,
}

impl Frames {
    /// Why `isp` was refused for this attempt, once.
    fn refused(&self) -> Option<String> {
        self.shared
            .refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn recv_timeout(&self, wait: Duration) -> Result<FrameLease<FrameMetadata>, RecvTimeoutError> {
        let deadline = Instant::now() + wait;
        let mut guard = self
            .shared
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(raw) = guard.pending.take() {
                return Ok(raw);
            }
            if guard.feed_closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(RecvTimeoutError::Timeout);
            };
            if rem.is_zero() {
                return Err(RecvTimeoutError::Timeout);
            }
            let (next, res) = self
                .shared
                .wake
                .wait_timeout(guard, rem)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
            if res.timed_out() && guard.pending.is_none() {
                return Err(if guard.feed_closed {
                    RecvTimeoutError::Disconnected
                } else {
                    RecvTimeoutError::Timeout
                });
            }
        }
    }

    /// The ISP let a raw frame go.
    fn done(&self, raw: FrameLease<FrameMetadata>) {
        drop(raw);
        self.shared.outstanding.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Drop for Frames {
    fn drop(&mut self) {
        let leftover = {
            let mut guard = self
                .shared
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.frames_closed = true;
            guard.pending.take()
        };
        if let Some(leftover) = leftover {
            drop(leftover);
            self.shared.outstanding.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// What the ISP thread needs from its camera.
pub(crate) struct Context<'a> {
    pub plan: IspPlan,
    pub slot: &'a Slot,
    pub lemnos_socket: Option<PathBuf>,
    /// The camera's ISP devices, in link order (native cameras; empty for the others).
    pub isps: Vec<DeviceEntry>,
    /// Shared PiSP back-end hub for fair scheduling across cameras sharing one back end.
    pub back_ends: Arc<BackEndHub>,
    /// How long to wait between tries to open the ISP.
    pub backoff: styx_native_run::Backoff,
    /// The policy's clock (the service's, injected in tests).
    pub now: &'a (dyn Fn() -> Duration + Sync),
    /// Where the 3A loop's tuning is searched first (the config's `tuning_dirs`).
    pub tuning_dirs: &'a [PathBuf],
    /// Lemnos `camera.sensor/1` identity string, when reported by the native sensor.
    pub sensor_identity: Option<String>,
    /// Lemnos sensor device driver name, used as a fallback tuning key when `identity` is absent.
    pub sensor_driver: Option<String>,
    /// Shared Vulkan context for `styx-gpu` (probed lazily at most once per service).
    #[cfg(feature = "gpu-isp")]
    pub gpu_context: &'a std::sync::OnceLock<Result<styx_gpu::GpuContext, String>>,
    /// Optional GPU lease hook (for example, an adapter around Lemnos `gpu-lease/1`).
    #[cfg(feature = "gpu-isp")]
    pub gpu_lease: Option<Arc<dyn styx_gpu::GpuLease>>,
}

/// When something that failed to open is tried again: after the service's backoff, for as long as
/// it fails.
#[derive(Debug, Default)]
struct Retry {
    failures: u32,
    due: Option<Duration>,
}

impl Retry {
    #[cfg(any(feature = "pisp", feature = "soft"))]
    fn failing(&self) -> bool {
        self.due.is_some()
    }

    #[cfg(any(feature = "pisp", feature = "soft"))]
    fn due(&self, now: Duration) -> bool {
        self.due.is_none_or(|due| now >= due)
    }

    #[cfg(any(feature = "pisp", feature = "soft"))]
    fn failed(&mut self, now: Duration, backoff: styx_native_run::Backoff) {
        self.failures = self.failures.saturating_add(1);
        self.due = Some(now + backoff.delay(self.failures));
    }
}

#[cfg(not(any(feature = "pisp", feature = "soft")))]
pub(crate) fn run(ctx: &Context<'_>, frames: &Frames) {
    let (tx, sockets) = std::sync::mpsc::channel();
    ctx.slot.set_isp_route(Some(tx));
    ctx.slot.isp_starting(ctx.plan.mode);
    let reason = "isp: neither pisp nor soft ISP is enabled in this build";
    let mut down_shown = false;
    loop {
        if let Some(why) = frames.refused() {
            ctx.slot.isp_down(&why, styx_socket::clock_ns());
            break;
        }
        while let Ok(msg) = sockets.try_recv() {
            match msg {
                IspSocket::Handshake { reply, .. } => {
                    let _ = reply.send(None);
                }
                IspSocket::Outputs { reply, .. } => {
                    let _ = reply.send(Err(reason.to_string()));
                }
                IspSocket::Attach { .. } => {}
            }
        }
        match frames.recv_timeout(FRAME_WAIT) {
            Ok(raw) => {
                if !down_shown {
                    down_shown = true;
                    ctx.slot.isp_down(reason, styx_socket::clock_ns());
                }
                frames.done(raw);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    ctx.slot.set_isp_route(None);
    ctx.slot.isp_stopped();
}

#[cfg(feature = "aaa")]
pub(crate) use inline::try_run_inline;

/// Inline hardware ISP stages (`rkisp`, `k230`): processed frames originate on the ISP's own
/// `mainpath` / `k230isp-frames` stream, not `isp::Feed`. This driver loop posts parameters built
/// from `IspSettings` and pulls hardware statistics into the 3A loop.
#[cfg(feature = "aaa")]
mod inline {
    use std::time::Duration;

    use styx_aaa::Statistics;
    use styx_settings::IspSettings;

    use super::{Context, FRAME_WAIT, RecvTimeoutError};
    use crate::config::IspMode;

    /// An active inline hardware ISP session paired with its 3A statistics/params loop.
    pub(crate) enum InlineStage {
        #[cfg(feature = "rkisp")]
        Rkisp {
            isp: styx_rkisp::Isp,
            params: styx_rkisp::Params,
            width: u32,
            height: u32,
            frame: u32,
        },
        #[cfg(feature = "k230")]
        K230 {
            isp: styx_k230::Isp,
            cfa: styx_soft::CfaPattern,
            width: u32,
            height: u32,
        },
        #[allow(dead_code)]
        Unavailable(&'static str),
    }

    impl InlineStage {
        #[cfg_attr(not(any(feature = "rkisp", feature = "k230")), allow(unused_variables))]
        pub(crate) fn open(ctx: &Context<'_>, mode: IspMode, width: u32, height: u32) -> Result<Self, String> {
            let Some(socket) = ctx.lemnos_socket.as_deref() else {
                return Err(format!("{}: no lemnos_socket configured", mode.name()));
            };
            let Some(device) = ctx.isps.first() else {
                return Err(format!("{}: no camera.isp/1 device in camera chain", mode.name()));
            };
            match mode {
                #[cfg(feature = "rkisp")]
                IspMode::Rkisp => {
                    let client = styx_lemnos::connect(socket, "styx-service-rkisp")
                        .map_err(|e| format!("rkisp connect: {e}"))?;
                    let isp = styx_rkisp::Isp::open(&client, device)
                        .map_err(|e| format!("rkisp open: {e}"))?;
                    let generation = isp.generation();
                    Ok(Self::Rkisp {
                        isp,
                        params: styx_rkisp::Params::new(generation),
                        width,
                        height,
                        frame: 0,
                    })
                }
                #[cfg(not(feature = "rkisp"))]
                IspMode::Rkisp => Err("rkisp: feature `rkisp` is not enabled in this build".to_string()),
                #[cfg(feature = "k230")]
                IspMode::K230 => {
                    let client = styx_lemnos::connect(socket, "styx-service-k230")
                        .map_err(|e| format!("k230 connect: {e}"))?;
                    let isp = styx_k230::Isp::open(&client, device, Duration::from_secs(2))
                        .map_err(|e| format!("k230 open: {e}"))?;
                    Ok(Self::K230 {
                        isp,
                        cfa: styx_soft::CfaPattern::Rggb,
                        width,
                        height,
                    })
                }
                #[cfg(not(feature = "k230"))]
                IspMode::K230 => Err("k230: feature `k230` is not enabled in this build".to_string()),
                _ => Err(format!("{}: not an inline ISP mode", mode.name())),
            }
        }

        /// Posts `settings` to the inline ISP and waits for its statistics into `stats`.
        /// Returns `Ok(true)` when statistics were decoded for this step.
        #[cfg_attr(not(any(feature = "rkisp", feature = "k230")), allow(unused_variables))]
        pub(crate) fn step(
            &mut self,
            settings: &IspSettings,
            timeout: Duration,
            stats: &mut Statistics,
        ) -> Result<bool, String> {
            match self {
                #[cfg(feature = "rkisp")]
                Self::Rkisp {
                    isp,
                    params,
                    width,
                    height,
                    frame,
                } => {
                    params
                        .apply(settings, *frame, *width, *height)
                        .map_err(|e| format!("rkisp params: {e}"))?;
                    *frame = frame.wrapping_add(1);
                    let outputs = [lemnos_contract_camera_isp::NO_BUFFER; lemnos_contract_camera_isp::MAX_OUTPUTS];
                    let _posted = isp
                        .post(params, outputs)
                        .map_err(|e| format!("rkisp post: {e}"))?;
                    let pixels_per_zone = (*width * *height / 225).max(1);
                    isp.statistics(timeout, pixels_per_zone, stats)
                        .map(|id| id.is_some())
                        .map_err(|e| format!("rkisp stats: {e}"))
                }
                #[cfg(feature = "k230")]
                Self::K230 {
                    isp,
                    cfa,
                    width,
                    height,
                } => {
                    let _ = timeout;
                    let id = isp
                        .post_settings(settings, *cfa, (*width, *height))
                        .map_err(|e| format!("k230 post: {e}"))?;
                    isp.statistics(id, (*width, *height), stats)
                        .map_err(|e| format!("k230 stats: {e}"))?;
                    Ok(true)
                }
                Self::Unavailable(msg) => Err((*msg).to_string()),
            }
        }
    }

    /// Runs the inline ISP 3A loop when `ctx.plan.mode` is `IspMode::Rkisp` or `IspMode::K230`.
    /// Returns `true` if handled (whether opened or failed), `false` for non-inline modes.
    pub(crate) fn try_run_inline(ctx: &Context<'_>, frames: &super::Frames) -> bool {
        if !matches!(ctx.plan.mode, IspMode::Rkisp | IspMode::K230) {
            return false;
        }
        ctx.slot.isp_starting(ctx.plan.mode);
        let width = ctx.slot.settings.width.unwrap_or(1280);
        let height = ctx.slot.settings.height.unwrap_or(720);
        let mut stage = match InlineStage::open(ctx, ctx.plan.mode, width, height) {
            Ok(s) => s,
            Err(why) => {
                ctx.slot.isp_down(&why, styx_socket::clock_ns());
                while !matches!(frames.recv_timeout(FRAME_WAIT), Err(RecvTimeoutError::Disconnected)) {
                    if let Some(raw) = frames.refused() {
                        ctx.slot.isp_down(&raw, styx_socket::clock_ns());
                        break;
                    }
                }
                ctx.slot.isp_stopped();
                return true;
            }
        };
        let mut settings = IspSettings::neutral(0.0);
        let mut stats = Statistics::default();
        loop {
            if let Some(why) = frames.refused() {
                ctx.slot.isp_down(&why, styx_socket::clock_ns());
                break;
            }
            match stage.step(&settings, FRAME_WAIT, &mut stats) {
                Ok(true) => {
                    ctx.slot.aaa_alive(styx_socket::clock_ns());
                    let _ = &mut settings;
                }
                Ok(false) => {}
                Err(why) => {
                    ctx.slot.isp_down(&why, styx_socket::clock_ns());
                }
            }
            match frames.recv_timeout(FRAME_WAIT) {
                Ok(raw) => frames.done(raw),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        ctx.slot.isp_stopped();
        true
    }
}

/// The ISP thread: runs until the capture thread drops its [`Feed`].
#[cfg(any(feature = "pisp", feature = "soft"))]
pub(crate) fn run(ctx: &Context<'_>, frames: &Frames) {
    #[cfg(feature = "aaa")]
    if try_run_inline(ctx, frames) {
        return;
    }
    let (tx, sockets) = std::sync::mpsc::channel();
    ctx.slot.set_isp_route(Some(tx));
    ctx.slot.isp_starting(ctx.plan.mode);
    let mut stage: Option<Stage> = None;
    let mut retry = Retry::default();
    let mut said = String::new();
    let mut expected = false;
    // The outputs in force: the config's, or the ones set at run time.
    let mut plan = ctx.plan;
    // A run-time output change waiting for the next raw frame (it needs the frame's format).
    let mut asked: Option<(IspOutputs, crate::mode::SwitchReply)> = None;
    // Readers that connected while this attempt is still opening its stage (e.g. immediately after
    // a mode switch's `Reconfigured` or `switched` reply): answered once `Stage::open` finishes,
    // or closed with `None` if it fails or the thread ends. Never pushed to in steady state.
    let mut pending: Vec<(usize, HandshakeReply)> = Vec::new();
    loop {
        if let Some(why) = frames.refused() {
            eprintln!("styx-service: camera {}: isp down: {why}", ctx.slot.id);
            ctx.slot.isp_down(&why, styx_socket::clock_ns());
            break;
        }
        serve_readers(
            &sockets,
            stage.as_mut(),
            retry.failing(),
            &mut pending,
            &mut asked,
        );
        match frames.recv_timeout(FRAME_WAIT) {
            Ok(raw) => {
                if !expected {
                    expected = true;
                    ctx.slot.isp_picture_expected(styx_socket::clock_ns());
                }
                if let Some((outputs, reply)) = asked.take() {
                    let answer = change_outputs(ctx, &mut stage, &mut plan, outputs, &raw);
                    if answer.is_ok() {
                        retry = Retry::default();
                    }
                    // Cleared before the answer: the asker's next control call must not find the
                    // camera still switching (a race seen in the gate at load 41 and 65).
                    ctx.slot
                        .switching
                        .store(false, std::sync::atomic::Ordering::Release);
                    let _ = reply.send(answer);
                }
                if stage.is_none() && retry.due((ctx.now)()) {
                    match Stage::open(ctx, plan, &raw) {
                        Ok(opened) => {
                            ctx.slot.isp_outputs_in_force(plan.outputs(), false);
                            stage = Some(opened);
                            if retry.failing() {
                                eprintln!(
                                    "styx-service: camera {}: isp up after {} refused tries",
                                    ctx.slot.id, retry.failures
                                );
                            }
                            retry = Retry::default();
                            said.clear();
                            for (output, reply) in pending.drain(..) {
                                let _ = reply.send(handshake_answer(stage.as_ref(), output));
                            }
                        }
                        Err(reason) => {
                            // No processed stream until a try opens it: the reason is the status.
                            retry.failed((ctx.now)(), ctx.backoff);
                            if reason != said {
                                eprintln!(
                                    "styx-service: camera {}: isp down, trying again: {reason}",
                                    ctx.slot.id
                                );
                                said.clone_from(&reason);
                            }
                            ctx.slot.isp_down(&reason, styx_socket::clock_ns());
                            for (_, reply) in pending.drain(..) {
                                let _ = reply.send(None);
                            }
                        }
                    }
                }
                if let Some(stage) = stage.as_mut() {
                    stage.frame(ctx, &raw);
                }
                frames.done(raw);
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(stage) = stage.as_mut() {
                    stage.release_outputs();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    ctx.slot.set_isp_route(None);
    for (_, reply) in pending.drain(..) {
        let _ = reply.send(None);
    }
    // A change that came in after the last frame: nothing was changed.
    if let Some((_, reply)) = asked.take() {
        ctx.slot
            .switching
            .store(false, std::sync::atomic::Ordering::Release);
        let _ = reply.send(Err(
            "the processed stream ended before the change; nothing changed".to_string(),
        ));
    }
    if let Some(stage) = stage {
        // What the 3A loop settled on, for a mode switch's next attempt (the worker drops it
        // before any other attempt).
        #[cfg(feature = "aaa")]
        ctx.slot
            .aaa
            .keep_warm(stage.aaa.as_ref().and_then(crate::aaa::Aaa::warm));
        // A switch in progress ends the processed sockets as reconfigured: their readers connect
        // again for the new format.
        let end = if ctx
            .slot
            .switching
            .load(std::sync::atomic::Ordering::Acquire)
        {
            StreamEnd::Reconfigured
        } else {
            StreamEnd::Closed
        };
        stage.close(end);
    }
    ctx.slot.isp_stopped();
}

/// Searches the configured tuning directories, `STYX_TUNING_PATH`, `/etc/styx/tuning`, and the
/// bundled directory for `requested`, or by hardware sensor model from `identity` / `driver`.
#[cfg(feature = "aaa")]
pub(crate) fn find_tuning_for_sensor(
    tuning_dirs: &[PathBuf],
    requested: Option<&str>,
    identity: Option<&str>,
    driver: Option<&str>,
) -> styx_tuning::Found {
    let env = std::env::var_os(styx_tuning::TUNING_PATH_ENV);
    let search = styx_tuning::TuningSearch::new(
        tuning_dirs
            .iter()
            .cloned()
            .chain(env.iter().flat_map(std::env::split_paths))
            .filter(|p| !p.as_os_str().is_empty())
            .chain([PathBuf::from(styx_tuning::ADDED_DIR)]),
        Some(PathBuf::from(styx_tuning::BUNDLED_DIR)),
    );
    search.find_for_sensor(requested, identity, driver)
}

#[cfg(feature = "pisp")]
pub(crate) use pipeline::BeMiss;
#[cfg(any(feature = "pisp", feature = "soft"))]
use pipeline::{Stage, change_outputs, handshake_answer, serve_readers};

#[cfg(any(feature = "pisp", feature = "soft"))]
mod pipeline {
    use super::*;

pub(super) fn handshake_answer(stage: Option<&Stage>, output: usize) -> Option<(u64, HandshakePlan)> {
    stage
        .and_then(|s| s.outs.iter().find(|o| o.k == output))
        .and_then(|o| {
            o.producer
                .handshake_plan()
                .ok()
                .map(|plan| (o.generation, plan))
        })
}

pub(super) fn serve_readers(
    sockets: &Receiver<IspSocket>,
    mut stage: Option<&mut Stage>,
    down: bool,
    pending: &mut Vec<(usize, HandshakeReply)>,
    asked: &mut Option<(IspOutputs, crate::mode::SwitchReply)>,
) {
    loop {
        match sockets.try_recv() {
            Ok(IspSocket::Handshake { output, reply }) => {
                if stage.is_some() {
                    let _ = reply.send(handshake_answer(stage.as_deref(), output));
                } else if !down && pending.len() < MAX_PENDING_HANDSHAKES {
                    pending.push((output, reply));
                } else {
                    let _ = reply.send(None);
                }
            }
            Ok(IspSocket::Attach {
                output,
                planned,
                accepted,
            }) => {
                if let Some(out) = stage
                    .as_deref_mut()
                    .and_then(|s| s.outs.iter_mut().find(|o| o.k == output))
                    && out.generation == planned
                {
                    let _ = out.producer.attach(accepted);
                }
            }
            // Made at the next raw frame: the check needs the frame's format.
            Ok(IspSocket::Outputs {
                asked: outputs,
                reply,
            }) => *asked = Some((outputs, reply)),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
        }
    }
}

/// Whether the ISP in force makes `plan`'s outputs from frames of `raw`: each output has a layout,
/// the back end's library takes the geometry (when the back end runs, or would), and the soft
/// ISP makes them (when it runs alone). Nothing is opened.
fn check_outputs(plan: &IspPlan, raw: &MediaFormat, stage: Option<&Stage>) -> Result<(), String> {
    let made = outputs(plan, raw)?;
    let published = 1 + usize::from(plan.output1.is_some());
    for output in &made[..published] {
        layouts_of(output)?;
        if plan.rotation != Rotation::R0 && !crate::turn::turns(output.media.code) {
            return Err(format!(
                "rotation {} turns NV12, I420 or GREY outputs, not {}",
                plan.rotation, output.media.code
            ));
        }
    }
    if published == 2 {
        let (first, second) = (&made[0].media.resolution, &made[1].media.resolution);
        if second.width > first.width || second.height > first.height {
            return Err(format!(
                "the second output ({}x{}) is larger than the first ({}x{})",
                second.width, second.height, first.width, first.height
            ));
        }
    }
    #[cfg(feature = "pisp")]
    let back_end = stage.map_or(
        matches!(plan.mode, IspMode::Auto | IspMode::Pisp),
        |s| s.geometry.is_some(),
    );
    #[cfg(feature = "pisp")]
    if back_end {
        let tdn = stage.is_some_and(|s| s.geometry.is_some_and(|g| g.tdn.is_some()));
        let geometry = back_end_geometry(raw, &made, tdn)?;
        BackEndBuilder::new(&geometry).map_err(|e| format!("pisp: {e}"))?;
    }
    #[cfg(not(feature = "pisp"))]
    if plan.mode == IspMode::Pisp {
        return Err("pisp: back end is not enabled in this build".to_string());
    }
    if matches!(plan.mode, IspMode::Rkisp | IspMode::K230) {
        return Err(format!(
            "{}: inline ISP outputs are configured on the hardware ISP device",
            plan.mode.name()
        ));
    }
    #[cfg(feature = "soft")]
    let soft_alone = stage.map_or(matches!(plan.mode, IspMode::Soft | IspMode::Gpu), |s| {
        #[cfg(feature = "pisp")]
        {
            s.geometry.is_none()
        }
        #[cfg(not(feature = "pisp"))]
        {
            let _ = s;
            true
        }
    });
    #[cfg(feature = "soft")]
    if soft_alone
        && let Some(o) = made[..published]
            .iter()
            .find(|o| !soft_makes(&o.media, raw))
    {
        return Err(format!(
            "soft ISP: makes full or half size in RGB3, GREY, NV12 or I420, not {} {}x{}",
            o.media.code, o.media.resolution.width, o.media.resolution.height
        ));
    }
    #[cfg(not(feature = "soft"))]
    if matches!(plan.mode, IspMode::Soft | IspMode::Gpu) {
        return Err("soft ISP: not enabled in this build".to_string());
    }
    Ok(())
}

/// A run-time change of the processed outputs, made on a raw frame: checked first (a refusal
/// changes nothing), then the processed sockets end as reconfigured and the stage makes the new
/// outputs in place. The back end keeps its session: its outputs are set on the open ISP
/// ([`LiveIsp::set_outputs`]), not opened again. The 3A loop, the ISP settings and the raw stream
/// are the stage's and carry on. Outputs the back end does not take leave the outputs before.
/// The answer line, or why not.
#[inline(never)]
pub(super) fn change_outputs(
    ctx: &Context<'_>,
    stage: &mut Option<Stage>,
    plan: &mut IspPlan,
    asked: IspOutputs,
    raw: &FrameLease<FrameMetadata>,
) -> Result<String, String> {
    let old = *plan;
    let new = old.with_outputs(asked);
    check_outputs(&new, raw.format(), stage.as_ref())
        .map_err(|why| format!("isp: {why}; nothing changed ({} in force)", old.outputs()))?;
    let Some(s) = stage.as_mut() else {
        // No processed stream runs (it did not open): the next frame opens it with these.
        *plan = new;
        ctx.slot.set_isp_outputs_asked(Some(asked));
        return Ok(format!("pending {asked}"));
    };
    let made = outputs(&new, &s.raw)?;
    let published = 1 + usize::from(new.output1.is_some());
    for out in &mut s.outs {
        out.producer.end(StreamEnd::Reconfigured);
    }
    s.outs.clear();
    #[cfg(feature = "pisp")]
    let geometry = match s.geometry {
        Some(g) => Some(back_end_geometry(&s.raw, &made, g.tdn.is_some())?),
        None => None,
    };
    #[cfg(feature = "pisp")]
    if let (Some(be), Some(g)) = (s.be.as_mut(), geometry.as_ref())
        && let Err(e) = be.set_outputs(&s.raw, g)
    {
        let why = format!("pisp: {e}");
        let back = outputs(&old, &s.raw).and_then(|o| {
            let n = 1 + usize::from(old.output1.is_some());
            s.build_outs(&o[..n])
        });
        if let Err(again) = back {
            s.note(&again);
        }
        return Err(format!(
            "isp {asked} did not start: {why}; back on {}",
            old.outputs()
        ));
    }
    #[cfg(feature = "pisp")]
    {
        s.geometry = geometry;
    }
    s.plan = new;
    if let Err(why) = s.build_outs(&made[..published]) {
        // The layouts were checked; a pool that is not made leaves no processed stream.
        ctx.slot.isp_down(&why, styx_socket::clock_ns());
        if let Some(s) = stage.take() {
            s.close(StreamEnd::Closed);
        }
        return Err(format!(
            "isp {asked} did not start: {why}; no processed stream"
        ));
    }
    *plan = new;
    ctx.slot.set_isp_outputs_asked(Some(asked));
    ctx.slot.isp_outputs_in_force(asked, true);
    let generations = s
        .outs
        .iter()
        .map(|o| o.generation.to_string())
        .collect::<Vec<_>>()
        .join(",");
    #[cfg(feature = "aaa")]
    let aaa = if s.aaa.is_some() { "kept" } else { "off" };
    #[cfg(not(feature = "aaa"))]
    let aaa = "off";
    s.show(ctx.slot);
    Ok(format!(
        "isp-changed {asked} generation={generations} aaa={aaa}"
    ))
}

/// An output's zero-copy GPU DMA-BUF export slot range inside `GpuIsp`'s ring.
#[cfg(feature = "gpu-isp")]
#[derive(Clone, Copy)]
struct GpuDmabufOut {
    base_slot: usize,
    count: usize,
}

/// One published output: its pool (the back end's buffers, then the soft ISP's), its producer,
/// and the back-end leases held while their frames are out.
struct Out {
    k: usize,
    media: MediaFormat,
    layouts: Layouts,
    pool: FramePool<()>,
    be: usize,
    soft: usize,
    #[cfg(feature = "gpu-isp")]
    gpu_dmabuf: Option<GpuDmabufOut>,
    shadow: Vec<Option<FrameLease<()>>>,
    producer: Producer<()>,
    /// The producer's readers cut off for the reserve, as the status last carried it.
    cuts_shown: u64,
    /// When readers that left were last looked for (`CLOCK_MONOTONIC` ns), while the camera is
    /// closed when unread ([`Slot::watch_readers`]).
    reaped_ns: u64,
    generation: u64,
    /// With a rotation, the turned pictures' buffers: the producer publishes from these, and the
    /// ISP's picture is let go as soon as it is turned.
    turn: Option<Turn>,
    /// Optional HW 2D blitter for 90°/180°/270° rotation with SW fallback.
    blitter: Option<crate::blitter::Blitter>,
}

/// An output's turned pictures (see `turn`): the rotation, the turned format and layouts, and the
/// pool the producer publishes from.
struct Turn {
    rotation: Rotation,
    media: MediaFormat,
    layouts: Layouts,
    pool: FramePool<()>,
}

impl Out {
    /// The published ring: its pool's buffers (the turn's with a rotation) and the reserve.
    fn shape(&self) -> (usize, usize) {
        let buffers = self
            .turn
            .as_ref()
            .map_or_else(|| self.pool.buffers(), |t| t.pool.buffers());
        (buffers, self.producer.reserve())
    }

    /// Gives back each back-end buffer whose frame the producer and its readers have let go.
    fn release(&mut self) {
        for (i, held) in self.shadow.iter_mut().enumerate() {
            if held.is_some() && self.pool.is_free(i) {
                *held = None;
            }
        }
    }

    /// Labels the output's pictures `transfer` and gives its readers `curve` (`None`: no curve).
    fn set_tone(&mut self, transfer: Transfer, curve: Option<&ToneCurve>) {
        self.media.transfer = transfer;
        if let Some(turn) = &mut self.turn {
            turn.media.transfer = transfer;
        }
        self.producer.set_tone(curve);
    }

    fn entry(&self, raw: &FrameLease<FrameMetadata>) -> FrameEntry {
        FrameEntry::new(raw.id(), raw.timestamp_ns(), self.media, self.layouts)
    }

    /// Publishes the picture with its metadata `blob`, stamped [`Hop::Queued`] now, and offers it
    /// to the camera's preview (`meta` is the raw frame's) when it shows this output. With a
    /// rotation the picture is turned first, into a buffer of the turn's pool, and the ISP's
    /// buffer is let go; with no turned buffer free the picture is dropped and counted. Returns
    /// `(dropped, readers)` so the caller can coalesce status updates under one lock per frame.
    fn publish(
        &mut self,
        lease: FrameLease<()>,
        blob: &mut [u8],
        slot: &Slot,
        #[cfg_attr(not(feature = "preview"), allow(unused_variables))] meta: &FrameMetadata,
    ) -> (bool, usize) {
        let lease = match &self.turn {
            None => lease,
            Some(turn) => {
                let turned = (0..turn.pool.buffers())
                    .find(|&i| turn.pool.is_free(i))
                    .and_then(|i| {
                        let entry = FrameEntry::new(
                            lease.id(),
                            lease.timestamp_ns(),
                            turn.media,
                            turn.layouts,
                        );
                        turn.pool.acquire_at(i, entry).ok()
                    })
                    .and_then(|mut out| {
                        crate::turn::turn_with_blitter(
                            &lease,
                            &mut out,
                            &turn.layouts,
                            turn.rotation,
                            self.blitter.as_mut(),
                        )
                        .ok()
                        .map(|()| out)
                    });
                drop(lease);
                match turned {
                    Some(out) => out,
                    None => {
                        self.producer.reclaim();
                        self.release();
                        return (true, self.producer.reader_count());
                    }
                }
            }
        };
        // Publish to the shared ring FIRST so primary 120 Hz CV consumers wake immediately without
        // waiting on preview mutex/condvar contention; share for preview only when viewers exist.
        // When idle, `preview.offer` takes only the lock-free atomic idle-counter path.
        #[cfg(feature = "preview")]
        let preview_share = match &slot.preview {
            Some(preview) if preview.wants_isp_at(self.k, lease.timestamp_ns()) => {
                Some(lease.share())
            }
            Some(preview) => {
                preview.offer(self.k, &lease, meta);
                None
            }
            None => None,
        };
        let now_ns = styx_socket::clock_ns();
        Hop::Queued.stamp(blob, now_ns);
        let dropped = self.producer.publish_with(lease, blob).is_err();
        self.producer.reclaim();
        self.release();
        // A camera closed when unread counts its readers as they are: the producer, on the back
        // end's pool, would see one that left only under pressure.
        if slot.watch_readers.load(Ordering::Relaxed)
            && now_ns.saturating_sub(self.reaped_ns) >= crate::worker::REAP_EVERY_NS
        {
            self.reaped_ns = now_ns;
            self.producer.reap_closed();
        }
        let readers = self.producer.reader_count();
        #[cfg(feature = "preview")]
        if let (Some(preview), Some(share)) = (&slot.preview, preview_share) {
            preview.offer(self.k, &share, meta);
        }
        let cuts = self.producer.cut_off_for_reserve_count();
        if cuts != self.cuts_shown {
            self.cuts_shown = cuts;
            slot.isp_reserve_cuts(self.k, cuts);
            if let Some(cut) = self.producer.last_cut() {
                slot.cut_reader(["isp0", "isp1"][self.k], cut);
            }
        }
        (dropped, readers)
    }

    /// Recomputes `keep` and `reserve` for `members` cameras sharing `self.be` back-end buffers so
    /// every active camera keeps its newest frame while leaving buffers free for alternating jobs.
    fn apply_be_share(&mut self, members: usize) {
        // A turned output publishes from its turn's pool, whose buffers are all its own: the
        // back end's buffers are let go as soon as each picture is turned.
        let (buffers, be, soft) = match &self.turn {
            Some(turn) => (turn.pool.buffers(), 0, turn.pool.buffers()),
            None => (self.pool.buffers(), self.be, self.soft),
        };
        let be_share = be / members.max(1);
        let smaller = [be_share, soft]
            .into_iter()
            .filter(|&n| n > 0)
            .min()
            .unwrap_or(1);
        let hold = smaller.saturating_sub(1).max(1);
        let target_reserve = buffers.saturating_sub(hold);
        let target_keep = crate::worker::keep_for(buffers, target_reserve);
        // Shrink `keep` first if needed so `set_reserve` is never clamped by the old `keep`.
        if target_keep < self.producer.keep() {
            self.producer.set_keep(target_keep);
        }
        let reserve = self.producer.set_reserve(target_reserve);
        self.producer
            .set_keep(crate::worker::keep_for(buffers, reserve));
        self.producer.reclaim();
        self.release();
    }
}

/// Why a back-end frame did not complete.
#[cfg(feature = "pisp")]
pub(crate) enum BeMiss {
    /// No free buffer or turn timeout: nothing was posted.
    NotPosted,
    /// Transient job end (`busy` or `identity-mismatch`): skip/fallback this frame without closing
    /// the back end or switching off the stream.
    Transient(String),
    /// The back end refused the job or could not take the frame, for this reason.
    Refused(String),
    /// The back end stopped answering: the session is closed.
    Broken(String),
}

/// The ISP thread's state once the first raw frame has said the format.
pub(super) struct Stage {
    /// The plan this stage was opened with (its outputs may be run-time ones).
    plan: IspPlan,
    mode: IspMode,
    settings: IspSettings,
    raw: MediaFormat,
    #[cfg(feature = "pisp")]
    geometry: Option<Geometry>,
    #[cfg(feature = "pisp")]
    be: Option<BackEndHandle>,
    /// Tries to open a back end that was lost.
    #[cfg(feature = "pisp")]
    reopen_retry: Retry,
    /// Last observed member count on `be` (to adjust each `Out`'s share of back-end buffers).
    #[cfg(feature = "pisp")]
    be_members: usize,
    /// This camera's own raw statistics accumulator for the back-end input pass.
    #[cfg(feature = "pisp")]
    be_stats: Option<styx_aaa::BayerStats>,
    /// Whether `be_stats` was populated on the current frame.
    #[cfg(feature = "pisp")]
    be_stats_counted: bool,
    #[cfg(feature = "soft")]
    soft: Option<SoftStage>,
    switcher: Option<Switcher>,
    outs: Vec<Out>,
    blob: [u8; WIRE_BYTES],
    /// The ISP that made the last frame, for the status.
    active: IspActive,
    refused: u64,
    reason: String,
    reason_at_ns: u64,
    /// What the state page last carried: (active, to_soft, to_pisp, refused, reason time).
    shown: Option<(IspActive, u64, u64, u64, u64)>,
    /// The outputs were made or their share of the back end moved: the status's ring buffers and
    /// reserve are shown at the next `show`.
    shapes_moved: bool,
    /// The 3A loop (`aaa`), and the settings the soft ISP has now (it takes new ones only when
    /// they moved: see `aaa::moved`).
    #[cfg(feature = "aaa")]
    pub(super) aaa: Option<crate::aaa::Aaa>,
    #[cfg(feature = "soft")]
    soft_applied: IspSettings,
    /// Whether the soft ISP has the luma-only colour matrix now (`Slot::mono`).
    #[cfg(feature = "soft")]
    soft_mono: bool,
    /// The ISP's pace against the camera's, for `isp_short`.
    pace: Pace,
    /// Whether the status shows a soft fallback now (`isp_fallback`).
    fallback_shown: bool,
    /// The settings the status shows left out now (`isp_left_out`).
    #[cfg(feature = "pisp")]
    left_out_shown: styx_pisp::LeftOut,
    /// `isp_temporal_denoise` is on (the default).
    #[cfg(feature = "pisp")]
    tdn_asked: bool,
    /// Why temporal denoise does not run now, as `isp_left_out` shows it.
    #[cfg(feature = "pisp")]
    tdn_shown: Option<&'static str>,
    /// The transfer and curve the outputs carry now ([`Stage::update_tone`]), and the loop's
    /// brightness and contrast they were worked out for.
    tone: Option<(Transfer, Option<ToneCurve>)>,
    tone_picture: Option<(f64, f64)>,
    /// The tone the status has not been given yet (`show` gives it, under the slot's lock).
    tone_shown: Option<(Transfer, Option<ToneCurve>)>,
}

/// Whether the back end's temporal denoise runs: the back end makes the frames, it opened with
/// temporal denoise's buffers, and no other camera shares it.
#[cfg(feature = "pisp")]
fn tdn_runs(active: IspActive, geometry: Option<&Geometry>, be: Option<&BackEndHandle>) -> bool {
    active == IspActive::Pisp
        && geometry.is_some_and(|g| g.tdn.is_some())
        && be.is_some_and(|be| be.members() == 1)
}

/// Frames without a picture keep `isp_short` set for this many frames after the last one.
const SHORT_HOLD: u32 = 240;
/// While short, `isp_short` is written again every this many frames (its figures move).
const SHORT_REFRESH: u32 = 30;

/// The ISP's measured time a frame and the camera's frame interval, both smoothed, and the
/// frames since one went without a picture: what `isp_short` says.
#[derive(Debug)]
struct Pace {
    /// The last raw frame's (id, timestamp ns).
    last: Option<(u64, u64)>,
    interval_ns: f64,
    work_ns: f64,
    /// Frames since the last one without a picture (`None`: none went without one yet).
    since_short: Option<u32>,
    text: String,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            last: None,
            interval_ns: 0.0,
            work_ns: 0.0,
            since_short: None,
            text: String::with_capacity(super::SHORT_TEXT_ROOM),
        }
    }
}

impl Pace {
    /// Smooths over about 16 frames.
    const WEIGHT: f64 = 1.0 / 16.0;

    fn smooth(into: &mut f64, value: f64) {
        *into = if *into == 0.0 {
            value
        } else {
            *into + (value - *into) * Self::WEIGHT
        };
    }

    /// One raw frame `id` taken at `at_ns`, `work_ns` in the ISP, `made` or not. Returns what
    /// `isp_short` should become when it changes: `Some(Some(text))`, or `Some(None)` to clear.
    fn frame(
        &mut self,
        id: u64,
        at_ns: u64,
        work_ns: u64,
        made: bool,
        isp: &str,
    ) -> Option<Option<&str>> {
        // Frames between this one and the last never reached the ISP (the hand-off was full).
        let mut missed = 0;
        if let Some((last_id, last_ns)) = self.last
            && id > last_id
        {
            missed = id - last_id - 1;
            if at_ns > last_ns {
                Self::smooth(
                    &mut self.interval_ns,
                    (at_ns - last_ns) as f64 / (id - last_id) as f64,
                );
            }
        }
        self.last = Some((id, at_ns));
        Self::smooth(&mut self.work_ns, work_ns as f64);
        let short_now = missed > 0 || !made;
        let since = match (short_now, self.since_short) {
            (true, _) => 0,
            (false, Some(n)) => n.saturating_add(1),
            (false, None) => return None,
        };
        self.since_short = Some(since);
        if since > SHORT_HOLD {
            self.since_short = None;
            return Some(None);
        }
        if since != 0 && since % SHORT_REFRESH != 0 && !self.text.is_empty() {
            return None;
        }
        use std::fmt::Write as _;
        let (work, interval) = (self.work_ns / 1e6, self.interval_ns / 1e6);
        self.text.clear();
        if interval > 0.0 && work > interval {
            let _ = write!(
                self.text,
                "{isp} ISP takes {work:.1} ms a frame and frames come every {interval:.1} ms, so about 1 frame in {:.1} gets a picture",
                work / interval
            );
        } else {
            let _ = write!(
                self.text,
                "{isp} ISP takes {work:.1} ms a frame and frames come every {interval:.1} ms; frames went without a picture at the hand-off or for want of a free buffer"
            );
        }
        Some(Some(&self.text))
    }
}

/// Even-rounded half of `(w, h)`, at least `2x2` (valid for 4:2:0 chroma subsampling).
fn half_size(w: u32, h: u32) -> (u32, u32) {
    (((w / 2) & !1).max(2), ((h / 2) & !1).max(2))
}

/// Aspect-preserving even-rounded size fitting width `<= max_w` without upscaling.
fn fit_width(raw_w: u32, raw_h: u32, max_w: u32) -> (u32, u32) {
    if max_w >= raw_w {
        return (raw_w, raw_h);
    }
    let out_w = (max_w & !1).max(2);
    // Nearest even integer to `raw_h * out_w / raw_w`, clamped to `2..=raw_h`.
    let pairs = (u64::from(raw_h) * u64::from(out_w) + u64::from(raw_w)) / (2 * u64::from(raw_w));
    let out_h = ((pairs as u32) * 2).clamp(2, raw_h);
    (out_w, out_h)
}

/// The output media and layouts a plan gives for raw frames of `raw`'s size: output 0, and
/// output 1 (the configured one — literal `<W>x<H>`, width-capped aspect-preserving `<W>x0`, or
/// exact half `half` — or half size in output 0's format for the back end's second output, which
/// is then not published).
fn outputs(plan: &IspPlan, raw: &MediaFormat) -> Result<[Output; 2], String> {
    let (w, h) = (raw.resolution.width.get(), raw.resolution.height.get());
    let media = |code, (w, h): (u32, u32)| {
        Resolution::new(w, h)
            .map(|r| MediaFormat::with_defaults(code, r))
            .ok_or_else(|| format!("isp: output size {w}x{h} is empty"))
    };
    let o0 = media(plan.output0.code, plan.output0.size.unwrap_or((w, h)))?;
    let o1 = match plan.output1 {
        Some(spec) => {
            let size = match spec.size {
                None => half_size(w, h),
                Some((max_w, 0)) => fit_width(w, h, max_w),
                Some(exact) => exact,
            };
            media(spec.code, size)?
        }
        None => media(plan.output0.code, ((w / 2).max(2), (h / 2).max(2)))?,
    };
    Ok([o0, o1].map(|media| Output {
        media,
        stride_align: STRIDE_ALIGN,
    }))
}

#[cfg(feature = "pisp")]
fn layouts_of(output: &Output) -> Result<Layouts, String> {
    let image = output.image().map_err(|e| format!("isp: {e}"))?;
    image_layouts(&image).map_err(|e| format!("isp: {e}"))
}

#[cfg(not(feature = "pisp"))]
fn layouts_of(output: &Output) -> Result<Layouts, String> {
    styx_frame::packed_layouts(
        output.media.code,
        output.media.resolution.width.get(),
        output.media.resolution.height.get(),
        Some(output.stride_align as usize),
        None,
    )
    .map_err(|e| format!("isp: {e}"))
}

/// Whether the soft ISP makes `media` from raw frames of `raw`'s size: full or half size, in a
/// format it writes.
#[cfg(feature = "soft")]
fn soft_makes(media: &MediaFormat, raw: &MediaFormat) -> bool {
    let (w, h) = (raw.resolution.width.get(), raw.resolution.height.get());
    let (ow, oh) = (media.resolution.width.get(), media.resolution.height.get());
    let size = (ow == w && oh == h) || (ow == w / 2 && oh == h / 2);
    let code = matches!(
        media.code,
        styx_format::FourCc::RGB3
            | styx_format::FourCc::GREY
            | styx_format::FourCc::NV12
            | styx_format::FourCc::YU12
            | styx_format::FourCc::I420
    );
    size && code
}

/// A read-only mirror of buffer `index` of `pool`, by descriptor, for another pool.
#[cfg(feature = "pisp")]
fn mirror(pool: &FramePool<()>, index: usize) -> Result<Box<dyn BufferMemory>, String> {
    let memory = pool
        .memory(index)
        .ok_or_else(|| format!("isp: back-end buffer {index} is missing"))?;
    let fd: BorrowedFd<'_> = memory
        .fd()
        .ok_or_else(|| format!("isp: back-end buffer {index} has no descriptor"))?;
    let owned = fd
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| format!("isp: back-end buffer {index}: {e}"))?;
    let (offset, len) = (memory.fd_offset(), memory.len());
    let mapped = match memory.kind() {
        MemoryKind::Memfd => FdMemory::memfd_at(owned, offset, len, false),
        MemoryKind::Dmabuf => FdMemory::dmabuf_at(owned, offset, len, false),
        other => return Err(format!("isp: back-end buffer {index} is {other:?} memory")),
    };
    mapped
        .map(|m| Box::new(m) as Box<dyn BufferMemory>)
        .map_err(|e| format!("isp: back-end buffer {index}: {e}"))
}

fn soft_buffer(len: usize) -> Result<Box<dyn BufferMemory>, String> {
    let fd = shm_ring::sealed_memfd(len).map_err(|e| format!("isp: soft buffer: {e}"))?;
    FdMemory::memfd(fd, len, true)
        .map(|m| Box::new(m) as Box<dyn BufferMemory>)
        .map_err(|e| format!("isp: soft buffer: {e}"))
}

#[cfg(feature = "gpu-isp")]
#[allow(clippy::too_many_arguments)]
fn try_gpu_dmabuf_buffers(
    gpu: &mut styx_gpu::GpuIspStage,
    base_slot: usize,
    count: usize,
    code: styx_format::FourCc,
    width: u32,
    height: u32,
    expected: &Layouts,
    span: usize,
) -> Result<Vec<Box<dyn BufferMemory>>, String> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let (gpu_layout, fd) = gpu
            .prepare_export_slot(base_slot + i, code, width, height)
            .map_err(|e| e.to_string())?;
        if expected.len() != gpu_layout.kind.planes() {
            return Err(format!(
                "plane count mismatch (pool {}, gpu {})",
                expected.len(),
                gpu_layout.kind.planes()
            ));
        }
        for (l, p) in expected.iter().zip(gpu_layout.used()) {
            if l.offset != p.offset || l.stride != p.stride || l.len < p.stride * p.rows {
                return Err(format!(
                    "plane layout mismatch (pool offset={} stride={} len={}, gpu offset={} stride={} size={})",
                    l.offset,
                    l.stride,
                    l.len,
                    p.offset,
                    p.stride,
                    p.stride * p.rows
                ));
            }
        }
        if gpu_layout.size > span {
            return Err(format!(
                "gpu layout size {} exceeds pool span {span}",
                gpu_layout.size
            ));
        }
        let mem = FdMemory::dmabuf(fd, span, true)
            .map_err(|e| format!("mmap exported dma-buf slot {}: {e}", base_slot + i))?;
        out.push(Box::new(mem) as Box<dyn BufferMemory>);
    }
    Ok(out)
}

/// Output `k`'s turned pictures: the turned format and layouts, and [`SOFT_BUFFERS`] buffers of
/// their size.
fn turn_for(k: usize, output: &Output, rotation: Rotation) -> Result<Turn, String> {
    if !crate::turn::turns(output.media.code) {
        return Err(format!(
            "isp: rotation {rotation} turns NV12, I420 or GREY outputs, not {} (output {k})",
            output.media.code
        ));
    }
    let media = crate::turn::turned(output.media, rotation)
        .ok_or_else(|| format!("isp: output {k} turned has no size"))?;
    let turned = Output {
        media,
        stride_align: output.stride_align,
    };
    let layouts = layouts_of(&turned)?;
    let span = layouts
        .span()
        .ok_or_else(|| format!("isp: output {k} turned has no size"))?;
    let memories = (0..SOFT_BUFFERS)
        .map(|_| soft_buffer(span))
        .collect::<Result<Vec<_>, _>>()?;
    let pool = FramePool::new(BufferSize::new(span, 0), memories)
        .map_err(|e| format!("isp: output {k} turned pool: {e:?}"))?;
    Ok(Turn {
        rotation,
        media,
        layouts,
        pool,
    })
}

/// `ccm` with every row the luma of its output (Rec. 709 weights, the primaries the matrix aims
/// at): red, green and blue come out equal, so the ISP's YUV has neutral chroma and its RGB is
/// grey, on every ISP that applies the matrix.
fn luma_only(ccm: &styx_aaa::Matrix3) -> styx_aaa::Matrix3 {
    const LUMA: [f64; 3] = [0.2126, 0.7152, 0.0722];
    let row: [f64; 3] =
        std::array::from_fn(|c| LUMA[0] * ccm[c] + LUMA[1] * ccm[3 + c] + LUMA[2] * ccm[6 + c]);
    [
        row[0], row[1], row[2], row[0], row[1], row[2], row[0], row[1], row[2],
    ]
}

/// Software ISP backend: NEON CPU `styx-soft` or Vulkan compute `styx-gpu` (feature `gpu-isp`).
#[cfg(feature = "soft")]
enum SoftStage {
    Cpu(SoftIspStage),
    #[cfg(feature = "gpu-isp")]
    Gpu(styx_gpu::GpuIspStage),
}

#[cfg(feature = "soft")]
impl SoftStage {
    const fn name(&self) -> &'static str {
        match self {
            Self::Cpu(_) => "soft",
            #[cfg(feature = "gpu-isp")]
            Self::Gpu(_) => "gpu",
        }
    }

    const fn active(&self) -> IspActive {
        match self {
            Self::Cpu(_) => IspActive::Soft,
            #[cfg(feature = "gpu-isp")]
            Self::Gpu(_) => IspActive::Gpu,
        }
    }

    const fn made_by(&self) -> MadeBy {
        match self {
            Self::Cpu(_) => MadeBy::Soft,
            #[cfg(feature = "gpu-isp")]
            Self::Gpu(_) => MadeBy::Gpu,
        }
    }

    fn apply(&mut self, settings: &IspSettings) -> Result<(), String> {
        match self {
            Self::Cpu(stage) => stage.apply(settings).map_err(|e| e.to_string()),
            #[cfg(feature = "gpu-isp")]
            Self::Gpu(stage) => stage.apply(settings).map_err(|e| e.to_string()),
        }
    }

    fn process<M, N>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<N>,
        stats: Option<&mut styx_aaa::Statistics>,
        #[cfg(feature = "gpu-isp")] gpu_export_slot: Option<usize>,
    ) -> Result<(), SoftProcessError> {
        match self {
            Self::Cpu(stage) => stage
                .process(input, output, stats)
                .map_err(|e| SoftProcessError::Fatal(e.to_string())),
            #[cfg(feature = "gpu-isp")]
            Self::Gpu(stage) => {
                let res = match gpu_export_slot {
                    Some(slot) => {
                        let fmt = output.format();
                        stage
                            .process_to_export_slot(
                                input,
                                slot,
                                fmt.code,
                                fmt.resolution.width.get(),
                                fmt.resolution.height.get(),
                                stats,
                            )
                            .map(|_| ())
                    }
                    None => stage.process(input, output, stats),
                };
                res.map_err(|e| match e {
                    styx_gpu::StageError::Gpu(styx_gpu::GpuError::LeaseDenied(why)) => {
                        SoftProcessError::LeaseDenied(format!("gpu-isp lease denied: {why}"))
                    }
                    other => SoftProcessError::GpuFailed(other.to_string()),
                })
            }
        }
    }
}

#[cfg(feature = "soft")]
enum SoftProcessError {
    Fatal(String),
    #[cfg(feature = "gpu-isp")]
    LeaseDenied(String),
    #[cfg(feature = "gpu-isp")]
    GpuFailed(String),
}

/// Gives the soft ISP (CPU or GPU) `settings`, with the luma-only colour matrix when `mono`.
/// `settings` is as it was on return.
#[cfg(feature = "soft")]
fn soft_apply(
    soft: &mut SoftStage,
    settings: &mut IspSettings,
    mono: bool,
) -> Result<(), String> {
    let colour = settings.ccm;
    if mono {
        settings.ccm = luma_only(&colour);
    }
    let applied = soft.apply(settings);
    settings.ccm = colour;
    applied
}

/// Probes Vulkan once via `slot`, logging a single line on success or fallback.
#[cfg(feature = "gpu-isp")]
fn probe_gpu_context<F>(
    slot: &std::sync::OnceLock<Result<styx_gpu::GpuContext, String>>,
    open: F,
) -> Result<&styx_gpu::GpuContext, String>
where
    F: FnOnce() -> Result<styx_gpu::GpuContext, styx_gpu::GpuError>,
{
    match slot.get_or_init(|| match open() {
        Ok(gpu) => {
            let info = gpu.info();
            eprintln!(
                "styx-service: gpu-isp using Vulkan device {} ({:?}, {}, dmabuf={})",
                info.name, info.kind, info.driver, info.dmabuf
            );
            Ok(gpu)
        }
        Err(e) => {
            let why = e.to_string();
            eprintln!("styx-service: gpu-isp unavailable ({why}); falling back to soft ISP");
            Err(why)
        }
    }) {
        Ok(gpu) => Ok(gpu),
        Err(why) => Err(why.clone()),
    }
}

#[cfg(feature = "soft")]
fn open_cpu_soft_stage(
    ctx: &Context<'_>,
    format: MediaFormat,
    settings: &IspSettings,
    rows: u32,
) -> Result<SoftIspStage, String> {
    let width = format.resolution.width.get();
    let height = format.resolution.height.get();
    SoftIspStage::new(
        format.code,
        width,
        height,
        settings,
        soft_options(ctx.slot.settings.aaa == Some(true), width, height, rows),
    )
    .map(|stage| {
        let mut stage = stage.with_threads(soft_isp_threads(width, height));
        stage.set_stall_report(Some(stall_report(&ctx.slot.isp_stall)));
        stage
    })
    .map_err(|e| format!("soft ISP: {e}"))
}

#[cfg(feature = "gpu-isp")]
fn open_gpu_or_soft_stage(
    ctx: &Context<'_>,
    format: MediaFormat,
    settings: &IspSettings,
    rows: u32,
) -> (Result<SoftStage, String>, Option<String>) {
    let width = format.resolution.width.get();
    let height = format.resolution.height.get();
    let options = soft_options(ctx.slot.settings.aaa == Some(true), width, height, rows);
    let gpu_res = probe_gpu_context(ctx.gpu_context, || {
        styx_gpu::GpuContext::open(styx_gpu::DeviceSelect::Auto)
    })
    .and_then(|gpu_ctx| {
        styx_gpu::GpuIspStage::with_context(Some(gpu_ctx), format.code, width, height, settings, options)
            .map(|mut stage| {
                if let Some(lease) = ctx.gpu_lease.clone() {
                    stage.set_gpu_lease(Some(lease));
                }
                stage
            })
            .map_err(|e| {
                let why = e.to_string();
                eprintln!(
                    "styx-service: camera {}: gpu-isp init failed ({why}); falling back to soft ISP",
                    ctx.slot.id
                );
                why
            })
    });
    match gpu_res {
        Ok(gpu) => (Ok(SoftStage::Gpu(gpu)), None),
        Err(why) => (
            open_cpu_soft_stage(ctx, format, settings, rows).map(SoftStage::Cpu),
            Some(format!("gpu-isp unavailable ({why}); using soft ISP")),
        ),
    }
}

/// The soft ISP's report of a frame its helpers hold up, into the slot's `isp.stall`: the ISP
/// thread cannot return from the frame while a helper still works on it, so this is how the wait
/// shows (the journal's watcher logs it as it begins and ends). Called on the ISP thread.
#[cfg(feature = "soft")]
fn stall_report(into: &std::sync::Arc<std::sync::Mutex<Option<String>>>) -> styx_soft::StallReport {
    let into = std::sync::Arc::clone(into);
    std::sync::Arc::new(move |stall: &styx_soft::Stall<'_>| {
        let text = if stall.ended {
            None
        } else {
            use std::fmt::Write as _;
            let mut text = String::from("soft ISP");
            for (helper, band) in stall.stuck {
                if *band == styx_soft::NO_BAND {
                    let _ = write!(text, " helper {helper}");
                } else {
                    let _ = write!(text, " helper {helper} in band {band}");
                }
            }
            let _ = write!(text, " for {} ms", stall.waited.as_millis());
            Some(text)
        };
        *into
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = text;
    })
}

impl Stage {
    /// Sets the ISP up for frames like `raw`, or says why there is no processed stream.
    #[inline(never)]
    pub(super) fn open(
        ctx: &Context<'_>,
        plan: IspPlan,
        raw: &FrameLease<FrameMetadata>,
    ) -> Result<Self, String> {
        let format = *raw.format();
        #[cfg_attr(not(feature = "aaa"), allow(unused_mut))]
        let mut settings = IspSettings::neutral(0.0);
        let outputs = outputs(&plan, &format)?;
        let published = 1 + usize::from(plan.output1.is_some());
        let now_ns = nanos((ctx.now)());

        // The back end, unless the plan asks for the soft or GPU ISP alone: with temporal denoise's
        // buffers when asked, and without them when it opens only so. Probed before opening the
        // software/GPU stage so `isp = "auto"` never probes Vulkan when PiSP is open.
        #[cfg(feature = "pisp")]
        let tdn_asked = ctx.slot.settings.isp_temporal_denoise != Some(false);
        #[cfg(feature = "pisp")]
        let mut geometry = None;
        #[cfg(feature = "pisp")]
        let mut tdn_refused = None;
        #[cfg(feature = "pisp")]
        let be = if matches!(plan.mode, IspMode::Soft | IspMode::Gpu) {
            Err(format!("isp = \"{}\"", plan.mode.name()))
        } else {
            match back_end_geometry(&format, &outputs, tdn_asked) {
                Ok(g) => {
                    geometry = Some(g);
                    match open_back_end(ctx, &format, &g) {
                        Err(why) if g.tdn.is_some() => {
                            let plain = Geometry { tdn: None, ..g };
                            match open_back_end(ctx, &format, &plain) {
                                Ok(be) => {
                                    geometry = Some(plain);
                                    tdn_refused = Some(why);
                                    Ok(be)
                                }
                                Err(_) => Err(why),
                            }
                        }
                        opened => opened,
                    }
                }
                Err(e) => Err(e),
            }
        };
        #[cfg(not(feature = "pisp"))]
        let be: Result<(), String> = Err("pisp: back end is not enabled in this build".to_string());

        // The software/GPU ISP, unless the plan asks for the back end alone.
        #[cfg(feature = "soft")]
        let (soft, gpu_fallback_reason) = if plan.mode == IspMode::Pisp {
            (Err("isp = \"pisp\": no soft fallback".to_string()), None)
        } else if let Some(o) = outputs[..published]
            .iter()
            .find(|o| !soft_makes(&o.media, &format))
        {
            (
                Err(format!(
                    "soft ISP: makes full or half size in RGB3, GREY, NV12 or I420, not {} {}x{}",
                    o.media.code, o.media.resolution.width, o.media.resolution.height
                )),
                None,
            )
        } else {
            let prefer_gpu =
                plan.mode == IspMode::Gpu || (plan.mode == IspMode::Auto && be.is_err());
            #[cfg(feature = "gpu-isp")]
            if prefer_gpu {
                open_gpu_or_soft_stage(ctx, format, &settings, plan.stats.rows)
            } else {
                (
                    open_cpu_soft_stage(ctx, format, &settings, plan.stats.rows)
                        .map(SoftStage::Cpu),
                    None,
                )
            }
            #[cfg(not(feature = "gpu-isp"))]
            {
                let fallback = if plan.mode == IspMode::Gpu {
                    static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
                    WARNED.get_or_init(|| {
                        eprintln!(
                            "styx-service: gpu-isp feature is not enabled in this build; falling back to soft ISP"
                        );
                    });
                    Some("gpu-isp: not enabled in this build; using soft ISP".to_string())
                } else {
                    let _ = prefer_gpu;
                    None
                };
                (
                    open_cpu_soft_stage(ctx, format, &settings, plan.stats.rows)
                        .map(SoftStage::Cpu),
                    fallback,
                )
            }
        };
        #[cfg(not(feature = "soft"))]
        let (soft, gpu_fallback_reason): (Result<(), String>, Option<String>) =
            (Err("soft ISP: not enabled in this build".to_string()), None);

        #[cfg(all(feature = "pisp", feature = "soft"))]
        let (be, mut soft, switcher, active, reason) = match (plan.mode, be, soft) {
            (IspMode::Pisp, Ok(be), _) => (Some(be), None, None, IspActive::Pisp, None),
            (IspMode::Pisp, Err(why), _) => return Err(why),
            (IspMode::Rkisp | IspMode::K230, _, _) => {
                return Err(format!(
                    "{}: inline ISP mode runs on InlineStage, not PiSP/soft Stage",
                    plan.mode.name()
                ));
            }
            (IspMode::Soft, _, Ok(soft)) => (None, Some(soft), None, IspActive::Soft, None),
            (IspMode::Gpu, _, Ok(soft)) => {
                let active = soft.active();
                (None, Some(soft), None, active, gpu_fallback_reason)
            }
            (IspMode::Soft | IspMode::Gpu, _, Err(why)) => return Err(why),
            (_, Ok(be), Ok(soft)) => (
                Some(be),
                Some(soft),
                Some(Switcher::new(plan.policy)),
                IspActive::Pisp,
                None,
            ),
            // The back end without a soft fallback: it runs, and a refused frame is skipped.
            (_, Ok(be), Err(why)) => (Some(be), None, None, IspActive::Pisp, Some(why)),
            (_, Err(why), Ok(soft)) => {
                let active = soft.active();
                let why = match gpu_fallback_reason {
                    Some(g) => format!("{why}; {g}"),
                    None => why,
                };
                (
                    None,
                    Some(soft),
                    Some(Switcher::starting_soft(plan.policy, now_ns, &why)),
                    active,
                    Some(why),
                )
            }
            (_, Err(be), Err(soft)) => return Err(format!("{be}; {soft}")),
        };
        #[cfg(all(feature = "pisp", not(feature = "soft")))]
        let (be, switcher, active, reason) = {
            let _ = gpu_fallback_reason;
            match (plan.mode, be, soft) {
                (IspMode::Pisp, Ok(be), _) => (Some(be), None, IspActive::Pisp, None),
                (IspMode::Pisp, Err(why), _) => return Err(why),
                (IspMode::Rkisp | IspMode::K230, _, _) => {
                    return Err(format!(
                        "{}: inline ISP mode runs on InlineStage, not PiSP/soft Stage",
                        plan.mode.name()
                    ));
                }
                (IspMode::Soft | IspMode::Gpu, _, Err(why)) => return Err(why),
                (_, Ok(be), Err(why)) => (Some(be), None, IspActive::Pisp, Some(why)),
                (_, Err(be), Err(soft)) => return Err(format!("{be}; {soft}")),
                (_, _, Ok(_)) => unreachable!(),
            }
        };
        #[cfg(all(not(feature = "pisp"), feature = "soft"))]
        #[allow(unused_mut)]
        let (mut soft, switcher, active, reason) = match (plan.mode, be, soft) {
            (IspMode::Pisp, Err(why), _) => return Err(why),
            (IspMode::Rkisp | IspMode::K230, _, _) => {
                return Err(format!(
                    "{}: inline ISP mode runs on InlineStage, not PiSP/soft Stage",
                    plan.mode.name()
                ));
            }
            (IspMode::Soft, _, Ok(soft)) => (Some(soft), None, IspActive::Soft, None),
            (IspMode::Gpu, _, Ok(soft)) => {
                let active = soft.active();
                (Some(soft), None, active, gpu_fallback_reason)
            }
            (IspMode::Soft | IspMode::Gpu, _, Err(why)) => return Err(why),
            (_, Err(why), Ok(soft)) => {
                let active = soft.active();
                let why = match gpu_fallback_reason {
                    Some(g) => format!("{why}; {g}"),
                    None => why,
                };
                (
                    Some(soft),
                    Some(Switcher::starting_soft(plan.policy, now_ns, &why)),
                    active,
                    Some(why),
                )
            }
            (_, Err(be), Err(soft)) => return Err(format!("{be}; {soft}")),
            (_, Ok(_), _) => unreachable!(),
        };
        let _ = (now_ns,);

        #[cfg(feature = "aaa")]
        let mut aaa = (ctx.slot.settings.aaa == Some(true)).then(|| {
            let found = find_tuning_for_sensor(
                ctx.tuning_dirs,
                ctx.slot.settings.tuning.as_deref(),
                ctx.sensor_identity.as_deref(),
                ctx.sensor_driver.as_deref(),
            );
            let width = format.resolution.width.get();
            let height = format.resolution.height.get();
            let col_step = if active == IspActive::Pisp { 2 } else { 1 };
            let (row_step, _) = stats_steps(plan.stats.rows, width, height, col_step);
            let monochrome = is_mono_fourcc(format.code);
            ctx.slot.aaa.set_tuning_modes(&found.tuning, monochrome);
            ctx.slot
                .set_test_pattern_labels(found.tuning.test_patterns.clone());
            ctx.slot.controls_changed();
            crate::aaa::Aaa::new(
                found.tuning.clone(),
                monochrome,
                found.describe(),
                plan.stats.every,
                row_step,
                ctx.slot.aaa.take_warm(),
            )
        });
        #[cfg(feature = "soft")]
        #[allow(unused_mut)]
        let mut soft_applied = settings.clone();
        #[cfg(feature = "aaa")]
        if let Some(aaa) = aaa.as_mut() {
            #[cfg(feature = "pisp")]
            aaa.set_temporal(tdn_runs(active, geometry.as_ref(), be.as_ref()));
            #[cfg(not(feature = "pisp"))]
            aaa.set_temporal(false);
            let fps = ctx.slot.settings.fps_milli.unwrap_or(0);
            aaa.initial_settings(&ctx.slot.aaa, raw.id(), raw.meta(), fps, &mut settings);
            #[cfg(feature = "soft")]
            if let Some(soft) = soft.as_mut()
                && soft.apply(&settings).is_ok()
            {
                soft_applied.clone_from(&settings);
            }
        }
        #[cfg(feature = "pisp")]
        let be_members = be.as_ref().map_or(1, BackEndHandle::members);
        let mut stage = Self {
            plan,
            mode: plan.mode,
            #[cfg(feature = "soft")]
            soft_applied,
            #[cfg(feature = "soft")]
            soft_mono: false,
            pace: Pace::default(),
            fallback_shown: false,
            #[cfg(feature = "pisp")]
            left_out_shown: styx_pisp::LeftOut::default(),
            #[cfg(feature = "pisp")]
            tdn_asked,
            #[cfg(feature = "pisp")]
            tdn_shown: None,
            #[cfg(feature = "aaa")]
            aaa,
            settings,
            raw: format,
            #[cfg(feature = "pisp")]
            geometry,
            #[cfg(feature = "pisp")]
            be,
            #[cfg(feature = "pisp")]
            be_members,
            #[cfg(feature = "pisp")]
            be_stats: None,
            #[cfg(feature = "pisp")]
            be_stats_counted: false,
            #[cfg(feature = "soft")]
            soft,
            switcher,
            #[cfg(feature = "pisp")]
            reopen_retry: Retry::default(),
            outs: Vec::new(),
            blob: [0; WIRE_BYTES],
            active,
            refused: 0,
            reason: String::new(),
            reason_at_ns: 0,
            shown: None,
            shapes_moved: true,
            tone: None,
            tone_picture: None,
            tone_shown: None,
        };
        stage.build_outs(&outputs[..published])?;
        stage.attach_rotation_blitter(ctx.lemnos_socket.as_deref());
        stage.update_tone(true);
        #[cfg(feature = "pisp")]
        stage.count_statistics();
        if let Some(why) = reason {
            stage.note(&why);
        }
        #[cfg(feature = "pisp")]
        if let Some(why) = tdn_refused {
            stage.note(&format!(
                "the back end opened without temporal denoise; with it: {why}"
            ));
        }
        #[cfg(feature = "pisp")]
        if let Some(be) = &stage.be
            && let Some(form) = be.input_form()
        {
            ctx.slot.isp_form(form.name());
        }
        stage.show(ctx.slot);
        Ok(stage)
    }

    /// One producer per published output, over the back end's buffers and the soft ISP's.
    fn build_outs(&mut self, outputs: &[Output]) -> Result<(), String> {
        self.outs.clear();
        self.shapes_moved = true;
        #[cfg(feature = "pisp")]
        let members = self.be.as_ref().map_or(1, BackEndHandle::members);
        #[cfg(feature = "pisp")]
        {
            self.be_members = members;
        }
        #[cfg(not(feature = "pisp"))]
        let members = 1usize;
        for (k, output) in outputs.iter().enumerate() {
            let layouts = layouts_of(output)?;
            let span = layouts
                .span()
                .ok_or_else(|| format!("isp: output {k} has no size"))?;
            let mut memories: Vec<Box<dyn BufferMemory>> = Vec::new();
            #[allow(unused_mut)]
            let mut be = 0;
            #[cfg(feature = "pisp")]
            if let Some(pool) = self.be.as_ref().and_then(|b| b.output_pool(k)) {
                for i in 0..pool.buffers() {
                    memories.push(mirror(&pool, i)?);
                }
                be = pool.buffers();
            }
            #[cfg(feature = "soft")]
            let soft = if self.soft.is_some() { SOFT_BUFFERS } else { 0 };
            #[cfg(not(feature = "soft"))]
            let soft = 0usize;
            #[cfg(feature = "gpu-isp")]
            let gpu_dmabuf = if soft > 0
                && let Some(SoftStage::Gpu(gpu)) = self.soft.as_mut()
                && gpu.supports_dmabuf_export()
            {
                let base_slot = k * SOFT_BUFFERS;
                gpu.set_stride_align(STRIDE_ALIGN as usize);
                gpu.set_export_buffers((outputs.len() * SOFT_BUFFERS).max(SOFT_BUFFERS));
                let w = output.media.resolution.width.get();
                let h = output.media.resolution.height.get();
                match try_gpu_dmabuf_buffers(gpu, base_slot, soft, output.media.code, w, h, &layouts, span) {
                    Ok(dmabufs) => {
                        memories.extend(dmabufs);
                        Some(GpuDmabufOut {
                            base_slot,
                            count: soft,
                        })
                    }
                    Err(why) => {
                        eprintln!(
                            "styx-service: gpu-isp output {k} dma-buf export unavailable ({why}); falling back to sealed memfd"
                        );
                        for _ in 0..soft {
                            memories.push(soft_buffer(span)?);
                        }
                        None
                    }
                }
            } else {
                for _ in 0..soft {
                    memories.push(soft_buffer(span)?);
                }
                None
            };
            #[cfg(not(feature = "gpu-isp"))]
            for _ in 0..soft {
                memories.push(soft_buffer(span)?);
            }
            let pool = FramePool::new(BufferSize::new(span, 0), memories)
                .map_err(|e| format!("isp: output {k} pool: {e:?}"))?;
            let turn = match self.plan.rotation {
                Rotation::R0 => None,
                rotation => Some(turn_for(k, output, rotation)?),
            };
            let published = turn
                .as_ref()
                .map_or_else(|| pool.clone(), |t| t.pool.clone());
            let producer = Producer::with_pool(published, HISTORY)
                .map_err(|e| format!("isp: output {k} producer: {e}"))?;
            let generation = crate::worker::next_generation();
            let mut out = Out {
                k,
                media: output.media,
                layouts,
                pool,
                be,
                soft,
                #[cfg(feature = "gpu-isp")]
                gpu_dmabuf,
                shadow: (0..be).map(|_| None).collect(),
                producer,
                cuts_shown: 0,
                reaped_ns: 0,
                generation,
                blitter: None,
                turn,
            };
            out.apply_be_share(members);
            self.outs.push(out);
        }
        Ok(())
    }

    /// Attaches a hardware 2D blitter (e.g. `k230-gsdma`/RGA) to turned outputs when
    /// `lemnos_socket` is configured, keeping transparent SIMD CPU fallback on any failure.
    fn attach_rotation_blitter(&mut self, lemnos_socket: Option<&std::path::Path>) {
        if self.plan.rotation == Rotation::R0 {
            return;
        }
        let Some(socket) = lemnos_socket else {
            return;
        };
        for out in &mut self.outs {
            let sz = (
                out.media.resolution.width.get(),
                out.media.resolution.height.get(),
            );
            let blitter = crate::blitter::Blitter::open(
                Some(socket),
                "styx-service-rotate",
                out.media.code,
                out.media.code,
                Some(sz),
                Some(sz),
            );
            if blitter.has_hw() {
                out.blitter = Some(blitter);
            }
        }
    }

    /// Reclaims any returned output buffers and adjusts this camera's back-end buffer share if
    /// another camera attached to or detached from the shared back end.
    pub(super) fn release_outputs(&mut self) {
        #[cfg(feature = "pisp")]
        {
            let members = self.be.as_ref().map_or(1, BackEndHandle::members);
            if members != self.be_members {
                self.be_members = members;
                self.shapes_moved = true;
                for out in &mut self.outs {
                    out.apply_be_share(members);
                }
                return;
            }
        }
        for out in &mut self.outs {
            out.producer.reclaim();
            out.release();
        }
    }

    fn note(&mut self, reason: &str) {
        self.reason.clear();
        self.reason.push_str(reason);
        self.reason_at_ns = styx_socket::clock_ns();
    }

    /// The status and every output's state page, when something changed.
    fn show(&mut self, slot: &Slot) {
        if let Some((transfer, curve)) = self.tone_shown.take() {
            slot.isp_tone(transfer, curve.as_ref());
        }
        if self.shapes_moved {
            self.shapes_moved = false;
            let mut shapes = [None; 2];
            for out in &self.outs {
                if let Some(shape) = shapes.get_mut(out.k) {
                    *shape = Some(out.shape());
                }
            }
            slot.isp_ring_shapes(shapes);
        }
        let (to_soft, to_pisp) = self.switcher.as_ref().map_or((0, 0), Switcher::switches);
        let now = (
            self.active,
            to_soft,
            to_pisp,
            self.refused,
            self.reason_at_ns,
        );
        if self.shown == Some(now) {
            return;
        }
        self.shown = Some(now);
        let state = IspState::new(
            self.active,
            (to_soft, to_pisp),
            self.refused,
            &self.reason,
            self.reason_at_ns,
        );
        for out in &mut self.outs {
            out.producer.set_isp(&state);
        }
        slot.isp_state(
            self.active,
            (to_soft, to_pisp),
            self.refused,
            &self.reason,
            self.reason_at_ns,
        );
    }

    /// One raw frame through the ISP the policy picks.
    pub(super) fn frame(&mut self, ctx: &Context<'_>, raw: &FrameLease<FrameMetadata>) {
        self.release_outputs();
        let started = styx_socket::clock_ns();
        let mut switcher_now = None;
        let route = match (self.mode, self.switcher.as_mut()) {
            (_, Some(switcher)) => {
                switcher.route(*switcher_now.get_or_insert_with(|| nanos((ctx.now)())))
            }
            (IspMode::Soft | IspMode::Gpu, None) => Route::Soft,
            (_, None) => Route::Pisp,
        };
        // The 3A loop's statistics on this frame or not (`aaa_stats_every`): the back end's
        // input pass counts them only when due, as does the soft ISP's pass.
        #[cfg(feature = "aaa")]
        let due = self.aaa.as_ref().is_some_and(crate::aaa::Aaa::due);
        #[cfg(not(feature = "aaa"))]
        let due = false;
        #[cfg(feature = "pisp")]
        {
            self.be_stats_counted = false;
        }
        let mut published = [None; 2];
        #[cfg(not(feature = "pisp"))]
        let _ = (ctx, due);
        let made = match route {
            #[cfg(feature = "soft")]
            Route::Soft => self.soft_frame(raw, ctx.slot, &mut published),
            #[cfg(not(feature = "soft"))]
            Route::Soft => false,
            #[cfg(feature = "pisp")]
            Route::Pisp | Route::PispTry => {
                // With no switcher to pace them, tries of a back end that is gone come here too.
                let lost = match self.be.as_ref() {
                    Some(be) => be.session_reopened(),
                    None => route == Route::PispTry || self.switcher.is_none(),
                };
                if lost && self.reopen_retry.due((ctx.now)()) {
                    if self.reopen(ctx) {
                        self.reopen_retry = Retry::default();
                    } else {
                        self.reopen_retry.failed((ctx.now)(), ctx.backoff);
                    }
                }
                match self.be_frame(raw, ctx.slot, due, &mut published) {
                    Ok(()) => {
                        if let Some(switcher) = self.switcher.as_mut() {
                            switcher.completed(
                                *switcher_now.get_or_insert_with(|| nanos((ctx.now)())),
                            );
                            if let Some((reason, _)) = switcher.last_reason()
                                && reason != self.reason
                            {
                                let reason = reason.to_string();
                                self.note(&reason);
                            }
                        }
                        true
                    }
                    Err(BeMiss::NotPosted) => {
                        if let Some(switcher) = self.switcher.as_mut() {
                            switcher.try_not_posted();
                        }
                        // Made by the soft ISP when there is one, so the stream keeps the frame.
                        #[cfg(feature = "soft")]
                        {
                            self.soft.is_some() && self.soft_frame(raw, ctx.slot, &mut published)
                        }
                        #[cfg(not(feature = "soft"))]
                        false
                    }
                    Err(BeMiss::Transient(reason)) => {
                        // Transient `busy` or `identity-mismatch`: keep the back-end stream open
                        // and do not trip the fatal refusal switcher.
                        self.note(&reason);
                        if let Some(switcher) = self.switcher.as_mut() {
                            switcher.try_not_posted();
                        }
                        #[cfg(feature = "soft")]
                        {
                            self.soft.is_some() && self.soft_frame(raw, ctx.slot, &mut published)
                        }
                        #[cfg(not(feature = "soft"))]
                        false
                    }
                    Err(BeMiss::Refused(reason) | BeMiss::Broken(reason)) => {
                        self.refused += 1;
                        self.note(&reason);
                        if let Some(switcher) = self.switcher.as_mut() {
                            // Stamped when the back end failed, not when the frame came: a stall
                            // fails a job timeout later, and the retry delay runs from then.
                            switcher.refused(nanos((ctx.now)()), &reason);
                        }
                        ctx.slot.isp_refused();
                        #[cfg(feature = "soft")]
                        {
                            self.soft.is_some() && self.soft_frame(raw, ctx.slot, &mut published)
                        }
                        #[cfg(not(feature = "soft"))]
                        false
                    }
                }
            }
            #[cfg(not(feature = "pisp"))]
            Route::Pisp | Route::PispTry => {
                #[cfg(feature = "soft")]
                {
                    self.soft.is_some() && self.soft_frame(raw, ctx.slot, &mut published)
                }
                #[cfg(not(feature = "soft"))]
                false
            }
        };
        let work = styx_socket::clock_ns().saturating_sub(started);
        ctx.slot.isp_record_frame(made, published);
        if made {
            ctx.slot.isp_picture(started);
        }
        let isp = if self.active == IspActive::Pisp {
            "pisp"
        } else {
            #[cfg(feature = "soft")]
            {
                self.soft.as_ref().map_or("soft", SoftStage::name)
            }
            #[cfg(not(feature = "soft"))]
            {
                "soft"
            }
        };
        if let Some(short) = self
            .pace
            .frame(raw.id(), raw.timestamp_ns(), work, made, isp)
        {
            ctx.slot.isp_short(short);
        }
        if made {
            self.show_fallback_and_left_out(ctx.slot, route);
            #[cfg(feature = "aaa")]
            self.aaa_step(ctx, raw);
        } else {
            #[cfg(feature = "aaa")]
            self.aaa_sync_controls(ctx, raw);
        }
        self.show(ctx.slot);
    }

    /// `isp_fallback` and `isp_left_out`, when they change: a fallback of `isp = "auto"` to the
    /// soft ISP is shown with the back end's refusal for as long as it lasts, and the settings the
    /// ISP in force leaves out are named.
    fn show_fallback_and_left_out(&mut self, slot: &Slot, route: Route) {
        // On the switcher's soft route (or a refused try back): a frame the back end could not
        // take now (busy) and the soft ISP made is not a fallback.
        let falling_back = self.mode == IspMode::Auto
            && route != Route::Pisp
            && matches!(self.active, IspActive::Soft | IspActive::Gpu);
        if falling_back != self.fallback_shown {
            self.fallback_shown = falling_back;
            if falling_back {
                let mut why = String::from("the soft ISP makes the frames because ");
                if self.reason.is_empty() {
                    why.push_str("the back end is not open");
                } else {
                    why.push_str(&self.reason);
                }
                slot.isp_fallback(Some(&why));
            } else {
                slot.isp_fallback(None);
            }
        }
        #[cfg(feature = "pisp")]
        {
            let left_out = match (self.active, self.be.as_ref()) {
                (IspActive::Pisp, Some(be)) => be.left_out(),
                _ => styx_pisp::LeftOut::default(),
            };
            let tdn = match (self.active, self.tdn_asked) {
                (IspActive::Pisp, true) if self.geometry.is_some_and(|g| g.tdn.is_none()) => {
                    Some(TDN_NOT_OPENED)
                }
                (IspActive::Pisp, true) if self.be.as_ref().is_some_and(|be| be.members() > 1) => {
                    Some(TDN_SHARED)
                }
                _ => None,
            };
            if left_out != self.left_out_shown || tdn != self.tdn_shown {
                self.left_out_shown = left_out;
                self.tdn_shown = tdn;
                let mut text = left_out.to_string();
                if let Some(why) = tdn {
                    if !text.is_empty() {
                        text.push_str(", ");
                    }
                    text.push_str(why);
                }
                slot.isp_left_out((!text.is_empty()).then_some(text.as_str()));
            }
        }
    }

    /// With the 3A loop, creates this camera's raw statistics accumulator for the back-end input
    /// pass (at the black level of the settings in force).
    #[cfg(feature = "pisp")]
    fn count_statistics(&mut self) {
        #[cfg(not(feature = "aaa"))]
        return;
        #[cfg(feature = "aaa")]
        {
            if self.aaa.is_none() {
                return;
            }
            let Some(be) = self.be.as_ref() else {
                return;
            };
            let rows = self.plan.stats.rows;
            let width = self.raw.resolution.width.get();
            let height = self.raw.resolution.height.get();
            let config = be
                .input_form()
                .and_then(|form| form.stats_config(&self.raw).ok())
                .map(|mut c| {
                    let (row_step, col_step) = stats_steps(rows, width, height, c.col_step);
                    c.row_step = row_step;
                    c.col_step = col_step;
                    c
                });
            self.be_stats = config.map(|c| styx_aaa::BayerStats::new(c, 0));
            set_stats_black(self.be_stats.as_mut(), &self.settings);
        }
    }

    /// The 3A loop's step on the frame just published, when its ISP gathered statistics: the
    /// settings for the next frame, and the loop's exposure and gain left for the capture thread.
    #[cfg(feature = "aaa")]
    fn aaa_step(&mut self, ctx: &Context<'_>, raw: &FrameLease<FrameMetadata>) {
        let Some(aaa) = self.aaa.as_mut() else {
            return;
        };
        let counted = match self.active {
            #[cfg(feature = "pisp")]
            IspActive::Pisp => {
                if self.be_stats_counted
                    && let Some(stats) = self.be_stats.as_ref()
                {
                    stats.finish_into(&mut aaa.stats);
                    true
                } else {
                    false
                }
            }
            IspActive::Soft | IspActive::Gpu => aaa.soft_counted,
            _ => false,
        };
        #[cfg(feature = "pisp")]
        {
            self.be_stats_counted = false;
        }
        aaa.soft_counted = false;
        aaa.made(counted);
        if counted {
            ctx.slot.aaa_alive(styx_socket::clock_ns());
            self.apply_aaa_step(ctx, raw);
            if let Some(aaa) = self.aaa.as_ref() {
                ctx.slot.set_aaa(aaa.status());
            }
        }
    }

    /// When a frame was refused (`!made`), still pick up any control changes on `ctx.slot.aaa`
    /// using the retained statistics so a setting update can never permanently stall the ISP loop.
    #[cfg(feature = "aaa")]
    fn aaa_sync_controls(&mut self, ctx: &Context<'_>, raw: &FrameLease<FrameMetadata>) {
        if self
            .aaa
            .as_ref()
            .is_some_and(|aaa| aaa.has_control_changes(&ctx.slot.aaa))
        {
            self.apply_aaa_step(ctx, raw);
            if let Some(aaa) = self.aaa.as_ref() {
                ctx.slot.set_aaa(aaa.status());
            }
        }
    }

    #[cfg(feature = "aaa")]
    fn apply_aaa_step(&mut self, ctx: &Context<'_>, raw: &FrameLease<FrameMetadata>) {
        let Some(aaa) = self.aaa.as_mut() else {
            return;
        };
        #[cfg(feature = "pisp")]
        aaa.set_temporal(tdn_runs(
            self.active,
            self.geometry.as_ref(),
            self.be.as_ref(),
        ));
        #[cfg(not(feature = "pisp"))]
        aaa.set_temporal(false);
        let fps = ctx.slot.settings.fps_milli.unwrap_or(0);
        if aaa.step(&ctx.slot.aaa, raw.id(), raw.meta(), fps, &mut self.settings) {
            #[cfg(feature = "soft")]
            if let Some(soft) = self.soft.as_mut()
                && crate::aaa::moved(&self.soft_applied, &self.settings)
            {
                match soft_apply(soft, &mut self.settings, self.soft_mono) {
                    Ok(()) => self.soft_applied.clone_from(&self.settings),
                    Err(e) => {
                        self.reason.clear();
                        self.reason.push_str("soft ISP: settings: ");
                        self.reason.push_str(&e.to_string());
                        self.reason_at_ns = styx_socket::clock_ns();
                    }
                }
            }
            #[cfg(feature = "pisp")]
            set_stats_black(self.be_stats.as_mut(), &self.settings);
        }
        self.update_tone(false);
    }

    /// Gives every output the transfer its pictures have and, for a curve, the curve, when it
    /// changed (or always, with `force`: new producers). Without the 3A loop both ISPs make
    /// pictures through the sRGB curve. With it, through the tuning's curve with the brightness
    /// and contrast in force ([`crate::aaa::Aaa::tone_curve`]), worked out again only when those
    /// two move: nothing is done per frame but compare them.
    fn update_tone(&mut self, force: bool) {
        #[cfg(feature = "aaa")]
        let picture = self.aaa.as_ref().map(crate::aaa::Aaa::picture);
        #[cfg(not(feature = "aaa"))]
        let picture = None;
        if !force && self.tone.is_some() && picture == self.tone_picture {
            return;
        }
        self.tone_picture = picture;
        #[cfg(feature = "aaa")]
        let wanted = match &self.aaa {
            None => (Transfer::Srgb, None),
            Some(aaa) => match aaa.tone_curve() {
                Some(curve) => (Transfer::Curve, Some(curve)),
                None => (Transfer::Unknown, None),
            },
        };
        #[cfg(not(feature = "aaa"))]
        let wanted = (Transfer::Srgb, None);
        if !force && self.tone == Some(wanted) {
            return;
        }
        self.tone = Some(wanted);
        for out in &mut self.outs {
            out.set_tone(wanted.0, wanted.1.as_ref());
        }
        self.tone_shown = Some(wanted);
    }

    /// Opens (or resyncs with) the back end after it was lost or reopened by a peer camera.
    /// Whether it is open now.
    #[cfg(feature = "pisp")]
    fn reopen(&mut self, ctx: &Context<'_>) -> bool {
        let Some(geometry) = self.geometry else {
            return false;
        };
        let reopened = match self.be.as_mut() {
            Some(be) => be.ensure_open(&self.raw, &geometry),
            None => open_back_end(ctx, &self.raw, &geometry).map(|be| {
                self.be = Some(be);
                true
            }),
        };
        match reopened {
            Ok(changed) => {
                if self.be_stats.is_none() {
                    self.count_statistics();
                }
                if changed && let Ok(outputs) = outputs(&self.plan, &self.raw) {
                    let published = self.outs.len();
                    // New back-end buffers: the producers are made again (readers reconnect).
                    if let Err(why) = self.build_outs(&outputs[..published]) {
                        self.be = None;
                        self.note(&why);
                        return false;
                    }
                    self.update_tone(true);
                }
                true
            }
            Err(why) => {
                self.note(&why);
                false
            }
        }
    }

    /// The frame through the back end, published on every output. The raw lease stays held
    /// until the job ends, so a refused frame can still be made by the soft ISP.
    #[cfg(feature = "pisp")]
    fn be_frame(
        &mut self,
        raw: &FrameLease<FrameMetadata>,
        slot: &Slot,
        count_stats: bool,
        published: &mut [Option<(bool, usize)>; 2],
    ) -> Result<(), BeMiss> {
        // Temporal denoise scales its average by each frame's exposure (time x gain x flicker
        // correction) to the last; 0 runs the frame without it.
        let exposure = if tdn_runs(IspActive::Pisp, self.geometry.as_ref(), self.be.as_ref()) {
            let m = raw.meta();
            f64::from(m.exposure_us) * f64::from(m.analogue_gain_milli.max(1)) / 1000.0
                * self.settings.flicker
        } else {
            0.0
        };
        let (Some(be), Some(geometry)) = (self.be.as_mut(), self.geometry.as_ref()) else {
            return Err(BeMiss::Refused("the back end is not open".to_string()));
        };
        let stats = if count_stats {
            self.be_stats.as_mut()
        } else {
            None
        };
        let counted = stats.is_some();
        // `colour = mono`: this job's colour matrix gives every channel the luma; the 3A loop's
        // own matrix stays in `settings` for the next.
        let colour = self.settings.ccm;
        if slot.mono.load(std::sync::atomic::Ordering::Relaxed) {
            self.settings.ccm = luma_only(&colour);
        }
        let job = be.run_job(raw, geometry, &self.settings, exposure, stats);
        self.settings.ccm = colour;
        let job = job?;
        self.be_stats_counted = counted;
        let mut meta = *raw.meta();
        meta.hops.set(Hop::IspDone, styx_socket::clock_ns());
        let len = meta.to_bytes(&mut self.blob);
        MadeBy::Pisp.mark(&mut self.blob[..len]);
        let [o0, o1] = job.outputs;
        // Publish output 1 before output 0 so a paired consumer (e.g. `styx_daedalus::PairedFeed`)
        // always finds `isp1` for frame `id` already queued when `isp0` arrives, without waiting.
        // Free on PiSP: both outputs complete together in one hardware job.
        for (k, lease) in [(1, o1), (0, o0)] {
            let Some(out) = self.outs.iter_mut().find(|o| o.k == k) else {
                continue;
            };
            let index = lease.buffer_index();
            let outcome = match out.pool.acquire_at(index, out.entry(raw)) {
                Ok(frame) => {
                    out.shadow[index] = Some(lease);
                    out.publish(frame, &mut self.blob[..len], slot, &meta)
                }
                Err(_) => (true, out.producer.reader_count()),
            };
            if let Some(entry) = published.get_mut(k) {
                *entry = Some(outcome);
            }
        }
        self.active = IspActive::Pisp;
        Ok(())
    }

    /// The frame through the soft ISP, published on every output. `false` when it was not made.
    #[cfg(feature = "soft")]
    fn soft_frame(
        &mut self,
        raw: &FrameLease<FrameMetadata>,
        slot: &Slot,
        published: &mut [Option<(bool, usize)>; 2],
    ) -> bool {
        let mono = slot.mono.load(std::sync::atomic::Ordering::Relaxed);
        if let Some(soft) = self.soft.as_mut()
            && mono != self.soft_mono
        {
            // The colour control moved: the soft ISP takes the settings in force with or without
            // the luma-only matrix. Only on a change.
            match soft_apply(soft, &mut self.settings, mono) {
                Ok(()) => self.soft_mono = mono,
                Err(e) => {
                    self.reason.clear();
                    self.reason.push_str("soft ISP: settings: ");
                    self.reason.push_str(&e);
                    self.reason_at_ns = styx_socket::clock_ns();
                }
            }
        }
        #[cfg(feature = "aaa")]
        let aaa_on = self.aaa.is_some();
        #[cfg(not(feature = "aaa"))]
        let aaa_on = false;
        let Some(mut stage) = self.soft.take() else {
            return false;
        };
        let len = raw.meta().to_bytes(&mut self.blob);
        stage.made_by().mark(&mut self.blob[..len]);
        let mut made = false;
        // The 3A loop's statistics come with the first picture made (one per frame, on the frames due).
        #[cfg(feature = "aaa")]
        let mut stats = self
            .aaa
            .as_mut()
            .filter(|aaa| aaa.due())
            .map(|aaa| &mut aaa.stats);
        #[cfg(not(feature = "aaa"))]
        let mut stats: Option<&mut styx_aaa::Statistics> = None;
        let mut counted = false;
        // Process and publish `isp0` before `isp1` on the soft/gpu route so primary output latency is
        // not delayed by `isp1`'s work.
        for out in &mut self.outs {
            let Some(index) = (out.be..out.be + out.soft).find(|&i| out.pool.is_free(i)) else {
                if let Some(entry) = published.get_mut(out.k) {
                    *entry = Some((true, out.producer.reader_count()));
                }
                continue;
            };
            let Ok(mut lease) = out.pool.acquire_at(index, out.entry(raw)) else {
                continue;
            };
            let gather = if counted { None } else { stats.as_deref_mut() };
            let gathering = gather.is_some();
            #[cfg(feature = "gpu-isp")]
            let gpu_export_slot = out
                .gpu_dmabuf
                .filter(|g| index >= out.be && index - out.be < g.count)
                .map(|g| g.base_slot + (index - out.be));
            match stage.process::<FrameMetadata, ()>(
                raw,
                &mut lease,
                gather,
                #[cfg(feature = "gpu-isp")]
                gpu_export_slot,
            ) {
                Ok(()) => {}
                Err(SoftProcessError::Fatal(e)) => {
                    // The reason is shown; the frame is not published.
                    drop(lease);
                    self.reason.clear();
                    self.reason.push_str("soft ISP: ");
                    self.reason.push_str(&e);
                    self.reason_at_ns = styx_socket::clock_ns();
                    continue;
                }
                #[cfg(feature = "gpu-isp")]
                Err(SoftProcessError::LeaseDenied(why)) => {
                    drop(lease);
                    self.reason.clear();
                    self.reason.push_str(&why);
                    self.reason_at_ns = styx_socket::clock_ns();
                    continue;
                }
                #[cfg(feature = "gpu-isp")]
                Err(SoftProcessError::GpuFailed(why)) => {
                    eprintln!(
                        "styx-service: camera {}: gpu-isp frame failed ({why}); falling back to soft ISP",
                        slot.id
                    );
                    let width = self.raw.resolution.width.get();
                    let height = self.raw.resolution.height.get();
                    let fallback = SoftIspStage::new(
                        self.raw.code,
                        width,
                        height,
                        &self.settings,
                        soft_options(aaa_on, width, height, self.plan.stats.rows),
                    );
                    match fallback {
                        Ok(cpu) => {
                            let mut cpu = cpu.with_threads(soft_isp_threads(width, height));
                            cpu.set_stall_report(Some(stall_report(&slot.isp_stall)));
                            stage = SoftStage::Cpu(cpu);
                            MadeBy::Soft.mark(&mut self.blob[..len]);
                            if self.soft_mono {
                                let _ = soft_apply(&mut stage, &mut self.settings, true);
                            }
                            self.reason.clear();
                            self.reason.push_str("gpu-isp failed (");
                            self.reason.push_str(&why);
                            self.reason.push_str("); fell back to soft ISP");
                            self.reason_at_ns = styx_socket::clock_ns();
                            let gather = if counted { None } else { stats.as_deref_mut() };
                            if let Err(SoftProcessError::Fatal(e)) = stage
                                .process::<FrameMetadata, ()>(
                                    raw,
                                    &mut lease,
                                    gather,
                                    None,
                                )
                            {
                                drop(lease);
                                self.reason.clear();
                                self.reason.push_str("soft ISP: ");
                                self.reason.push_str(&e);
                                self.reason_at_ns = styx_socket::clock_ns();
                                continue;
                            }
                        }
                        Err(cpu_err) => {
                            drop(lease);
                            self.reason.clear();
                            self.reason.push_str("gpu-isp failed (");
                            self.reason.push_str(&why);
                            self.reason.push_str("), soft ISP fallback failed: ");
                            self.reason.push_str(&cpu_err.to_string());
                            self.reason_at_ns = styx_socket::clock_ns();
                            continue;
                        }
                    }
                }
            }
            Hop::IspDone.stamp(&mut self.blob[..len], styx_socket::clock_ns());
            let outcome = out.publish(lease, &mut self.blob[..len], slot, raw.meta());
            if let Some(entry) = published.get_mut(out.k) {
                *entry = Some(outcome);
            }
            counted |= gathering;
            made = true;
        }
        let active = stage.active();
        self.soft = Some(stage);
        let _ = aaa_on;
        if made {
            self.active = active;
        }
        #[cfg(feature = "aaa")]
        if let Some(aaa) = self.aaa.as_mut() {
            aaa.soft_counted = counted;
        }
        made
    }

    pub(super) fn close(mut self, end: StreamEnd) {
        for out in &mut self.outs {
            out.producer.end(end);
        }
        self.outs.clear();
        // Dropping `self.be` detaches this camera from the shared back end, stopping the device
        // only if no other camera remains attached.
        #[cfg(feature = "pisp")]
        {
            self.be = None;
        }
    }
}

#[cfg(feature = "aaa")]
fn is_mono_fourcc(code: styx_format::FourCc) -> bool {
    matches!(
        &code.to_u32().to_le_bytes(),
        b"GREY" | b"R8  " | b"Y10 " | b"Y12 " | b"Y14 " | b"Y16 " | b"R16 " | b"Y10P" | b"Y12P"
    )
}

#[cfg(feature = "soft")]
fn soft_isp_threads(width: u32, height: u32) -> usize {
    let pixels = u64::from(width) * u64::from(height);
    let n = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    if pixels < 800_000 {
        1
    } else if pixels < 4_000_000 {
        n.min(2)
    } else {
        (n / 2).clamp(2, 4)
    }
}

#[cfg(feature = "soft")]
fn soft_options(aaa: bool, width: u32, height: u32, rows: u32) -> Options {
    Options {
        stats: aaa.then(|| StatsConfig {
            zones_x: (width / 2).clamp(1, 32),
            zones_y: (height / 2).clamp(1, 32),
            histogram_bins: 128,
            row_step: stats_steps(rows, width, height, 1).0,
            ..StatsConfig::default()
        }),
        ..Options::default()
    }
}

/// Minimum counted quads per zone on a 32x32 grid so AWB (`min_pixels = 16`) and ALSC
/// (`min_count = 10`) see every zone even when a few pixels saturate.
const MIN_QUADS_PER_ZONE: u32 = 20;

/// Minimum counted quads in any of `zones` zones along an axis of `quads` quads stepped by `step`,
/// using the same `i * zones / quads` mapping as `styx_aaa::BayerStats`.
fn min_axis_per_zone(quads: u32, zones: u32, step: u32) -> u32 {
    let zones = zones.clamp(1, 32) as usize;
    let quads = quads as usize;
    let step = step.max(1) as usize;
    if quads == 0 {
        return 0;
    }
    let mut counts = [0u32; 32];
    let mut i = 0;
    while i < quads {
        counts[i * zones / quads] += 1;
        i += step;
    }
    counts[..zones].iter().copied().min().unwrap_or(0)
}

/// The statistics' `(row_step, col_step)` for `rows` (`aaa_stats_rows`) and default `max_col_step`
/// on a `width` × `height` frame: never coarser than asked, every one of 32 zone rows gets at
/// least one counted row, and on smaller frames `col_step` is tightened first (horizontal work is
/// on rows already in cache) then `row_step` until every 32×32 zone has at least
/// [`MIN_QUADS_PER_ZONE`] counted quads (or `(1, 1)` on frames too small to reach it).
fn stats_steps(rows: u32, width: u32, height: u32, max_col_step: u32) -> (u32, u32) {
    let quad_cols = width / 2;
    let quad_rows = height / 2;
    let mut row_step = rows.min((quad_rows / 32).max(1)).max(1);
    let mut col_step = max_col_step.max(1);
    let enough = |r: u32, c: u32| {
        min_axis_per_zone(quad_cols, 32, c).saturating_mul(min_axis_per_zone(quad_rows, 32, r))
            >= MIN_QUADS_PER_ZONE
    };
    while col_step > 1 && !enough(row_step, col_step) {
        col_step -= 1;
    }
    while row_step > 1 && !enough(row_step, col_step) {
        row_step -= 1;
    }
    (row_step, col_step)
}

/// The raw statistics' black level: the settings' (normalised), in the counted samples' units.
#[cfg(all(feature = "pisp", feature = "aaa"))]
fn set_stats_black(stats: Option<&mut styx_aaa::BayerStats>, settings: &IspSettings) {
    if let Some(stats) = stats {
        let max = f64::from((1u32 << stats.config().bits) - 1);
        stats.set_black((settings.black_level.clamp(0.0, 1.0) * max).round() as u32);
    }
}

/// The back end's geometry for raw frames of `raw`'s format and these outputs, with temporal
/// denoise's two buffers (8-bit PiSP compressed mode 1, 64-byte aligned stride: half the memory
/// traffic of uncompressed 16-bit Bayer) when `tdn`.
#[cfg(feature = "pisp")]
fn back_end_geometry(
    raw: &MediaFormat,
    outputs: &[Output; 2],
    tdn: bool,
) -> Result<Geometry, String> {
    let form = InputForm::of(raw).map_err(|e| format!("pisp: {e}"))?;
    let input = form.image(raw).map_err(|e| format!("pisp: {e}"))?;
    let tdn = tdn.then(|| {
        let mut image = styx_lemnos::pisp::uapi::ImageFormatConfig {
            width: input.width,
            height: input.height,
            format: styx_lemnos::pisp::format::formats::PISP_COMP1,
            stride: 0,
            stride2: 0,
        };
        styx_lemnos::pisp::format::compute_stride_align(&mut image, 64);
        image
    });
    Ok(Geometry {
        input,
        bayer: InputForm::bayer(raw).map_err(|e| format!("pisp: {e}"))?,
        outputs: *outputs,
        tdn,
        slice_at: None,
    })
}

/// Why the back end's temporal denoise is asked for and does not run, for `isp_left_out`.
#[cfg(feature = "pisp")]
const TDN_NOT_OPENED: &str =
    "denoise.tdn (the back end did not open with temporal denoise buffers)";
#[cfg(feature = "pisp")]
const TDN_SHARED: &str =
    "denoise.tdn (another camera shares the back end, and one average would mix them)";

/// Attaches to the first of the camera's ISPs that takes the geometry (sharing an open session
/// when another camera already uses that physical back end).
#[cfg(feature = "pisp")]
fn open_back_end(
    ctx: &Context<'_>,
    raw: &MediaFormat,
    geometry: &Geometry,
) -> Result<BackEndHandle, String> {
    let socket = ctx
        .lemnos_socket
        .as_ref()
        .ok_or("pisp: no lemnos_socket in the config")?;
    ctx.back_ends.attach(socket, &ctx.isps, raw, geometry)
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod hold_tests {
    use super::*;
    use crate::worker::{default_reserve, reserve_for};

    /// The camera's own reserve for a native stream of `buffers`: the declared hold is Lemnos's
    /// `consumer_hold` (the producer keeps half, at least 2).
    fn native_base(buffers: usize) -> usize {
        let hold = styx_lemnos::consumer_hold(buffers as u32);
        reserve_for(buffers, default_reserve(buffers), Some(hold))
    }

    #[test]
    fn nine_receiver_buffers_take_a_hand_off_of_one_and_leave_raw_readers_one_frame() {
        // B = 9: Lemnos's producer keeps 4, Styx may hold 5; the camera keeps 9 - 5 + 1 = 5.
        assert_eq!(native_base(9), 5);
        let hold = hold_for(9, 5).expect("fits");
        assert_eq!(
            hold,
            IspHold {
                depth: 1,
                reserve: 7,
                readers: 1
            }
        );
        // Everything Styx holds stays within the declared 5: the frame in hand, the ISP's 2,
        // the ring and its readers' 2 (the newest and one older).
        assert_eq!(1 + (hold.depth + 1) + (9 - hold.reserve), 5);
    }

    #[test]
    fn a_pool_too_small_for_a_raw_reader_refuses_isp_by_name_and_a_large_one_takes_the_full_hand_off()
     {
        // B = 8 (native): the camera keeps 5; the ISP's 2 would leave raw readers 0.
        let base = native_base(8);
        assert_eq!(base, 5);
        let err = hold_for(8, base).expect_err("too small");
        assert!(err.starts_with("isp refused"), "{err}");
        assert!(
            err.contains("8 buffers") && err.contains("keeps 5"),
            "{err}"
        );
        // B = 12: the camera keeps 7; a hand-off of 1, raw readers keep 2.
        assert_eq!(
            hold_for(12, native_base(12)),
            Ok(IspHold {
                depth: 1,
                reserve: 9,
                readers: 2
            })
        );
        // B = 16: the hand-off stays at 1 and raw readers keep the rest.
        assert_eq!(
            hold_for(16, native_base(16)).map(|h| (h.depth, h.readers)),
            Ok((1, 4))
        );
    }
}

#[cfg(test)]
mod pace_tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// The board's case: 120 fps asked (8.3 ms apart), the soft ISP with a full tuning at 16.6 ms
    /// a frame, so every other frame never reaches it. `isp_short` says so with both figures, and
    /// clears once every frame gets a picture again.
    #[test]
    fn a_slow_isp_says_how_slow_against_the_frame_interval() {
        let mut pace = Pace::default();
        let interval = 8_333_333;
        let mut said = None;
        for k in 0..40u64 {
            let id = 2 * k + 1;
            if let Some(Some(text)) = pace.frame(id, id * interval, 16_600_000, true, "soft") {
                said = Some(text.to_string());
            }
        }
        let said = said.expect("isp_short set while frames are missed");
        assert!(
            said.starts_with("soft ISP takes 16.6 ms a frame and frames come every 8.3 ms")
                && said.contains("about 1 frame in 2.0"),
            "{said}"
        );
        // Every frame again, well inside the interval: cleared after the hold, once.
        let mut cleared = 0;
        for id in 81..81 + u64::from(SHORT_HOLD) + 10 {
            if let Some(None) = pace.frame(id, id * interval, 2 * MS, true, "soft") {
                cleared += 1;
            }
        }
        assert_eq!(cleared, 1);
    }

    /// Frames that go short and come back, over and over, after the thread started: neither the
    /// text nor the status allocates (Q15: under load the first short frame grew the text from
    /// empty, and every short after a clear made the status's text again, on the ISP thread).
    #[test]
    fn going_short_and_back_allocates_nothing() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let slot = Slot::new(
            "cam0".to_string(),
            crate::config::CameraConfig::default(),
            tx,
        );
        let mut pace = Pace::default();
        let interval = 8_333_333;
        let mut id = 0u64;
        let mut shown = [0u32; 2];
        let allocations = crate::test_alloc::count(|| {
            for _ in 0..3 {
                // Every other frame missed (the longest text: the ISP is slower than the camera),
                // then every frame made until the hold clears it.
                for _ in 0..40 {
                    id += 2;
                    if let Some(short) = pace.frame(id, id * interval, 16_600_000, true, "soft") {
                        shown[usize::from(short.is_none())] += 1;
                        slot.isp_short(short);
                    }
                }
                for _ in 0..SHORT_HOLD + 2 {
                    id += 1;
                    if let Some(short) = pace.frame(id, id * interval, 2 * MS, true, "soft") {
                        shown[usize::from(short.is_none())] += 1;
                        slot.isp_short(short);
                    }
                }
            }
        });
        assert_eq!(shown[1], 3, "cleared once a round");
        assert!(shown[0] >= 3, "said at least once a round");
        assert_eq!(allocations, 0, "allocations on the ISP thread");
    }

    /// Every frame made: nothing is said.
    #[test]
    fn an_isp_that_keeps_up_says_nothing() {
        let mut pace = Pace::default();
        for id in 1..100u64 {
            assert!(pace.frame(id, id * 8 * MS, 3 * MS, true, "pisp").is_none());
        }
    }

    /// A processed frame says the colour its ISP made: the PiSP is set up from the label, and the
    /// software ISP's matrix is the label's.
    #[cfg(all(feature = "pisp", feature = "soft"))]
    #[test]
    fn a_processed_frame_is_labelled_with_the_matrix_it_was_made_with() {
        use crate::config::{IspOutputSpec, StatsSampling};
        use styx_format::{ColorRange, ColorSpace, FourCc};
        let plan = IspPlan {
            mode: IspMode::Pisp,
            output0: IspOutputSpec {
                code: FourCc::NV12,
                size: None,
            },
            output1: Some(IspOutputSpec {
                code: FourCc::YUYV,
                size: None,
            }),
            rotation: Rotation::R0,
            policy: crate::isp_switch::SwitchPolicy::default(),
            stats: StatsSampling::default(),
        };
        let raw = MediaFormat::with_defaults(
            FourCc::BGGR10P,
            Resolution::new(1280, 800).expect("non-empty"),
        );
        for made in outputs(&plan, &raw).expect("outputs") {
            assert_eq!(
                (made.media.color, made.media.range),
                (ColorSpace::Bt709, ColorRange::Limited)
            );
            let encoding = made.encoding().expect("the back end has it").expect("YUV");
            assert_eq!(format!("{encoding:?}"), "Rec709");
        }
        for aaa in [false, true] {
            assert_eq!(
                soft_options(aaa, 1280, 800, 4).yuv,
                styx_soft::YuvMatrix::Bt709Limited
            );
        }
    }

    #[cfg(feature = "pisp")]
    #[test]
    fn second_output_preserves_aspect_for_fit_width_and_half() {
        use crate::config::{IspOutputSpec, StatsSampling};
        let plan_with = |size: Option<(u32, u32)>| IspPlan {
            mode: IspMode::Pisp,
            output0: IspOutputSpec {
                code: styx_format::FourCc::NV12,
                size: None,
            },
            output1: Some(IspOutputSpec {
                code: styx_format::FourCc::NV12,
                size,
            }),
            rotation: Rotation::R0,
            policy: crate::isp_switch::SwitchPolicy::default(),
            stats: StatsSampling::default(),
        };
        let raw_of = |w, h| {
            MediaFormat::with_defaults(
                styx_format::FourCc::BGGR10P,
                Resolution::new(w, h).expect("non-empty"),
            )
        };
        let dims = |plan: &IspPlan, w, h| {
            let raw = raw_of(w, h);
            let made = outputs(plan, &raw).expect("outputs");
            let g = back_end_geometry(&raw, &made, false).expect("geometry");
            BackEndBuilder::new(&g).expect("pisp builder accepts aspect-preserving output 1");
            (
                made[1].media.resolution.width.get(),
                made[1].media.resolution.height.get(),
            )
        };

        // `<fmt>:<W>x0`: width-capped, aspect-preserving, even-rounded, never upscales.
        let fit640 = plan_with(Some((640, 0)));
        assert_eq!(dims(&fit640, 1280, 800), (640, 400));
        assert_eq!(dims(&fit640, 1280, 720), (640, 360));
        assert_eq!(dims(&fit640, 640, 400), (640, 400));
        assert_eq!(dims(&fit640, 320, 240), (320, 240));
        assert_eq!(dims(&fit640, 1920, 1080), (640, 360));
        assert_eq!(dims(&fit640, 1600, 1200), (640, 480));
        // Odd height rounding: nearest even integer.
        assert_eq!(fit_width(1000, 333, 500), (500, 166));
        assert_eq!(fit_width(1000, 335, 500), (500, 168));

        // `<fmt>:half`: exact even-rounded half of raw.
        let half = plan_with(None);
        assert_eq!(dims(&half, 1280, 800), (640, 400));
        assert_eq!(dims(&half, 1280, 720), (640, 360));
        assert_eq!(dims(&half, 640, 400), (320, 200));
    }

    #[test]
    fn stats_steps_keeps_awb_and_alsc_zones_populated_on_640x400_and_fast_on_720p_800p() {
        // 1280x800 and 1280x720 keep the fast default (row_step=4, col_step=2).
        assert_eq!(stats_steps(4, 1280, 800, 2), (4, 2));
        assert_eq!(stats_steps(4, 1280, 720, 2), (4, 2));
        // 640x400 tightens col_step to 1 and row_step to 3 so every 32x32 zone has >= 20 quads.
        assert_eq!(stats_steps(4, 640, 400, 2), (3, 1));
        assert_eq!(stats_steps(4, 640, 400, 1), (3, 1));
        // Tiny test frames floor cleanly at (1, 1).
        assert_eq!(stats_steps(4, 320, 40, 2), (1, 1));

        // End-to-end BayerStats verification across all 1024 (32x32) zones for 640x400, 1280x720,
        // and 1280x800: every single zone meets AWB min_pixels (>= 16) and MIN_QUADS_PER_ZONE (>= 20).
        for (w, h) in [(640, 400), (1280, 720), (1280, 800)] {
            let mut cfg = styx_aaa::BayerStatsConfig::new(w, h, styx_aaa::Cfa::Bggr, 10);
            let (row_step, col_step) = stats_steps(4, w, h, cfg.col_step);
            cfg.row_step = row_step;
            cfg.col_step = col_step;
            let mut acc = styx_aaa::BayerStats::new(cfg, 64);
            let row = vec![256u16; w as usize];
            for y in 0..h as usize {
                if acc.wants(y) {
                    acc.add_row(y, &row);
                }
            }
            let mut stats = styx_aaa::Statistics::new(
                styx_aaa::ZoneGrid::new(0, 0),
                None,
                styx_aaa::Histogram::default(),
                None,
            );
            acc.finish_into(&mut stats);
            assert_eq!(stats.colour.zones.len(), 32 * 32);
            let min_counted = stats
                .colour
                .zones
                .iter()
                .map(|z| z.counted)
                .min()
                .unwrap_or(0);
            assert!(
                min_counted >= 20,
                "{w}x{h} (row_step={row_step}, col_step={col_step}) min_counted={min_counted} < 20"
            );
        }
    }
}

#[cfg(all(test, feature = "soft"))]
mod stall_tests {
    use super::*;

    /// A soft ISP frame held up by a helper: the report puts who and where in the camera's
    /// status (`isp.stall`, and `isp_short=` while it lasts), and its end takes it out.
    #[test]
    fn a_held_up_soft_isp_frame_is_in_the_status_while_it_lasts() {
        let (commands, _) = std::sync::mpsc::channel();
        let slot = Slot::new("cam0".to_string(), Default::default(), commands);
        let report = stall_report(&slot.isp_stall);
        report(&styx_soft::Stall {
            waited: Duration::from_secs(2),
            ended: false,
            stuck: &[(2, 7), (3, styx_soft::NO_BAND)],
        });
        let status = slot.snapshot();
        assert_eq!(
            status.isp.stall.as_deref(),
            Some("soft ISP helper 2 in band 7 helper 3 for 2000 ms")
        );
        assert_eq!(
            status.isp.short.as_deref(),
            Some("held up: soft ISP helper 2 in band 7 helper 3 for 2000 ms")
        );
        report(&styx_soft::Stall {
            waited: Duration::from_secs(3),
            ended: true,
            stuck: &[],
        });
        let status = slot.snapshot();
        assert_eq!(status.isp.stall, None);
        assert_eq!(status.isp.short, None);
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;

    #[test]
    fn one_slot_handoff_evicts_superseded_older_frames_and_keeps_newest() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let slot = Slot::new("cam0".to_string(), Default::default(), tx);
        let pool: FramePool<FrameMetadata> =
            FramePool::host(4, BufferSize::new(64, 0)).expect("pool");
        let fmt = MediaFormat::with_defaults(
            styx_format::FourCc::GREY,
            Resolution::new(4, 4).expect("size"),
        );
        let layouts = styx_frame::packed_layouts(styx_format::FourCc::GREY, 4, 4, None, None)
            .expect("layouts");
        let make = |id: u64| {
            pool.acquire(FrameEntry::new(id, id * 1000, fmt, layouts))
                .expect("acquire")
        };

        let (feed, frames) = handoff();
        feed.set_depth(1);
        for id in 1..=3 {
            let f = make(id);
            feed.offer(&f, &slot);
        }
        assert_eq!(feed.outstanding(), 1);
        assert_eq!(slot.snapshot().isp.skipped, 2);

        let got = frames
            .recv_timeout(Duration::from_millis(50))
            .expect("newest frame");
        assert_eq!(got.id(), 3);
        assert_eq!(feed.outstanding(), 1);
        frames.done(got);
        assert_eq!(feed.outstanding(), 0);

        drop(feed);
        assert!(matches!(
            frames.recv_timeout(Duration::from_millis(50)),
            Err(RecvTimeoutError::Disconnected)
        ));
    }
}

#[cfg(all(test, feature = "gpu-isp"))]
mod gpu_isp_tests {
    use super::*;
    use crate::config::{IspOutputSpec, StatsSampling};

    #[test]
    fn probe_gpu_context_probes_once_and_caches_failure() {
        let slot = std::sync::OnceLock::new();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let first = probe_gpu_context(&slot, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(styx_gpu::GpuError::NoVulkan("libvulkan.so.1 missing".into()))
        });
        let second = probe_gpu_context(&slot, || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(styx_gpu::GpuError::NoVulkan("should not run".into()))
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(first.unwrap_err().contains("libvulkan.so.1 missing"));
        assert!(second.unwrap_err().contains("libvulkan.so.1 missing"));
    }

    #[test]
    fn gpu_mode_falls_back_to_soft_isp_without_failing_startup() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut cam_cfg = crate::config::CameraConfig::default();
        cam_cfg.isp = Some(IspMode::Gpu);
        let slot = Slot::new("cam-gpu".to_string(), cam_cfg, tx);
        let gpu_slot = std::sync::OnceLock::new();
        let _ = gpu_slot.set(Err("Vulkan is not available: test-no-vulkan".to_string()));
        let now = || Duration::from_secs(1);
        let back_ends = Arc::new(BackEndHub::new(
            #[cfg(feature = "pisp")]
            Arc::new(|| Duration::from_secs(1)),
            #[cfg(not(feature = "pisp"))]
            (),
        ));
        let ctx = Context {
            plan: IspPlan {
                mode: IspMode::Gpu,
                output0: IspOutputSpec {
                    code: styx_format::FourCc::NV12,
                    size: None,
                },
                output1: None,
                rotation: Rotation::R0,
                policy: crate::isp_switch::SwitchPolicy::default(),
                stats: StatsSampling::default(),
            },
            slot: &slot,
            lemnos_socket: None,
            isps: Vec::new(),
            back_ends,
            backoff: styx_native_run::Backoff::new(
                Duration::from_millis(100),
                Duration::from_secs(5),
            )
            .expect("backoff"),
            now: &now,
            tuning_dirs: &[],
            sensor_identity: None,
            sensor_driver: None,
            gpu_context: &gpu_slot,
            gpu_lease: None,
        };
        let raw_fmt = MediaFormat::with_defaults(
            styx_format::FourCc::BGGR,
            Resolution::new(32, 32).expect("size"),
        );
        let raw_layouts =
            styx_frame::packed_layouts(styx_format::FourCc::BGGR, 32, 32, None, None)
                .expect("layouts");
        let raw_pool: FramePool<FrameMetadata> =
            FramePool::host(2, BufferSize::new(raw_layouts.span().unwrap(), 0)).expect("pool");
        let raw = raw_pool
            .acquire(FrameEntry::new(1, 1_000, raw_fmt, raw_layouts))
            .expect("raw");

        let mut stage = Stage::open(&ctx, ctx.plan, &raw).expect("must fall back, never fail");
        assert_eq!(stage.active, IspActive::Soft);
        assert!(matches!(stage.soft, Some(SoftStage::Cpu(_))));
        assert!(
            stage.reason.contains("test-no-vulkan"),
            "unexpected reason: {}",
            stage.reason
        );
        stage.frame(&ctx, &raw);
        assert_eq!(slot.snapshot().isp.made, 1);
        stage.close(StreamEnd::Closed);
    }
}
}
