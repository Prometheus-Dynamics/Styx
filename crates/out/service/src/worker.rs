//! One camera's thread: open it through styx-select, pump its frames, and when it fails wait and
//! try again, for as long as the service runs.
//!
//! Failure rule: a camera that leaves or fails comes back. Every failed attempt waits
//! `Backoff::delay(failures)` through the service's clock, which doubles from the config's first
//! wait and holds at the cap (5 to 10 s). A frame delivered since the last attempt resets the
//! count, so a camera that streams and then drops starts again at the first wait. Nothing gives
//! up on its own, except the configured `auto_off_after` policy, and a manual `stop` ends the
//! camera until a manual `start`.
//!
//! A camera nobody reads (`close_unread_after_ms`): when no raw or processed socket reader,
//! preview viewer or outlet has taken its frames for that long, the attempt ends
//! ([`Ended::Unread`]) and the camera is closed (sensor, ISP and replay decode stop), shown
//! `idle`. The first reader to connect, or a preview viewer, opens it again; a raw reader is kept
//! waiting and answered at the first frame, a processed one waits for the ISP. It starts closed
//! too when nobody reads it then. A camera that fails is retried as ever, read or not, and is
//! closed by the same rule once it streams.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::Duration;

use styx_controls::{Control, ControlValue, FrameMetadata, Hop, Update, WIRE_BYTES};
use styx_format::FourCc;
#[cfg(feature = "v4l2")]
use styx_format::Interval;
use styx_lemnos::Carried;
use styx_lemnos::Client;
#[cfg(feature = "libcamera")]
use styx_libcamera::CaptureConfig;
use styx_native::{Camera, Refusal, discover};
use styx_native_run::{
    AutoOff, Clock, ExposureReport, Initial, Policy, Request, Selection, Session,
};
#[cfg(feature = "libcamera")]
use styx_select::adapters::LibcameraCapture;
use styx_select::adapters::NativeCapture;
#[cfg(feature = "v4l2")]
use styx_select::adapters::V4l2Capture;
use styx_select::{Capture, CaptureError, Edge, Selected, Status};
use styx_socket::{Accepted, HandshakePlan, Producer, StreamEnd};
#[cfg(feature = "v4l2")]
use styx_v4l2::StreamConfig;

use crate::config::CameraConfig;
use crate::mode::{ModeLine, START_BOUND, Switch};
use crate::outlet::Outlet;
use crate::service::{MAX_HELD, Shared};
use crate::slot::{
    Command, FAULT_DEVICE_FAILED, FrameSummary, Health, KeepWindow, Publish, Slot, State,
};
use lemnos_client::DeviceHealth;
use lemnos_contract_camera_receiver::CameraReceiver;
use lemnos_contract_camera_sensor::{CameraSensor, Mode as SensorMode};
use lemnos_core::Status as LemnosStatus;

/// The client name the service gives the Lemnos daemon.
pub const CLIENT_NAME: &str = "styx-service";
/// The longest this worker waits for one lemnosd call. Calls answer in milliseconds on the board.
/// Above lemnosd's own deadline (2 s), so its answer comes first, with its words: `BUSY` for a call
/// that met a busy lane and never started (nothing applied; asked again next frame) or
/// `TIMED_OUT` for one that ran and did not finish. Only a stuck lemnosd meets this one; then, as
/// on `TIMED_OUT`, what the call applied is unknown, and the camera halts and starts again, posting
/// everything asked from the start.
pub const LEMNOS_CALL_DEADLINE: Duration = Duration::from_millis(2500);
/// How long a frame wait lasts. Commands are read between waits, so this bounds their latency.
const FRAME_WAIT: Duration = Duration::from_millis(100);
/// How often a camera closed for want of readers looks for a preview viewer or an outlet that
/// wants it (a socket reader wakes it at once, [`Command::Wake`]).
const IDLE_POLL: Duration = Duration::from_millis(20);
/// How long an idle, stopped or turned-off worker waits for a command before it looks again.
const IDLE_WAIT: Duration = Duration::from_millis(100);
/// Publishers made so far, in this process. A handshake plan is attached only to the publisher it
/// was made by.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// How often a camera closed when unread looks for readers that left its sockets: one system
/// call per reader each time.
pub(crate) const REAP_EVERY_NS: u64 = 100_000_000;
/// The ring's history, in entries, for each camera's socket.
const HISTORY: u32 = 8;

/// A new publisher generation, unique in this process: a reader's plan names the producer it was
/// made by.
pub(crate) fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::Relaxed) + 1
}

/// The camera's producer, held across attempts. While the camera retries it stays attached, so its
/// readers stay linked and are told of the stall. The pool changes when the camera reopens (its
/// buffers are made at open), so the held producer ends (`Closed`) at the first frame of the next
/// attempt and a new one takes its place: readers reconnect then. Reusing it would need the same
/// buffers, which a reopen never gives.
struct Held {
    producer: Producer<FrameMetadata>,
    generation: u64,
}

type Publisher = Option<Held>;

/// Ends the held producer, if any. Its readers see the end (`Closed` unless `end` says more: a
/// device switched off for good says `DeviceFailed`), and the camera's publishing is reset.
fn release(publisher: &mut Publisher, slot: &Slot, end: Option<StreamEnd>) {
    if let Some(mut held) = publisher.take() {
        if let Some(end) = end {
            held.producer.end(end);
        }
        slot.set_readers(0);
        slot.set_publish(Publish::Waiting);
        slot.clear_stall();
    }
}

/// Answers a reader's handshake request from the held producer. `None` when none is publishing.
fn answer_handshake(publisher: &Publisher, reply: Sender<Option<(u64, HandshakePlan)>>) {
    let answer = publisher.as_ref().and_then(|held| {
        held.producer
            .handshake_plan()
            .ok()
            .map(|plan| (held.generation, plan))
    });
    let _ = reply.send(answer);
}

/// Attaches an answered reader to the producer it was planned on. Any other generation is closed.
fn attach_reader(publisher: &mut Publisher, planned: u64, accepted: Accepted, slot: &Slot) {
    if let Some(held) = publisher.as_mut()
        && planned == held.generation
        && held.producer.attach(accepted).is_ok()
    {
        slot.set_readers(held.producer.stats().readers);
    }
}
/// The sensor's exposure when the config does not give one (native cameras).
const DEFAULT_EXPOSURE_US: u32 = 10_000;
/// The sensor's analogue gain when the config does not give one (native cameras).
const DEFAULT_GAIN_MILLI: u32 = 1_000;

/// The buffers asked of a V4L2 driver when the config does not say: enough that a reader at its
/// limit ([`MAX_HELD`] frames, the newest among them) is within what the camera's reserve leaves
/// readers ([`default_reserve`]). With the stream's own default of four, readers together may keep
/// one frame besides the newest: a reader that held two while it waited for the next was cut off
/// and came back some 17 times a second.
const V4L2_BUFFERS: u32 = 2 * MAX_HELD;

/// The buffers a camera keeps to stream when the config does not say: half the pool's, at least
/// two, and never more than the pool has. The frame ring holds the rest for readers, at most
/// `HISTORY` of them.
pub fn default_reserve(buffers: usize) -> usize {
    (buffers / 2).max(2).min(buffers)
}

/// The reserve to set for a camera whose reader declared `hold` buffers at once: at least what
/// the hold leaves the camera, plus one for the frame in hand while the ring and its readers keep
/// the rest, so the next frame can always be taken. With no hold declared, `asked` as it is.
pub fn reserve_for(buffers: usize, asked: usize, hold: Option<u32>) -> usize {
    match hold {
        Some(hold) => asked
            .max(buffers.saturating_sub(hold as usize) + 1)
            .min(buffers),
        None => asked,
    }
}

/// The keep window for a pool of `buffers` with `reserve` kept for the camera: the newest
/// `min(HISTORY, buffers - reserve)` frames stay with the ring, and at least one does.
pub fn keep_for(buffers: usize, reserve: usize) -> usize {
    (HISTORY as usize)
        .min(buffers.saturating_sub(reserve))
        .max(1)
}

/// How one attempt at a camera ended.
#[derive(Debug)]
pub(crate) enum Ended {
    /// A manual stop, or shutdown.
    Stopped,
    /// The camera failed. `delivered` is whether any frame came from this attempt.
    Fault { text: String, delivered: bool },
    /// The camera streamed and sent no frame for too long (see [`crate::silence`]).
    Silent { quiet: Duration, delivered: bool },
    /// A run-time mode switch (`mode`): the camera opens again in the mode it asks.
    Switch(Switch),
    /// Something set at run time stands and is to go ([`Command::Reset`]): the camera opens again
    /// as the config has it.
    Reset(Sender<()>),
    /// Nobody read the camera for `close_unread_after_ms`: it is closed until someone does.
    Unread,
}

/// How a wait for a camera nobody reads ended.
enum Idled {
    /// Someone reads it now: open it.
    Open,
    /// A manual stop.
    Stop,
    /// The service is going.
    Gone,
}

/// Whether anyone takes the camera's frames now: a raw reader still attached to the held
/// producer, a processed reader, a preview viewer, the outlet, or a reader that just connected.
fn read_now(slot: &Slot, publisher: &Publisher, outlet: &dyn Outlet) -> bool {
    // Every look is taken, so each is evaluated: a connect is seen once.
    let asked = slot.newly_asked();
    asked
        || publisher
            .as_ref()
            .is_some_and(|held| held.producer.reader_count() > 0)
        || slot.read_elsewhere()
        || outlet.wanted()
}

/// Waits while nobody reads the camera, shown `idle`, reading commands meanwhile. A raw reader that
/// connects is kept for the attempt that opens for it.
fn idle(
    slot: &Slot,
    commands: &Receiver<Command>,
    shared: &Shared,
    outlet: &dyn Outlet,
    switch: &mut Option<Switch>,
) -> Idled {
    slot.opening.store(true, Ordering::Release);
    slot.set_state(State::Idle);
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return Idled::Gone;
        }
        if slot.newly_asked() || slot.read_elsewhere() || outlet.wanted() {
            return Idled::Open;
        }
        match commands.recv_timeout(IDLE_POLL) {
            Ok(Command::Stop) => return Idled::Stop,
            Ok(Command::Start | Command::Wake) => {}
            Ok(
                Command::Set { reply, .. }
                | Command::SetDevice { reply, .. }
                | Command::SetDeviceReal { reply, .. },
            ) => {
                let _ = reply.send(Err(
                    "camera is idle (nobody reads it), not streaming".to_string()
                ));
            }
            Ok(Command::Handshake(reply)) => {
                if let Err(reply) = slot.wait_for_open(reply) {
                    let _ = reply.send(None);
                }
                return Idled::Open;
            }
            Ok(Command::Attach(..)) => {}
            Ok(Command::Mode(asked)) => store(slot, asked, switch),
            Ok(Command::Reset(reply)) => reset(slot, switch, &reply),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Idled::Gone,
        }
    }
}

/// The worker loop for one camera. Runs until shutdown.
pub(crate) fn run(slot: &Slot, commands: &Receiver<Command>, shared: &Shared) {
    let mut outlet = shared.outlets.attach(&slot.id);
    let close_unread = shared.config.close_unread(&slot.settings);
    slot.watch_readers
        .store(close_unread.is_some(), Ordering::Relaxed);
    // Closed while nobody reads it: at the start, after a manual start, and after it went unread.
    // Not after a failure: the camera is retried, and closed once it streams unread.
    let mut may_idle = true;
    // This attempt opens for a reader that came while it was closed: 3A starts from what it last
    // settled on.
    let mut from_idle = false;
    let mut failures: u32 = 0;
    // The failures in a row began with a silence: each says so until a frame comes.
    let mut silent = false;
    let mut paused: Option<State> = None;
    let mut publisher: Publisher = None;
    // A run-time mode switch not yet proven by a published frame of its mode.
    let mut switch: Option<Switch> = None;
    while !shared.shutdown.load(Ordering::Acquire) {
        if let Some(state) = paused {
            match commands.recv_timeout(IDLE_WAIT) {
                Ok(Command::Start) => {
                    paused = None;
                    failures = 0;
                    slot.reset_failures();
                    may_idle = true;
                }
                Ok(Command::Stop | Command::Wake) => {}
                Ok(
                    Command::Set { reply, .. }
                    | Command::SetDevice { reply, .. }
                    | Command::SetDeviceReal { reply, .. },
                ) => {
                    let _ = reply.send(Err(format!("camera is {state}, not streaming")));
                }
                // Not publishing: the reader is closed and connects again later.
                Ok(Command::Handshake(reply)) => {
                    let _ = reply.send(None);
                }
                Ok(Command::Attach(..)) => {}
                Ok(Command::Mode(asked)) => store(slot, asked, &mut switch),
                Ok(Command::Reset(reply)) => reset(slot, &mut switch, &reply),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            continue;
        }

        // Commands that came in while the camera was waiting.
        slot.wake.store(false, Ordering::Release);
        match drain(commands, slot, &mut publisher, &mut switch) {
            Drained::Idle => {}
            Drained::Stop => {
                release(&mut publisher, slot, None);
                paused = Some(State::Stopped);
                slot.set_state(State::Stopped);
                continue;
            }
            Drained::Gone => return,
        }

        // A recording served as the camera (`replay`) is opened as it is: no scan lists it.
        // Otherwise, not listed by any scan: nothing to open, so nothing has failed. The scan lists
        // the camera when it comes back, and this worker picks it up here. Commands are still read.
        let source = match &slot.settings.replay {
            Some(path) => Some(Source::Replay(path)),
            None => slot.selected().map(Source::Camera),
        };
        let Some(source) = source else {
            slot.set_state(State::Absent);
            match commands.recv_timeout(IDLE_WAIT) {
                Ok(Command::Stop) => {
                    paused = Some(State::Stopped);
                    slot.set_state(State::Stopped);
                }
                Ok(Command::Start | Command::Wake) => {}
                Ok(
                    Command::Set { reply, .. }
                    | Command::SetDevice { reply, .. }
                    | Command::SetDeviceReal { reply, .. },
                ) => {
                    let _ = reply.send(Err("camera is absent, not streaming".to_string()));
                }
                Ok(Command::Handshake(reply)) => {
                    let _ = reply.send(None);
                }
                Ok(Command::Attach(..)) => {}
                Ok(Command::Mode(asked)) => store(slot, asked, &mut switch),
                Ok(Command::Reset(reply)) => reset(slot, &mut switch, &reply),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            continue;
        };
        if close_unread.is_some()
            && std::mem::take(&mut may_idle)
            && switch.as_ref().is_none_or(|asked| asked.reply.is_none())
            && !read_now(slot, &publisher, outlet.as_ref())
        {
            release(&mut publisher, slot, None);
            match idle(slot, commands, shared, outlet.as_ref(), &mut switch) {
                Idled::Open => from_idle = true,
                Idled::Stop => {
                    slot.opening.store(false, Ordering::Release);
                    paused = Some(State::Stopped);
                    slot.set_state(State::Stopped);
                    continue;
                }
                Idled::Gone => return,
            }
        }
        slot.set_state(State::Backoff);
        // A mode switch's attempt, and one opening for a reader after the camera sat unread,
        // start the 3A loop from what it settled on before.
        match switch.as_mut() {
            Some(asked) => asked.seeded = slot.aaa.has_warm(),
            None if from_idle => {}
            None => {
                let _ = slot.aaa.take_warm();
            }
        }
        from_idle = false;
        let ended = attempt(
            slot,
            commands,
            shared,
            outlet.as_mut(),
            &source,
            &mut publisher,
            &mut switch,
        );
        slot.opening.store(false, Ordering::Release);
        let ended = match ended {
            Ended::Silent { quiet, delivered } => {
                silent = true;
                Ended::Fault {
                    text: crate::silence::text(quiet),
                    delivered,
                }
            }
            Ended::Fault {
                text,
                delivered: true,
            } => {
                silent = false;
                Ended::Fault {
                    text,
                    delivered: true,
                }
            }
            Ended::Stopped => {
                silent = false;
                Ended::Stopped
            }
            other => other,
        };
        match ended {
            // Said as the fault it is, above.
            Ended::Silent { .. } => {}
            Ended::Switch(asked) => {
                // The camera's sockets end as reconfigured: their readers connect again, on the
                // same paths, for the new mode's frames. A switch not yet proven keeps the mode
                // before it as the one to go back to.
                release(&mut publisher, slot, Some(StreamEnd::Reconfigured));
                let previous = switch.take().map_or(asked.previous, |old| old.previous);
                slot.set_mode_asked(Some(asked.ask));
                switch = Some(Switch { previous, ..asked });
            }
            Ended::Unread => {
                // Nobody holds a link to it: the producer simply goes, and the camera with it.
                release(&mut publisher, slot, None);
                eprintln!(
                    "styx-service: camera {}: nobody reads it: closed until a reader comes",
                    slot.id
                );
                failures = 0;
                slot.reset_failures();
                may_idle = true;
            }
            Ended::Reset(reply) => {
                release(&mut publisher, slot, Some(StreamEnd::Reconfigured));
                eprintln!(
                    "styx-service: camera {}: given back: opening as the config has it",
                    slot.id
                );
                reset(slot, &mut switch, &reply);
            }
            Ended::Stopped => {
                release(&mut publisher, slot, None);
                paused = Some(State::Stopped);
                slot.set_state(State::Stopped);
                // A switch someone waits for did not start; one stored for the next start stays.
                if switch.as_ref().is_some_and(|s| s.reply.is_some())
                    && let Some(asked) = switch.take()
                {
                    revert(slot, asked, "the camera was stopped");
                }
            }
            Ended::Fault { text, .. } if switch.is_some() => {
                // The new mode did not start: back to the mode before, at once, with no backoff
                // and no failure counted against the camera (the mode was refused, not the camera).
                if let Some(asked) = switch.take() {
                    revert(slot, asked, &text);
                }
            }
            Ended::Fault { text, delivered } => {
                if delivered {
                    failures = 0;
                }
                failures = failures.saturating_add(1);
                let text = if silent {
                    let text = crate::silence::reopening(failures, &text);
                    slot.stall_health(&text);
                    text
                } else {
                    text
                };
                if shared
                    .auto_off
                    .is_some_and(|limit: NonZeroU32| failures >= limit.get())
                {
                    // Switched off for good by its own policy: its readers learn the device failed.
                    release(&mut publisher, slot, Some(StreamEnd::DeviceFailed));
                    slot.failed(text, failures);
                    slot.set_fault(FAULT_DEVICE_FAILED);
                    paused = Some(State::Off);
                    slot.set_state(State::Off);
                    continue;
                }
                // The camera retries: the producer stays attached through the backoff, and its
                // readers are told of the stall. This stall is the service's own: the capture has
                // ended and its devices are halted, so no Lemnos stream is left to report one. A
                // stall the hardware reports while the stream is attached (`Next::Stalled` and
                // `Next::Resumed`) reaches the readers through the capture's edges instead
                // (`apply_edge`).
                let since = styx_socket::clock_ns();
                if let Some(held) = publisher.as_mut() {
                    held.producer.stall(since);
                    slot.set_readers(held.producer.stats().readers);
                }
                slot.stalled(since);
                slot.failed(
                    format!("camera failed, retrying since {since}: {text}"),
                    failures,
                );
                let delay = shared.backoff.delay(failures);
                slot.backing_off(delay);
                slot.wake.store(false, Ordering::Release);
                match drain(commands, slot, &mut publisher, &mut switch) {
                    Drained::Idle => {}
                    Drained::Stop => {
                        release(&mut publisher, slot, None);
                        paused = Some(State::Stopped);
                        slot.set_state(State::Stopped);
                        continue;
                    }
                    Drained::Gone => return,
                }
                shared.clock.wait(delay, &slot.wake);
            }
        }
    }
}

enum Drained {
    Idle,
    Stop,
    Gone,
}

/// Reads the commands waiting now. A `Set` with no camera running is refused; `Start` has no
/// effect on a running camera.
fn drain(
    commands: &Receiver<Command>,
    slot: &Slot,
    publisher: &mut Publisher,
    switch: &mut Option<Switch>,
) -> Drained {
    loop {
        match commands.try_recv() {
            Ok(Command::Stop) => return Drained::Stop,
            Ok(Command::Start | Command::Wake) => {}
            Ok(
                Command::Set { reply, .. }
                | Command::SetDevice { reply, .. }
                | Command::SetDeviceReal { reply, .. },
            ) => {
                let _ = reply.send(Err(format!(
                    "camera is {}, not streaming",
                    slot.snapshot().state
                )));
            }
            // A reader asking while the camera retries joins the producer that stays attached.
            Ok(Command::Handshake(reply)) => answer_handshake(publisher, reply),
            Ok(Command::Attach(planned, accepted)) => {
                attach_reader(publisher, planned, accepted, slot)
            }
            // Not streaming now: the mode is kept for the next start.
            Ok(Command::Mode(asked)) => store(slot, asked, switch),
            Ok(Command::Reset(reply)) => reset(slot, switch, &reply),
            Err(TryRecvError::Empty) => return Drained::Idle,
            Err(TryRecvError::Disconnected) => return Drained::Gone,
        }
    }
}

/// A switch asked while the camera is not streaming: the mode is kept for the next start, and
/// answered at once (`pending`). That start proves it, or goes back to the mode before.
fn store(slot: &Slot, asked: Switch, switch: &mut Option<Switch>) {
    let previous = switch.take().map_or(asked.previous, |old| old.previous);
    slot.set_mode_asked(Some(asked.ask));
    *switch = Some(Switch {
        ask: asked.ask,
        previous,
        reply: None,
        seeded: false,
    });
    // Cleared before the answer: the asker's next request must not find the camera still switching.
    slot.switching.store(false, Ordering::Release);
    if let Some(reply) = &asked.reply {
        let ask = asked.ask;
        let _ = reply.send(Ok(format!(
            "pending size={}x{} fps={} format={}",
            ask.width,
            ask.height,
            ask.fps_milli
                .map_or_else(|| "-".to_string(), crate::mode::fps_text),
            ask.format
                .map_or_else(|| "-".to_string(), |f| f.to_string())
        )));
    }
}

/// Forgets everything set at run time, a switch not yet proven with it, and answers.
fn reset(slot: &Slot, switch: &mut Option<Switch>, reply: &Sender<()>) {
    if let Some(asked) = switch.take()
        && let Some(waiting) = asked.reply
    {
        // Cleared before the answer, as `store` does.
        slot.switching.store(false, Ordering::Release);
        let _ = waiting.send(Err(format!(
            "mode {}: the camera was given back",
            asked.ask
        )));
    }
    slot.forget_changes();
    let _ = reply.send(());
}

/// Sets a device's values back to `values`. One value can hold another back (an exposure, while
/// the exposure is automatic): the numbers go first and then the menus and switches, and what did
/// not take is tried again.
fn restore_values(capture: &mut dyn Capture, slot: &Slot, values: &[(u32, i64)]) {
    use styx_controls::DeviceKind;
    use styx_select::Access;
    let mut refused = None;
    for _ in 0..3 {
        let info = capture.controls_info();
        let mut differ: Vec<(&styx_select::DeviceInfo, i64)> = values
            .iter()
            .filter_map(|&(id, value)| Some((info.device(id)?, value)))
            .filter(|(d, value)| {
                d.value != Some(*value)
                    && d.kind != DeviceKind::Button
                    && matches!(d.access, Access::ReadWrite | Access::Inactive)
            })
            .collect();
        // Stable 2-way partition: non-(Menu|Boolean) first, Menu/Boolean after.
        let mut tail = Vec::new();
        differ.retain(|&item| {
            if matches!(item.0.kind, DeviceKind::Menu | DeviceKind::Boolean) {
                tail.push(item);
                false
            } else {
                true
            }
        });
        differ.extend(tail);
        refused = None;
        for (device, value) in &differ {
            if let Err(e) = capture.set_device(device.id, *value)
                && device.access == Access::ReadWrite
            {
                refused = Some(format!("{} = {value}: {}", device.name, describe(&e)));
            }
        }
        if differ.is_empty() {
            break;
        }
    }
    if let Some(why) = refused {
        crate::journal::note(&slot.id, "given back, a control kept its value", &why);
    }
}

/// A switch whose mode did not start: the mode before it again, and the answer says why.
fn revert(slot: &Slot, asked: Switch, why: &str) {
    slot.set_mode_asked(asked.previous);
    let back = asked
        .previous
        .map_or_else(|| config_mode(&slot.settings), |a| a.to_string());
    let why = why.replace(['\n', '\r'], " ");
    let text = format!("mode {} did not start: {why}; back on {back}", asked.ask);
    eprintln!("styx-service: camera {}: {text}", slot.id);
    slot.note_error(text.clone());
    // Cleared before the answer: the asker's next request must not find the camera still switching.
    slot.switching.store(false, Ordering::Release);
    if let Some(reply) = asked.reply {
        let _ = reply.send(Err(text));
    }
}

/// The config's mode, as a switch's refusal names it.
fn config_mode(settings: &CameraConfig) -> String {
    match (settings.width, settings.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let mut text = format!("the config's mode {w}x{h}");
            if let Some(fps) = settings.fps_milli {
                use std::fmt::Write as _;
                let _ = write!(text, "@{}", crate::mode::fps_text(fps));
            }
            text
        }
        _ => "the config's mode".to_string(),
    }
}

/// A switch's new mode published its first frame: the answer, with the mode the camera chose.
fn switched(slot: &Slot, asked: Switch, generation: Option<u64>) {
    slot.switched();
    let status = slot.snapshot();
    let measured = || {
        status
            .achieved_milli
            .filter(|&m| m > 0)
            .map_or_else(|| "-".to_string(), crate::mode::fps_text)
    };
    let (index, fps, format) = match &status.mode {
        // A V4L2 mode names no rate when the driver keeps its own (`achieved_fps_milli` 0), nor a
        // line when the driver lists no size that holds it (`u16::MAX`).
        Some(chosen) => (
            if chosen.mode == u16::MAX {
                "-".to_string()
            } else {
                chosen.mode.to_string()
            },
            if chosen.achieved_fps_milli == 0 {
                measured()
            } else {
                crate::mode::fps_text(chosen.achieved_fps_milli)
            },
            chosen.format.to_string(),
        ),
        // A V4L2 node: its rate is known once frames have been counted, `-` until then.
        None => (
            "-".to_string(),
            measured(),
            // A format left out keeps the config's (`effective`).
            asked.ask.format.map_or_else(
                || {
                    slot.settings
                        .format
                        .clone()
                        .unwrap_or_else(|| "-".to_string())
                },
                |f| f.to_string(),
            ),
        ),
    };
    let aaa = if slot.settings.aaa != Some(true) {
        "off"
    } else if asked.seeded {
        "seeded"
    } else {
        "cold"
    };
    let generation = generation.map_or_else(|| "none".to_string(), |g| g.to_string());
    let text = format!(
        "switched mode={index} size={}x{} fps={fps} format={format} generation={generation} aaa={aaa}",
        asked.ask.width, asked.ask.height,
    );
    eprintln!("styx-service: camera {}: switched to {text}", slot.id);
    // Cleared before the answer: the asker's next request must not find the camera still switching.
    slot.switching.store(false, Ordering::Release);
    if let Some(reply) = asked.reply {
        let _ = reply.send(Ok(text));
    }
}

/// The settings an attempt opens the camera with: the config's, with a run-time mode in place of
/// its size, rate and format. A native camera's rule picks the depth for the mode asked, and a
/// format left out of the switch is left to it; the other backends keep the config's format then.
fn effective(slot: &Slot, native: bool) -> CameraConfig {
    let mut settings = slot.settings.clone();
    if let Some(ask) = slot.mode_asked() {
        settings.width = Some(ask.width);
        settings.height = Some(ask.height);
        settings.fps_milli = ask.fps_milli;
        let format = ask.format.map(|f| f.to_string());
        if native {
            settings.format = format;
            settings.bit_depth = None;
        } else if format.is_some() {
            settings.format = format;
        }
    }
    settings
}

/// The sensor's modes, read through its contract (empty when it does not answer).
fn read_modes(client: &Client, camera: &Camera) -> (Vec<ModeLine>, Vec<SensorMode>) {
    let Ok(mut sensor) = client.open::<dyn CameraSensor>(&camera.sensor().name) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(info) = sensor.info() else {
        return (Vec::new(), Vec::new());
    };
    let mut lines = Vec::with_capacity(usize::from(info.modes));
    let mut raw = Vec::with_capacity(usize::from(info.modes));
    for index in 0..info.modes {
        let Ok(mode) = sensor.mode(index) else {
            break;
        };
        lines.push(ModeLine::of(index, &mode));
        raw.push(mode);
    }
    (lines, raw)
}

/// Re-splits a previous mode's settled total exposure (`seconds * gain`) against the target
/// mode's exposure ceiling and analogue gain range so frame 0 after a mode switch keeps the same
/// brightness without digital gain spikes.
#[cfg(feature = "aaa")]
fn split_warm_for_mode(
    warm: styx_aaa::WarmStart,
    modes: &[SensorMode],
    request: &Request,
) -> (Option<u32>, Option<u32>) {
    let Ok(selection) = styx_native_run::select_mode(modes, request) else {
        return (None, None);
    };
    let Some(mode) = modes.get(usize::from(selection.mode)) else {
        return (None, None);
    };
    let probe = Initial {
        exposure_us: DEFAULT_EXPOSURE_US,
        gain_milli: DEFAULT_GAIN_MILLI,
        frame_rate_milli: selection.achieved_fps_milli,
    };
    let Ok(nc) = styx_native_controls::NativeControls::new(mode, probe) else {
        return (None, None);
    };
    let ranges = nc.ranges();
    let min_us = ranges.exposure_us.0.max(1);
    let max_us = ranges.exposure_effective_max_us.max(min_us);
    let (gain_lo, gain_hi) = ranges.gain_milli.unwrap_or((1_000, 16_000));
    let desired_us = (warm.exposure.as_secs_f64() * 1e6).round();
    let exp_us = (desired_us as u32).clamp(min_us, max_us);
    let gain = warm.total_exposure / (f64::from(exp_us) * 1e-6);
    let gain_milli = (gain * 1000.0).round() as u32;
    let gain_milli = gain_milli.clamp(gain_lo.max(1), gain_hi.max(gain_lo.max(1)));
    (Some(exp_us), Some(gain_milli))
}

/// Initial native sensor controls for an attempt: active manual overrides win, then the previous
/// mode's warm-started total exposure re-split for the target mode's limits, then the config's
/// defaults.
fn initial_for_native(
    slot: &Slot,
    settings: &CameraConfig,
    modes: &[SensorMode],
    request: &Request,
) -> Initial {
    let fps = settings.fps_milli.unwrap_or(0);
    let aaa_on = slot.settings.aaa == Some(true);
    let (manual_exp, manual_gain) = if aaa_on {
        slot.aaa.manual_values()
    } else {
        slot.manual_exposure_gain()
    };
    #[cfg(feature = "aaa")]
    let (warm_exp, warm_gain) = if aaa_on {
        slot.aaa
            .peek_warm()
            .filter(styx_aaa::WarmStart::is_valid)
            .map_or((None, None), |w| split_warm_for_mode(w, modes, request))
    } else {
        (None, None)
    };
    #[cfg(not(feature = "aaa"))]
    let (warm_exp, warm_gain) = (None, None);
    Initial {
        exposure_us: manual_exp
            .or(warm_exp)
            .or(settings.exposure_us)
            .unwrap_or(DEFAULT_EXPOSURE_US),
        gain_milli: manual_gain
            .or(warm_gain)
            .or(settings.gain_milli)
            .unwrap_or(DEFAULT_GAIN_MILLI),
        frame_rate_milli: fps,
    }
}

/// What a worker opens: the camera a scan selected, or a recording (`replay`).
enum Source<'a> {
    Camera(Selected),
    Replay(&'a std::path::Path),
}

/// One attempt: open the camera, pump it until it ends.
fn attempt(
    slot: &Slot,
    commands: &Receiver<Command>,
    shared: &Shared,
    outlet: &mut dyn Outlet,
    source: &Source<'_>,
    publisher: &mut Publisher,
    switch: &mut Option<Switch>,
) -> Ended {
    let opened = match source {
        Source::Camera(selection) => open(selection, slot, shared, |capture, reports| {
            pump(
                capture, slot, commands, shared, outlet, reports, publisher, switch,
            )
        }),
        Source::Replay(path) => open_replay(path, slot, |capture| {
            pump(
                capture, slot, commands, shared, outlet, None, publisher, switch,
            )
        }),
    };
    match opened {
        Ok(ended) => ended,
        Err(text) => Ended::Fault {
            text,
            delivered: false,
        },
    }
}

/// The tuning's `[timing]` as the native controls take it.
#[cfg(feature = "aaa")]
fn exposure_timing_of(t: styx_aaa::tuning::TimingTuning) -> styx_native_controls::ExposureTiming {
    styx_native_controls::ExposureTiming {
        shutter: match t.shutter {
            styx_aaa::tuning::ShutterTuning::Global => styx_native_controls::Shutter::Global,
            styx_aaa::tuning::ShutterTuning::Rolling => styx_native_controls::Shutter::Rolling,
        },
        exposure_end_lines: t.exposure_end_lines,
        stamp_delay_ns: t.stamp_delay_ns,
    }
}

/// Opens `selection` with its owner's capture and runs `run` on it. The capture (and the Lemnos
/// client and camera it borrows) live for the call. Any error is text for the status.
///
/// `run` gets the mode choices a native camera makes as it starts (none for the other backends).
fn open<R>(
    selection: &Selected,
    slot: &Slot,
    shared: &Shared,
    run: impl FnOnce(&mut dyn Capture, Option<&Reports>) -> R,
) -> Result<R, String> {
    use styx_select::Backend;
    let settings = &effective(slot, selection.owner == Backend::Native);
    slot.set_requested(settings.fps_milli);
    match selection.owner {
        Backend::Native => {
            let socket = shared
                .lemnos_socket
                .as_ref()
                .ok_or("a native camera needs lemnos_socket in the config")?;
            let client =
                Client::connect(socket, CLIENT_NAME).map_err(|e| format!("lemnos: {e}"))?;
            // Every call this worker makes to lemnosd answers within the deadline: a call that
            // meets a stalled lane fails into the camera's backoff with its reason, and the worker
            // reads its commands again, instead of waiting out the client's own 5 s.
            client.set_timeout(LEMNOS_CALL_DEADLINE);
            let found = discover(&client).map_err(|e| format!("lemnos discovery: {e}"))?;
            // A camera whose device contract is another build's is refused at discovery: its status
            // names the contract and the sentence, and the worker backs off like any failure.
            if let Some((_, Refusal::Contract { contract, text, .. })) =
                found.refused.iter().find(|entry| entry.0 == selection.key)
            {
                slot.set_contract(Some(contract.clone()));
                return Err(text.clone());
            }
            slot.set_contract(None);
            let camera = found
                .cameras
                .iter()
                .find(|c| c.name() == selection.key)
                .ok_or_else(|| format!("native camera {} is not on the daemon", selection.key))?;
            let sensor_identity = camera.identity().map(str::to_owned);
            let sensor_driver =
                (!camera.sensor().driver.is_empty()).then(|| camera.sensor().driver.clone());
            // The camera's tuning (explicit or resolved from its Lemnos `camera.sensor/1`
            // identity/driver): the test pattern labels, and the sensor's timing, which makes each
            // frame's time its exposure's middle. Read at each open (not per frame), so an edited
            // file counts from the next open.
            #[cfg_attr(not(feature = "aaa"), allow(unused_mut))]
            let mut exposure_timing = None;
            #[cfg(feature = "aaa")]
            if slot.settings.tuning.is_some()
                || sensor_identity.is_some()
                || sensor_driver.is_some()
            {
                let found = crate::isp::find_tuning_for_sensor(
                    &shared.config.tuning_dirs,
                    slot.settings.tuning.as_deref(),
                    sensor_identity.as_deref(),
                    sensor_driver.as_deref(),
                );
                exposure_timing = found.tuning.timing.map(exposure_timing_of);
                if slot.test_pattern_labels().is_empty() && !found.tuning.test_patterns.is_empty() {
                    slot.set_test_pattern_labels(found.tuning.test_patterns);
                }
            }
            slot.set_health(native_health(camera.health(), camera.reason()));
            let (mode_lines, raw_modes) = read_modes(&client, camera);
            slot.set_modes(mode_lines);
            // The rate is the request as given. A rate above the chosen mode's ceiling is answered
            // with the ceiling, and the status says so (the mode choice). With no `fps_milli` the
            // request asks for no rate (0): the chosen mode runs at its own, its shortest frame.
            // Each start logs the mode and rate chosen.
            let fps = settings.fps_milli.unwrap_or(0);
            let format = settings
                .format
                .as_deref()
                .map(|text| {
                    text.parse::<FourCc>().map_err(|_| {
                        format!(
                            "camera {}: format {text:?} is not a four-character code",
                            selection.id
                        )
                    })
                })
                .transpose()?;
            let request = Request {
                width: settings.width.unwrap_or(0),
                height: settings.height.unwrap_or(0),
                fps_milli: fps,
                format,
                bit_depth: settings.bit_depth,
                bayer: None,
            };
            let initial = initial_for_native(slot, settings, &raw_modes, &request);
            let flips = slot.flips();
            let test_pattern = slot.test_pattern();
            let clock: &dyn Clock = &*shared.clock;
            let (choices, chosen) = channel();
            let (exposure_sink, exposures) = channel();
            let session = || {
                Session::new(&client, camera, request, native_policy(shared), clock)
                    .with_controls(initial)
                    .with_flips(flips.0, flips.1)
                    .with_test_pattern(test_pattern)
                    .with_exposure_timing(exposure_timing)
                    .with_selection_sink(choices.clone())
                    .with_exposure_sink(exposure_sink.clone())
            };
            // A device contract another build's, found as the session opens its devices: the same
            // status and fault code as discovery's refusal (one meaning, one form).
            let refused = |e: CaptureError| {
                if let CaptureError::Contract { contract, .. } = &e {
                    slot.set_contract(Some(contract.clone()));
                }
                e.to_string()
            };
            let mut capture = match NativeCapture::start(session()) {
                Ok(capture) => capture,
                Err(e) if left_started(&e.to_string()) => {
                    // A previous owner left the sensor streaming, so it refuses a mode. Stop
                    // the sensor and the receiver once through the contract, then try again
                    // once. A second refusal is an ordinary failure: it backs off like any other.
                    let note = stop_left_started(&client, camera);
                    slot.recovered(note.clone());
                    eprintln!("styx-service: camera {}: {note}", slot.id);
                    NativeCapture::start(session()).map_err(refused)?
                }
                Err(e) => return Err(refused(e)),
            };
            let reports = Reports {
                modes: chosen,
                exposures,
                isps: camera.isps().to_vec(),
                sensor_identity,
                sensor_driver,
            };
            Ok(run(&mut capture, Some(&reports)))
        }
        #[cfg(not(feature = "libcamera"))]
        Backend::Libcamera => Err("libcamera backend is not enabled in this build".to_string()),
        #[cfg(feature = "libcamera")]
        Backend::Libcamera => {
            let code = format_of(selection, settings)?;
            let (width, height) = size_of(selection, settings)?;
            let config = CaptureConfig {
                code,
                width,
                height,
                buffers: settings.buffers.unwrap_or(4),
            };
            let mut capture =
                LibcameraCapture::open(&selection.key, config).map_err(|e| e.to_string())?;
            Ok(run(&mut capture, None))
        }
        #[cfg(not(feature = "v4l2"))]
        Backend::V4l2 => Err("v4l2 backend is not enabled in this build".to_string()),
        #[cfg(feature = "v4l2")]
        Backend::V4l2 => {
            // The node's formats and sizes for `modes`, probed before the stream opens it. A probe
            // that fails leaves the last list; the stream's own open says what is wrong.
            let probed = styx_v4l2::probe_node(std::path::Path::new(&selection.key))
                .ok()
                .flatten();
            let lines = probed
                .as_ref()
                .map(crate::mode::SizeLine::of)
                .unwrap_or_default();
            let explicit_size =
                settings.width.is_some_and(|w| w > 0) && settings.height.is_some_and(|h| h > 0);
            let (code, width, height, chosen_interval, how) =
                if settings.format.is_some() && explicit_size {
                    let code = format_of(selection, settings)?;
                    let (width, height) = size_of(selection, settings)?;
                    (code, width, height, None, "configured")
                } else if let Some(device) = probed.as_ref()
                    && let Some(chosen) = choose_v4l2_mode(device, settings, &selection.id)?
                {
                    eprintln!(
                        "styx-service: camera {}: v4l2 auto mode {} {}x{}",
                        slot.id, chosen.code, chosen.width, chosen.height
                    );
                    (
                        chosen.code,
                        chosen.width,
                        chosen.height,
                        chosen.interval,
                        "chosen automatically",
                    )
                } else {
                    let code = format_of(selection, settings)?;
                    let (width, height) = size_of(selection, settings)?;
                    (code, width, height, None, "configured")
                };
            let mut config = StreamConfig::new(code, width, height);
            config.buffers = settings.buffers.unwrap_or(V4L2_BUFFERS);
            // The rate asked as the driver lists it (`1001/30000` for 29.970), else as asked.
            config.interval = settings
                .fps_milli
                .and_then(|fps| {
                    probed
                        .as_ref()
                        .and_then(|device| listed_interval(device, code, (width, height), fps))
                        .or_else(|| Interval::new(1_000, fps))
                })
                .or(chosen_interval);
            let mut capture =
                V4l2Capture::start(&selection.key, config).map_err(|e| e.to_string())?;
            let chosen = v4l2_selection(
                &lines,
                (code, width, height),
                settings.fps_milli,
                capture.rate().achieved_milli,
                how,
            );
            if probed.is_some() {
                slot.set_sizes(lines);
            }
            slot.set_mode(chosen);
            if let Some(values) = slot.take_device_restore() {
                restore_values(&mut capture, slot, &values);
            }
            let ended = run(&mut capture, None);
            if let Err(held) = capture.close() {
                crate::journal::note(
                    &slot.id,
                    "stopped, its thread left behind",
                    &held.to_string(),
                );
            }
            Ok(ended)
        }
    }
}

/// Opens the recording at `path` as the camera and runs `run` on it. The end of a recording that
/// does not repeat is a stop: the camera is done, not failed, and a manual `start` plays it again.
#[cfg(feature = "replay")]
fn open_replay(
    path: &std::path::Path,
    slot: &Slot,
    run: impl FnOnce(&mut dyn Capture) -> Ended,
) -> Result<Ended, String> {
    let repeat = slot.settings.replay_repeat.unwrap_or(false);
    let fps_milli = slot.settings.fps_milli;
    let open = |path: &std::path::Path, fps_milli: Option<u32>| {
        let fps_milli = fps_milli.unwrap_or(crate::replay::FOLDER_RATE);
        crate::replay::ReplayCapture::open(path, repeat, fps_milli)
    };
    let mut capture = match (&slot.settings.replay_device, &slot.replay_device) {
        (Some(declared), Some(device)) => {
            let (path, rate_milli) = replay_mode(path, declared, slot)?;
            open(path, rate_milli)?.with_device(std::sync::Arc::clone(device), rate_milli)
        }
        _ => open(path, fps_milli)?,
    }
    .show_passes_in(std::sync::Arc::clone(&slot.replay_frames));
    let ended = run(&mut capture);
    Ok(if capture.finished() {
        Ended::Stopped
    } else {
        ended
    })
}

/// The recording to play for the mode the camera is asked for, and its rate. Every mode `declared`
/// is listed (`modes`), the camera's own recording at `path` first.
#[cfg(feature = "replay")]
fn replay_mode<'a>(
    path: &'a std::path::Path,
    declared: &'a crate::replay_device::ReplayDevice,
    slot: &Slot,
) -> Result<(&'a std::path::Path, Option<u32>), String> {
    use crate::mode::SizeLine;
    let recordings: Vec<(&std::path::Path, Option<u32>)> =
        std::iter::once((path, slot.settings.fps_milli))
            .chain(
                declared
                    .modes
                    .iter()
                    .map(|m| (m.replay.as_path(), m.fps_milli)),
            )
            .collect();
    let mut lines: Vec<SizeLine> = Vec::with_capacity(recordings.len());
    for (index, &(path, fps_milli)) in recordings.iter().enumerate() {
        let (format, max_fps_milli) = crate::replay::probe(path, fps_milli)?;
        let size = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        if lines.iter().any(|l| l.holds(format.code, size.0, size.1)) {
            return Err(format!(
                "replay {}: the camera already has a mode {}x{} {}",
                path.display(),
                size.0,
                size.1,
                format.code
            ));
        }
        lines.push(SizeLine {
            index: u16::try_from(index).unwrap_or(u16::MAX),
            format: format.code,
            min: size,
            max: size,
            step: None,
            rates: max_fps_milli.map_or(styx_control_proto::Rates::Unknown, |milli| {
                styx_control_proto::Rates::Listed(vec![milli])
            }),
            bits: format.code.info().map(|i| i.sample_bits).filter(|&b| b > 0),
        });
    }
    let asked = slot.mode_asked();
    let chosen = match asked {
        None => 0,
        Some(ask) => {
            let running = slot.snapshot().mode.map(|m| m.format);
            let at = |code: FourCc| {
                lines
                    .iter()
                    .position(|l| l.holds(code, ask.width, ask.height))
            };
            let found = match ask.format {
                Some(code) => at(code),
                None => running
                    .and_then(at)
                    .or_else(|| lines.iter().find_map(|l| at(l.format))),
            };
            found.ok_or_else(|| format!("the recordings have no mode {ask}"))?
        }
    };
    let line = &lines[chosen];
    let asked_milli = asked.and_then(|ask| ask.fps_milli);
    let rate_milli = asked_milli.or(line.max_fps_milli());
    let at = v4l2_selection(
        &lines,
        (line.format, line.min.0, line.min.1),
        asked_milli,
        rate_milli,
        "replayed",
    );
    let path = recordings[chosen].0;
    slot.set_mode(Selection {
        text: format!("replay of {}", path.display()),
        ..at
    });
    slot.set_sizes(lines);
    Ok((path, rate_milli))
}

/// Without the `replay` feature a recording is not served: the config check refuses it first.
#[cfg(not(feature = "replay"))]
fn open_replay(
    path: &std::path::Path,
    _slot: &Slot,
    _run: impl FnOnce(&mut dyn Capture) -> Ended,
) -> Result<Ended, String> {
    Err(format!(
        "replay {}: this styx-service is built without its `replay` feature",
        path.display()
    ))
}

/// The health a native camera reports, as the service shows it.
fn native_health(health: DeviceHealth, reason: &str) -> Health {
    let reason = if reason.is_empty() {
        "no reason given".to_string()
    } else {
        reason.to_string()
    };
    match health {
        DeviceHealth::Ok => Health::Healthy,
        DeviceHealth::Degraded => Health::Degraded(reason),
        DeviceHealth::Failed => Health::Failed(reason),
        // Stopped by its consumer's hold: nothing of the device's own, so not a failure.
        DeviceHealth::Held => Health::Degraded(format!("held by the consumer: {reason}")),
    }
}

/// Whether a session's start failed because the sensor refused a mode as busy: the sensor is
/// streaming, which is what a previous owner that did not stop it leaves behind. The text is the
/// session's, which formats a refused call's status with `Debug`.
fn left_started(text: &str) -> bool {
    text.contains(&format!(
        "sensor.select_mode refused: {:?}",
        LemnosStatus::BUSY
    ))
}

/// Stops the camera's receiver, then its sensor, through the Lemnos contract, as a manual stop
/// would (the order and why: `halt` in styx-native-run's session). Each is tried even when the
/// other refuses. The text says what was done, for the status.
fn stop_left_started(client: &Client, camera: &Camera) -> String {
    let mut problems = Vec::new();
    let sensor = &camera.sensor().name;
    let receiver = &camera.receiver().name;
    match client.open::<dyn CameraReceiver>(receiver) {
        Ok(mut device) => {
            if let Err(status) = device.stop() {
                problems.push(format!("receiver.stop refused: {status:?}"));
            }
        }
        Err(e) => problems.push(format!("open {receiver}: {e}")),
    }
    match client.open::<dyn CameraSensor>(sensor) {
        Ok(mut device) => {
            if let Err(status) = device.stop() {
                problems.push(format!("sensor.stop refused: {status:?}"));
            }
        }
        Err(e) => problems.push(format!("open {sensor}: {e}")),
    }
    if problems.is_empty() {
        format!("sensor {sensor} was left started: stopped it and receiver {receiver}, retrying")
    } else {
        format!(
            "sensor {sensor} was left started: {}; retrying",
            problems.join("; ")
        )
    }
}

fn native_policy(shared: &Shared) -> Policy {
    Policy {
        backoff: shared.backoff,
        // A native session never waits for itself: its first fault turns it off, and this
        // worker waits (through the service's clock) and opens the camera again.
        auto_off: AutoOff::AfterFailures(NonZeroU32::MIN),
        frame_timeout: FRAME_WAIT,
    }
}

#[cfg(any(feature = "v4l2", feature = "libcamera"))]
fn format_of(selection: &Selected, settings: &CameraConfig) -> Result<FourCc, String> {
    let text = settings.format.as_deref().ok_or_else(|| {
        format!(
            "camera {} needs format in the config for {}",
            selection.id, selection.owner
        )
    })?;
    text.parse::<FourCc>().map_err(|_| {
        format!(
            "camera {}: format {text:?} is not a four-character code",
            selection.id
        )
    })
}

#[cfg(any(feature = "v4l2", feature = "libcamera"))]
fn size_of(selection: &Selected, settings: &CameraConfig) -> Result<(u32, u32), String> {
    match (settings.width, settings.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Ok((w, h)),
        _ => Err(format!(
            "camera {} needs width and height in the config for {}",
            selection.id, selection.owner
        )),
    }
}

/// The status of a V4L2 stream's mode: its line in `modes` (`u16::MAX` when the driver lists no
/// size that holds it), format, bits and rate, with `how` it was picked in the text.
#[cfg(any(feature = "v4l2", feature = "replay"))]
fn v4l2_selection(
    lines: &[crate::mode::SizeLine],
    (code, width, height): (FourCc, u32, u32),
    requested_fps_milli: Option<u32>,
    achieved_fps_milli: Option<u32>,
    how: &str,
) -> Selection {
    let line = lines.iter().find(|line| {
        line.format == code
            && (line.min.0..=line.max.0).contains(&width)
            && (line.min.1..=line.max.1).contains(&height)
    });
    let achieved_fps_milli = achieved_fps_milli.unwrap_or(0);
    let rate = if achieved_fps_milli == 0 {
        "the driver's default rate".to_string()
    } else {
        format!(
            "{}.{:03} fps",
            achieved_fps_milli / 1000,
            achieved_fps_milli % 1000
        )
    };
    Selection {
        mode: line.map_or(u16::MAX, |line| line.index),
        format: code,
        // A compressed format has no sample depth of its own; its pictures are 8-bit.
        bit_depth: line.and_then(|line| line.bits).unwrap_or(8),
        requested_fps_milli: requested_fps_milli.unwrap_or(0),
        achieved_fps_milli,
        readout_ps: 0,
        reason: styx_native_run::Reason::Exact,
        text: format!("v4l2 {how}: {code} {width}x{height} at {rate}"),
    }
}

/// Format preference for automatic V4L2 mode choice (lower is preferred). Uncompressed YUV/grey
/// formats come first, followed by RGB, then decodable MJPG, then anything else.
#[cfg(feature = "v4l2")]
fn v4l2_format_rank(code: FourCc) -> u8 {
    match code {
        FourCc::YUYV => 0,
        FourCc::NV12 | FourCc::I420 | FourCc::YU12 => 1,
        FourCc::GREY | FourCc::R8 => 2,
        FourCc::RG24 | FourCc::BGR3 => 3,
        FourCc::MJPG => 4,
        _ => 5,
    }
}

/// Fastest frame rate (milli-fps) and corresponding shortest interval offered by `intervals`.
#[cfg(feature = "v4l2")]
fn fastest_interval(intervals: &styx_v4l2::Intervals) -> (Option<u32>, Option<Interval>) {
    let to_fps = |i: Interval| styx_v4l2::rate_milli(&i);
    match intervals {
        styx_v4l2::Intervals::Discrete(list) => list
            .iter()
            .copied()
            .filter_map(|i| to_fps(i).map(|fps| (fps, i)))
            .max_by_key(|&(fps, _)| fps)
            .map_or((None, None), |(fps, i)| (Some(fps), Some(i))),
        styx_v4l2::Intervals::Stepwise { min, .. }
        | styx_v4l2::Intervals::Continuous { min, .. } => (to_fps(*min), Some(*min)),
        styx_v4l2::Intervals::Unknown => (None, None),
    }
}

/// The interval the driver lists for `code` at `size` that runs at `fps_milli`, as `modes` lists
/// that rate.
#[cfg(feature = "v4l2")]
fn listed_interval(
    device: &styx_v4l2::Device,
    code: FourCc,
    size: (u32, u32),
    fps_milli: u32,
) -> Option<Interval> {
    let format = device.formats.iter().find(|f| f.code == code)?;
    let styx_v4l2::Sizes::Discrete(sizes) = &format.sizes else {
        return None;
    };
    let at = sizes.iter().find(|s| (s.width, s.height) == size)?;
    let styx_v4l2::Intervals::Discrete(list) = &at.intervals else {
        return None;
    };
    list.iter()
        .copied()
        .find(|i| styx_v4l2::rate_milli(i) == Some(fps_milli))
}

#[cfg(feature = "v4l2")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct V4l2Mode {
    code: FourCc,
    width: u32,
    height: u32,
    interval: Option<Interval>,
}

/// Picks a V4L2 mode from a probed device when the config omits `format`, `width`, or `height`
/// (for example a hot-plugged USB camera with no `[camera.<id>]` block).
///
/// Prefers uncompressed `YUYV` (then NV12/I420/GREY/RGB) over `MJPG`, unless no uncompressed
/// format offers a usable wide side-by-side stereo mode (`width >= 2 * height` at `>= 15 fps`)
/// while `MJPG` does. Within the chosen format, prefers usable frame rates (`>= 25 fps`, then
/// `>= 15 fps`), wide modes when offered, and the largest resolution up to `2560x960`.
#[cfg(feature = "v4l2")]
fn choose_v4l2_mode(
    device: &styx_v4l2::Device,
    settings: &CameraConfig,
    camera_id: &str,
) -> Result<Option<V4l2Mode>, String> {
    const MAX_AUTO_PIXELS: u64 = 2560 * 960;
    const USABLE_FPS_MILLI: u32 = 15_000;
    const SMOOTH_FPS_MILLI: u32 = 25_000;

    let want_code = settings
        .format
        .as_deref()
        .map(|text| {
            text.parse::<FourCc>().map_err(|_| {
                format!("camera {camera_id}: format {text:?} is not a four-character code")
            })
        })
        .transpose()?;
    let want_w = settings.width.filter(|&w| w > 0);
    let want_h = settings.height.filter(|&h| h > 0);

    #[derive(Clone, Copy)]
    struct Candidate {
        code: FourCc,
        rank: u8,
        width: u32,
        height: u32,
        fps_milli: Option<u32>,
        interval: Option<Interval>,
    }

    let snap = |val: u32, lo: u32, hi: u32, step: u32| -> u32 {
        let clamped = val.clamp(lo, hi);
        let step = step.max(1);
        lo + ((clamped - lo) / step) * step
    };

    let mut candidates = Vec::new();
    for fmt in &device.formats {
        if want_code.is_some_and(|c| c != fmt.code) {
            continue;
        }
        let rank = v4l2_format_rank(fmt.code);
        match &fmt.sizes {
            styx_v4l2::Sizes::Discrete(sizes) => {
                for s in sizes {
                    if s.width == 0 || s.height == 0 {
                        continue;
                    }
                    if want_w.is_some_and(|w| w != s.width) || want_h.is_some_and(|h| h != s.height)
                    {
                        continue;
                    }
                    let (fps_milli, interval) = fastest_interval(&s.intervals);
                    candidates.push(Candidate {
                        code: fmt.code,
                        rank,
                        width: s.width,
                        height: s.height,
                        fps_milli,
                        interval,
                    });
                }
            }
            styx_v4l2::Sizes::Stepwise(r) | styx_v4l2::Sizes::Continuous(r) => {
                let w = snap(want_w.unwrap_or(640), r.min.0, r.max.0, r.step.0);
                let h = snap(want_h.unwrap_or(480), r.min.1, r.max.1, r.step.1);
                if w > 0 && h > 0 {
                    let (fps_milli, interval) = fastest_interval(&r.intervals_at_min);
                    candidates.push(Candidate {
                        code: fmt.code,
                        rank,
                        width: w,
                        height: h,
                        fps_milli,
                        interval,
                    });
                }
            }
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }

    let is_wide = |c: &Candidate| c.width >= c.height.saturating_mul(2);
    let is_usable = |c: &Candidate| c.fps_milli.is_none_or(|fps| fps >= USABLE_FPS_MILLI);

    // If the camera exposes a wide stereo mode (`width >= 2 * height`) at usable FPS only in MJPG
    // (not in any uncompressed format), select MJPG rather than falling back to a single-eye mode.
    let force_mjpg_wide = want_code.is_none()
        && want_w.is_none()
        && want_h.is_none()
        && !candidates
            .iter()
            .any(|c| c.rank <= 3 && is_wide(c) && is_usable(c))
        && candidates
            .iter()
            .any(|c| c.code == FourCc::MJPG && is_wide(c) && is_usable(c));

    let chosen_code = if force_mjpg_wide {
        FourCc::MJPG
    } else {
        // Prefer the highest-ranked format that offers at least one usable-FPS mode; if none do,
        // take the highest-ranked format overall.
        candidates
            .iter()
            .filter(|c| is_usable(c))
            .min_by_key(|c| c.rank)
            .or_else(|| candidates.iter().min_by_key(|c| c.rank))
            .map(|c| c.code)
            .expect("candidates non-empty")
    };

    let best = candidates
        .into_iter()
        .filter(|c| c.code == chosen_code)
        .max_by_key(|c| {
            let rate_tier: u8 = match c.fps_milli {
                Some(fps) if fps >= SMOOTH_FPS_MILLI => 2,
                Some(fps) if fps >= USABLE_FPS_MILLI => 1,
                None => 1,
                Some(_) => 0,
            };
            let pixels = u64::from(c.width) * u64::from(c.height);
            let within_cap = pixels <= MAX_AUTO_PIXELS;
            let pixel_score = if within_cap {
                pixels
            } else {
                u64::MAX - pixels
            };
            (
                rate_tier,
                is_wide(c),
                within_cap,
                pixel_score,
                c.fps_milli.unwrap_or(0),
            )
        });

    Ok(best.map(|c| V4l2Mode {
        code: c.code,
        width: c.width,
        height: c.height,
        interval: c.interval,
    }))
}

/// What a native session reports while it runs: the mode each start chose, and the exposure
/// (asked, applied, and the clamp with its reason).
pub(crate) struct Reports {
    modes: Receiver<Selection>,
    exposures: Receiver<ExposureReport>,
    /// The camera's ISP devices, in link order, for the processed stream.
    isps: Vec<styx_lemnos::DeviceEntry>,
    sensor_identity: Option<String>,
    sensor_driver: Option<String>,
}

/// Records standard controls accepted by the camera so status (`requested_milli`) and subsequent
/// mode switches / restarts preserve them (flips, manual exposure/gain when 3A is off).
fn note_applied_controls(slot: &Slot, updates: &[Update], aaa: bool) {
    for update in updates {
        slot.note_asked(update.control, update.value);
        match (update.control, update.value) {
            (Control::FrameRate, ControlValue::Manual(milli)) => {
                slot.set_requested(Some(milli));
            }
            (Control::HFlip, ControlValue::Flag(on)) => {
                slot.set_h_flip(on);
                slot.aaa.set_flips(slot.flips());
            }
            (Control::VFlip, ControlValue::Flag(on)) => {
                slot.set_v_flip(on);
                slot.aaa.set_flips(slot.flips());
            }
            (Control::Exposure, ControlValue::Manual(us)) if !aaa => {
                slot.set_manual_exposure(Some(us));
            }
            (Control::Exposure, ControlValue::Auto) if !aaa => {
                slot.set_manual_exposure(None);
            }
            (Control::Gain, ControlValue::Manual(milli)) if !aaa => {
                slot.set_manual_gain(Some(milli));
            }
            (Control::Gain, ControlValue::Auto) if !aaa => {
                slot.set_manual_gain(None);
            }
            _ => {}
        }
    }
}

/// Runs frames through the outlet, the socket and the status until the camera ends, and answers
/// commands between frames.
///
/// The camera's pool is the one its first frame came from ([`FrameLease::pool`]): a producer over
/// it publishes each frame's buffer as it is, with the frame's metadata as the opaque part. A
/// camera whose frames are not fd-backed cannot be published without a copy; it says so in the
/// status and publishes nothing. A reader that connects before the first frame is closed (it
/// connects again). The producer, and so every reader's connection, ends with this attempt.
///
/// With a processed stream asked for (`isp`), the camera's ISP thread runs beside this loop for the
/// attempt and is offered each frame (see `isp`); it ends with the attempt.
#[allow(clippy::too_many_arguments)]
fn pump(
    capture: &mut dyn Capture,
    slot: &Slot,
    commands: &Receiver<Command>,
    shared: &Shared,
    outlet: &mut dyn Outlet,
    reports: Option<&Reports>,
    publisher: &mut Publisher,
    switch: &mut Option<Switch>,
) -> Ended {
    // The config was checked at start: a plan that does not parse here is no processed stream.
    let Ok(Some(plan)) = slot.settings.isp_plan() else {
        return pump_frames(
            capture, slot, commands, shared, outlet, reports, publisher, None, switch,
        );
    };
    // Outputs set at run time (`isp`) hold through failures and returns.
    let plan = slot
        .isp_outputs_asked()
        .map_or(plan, |outputs| plan.with_outputs(outputs));
    let (feed, frames) = crate::isp::handoff();
    let clock = &shared.clock;
    let now = move || clock.now();
    let ctx = crate::isp::Context {
        plan,
        slot,
        lemnos_socket: shared.lemnos_socket.clone(),
        isps: reports.map(|r| r.isps.clone()).unwrap_or_default(),
        back_ends: std::sync::Arc::clone(&shared.back_ends),
        #[cfg(feature = "gpu-isp")]
        gpu_context: &shared.gpu_context,
        #[cfg(feature = "gpu-isp")]
        gpu_lease: shared
            .gpu_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
        backoff: shared.backoff,
        now: &now,
        tuning_dirs: &shared.config.tuning_dirs,
        sensor_identity: reports.and_then(|r| r.sensor_identity.clone()),
        sensor_driver: reports.and_then(|r| r.sensor_driver.clone()),
    };
    let ctx = &ctx;
    std::thread::scope(|scope| {
        let isp = std::thread::Builder::new()
            .name(format!("styx-isp:{}", slot.id))
            .spawn_scoped(scope, move || crate::isp::run(ctx, &frames));
        if let Err(e) = &isp {
            slot.isp_down(&format!("isp thread: {e}"), styx_socket::clock_ns());
        }
        let ended = pump_frames(
            capture,
            slot,
            commands,
            shared,
            outlet,
            reports,
            publisher,
            isp.is_ok().then_some(&feed),
            switch,
        );
        // The feed goes first, so the ISP thread ends and gives its raw frames back before the
        // capture stops.
        drop(feed);
        ended
    })
}

#[allow(clippy::too_many_arguments)]
fn pump_frames(
    capture: &mut dyn Capture,
    slot: &Slot,
    commands: &Receiver<Command>,
    shared: &Shared,
    outlet: &mut dyn Outlet,
    reports: Option<&Reports>,
    publisher: &mut Publisher,
    isp: Option<&crate::isp::Feed>,
    switch: &mut Option<Switch>,
) -> Ended {
    slot.started();
    // A switch's new mode has a bound for its first published frame: past it, the attempt ends
    // and the worker goes back to the mode before.
    let started_at = shared.clock.now();
    let bound = switch
        .as_ref()
        .map(|asked| START_BOUND + crate::mode::period(&slot.modes(), &asked.ask));
    let is_native = reports.is_some();
    // Reset per-stream 3A scheduling state and install the new mode's timing & flips BEFORE frame
    // 0 can reach the ISP thread (`isp.offer`), so the controller starts once with the new mode's
    // ranges and no stale requests or old frame numbers leak across a mode switch.
    if slot.settings.aaa == Some(true) {
        slot.aaa
            .begin_stream(capture.sensor_timing(), slot.flips(), is_native);
        // The loop's bound to show it runs starts with the stream.
        slot.aaa_alive(styx_socket::clock_ns());
    }
    // The camera opened (again): its controls are read now, and the count moves.
    let mut controls_generation = capture.controls_generation();
    slot.set_controls_info(capture.controls_info());
    let mut delivered = false;
    let mut silence = crate::silence::Watch::default();
    let mut hold_kept: Option<Duration> = None;
    let reopen_when_silent = slot.settings.reopen_when_silent != Some(false);
    // The newest frame's id, and the manual exposure and gain the 3A loop's capture side posts
    // (see `post_aaa`); room for the loop's lead in frames, so posting allocates nothing.
    let mut last_id: Option<u64> = None;
    let mut manual: Vec<Update> = Vec::with_capacity(16);
    // The phase lock (`phase_lock`): the grid's change count last given to this open's camera
    // (none yet: the grid set before the open is given at its first frame).
    let phase_lock = slot.settings.phase_lock == Some(true);
    let mut phase_given: Option<u64> = None;
    // A producer held over from an earlier attempt belongs to the buffers that attempt had; the
    // first frame of this one ends it and publishes from a new pool.
    let mut replacing = publisher.is_some();
    let mut unpublishable = false;
    let mut window = KeepWindow::default();
    let mut lemnos_counts = (0_u64, 0_u64);
    let mut streaming_clean = false;
    // The 3A loop runs on the ISP thread; its sensor requests are posted here, between frames.
    // Handshakes that arrived on the raw socket during a mode switch before the new mode's first
    // frame created its producer: answered as soon as the producer is made, or closed with `None`
    // if the attempt ends or is unpublishable. Never pushed to in steady state.
    const MAX_PENDING_HANDSHAKES: usize = 32;
    let mut pending_handshakes: Vec<Sender<Option<(u64, HandshakePlan)>>> = Vec::new();
    // Raw readers that came while the camera was closed for want of them wait the same way.
    slot.take_waiting(&mut pending_handshakes);
    let aaa = isp.is_some() && slot.settings.aaa == Some(true);
    // Closed when nobody reads it for this long (`close_unread_after_ms`); since when nobody has.
    let close_unread = shared.config.close_unread(&slot.settings);
    let mut unread_since: Option<Duration> = None;
    let mut reaped_at = Duration::ZERO;
    let mut blob = [0_u8; WIRE_BYTES];
    let ended = loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break Ended::Stopped;
        }
        // The mode each start chose (a native camera restarts inside its session on a fault).
        // The exposure in force, as the native session reports it when it changes.
        if let Some(reports) = reports {
            for mode in reports.modes.try_iter() {
                eprintln!(
                    "styx-service: camera {}: mode {} at {}.{:03} fps ({}): {}",
                    slot.id,
                    mode.mode,
                    mode.achieved_fps_milli / 1000,
                    mode.achieved_fps_milli % 1000,
                    mode.reason.name(),
                    mode.text
                );
                slot.set_mode(mode);
            }
            for exposure in reports.exposures.try_iter() {
                slot.set_exposure(exposure);
            }
        }
        if phase_lock && phase_given != Some(slot.phase_seq()) {
            let (seq, target) = slot.phase_target();
            if let Err(e) = capture.set_phase_target(target) {
                slot.note_error(format!("phase: {e}"));
            }
            phase_given = Some(seq);
        }
        let next = capture.next_frame(FRAME_WAIT);
        if phase_lock {
            slot.set_phase_status(capture.phase_status());
        }
        let counts = (capture.lemnos_skipped(), capture.lemnos_at_limit());
        if counts != lemnos_counts {
            lemnos_counts = counts;
            slot.set_lemnos_counts(counts.0, counts.1);
        }
        match next {
            Ok(Some(lease)) => {
                if !delivered {
                    slot.silence_over();
                }
                delivered = true;
                silence.frame();
                last_id = Some(lease.id());
                if replacing {
                    replacing = false;
                    release(publisher, slot, None);
                    slot.camera_back();
                }
                if publisher.is_none() && !unpublishable {
                    let buffers = lease.pool().buffers();
                    match Producer::with_pool(lease.pool(), HISTORY) {
                        Ok(mut producer) => {
                            // The reserve first: the keep window is clamped to what it leaves.
                            let asked = slot
                                .settings
                                .hardware_reserve
                                .map_or(default_reserve(buffers), |r| (r as usize).min(buffers));
                            let base = reserve_for(buffers, asked, capture.hold());
                            // The ISP's raw frames come out of the pool too: its share is
                            // added to the reserve, or `isp` is refused when it would leave raw
                            // readers too few frames.
                            let with_isp =
                                isp.map(|feed| match crate::isp::hold_for(buffers, base) {
                                    Ok(hold) => {
                                        feed.set_depth(hold.depth);
                                        hold.reserve
                                    }
                                    Err(why) => {
                                        feed.refuse(why);
                                        base
                                    }
                                });
                            let reserve = producer.set_reserve(with_isp.unwrap_or(base));
                            let keep = producer.set_keep(keep_for(buffers, reserve));
                            window = KeepWindow {
                                keep,
                                buffers,
                                hardware_reserve: reserve,
                                reclaimed: 0,
                                reserve_cuts: 0,
                                kept: keep,
                                bound_unmet: 0,
                            };
                            slot.set_keep(window);
                            let generation = next_generation();
                            *publisher = Some(Held {
                                producer,
                                generation,
                            });
                            slot.set_publish(Publish::Publishing);
                            slot.opening.store(false, Ordering::Release);
                            for reply in pending_handshakes.drain(..) {
                                answer_handshake(publisher, reply);
                            }
                        }
                        Err(error) => {
                            unpublishable = true;
                            slot.set_publish(Publish::NotPublishable(error.to_string()));
                            for reply in pending_handshakes.drain(..) {
                                let _ = reply.send(None);
                            }
                        }
                    }
                }
                let meta = lease.meta();
                let summary = FrameSummary {
                    id: lease.id(),
                    timestamp_ns: lease.timestamp_ns(),
                    exposure_us: meta.exposure_us,
                    gain_milli: meta.analogue_gain_milli,
                    controls: meta.controls,
                };
                let achieved_meta_milli = meta.achieved_fps_milli;
                let empty = lease.layouts().iter().all(|plane| plane.len == 0);
                // Wake the ISP thread immediately upon capture before the raw ring publish/status path.
                if let Some(isp) = isp {
                    isp.offer(&lease, slot);
                }
                let mut queued_ns = 0_u64;
                if let Some(held) = publisher.as_mut() {
                    let producer = &mut held.producer;
                    let len = meta.to_bytes(&mut blob);
                    let now_ns = styx_socket::clock_ns();
                    queued_ns = now_ns;
                    Hop::Queued.stamp(&mut blob[..len], now_ns);
                    let dropped = producer.publish_with(lease.share(), &blob[..len]).is_err();
                    producer.reclaim();
                    let readers = producer.reader_count();
                    let reclaimed = producer.reclaimed_count();
                    let reserve_cuts = producer.cut_off_for_reserve_count();
                    let kept = producer.kept_now();
                    let bound_unmet = producer.bound_unmet_count();
                    let mut keep_update = None;
                    window.reclaimed = reclaimed;
                    if window.reserve_cuts != reserve_cuts
                        || window.kept != kept
                        || window.bound_unmet != bound_unmet
                    {
                        if window.reserve_cuts != reserve_cuts
                            && let Some(cut) = producer.last_cut()
                        {
                            slot.cut_reader("raw", cut);
                        }
                        window.reserve_cuts = reserve_cuts;
                        window.kept = kept;
                        window.bound_unmet = bound_unmet;
                        keep_update = Some(window);
                    }
                    slot.record_published(dropped, readers, reclaimed, keep_update);
                }
                if queued_ns == 0 {
                    queued_ns = styx_socket::clock_ns();
                }
                slot.record_frame_at(summary, empty, achieved_meta_milli, capture.rate(), queued_ns);
                outlet.frame(&slot.id, &lease);
                #[cfg(feature = "preview")]
                if isp.is_none()
                    && let Some(preview) = &slot.preview
                {
                    preview.offer_raw(&lease);
                }
                if let Some(asked) = switch.take() {
                    switched(slot, asked, publisher.as_ref().map(|held| held.generation));
                }
            }
            Ok(None) => {
                let expected = reopen_when_silent && capture.expects_frames();
                if let Some(quiet) = silence.waited(shared.clock.now(), expected) {
                    let status = slot.snapshot();
                    let rate = capture.rate().achieved_milli;
                    let bound =
                        silence.bound(rate.or(status.measured_milli).or(status.requested_milli));
                    if quiet > bound {
                        // The first of a run of reopens has the evidence; the others would push
                        // it out of the folder.
                        if delivered || status.failures == 0 {
                            let holders = holders(publisher, isp);
                            let what = format!(
                                "no frame for {} ms (bound {} ms)",
                                quiet.as_millis(),
                                bound.as_millis()
                            );
                            crate::silence::evidence(&what, &status, holders, capture).keep(
                                shared.config.diagnostics_dir.as_deref(),
                                &slot.id,
                                crate::silence::Kind::Silence,
                            );
                        }
                        break Ended::Silent { quiet, delivered };
                    }
                }
            }
            Err(error) => {
                break Ended::Fault {
                    text: describe(&error),
                    delivered,
                };
            }
        }
        if let Some(bound) = bound
            && switch.is_some()
            && shared.clock.now().saturating_sub(started_at) >= bound
        {
            break Ended::Fault {
                text: format!("no frame within {} ms", bound.as_millis()),
                delivered,
            };
        }
        if aaa {
            post_aaa(capture, slot, last_id, &mut manual);
        }
        if let Some(after) = close_unread {
            let now = shared.clock.now();
            // The producer is on the camera's pool: it sees a reader that left only under
            // pressure, unless asked.
            if now.saturating_sub(reaped_at) >= Duration::from_nanos(REAP_EVERY_NS)
                && let Some(held) = publisher.as_mut()
            {
                reaped_at = now;
                let readers = held.producer.reap_closed();
                slot.set_readers(readers);
            }
            if read_now(slot, publisher, &*outlet) || switch.is_some() {
                unread_since = None;
            } else {
                let since = *unread_since.get_or_insert(now);
                if now.saturating_sub(since) >= after {
                    break Ended::Unread;
                }
            }
        }
        if let Some(edge) = capture.take_edge() {
            let hold = match &edge {
                Edge::Held { text, .. } => Some(text.clone()),
                _ => None,
            };
            apply_edge(publisher, slot, edge);
            // Who holds the buffers, once a minute at most: a consumer may hold them often.
            let now = shared.clock.now();
            if let Some(text) = hold
                && hold_kept.is_none_or(|at| now.saturating_sub(at) >= HOLD_KEPT_EVERY)
            {
                hold_kept = Some(now);
                let holders = holders(publisher, isp);
                crate::silence::evidence(&text, &slot.snapshot(), holders, capture).keep(
                    shared.config.diagnostics_dir.as_deref(),
                    &slot.id,
                    crate::silence::Kind::Held,
                );
            }
        }
        // A range that moved (a frame rate changing exposure's ceiling, a restart): read again.
        let generation = capture.controls_generation();
        if generation != controls_generation {
            controls_generation = generation;
            slot.set_controls_info(capture.controls_info());
        }
        match capture.status() {
            Status::Streaming => {
                if !streaming_clean {
                    slot.streaming_clean();
                    streaming_clean = true;
                }
            }
            Status::Retrying {
                reason,
                layout,
                contract,
            } => {
                streaming_clean = false;
                slot.layout_refused(layout);
                slot.set_contract(contract);
                slot.retrying(reason);
            }
            Status::Stopped => {
                break Ended::Fault {
                    text: "the backend reports the camera stopped".to_string(),
                    delivered,
                };
            }
            Status::Failed {
                reason,
                layout,
                contract,
            } => {
                slot.layout_refused(layout);
                slot.set_contract(contract);
                break Ended::Fault {
                    text: reason,
                    delivered,
                };
            }
        }
        // Commands between frames. One that talks to the sensor (a set) ends the turn: the next
        // waits for the next pass, after the next frame is read. A burst of sets is then spread over
        // frames, and never stops the frames for the sum of their calls.
        let mut stop = None;
        let mut sensor_work = false;
        while !sensor_work {
            match commands.try_recv() {
                Ok(Command::Stop) => {
                    stop = Some(Ended::Stopped);
                    break;
                }
                Ok(Command::Start | Command::Wake) => {}
                Ok(Command::Set { updates, reply }) => {
                    sensor_work = true;
                    if !is_native {
                        slot.keep_device_values();
                    }
                    let result = set(capture, &updates);
                    if result.is_ok() {
                        note_applied_controls(slot, &updates, aaa);
                        controls_moved(capture, slot, &mut controls_generation);
                    }
                    let _ = reply.send(result);
                }
                Ok(Command::SetDevice { id, value, reply }) => {
                    sensor_work = true;
                    if !is_native {
                        slot.keep_device_values();
                    }
                    let result = capture.set_device(id, value).map_err(|e| describe(&e));
                    if result.is_ok() {
                        if is_native
                            && id == styx_select::NATIVE_TEST_PATTERN
                            && let Ok(code) = u16::try_from(value)
                        {
                            slot.set_test_pattern(code);
                        }
                        controls_moved(capture, slot, &mut controls_generation);
                    }
                    let _ = reply.send(result);
                }
                Ok(Command::SetDeviceReal { id, value, reply }) => {
                    sensor_work = true;
                    let result = capture.set_device_real(id, value).map_err(|e| describe(&e));
                    if result.is_ok() {
                        controls_moved(capture, slot, &mut controls_generation);
                    }
                    let _ = reply.send(result);
                }
                // The plan is made here, on the producer's thread; it is run elsewhere.
                // During a mode switch before the first frame creates the new producer, hold the
                // handshake briefly so a reader reconnecting on `Reconfigured` is not closed
                // before its offer.
                Ok(Command::Handshake(reply)) => {
                    let opening = switch.is_some() || slot.opening.load(Ordering::Acquire);
                    if publisher.is_none()
                        && !unpublishable
                        && opening
                        && pending_handshakes.len() < MAX_PENDING_HANDSHAKES
                    {
                        pending_handshakes.push(reply);
                    } else {
                        answer_handshake(publisher, reply);
                    }
                }
                // Attached between frames: a table entry and a doorbell, nothing more.
                Ok(Command::Attach(planned, accepted)) => {
                    attach_reader(publisher, planned, accepted, slot);
                }
                Ok(Command::Mode(asked)) => {
                    stop = Some(Ended::Switch(asked));
                    break;
                }
                Ok(Command::Reset(reply)) => {
                    if switch.is_some() || slot.is_changed() {
                        stop = Some(Ended::Reset(reply));
                        break;
                    }
                    let _ = reply.send(());
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    stop = Some(Ended::Stopped);
                    break;
                }
            }
        }
        if let Some(ended) = stop {
            break ended;
        }
    };
    for reply in pending_handshakes.drain(..) {
        let _ = reply.send(None);
    }
    // A stopped camera's producer goes first: its readers see their connection end, and the
    // buffers it held go back before the capture is stopped. A failed one is kept by the caller,
    // stalled, through the backoff.
    if matches!(ended, Ended::Stopped | Ended::Unread) {
        release(publisher, slot, None);
    }
    ended
}

/// The shortest time between two records of a camera held by its consumers.
const HOLD_KEPT_EVERY: Duration = Duration::from_secs(60);

/// Who holds the camera's buffers now, for the record of a silence or a hold: the counts, then
/// each reader of the camera's frames.
fn holders(publisher: &Publisher, isp: Option<&crate::isp::Feed>) -> Vec<String> {
    let isp = isp.map_or(0, crate::isp::Feed::outstanding);
    match publisher {
        Some(held) => {
            let ring = held.producer.stats();
            let mut out = vec![format!(
                "buffers: {} out of the camera's hands ({} kept by the ring, reserve {}), {isp} \
                 with the ISP; {} readers, {} cut off",
                ring.outstanding, ring.kept, ring.reserve, ring.readers, ring.cut_off
            )];
            out.extend(held.producer.readers().into_iter().map(|reader| {
                let name = reader.pid.map_or_else(String::new, |pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default()
                });
                format!(
                    "reader {}: process {} ({}) holds {} buffers{}",
                    reader.slot,
                    reader.pid.unwrap_or(0),
                    name.trim(),
                    reader.holds,
                    if reader.cut_off { ", cut off" } else { "" }
                )
            }));
            out
        }
        None => vec![format!("buffers: not published, {isp} with the ISP")],
    }
}

/// Applies a camera's stall or return to the producer its readers are on. A stall is health: the
/// producer stays attached and its readers are told `Retrying` since the failure, with the camera's
/// own reason. A return ends it: the readers are told the camera runs. A return that lost what it
/// was given restarts the frame sequence: the slot starts counting from its first frame again, so
/// no gap is counted for it.
fn apply_edge(publisher: &mut Publisher, slot: &Slot, edge: Edge) {
    match edge {
        Edge::Stalled { since_ns, text } => {
            // A silence the session names has no time of its own (0): it starts now.
            let since_ns = if since_ns == 0 {
                styx_socket::clock_ns()
            } else {
                since_ns
            };
            if let Some(held) = publisher.as_mut() {
                held.producer.stall(since_ns);
                slot.set_readers(held.producer.stats().readers);
            }
            slot.stalled(since_ns);
            slot.stall_health(&text);
            slot.retrying(text);
        }
        // Held by the consumer: the readers are told so, the state is held and the health
        // degraded, not failed; no failure is counted, nothing is retried or reopened. The return
        // is an `Edge::Resumed`.
        Edge::Held { since_ns, text } => {
            let since_ns = if since_ns == 0 {
                styx_socket::clock_ns()
            } else {
                since_ns
            };
            if let Some(held) = publisher.as_mut() {
                held.producer.hold(since_ns);
                slot.set_readers(held.producer.stats().readers);
            }
            slot.stalled(since_ns);
            slot.held(text);
        }
        Edge::Resumed { carried } => {
            let kept = carried == Carried::Kept;
            if let Some(held) = publisher.as_mut() {
                let carried = if kept {
                    styx_socket::Carried::Kept
                } else {
                    styx_socket::Carried::Lost
                };
                held.producer.resume(carried);
                slot.set_readers(held.producer.stats().readers);
            }
            slot.clear_stall();
            slot.return_health();
            slot.camera_back();
            slot.resumed();
            if !kept {
                slot.discontinuity();
            }
        }
    }
}

/// The 3A loop's side of the capture thread: the sensor's ranges and delays for the loop, and the
/// loop's newest exposure and gain posted for the frame they name (a manual value in place of the
/// loop's from the frame it was set for: see `aaa::Link::take_request`). A request the backend
/// refuses is the loop's reason in the status; the next one is posted as usual.
fn post_aaa(capture: &mut dyn Capture, slot: &Slot, at: Option<u64>, manual: &mut Vec<Update>) {
    if slot.aaa.set_timing(capture.sensor_timing()) {
        slot.controls_changed();
    }
    if let Some(updates) = slot.aaa.take_request()
        && let Err(e) = capture.set_controls(&updates)
    {
        slot.aaa_refused(&describe(&e));
    }
    // A manual exposure or gain, posted for its own frame (and those after it the loop already
    // asked for, from the newest read on), one frame at a time: a request takes each control once.
    if let Some(at) = at {
        slot.aaa.take_manual(manual, at);
        for update in manual.iter() {
            if let Err(e) = capture.set_controls(core::slice::from_ref(update)) {
                slot.aaa_refused(&describe(&e));
            }
        }
    }
}

/// A set was applied: the controls count moves once, with the backend's new report when it has one.
fn controls_moved(capture: &dyn Capture, slot: &Slot, seen: &mut u64) {
    let generation = capture.controls_generation();
    if generation == *seen {
        slot.controls_changed();
    } else {
        *seen = generation;
        slot.set_controls_info(capture.controls_info());
    }
}

fn set(capture: &mut dyn Capture, updates: &[Update]) -> Result<(), String> {
    capture.set_controls(updates).map_err(|e| describe(&e))
}

fn describe(error: &CaptureError) -> String {
    match error {
        CaptureError::Stopped => "the camera stopped".to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "aaa")]
    #[test]
    fn an_older_installed_tuning_can_shadow_the_bundled_exposure_timing() {
        let installed = tempfile::tempdir().unwrap();
        let bundled = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/tuning");
        let file = "ov9782.toml";
        let current = std::fs::read_to_string(bundled.join(file)).unwrap();
        let (older, _) = current.split_once("\n[timing]").expect("bundled timing");
        std::fs::write(installed.path().join(file), older).unwrap();
        let dirs = [installed.path().to_owned(), bundled];
        let selected = crate::isp::find_tuning_for_sensor(&dirs, Some(file), None, None);
        assert!(!selected.is_fallback());
        assert!(selected.tuning.timing.is_none());

        let selected = crate::isp::find_tuning_for_sensor(&dirs[1..], Some(file), None, None);
        let timing = exposure_timing_of(selected.tuning.timing.expect("sensor timing"));
        assert_eq!(timing.shutter, styx_native_controls::Shutter::Global);
        // Increasing the exposure by 2 ms moves its middle 1 ms earlier, independent
        // of the fixed part of the receiver delay.
        assert_eq!(
            timing.offset_ns(7_500_000_000, 9_100_000, 0)
                - timing.offset_ns(5_500_000_000, 9_100_000, 0),
            1_000_000
        );
    }

    /// A camera held by its consumer is held in the status, its health degraded and not failed:
    /// no failure counted, the producer's stall time kept; its return makes
    /// it healthy again. A failure stall, for contrast, says failed and retrying.
    #[test]
    fn a_held_camera_is_degraded_and_named_held_never_failed_and_its_return_clears_it() {
        let (commands, _) = std::sync::mpsc::channel();
        let slot = Slot::new("cam0".to_string(), Default::default(), commands);
        slot.started();
        let mut publisher: Publisher = None;
        let text = "held by the consumer since 7: the consumer holds every buffer of the stream \
                    (4 held): no frame can be made until it gives one back";
        apply_edge(
            &mut publisher,
            &slot,
            Edge::Held {
                since_ns: 7,
                text: text.to_string(),
            },
        );
        let status = slot.snapshot();
        assert_eq!(status.health, Health::Degraded(text.to_string()));
        assert_eq!(status.state, State::Held);
        assert_eq!((status.failures, status.total_failures), (0, 0));
        assert_eq!(status.last_error.as_deref(), Some(text));
        assert_eq!(status.producer_since_ns, Some(7));

        apply_edge(
            &mut publisher,
            &slot,
            Edge::Resumed {
                carried: Carried::Kept,
            },
        );
        let status = slot.snapshot();
        assert_eq!(status.health, Health::Healthy);
        assert_eq!(status.state, State::Streaming);
        assert_eq!(status.producer_since_ns, None);
        assert_eq!(status.discontinuities, 0);

        // A degraded health for another reason is not cleared by a return.
        slot.set_health(Health::Degraded("link not confirmed".to_string()));
        apply_edge(
            &mut publisher,
            &slot,
            Edge::Resumed {
                carried: Carried::Kept,
            },
        );
        assert_eq!(
            slot.snapshot().health,
            Health::Degraded("link not confirmed".to_string())
        );

        apply_edge(
            &mut publisher,
            &slot,
            Edge::Stalled {
                since_ns: 9,
                text: "camera failed, retrying since 9: bus error".to_string(),
            },
        );
        let status = slot.snapshot();
        assert!(matches!(status.health, Health::Failed(_)));
        assert_eq!(status.state, State::Retrying);
    }

    #[test]
    fn a_native_cameras_health_and_reason_are_shown_and_a_degraded_one_is_usable() {
        assert_eq!(native_health(DeviceHealth::Ok, "x"), Health::Healthy);
        assert_eq!(
            native_health(DeviceHealth::Degraded, "link not confirmed"),
            Health::Degraded("link not confirmed".to_string())
        );
        assert_eq!(
            native_health(DeviceHealth::Held, "the consumer holds every buffer"),
            Health::Degraded("held by the consumer: the consumer holds every buffer".to_string())
        );
        assert_eq!(
            native_health(DeviceHealth::Failed, ""),
            Health::Failed("no reason given".to_string())
        );
    }

    #[cfg(feature = "aaa")]
    #[test]
    fn warm_start_resplits_total_exposure_for_shorter_fast_mode() {
        use lemnos_contract_camera_receiver::{BayerOrder, LinkConfig};
        use lemnos_contract_camera_sensor::{GainLaw, GainRange, Rect};

        let make_mode = |width: u32, height: u32, fl_min: u32, line_time_ps: u32| SensorMode {
            link: LinkConfig {
                lanes: 2,
                virtual_channel: 0,
                data_type: 0x2b,
                bit_depth: 10,
                continuous_clock: true,
                width,
                height,
                pixel_rate_hz: 160_000_000,
                link_rate_mbps: 800,
            },
            bayer: BayerOrder::Bggr,
            max_fps_milli: lemnos_contract_camera_sensor::fps_milli_of(line_time_ps, 0, fl_min)
                .unwrap_or(0),
            line_time_ps,
            line_length: 1456,
            frame_length_min: fl_min,
            frame_length_max: 52_000,
            exposure_min: 16,
            exposure_margin: 25,
            exposure_fraction_bits: 4,
            analogue_gain: GainRange {
                min: 0x10,
                max: 0xff,
                unity: 0x10,
                step: 1,
                law: GainLaw::Linear,
            },
            digital_gain: GainRange::default(),
            crop: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            binning_x: 1,
            binning_y: 1,
            black_level: 64,
            drop_frames: 0,
            exposure_delay: 2,
            gain_delay: 2,
            frame_length_delay: 2,
            readout_ps: 0,
            frame_offset_ps: 0,
        };
        // Full mode ~120 fps (~8.3 ms frame) and fast 640x400 mode ~213 fps (~4.7 ms frame).
        let modes = [
            make_mode(1280, 800, 910, 9_100_000),
            make_mode(640, 400, 514, 9_100_000),
        ];
        let warm = styx_aaa::WarmStart {
            total_exposure: 0.008, // 8000 us @ 1.0x in 1280x800
            sensitivity: 1.0,
            exposure: Duration::from_micros(8_000),
            analogue_gain: 1.0,
            ae_locked: true,
            colour_gains: [1.5, 1.0, 1.2],
            colour_temperature: 4500.0,
            awb_converged: true,
            lux: 200.0,
            flicker_detected: None,
        };
        let req = Request {
            width: 640,
            height: 400,
            fps_milli: 0,
            format: None,
            bit_depth: None,
            bayer: None,
        };
        let (exp_us, gain_milli) = split_warm_for_mode(warm, &modes, &req);
        let exp_us = exp_us.expect("exposure");
        let gain_milli = gain_milli.expect("gain");
        assert!(exp_us <= 4_500, "clamped to fast mode frame: {exp_us}");
        assert!(
            gain_milli >= 1_700,
            "gain raised to keep brightness: {gain_milli}"
        );
        let product = (f64::from(exp_us) * 1e-6) * (f64::from(gain_milli) / 1000.0);
        assert!(
            (product - 0.008).abs() / 0.008 < 0.02,
            "total exposure preserved: {product}"
        );
    }
}

#[cfg(test)]
mod keep_tests {
    use super::*;

    #[test]
    fn a_reader_at_its_limit_and_the_driver_each_have_their_share_of_a_v4l2_cameras_buffers() {
        let buffers = V4L2_BUFFERS as usize;
        assert!(buffers - default_reserve(buffers) >= MAX_HELD as usize);
        assert!(default_reserve(buffers) >= MAX_HELD as usize);
    }

    #[test]
    fn the_default_reserve_is_half_the_pool_and_at_least_two() {
        assert_eq!(default_reserve(8), 4);
        assert_eq!(default_reserve(5), 2);
        assert_eq!(default_reserve(2), 2);
        assert_eq!(default_reserve(1), 1);
    }

    #[test]
    fn the_keep_window_is_the_history_or_what_the_camera_does_not_need_and_at_least_one() {
        // 8 buffers, reserve 4: four frames for readers, below the history of 8.
        assert_eq!(keep_for(8, 4), 4);
        // 16 buffers, reserve 4: the history (8) is the limit.
        assert_eq!(keep_for(16, 4), 8);
        // The camera needs all of them: one frame is still kept.
        assert_eq!(keep_for(4, 4), 1);
    }

    #[cfg(feature = "v4l2")]
    mod v4l2_tests {
        use super::*;

        fn make_device(formats: Vec<styx_v4l2::Format>) -> styx_v4l2::Device {
        styx_v4l2::Device {
            path: std::path::PathBuf::from("/dev/video0"),
            card: "USB Camera".into(),
            driver: "uvcvideo".into(),
            bus_info: "usb-0000:00:14.0-1".into(),
            queue: styx_v4l2::Queue::Single,
            input: None,
            formats,
            controls: Vec::new(),
            raw_controls: Vec::new(),
            virtual_node: false,
            errors: Vec::new(),
        }
    }

    fn discrete_size(width: u32, height: u32, fps: &[u32]) -> styx_v4l2::Size {
        styx_v4l2::Size {
            width,
            height,
            intervals: styx_v4l2::Intervals::Discrete(
                fps.iter()
                    .map(|&f| Interval::new(1, f).expect("fps"))
                    .collect(),
            ),
        }
    }

    #[test]
    fn v4l2_auto_mode_prefers_uncompressed_yuyv_at_smooth_fps() {
        let dev = make_device(vec![
            styx_v4l2::Format {
                code: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![
                    discrete_size(1920, 1080, &[5]),
                    discrete_size(640, 480, &[30]),
                ]),
            },
            styx_v4l2::Format {
                code: FourCc::MJPG,
                description: "MJPG".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![discrete_size(1920, 1080, &[30])]),
            },
        ]);
        let chosen = choose_v4l2_mode(&dev, &CameraConfig::default(), "usb:1")
            .expect("ok")
            .expect("mode");
        assert_eq!(
            (chosen.code, chosen.width, chosen.height),
            (FourCc::YUYV, 640, 480)
        );
        assert_eq!(chosen.interval, Interval::new(1, 30));
    }

    #[test]
    fn v4l2_auto_mode_prefers_wide_yuyv_stereo_when_usable_else_wide_mjpg() {
        // Case A: YUYV has a usable wide stereo mode -> prefers uncompressed YUYV wide mode.
        let dev_yuyv_wide = make_device(vec![
            styx_v4l2::Format {
                code: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![
                    discrete_size(640, 480, &[30]),
                    discrete_size(1280, 480, &[30]),
                ]),
            },
            styx_v4l2::Format {
                code: FourCc::MJPG,
                description: "MJPG".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![
                    discrete_size(2560, 720, &[60]),
                    discrete_size(1280, 480, &[60]),
                ]),
            },
        ]);
        let chosen = choose_v4l2_mode(&dev_yuyv_wide, &CameraConfig::default(), "usb:1")
            .expect("ok")
            .expect("mode");
        assert_eq!(
            (chosen.code, chosen.width, chosen.height),
            (FourCc::YUYV, 1280, 480)
        );

        // Case B: YUYV only has narrow 640x480 or 5fps wide; MJPG has 2560x720@60 -> picks MJPG.
        let dev_mjpg_wide = make_device(vec![
            styx_v4l2::Format {
                code: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![
                    discrete_size(640, 480, &[30]),
                    discrete_size(2560, 720, &[5]),
                ]),
            },
            styx_v4l2::Format {
                code: FourCc::MJPG,
                description: "MJPG".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![
                    discrete_size(1280, 480, &[60]),
                    discrete_size(2560, 720, &[60]),
                ]),
            },
        ]);
        let chosen = choose_v4l2_mode(&dev_mjpg_wide, &CameraConfig::default(), "usb:1")
            .expect("ok")
            .expect("mode");
        assert_eq!(
            (chosen.code, chosen.width, chosen.height),
            (FourCc::MJPG, 2560, 720)
        );
        assert_eq!(chosen.interval, Interval::new(1, 60));
    }

    #[test]
    fn v4l2_auto_mode_honors_partial_config_overrides() {
        let dev = make_device(vec![
            styx_v4l2::Format {
                code: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![discrete_size(1280, 480, &[30])]),
            },
            styx_v4l2::Format {
                code: FourCc::MJPG,
                description: "MJPG".into(),
                sizes: styx_v4l2::Sizes::Discrete(vec![discrete_size(2560, 720, &[60])]),
            },
        ]);
        let cfg = CameraConfig {
            format: Some("MJPG".into()),
            ..CameraConfig::default()
        };
        let chosen = choose_v4l2_mode(&dev, &cfg, "usb:1")
            .expect("ok")
            .expect("mode");
        assert_eq!(
            (chosen.code, chosen.width, chosen.height),
            (FourCc::MJPG, 2560, 720)
        );
    }
    }
}
