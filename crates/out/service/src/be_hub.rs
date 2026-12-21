//! Shared PiSP back-end hub and fair alternating job scheduler (`BE-FAIRNESS`).
//!
//! Lemnos exposes one PiSP back-end hardware block (`pisp-be`) through one set of streams and one
//! FIFO job ring. When multiple cameras in the service share the same back-end device (e.g. dual
//! cameras on a dual-camera board, or `lemnos-camera-sim` with `shared_back_end`), this hub keeps a
//! single open [`LiveIsp`] session per `(lemnos_socket, device.name)` and schedules jobs across
//! attached cameras in strict round-robin turns:
//!
//! - **Fair alternation**: a camera whose job finishes goes behind any other camera already
//!   waiting in the turn queue, preventing a faster or busier camera from starving another.
//! - **Non-blocking on stall or loss**: a camera enters the turn queue only while it actually has
//!   a raw frame ready to run. A paused, stalled, or gone camera never occupies a turn and never
//!   delays active cameras.
//! - **Transient job ends**: `busy` and `identity-mismatch` job ends are handled without closing
//!   the back-end session or dropping the stream (`BeMiss::Transient`, with one short retry on
//!   `busy` for buffer-return races).
//! - **Steady state**: the turn queue is pre-allocated and the happy path allocates nothing.
//! - **Bounded waits**: the back end's state is locked only by the turn's holder, and every turn
//!   wait has a deadline ([`JOB_TIMEOUT`]). The holder may be in a Lemnos call; a camera whose wait
//!   ends says which call holds the back end (`back end busy: <call> held it past 500 ms`), and a
//!   camera leaving without the turn is noted as leaving and taken out by the holder as it lets go
//!   of the state, rather than waiting on it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use styx_aaa::BayerStats;
use styx_controls::FrameMetadata;
use styx_format::MediaFormat;
use styx_frame::{FrameLease, FramePool};
use styx_lemnos::{Client, DeviceEntry, JobReason};
use styx_pisp::live::JobClock;
use styx_pisp::{Ended, Geometry, InputForm, LeftOut, LiveIsp, LiveJob, PispError};
use styx_settings::IspSettings;

use crate::isp::BeMiss;

/// How long a back-end job may take before the back end is counted as stalled, on the service's
/// clock (a test's steps; [`LiveIsp::set_clock`]).
pub(crate) const JOB_TIMEOUT: Duration = Duration::from_millis(500);
/// Brief pause before retrying a single `busy` job end once (covers Lemnos's 1 ms buffer-return
/// poll tick when two cameras hand output buffers back tightly).
const BUSY_RETRY_WAIT: Duration = Duration::from_millis(2);
/// Initial turn-queue capacity so dual/quad camera setups never allocate in steady state.
const TURN_QUEUE_CAPACITY: usize = 8;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The Lemnos call the turn's holder is in, for a waiter's report ([`SharedBackEnd::busy`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Call {
    None = 0,
    Open = 1,
    SetGeometry = 2,
    Post = 3,
    Wait = 4,
    Stop = 5,
}

impl Call {
    fn of(word: u8) -> Self {
        match word {
            1 => Call::Open,
            2 => Call::SetGeometry,
            3 => Call::Post,
            4 => Call::Wait,
            5 => Call::Stop,
            _ => Call::None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Call::None => "no call (the turn's holder is between calls)",
            Call::Open => "open",
            Call::SetGeometry => "set_geometry",
            Call::Post => "post",
            Call::Wait => "wait_any",
            Call::Stop => "stop",
        }
    }
}

/// Marks the holder in `call` until dropped: one relaxed store each way, no clock read.
struct Calling<'a>(&'a AtomicU8);

impl<'a> Calling<'a> {
    fn new(word: &'a AtomicU8, call: Call) -> Self {
        word.store(call as u8, Ordering::Relaxed);
        Self(word)
    }
}

impl Drop for Calling<'_> {
    fn drop(&mut self) {
        self.0.store(Call::None as u8, Ordering::Relaxed);
    }
}

/// Fair round-robin turn queue for one shared back-end device.
///
/// Only cameras actively waiting with a frame ready appear in `waiters`. A stalled or paused
/// camera is absent, so active cameras acquire the turn immediately without waiting.
struct TurnQueue {
    state: Mutex<TurnState>,
    cv: Condvar,
}

struct TurnState {
    holder: Option<u64>,
    waiters: VecDeque<u64>,
    last_ran: Option<u64>,
}

type TurnGuard<'a> = core::mem::DropGuard<(&'a TurnQueue, u64), fn((&'a TurnQueue, u64))>;

fn release_turn((queue, member): (&TurnQueue, u64)) {
    let mut s = lock(&queue.state);
    if s.holder == Some(member) {
        s.holder = None;
        s.last_ran = Some(member);
        queue.cv.notify_all();
    }
}

impl TurnQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(TurnState {
                holder: None,
                waiters: VecDeque::with_capacity(TURN_QUEUE_CAPACITY),
                last_ran: None,
            }),
            cv: Condvar::new(),
        }
    }

    /// Waits up to `timeout` for `member`'s turn. Returns `None` on timeout.
    fn acquire(&self, member: u64, timeout: Duration) -> Option<TurnGuard<'_>> {
        let mut s = lock(&self.state);
        if s.holder.is_none() && s.waiters.is_empty() {
            s.holder = Some(member);
            return Some(core::mem::DropGuard::new((self, member), release_turn));
        }
        if !s.waiters.contains(&member) {
            s.waiters.push_back(member);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if s.holder.is_none() && s.waiters.front() == Some(&member) {
                s.waiters.pop_front();
                s.holder = Some(member);
                return Some(core::mem::DropGuard::new((self, member), release_turn));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                if let Some(pos) = s.waiters.iter().position(|&id| id == member) {
                    s.waiters.remove(pos);
                }
                self.cv.notify_all();
                return None;
            }
            let (guard, _) = self
                .cv
                .wait_timeout(s, left)
                .unwrap_or_else(PoisonError::into_inner);
            s = guard;
        }
    }

    /// Removes a detaching member from `waiters` (in case it exited early).
    fn remove(&self, member: u64) {
        let mut s = lock(&self.state);
        if let Some(pos) = s.waiters.iter().position(|&id| id == member) {
            s.waiters.remove(pos);
            self.cv.notify_all();
        }
    }
}

type BackEndKey = (PathBuf, String);

/// Service-wide registry of shared PiSP back ends, keyed by `(lemnos_socket, device_name)`.
pub(crate) struct BackEndHub {
    devices: Mutex<Vec<(BackEndKey, Arc<SharedBackEnd>)>>,
    next_member: AtomicU64,
    /// The clock each session's job timeout ([`JOB_TIMEOUT`]) is measured on: the service's.
    clock: JobClock,
}

impl BackEndHub {
    pub(crate) fn new(clock: JobClock) -> Self {
        Self {
            devices: Mutex::new(Vec::new()),
            next_member: AtomicU64::new(0),
            clock,
        }
    }

    /// Attaches a camera to the first back-end device in `isps` that accepts `raw` and `geometry`,
    /// sharing an already-open session when another camera is already attached to that device.
    pub(crate) fn attach(
        &self,
        socket: &Path,
        isps: &[DeviceEntry],
        raw: &MediaFormat,
        geometry: &Geometry,
    ) -> Result<BackEndHandle, String> {
        if isps.is_empty() {
            return Err("pisp: the camera's chain has no ISP".to_string());
        }
        let mut refusals = Vec::new();
        for device in isps {
            let shared = self.get_or_create(socket, device);
            let member = self.next_member.fetch_add(1, Ordering::Relaxed) + 1;
            match shared.attach(member, raw, geometry) {
                Ok(handle) => return Ok(handle),
                Err(why) => {
                    self.prune_if_empty(&shared);
                    refusals.push(format!("{}: {why}", device.name));
                }
            }
        }
        Err(format!("pisp: {}", refusals.join("; ")))
    }

    fn get_or_create(&self, socket: &Path, device: &DeviceEntry) -> Arc<SharedBackEnd> {
        let mut list = lock(&self.devices);
        if let Some((_, existing)) = list
            .iter()
            .find(|((s, name), _)| s.as_path() == socket && name == &device.name)
        {
            return Arc::clone(existing);
        }
        let created = Arc::new(SharedBackEnd::new(
            socket.to_path_buf(),
            device.clone(),
            Arc::clone(&self.clock),
        ));
        list.push(((socket.to_path_buf(), device.name.clone()), Arc::clone(&created)));
        created
    }

    fn prune_if_empty(&self, shared: &Arc<SharedBackEnd>) {
        if shared.members() == 0 {
            let mut list = lock(&self.devices);
            if let Some(pos) = list
                .iter()
                .position(|((s, name), _)| s == &shared.socket && name == &shared.device.name)
                && Arc::ptr_eq(&list[pos].1, shared)
                && list[pos].1.members() == 0
            {
                list.swap_remove(pos);
            }
        }
    }
}

struct OpenSession {
    _client: Client,
    live: LiveIsp<FrameMetadata>,
}

struct SharedState {
    session: Option<OpenSession>,
    attached: Vec<u64>,
    next_job_id: u64,
}

pub(crate) struct SharedBackEnd {
    socket: PathBuf,
    device: DeviceEntry,
    clock: JobClock,
    turns: TurnQueue,
    /// Locked only by the turn's holder ([`Self::locked`]).
    state: Mutex<SharedState>,
    members: AtomicUsize,
    generation: AtomicU64,
    /// The Lemnos call the turn's holder is in ([`Call`]).
    call: AtomicU8,
    /// Members that left without getting the turn: taken out by the holder as it lets go of the
    /// state ([`Locked`]'s drop). Locked briefly, never across a call.
    leaving: Mutex<Vec<u64>>,
    /// Whether `leaving` has any: the holder's one look on every release (a relaxed load), so
    /// the lock is taken only when a camera left.
    any_leaving: AtomicBool,
}

/// The back end's state, locked by the turn's holder. Letting go takes out the members that left
/// meanwhile ([`SharedBackEnd::detach`]), and stops the session when none is left.
struct Locked<'a> {
    shared: &'a SharedBackEnd,
    state: MutexGuard<'a, SharedState>,
}

impl core::ops::Deref for Locked<'_> {
    type Target = SharedState;
    fn deref(&self) -> &SharedState {
        &self.state
    }
}

impl core::ops::DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut SharedState {
        &mut self.state
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        if !self.shared.any_leaving.load(Ordering::Acquire) {
            return;
        }
        let mut leaving = lock(&self.shared.leaving);
        self.shared.any_leaving.store(false, Ordering::Release);
        for member in leaving.drain(..) {
            if let Some(pos) = self.state.attached.iter().position(|&m| m == member) {
                self.state.attached.swap_remove(pos);
            }
        }
        drop(leaving);
        self.shared.leave_if_empty(&mut self.state);
    }
}

impl SharedBackEnd {
    fn new(socket: PathBuf, device: DeviceEntry, clock: JobClock) -> Self {
        Self {
            socket,
            device,
            clock,
            turns: TurnQueue::new(),
            state: Mutex::new(SharedState {
                session: None,
                attached: Vec::new(),
                next_job_id: 1,
            }),
            members: AtomicUsize::new(0),
            generation: AtomicU64::new(0),
            call: AtomicU8::new(Call::None as u8),
            leaving: Mutex::new(Vec::with_capacity(TURN_QUEUE_CAPACITY)),
            any_leaving: AtomicBool::new(false),
        }
    }

    fn members(&self) -> usize {
        self.members.load(Ordering::Acquire)
    }

    /// The state, for the turn's holder only: nobody else waits on this lock.
    fn locked(&self) -> Locked<'_> {
        Locked {
            shared: self,
            state: lock(&self.state),
        }
    }

    /// Marks the holder in `call` until the mark drops.
    fn calling(&self, call: Call) -> Calling<'_> {
        Calling::new(&self.call, call)
    }

    /// What a camera whose turn wait of `waited` ended says: the call the holder is in.
    fn busy(&self, waited: Duration) -> String {
        format!(
            "back end busy: {} held it past {} ms",
            Call::of(self.call.load(Ordering::Relaxed)).name(),
            waited.as_millis()
        )
    }

    /// Counts the members left and stops the session when there are none.
    fn leave_if_empty(&self, state: &mut SharedState) {
        let remaining = state.attached.len();
        self.members.store(remaining, Ordering::Release);
        if remaining == 0
            && let Some(session) = state.session.take()
        {
            let _call = self.calling(Call::Stop);
            let _ = session.live.stop();
        }
    }

    fn open_live(&self, raw: &MediaFormat, geometry: &Geometry) -> Result<OpenSession, String> {
        let _call = self.calling(Call::Open);
        let client = Client::connect(&self.socket, crate::worker::CLIENT_NAME)
            .map_err(|e| format!("lemnos: {e}"))?;
        let mut live = LiveIsp::open(&client, &self.device, geometry, JOB_TIMEOUT)
            .map_err(|e| e.to_string())?;
        live.set_clock(Arc::clone(&self.clock));
        if let Err(e) = live.set_input_form(raw) {
            let _ = live.stop();
            return Err(e.to_string());
        }
        Ok(OpenSession {
            _client: client,
            live,
        })
    }

    fn attach(
        self: &Arc<Self>,
        member: u64,
        raw: &MediaFormat,
        geometry: &Geometry,
    ) -> Result<BackEndHandle, String> {
        let _turn = self
            .turns
            .acquire(member, JOB_TIMEOUT)
            .ok_or_else(|| self.busy(JOB_TIMEOUT))?;
        let mut s = self.locked();
        if s.session.is_none() {
            let session = self.open_live(raw, geometry)?;
            s.session = Some(session);
            self.generation.fetch_add(1, Ordering::AcqRel);
        } else if let Some(session) = s.session.as_ref() {
            // Check that the already-open stream's output buffers can hold this camera's outputs.
            for (k, output) in geometry.outputs.iter().enumerate() {
                let image = output.image().map_err(|e| e.to_string())?;
                let layouts =
                    styx_pisp::back_end::image_layouts(&image).map_err(|e| e.to_string())?;
                let need = layouts.span().unwrap_or(0);
                let have = session.live.output_buffer_bytes(k).unwrap_or(0);
                if have < need {
                    return Err(format!(
                        "output {k} needs {need} bytes, shared stream buffers hold {have}"
                    ));
                }
            }
        }
        let session = s.session.as_ref().expect("opened above");
        let output_pools = [session.live.output_pool(0), session.live.output_pool(1)];
        let input_form = InputForm::of(raw).ok();
        if !s.attached.contains(&member) {
            s.attached.push(member);
        }
        self.members.store(s.attached.len(), Ordering::Release);
        let generation = self.generation.load(Ordering::Acquire);
        Ok(BackEndHandle {
            shared: Arc::clone(self),
            member,
            generation,
            output_pools,
            input_form,
            left_out: LeftOut::default(),
        })
    }

    /// Takes `member` out. With the turn, at once; without it in [`JOB_TIMEOUT`] (the holder is in
    /// a call), the member is noted as leaving and the holder takes it out as it lets go of the
    /// state: a leaving camera never waits on the holder's call. Returns whether it left at once.
    fn detach(&self, member: u64) -> bool {
        self.turns.remove(member);
        let Some(_turn) = self.turns.acquire(member, JOB_TIMEOUT) else {
            let mut leaving = lock(&self.leaving);
            leaving.push(member);
            self.any_leaving.store(true, Ordering::Release);
            drop(leaving);
            crate::journal::note(
                &self.device.name,
                "back end leave",
                &format!(
                    "a camera left the shared back end without its turn ({}); the holder takes it out",
                    self.busy(JOB_TIMEOUT)
                ),
            );
            return false;
        };
        let mut s = self.locked();
        if let Some(pos) = s.attached.iter().position(|&m| m == member) {
            s.attached.swap_remove(pos);
        }
        self.leave_if_empty(&mut s);
        true
    }
}

/// One camera's attachment to a (possibly shared) PiSP back end.
pub(crate) struct BackEndHandle {
    shared: Arc<SharedBackEnd>,
    member: u64,
    generation: u64,
    output_pools: [Option<FramePool<()>>; 2],
    input_form: Option<InputForm>,
    left_out: LeftOut,
}

impl BackEndHandle {
    /// How many cameras are currently attached to the same physical back end.
    pub(crate) fn members(&self) -> usize {
        self.shared.members().max(1)
    }

    /// Output `k`'s buffer pool (mirrored by each camera's `Out` producer).
    pub(crate) fn output_pool(&self, k: usize) -> Option<FramePool<()>> {
        self.output_pools.get(k).cloned().flatten()
    }

    pub(crate) fn input_form(&self) -> Option<InputForm> {
        self.input_form
    }

    pub(crate) fn left_out(&self) -> LeftOut {
        self.left_out
    }

    /// Whether the underlying `LiveIsp` session was reopened (new output pools) since this handle
    /// last mirrored them.
    pub(crate) fn session_reopened(&self) -> bool {
        self.shared.generation.load(Ordering::Acquire) != self.generation
    }

    /// Reopens the underlying `LiveIsp` if it was closed after a fault, or syncs this handle's
    /// cached output pools if another camera already reopened it. Returns `Ok(true)` if the output
    /// pools changed and callers must rebuild their `Out` mirrors.
    pub(crate) fn ensure_open(
        &mut self,
        raw: &MediaFormat,
        geometry: &Geometry,
    ) -> Result<bool, String> {
        let _turn = self
            .shared
            .turns
            .acquire(self.member, JOB_TIMEOUT)
            .ok_or_else(|| format!("pisp: {}", self.shared.busy(JOB_TIMEOUT)))?;
        let mut s = self.shared.locked();
        if s.session.is_none() {
            let session = self.shared.open_live(raw, geometry)?;
            s.session = Some(session);
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
        let current_gen = self.shared.generation.load(Ordering::Acquire);
        let changed = current_gen != self.generation;
        if changed {
            let session = s.session.as_ref().expect("opened above");
            self.output_pools = [session.live.output_pool(0), session.live.output_pool(1)];
            self.generation = current_gen;
        }
        self.input_form = InputForm::of(raw).ok();
        Ok(changed)
    }

    /// Changes this camera's outputs on the open back end (runs under a fair turn).
    pub(crate) fn set_outputs(
        &mut self,
        raw: &MediaFormat,
        geometry: &Geometry,
    ) -> Result<(), PispError> {
        let Some(_turn) = self.shared.turns.acquire(self.member, JOB_TIMEOUT) else {
            return Err(PispError::Busy("timed out waiting for shared back end"));
        };
        let mut s = self.shared.locked();
        let Some(session) = s.session.as_mut() else {
            return Ok(());
        };
        let _call = self.shared.calling(Call::SetGeometry);
        session.live.set_geometry(geometry, raw)
    }

    /// Runs one frame through the back end in a fair alternating turn.
    ///
    /// Handles `busy` (one brief retry, then `BeMiss::Transient`) and `identity-mismatch`
    /// (`BeMiss::Transient`) without closing the back-end session or dropping the stream.
    pub(crate) fn run_job(
        &mut self,
        raw: &FrameLease<FrameMetadata>,
        geometry: &Geometry,
        settings: &IspSettings,
        exposure: f64,
        mut stats: Option<&mut BayerStats>,
    ) -> Result<LiveJob, BeMiss> {
        let Some(_turn) = self.shared.turns.acquire(self.member, JOB_TIMEOUT) else {
            // Said, not only skipped: which call holds the back end (the ISP's reason, the
            // journal's line), and handled as a transient miss (the stream stays open).
            return Err(BeMiss::Transient(format!(
                "pisp: {}",
                self.shared.busy(JOB_TIMEOUT)
            )));
        };
        let mut s = self.shared.locked();
        let current_gen = self.shared.generation.load(Ordering::Acquire);
        if current_gen != self.generation {
            // The session was reopened by another camera; tell the caller to sync output pools.
            return Err(BeMiss::NotPosted);
        }
        let Some(session) = s.session.as_mut() else {
            return Err(BeMiss::Refused("the back end is not open".to_string()));
        };
        let geometry_set = {
            let _call = self.shared.calling(Call::SetGeometry);
            session.live.set_geometry(geometry, raw.format())
        };
        if let Err(e) = geometry_set {
            return Err(BeMiss::Refused(format!("pisp: {e}")));
        }

        // At most 2 attempts: the initial post, plus 1 retry on a transient `busy` job end.
        for attempt in 0..2 {
            let job_id = s.next_job_id;
            s.next_job_id = s.next_job_id.wrapping_add(1).max(1);
            let session = s.session.as_mut().expect("checked open");
            let pass_stats = if attempt == 0 { stats.take() } else { None };
            let posted = {
                let _call = self.shared.calling(Call::Post);
                session
                    .live
                    .post_with_stats(job_id, settings, exposure, raw, pass_stats)
            };
            match posted {
                Ok(()) => {}
                Err(PispError::Busy(_)) => return Err(BeMiss::NotPosted),
                Err(e) => return Err(BeMiss::Refused(format!("pisp: {e}"))),
            }
            self.left_out = session.live.left_out();
            let ended = {
                let _call = self.shared.calling(Call::Wait);
                session.live.wait_any()
            };
            match ended {
                Ok(Some(Ended::Done(job))) => return Ok(job),
                Ok(Some(Ended::Refused {
                    reason,
                    code: JobReason::Busy,
                    ..
                })) => {
                    if attempt == 0 {
                        // Brief pause for Lemnos's buffer-return tick, then retry once.
                        std::thread::sleep(BUSY_RETRY_WAIT);
                        continue;
                    }
                    return Err(BeMiss::Transient(format!("pisp: job ended: {reason}")));
                }
                Ok(Some(Ended::Refused {
                    reason,
                    code: JobReason::IdentityMismatch,
                    ..
                })) => {
                    return Err(BeMiss::Transient(format!("pisp: job ended: {reason}")));
                }
                Ok(Some(Ended::Refused { reason, .. })) => {
                    return Err(BeMiss::Refused(format!("pisp: job ended: {reason}")));
                }
                Ok(None) => {
                    return Err(BeMiss::Refused("pisp: the job was not in flight".into()));
                }
                Err(e) => {
                    // Genuine stall or broken stream: stop and clear so a later try reopens it.
                    if let Some(broken) = s.session.take() {
                        let _call = self.shared.calling(Call::Stop);
                        let _ = broken.live.stop();
                    }
                    self.shared.generation.fetch_add(1, Ordering::AcqRel);
                    return Err(BeMiss::Broken(format!("pisp: {e}")));
                }
            }
        }
        Err(BeMiss::NotPosted)
    }
}

impl Drop for BackEndHandle {
    fn drop(&mut self) {
        let _ = self.shared.detach(self.member);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    #[test]
    fn turn_queue_alternates_fairly_between_two_contending_cameras() {
        let queue = Arc::new(TurnQueue::new());
        let order = Arc::new(Mutex::new(Vec::<u64>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(std::sync::Barrier::new(2));

        let mut handles = Vec::new();
        for cam in [1u64, 2u64] {
            let q = Arc::clone(&queue);
            let log = Arc::clone(&order);
            let done = Arc::clone(&stop);
            let bar = Arc::clone(&ready);
            handles.push(thread::spawn(move || {
                bar.wait();
                for _ in 0..40 {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    let _g = q.acquire(cam, Duration::from_secs(2)).expect("got turn");
                    lock(&log).push(cam);
                    // Simulate 1 ms hardware job while the other camera queues up.
                    thread::sleep(Duration::from_millis(1));
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let log = lock(&order);
        assert_eq!(log.len(), 80);
        let cam1 = log.iter().filter(|&&c| c == 1).count();
        let cam2 = log.iter().filter(|&&c| c == 2).count();
        assert_eq!(cam1, 40);
        assert_eq!(cam2, 40);

        // Once both threads are contending (skip the very first 2 warmup entries), neither camera
        // should run more than 2 consecutive turns in a row.
        let mut max_run = 1usize;
        let mut run = 1usize;
        for pair in log[2..log.len() - 2].windows(2) {
            if pair[0] == pair[1] {
                run += 1;
                max_run = max_run.max(run);
            } else {
                run = 1;
            }
        }
        assert!(
            max_run <= 2,
            "expected fair alternation without starvation, got max consecutive run {max_run}: {log:?}"
        );
    }

    fn shared_back_end() -> Arc<SharedBackEnd> {
        let device = DeviceEntry {
            index: 0,
            name: "cam0-isp".to_string(),
            driver: "pisp-be".to_string(),
            tags: Vec::new(),
            state: lemnos_client::DeviceState::Running,
            health: lemnos_client::DeviceHealth::Ok,
            reason: String::new(),
            link: None,
            jobs: Vec::new(),
            refusal: Default::default(),
        };
        Arc::new(SharedBackEnd::new(
            PathBuf::from("/nonexistent/lemnosd.sock"),
            device,
            Arc::new(|| Duration::ZERO),
        ))
    }

    /// A camera leaving while the turn's holder is in a Lemnos call (here: held in `wait_any` for
    /// four job timeouts) does not wait for the call: it gives up the turn after one
    /// [`JOB_TIMEOUT`], is noted as leaving, and the holder takes it out as it lets go. A waiter
    /// meanwhile is told which call holds the back end. Before, the leaving camera locked the
    /// state behind the call and waited the whole call out.
    #[test]
    fn a_camera_leaving_while_the_holder_is_in_a_call_does_not_wait_for_the_call() {
        let shared = shared_back_end();
        {
            let mut s = shared.locked();
            s.attached.push(1);
            s.attached.push(2);
            shared.leave_if_empty(&mut s);
        }
        assert_eq!(shared.members(), 2);
        let in_call = Arc::new(std::sync::Barrier::new(2));
        let holder = {
            let shared = Arc::clone(&shared);
            let in_call = Arc::clone(&in_call);
            thread::spawn(move || {
                let _turn = shared.turns.acquire(1, JOB_TIMEOUT).expect("the turn");
                let _state = shared.locked();
                let _call = shared.calling(Call::Wait);
                in_call.wait();
                thread::sleep(JOB_TIMEOUT * 4);
            })
        };
        in_call.wait();
        assert_eq!(
            shared.busy(JOB_TIMEOUT),
            "back end busy: wait_any held it past 500 ms"
        );

        let started = Instant::now();
        assert!(!shared.detach(2), "left without the turn");
        let took = started.elapsed();
        assert!(
            took < JOB_TIMEOUT * 2,
            "the leaving camera waited {took:?} for the holder's call"
        );
        assert_eq!(shared.members(), 2, "counted until the holder lets go");

        holder.join().expect("the holder");
        assert_eq!(shared.members(), 1, "taken out as the holder let go");
        assert!(!shared.locked().attached.contains(&2));
        assert_eq!(
            shared.busy(JOB_TIMEOUT),
            "back end busy: no call (the turn's holder is between calls) held it past 500 ms"
        );
    }

    #[test]
    fn paused_camera_never_blocks_active_camera() {
        let queue = Arc::new(TurnQueue::new());
        // Camera 2 runs once then goes silent (never calls acquire again).
        {
            let _g = queue.acquire(2, Duration::from_millis(50)).unwrap();
        }
        // Camera 1 acquires 100 turns back-to-back with zero delay.
        let started = Instant::now();
        for _ in 0..100 {
            let _g = queue
                .acquire(1, Duration::from_millis(50))
                .expect("unblocked");
        }
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "paused camera must not stall active camera: took {:?}",
            started.elapsed()
        );
    }
}
