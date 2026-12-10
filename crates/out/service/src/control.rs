//! The control socket: a line protocol for the camera list, the controls, and the start and stop
//! of a camera by hand.
//!
//! One request per line, at most [`MAX_LINE`] bytes, and at most [`MAX_TOKENS`] words. Each request
//! gets its answer lines, the last one `ok` or `err <why>`. Requests are untrusted: every length
//! is checked before it is used, and nothing in here panics on input.
//!
//! | Request | Answer |
//! |---|---|
//! | `claim <id> <uid> <name>` | `ok`. From root only: until the connection ends, only the account `<uid>` may change the camera (see `claims`); the camera's `list` line says `claimed_by=<name>`. A claim on the camera before it gives way. The connection may stay idle and does not count to [`MAX_CONNECTIONS`] |
//! | `unclaim <id>` | `ok`. From root only: ends the claim on the camera, whoever made it |
//! | `version` | `version styx-ipc=<major>.<minor> styx=<crate version>`, then `ok`. `styx-ipc` is the version of the service's inter-process surface (this protocol, the frame sockets, their state pages): from the first release a minor only adds and a major may break; until then it stays 2.0 (`styx_socket::IPC_VERSION`) |
//! | `list` | one `control socket=.. mode=.. group=.. gid=.. ipc=..` line for the control socket (its effective mode and group, see `access`; `ipc` is `styx-ipc`, as `version` says), then one `camera <id> state=.. owner=.. starts=.. failures=.. total_failures=.. recoveries=.. frames=.. skipped=.. last_id=.. next_delay_ms=.. socket=.. publish=.. readers=.. published=.. publish_dropped=.. health=.. requested=.. achieved=.. achieved_meta=.. measured=.. rate_clamped=.. keep=.. kept=.. buffers=.. reserve=.. reclaimed=.. reserve_cuts=.. rate_reason=.. mode=.. format=.. bits=.. mode_reason=.. mode_text=.. mode_asked=.. switches=.. last_recovery=.. empty_frames=.. exposure_requested=.. exposure_applied=.. exposure_clamp=.. lemnos_skipped=.. lemnos_at_limit=.. producer=.. layout_refused=.. fault=.. bound_unmet=.. discontinuities=.. contract_mismatch=.. controls_seq=.. claimed_by=.. isp=.. isp_asked=.. isp_form=.. isp_refused=.. isp_skipped=.. isp_start_skipped=.. isp_made=<made>/<asked> isp_short=.. isp_fallback=.. isp_left_out=.. isp_switches=<to_soft>/<to_pisp> isp_published=a/b isp_dropped=a/b isp_readers=a/b isp_buffers=a/b isp_reserve=a/b isp_reserve_cuts=a/b isp0_socket=.. isp1_socket=.. isp_out0=.. isp_out1=.. isp_out_asked=.. isp_changes=.. isp_3a=.. ae_state=.. wb_gains=<r>/<b> colour_temperature=.. awb_outside=<r/g>/<b/g> aaa_stats=<every>/<rows> flicker=.. gain_requested=.. gain_applied=.. gain_clamp=.. aaa_tuning=.. aaa_reason=.. preview=<topic> preview_sent=.. preview_idle=.. preview_too_big=.. preview_failed=.. preview_viewers=.. preview_encode_us=<mean> preview_bytes_per_sec=.. preview_avg_frame_bytes=.. preview_achieved_fps=.. preview_reason=.. isp_reason_at=.. isp_reason=.. last_error=..` line per camera, then one `copy copies=.. bytes=.. [bytes_read=..] site=..` line per copy site (the service's process; `bytes` is what was written, `bytes_read` is given where the copy changes the form; `site` is free text, last), then `ok` |
//! | `controls <id>` | `seq <n>` (the camera's `controls_seq`), one `control <name> unit=.. range=.. step=.. default=.. effective=.. auto=.. access=.. [asked=..] value=..` line per standard control the camera has (`value` is the one in force; `asked` is the one last set, given when the two differ: the camera takes the nearest it can, and a set takes a few frames to land), one `device <id> kind=.. access=.. min=.. max=.. step=.. default=.. effective=.. value=.. standard=.. entries=.. name=..` line per device control (`name` is free text, last), each followed by its menu's `entry <id> <value> [<label>]` lines, then `ok` |
//! | `getd <id> <device-id>` | that device control's `device` line and its `entry` lines, then `ok` |
//! | `setd <id> <device-id> <value>` | `ok` once the backend took the value (the device's own units) |
//! | `frame <id>` | `frame id=.. timestamp_ns=.. exposure_us=.. gain_milli=.. format=..` for the last frame (`format` is the mode's, `-` before one is known), then `ok` (`err` before any frame) |
//! | `set <id> <control> <value> <frame>` | `ok` once the backend took the update; a value inside the control's `range` and outside its `effective` (what the mode allows now) is applied at the nearest bound, and an `applied <control>=<value> asked=<value> clamp=<ceiling\|floor> effective=<lo>..<hi>` line comes before the `ok`. A 3A loop control while the loop asked for is not running is refused with the reason. `<value>` is a number, `auto`, `on` or `off`. The update applies from `<frame>`. With `aaa`, `<control>` may also be one of the 3A loop's (`ae`, `ev`, `ae_exposure_max_us`, `ae_gain_max`, `awb`, `red_gain`, `blue_gain`, `colour_temperature`, `flicker`, `brightness`: from the next frame the loop processes); `exposure` and `gain` with a number are manual from `<frame>`, and `auto` gives them back to the loop. `<frame>` 0 (what a caller with no frame sends: the Orion bridge's ask without one), or a frame already read, is from the newest frame read on: the first frame the sensor can still take; a manual exposure or gain under the loop goes out once, for the frames from the newest read to the newest the loop asked for, at most 6, never one per frame since 0 |
//! | `set <id> rotation <0\|90\|180\|270> 0` | the processed pictures turned clockwise (`isp <id> rotation=..`; the processed sockets end as reconfigured), then `ok` |
//! | `set <id> colour <colour\|mono> 0` | the processed pictures in colour or in luma only (the ISP's colour matrix; no copy, no reconnect), then `ok` |
//! | `start <id>` / `stop <id>` | `ok`. Starts or stops the camera by hand |
//! | `modes <id>` | one `mode <i> <W>x<H> max_fps=.. bits=.. format=..[ current]` line per sensor mode (`max_fps` is its shortest frame's rate), then `ok`. A native camera lists them once it has opened. A V4L2 camera lists its node's formats and sizes once it has opened: a `mode` line per listed size (`max_fps` is the shortest interval's rate) and a `range <i> <minW>x<minH> <maxW>x<maxH> step=<sw>x<sh> max_fps=.. bits=.. format=..[ current]` line per stepwise or continuous range (`max_fps` at its smallest size); `-` is a value the driver or the format does not give (no interval, a compressed format's bits). A recording and libcamera answer `err` |
//! | `mode <id> <W>x<H>[@fps] [format]` | a run-time mode switch (see `mode`): `switched mode=.. size=.. fps=.. format=.. generation=.. aaa=<seeded\|cold\|off>` once the new mode's first frame is published, then `ok`; on a camera not streaming, `pending size=.. fps=.. format=..` then `ok` (its next start takes it). Refused (`err`, nothing changes) for a size, format or rate no listed mode has, for a recording, and while a switch is in progress (`is switching`); a mode that does not start answers `err mode .. did not start: <why>; back on <mode before>` and the camera streams on in the mode before |
//! | `isp <id> [format=<fourcc>] [size=<W>x<H>\|raw] [second=<fourcc>:<W>x<H>\|off] [rotation=<0\|90\|180\|270>]` | a run-time change of the processed outputs (see `isp`): keys left out stay as they are. `isp-changed output0=.. output1=.. generation=<g0>[,<g1>] aaa=<kept\|off>` once the new outputs run, then `ok`; `unchanged ..` then `ok` when nothing differs; on a camera whose processed stream is not running, `pending output0=.. output1=..` then `ok` (its next start takes them). Only the processed sockets end (`Reconfigured`); the raw socket and 3A carry on. Refused (`err`, nothing changes) on a camera with no processed stream, for a second output larger than the first, for outputs the ISP in force cannot make (`err isp: <why>; nothing changed (<outputs in force>)`), and while a switch is in progress (`is switching`). Outputs that pass the check but do not start answer `err isp .. did not start: <why>; back on <outputs before>`. The change lasts until the service restarts; the config file is not rewritten |
//!
//! `mode_asked` is the mode asked at run time (`-` for the config's) and `switches` the switches
//! that started their new mode. `isp_out0` and `isp_out1` are the processed outputs in force
//! (`<fourcc>:<W>x<H>`, `<fourcc>:raw` for the sensor's size, `off`; `-` before the processed
//! stream first opens), `isp_out_asked` whether they were asked at run time with `isp`, and
//! `isp_changes` the run-time output changes that took effect. `mode` is the sensor mode's index (`-` when none), `format` its frame format, `bits` its bit
//! depth, `mode_reason` one word (`exact`, `rate_clamped_to_ceiling`, `rate_clamped_to_floor`,
//! `depth_lowered_for_rate`) and `mode_text` the reason in a sentence. `exposure_requested` and
//! `exposure_applied` are the exposure asked for and the exposure the sensor reports in force, in
//! microseconds (`unknown` until it reports, or when it reports none); `exposure_clamp` is the
//! sensor's clamp in a sentence when it moved the exposure to the nearest one it takes (`-` when it
//! did not); `gain_requested`, `gain_applied` and `gain_clamp` say the same of the analogue gain,
//! in thousandths. `isp_3a` is what the 3A loop moves (`ae,awb`, `ae`, `awb`, `manual`; `none`
//! without it, `-` without a processed stream); `ae_state` is `converging` or `settled` (`-` when
//! AE does not run), `wb_gains` the white balance's red and blue gains over green in thousandths,
//! `colour_temperature` its estimate in kelvin, `awb_outside` the zones' mean R/G and B/G in
//! thousandths while the scene is outside the tuning's colour range (AWB then takes the curve's
//! nearest point instead of the prior's choice; `-` while inside), `aaa_stats` how the loop's
//! statistics are sampled (on one frame in `<every>`, one quad row in `<rows>`; the loop steps on
//! those frames), `flicker` the avoidance (`off`, `50`, `60`,
//! `auto`), `aaa_tuning` the tuning the loop runs and `aaa_reason` why it does not run (`-`).
//! `last_error` and the other free text come last on their line; `mode_text`, `exposure_clamp`,
//! `gain_clamp`, `aaa_tuning`, `aaa_reason` and `rate_reason` are one word (spaces are `_`).
//!
//! Controls are the camera's own (`styx_select::ControlsInfo`), never a generic table:
//!
//! - A `control` line is a standard control the camera has, in its documented styx-controls unit
//!   (`unit=`: exposure `us`, gain `milli`, white balance `K`, frame rate `mHz`, ...) whatever unit the
//!   device uses: a backend converts (V4L2's exposure in 100 us steps is shown in microseconds). A
//!   standard control the camera does not have has no line. `range` is `<min>..<max>`, `flag` or
//!   `rect`; `effective` is the range it takes now (exposure under the frame length in force). What
//!   the backend cannot say is `unknown`: no range is made up. `value` is the last frame's (`-`
//!   before a frame).
//! - A `device` line is one control the camera has, in the device's own units, by the backend's own
//!   id (`0x` hex): a V4L2 `V4L2_CID_*`, a libcamera control id, or for a native sensor
//!   `styx_select::NATIVE_TEST_PATTERN`. The id is stable for a camera and per backend;
//!   `standard=<name>` (or `-`) names the standard control it is, the portable handle. Setting either
//!   moves the same value. `kind` is `integer`, `integer64`, `boolean`, `menu`, `bitmask`, `button`,
//!   `float`, `rect` or `other`; `entries` is the count of `entry` lines that follow. An entry without
//!   a label is numbered only (the device names none).
//! - A `float` line's `min`, `max`, `default`, `effective` and `value` are reals, written as the
//!   shortest text that reads back as the same `f32` and always with a `.` or an exponent (`-1.0`,
//!   `0.5`, `1e-7`). They are `f32` as the camera gives them (libcamera): no more precision is
//!   claimed. A bound the camera gives as infinity or NaN is `unknown`. A `rect` line's are
//!   rectangles, `x,y,WxH` (`0,0,4056x3040`). Every other kind's are integers.
//! - `access` is `read_write`, `read_only`, `inactive`, `grabbed` or `disabled`. A set of a
//!   read-only, grabbed or disabled control is refused with that word; an inactive one is shown
//!   greyed and still taken.
//! - `setd` on a `float` control takes a real in the same form; a value without a `.` or an exponent
//!   (an integer), NaN or an infinity is `err the value is the wrong kind for this control`, so an
//!   integer is never taken for a real by accident. A `rect` control is not set by id (crop has its
//!   standard control).
//! - `set` and `setd` check only what the camera says: a value outside its range (`min..max`) is
//!   `err OutOfRange { min: .., max: .., value: .. }` with the camera's numbers, off its step
//!   `err NotStep { .. }`, a menu value with no entry `err NoEntry { .. }`. A value inside the range
//!   but past the effective one is taken: the camera clamps it and the status says why (for exposure,
//!   `exposure_clamp`). A bound the camera does not give is not checked here: the backend clamps, and
//!   the next `controls` shows what it applied.
//! - `controls_seq=` on the camera's `list` line moves on every change: one move for each value any
//!   client sets (by either name), a range that moved, the camera opened again.

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::time::Duration;

use lemnos_linux_sys::poll::{POLLIN, poll_one};
use lemnos_linux_sys::unix::peer_cred;

use styx_controls::{Control, ControlValue, DeviceKind, Rect, Update};
use styx_lemnos::{LayoutRefusal, SharedLayout};
use styx_select::{
    Access, DeviceInfo, MenuEntry, Real, RealValues, RectValues, Refusal, Span, StandardInfo,
    parse_real, real_text,
};

use crate::claims::{Caller, Change};
use crate::service::Shared;
use crate::slot::{CameraStatus, Command, Slot};

/// The longest request line, in bytes, newline excluded.
pub const MAX_LINE: usize = 256;
/// The most words in a request.
pub const MAX_TOKENS: usize = 8;
/// The longest camera id a request may name.
pub const MAX_ID: usize = 128;
/// How long a connection may sit idle (a test may shorten it: `Service::set_control_idle`), and
/// how long a camera may take to answer a `set`.
pub(crate) const IDLE: Duration = Duration::from_secs(2);
const ANSWER: Duration = Duration::from_secs(2);

/// The controls of `set` that are the preview's.
pub(crate) const PREVIEW_CONTROLS: [&str; 3] =
    ["preview_fps_milli", "preview_max_width", "preview_quality"];

/// How often a connection kept for its claim is checked for a reason to end.
const KEPT: Duration = Duration::from_millis(500);

/// Numbers the connections.
static CONNECTIONS: AtomicU64 = AtomicU64::new(1);

/// Connections served at once. One more is answered `err` and closed.
pub const MAX_CONNECTIONS: usize = 8;
/// How long a `mode` request waits for the camera's answer: the new mode's start, or its return
/// to the mode before (the worker bounds the start, `mode::START_BOUND` plus the mode's frame
/// period, after the camera opens).
pub const SWITCH_ANSWER: Duration = Duration::from_secs(20);

struct ControlQueue {
    streams: VecDeque<UnixStream>,
    idle: usize,
    workers: usize,
}

/// Bounded pool of persistent control-socket worker threads: reuses warm threads across
/// short-lived `list`/control connections (eliminating OS thread spawn/teardown churn on periodic
/// polling) while still allowing up to [`MAX_CONNECTIONS`] concurrent connections.
struct ControlPool {
    queue: Mutex<ControlQueue>,
    wake: Condvar,
    open: AtomicUsize,
}

impl ControlPool {
    fn new() -> Self {
        Self {
            queue: Mutex::new(ControlQueue {
                streams: VecDeque::with_capacity(MAX_CONNECTIONS),
                idle: 0,
                workers: 0,
            }),
            wake: Condvar::new(),
            open: AtomicUsize::new(0),
        }
    }

    fn dispatch(self: &Arc<Self>, mut stream: UnixStream, shared: &Arc<Shared>) {
        if self.open.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
            self.open.fetch_sub(1, Ordering::AcqRel);
            let _ = writeln!(
                stream,
                "err the control socket is busy: at most {MAX_CONNECTIONS} connections"
            );
            return;
        }
        let spawn = {
            let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            q.streams.push_back(stream);
            if q.streams.len() > q.idle && q.workers < MAX_CONNECTIONS {
                q.workers += 1;
                true
            } else {
                false
            }
        };
        if spawn {
            let pool = Arc::clone(self);
            let shared = Arc::clone(shared);
            let spawned = std::thread::Builder::new()
                .name("styx-control".to_string())
                .spawn(move || pool.worker_loop(&shared));
            if spawned.is_err() {
                let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                q.workers -= 1;
                if q.workers == 0 && q.streams.pop_back().is_some() {
                    self.open.fetch_sub(1, Ordering::AcqRel);
                }
                return;
            }
        }
        self.wake.notify_one();
    }

    fn worker_loop(&self, shared: &Arc<Shared>) {
        let mut scratch = ConnScratch::new();
        let mut q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            while let Some(stream) = q.streams.pop_front() {
                drop(q);
                serve_connection(stream, shared, &mut scratch);
                self.open.fetch_sub(1, Ordering::AcqRel);
                q = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            }
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            q.idle += 1;
            let (guard, _) = self
                .wake
                .wait_timeout(q, Duration::from_millis(50))
                .unwrap_or_else(PoisonError::into_inner);
            q = guard;
            q.idle -= 1;
        }
        q.workers -= 1;
    }
}

/// Reusable per-worker I/O buffers: eliminates per-connection `BufReader`/`BufWriter` heap
/// allocations and `UnixStream::try_clone` (`dup` + `close`) syscalls on periodic `list` polling.
pub(crate) struct ConnScratch {
    read_buf: [u8; 512],
    line: Vec<u8>,
    write_buf: String,
}

impl ConnScratch {
    pub(crate) fn new() -> Self {
        Self {
            read_buf: [0u8; 512],
            line: Vec::with_capacity(MAX_LINE + 1),
            write_buf: String::with_capacity(4096),
        }
    }
}

/// Accepts connections until shutdown using `poll` (sub-10 us wakeup, no 20 ms sleep jitter),
/// dispatching to a warm worker pool of at most [`MAX_CONNECTIONS`] threads: a `mode` switch waits
/// for its new mode's first frame while other requests are answered in parallel.
pub(crate) fn serve(listener: &UnixListener, shared: &Arc<Shared>) {
    let pool = Arc::new(ControlPool::new());
    while !shared.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _)) => pool.dispatch(stream, shared),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                let _ = poll_one(listener.as_fd(), POLLIN, Some(Duration::from_millis(50)));
            }
            Err(_) => {
                let _ = poll_one(listener.as_fd(), POLLIN, Some(Duration::from_millis(20)));
            }
        }
    }
    pool.wake.notify_all();
}

/// Serves one connection of the pool's. One that claims a camera goes on on a thread of its own:
/// it lasts as long as its claim, and the pool's threads are for the short ones.
fn serve_connection(stream: UnixStream, shared: &Arc<Shared>, scratch: &mut ConnScratch) {
    let uid = peer_cred(stream.as_fd()).map_or(crate::claims::NOBODY, |cred| cred.uid);
    serve_as(uid, stream, shared, scratch);
}

/// [`serve_connection`] of the account `uid`.
pub(crate) fn serve_as(
    uid: u32,
    stream: UnixStream,
    shared: &Arc<Shared>,
    scratch: &mut ConnScratch,
) {
    let caller = Caller {
        uid,
        connection: CONNECTIONS.fetch_add(1, Ordering::Relaxed),
    };
    let Ok(Some(stream)) = connection(stream, shared, scratch, caller, false) else {
        release_claims(shared, caller);
        return;
    };
    let kept = Arc::clone(shared);
    let spawned = std::thread::Builder::new()
        .name("styx-claim".to_string())
        .spawn(move || {
            let _ = connection(stream, &kept, &mut ConnScratch::new(), caller, true);
            release_claims(&kept, caller);
        });
    if spawned.is_err() {
        release_claims(shared, caller);
    }
}

/// Ends the claims `caller`'s connection made.
fn release_claims(shared: &Shared, caller: Caller) {
    for slot in slots(shared).values() {
        slot.release_claim(caller.connection);
    }
}

fn holds_a_claim(shared: &Shared, caller: Caller) -> bool {
    slots(shared)
        .values()
        .any(|slot| slot.claimed_on(caller.connection))
}

fn slots(
    shared: &Shared,
) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<String, Arc<Slot>>> {
    shared.slots.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Answers `stream`'s requests until it ends (`None`). One that has claimed a camera is given back
/// for a thread of its own, unless it is on it (`kept`).
fn connection(
    mut stream: UnixStream,
    shared: &Arc<Shared>,
    scratch: &mut ConnScratch,
    caller: Caller,
    kept: bool,
) -> io::Result<Option<UnixStream>> {
    stream.set_nonblocking(false)?;
    let idle = Duration::from_millis(shared.control_idle_ms.load(Ordering::Relaxed));
    stream.set_read_timeout(Some(if kept { KEPT.min(idle) } else { idle }))?;
    stream.set_write_timeout(Some(idle))?;
    let mut claims = false;
    let mut pos = 0usize;
    let mut len = 0usize;
    loop {
        scratch.line.clear();
        let limit = MAX_LINE + 1;
        while scratch.line.len() < limit {
            if pos < len {
                let avail = &scratch.read_buf[pos..len];
                let take = (limit - scratch.line.len()).min(avail.len());
                if let Some(nl) = avail[..take].iter().position(|&b| b == b'\n') {
                    scratch.line.extend_from_slice(&avail[..=nl]);
                    pos += nl + 1;
                    break;
                }
                scratch.line.extend_from_slice(&avail[..take]);
                pos += take;
            } else {
                pos = 0;
                len = 0;
                if claims && !kept && scratch.line.is_empty() && holds_a_claim(shared, caller) {
                    return Ok(Some(stream));
                }
                loop {
                    match stream.read(&mut scratch.read_buf) {
                        Ok(0) => {
                            if scratch.line.is_empty() {
                                return Ok(None);
                            }
                            break;
                        }
                        Ok(n) => {
                            len = n;
                            break;
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        // Idle, which a connection that still holds a claim may be.
                        Err(e)
                            if kept
                                && matches!(
                                    e.kind(),
                                    ErrorKind::WouldBlock | ErrorKind::TimedOut
                                )
                                && !shared.shutdown.load(Ordering::Acquire)
                                && holds_a_claim(shared, caller) => {}
                        Err(e) => return Err(e),
                    }
                }
                if len == 0 {
                    break;
                }
            }
        }
        if scratch.line.last() != Some(&b'\n') {
            // Either the line is too long or the peer stopped mid-line. Answer, signal EOF on our
            // write half, and briefly drain any remaining bytes of the peer's in-flight write
            // (e.g. a split `writeln!` trailing `\n`) so the peer receives our `err` reply cleanly
            // instead of hitting `EPIPE` before reading it.
            scratch.write_buf.clear();
            let _ = writeln!(
                scratch.write_buf,
                "err request is longer than {MAX_LINE} bytes"
            );
            stream.write_all(scratch.write_buf.as_bytes())?;
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
            let mut drained = 0usize;
            while drained < 4096 {
                match stream.read(&mut scratch.read_buf) {
                    Ok(0) => break,
                    Ok(n) => drained += n,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            return Ok(None);
        }
        scratch.line.pop();
        scratch.write_buf.clear();
        match std::str::from_utf8(&scratch.line) {
            Ok(text) if is_list_request(text) => {
                write_list(shared, &mut scratch.write_buf);
            }
            Ok(text) => {
                claims |= text.split_ascii_whitespace().next() == Some("claim");
                for answer in dispatch(text, shared, caller) {
                    scratch.write_buf.push_str(&answer);
                    scratch.write_buf.push('\n');
                }
            }
            Err(_) => {
                scratch.write_buf.push_str("err request is not UTF-8\n");
            }
        }
        stream.write_all(scratch.write_buf.as_bytes())?;
    }
}

fn is_list_request(line: &str) -> bool {
    if line.len() > MAX_LINE {
        return false;
    }
    let mut words = line.split_ascii_whitespace();
    words.next() == Some("list") && words.next().is_none()
}

fn write_list(shared: &Arc<Shared>, out: &mut String) {
    write_control_line(out, shared);
    out.push('\n');
    {
        let slots = shared
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for slot in slots.values() {
            write_camera_line(out, &slot.snapshot());
            out.push('\n');
        }
    }
    write_copy_lines(out);
    out.push_str("ok\n");
}

/// Answers one request line.
pub(crate) fn dispatch(line: &str, shared: &Arc<Shared>, caller: Caller) -> Vec<String> {
    if line.len() > MAX_LINE {
        return vec![format!("err request is longer than {MAX_LINE} bytes")];
    }
    let mut words = [""; MAX_TOKENS];
    let mut count = 0usize;
    for word in line.split_ascii_whitespace() {
        if count == MAX_TOKENS {
            return vec![format!("err at most {MAX_TOKENS} words")];
        }
        words[count] = word;
        count += 1;
    }
    let Some((&verb, args)) = words[..count].split_first() else {
        return vec!["err empty request".to_string()];
    };
    if let Some((change, id)) = Change::of(verb, args)
        && let Err(why) = {
            let slot = slots(shared).get(id).cloned();
            let claim = slot.as_ref().and_then(|slot| slot.claim());
            crate::claims::may(
                shared.control_users.as_deref(),
                claim.as_ref(),
                caller.uid,
                change,
            )
            .map_err(|why| match claim {
                Some(_) if change == Change::Camera => format!("camera {} is {why}", clip(id)),
                _ => why,
            })
        }
    {
        return vec![format!("err {why}")];
    }
    match (verb, args) {
        ("claim", [id, uid, name]) => match crate::claims::asked(caller, uid, name) {
            Ok(claim) => with_slot(shared, id, |slot| {
                slot.set_claim(Some(claim));
                vec!["ok".to_string()]
            }),
            Err(why) => vec![format!("err {why}")],
        },
        ("unclaim", [id]) => match crate::claims::root(caller) {
            Ok(()) => with_slot(shared, id, |slot| {
                slot.set_claim(None);
                vec!["ok".to_string()]
            }),
            Err(why) => vec![format!("err {why}")],
        },
        ("list", []) => {
            let mut out = vec![control_line(shared)];
            out.extend(
                shared
                    .slots
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .values()
                    .map(|slot| camera_line(&slot.snapshot())),
            );
            out.extend(copy_lines());
            out.push("ok".to_string());
            out
        }
        ("controls", [id]) => with_slot(shared, id, controls),
        ("getd", [id, device]) => {
            let Some(device) = parse_device_id(device) else {
                return vec!["err a device control id is a number (0x for hex)".to_string()];
            };
            with_slot(shared, id, |slot| {
                let (info, _) = slot.controls_info();
                match info.device(device) {
                    Some(control) => {
                        let mut out = device_lines(control, &slot.test_pattern_labels());
                        out.push("ok".to_string());
                        out
                    }
                    None => vec![format!("err the camera has no device control {device:#x}")],
                }
            })
        }
        ("setd", [id, device, value]) => {
            let Some(device) = parse_device_id(device) else {
                return vec!["err a device control id is a number (0x for hex)".to_string()];
            };
            with_slot(shared, id, |slot| {
                let (info, _) = slot.controls_info();
                let Some(control) = info.device(device) else {
                    return vec![format!("err the camera has no device control {device:#x}")];
                };
                match device_set(control, value) {
                    Ok(DeviceSet::Integer(value)) => ask_worker(slot, |reply| Command::SetDevice {
                        id: device,
                        value,
                        reply,
                    }),
                    Ok(DeviceSet::Real(value)) => {
                        ask_worker(slot, |reply| Command::SetDeviceReal {
                            id: device,
                            value,
                            reply,
                        })
                    }
                    Err(why) => vec![format!("err {why}")],
                }
            })
        }
        ("frame", [id]) => with_slot(shared, id, frame),
        ("modes", [id]) => with_slot(shared, id, modes),
        ("isp", [id, keys @ ..]) if !keys.is_empty() => {
            with_slot(shared, id, |slot| change_isp(slot, keys))
        }
        ("set_preview", [id, keys @ ..]) => {
            with_slot(shared, id, |slot| change_preview(slot, keys))
        }
        ("mode", [id, size]) => with_slot(shared, id, |slot| switch_mode(slot, size, None)),
        ("mode", [id, size, format]) => {
            with_slot(shared, id, |slot| switch_mode(slot, size, Some(format)))
        }
        ("start", [id]) => with_slot(shared, id, |slot| {
            slot.wake.store(true, Ordering::Release);
            let _ = slot.commands.send(Command::Start);
            vec!["ok".to_string()]
        }),
        ("stop", [id]) => with_slot(shared, id, |slot| {
            slot.wake.store(true, Ordering::Release);
            let _ = slot.commands.send(Command::Stop);
            vec!["ok".to_string()]
        }),
        ("set", [id, control, value, frame]) => {
            let Some(frame) = frame.parse::<u64>().ok() else {
                return vec!["err the frame must be a number".to_string()];
            };
            if PREVIEW_CONTROLS.contains(control) {
                return with_slot(shared, id, |slot| set_preview_control(slot, control, value));
            }
            if *control == "rotation" {
                return with_slot(shared, id, |slot| set_rotation(slot, value));
            }
            if *control == "colour" {
                return with_slot(shared, id, |slot| set_colour(slot, value));
            }
            let standard = control_named(control);
            if crate::aaa::NAMES.contains(control) && standard.is_none() {
                return with_slot(shared, id, |slot| set_aaa(slot, control, value));
            }
            if crate::aaa::NAMES.contains(control) {
                return with_slot(shared, id, |slot| {
                    if slot.settings.aaa == Some(true) {
                        return set_aaa(slot, control, value);
                    }
                    set_standard(slot, standard.expect("checked"), value, frame)
                });
            }
            let Some(control) = standard else {
                return vec![format!("err no control named {}", clip(control))];
            };
            with_slot(shared, id, |slot| set_standard(slot, control, value, frame))
        }
        ("version", []) => vec![
            format!(
                "version styx-ipc={} styx={}",
                styx_socket::IPC_VERSION,
                env!("CARGO_PKG_VERSION")
            ),
            "ok".to_string(),
        ],
        ("help", []) => vec![
            "version | list | controls <id> | frame <id> | set <id> <control> <value> <frame> | getd <id> <device-id> | setd <id> <device-id> <value> | isp <id> ... | set_preview <id> [fps_milli=N] [max_width=N] [quality=N] | start <id> | stop <id> | claim <id> <uid> <name> | unclaim <id>; with aaa, set also takes ae, ev, ae_exposure_max_us, ae_gain_max, exposure_mode, metering_mode, constraint_mode, awb, awb_mode, red_gain, blue_gain, colour_temperature, flicker, brightness, contrast, saturation, sharpness; with preview, set also takes preview_fps_milli, preview_max_width, preview_quality"
                .to_string(),
            "ok".to_string(),
        ],
        _ => vec![format!("err unknown request {}", clip(verb))],
    }
}

fn with_slot(shared: &Arc<Shared>, id: &str, f: impl FnOnce(&Slot) -> Vec<String>) -> Vec<String> {
    if id.len() > MAX_ID {
        return vec![format!("err a camera id is at most {MAX_ID} bytes")];
    }
    let slots = shared
        .slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(slot) = slots.get(id).cloned() {
        drop(slots);
        return f(&slot);
    }
    // Another name of a camera that is served: which name to use.
    let served = slots
        .values()
        .find(|slot| slot.selected().is_some_and(|camera| camera.is_named(id)));
    vec![match served {
        Some(slot) => format!("err no camera {}: it is served as {}", clip(id), slot.id),
        None => format!("err no camera {}", clip(id)),
    }]
}

fn set_standard(slot: &Slot, control: Control, value: &str, frame: u64) -> Vec<String> {
    let Some(value) = parse_value(value) else {
        return vec!["err the value must be a number, auto, on or off".to_string()];
    };
    let update = Update {
        control,
        value,
        frame,
    };
    let (info, _) = slot.controls_info();
    let Some(standard) = info.standard(control) else {
        return vec![format!("err the camera has no control {}", control.name())];
    };
    let looped =
        slot.settings.aaa == Some(true) && matches!(control, Control::Exposure | Control::Gain);
    if looped && value == ControlValue::Auto {
        // Back to the 3A loop: nothing to post.
        return match slot.aaa.manual(control, value, frame) {
            Ok(_) => {
                slot.note_asked(control, value);
                slot.controls_changed();
                vec!["ok".to_string()]
            }
            Err(e) => vec![format!("err {}", one_line(&e))],
        };
    }
    if let Err(refusal) = standard.check(value) {
        return vec![format!("err {refusal}")];
    }
    // A value inside the control's range and outside what the mode allows now (its effective
    // range: for exposure, the frame in force less the margin) is applied at the nearest bound, and
    // the answer says so before its `ok`: `applied <control>=<value> asked=<value> clamp=<why>
    // effective=<lo>..<hi>`. The value itself goes as asked: the backend fits it the same way and
    // its report shows what is in force.
    let applied = match (value, standard.effective) {
        (ControlValue::Manual(asked), Some((lo, hi))) if asked > hi || asked < lo => Some(format!(
            "applied {}={} asked={asked} clamp={} effective={lo}..{hi}",
            control.name(),
            asked.clamp(lo, hi),
            if asked > hi { "ceiling" } else { "floor" },
        )),
        _ => None,
    };
    if looped && let Err(e) = slot.aaa.manual(control, value, frame) {
        return vec![format!("err {}", one_line(&e))];
    }
    let mut answer = set(slot, update);
    if let Some(line) = applied
        && answer.first().is_some_and(|l| l == "ok")
    {
        answer.insert(0, line);
    }
    answer
}

/// `set` of one of the 3A loop's own controls (`aaa::NAMES`): from the next frame the loop takes.
fn set_aaa(slot: &Slot, name: &str, value: &str) -> Vec<String> {
    if slot.settings.aaa != Some(true) {
        return vec![format!(
            "err {name} is a 3A control and the camera does not run the 3A loop (aaa)"
        )];
    }
    // Asked for and not running (its ISP gives no statistics, the sensor's device not answering):
    // the set is refused with the reason, not taken as if the loop would act on it.
    if let Err(why) = slot.aaa_running_now() {
        return vec![format!("err {name}: {}", one_line(&why))];
    }
    match slot.aaa.set(name, value) {
        Ok(()) => {
            slot.controls_changed();
            vec!["ok".to_string()]
        }
        Err(e) => vec![format!("err {}", one_line(&e))],
    }
}

/// The 3A loop's own controls as `control` lines: unit, range, step, default, effective bounds,
/// whether `auto` is a value, and the value set now.
fn aaa_lines(slot: &Slot) -> Vec<String> {
    slot.aaa
        .control_specs()
        .into_iter()
        .map(|s| {
            format!(
                "control {} unit={} range={} step={} default={} effective={} auto={} access=read_write{} value={}",
                s.name,
                s.unit,
                s.range,
                s.step,
                s.default,
                s.effective,
                s.auto,
                s.asked.map_or_else(String::new, |v| format!(" asked={v}")),
                s.value
            )
        })
        .collect()
}

/// Live preview stream controls as `control` lines, emitted only when the camera has a preview.
#[cfg(feature = "preview")]
fn preview_lines(slot: &Slot) -> Vec<String> {
    use crate::config::PreviewPlan;
    let Some(preview) = &slot.preview else {
        return Vec::new();
    };
    let Ok(active) = preview.set(None, None, None) else {
        return Vec::new();
    };
    vec![
        format!(
            "control preview_fps_milli unit=mHz range=1..{} step=1 default={} effective=1..{} auto=false access=read_write value={}",
            PreviewPlan::MAX_FPS_MILLI,
            PreviewPlan::DEFAULT_FPS_MILLI,
            PreviewPlan::MAX_FPS_MILLI,
            active.fps_milli
        ),
        format!(
            "control preview_max_width unit=px range={}..{} step=2 default={} effective={}..{} auto=false access=read_write value={}",
            PreviewPlan::MIN_WIDTH,
            PreviewPlan::MAX_WIDTH,
            PreviewPlan::DEFAULT_WIDTH,
            PreviewPlan::MIN_WIDTH,
            PreviewPlan::MAX_WIDTH,
            active.max_width
        ),
        format!(
            "control preview_quality unit=% range={}..{} step=1 default={} effective={}..{} auto=false access=read_write value={}",
            PreviewPlan::MIN_QUALITY,
            PreviewPlan::MAX_QUALITY,
            PreviewPlan::DEFAULT_QUALITY,
            PreviewPlan::MIN_QUALITY,
            PreviewPlan::MAX_QUALITY,
            active.quality
        ),
    ]
}

#[cfg(not(feature = "preview"))]
fn preview_lines(_slot: &Slot) -> Vec<String> {
    Vec::new()
}

/// `set` of one of the preview stream controls (`preview_fps_milli`, `preview_max_width`,
/// `preview_quality`), delegating to the camera's live preview without dropping subscribers.
#[cfg(feature = "preview")]
fn set_preview_control(slot: &Slot, name: &str, value: &str) -> Vec<String> {
    let Some(preview) = &slot.preview else {
        return vec!["err the camera has no preview".to_string()];
    };
    let res = match name {
        "preview_fps_milli" => match value.parse::<u32>() {
            Ok(v) => preview.set(Some(v), None, None),
            Err(_) => return vec![format!("err preview_fps_milli: bad number {}", clip(value))],
        },
        "preview_max_width" => match value.parse::<u32>() {
            Ok(v) => preview.set(None, Some(v), None),
            Err(_) => return vec![format!("err preview_max_width: bad number {}", clip(value))],
        },
        "preview_quality" => match value.parse::<u8>() {
            Ok(v) => preview.set(None, None, Some(v)),
            Err(_) => return vec![format!("err preview_quality: bad number {}", clip(value))],
        },
        _ => return vec![format!("err no control named {}", clip(name))],
    };
    match res {
        Ok(_) => {
            slot.controls_changed();
            vec!["ok".to_string()]
        }
        Err(why) => vec![format!("err {}", one_line(&why))],
    }
}

#[cfg(not(feature = "preview"))]
fn set_preview_control(_slot: &Slot, _name: &str, _value: &str) -> Vec<String> {
    vec!["err preview requires the preview feature".to_string()]
}

fn set(slot: &Slot, update: Update) -> Vec<String> {
    ask_worker(slot, |reply| Command::Set {
        updates: vec![update],
        reply,
    })
}

/// Sends a command that answers, and waits for the answer.
fn ask_worker(
    slot: &Slot,
    command: impl FnOnce(mpsc::Sender<Result<(), String>>) -> Command,
) -> Vec<String> {
    let (tx, rx) = mpsc::channel();
    if slot.commands.send(command(tx)).is_err() {
        return vec!["err the camera's worker has ended".to_string()];
    }
    match rx.recv_timeout(ANSWER) {
        Ok(Ok(())) => vec!["ok".to_string()],
        Ok(Err(e)) => {
            crate::journal::note(&slot.id, "control write refused", &one_line(&e));
            vec![format!("err {}", one_line(&e))]
        }
        Err(_) => {
            crate::journal::note(
                &slot.id,
                "control write",
                &format!("the camera did not answer within {} ms", ANSWER.as_millis()),
            );
            vec!["err the camera did not answer".to_string()]
        }
    }
}

/// `set_preview <id> [fps_milli=N] [max_width=N] [quality=N]`: updates runtime preview pacing,
/// downscale target width, and/or JPEG quality without dropping viewers, returning the active
/// settings. Passing no keys reads the active settings.
#[cfg(feature = "preview")]
fn change_preview(slot: &Slot, keys: &[&str]) -> Vec<String> {
    let Some(preview) = &slot.preview else {
        return vec!["err the camera has no preview".to_string()];
    };
    let (mut fps_milli, mut max_width, mut quality) = (None, None, None);
    for &item in keys {
        let Some((key, value)) = item.split_once('=') else {
            return vec![format!(
                "err set_preview takes key=value, got {}",
                clip(item)
            )];
        };
        match key {
            "fps_milli" => match value.parse::<u32>() {
                Ok(v) => fps_milli = Some(v),
                Err(_) => {
                    return vec![format!("err preview.fps_milli: bad number {}", clip(value))];
                }
            },
            "max_width" => match value.parse::<u32>() {
                Ok(v) => max_width = Some(v),
                Err(_) => {
                    return vec![format!("err preview.max_width: bad number {}", clip(value))];
                }
            },
            "quality" => match value.parse::<u8>() {
                Ok(v) => quality = Some(v),
                Err(_) => return vec![format!("err preview.quality: bad number {}", clip(value))],
            },
            other => {
                return vec![format!(
                    "err set_preview takes fps_milli, max_width or quality, not {}",
                    clip(other)
                )];
            }
        }
    }
    match preview.set(fps_milli, max_width, quality) {
        Ok(active) => {
            if fps_milli.is_some() || max_width.is_some() || quality.is_some() {
                slot.controls_changed();
            }
            vec![
                format!(
                    "preview topic={} fps_milli={} max_width={} quality={}",
                    active.topic, active.fps_milli, active.max_width, active.quality
                ),
                "ok".to_string(),
            ]
        }
        Err(why) => vec![format!("err {}", one_line(&why))],
    }
}

#[cfg(not(feature = "preview"))]
fn change_preview(_slot: &Slot, _keys: &[&str]) -> Vec<String> {
    vec!["err preview requires the preview feature".to_string()]
}

/// `modes <id>`: the sensor's modes (or a V4L2 node's sizes), the one in force marked `current`.
fn modes(slot: &Slot) -> Vec<String> {
    if plain_recording(slot) {
        return vec![recording(slot)];
    }
    let listed = slot.modes();
    let sizes = slot.sizes();
    if listed.is_empty() && !sizes.is_empty() {
        // A V4L2 node: its sizes, with the one it runs marked (the config's, or the mode asked at
        // run time).
        let asked = slot.mode_asked();
        let format = asked
            .and_then(|a| a.format)
            .or_else(|| slot.settings.format.as_deref()?.parse().ok());
        let size = asked
            .map(|a| (a.width, a.height))
            .or(slot.settings.width.zip(slot.settings.height));
        // A size neither names (the camera's own choice, a recording's) is the one it opened with.
        let running = format.zip(size).map(|(f, (w, h))| (f, w, h)).or_else(|| {
            let mode = slot.snapshot().mode?;
            let line = sizes.iter().find(|s| s.index == mode.mode)?;
            line.step
                .is_none()
                .then_some((line.format, line.min.0, line.min.1))
        });
        let mut out: Vec<String> = sizes.iter().map(|s| s.line(running)).collect();
        out.push("ok".to_string());
        return out;
    }
    if listed.is_empty() {
        let status = slot.snapshot();
        return vec![match status.owner {
            Some(styx_select::Backend::Native) | None => format!(
                "err camera {} has not listed its modes: it has not opened yet",
                clip(&slot.id)
            ),
            Some(owner) => format!(
                "err camera {} ({owner}) does not list its modes",
                clip(&slot.id)
            ),
        }];
    }
    let current = slot.snapshot().mode.map(|m| m.mode);
    let mut out: Vec<String> = listed
        .iter()
        .map(|m| m.line(current == Some(m.index)))
        .collect();
    out.push("ok".to_string());
    out
}

/// Whether the camera is a recording that declares no device (`replay_device`).
fn plain_recording(slot: &Slot) -> bool {
    slot.settings.replay.is_some() && slot.settings.replay_device.is_none()
}

fn recording(slot: &Slot) -> String {
    format!(
        "err camera {} is a recording; it has the one mode it was recorded at",
        clip(&slot.id)
    )
}

/// `mode <id> <W>x<H>[@fps] [format]`: a run-time mode switch (see `mode`). Checked against the
/// listed modes first; one switch at a time on a camera.
fn switch_mode(slot: &Slot, size: &str, format: Option<&str>) -> Vec<String> {
    if plain_recording(slot) {
        return vec![recording(slot)];
    }
    let mut ask = match crate::mode::ModeAsk::parse(size, format) {
        Ok(ask) => ask,
        Err(why) => return vec![format!("err {}", one_line(&why))],
    };
    let listed = slot.modes();
    if !listed.is_empty()
        && let Err(why) = crate::mode::check(&listed, &ask)
    {
        return vec![format!("err {}", one_line(&why))];
    }
    if slot.snapshot().owner == Some(styx_select::Backend::V4l2)
        || slot.settings.replay_device.is_some()
    {
        let sizes = slot.sizes();
        if sizes.is_empty() {
            return vec![format!(
                "err camera {} has not listed its sizes: it has not opened yet",
                clip(&slot.id)
            )];
        }
        // A format left out keeps the one in force.
        let running = slot
            .mode_asked()
            .and_then(|a| a.format)
            .or_else(|| slot.settings.format.as_deref()?.parse().ok())
            .or_else(|| slot.snapshot().mode.map(|m| m.format));
        if let Err(why) = crate::mode::check_sizes(&sizes, &ask, running) {
            return vec![format!("err {}", one_line(&why))];
        }
        // Named, so a camera that picks its own format does not pick another for the new size.
        ask.format = ask.format.or(running);
    }
    if slot
        .switching
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return vec![format!("err camera {} is switching", clip(&slot.id))];
    }
    let (tx, rx) = mpsc::channel();
    let switch = crate::mode::Switch {
        ask,
        previous: slot.mode_asked(),
        reply: Some(tx),
        seeded: false,
    };
    slot.wake.store(true, Ordering::Release);
    if slot.commands.send(Command::Mode(switch)).is_err() {
        slot.switching.store(false, Ordering::Release);
        return vec!["err the camera's worker has ended".to_string()];
    }
    // The worker clears `switching` as it answers; a request that stops waiting leaves it set
    // until then, so no second switch starts under the first.
    match rx.recv_timeout(SWITCH_ANSWER) {
        Ok(Ok(text)) => vec![text, "ok".to_string()],
        Ok(Err(why)) => {
            crate::journal::note(&slot.id, "mode switch refused", &one_line(&why));
            vec![format!("err {}", one_line(&why))]
        }
        Err(_) => {
            crate::journal::note(
                &slot.id,
                "mode switch",
                &format!(
                    "the camera did not answer within {} ms",
                    SWITCH_ANSWER.as_millis()
                ),
            );
            vec!["err the camera did not answer".to_string()]
        }
    }
}

/// `isp <id> [format=<fourcc>] [size=<W>x<H>|raw] [second=<fourcc>:<W>x<H>|off]`: the processed
/// outputs changed at run time. Keys left out keep the outputs in force. Checked by the ISP in
/// force before anything changes; one change (or mode switch) at a time on a camera.
fn change_isp(slot: &Slot, keys: &[&str]) -> Vec<String> {
    use crate::config::{IspOutputSpec, IspOutputs};
    let plan = match slot.settings.isp_plan() {
        Ok(Some(plan)) => plan,
        _ => {
            return vec![format!(
                "err camera {} has no processed stream (isp is not set)",
                clip(&slot.id)
            )];
        }
    };
    let current = slot.isp_outputs_asked().unwrap_or_else(|| plan.outputs());
    let mut asked = current;
    let code = |text: &str| {
        text.parse::<styx_format::FourCc>()
            .map_err(|_| format!("err {} is not a four-character code", clip(text)))
    };
    let size = |text: &str| {
        text.split_once('x')
            .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
            .filter(|&(w, h)| w > 0 && h > 0)
            .ok_or_else(|| format!("err {} is not <W>x<H>", clip(text)))
    };
    for key in keys {
        let parsed: Result<(), String> = match key.split_once('=') {
            Some(("format", v)) => code(v).map(|c| asked.output0.code = c),
            Some(("size", "raw")) => {
                asked.output0.size = None;
                Ok(())
            }
            Some(("size", v)) => size(v).map(|s| asked.output0.size = Some(s)),
            Some(("second", "off")) => {
                asked.output1 = None;
                Ok(())
            }
            Some(("second", v)) => match v.split_once(':') {
                Some((f, s)) => code(f).and_then(|c| {
                    crate::config::parse_second_size(s)
                        .ok_or_else(|| {
                            format!(
                                "err second={} is not <fourcc>:<W>x<H>, <fourcc>:<W>x0, <fourcc>:half or off",
                                clip(v)
                            )
                        })
                        .map(|s| {
                            asked.output1 = Some(IspOutputSpec { code: c, size: s });
                        })
                }),
                None => Err(format!(
                    "err second={} is not <fourcc>:<W>x<H>, <fourcc>:<W>x0, <fourcc>:half or off",
                    clip(v)
                )),
            },
            Some(("rotation", v)) => crate::turn::Rotation::parse(v)
                .map(|r| asked.rotation = r)
                .ok_or_else(|| format!("err rotation={} is not 0, 90, 180 or 270", clip(v))),
            _ => Err(format!(
                "err isp takes format=, size=, second= and rotation=, not {}",
                clip(key)
            )),
        };
        if let Err(why) = parsed {
            return vec![why];
        }
    }
    let asked: IspOutputs = asked;
    if asked == current {
        return vec![format!("unchanged {asked}"), "ok".to_string()];
    }
    if slot
        .switching
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return vec![format!("err camera {} is switching", clip(&slot.id))];
    }
    let (tx, rx) = mpsc::channel();
    if !slot.route_isp(crate::isp::IspSocket::Outputs { asked, reply: tx }) {
        // No processed stream runs now: its next start takes the outputs.
        slot.set_isp_outputs_asked(Some(asked));
        slot.switching.store(false, Ordering::Release);
        return vec![format!("pending {asked}"), "ok".to_string()];
    }
    match rx.recv_timeout(SWITCH_ANSWER) {
        Ok(Ok(text)) => vec![text, "ok".to_string()],
        Ok(Err(why)) => vec![format!("err {}", one_line(&why))],
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            // The ISP thread ended with the change unread: nothing changed, and nobody else
            // clears the flag.
            slot.switching.store(false, Ordering::Release);
            vec!["err the processed stream ended before the change; nothing changed".to_string()]
        }
        // The ISP thread clears the flag when it answers.
        Err(mpsc::RecvTimeoutError::Timeout) => {
            crate::journal::note(
                &slot.id,
                "isp change",
                &format!(
                    "the camera did not answer within {} ms",
                    SWITCH_ANSWER.as_millis()
                ),
            );
            vec!["err the camera did not answer".to_string()]
        }
    }
}

/// `set <id> rotation <degrees> <frame>`: the processed pictures turned (`isp <id> rotation=..`).
/// The frame is not used: a turn changes the outputs' size, so it starts with the next picture.
fn set_rotation(slot: &Slot, value: &str) -> Vec<String> {
    let mut answer = change_isp(slot, &[&format!("rotation={value}")]);
    if answer.last().is_some_and(|l| l == "ok") {
        slot.controls_changed();
        // `set` answers `ok` alone; the change's line is `isp`'s.
        answer = vec!["ok".to_string()];
    }
    answer
}

/// `set <id> colour <colour|mono> <frame>`: the processed pictures in colour or in luma only,
/// from the next picture made.
fn set_colour(slot: &Slot, value: &str) -> Vec<String> {
    if !matches!(slot.settings.isp_plan(), Ok(Some(_))) {
        return vec![format!(
            "err camera {} has no processed stream (isp is not set)",
            clip(&slot.id)
        )];
    }
    let mono = match value {
        "colour" | "color" => false,
        "mono" => true,
        _ => return vec!["err colour takes colour or mono".to_string()],
    };
    slot.mono.store(mono, Ordering::Relaxed);
    slot.controls_changed();
    vec!["ok".to_string()]
}

/// The processed stream's own controls as `control` lines (`rotation`, `colour`), when the camera
/// has one: menus, with the value in force.
fn processed_lines(slot: &Slot) -> Vec<String> {
    let Ok(Some(plan)) = slot.settings.isp_plan() else {
        return Vec::new();
    };
    let rotation = slot
        .isp_outputs_asked()
        .map_or(plan.rotation, |o| o.rotation);
    let colour = if slot.mono.load(Ordering::Relaxed) {
        "mono"
    } else {
        "colour"
    };
    vec![
        format!(
            "control rotation unit=deg range={} step=unknown default={} effective=unknown auto=false access=read_write value={rotation}",
            crate::turn::Rotation::MENU,
            plan.rotation
        ),
        format!(
            "control colour unit=- range=colour|mono step=unknown default=colour effective=unknown auto=false access=read_write value={colour}"
        ),
    ]
}

fn controls(slot: &Slot) -> Vec<String> {
    let current = slot.current_controls();
    let (info, seq) = slot.controls_info();
    let mut out = Vec::with_capacity(info.standard.len() + info.device.len() + 2);
    out.push(format!("seq {seq}"));
    let looped = slot.settings.aaa == Some(true);
    for standard in &info.standard {
        if looped
            && matches!(
                standard.control,
                Control::Brightness | Control::Contrast | Control::Saturation | Control::Sharpness
            )
        {
            // Driven by the 3A loop's gamma curve / CCM / sharpen (`aaa_lines`) while `aaa` runs.
            continue;
        }
        let mut standard = *standard;
        let mut asked = None;
        let value = match current {
            // With the 3A loop, exposure and gain left to it read `auto`.
            _ if looped
                && matches!(standard.control, Control::Exposure | Control::Gain)
                && slot.aaa.is_auto(standard.control) =>
            {
                standard.auto = Some(true);
                "auto".to_string()
            }
            Some(values) => {
                let value = values[standard.control.index()];
                asked = slot.asked(standard.control, value);
                show(value)
            }
            None => "-".to_string(),
        };
        if looped && matches!(standard.control, Control::Exposure | Control::Gain) {
            standard.auto = Some(true);
        }
        out.push(standard_line(&standard, asked, &value));
    }
    if looped {
        out.extend(aaa_lines(slot));
    }
    out.extend(preview_lines(slot));
    out.extend(processed_lines(slot));
    let test_pattern_labels = slot.test_pattern_labels();
    for device in &info.device {
        out.extend(device_lines(device, &test_pattern_labels));
    }
    out.push("ok".to_string());
    out
}

fn unknown<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "unknown".to_string(), |v| v.to_string())
}

fn standard_line(info: &StandardInfo, asked: Option<ControlValue>, value: &str) -> String {
    let unit = info.control.spec().unit;
    format!(
        "control {} unit={} range={} step={} default={} effective={} auto={} access={}{} value={}",
        info.control.name(),
        if unit.is_empty() { "-" } else { unit },
        info.range.map_or_else(|| "unknown".to_string(), span),
        unknown(info.step),
        info.default.map_or_else(|| "unknown".to_string(), show),
        info.effective
            .map_or_else(|| "unknown".to_string(), |(lo, hi)| format!("{lo}..{hi}")),
        unknown(info.auto),
        info.access.name(),
        asked.map_or_else(String::new, |v| format!(" asked={}", show(v))),
        value,
    )
}

/// A rectangle as a device line writes it: `x,y,WxH`.
fn rect_text(rect: Rect) -> String {
    format!("{},{},{}x{}", rect.x, rect.y, rect.width, rect.height)
}

fn parse_rect(text: &str) -> Option<Rect> {
    let (x, rest) = text.split_once(',')?;
    let (y, size) = rest.split_once(',')?;
    let (width, height) = size.split_once('x')?;
    Some(Rect {
        x: x.parse().ok()?,
        y: y.parse().ok()?,
        width: width.parse().ok()?,
        height: height.parse().ok()?,
    })
}

/// A device line's min, max, default, effective and value as text, in the control's own form: an
/// integer, a real (`real_text`), or a rectangle (`rect_text`).
fn device_numbers(info: &DeviceInfo) -> [String; 5] {
    let text = |v: Option<String>| v.unwrap_or_else(|| "unknown".to_string());
    if let Some(real) = info.real {
        let r = |v: Option<Real>| text(v.map(|v| real_text(v.0)));
        return [
            r(real.min),
            r(real.max),
            r(real.default),
            text(
                real.effective
                    .map(|(lo, hi)| format!("{}..{}", real_text(lo.0), real_text(hi.0))),
            ),
            r(real.value),
        ];
    }
    if let Some(rect) = info.rect {
        let r = |v: Option<Rect>| text(v.map(rect_text));
        return [
            r(rect.min),
            r(rect.max),
            r(rect.default),
            "unknown".to_string(),
            r(rect.value),
        ];
    }
    [
        unknown(info.min),
        unknown(info.max),
        unknown(info.default),
        unknown(info.effective.map(|(lo, hi)| format!("{lo}..{hi}"))),
        unknown(info.value),
    ]
}

/// A device control's line and its menu's entry lines.
fn device_lines(info: &DeviceInfo, test_pattern_labels: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(1 + info.menu.len());
    let [min, max, default, effective, value] = device_numbers(info);
    out.push(format!(
        "device {:#010x} kind={} access={} min={} max={} step={} default={} effective={} value={} standard={} entries={} name={}",
        info.id,
        kind_name(info.kind),
        info.access.name(),
        min,
        max,
        unknown(info.step),
        default,
        effective,
        value,
        info.standard.map_or("-", Control::name),
        info.menu.len(),
        one_line(&info.name),
    ));
    for entry in &info.menu {
        let label = match &entry.label {
            Some(label) => Some(label.clone()),
            None if info.id == styx_select::NATIVE_TEST_PATTERN && entry.value >= 0 => {
                let idx = entry.value as usize;
                test_pattern_labels
                    .get(idx)
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .or_else(|| {
                        Some(if entry.value == 0 {
                            "Off".to_string()
                        } else {
                            format!("Pattern {}", entry.value)
                        })
                    })
            }
            None => None,
        };
        out.push(match label.as_deref() {
            Some(label) => format!(
                "entry {:#010x} {} {}",
                info.id,
                entry.value,
                one_line(label)
            ),
            None => format!("entry {:#010x} {}", info.id, entry.value),
        });
    }
    out
}

const KINDS: [(DeviceKind, &str); 9] = [
    (DeviceKind::Integer, "integer"),
    (DeviceKind::Integer64, "integer64"),
    (DeviceKind::Boolean, "boolean"),
    (DeviceKind::Menu, "menu"),
    (DeviceKind::Bitmask, "bitmask"),
    (DeviceKind::Button, "button"),
    (DeviceKind::Other, "other"),
    (DeviceKind::Float, "float"),
    (DeviceKind::Rect, "rect"),
];

fn kind_name(kind: DeviceKind) -> &'static str {
    KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or("other", |(_, name)| name)
}

pub(crate) fn kind_named(name: &str) -> Option<DeviceKind> {
    KINDS.iter().find(|(_, n)| *n == name).map(|(k, _)| *k)
}

/// A `setd` value as the control takes it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum DeviceSet {
    Integer(i64),
    Real(f32),
}

/// Reads and checks a `setd` value against what the camera says of `control`: a real for a
/// `float` control (a decimal with a `.` or an exponent; an integer is the wrong kind, as are NaN
/// and the infinities), an integer for the others. The error is the `err` text.
fn device_set(control: &DeviceInfo, text: &str) -> Result<DeviceSet, String> {
    if control.kind == DeviceKind::Float {
        if control.access.refuses_set() {
            return Err(Refusal::Access(control.access).to_string());
        }
        let value = parse_real(text).ok_or_else(|| Refusal::Kind.to_string())?;
        control
            .real
            .unwrap_or_default()
            .check(value)
            .map_err(|r| r.to_string())?;
        return Ok(DeviceSet::Real(value));
    }
    let value = text
        .parse::<i64>()
        .map_err(|_| "the value must be a number".to_string())?;
    control.check(value).map_err(|r| r.to_string())?;
    Ok(DeviceSet::Integer(value))
}

/// A device control id: decimal, or hex with `0x`.
fn parse_device_id(text: &str) -> Option<u32> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn frame(slot: &Slot) -> Vec<String> {
    let status = slot.snapshot();
    match status.last_frame {
        Some(f) => vec![
            format!(
                "frame id={} timestamp_ns={} exposure_us={} gain_milli={} format={}",
                f.id,
                f.timestamp_ns,
                f.exposure_us,
                f.gain_milli,
                OptDisplay(status.mode.as_ref().map(|c| c.format), "-")
            ),
            "ok".to_string(),
        ],
        None => vec!["err no frame yet".to_string()],
    }
}

/// The control socket's effective mode and group. The group is its name when `/etc/group` has one.
fn write_control_line(out: &mut String, shared: &Shared) {
    let _ = write!(
        out,
        "control socket={} mode={:04o} group={} gid={} ipc={}",
        ClippedDisplay(shared.control_socket.display()),
        shared.access.socket_mode,
        shared.access.group,
        shared.access.gid,
        styx_socket::IPC_VERSION,
    );
}

fn control_line(shared: &Shared) -> String {
    let mut out = String::with_capacity(128);
    write_control_line(&mut out, shared);
    out
}

/// The copy counters of this process: every site where a frame's bytes are copied.
fn write_copy_lines(out: &mut String) {
    for c in styx_frame::copy_counters()
        .iter()
        .copied()
        .chain(styx_v4l2::copy_counters().iter().copied())
        .chain(std::iter::once(&crate::turn::ROTATE))
    {
        // The site is last, as free text: it may hold spaces.
        let _ = writeln!(
            out,
            "copy copies={} bytes={} site={}",
            c.copies(),
            c.bytes(),
            c.site()
        );
    }
    // The back end's input pass reads one form and writes another: both are given
    // (`bytes` is what was written into the input buffers).
    let input = &styx_pisp::PISP_BE_INPUT;
    let _ = writeln!(
        out,
        "copy copies={} bytes={} bytes_read={} site={}",
        input.passes(),
        input.bytes_written(),
        input.bytes_read(),
        input.site()
    );
}

fn copy_lines() -> Vec<String> {
    let mut out = Vec::new();
    for c in styx_frame::copy_counters()
        .iter()
        .copied()
        .chain(styx_v4l2::copy_counters().iter().copied())
        .chain(std::iter::once(&crate::turn::ROTATE))
    {
        out.push(format!(
            "copy copies={} bytes={} site={}",
            c.copies(),
            c.bytes(),
            c.site()
        ));
    }
    let input = &styx_pisp::PISP_BE_INPUT;
    out.push(format!(
        "copy copies={} bytes={} bytes_read={} site={}",
        input.passes(),
        input.bytes_written(),
        input.bytes_read(),
        input.site()
    ));
    out
}

struct Clipped<'a>(&'a str);

impl fmt::Display for Clipped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const LIMIT: usize = 200;
        if self.0.len() <= LIMIT {
            return f.write_str(self.0);
        }
        let mut end = LIMIT;
        while !self.0.is_char_boundary(end) {
            end -= 1;
        }
        f.write_str(&self.0[..end])?;
        f.write_str("...")
    }
}

struct ClippedDisplay<T>(T);

impl<T: fmt::Display> fmt::Display for ClippedDisplay<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct Writer<'a, 'b> {
            out: &'a mut fmt::Formatter<'b>,
            written: usize,
            clipped: bool,
        }
        impl fmt::Write for Writer<'_, '_> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                const LIMIT: usize = 200;
                if self.clipped {
                    return Ok(());
                }
                if self.written + s.len() <= LIMIT {
                    self.written += s.len();
                    return self.out.write_str(s);
                }
                let mut end = LIMIT - self.written;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                self.out.write_str(&s[..end])?;
                self.out.write_str("...")?;
                self.clipped = true;
                Ok(())
            }
        }
        let mut w = Writer {
            out: f,
            written: 0,
            clipped: false,
        };
        write!(w, "{}", self.0)
    }
}

struct OneLine<'a>(&'a str);

impl fmt::Display for OneLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const LIMIT: usize = 200;
        let mut written = 0usize;
        for c in self.0.chars() {
            let mapped = if c.is_control() { ' ' } else { c };
            let len = mapped.len_utf8();
            if written + len > LIMIT {
                return f.write_str("...");
            }
            f.write_char(mapped)?;
            written += len;
        }
        Ok(())
    }
}

struct OneLineWord<'a>(&'a str);

impl fmt::Display for OneLineWord<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const LIMIT: usize = 200;
        let mut written = 0usize;
        for c in self.0.chars() {
            let mapped = if c.is_control() || c == ' ' { '_' } else { c };
            let len = mapped.len_utf8();
            if written + len > LIMIT {
                return f.write_str("...");
            }
            f.write_char(mapped)?;
            written += len;
        }
        Ok(())
    }
}

struct OptOneLine<'a>(Option<&'a str>);

impl fmt::Display for OptOneLine<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(s) => OneLine(s).fmt(f),
            None => f.write_str("-"),
        }
    }
}

struct OptOneLineWord<'a>(Option<&'a str>);

impl fmt::Display for OptOneLineWord<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(s) => OneLineWord(s).fmt(f),
            None => f.write_str("-"),
        }
    }
}

struct OptSpacesAsUnderscore<'a>(Option<&'a str>);

impl fmt::Display for OptSpacesAsUnderscore<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(s) = self.0 else {
            return f.write_str("-");
        };
        let mut first = true;
        for part in s.split(' ') {
            if !first {
                f.write_char('_')?;
            }
            f.write_str(part)?;
            first = false;
        }
        Ok(())
    }
}

struct DisplayWord<T>(T);

impl<T: fmt::Display> fmt::Display for DisplayWord<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct SpaceToUnderscore<'a, 'b>(&'a mut fmt::Formatter<'b>);
        impl fmt::Write for SpaceToUnderscore<'_, '_> {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                let mut first = true;
                for part in s.split(' ') {
                    if !first {
                        self.0.write_char('_')?;
                    }
                    self.0.write_str(part)?;
                    first = false;
                }
                Ok(())
            }
        }
        write!(SpaceToUnderscore(f), "{}", self.0)
    }
}

struct OptDisplay<T>(Option<T>, &'static str);

impl<T: fmt::Display> fmt::Display for OptDisplay<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(v) => v.fmt(f),
            None => f.write_str(self.1),
        }
    }
}

struct OptDisplayWord<T>(Option<T>);

impl<T: fmt::Display> fmt::Display for OptDisplayWord<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(v) => DisplayWord(v).fmt(f),
            None => f.write_str("-"),
        }
    }
}

struct OptPath<'a>(Option<&'a Path>);

impl fmt::Display for OptPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(p) => p.display().fmt(f),
            None => f.write_str("-"),
        }
    }
}

struct OwnerDisplay<'a>(&'a CameraStatus);

impl fmt::Display for OwnerDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.replay {
            f.write_str("replay")
        } else if let Some(backend) = self.0.owner {
            backend.fmt(f)
        } else {
            f.write_str("-")
        }
    }
}

struct ProducerDisplay(crate::State, Option<u64>);

impl fmt::Display for ProducerDisplay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.0, self.1) {
            (crate::State::Held, Some(since)) => write!(f, "held:{since}"),
            (_, Some(since)) => write!(f, "retrying:{since}"),
            (_, None) => f.write_str("running"),
        }
    }
}

/// The layout refusal as the line writes it: `ring` or `marks`, then the found and the expected
/// values in decimal, separated by `:`.
struct DisplayLayout(Option<LayoutRefusal>);

impl fmt::Display for DisplayLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(refusal) = self.0 else {
            return f.write_str("-");
        };
        let which = match refusal.which {
            SharedLayout::Ring => "ring",
            SharedLayout::Marks => "marks",
        };
        write!(f, "{which}:{}:{}", refusal.found, refusal.expected)
    }
}

struct RateReasonWord<'a>(&'a CameraStatus);

impl fmt::Display for RateReasonWord<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.0.requested_milli, self.0.achieved_milli) {
            (Some(asked), Some(got)) if asked != got => {
                write!(f, "asked_{asked}_milli-fps,_runs_at_{got}:")?;
                for word in self.0.rate_why().split(' ') {
                    write!(f, "_{word}")?;
                }
                Ok(())
            }
            (Some(_), None) => f.write_str("the_backend_does_not_report_its_rate"),
            _ => f.write_str("-"),
        }
    }
}

struct IspOut1(Option<crate::config::IspOutputs>);

impl fmt::Display for IspOut1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(o) = self.0 else {
            return f.write_str("-");
        };
        match o.output1 {
            None => f.write_str("off"),
            Some(s) => match s.size {
                Some((w, h)) => write!(f, "{}:{w}x{h}", s.code),
                None => write!(f, "{}:half", s.code),
            },
        }
    }
}

/// One value per processed output (`a/b`, `-` for an output with none; `-` alone for neither).
struct RingPair([Option<u64>; 2]);

impl fmt::Display for RingPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            [None, None] => f.write_str("-"),
            [a, b] => write!(f, "{}/{}", OptDisplay(a, "-"), OptDisplay(b, "-")),
        }
    }
}

struct OptPairSlash<T>(Option<(T, T)>);

impl<T: fmt::Display> fmt::Display for OptPairSlash<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some((a, b)) => write!(f, "{a}/{b}"),
            None => f.write_str("-"),
        }
    }
}

fn write_camera_line(out: &mut String, status: &CameraStatus) {
    let keep = status.keep;
    let aaa = &status.aaa;
    let isp = &status.isp;
    let preview = &status.preview;
    let ae_state = if aaa.running && aaa.ae {
        match aaa.ae_settled {
            Some(true) => "settled",
            Some(false) => "converging",
            None => "off",
        }
    } else {
        "-"
    };
    let wb_gains = if aaa.running { aaa.wb_milli } else { None };
    let colour_temperature = if aaa.running {
        aaa.colour_temperature
    } else {
        None
    };
    let awb_outside = if aaa.running {
        aaa.awb_outside_milli
    } else {
        None
    };
    let aaa_stats = aaa.running.then_some((aaa.stats_every, aaa.stats_rows));
    let flicker = aaa.running.then_some(aaa.flicker);
    let _ = write!(
        out,
        "camera {} state={} owner={} starts={} failures={} total_failures={} recoveries={} frames={} skipped={} last_id={} next_delay_ms={} socket={} publish={} readers={} published={} publish_dropped={} health={} requested={} achieved={} achieved_meta={} measured={} rate_clamped={} keep={} kept={} buffers={} reserve={} reclaimed={} reserve_cuts={} rate_reason={} mode={} format={} bits={} mode_reason={} mode_text={} mode_asked={} switches={} last_recovery={} empty_frames={} exposure_requested={} exposure_applied={} exposure_clamp={} lemnos_skipped={} lemnos_at_limit={} producer={} layout_refused={} fault={} bound_unmet={} discontinuities={} contract_mismatch={} controls_seq={} claimed_by={} isp={} isp_asked={} isp_form={} isp_refused={} isp_skipped={} isp_start_skipped={} isp_made={}/{} isp_short={} isp_fallback={} isp_left_out={} isp_switches={}/{} isp_published={}/{} isp_dropped={}/{} isp_readers={}/{} isp_buffers={} isp_reserve={} isp_reserve_cuts={} isp0_socket={} isp1_socket={} isp_out0={} isp_out1={} isp_out_asked={} isp_changes={} isp_3a={} ae_state={} wb_gains={} colour_temperature={} awb_outside={} aaa_stats={} flicker={} gain_requested={} gain_applied={} gain_clamp={} aaa_tuning={} aaa_reason={} preview={} preview_sent={} preview_idle={} preview_too_big={} preview_failed={} preview_viewers={} preview_encode_us={} preview_bytes_per_sec={} preview_avg_frame_bytes={} preview_achieved_fps={} preview_reason={} isp_reason_at={} isp_reason={} last_error={}",
        Clipped(&status.id),
        status.state,
        OwnerDisplay(status),
        status.starts,
        status.failures,
        status.total_failures,
        status.recoveries,
        status.frames,
        status.skipped,
        OptDisplay(status.last_frame.map(|f| f.id), "-"),
        OptDisplay(status.next_delay.map(|d| d.as_millis()), "-"),
        OptPath(status.socket.as_deref()),
        DisplayWord(&status.publish),
        status.readers,
        status.published,
        status.publish_dropped,
        DisplayWord(&status.health),
        OptDisplay(status.requested_milli, "none"),
        OptDisplay(status.achieved_milli, "unknown"),
        OptDisplay(status.achieved_meta_milli, "none"),
        OptDisplay(status.measured_milli, "none"),
        status.rate_clamped,
        keep.keep,
        keep.kept,
        keep.buffers,
        keep.hardware_reserve,
        keep.reclaimed,
        keep.reserve_cuts,
        RateReasonWord(status),
        OptDisplay(
            status
                .mode
                .as_ref()
                .map(|c| c.mode)
                .filter(|&m| m != u16::MAX),
            "-"
        ),
        OptDisplay(status.mode.as_ref().map(|c| c.format), "-"),
        OptDisplay(status.mode.as_ref().map(|c| c.bit_depth), "-"),
        status.mode.as_ref().map_or("-", |c| c.reason.name()),
        OptOneLineWord(status.mode.as_ref().map(|c| c.text.as_str())),
        OptDisplayWord(status.mode_asked.as_ref()),
        status.switches,
        OptSpacesAsUnderscore(status.last_recovery.as_deref()),
        status.empty_frames,
        OptDisplay(status.exposure.as_ref().map(|e| e.requested_us), "-"),
        match &status.exposure {
            Some(e) => OptDisplay(e.applied_us, "unknown"),
            None => OptDisplay(None, "-"),
        },
        OptOneLineWord(
            status
                .exposure
                .as_ref()
                .and_then(|e| e.clamp.as_ref().map(|c| c.text.as_str()))
        ),
        status.lemnos_skipped,
        status.lemnos_at_limit,
        ProducerDisplay(status.state, status.producer_since_ns),
        DisplayLayout(status.layout_refused),
        OptDisplay(status.fault, "-"),
        keep.bound_unmet,
        status.discontinuities,
        OptSpacesAsUnderscore(status.contract_mismatch.as_deref()),
        status.controls_seq,
        status.claimed_by.as_deref().unwrap_or("-"),
        isp.active.map_or("none", |a| a.name()),
        isp.asked.name(),
        isp.input_form.unwrap_or("-"),
        isp.refused,
        isp.skipped,
        isp.start_skipped,
        isp.made,
        isp.made + isp.skipped,
        OptOneLineWord(isp.short.as_deref()),
        OptOneLineWord(isp.fallback.as_deref()),
        OptOneLineWord(isp.left_out.as_deref()),
        isp.to_soft,
        isp.to_pisp,
        isp.published[0],
        isp.published[1],
        isp.dropped[0],
        isp.dropped[1],
        isp.readers[0],
        isp.readers[1],
        RingPair(isp.rings.map(|r| r.map(|r| r.buffers as u64))),
        RingPair(isp.rings.map(|r| r.map(|r| r.reserve as u64))),
        RingPair(isp.rings.map(|r| r.map(|r| r.reserve_cuts))),
        OptPath(isp.sockets[0].as_deref()),
        OptPath(isp.sockets[1].as_deref()),
        OptDisplay(status.isp_outputs.map(|o| o.output0), "-"),
        IspOut1(status.isp_outputs),
        if status.isp_outputs_asked {
            "yes"
        } else {
            "no"
        },
        status.isp_changes,
        aaa_running(status),
        ae_state,
        OptPairSlash(wb_gains),
        OptDisplay(colour_temperature, "-"),
        OptPairSlash(awb_outside),
        OptPairSlash(aaa_stats),
        OptDisplay(flicker, "-"),
        OptDisplay(
            status.exposure.as_ref().map(|e| e.gain_requested_milli),
            "-"
        ),
        match &status.exposure {
            Some(e) => OptDisplay(e.gain_applied_milli, "unknown"),
            None => OptDisplay(None, "-"),
        },
        OptOneLineWord(
            status
                .exposure
                .as_ref()
                .and_then(|e| e.gain_clamp.as_ref().map(|c| c.text.as_str()))
        ),
        OptOneLineWord(aaa.tuning.as_deref()),
        OptOneLineWord(aaa.reason.as_deref()),
        preview.topic.as_deref().unwrap_or("-"),
        preview.sent,
        preview.idle,
        preview.too_big,
        preview.failed,
        preview.viewers,
        // The mean per JPEG published.
        OptDisplay(
            preview
                .encode_ns
                .checked_div(preview.sent)
                .map(|ns| ns / 1000),
            "-"
        ),
        preview.bytes_per_sec,
        preview.avg_frame_bytes,
        preview.achieved_fps_milli,
        OptOneLineWord(preview.reason.as_deref()),
        OptDisplay(isp.reason.is_some().then_some(isp.reason_at_ns), "-"),
        OptOneLineWord(isp.reason.as_deref()),
        OptOneLine(status.last_error.as_deref()),
    );
}

fn camera_line(status: &CameraStatus) -> String {
    let mut out = String::with_capacity(1536);
    write_camera_line(&mut out, status);
    out
}

// Reading the answers: the client side of this protocol, next to the formatting above. A client
// (the C surface, the measure tool) uses these instead of splitting the lines itself. Unknown line
// kinds and unknown fields are skipped, so a later addition to the service does not break an older
// client. A field the line does not carry, or carries as `-`, is `None`.

/// One line of a `modes` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeEntry {
    pub index: u16,
    pub width: u32,
    pub height: u32,
    /// The rate of the mode's shortest frame, in milli-fps; 0 when not known (`-`: a V4L2 size
    /// whose driver gives no interval).
    pub max_fps_milli: u32,
    /// The bit depth; 0 when not known (`-`: a compressed V4L2 format).
    pub bits: u8,
    /// The frame format (`None` when the service writes `none`).
    pub format: Option<String>,
    /// The mode in force.
    pub current: bool,
}

/// Reads a `mode <i> <W>x<H> max_fps=.. bits=.. format=..[ current]` line; `None` for another.
pub fn parse_mode_line(line: &str) -> Option<ModeEntry> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "mode" {
        return None;
    }
    let index = words.next()?.parse().ok()?;
    let (w, h) = words.next()?.split_once('x')?;
    let mut entry = ModeEntry {
        index,
        width: w.parse().ok()?,
        height: h.parse().ok()?,
        max_fps_milli: 0,
        bits: 0,
        format: None,
        current: false,
    };
    for word in words {
        match word.split_once('=') {
            // `-`: not known (a V4L2 node that gives no interval, a compressed format).
            Some(("max_fps", "-")) | Some(("bits", "-")) => {}
            Some(("max_fps", v)) => entry.max_fps_milli = milli_of(v)?,
            Some(("bits", v)) => entry.bits = v.parse().ok()?,
            Some(("format", v)) => entry.format = (v != "none").then(|| v.to_string()),
            None if word == "current" => entry.current = true,
            _ => {}
        }
    }
    Some(entry)
}

/// A `range` line of `modes`: a V4L2 node's stepwise or continuous sizes in one format (a
/// continuous range has a step of 1). A size inside it on its step grid is the node's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeEntry {
    pub index: u16,
    pub min: (u32, u32),
    pub max: (u32, u32),
    pub step: (u32, u32),
    /// The rate of the shortest interval at the smallest size, in milli-fps; 0 when not known.
    pub max_fps_milli: u32,
    /// Significant bits per sample; 0 when not known.
    pub bits: u8,
    pub format: Option<String>,
    /// The size in force is in this range.
    pub current: bool,
}

/// Reads a `range <i> <minW>x<minH> <maxW>x<maxH> step=<sw>x<sh> max_fps=.. bits=.. format=..[
/// current]` line; `None` for another.
pub fn parse_range_line(line: &str) -> Option<RangeEntry> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "range" {
        return None;
    }
    let index = words.next()?.parse().ok()?;
    let size = |w: &str| -> Option<(u32, u32)> {
        let (a, b) = w.split_once('x')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    };
    let mut entry = RangeEntry {
        index,
        min: size(words.next()?)?,
        max: size(words.next()?)?,
        step: (1, 1),
        max_fps_milli: 0,
        bits: 0,
        format: None,
        current: false,
    };
    for word in words {
        match word.split_once('=') {
            Some(("step", v)) => entry.step = size(v)?,
            Some(("max_fps", "-")) | Some(("bits", "-")) => {}
            Some(("max_fps", v)) => entry.max_fps_milli = milli_of(v)?,
            Some(("bits", v)) => entry.bits = v.parse().ok()?,
            Some(("format", v)) => entry.format = (v != "none").then(|| v.to_string()),
            None if word == "current" => entry.current = true,
            _ => {}
        }
    }
    Some(entry)
}

/// `a.bbb` frames a second as milli-fps.
fn milli_of(text: &str) -> Option<u32> {
    let (whole, frac) = text.split_once('.').unwrap_or((text, "0"));
    let frac: u32 = format!("{frac:0<3}").get(..3)?.parse().ok()?;
    whole
        .parse::<u32>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(frac)
}

/// The answer line to a `mode` switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchAnswer {
    /// The camera was not streaming: its next start takes the mode (`pending`).
    pub pending: bool,
    /// The sensor mode chosen (`None` when pending, or when the backend has no mode index).
    pub mode: Option<u16>,
    pub width: u32,
    pub height: u32,
    /// The rate the mode runs at (switched) or the rate asked (pending), in milli-fps.
    pub fps_milli: Option<u32>,
    pub format: Option<String>,
    /// The new producer's generation on the frame socket (`None` when not publishing).
    pub generation: Option<u64>,
    /// The 3A loop's start: `seeded`, `cold` or `off` (`None` when pending).
    pub aaa: Option<String>,
}

/// Reads a `switched ...` or `pending ...` line; `None` for another.
pub fn parse_switch_answer(line: &str) -> Option<SwitchAnswer> {
    let mut words = line.split_ascii_whitespace();
    let pending = match words.next()? {
        "switched" => false,
        "pending" => true,
        _ => return None,
    };
    let mut answer = SwitchAnswer {
        pending,
        mode: None,
        width: 0,
        height: 0,
        fps_milli: None,
        format: None,
        generation: None,
        aaa: None,
    };
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        let text = (value != "-" && value != "none").then(|| value.to_string());
        match key {
            "mode" => answer.mode = value.parse().ok(),
            "size" => {
                let (w, h) = value.split_once('x')?;
                answer.width = w.parse().ok()?;
                answer.height = h.parse().ok()?;
            }
            "fps" => answer.fps_milli = milli_of(value),
            "format" => answer.format = text,
            "generation" => answer.generation = value.parse().ok(),
            "aaa" => answer.aaa = text,
            _ => {}
        }
    }
    Some(answer)
}

/// The answer line to an `isp` output change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IspAnswer {
    /// `changed` (the new outputs run), `unchanged` (nothing differed) or `pending` (the processed
    /// stream was not running; its next start takes them).
    pub state: String,
    /// Output 0: `<fourcc>:<W>x<H>`, or `<fourcc>:raw` for the sensor's size.
    pub output0: String,
    /// Output 1, `None` when off.
    pub output1: Option<String>,
    /// The new producers' generations on the processed sockets, output 0 first (empty unless
    /// changed).
    pub generations: Vec<u64>,
    /// The 3A loop across the change: `kept` or `off` (`None` unless changed).
    pub aaa: Option<String>,
}

/// Reads an `isp-changed ...`, `unchanged ...` or `pending ...` line; `None` for another.
pub fn parse_isp_answer(line: &str) -> Option<IspAnswer> {
    let mut words = line.split_ascii_whitespace();
    let state = match words.next()? {
        "isp-changed" => "changed",
        "unchanged" => "unchanged",
        "pending" => "pending",
        _ => return None,
    };
    let mut answer = IspAnswer {
        state: state.to_string(),
        output0: String::new(),
        output1: None,
        generations: Vec::new(),
        aaa: None,
    };
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        match key {
            "output0" => answer.output0 = value.to_string(),
            "output1" => answer.output1 = (value != "off").then(|| value.to_string()),
            "generation" => {
                answer.generations = value.split(',').filter_map(|g| g.parse().ok()).collect();
            }
            "aaa" => answer.aaa = Some(value.to_string()),
            _ => {}
        }
    }
    (!answer.output0.is_empty()).then_some(answer)
}

/// The answer line to `set_preview`: the active preview topic and tuning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewAnswer {
    pub topic: String,
    pub fps_milli: u32,
    pub max_width: u32,
    pub quality: u8,
}

/// Reads a `preview topic=.. fps_milli=.. max_width=.. quality=..` line; `None` for another.
pub fn parse_preview_answer(line: &str) -> Option<PreviewAnswer> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "preview" {
        return None;
    }
    let (mut topic, mut fps_milli, mut max_width, mut quality) = (None, None, None, None);
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        match key {
            "topic" => topic = Some(value.to_string()),
            "fps_milli" => fps_milli = value.parse().ok(),
            "max_width" => max_width = value.parse().ok(),
            "quality" => quality = value.parse().ok(),
            _ => {}
        }
    }
    Some(PreviewAnswer {
        topic: topic.filter(|t| !t.is_empty())?,
        fps_milli: fps_milli?,
        max_width: max_width?,
        quality: quality?,
    })
}

/// One `camera <id> key=value ...` line of a `list` answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CameraLine {
    pub id: String,
    /// The camera's state word (`streaming`, `backoff`, ...).
    pub state: Option<String>,
    /// The owning backend (`native`, `libcamera`, `v4l2`), `None` before a scan lists it.
    pub owner: Option<String>,
    /// The camera's frame socket, when it is publishing.
    pub socket: Option<PathBuf>,
    pub frames: Option<u64>,
    pub last_id: Option<u64>,
    /// The publish state as one word (`waiting`, `publishing`, `not-publishable_(why)`).
    pub publish: Option<String>,
    /// The health as one word, as the service writes it (spaces are `_`).
    pub health: Option<String>,
    pub readers: Option<u64>,
    pub published: Option<u64>,
    /// The rate asked for, in milli-fps (`None` when nothing asks for one).
    pub requested_milli: Option<u32>,
    /// The backend's reported rate, in milli-fps (`None` when unknown).
    pub achieved_milli: Option<u32>,
    /// The achieved rate in the last frame's metadata, in milli-fps.
    pub achieved_meta_milli: Option<u32>,
    /// The rate measured from the capture timestamps, in milli-fps.
    pub measured_milli: Option<u32>,
    pub rate_clamped: Option<bool>,
    /// Why the rates differ, as the service writes it (one word: spaces are `_`).
    pub rate_reason: Option<String>,
    /// The producer's state as one word: `running`, `retrying:<since_ns>` or `held:<since_ns>`.
    pub producer: Option<String>,
    /// The layout refusal in force, as its values (`layout_refused=<ring|marks>:<found>:<expected>`).
    pub layout_refused: Option<LayoutRefusal>,
    /// The fault code of the camera's last failure (the Daedalus fault table's number).
    pub fault: Option<u32>,
    /// The configured keep window (`keep=`), the most the window grows to.
    pub keep: Option<u64>,
    /// The keep window in force now (`kept=`).
    pub kept: Option<u64>,
    /// The raw ring's buffers, the reserve the camera keeps of them, and the frames the producer
    /// gave back from its keep window (`buffers=`, `reserve=`, `reclaimed=`).
    pub buffers: Option<u64>,
    pub reserve: Option<u64>,
    pub reclaimed: Option<u64>,
    /// Readers cut off for the reserve (`reserve_cuts=`).
    pub reserve_cuts: Option<u64>,
    /// The mode in force: its index (`mode=`, `None` for a V4L2 format with no index), format,
    /// bits, why it was picked (one word) and its text (spaces are `_`).
    pub mode: Option<u16>,
    pub format: Option<String>,
    pub bits: Option<u8>,
    pub mode_reason: Option<String>,
    pub mode_text: Option<String>,
    /// Publishes on which the reserve could not be kept (`bound_unmet=`) even after every holder of
    /// the frame was cut off, adopters included. Zero on a working ring.
    pub bound_unmet: Option<u64>,
    /// Frame-stream discontinuities: each lost resume (the camera was bound again and the sequence
    /// restarts). Not gaps: `skipped` does not count them.
    pub discontinuities: Option<u64>,
    /// The device contract another build's that refuses the camera, by name (`contract_mismatch=`).
    pub contract_mismatch: Option<String>,
    /// The camera's controls count (`controls_seq=`): read `controls` again when it moves.
    pub controls_seq: Option<u64>,
    /// Who the camera is claimed for (`claimed_by=`).
    pub claimed_by: Option<String>,
    /// The mode asked at run time (`mode_asked=`, `<W>x<H>[@fps][_format]`), `None` for the
    /// config's.
    pub mode_asked: Option<String>,
    /// Run-time mode switches that started their new mode (`switches=`).
    pub switches: Option<u64>,
    /// The ISP that made the last processed frame (`isp=`: `pisp`, `soft`, `none`).
    pub isp: Option<String>,
    /// The config's `isp` (`isp_asked=`).
    pub isp_asked: Option<String>,
    /// How raw frames go into the back end's input (`isp_form=`).
    pub isp_form: Option<String>,
    /// Back-end jobs refused (`isp_refused=`).
    pub isp_refused: Option<u64>,
    /// Raw frames the processed stream has no picture for (`isp_skipped=`).
    pub isp_skipped: Option<u64>,
    /// Of those, the ones skipped at an attempt's start, before its ISP made a picture
    /// (`isp_start_skipped=`).
    pub isp_start_skipped: Option<u64>,
    /// Raw frames an ISP made a picture for, and those asked for (`isp_made=<made>/<asked>`).
    pub isp_made: Option<(u64, u64)>,
    /// Why frames go without a picture now (`isp_short=`, one word: spaces are `_`).
    pub isp_short: Option<String>,
    /// Why `isp = "auto"` runs the soft ISP: the back end's refusal (`isp_fallback=`, one word).
    pub isp_fallback: Option<String>,
    /// Settings the ISP in force leaves out, each with why (`isp_left_out=`, one word).
    pub isp_left_out: Option<String>,
    /// Switches to the soft ISP and back (`isp_switches=<to_soft>/<to_pisp>`).
    pub isp_switches: Option<(u64, u64)>,
    /// Frames published on isp0 and isp1 (`isp_published=a/b`).
    pub isp_published: Option<(u64, u64)>,
    /// The preview's Orion topic (`preview=`), `None` without one.
    pub preview: Option<String>,
    /// JPEGs the preview published (`preview_sent=`).
    pub preview_sent: Option<u64>,
    /// Frames dropped unencoded with no subscriber (`preview_idle=`).
    pub preview_idle: Option<u64>,
    /// JPEGs over the size limit, not published (`preview_too_big=`).
    pub preview_too_big: Option<u64>,
    /// Frames refused or that failed to encode or publish (`preview_failed=`).
    pub preview_failed: Option<u64>,
    /// The topic's subscribers (`preview_viewers=`).
    pub preview_viewers: Option<u64>,
    /// The mean encode time per JPEG, µs (`preview_encode_us=`).
    pub preview_encode_us: Option<u64>,
    /// Live windowed preview throughput, bytes per second (`preview_bytes_per_sec=`).
    pub preview_bytes_per_sec: Option<u64>,
    /// Mean published JPEG size over the live window, bytes (`preview_avg_frame_bytes=`).
    pub preview_avg_frame_bytes: Option<u32>,
    /// Live windowed preview publish rate, milli-fps (`preview_achieved_fps=`).
    pub preview_achieved_fps_milli: Option<u32>,
    /// Why the preview could not be made (`preview_reason=`, one word).
    pub preview_reason: Option<String>,
    /// Readers on isp0 and isp1 (`isp_readers=a/b`).
    pub isp_readers: Option<(u64, u64)>,
    /// Each processed output's ring: buffers, reserve and readers cut off for the reserve
    /// (`isp_buffers=a/b`, `isp_reserve=a/b`, `isp_reserve_cuts=a/b`; `None` for an output that
    /// is not up).
    pub isp_buffers: [Option<u64>; 2],
    pub isp_reserve: [Option<u64>; 2],
    pub isp_reserve_cuts: [Option<u64>; 2],
    /// The processed sockets (`isp0_socket=`, `isp1_socket=`).
    pub isp_sockets: [Option<PathBuf>; 2],
    /// The processed outputs in force (`isp_out0=<fourcc>:<W>x<H>|<fourcc>:raw`,
    /// `isp_out1=<fourcc>:<W>x<H>|off`); `None` before the processed stream first opens.
    pub isp_outputs: [Option<String>; 2],
    /// Whether the outputs were asked at run time with `isp` (`isp_out_asked=yes|no`).
    pub isp_outputs_asked: Option<bool>,
    /// Run-time output changes that took effect (`isp_changes=`).
    pub isp_changes: Option<u64>,
    /// The 3A loop on the processed stream (`isp_3a=`): `none` without it, else what it moves
    /// (`ae`, `awb`, `ae,awb`, or `manual` when both are held).
    pub isp_3a: Option<String>,
    /// AE's state (`ae_state=`): `converging`, `settled`, or `-` when AE does not run.
    pub ae_state: Option<String>,
    /// The red and blue gains in force, in thousandths of green's (`wb_gains=<r>/<b>`).
    pub wb_gains: Option<(u64, u64)>,
    /// The colour temperature AWB estimates or the one set, in kelvin (`colour_temperature=`).
    pub colour_temperature: Option<u32>,
    /// The zones' mean R/G and B/G in thousandths while AWB finds the scene outside the
    /// tuning's colour range (`awb_outside=<r/g>/<b/g>`; `-` while inside it).
    pub awb_outside: Option<(u64, u64)>,
    /// The loop's statistics on one frame in this many and one quad row in this many
    /// (`aaa_stats=<every>/<rows>`).
    pub aaa_stats: Option<(u64, u64)>,
    /// Flicker avoidance (`flicker=`: `off`, `50`, `60`, `auto`).
    pub flicker: Option<String>,
    /// The analogue gain asked for last and the one the sensor reports in force, in thousandths
    /// (`gain_requested=`, `gain_applied=`; `unknown` is `None`), and its clamp in a word.
    pub gain_requested: Option<u32>,
    pub gain_applied: Option<u32>,
    pub gain_clamp: Option<String>,
    /// The tuning the 3A loop runs (`aaa_tuning=`, one word) and why it does not run, if so
    /// (`aaa_reason=`).
    pub aaa_tuning: Option<String>,
    pub aaa_reason: Option<String>,
    /// When the ISP reason was noted, CLOCK_MONOTONIC ns (`isp_reason_at=`).
    pub isp_reason_at_ns: Option<u64>,
    /// Why the ISP in force is not the one asked for, or the last refusal (`isp_reason=`, one word:
    /// spaces are `_`).
    pub isp_reason: Option<String>,
    /// The last failure's message: the free text at the end of the line.
    pub last_error: Option<String>,
}

/// One `copy copies=.. bytes=.. site=..` line of a `list` answer: a site where frame bytes were
/// copied, in the service's process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyLine {
    pub copies: u64,
    /// Bytes written by the copies.
    pub bytes: u64,
    /// Bytes read, for a site whose copy changes the form (`bytes_read=`; `None` when the line
    /// does not say: the same as `bytes`).
    pub bytes_read: Option<u64>,
    /// The site's name (free text: it may hold spaces).
    pub site: String,
}

/// The lines of a `list` answer that a client reads. Anything else (the `ok`, an `err`, a kind a
/// later service adds) is skipped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub cameras: Vec<CameraLine>,
    pub copies: Vec<CopyLine>,
}

/// Reads a `list` answer (its lines, with or without the closing `ok`).
pub fn parse_list<S: AsRef<str>>(lines: &[S]) -> Listing {
    let mut listing = Listing::default();
    for line in lines {
        let line = line.as_ref();
        if line.starts_with("camera ") {
            listing.cameras.extend(parse_camera_line(line));
        } else if line.starts_with("copy ") {
            listing.copies.extend(parse_copy_line(line));
        }
    }
    listing
}

/// `isp_3a=`: `-` without a processed stream, `none` without the 3A loop, else what the loop
/// moves (`ae`, `awb`, both as `ae,awb`, or `manual` when both are held).
fn aaa_running(status: &CameraStatus) -> &'static str {
    let aaa = &status.aaa;
    if status.isp.asked == crate::config::IspMode::None {
        "-"
    } else if !aaa.running {
        "none"
    } else {
        match (aaa.ae, aaa.awb) {
            (true, true) => "ae,awb",
            (true, false) => "ae",
            (false, true) => "awb",
            (false, false) => "manual",
        }
    }
}

/// One camera line. The free text `last_error` is everything after its key.
pub fn parse_camera_line(line: &str) -> Option<CameraLine> {
    let (head, last_error) = match line.find(" last_error=") {
        Some(at) => (&line[..at], Some(&line[at + " last_error=".len()..])),
        None => (line, None),
    };
    let mut words = head.split_ascii_whitespace();
    if words.next()? != "camera" {
        return None;
    }
    let mut camera = CameraLine {
        id: words.next()?.to_string(),
        ..CameraLine::default()
    };
    let mut seen = Vec::new();
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let dash = value == "-";
        let text = (!dash).then(|| value.to_string());
        let number = value.parse::<u64>().ok();
        let milli = value.parse::<u32>().ok();
        match key {
            "state" => camera.state = text,
            "owner" => camera.owner = text,
            "socket" => camera.socket = text.map(PathBuf::from),
            "frames" => camera.frames = number,
            "last_id" => camera.last_id = number,
            "publish" => camera.publish = text,
            "health" => camera.health = text,
            "readers" => camera.readers = number,
            "published" => camera.published = number,
            "requested" => camera.requested_milli = milli,
            "achieved" => camera.achieved_milli = milli,
            "achieved_meta" => camera.achieved_meta_milli = milli,
            "measured" => camera.measured_milli = milli,
            "rate_clamped" => camera.rate_clamped = value.parse::<bool>().ok(),
            "rate_reason" => camera.rate_reason = text,
            "producer" => camera.producer = text,
            "layout_refused" => camera.layout_refused = parse_layout(value),
            "fault" => camera.fault = value.parse::<u32>().ok(),
            "keep" => camera.keep = number,
            "kept" => camera.kept = number,
            "buffers" => camera.buffers = number,
            "reserve" => camera.reserve = number,
            "reclaimed" => camera.reclaimed = number,
            "reserve_cuts" => camera.reserve_cuts = number,
            "mode" => camera.mode = value.parse().ok(),
            "format" => camera.format = text,
            "bits" => camera.bits = value.parse().ok(),
            "mode_reason" => camera.mode_reason = text,
            "mode_text" => camera.mode_text = text,
            "bound_unmet" => camera.bound_unmet = number,
            "discontinuities" => camera.discontinuities = number,
            "contract_mismatch" => camera.contract_mismatch = text,
            "controls_seq" => camera.controls_seq = number,
            "claimed_by" => camera.claimed_by = text,
            "mode_asked" => camera.mode_asked = text,
            "switches" => camera.switches = number,
            "isp" => camera.isp = text,
            "isp_asked" => camera.isp_asked = text,
            "isp_form" => camera.isp_form = text,
            "isp_refused" => camera.isp_refused = number,
            "isp_skipped" => camera.isp_skipped = number,
            "isp_start_skipped" => camera.isp_start_skipped = number,
            "isp_made" => camera.isp_made = pair(value),
            "isp_short" => camera.isp_short = text,
            "isp_fallback" => camera.isp_fallback = text,
            "isp_left_out" => camera.isp_left_out = text,
            "isp_switches" => camera.isp_switches = pair(value),
            "isp_published" => camera.isp_published = pair(value),
            "isp_readers" => camera.isp_readers = pair(value),
            "isp_buffers" => camera.isp_buffers = per_output(value),
            "isp_reserve" => camera.isp_reserve = per_output(value),
            "isp_reserve_cuts" => camera.isp_reserve_cuts = per_output(value),
            "isp0_socket" => camera.isp_sockets[0] = text.map(PathBuf::from),
            "isp1_socket" => camera.isp_sockets[1] = text.map(PathBuf::from),
            "isp_out0" => camera.isp_outputs[0] = text,
            "isp_out1" => camera.isp_outputs[1] = text,
            "isp_out_asked" => camera.isp_outputs_asked = Some(value == "yes"),
            "isp_changes" => camera.isp_changes = number,
            "isp_3a" => camera.isp_3a = text,
            "ae_state" => camera.ae_state = text,
            "wb_gains" => camera.wb_gains = pair(value),
            "colour_temperature" => camera.colour_temperature = milli,
            "awb_outside" => camera.awb_outside = pair(value),
            "aaa_stats" => camera.aaa_stats = pair(value),
            "flicker" => camera.flicker = text,
            "gain_requested" => camera.gain_requested = milli,
            "gain_applied" => camera.gain_applied = milli,
            "gain_clamp" => camera.gain_clamp = text,
            "aaa_tuning" => camera.aaa_tuning = text,
            "aaa_reason" => camera.aaa_reason = text,
            "preview" => camera.preview = text,
            "preview_sent" => camera.preview_sent = number,
            "preview_idle" => camera.preview_idle = number,
            "preview_too_big" => camera.preview_too_big = number,
            "preview_failed" => camera.preview_failed = number,
            "preview_viewers" => camera.preview_viewers = number,
            "preview_encode_us" => camera.preview_encode_us = number,
            "preview_bytes_per_sec" => camera.preview_bytes_per_sec = number,
            "preview_avg_frame_bytes" => camera.preview_avg_frame_bytes = milli,
            "preview_achieved_fps" => camera.preview_achieved_fps_milli = milli,
            "preview_reason" => camera.preview_reason = text,
            "isp_reason_at" => camera.isp_reason_at_ns = number,
            "isp_reason" => camera.isp_reason = text,
            _ => {}
        }
    }
    camera.last_error = last_error.filter(|text| *text != "-").map(str::to_string);
    Some(camera)
}

/// `<a>/<b>` as two numbers.
/// Reads [`RingPair`]'s text: `a/b` with `-` for an output with none; `-` alone is neither.
fn per_output(value: &str) -> [Option<u64>; 2] {
    match value.split_once('/') {
        Some((a, b)) => [a.parse().ok(), b.parse().ok()],
        None => [None, None],
    }
}

fn pair(value: &str) -> Option<(u64, u64)> {
    let (a, b) = value.split_once('/')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// Reads [`DisplayLayout`]'s text; `-` and anything else is `None`.
fn parse_layout(value: &str) -> Option<LayoutRefusal> {
    let mut parts = value.split(':');
    let which = match parts.next()? {
        "ring" => SharedLayout::Ring,
        "marks" => SharedLayout::Marks,
        _ => return None,
    };
    let found = parts.next()?.parse().ok()?;
    let expected = parts.next()?.parse().ok()?;
    Some(LayoutRefusal {
        which,
        found,
        expected,
    })
}

/// One copy line: `copy copies=.. bytes=.. site=<free text>`.
pub fn parse_copy_line(line: &str) -> Option<CopyLine> {
    let rest = line.strip_prefix("copy ")?;
    let (head, site) = rest.split_once(" site=")?;
    let (mut copies, mut bytes, mut bytes_read) = (None, None, None);
    for word in head.split_ascii_whitespace() {
        match word.split_once('=') {
            Some(("copies", v)) => copies = v.parse().ok(),
            Some(("bytes", v)) => bytes = v.parse().ok(),
            Some(("bytes_read", v)) => bytes_read = v.parse().ok(),
            _ => {}
        }
    }
    Some(CopyLine {
        copies: copies?,
        bytes: bytes?,
        bytes_read,
        site: site.to_string(),
    })
}

/// One `control` line of a `controls` answer: a standard control as this camera has it. A field
/// shown as `unknown` (the backend cannot say) is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlLine {
    /// The control's name, as `Control::name` gives it.
    pub name: String,
    /// The value in force.
    pub value: Shown,
    /// The value asked for, when it is not the one in force.
    pub asked: Option<Shown>,
    /// The control's documented unit (`-` for none).
    pub unit: Option<String>,
    pub range: Option<Span>,
    /// Raw `range=` token when not `unknown` (preserves signed float ranges such as `-8..8` or
    /// `-1..1` and enum ranges such as `off|50|60|auto` that do not fit [`Span`]).
    pub range_text: Option<String>,
    pub step: Option<u32>,
    pub default: Option<Shown>,
    pub effective: Option<(u32, u32)>,
    pub auto: Option<bool>,
    pub access: Access,
}

/// A control's value as the `controls` answer shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// `-`: no frame has arrived, so there is no value yet.
    NoFrame,
    /// `rect`: a crop, which the answer does not give a number for.
    Rect,
    Value(ControlValue),
    /// A finite non-`u32` numeric value shown by a 3A/ISP control (for example `-0.50` or `1.25`).
    Text(String),
}

/// One `device` line of a `controls` (or `getd`) answer with its `entry` lines: a control the camera
/// has, in the device's own units, by the backend's id. A field shown as `unknown` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLine {
    pub id: u32,
    pub name: String,
    pub kind: DeviceKind,
    pub access: Access,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub step: Option<u64>,
    pub default: Option<i64>,
    pub effective: Option<(i64, i64)>,
    pub value: Option<i64>,
    /// The standard control's name, when the device control is one.
    pub standard: Option<String>,
    pub menu: Vec<MenuEntry>,
    /// A `kind=float` line's numbers (its integer fields are `None`).
    pub real: Option<RealValues>,
    /// A `kind=rect` line's rectangles (its integer fields are `None`).
    pub rect: Option<RectValues>,
}

/// A whole `controls` answer: its count, the standard controls and the device controls.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ControlsAnswer {
    /// The `seq` line: the camera's `controls_seq` when the answer was made.
    pub seq: Option<u64>,
    pub standard: Vec<ControlLine>,
    pub device: Vec<DeviceLine>,
}

/// Reads a `controls` answer (its lines, with or without the closing `ok`): the `control` lines.
pub fn parse_controls<S: AsRef<str>>(lines: &[S]) -> Vec<ControlLine> {
    parse_controls_answer(lines).standard
}

/// Reads a whole `controls` or `getd` answer. Unknown line kinds and fields are skipped; an `entry`
/// line belongs to the `device` line before it with the same id.
pub fn parse_controls_answer<S: AsRef<str>>(lines: &[S]) -> ControlsAnswer {
    let mut answer = ControlsAnswer::default();
    for line in lines {
        let line = line.as_ref();
        let mut words = line.split_ascii_whitespace();
        match words.next() {
            Some("seq") => answer.seq = words.next().and_then(|n| n.parse().ok()),
            Some("control") => answer.standard.extend(parse_control_line(line)),
            Some("device") => answer.device.extend(parse_device_line(line)),
            Some("entry") => {
                let (Some(id), Some(value)) = (
                    words.next().and_then(parse_device_id),
                    words.next().and_then(|v| v.parse::<i64>().ok()),
                ) else {
                    continue;
                };
                let label = words.collect::<Vec<_>>().join(" ");
                if let Some(device) = answer.device.last_mut().filter(|d| d.id == id) {
                    device.menu.push(MenuEntry {
                        value,
                        label: (!label.is_empty()).then_some(label),
                    });
                }
            }
            _ => {}
        }
    }
    answer
}

fn known<T: std::str::FromStr>(text: &str) -> Option<T> {
    (text != "unknown").then(|| text.parse().ok()).flatten()
}

fn parse_control_line(line: &str) -> Option<ControlLine> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "control" {
        return None;
    }
    let mut parsed = ControlLine {
        name: words.next()?.to_string(),
        value: Shown::NoFrame,
        asked: None,
        unit: None,
        range: None,
        range_text: None,
        step: None,
        default: None,
        effective: None,
        auto: None,
        access: Access::ReadWrite,
    };
    let mut raw_value = None;
    let mut raw_default = None;
    for word in words {
        let Some((key, text)) = word.split_once('=') else {
            continue;
        };
        match key {
            "value" => raw_value = Some(text),
            "asked" => parsed.asked = parse_shown(text),
            "unit" => parsed.unit = (text != "-").then(|| text.to_string()),
            "range" => {
                parsed.range = parse_span(text);
                parsed.range_text = (text != "unknown").then(|| text.to_string());
            }
            "step" => parsed.step = known(text),
            "default" => raw_default = Some(text),
            "effective" => parsed.effective = parse_pair(text),
            "auto" => parsed.auto = known(text),
            "access" => parsed.access = Access::from_name(text).unwrap_or_default(),
            _ => {}
        }
    }
    let in_enum = |text: &str| {
        parsed
            .range_text
            .as_deref()
            .is_some_and(|r| r.contains('|') && r.split('|').any(|opt| opt == text))
    };
    parsed.default = raw_default.and_then(|text| {
        (text != "unknown")
            .then(|| {
                parse_shown(text).or_else(|| in_enum(text).then(|| Shown::Text(text.to_string())))
            })
            .flatten()
    });
    parsed.value = raw_value.and_then(|text| {
        parse_shown(text).or_else(|| in_enum(text).then(|| Shown::Text(text.to_string())))
    })?;
    Some(parsed)
}

fn parse_device_line(line: &str) -> Option<DeviceLine> {
    let (head, name) = match line.find(" name=") {
        Some(at) => (&line[..at], line[at + " name=".len()..].to_string()),
        None => (line, String::new()),
    };
    let mut words = head.split_ascii_whitespace();
    if words.next()? != "device" {
        return None;
    }
    let mut parsed = DeviceLine {
        id: parse_device_id(words.next()?)?,
        name,
        kind: DeviceKind::Other,
        access: Access::ReadWrite,
        min: None,
        max: None,
        step: None,
        default: None,
        effective: None,
        value: None,
        standard: None,
        menu: Vec::new(),
        real: None,
        rect: None,
    };
    // The numbers are read once the kind is known: an integer, a real or a rectangle.
    let [mut min, mut max, mut default, mut effective, mut value] = [""; 5];
    for word in words {
        let Some((key, text)) = word.split_once('=') else {
            continue;
        };
        match key {
            "kind" => parsed.kind = kind_named(text).unwrap_or(DeviceKind::Other),
            "access" => parsed.access = Access::from_name(text).unwrap_or_default(),
            "min" => min = text,
            "max" => max = text,
            "step" => parsed.step = known(text),
            "default" => default = text,
            "effective" => effective = text,
            "value" => value = text,
            "standard" => parsed.standard = (text != "-").then(|| text.to_string()),
            _ => {}
        }
    }
    match parsed.kind {
        DeviceKind::Float => {
            let real = |t: &str| known::<f32>(t).filter(|v| v.is_finite()).map(Real);
            parsed.real = Some(RealValues {
                min: real(min),
                max: real(max),
                default: real(default),
                effective: effective
                    .split_once("..")
                    .and_then(|(lo, hi)| real(lo).zip(real(hi))),
                value: real(value),
            });
        }
        DeviceKind::Rect => {
            parsed.rect = Some(RectValues {
                min: parse_rect(min),
                max: parse_rect(max),
                default: parse_rect(default),
                value: parse_rect(value),
            });
        }
        _ => {
            parsed.min = known(min);
            parsed.max = known(max);
            parsed.default = known(default);
            parsed.effective = parse_pair(effective);
            parsed.value = known(value);
        }
    }
    Some(parsed)
}

/// The `value=` word of a `controls` line, as `show` writes it.
fn parse_shown(text: &str) -> Option<Shown> {
    Some(match text {
        "-" => Shown::NoFrame,
        "rect" => Shown::Rect,
        "auto" => Shown::Value(ControlValue::Auto),
        "on" => Shown::Value(ControlValue::Flag(true)),
        "off" => Shown::Value(ControlValue::Flag(false)),
        number => match number.parse::<u32>() {
            Ok(v) => Shown::Value(ControlValue::Manual(v)),
            Err(_) if number.parse::<f64>().is_ok_and(f64::is_finite) => {
                Shown::Text(number.to_string())
            }
            Err(_) => return None,
        },
    })
}

fn control_named(name: &str) -> Option<Control> {
    Control::ALL.into_iter().find(|c| c.name() == name)
}

fn parse_value(text: &str) -> Option<ControlValue> {
    match text {
        "auto" => Some(ControlValue::Auto),
        "on" => Some(ControlValue::Flag(true)),
        "off" => Some(ControlValue::Flag(false)),
        number => number.parse::<u32>().ok().map(ControlValue::Manual),
    }
}

fn show(value: ControlValue) -> String {
    match value {
        ControlValue::Auto => "auto".to_string(),
        ControlValue::Manual(v) => v.to_string(),
        ControlValue::Flag(true) => "on".to_string(),
        ControlValue::Flag(false) => "off".to_string(),
        ControlValue::Crop(_) => "rect".to_string(),
    }
}

fn span(span: Span) -> String {
    match span {
        Span::Manual { min, max } => format!("{min}..{max}"),
        Span::Flag => "flag".to_string(),
        Span::Rect => "rect".to_string(),
    }
}

fn parse_span(text: &str) -> Option<Span> {
    match text {
        "flag" => Some(Span::Flag),
        "rect" => Some(Span::Rect),
        _ => {
            let (min, max) = text.split_once("..")?;
            Some(Span::Manual {
                min: min.parse().ok()?,
                max: max.parse().ok()?,
            })
        }
    }
}

fn parse_pair<T: std::str::FromStr>(text: &str) -> Option<(T, T)> {
    let (lo, hi) = text.split_once("..")?;
    Some((lo.parse().ok()?, hi.parse().ok()?))
}

/// Free text as one line, cut to a sane length.
fn one_line(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    clip(&flat)
}

fn clip(text: &str) -> String {
    const LIMIT: usize = 200;
    if text.len() <= LIMIT {
        return text.to_string();
    }
    let mut end = LIMIT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CameraConfig;
    use crate::slot::Slot;
    use styx_format::FourCc;

    /// A slot whose worker is the test: the commands come back on the receiver.
    fn slot_with_worker(id: &str) -> (Arc<Slot>, mpsc::Receiver<Command>) {
        let (tx, rx) = mpsc::channel();
        let settings = CameraConfig {
            width: Some(320),
            height: Some(40),
            ..CameraConfig::default()
        };
        (Arc::new(Slot::new(id.to_string(), settings, tx)), rx)
    }

    #[test]
    fn a_second_switch_while_one_is_in_progress_is_refused_and_the_first_is_answered() {
        let (slot, worker) = slot_with_worker("cam0");
        let first = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || switch_mode(&slot, "640x40", None))
        };
        // The first switch reaches the worker, which has not answered yet.
        let Ok(Command::Mode(asked)) = worker.recv_timeout(Duration::from_secs(5)) else {
            panic!("the worker gets the first switch");
        };
        assert_eq!(asked.ask.to_string(), "640x40");
        assert_eq!(
            switch_mode(&slot, "320x40", None),
            vec!["err camera cam0 is switching".to_string()],
            "a second switch is refused, not queued"
        );
        assert!(
            worker.try_recv().is_err(),
            "nothing reached the worker for the second switch"
        );
        // The worker answers the first and clears the flag; a switch after it is taken.
        let reply = asked.reply.expect("the first waits for its answer");
        slot.switching.store(false, Ordering::Release);
        reply
            .send(Ok("switched mode=1 size=640x40".to_string()))
            .expect("the first still waits");
        assert_eq!(
            first.join().expect("the first switch"),
            vec!["switched mode=1 size=640x40".to_string(), "ok".to_string()]
        );
        let again = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || switch_mode(&slot, "320x40", None))
        };
        let Ok(Command::Mode(asked)) = worker.recv_timeout(Duration::from_secs(5)) else {
            panic!("a switch after the first reaches the worker");
        };
        slot.switching.store(false, Ordering::Release);
        let _ = asked.reply.expect("waits").send(Err("refused".to_string()));
        assert_eq!(
            again.join().expect("joined"),
            vec!["err refused".to_string()]
        );
    }

    #[test]
    fn a_switch_is_checked_against_the_listed_modes_and_a_recording_has_none() {
        let (slot, worker) = slot_with_worker("cam0");
        slot.set_modes(vec![crate::mode::ModeLine {
            index: 0,
            width: 320,
            height: 40,
            bit_depth: 10,
            format: Some(FourCc::new(*b"pRAA")),
            max_fps_milli: 119_990,
            line_time_ps: 9_100_000,
            frame_offset_ps: 0,
            frame_length_min: 916,
        }]);
        let refused = switch_mode(&slot, "800x600", None);
        assert_eq!(refused.len(), 1);
        assert!(
            refused[0].starts_with("err no mode 800x600; modes: 320x40@119.990 pRAA"),
            "{refused:?}"
        );
        let refused = switch_mode(&slot, "320x40@240", None);
        assert!(
            refused[0].contains("the fastest 320x40 runs at 119.990"),
            "{refused:?}"
        );
        assert!(switch_mode(&slot, "320x40", Some("YUYV"))[0].starts_with("err no mode"));
        assert!(switch_mode(&slot, "320", None)[0].starts_with("err a mode is"));
        assert!(
            worker.try_recv().is_err(),
            "no refused switch reached the worker"
        );
        assert!(!slot.switching.load(Ordering::Acquire));
        assert_eq!(
            modes(&slot),
            vec![
                "mode 0 320x40 max_fps=119.990 bits=10 format=pRAA".to_string(),
                "ok".to_string()
            ]
        );

        let (tx, _rx) = mpsc::channel();
        let replay = Slot::new(
            "rec".to_string(),
            CameraConfig {
                replay: Some(PathBuf::from("/nonexistent.styxrec")),
                ..CameraConfig::default()
            },
            tx,
        );
        let refusal = vec![
            "err camera rec is a recording; it has the one mode it was recorded at".to_string(),
        ];
        assert_eq!(switch_mode(&replay, "320x40", None), refusal);
        assert_eq!(modes(&replay), refusal);
    }

    fn slot(id: &str) -> Slot {
        let (tx, _rx) = mpsc::channel();
        let settings = CameraConfig {
            fps_milli: Some(60_000),
            ..CameraConfig::default()
        };
        Slot::new(id.to_string(), settings, tx)
    }

    #[test]
    fn isp_refuses_before_anything_changes_and_a_stopped_stream_takes_it_at_its_next_start() {
        // No processed stream on the camera: refused.
        let plain = slot("lemnos:cam0");
        assert_eq!(
            change_isp(&plain, &["size=160x20"]),
            ["err camera lemnos:cam0 has no processed stream (isp is not set)"]
        );
        let (tx, _rx) = mpsc::channel();
        let slot = Slot::new(
            "lemnos:cam1".to_string(),
            CameraConfig {
                fps_milli: Some(60_000),
                isp: Some(crate::config::IspMode::Soft),
                ..CameraConfig::default()
            },
            tx,
        );
        // Words it does not take.
        for (keys, why) in [
            (
                &["width=3"][..],
                "err isp takes format=, size=, second= and rotation=, not width=3",
            ),
            (
                &["rotation=45"][..],
                "err rotation=45 is not 0, 90, 180 or 270",
            ),
            (&["size=3"][..], "err 3 is not <W>x<H>"),
            (&["size=0x4"][..], "err 0x4 is not <W>x<H>"),
            (
                &["format=TOOLONG"][..],
                "err TOOLONG is not a four-character code",
            ),
            (
                &["second=160x20"][..],
                "err second=160x20 is not <fourcc>:<W>x<H>, <fourcc>:<W>x0, <fourcc>:half or off",
            ),
        ] {
            assert_eq!(change_isp(&slot, keys), [why], "{keys:?}");
        }
        // The config's outputs, asked again: nothing to do.
        assert_eq!(
            change_isp(&slot, &["second=off"]),
            ["unchanged output0=NV12:raw output1=off", "ok"]
        );
        // A switch in progress refuses it.
        slot.switching.store(true, Ordering::Release);
        assert_eq!(
            change_isp(&slot, &["size=160x20"]),
            ["err camera lemnos:cam1 is switching"]
        );
        slot.switching.store(false, Ordering::Release);
        // No ISP thread: kept for the next start, and listed as asked.
        assert_eq!(
            change_isp(&slot, &["format=RGB3", "size=160x20"]),
            ["pending output0=RGB3:160x20 output1=off", "ok"]
        );
        assert!(!slot.switching.load(Ordering::Acquire));
        assert_eq!(
            slot.isp_outputs_asked().map(|o| o.to_string()).as_deref(),
            Some("output0=RGB3:160x20 output1=off")
        );
        let cam = parse_camera_line(&camera_line(&slot.snapshot())).expect("a camera line");
        assert_eq!(cam.isp_outputs_asked, Some(true));
        assert_eq!(cam.isp_changes, Some(0));
        // The next ask starts from the asked outputs, not the config's.
        assert_eq!(
            change_isp(&slot, &["second=GREY:80x10"]),
            ["pending output0=RGB3:160x20 output1=GREY:80x10", "ok"]
        );
        // Aspect-preserving second output forms: `<fourcc>:half` and `<fourcc>:<W>x0`.
        assert_eq!(
            change_isp(&slot, &["second=NV12:half"]),
            ["pending output0=RGB3:160x20 output1=NV12:half", "ok"]
        );
        assert_eq!(
            change_isp(&slot, &["second=NV12:640x0"]),
            ["pending output0=RGB3:160x20 output1=NV12:640x0", "ok"]
        );
        assert!(change_isp(&slot, &["second=NV12:0x400"])[0].starts_with("err "));
    }

    /// `parse_mode_line` as it was before V4L2 sizes were listed: what a client built then reads.
    fn old_parse_mode_line(line: &str) -> Option<ModeEntry> {
        let mut words = line.split_ascii_whitespace();
        if words.next()? != "mode" {
            return None;
        }
        let index = words.next()?.parse().ok()?;
        let (w, h) = words.next()?.split_once('x')?;
        let mut entry = ModeEntry {
            index,
            width: w.parse().ok()?,
            height: h.parse().ok()?,
            max_fps_milli: 0,
            bits: 0,
            format: None,
            current: false,
        };
        for word in words {
            match word.split_once('=') {
                Some(("max_fps", v)) => entry.max_fps_milli = milli_of(v)?,
                Some(("bits", v)) => entry.bits = v.parse().ok()?,
                Some(("format", v)) => entry.format = (v != "none").then(|| v.to_string()),
                None if word == "current" => entry.current = true,
                _ => {}
            }
        }
        Some(entry)
    }

    #[test]
    fn a_v4l2_modes_answer_reads_in_full_and_an_old_client_skips_what_it_does_not_know() {
        let answer = [
            "mode 0 640x480 max_fps=30.000 bits=8 format=YUYV current",
            "mode 1 1280x720 max_fps=- bits=8 format=YUYV",
            "range 2 16x16 1920x1080 step=16x8 max_fps=60.000 bits=- format=MJPG",
            "ok",
        ];
        let modes: Vec<ModeEntry> = answer.iter().filter_map(|l| parse_mode_line(l)).collect();
        assert_eq!(modes.len(), 2);
        assert_eq!((modes[0].max_fps_milli, modes[0].bits), (30_000, 8));
        assert!(modes[0].current);
        assert_eq!(modes[1].max_fps_milli, 0, "`-` reads as not known");
        let ranges: Vec<RangeEntry> = answer.iter().filter_map(|l| parse_range_line(l)).collect();
        assert_eq!(
            ranges,
            [RangeEntry {
                index: 2,
                min: (16, 16),
                max: (1920, 1080),
                step: (16, 8),
                max_fps_milli: 60_000,
                bits: 0,
                format: Some("MJPG".to_string()),
                current: false,
            }]
        );
        // A client built before: the `range` line and the line with a `-` are passed over, the
        // rest read as before, and the answer as a whole is still read.
        let old: Vec<ModeEntry> = answer
            .iter()
            .filter_map(|l| old_parse_mode_line(l))
            .collect();
        assert_eq!(old, modes[..1]);
    }

    #[test]
    fn an_isp_answer_reads_back() {
        let changed =
            parse_isp_answer("isp-changed output0=NV12:160x20 output1=off generation=4,3 aaa=kept")
                .expect("an isp line");
        assert_eq!(changed.state, "changed");
        assert_eq!(changed.output0, "NV12:160x20");
        assert_eq!(changed.output1, None);
        assert_eq!(changed.generations, [4, 3]);
        assert_eq!(changed.aaa.as_deref(), Some("kept"));
        let pending =
            parse_isp_answer("pending output0=NV12:raw output1=GREY:80x10").expect("an isp line");
        assert_eq!(pending.state, "pending");
        assert_eq!(pending.output1.as_deref(), Some("GREY:80x10"));
        assert!(pending.generations.is_empty());
        assert_eq!(parse_isp_answer("switched mode=0 size=320x40"), None);
    }

    #[test]
    fn a_camera_line_the_service_writes_reads_back_field_for_field() {
        let slot = slot("lemnos:cam0");
        let line = camera_line(&slot.snapshot());
        let cam = parse_camera_line(&line).expect("a camera line");
        assert_eq!(cam.id, "lemnos:cam0");
        assert_eq!(cam.state.as_deref(), Some("absent"));
        assert_eq!(cam.owner, None, "no owner before a scan lists the camera");
        assert_eq!(cam.socket, None);
        assert_eq!(cam.frames, Some(0));
        assert_eq!(cam.requested_milli, Some(60_000));
        assert_eq!(cam.achieved_milli, None, "`unknown` reads as absent");
        assert_eq!(cam.measured_milli, None, "`none` reads as absent");
        assert_eq!(cam.last_error, None);
    }

    #[test]
    fn a_contract_mismatch_is_its_name_and_its_sentence_is_the_text_with_the_fault_code() {
        // The camera the board's Lemnos refuses: the contract's name as a field, the fault code, and
        // the sentence the Lemnos error gives (both hashes) as the text.
        let slot = slot("lemnos:cam0");
        let sentence = "this Styx and the board's Lemnos are different builds: contract camera.sensor/1: a base method is laid out differently (the device's base hash 0x4d6f4b4bddf78636, this client's 0x33b860b02987233d)";
        slot.set_contract(Some("camera.sensor/1".to_string()));
        slot.failed(sentence.to_string(), 1);
        let line = camera_line(&slot.snapshot());
        assert!(
            line.contains(
                "fault=12 bound_unmet=0 discontinuities=0 contract_mismatch=camera.sensor/1 controls_seq=0 claimed_by=- isp=none isp_asked=none isp_form=- isp_refused=0 isp_skipped=0 isp_start_skipped=0 isp_made=0/0 isp_short=- isp_fallback=- isp_left_out=- isp_switches=0/0 isp_published=0/0 isp_dropped=0/0 isp_readers=0/0 isp_buffers=- isp_reserve=- isp_reserve_cuts=- isp0_socket=- isp1_socket=- isp_out0=- isp_out1=- isp_out_asked=no isp_changes=0 isp_3a=- ae_state=- wb_gains=- colour_temperature=- awb_outside=- aaa_stats=- flicker=- gain_requested=- gain_applied=- gain_clamp=- aaa_tuning=- aaa_reason=- preview=- preview_sent=0 preview_idle=0 preview_too_big=0 preview_failed=0 preview_viewers=0 preview_encode_us=- preview_bytes_per_sec=0 preview_avg_frame_bytes=0 preview_achieved_fps=0 preview_reason=- isp_reason_at=- isp_reason=- last_error=this Styx and the board's Lemnos are different builds: contract camera.sensor/1"
            ),
            "{line}"
        );
        let cam = parse_camera_line(&line).expect("a camera line");
        assert_eq!(cam.contract_mismatch.as_deref(), Some("camera.sensor/1"));
        assert_eq!(cam.fault, Some(12));
        assert_eq!(cam.last_error.as_deref(), Some(sentence));
        slot.set_contract(None);
        let cam = parse_camera_line(&camera_line(&slot.snapshot())).expect("a camera line");
        assert_eq!(cam.contract_mismatch, None);
        assert_eq!(cam.fault, None);
    }

    #[test]
    fn a_layout_refusal_injected_at_the_status_shows_as_fields_before_the_text() {
        // The status a native session reports when its frame stream refuses the other side's
        // layout: the refusal's values and the fault code, then the text of the failure.
        let slot = slot("lemnos:cam0");
        let refusal = LayoutRefusal {
            which: SharedLayout::Marks,
            found: 1,
            expected: 2,
        };
        slot.layout_refused(Some(refusal));
        slot.retrying(
            "frame stream cam0: the marks page is layout 1; this build reads layout 2".into(),
        );
        let line = camera_line(&slot.snapshot());
        assert!(
            line.contains(
                "layout_refused=marks:1:2 fault=1 bound_unmet=0 discontinuities=0 contract_mismatch=- controls_seq=0 claimed_by=- isp=none isp_asked=none isp_form=- isp_refused=0 isp_skipped=0 isp_start_skipped=0 isp_made=0/0 isp_short=- isp_fallback=- isp_left_out=- isp_switches=0/0 isp_published=0/0 isp_dropped=0/0 isp_readers=0/0 isp_buffers=- isp_reserve=- isp_reserve_cuts=- isp0_socket=- isp1_socket=- isp_out0=- isp_out1=- isp_out_asked=no isp_changes=0 isp_3a=- ae_state=- wb_gains=- colour_temperature=- awb_outside=- aaa_stats=- flicker=- gain_requested=- gain_applied=- gain_clamp=- aaa_tuning=- aaa_reason=- preview=- preview_sent=0 preview_idle=0 preview_too_big=0 preview_failed=0 preview_viewers=0 preview_encode_us=- preview_bytes_per_sec=0 preview_avg_frame_bytes=0 preview_achieved_fps=0 preview_reason=- isp_reason_at=- isp_reason=- last_error=frame stream cam0: the marks page"
            ),
            "the fields come before the free text: {line}"
        );
        let cam = parse_camera_line(&line).expect("a camera line");
        assert_eq!(
            cam.layout_refused,
            Some(LayoutRefusal {
                which: SharedLayout::Marks,
                found: 1,
                expected: 2,
            })
        );
        assert_eq!(cam.fault, Some(1));
        assert!(
            cam.last_error
                .as_deref()
                .is_some_and(|e| e.starts_with("frame stream cam0"))
        );
        // A refusal that ends clears its fields; the line says so with `-`.
        slot.layout_refused(None);
        let cam = parse_camera_line(&camera_line(&slot.snapshot())).expect("a camera line");
        assert_eq!(cam.layout_refused, None);
        assert_eq!(cam.fault, None);
    }

    #[test]
    fn free_text_at_the_end_keeps_its_spaces_and_a_socket_is_read() {
        let mut status = slot("cam").snapshot();
        status.socket = Some(PathBuf::from("/run/s/cam-1.sock"));
        status.state = crate::slot::State::Streaming;
        status.last_error = Some("the camera failed: no link at all".to_string());
        status.achieved_milli = Some(119_990);
        status.achieved_meta_milli = Some(119_988);
        status.rate_clamped = true;
        let line = camera_line(&status);
        let cam = parse_camera_line(&line).expect("a camera line");
        assert_eq!(cam.socket, Some(PathBuf::from("/run/s/cam-1.sock")));
        assert_eq!(cam.state.as_deref(), Some("streaming"));
        assert_eq!(cam.achieved_milli, Some(119_990));
        assert_eq!(cam.achieved_meta_milli, Some(119_988));
        assert_eq!(cam.rate_clamped, Some(true));
        assert!(
            cam.rate_reason.is_some(),
            "the rates differ, so there is a reason"
        );
        assert_eq!(
            cam.last_error.as_deref(),
            Some("the camera failed: no link at all")
        );
    }

    #[test]
    fn unknown_kinds_and_fields_are_skipped_not_errors() {
        let lines = [
            "camera a state=streaming some_future_field=7 owner=native",
            "gizmo 1 2 3",
            "copy copies=4 bytes=64 site=a site with spaces",
            "copy copies=x bytes=1 site=broken",
            "copy copies=2 bytes=4096 bytes_read=2560 site=pisp-be-input",
            "ok",
        ];
        let listing = parse_list(&lines);
        assert_eq!(listing.cameras.len(), 1);
        assert_eq!(listing.cameras[0].owner.as_deref(), Some("native"));
        assert_eq!(
            listing.copies,
            vec![
                CopyLine {
                    copies: 4,
                    bytes: 64,
                    bytes_read: None,
                    site: "a site with spaces".to_string()
                },
                CopyLine {
                    copies: 2,
                    bytes: 4096,
                    bytes_read: Some(2560),
                    site: "pisp-be-input".to_string()
                }
            ]
        );
    }

    #[test]
    fn the_copy_lines_the_service_writes_read_back() {
        let lines = copy_lines();
        let listing = parse_list(&lines);
        assert_eq!(listing.copies.len(), lines.len());
        for (line, copy) in lines.iter().zip(&listing.copies) {
            assert!(line.contains(&copy.site), "{line}");
        }
    }

    #[test]
    fn a_control_value_round_trips_through_its_shown_form() {
        for value in [
            ControlValue::Auto,
            ControlValue::Manual(5000),
            ControlValue::Flag(true),
            ControlValue::Flag(false),
        ] {
            assert_eq!(parse_shown(&show(value)), Some(Shown::Value(value)));
        }
        assert_eq!(parse_shown("-"), Some(Shown::NoFrame));
        assert_eq!(parse_shown("rect"), Some(Shown::Rect));
        assert_eq!(parse_shown("banana"), None);
    }

    #[test]
    fn a_cameras_controls_read_back_field_for_field_with_menus_and_unknowns() {
        use styx_select::ControlsInfo;
        let slot = slot("cam");
        let info = ControlsInfo {
            standard: vec![
                StandardInfo {
                    control: Control::Exposure,
                    range: Some(Span::Manual {
                        min: 9,
                        max: 472_973,
                    }),
                    step: None,
                    default: Some(ControlValue::Manual(10_000)),
                    effective: Some((9, 151_437)),
                    auto: Some(false),
                    access: Access::ReadWrite,
                },
                StandardInfo {
                    access: Access::Inactive,
                    ..StandardInfo::unknown(Control::HFlip)
                },
            ],
            device: vec![
                DeviceInfo {
                    id: 0x0098_0918,
                    name: "Power Line Frequency".to_string(),
                    kind: DeviceKind::Menu,
                    min: Some(0),
                    max: Some(3),
                    step: Some(1),
                    default: Some(1),
                    effective: Some((0, 3)),
                    value: Some(2),
                    standard: Some(Control::PowerLineFrequency),
                    access: Access::ReadWrite,
                    menu: vec![
                        MenuEntry {
                            value: 0,
                            label: Some("Disabled".to_string()),
                        },
                        MenuEntry {
                            value: 2,
                            label: Some("60 Hz".to_string()),
                        },
                        MenuEntry {
                            value: 3,
                            label: None,
                        },
                    ],
                    real: None,
                    rect: None,
                },
                DeviceInfo {
                    id: 1,
                    name: "Exposure, Dynamic Framerate".to_string(),
                    kind: DeviceKind::Boolean,
                    min: None,
                    max: None,
                    step: None,
                    default: None,
                    effective: None,
                    value: None,
                    standard: None,
                    access: Access::ReadOnly,
                    menu: Vec::new(),
                    real: None,
                    rect: None,
                },
                DeviceInfo {
                    id: 0x0000_0003,
                    name: "Brightness".to_string(),
                    kind: DeviceKind::Float,
                    min: None,
                    max: None,
                    step: None,
                    default: None,
                    effective: None,
                    value: None,
                    standard: Some(Control::Brightness),
                    access: Access::ReadWrite,
                    menu: Vec::new(),
                    real: Some(RealValues {
                        min: Some(Real(-1.0)),
                        max: Some(Real(1.0)),
                        default: Some(Real(0.0)),
                        effective: Some((Real(-1.0), Real(1.0))),
                        value: Some(Real(1e-7)),
                    }),
                    rect: None,
                },
                DeviceInfo {
                    id: 0x0000_0004,
                    name: "ScalerCrop".to_string(),
                    kind: DeviceKind::Rect,
                    min: None,
                    max: None,
                    step: None,
                    default: None,
                    effective: None,
                    value: None,
                    standard: Some(Control::Crop),
                    access: Access::ReadWrite,
                    menu: Vec::new(),
                    real: None,
                    rect: Some(RectValues {
                        min: Some(Rect {
                            x: 0,
                            y: 0,
                            width: 64,
                            height: 48,
                        }),
                        max: Some(Rect {
                            x: 0,
                            y: 0,
                            width: 4056,
                            height: 3040,
                        }),
                        default: None,
                        value: None,
                    }),
                },
            ],
        };
        slot.set_controls_info(info.clone());
        let lines = controls(&slot);
        assert_eq!(lines[0], "seq 1");
        let answer = parse_controls_answer(&lines);
        assert_eq!(answer.seq, Some(1));
        assert_eq!(answer.standard.len(), 2);
        for (line, info) in answer.standard.iter().zip(&info.standard) {
            assert_eq!(line.name, info.control.name());
            assert_eq!(line.range, info.range);
            assert_eq!(line.step, info.step);
            assert_eq!(line.default, info.default.map(Shown::Value));
            assert_eq!(line.effective, info.effective);
            assert_eq!(line.auto, info.auto);
            assert_eq!(line.access, info.access);
            assert_eq!(line.value, Shown::NoFrame);
        }
        assert_eq!(answer.standard[1].unit, None, "a flag has no unit");
        assert_eq!(answer.device.len(), 4);
        for (line, info) in answer.device.iter().zip(&info.device) {
            assert_eq!(line.id, info.id);
            assert_eq!(line.name, info.name, "free text keeps its spaces");
            assert_eq!(line.kind, info.kind);
            assert_eq!(line.access, info.access);
            assert_eq!(
                (
                    line.min,
                    line.max,
                    line.step,
                    line.default,
                    line.effective,
                    line.value
                ),
                (
                    info.min,
                    info.max,
                    info.step,
                    info.default,
                    info.effective,
                    info.value
                )
            );
            assert_eq!(line.standard.as_deref(), info.standard.map(Control::name));
            assert_eq!(line.menu, info.menu);
            assert_eq!((line.real, line.rect), (info.real, info.rect));
        }
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("device 0x00000003 kind=float")
                    && l.contains(" min=-1.0 max=1.0 ")
                    && l.contains(" default=0.0 effective=-1.0..1.0 value=1e-7 ")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("kind=rect") && l.contains(" min=0,0,64x48 max=0,0,4056x3040 ")),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"entry 0x00980918 3".to_string()),
            "{lines:?}"
        );
        // The count shows on the camera's list line too, and moves once per change.
        slot.controls_changed();
        let camera = parse_camera_line(&camera_line(&slot.snapshot())).expect("a camera line");
        assert_eq!(camera.controls_seq, Some(2));
    }

    #[test]
    fn device_ids_read_in_decimal_or_hex() {
        assert_eq!(parse_device_id("0x00980918"), Some(0x0098_0918));
        assert_eq!(parse_device_id("1"), Some(1));
        assert_eq!(parse_device_id("0xzz"), None);
        assert_eq!(parse_device_id("-1"), None);
    }

    #[test]
    fn the_controls_answer_the_service_writes_reads_back_by_name() {
        let slot = slot("cam");
        let mut lines = controls(&slot);
        lines.push("ok".to_string());
        let parsed = parse_controls(&lines);
        assert_eq!(parsed.len(), Control::COUNT);
        assert!(parsed.iter().all(|c| c.value == Shown::NoFrame));
        assert!(parsed.iter().any(|c| c.name == "exposure"));
    }

    /// `setd` on a float takes a decimal with a `.` or an exponent, inside the camera's bounds; an
    /// integer, NaN and the infinities are the wrong kind. An integer control keeps its integers.
    #[test]
    fn a_float_device_control_is_set_by_a_real_inside_its_bounds() {
        let float = DeviceInfo {
            id: 3,
            name: "Brightness".to_string(),
            kind: DeviceKind::Float,
            min: None,
            max: None,
            step: None,
            default: None,
            effective: None,
            value: None,
            standard: None,
            access: Access::ReadWrite,
            menu: Vec::new(),
            real: Some(RealValues {
                min: Some(Real(-1.0)),
                max: Some(Real(1.0)),
                ..RealValues::default()
            }),
            rect: None,
        };
        assert_eq!(device_set(&float, "0.5"), Ok(DeviceSet::Real(0.5)));
        assert_eq!(device_set(&float, "-1e-3"), Ok(DeviceSet::Real(-1e-3)));
        assert_eq!(device_set(&float, "1.0"), Ok(DeviceSet::Real(1.0)));
        let kind = Refusal::Kind.to_string();
        for wrong in ["1", "0", "NaN", "inf", "-inf", "1e40", "x"] {
            assert_eq!(device_set(&float, wrong), Err(kind.clone()), "{wrong}");
        }
        assert_eq!(
            device_set(&float, "1.5"),
            Err("OutOfRange { min: -1.0, max: 1.0, value: 1.5 }".to_string())
        );
        // A bound the camera does not give is not checked.
        let open = DeviceInfo {
            real: Some(RealValues::default()),
            ..float.clone()
        };
        assert_eq!(device_set(&open, "1000.0"), Ok(DeviceSet::Real(1000.0)));
        let read_only = DeviceInfo {
            access: Access::ReadOnly,
            ..float.clone()
        };
        assert_eq!(
            device_set(&read_only, "0.5"),
            Err("the control is read_only".to_string())
        );
        let integer = DeviceInfo {
            kind: DeviceKind::Integer,
            min: Some(0),
            max: Some(10),
            real: None,
            ..float
        };
        assert_eq!(device_set(&integer, "4"), Ok(DeviceSet::Integer(4)));
        assert!(device_set(&integer, "0.5").is_err());
        let rect = DeviceInfo {
            kind: DeviceKind::Rect,
            real: None,
            ..integer
        };
        assert_eq!(device_set(&rect, "1"), Err(kind));
    }

    #[test]
    fn enum_control_lines_round_trip_and_unknown_tokens_remain_rejected() {
        let line = "control awb_mode unit=- range=auto|cloudy|daylight|fluorescent step=unknown default=auto effective=unknown auto=false access=read_write value=daylight";
        let parsed = parse_control_line(line).expect("enum control parses");
        assert_eq!(parsed.name, "awb_mode");
        assert_eq!(
            parsed.range_text.as_deref(),
            Some("auto|cloudy|daylight|fluorescent")
        );
        assert_eq!(parsed.default, Some(Shown::Value(ControlValue::Auto)));
        assert_eq!(parsed.value, Shown::Text("daylight".into()));

        let metering = "control metering_mode unit=- range=centre-weighted|matrix|spot step=unknown default=centre-weighted effective=unknown auto=false access=read_write value=spot";
        let parsed_m = parse_control_line(metering).expect("metering_mode parses");
        assert_eq!(
            parsed_m.default,
            Some(Shown::Text("centre-weighted".into()))
        );
        assert_eq!(parsed_m.value, Shown::Text("spot".into()));

        // A bogus token not in any enum range is still refused.
        let bogus = "control awb_mode unit=- range=auto|daylight step=unknown default=auto effective=unknown auto=false access=read_write value=banana";
        assert_eq!(parse_control_line(bogus), None);
        assert_eq!(parse_shown("banana"), None);
    }

    #[test]
    fn zero_alloc_display_adapters_match_string_helpers() {
        let exact_200 = "a".repeat(200);
        let over_200 = "a".repeat(201);
        let utf8_edge = format!("{}éé", "x".repeat(199));
        let with_ctrl_and_spaces = format!("hello\nworld\r\t{} end", "b ".repeat(120));
        let samples = [
            "",
            "plain",
            "two words",
            "line1\nline2\r\tline3",
            &exact_200,
            &over_200,
            &utf8_edge,
            &with_ctrl_and_spaces,
        ];
        for s in samples {
            assert_eq!(Clipped(s).to_string(), clip(s), "Clipped({s:?})");
            assert_eq!(
                ClippedDisplay(s).to_string(),
                clip(s),
                "ClippedDisplay({s:?})"
            );
            assert_eq!(OneLine(s).to_string(), one_line(s), "OneLine({s:?})");
            assert_eq!(
                OneLineWord(s).to_string(),
                one_line(s).replace(' ', "_"),
                "OneLineWord({s:?})"
            );
            assert_eq!(
                DisplayWord(s).to_string(),
                s.replace(' ', "_"),
                "DisplayWord({s:?})"
            );
        }
        let mut status = slot("cam0").snapshot();
        for (req, ach, clamped) in [
            (None, None, false),
            (Some(60_000), None, false),
            (Some(60_000), Some(60_000), false),
            (Some(60_000), Some(59_940), false),
            (Some(120_000), Some(60_000), true),
        ] {
            status.requested_milli = req;
            status.achieved_milli = ach;
            status.rate_clamped = clamped;
            let expected = status
                .rate_reason()
                .map_or_else(|| "-".to_string(), |r| r.replace(' ', "_"));
            assert_eq!(RateReasonWord(&status).to_string(), expected);
        }
    }
}
