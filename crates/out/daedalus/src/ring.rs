//! A ring reader's frames as `styx:frame` values, [`PairedFeed`] for pairing `isp0` and `isp1`
//! ring readers by frame id, and [`StereoFeed`] for pairing two independent camera rings by
//! `CLOCK_MONOTONIC` timestamp skew.

use std::cmp::Ordering;
use std::fmt;
use std::time::Duration;

use styx_socket::{Frame, Next, ProducerState, ReadError, Reader};

use crate::value::StyxFrame;

/// Pulls the next frame from `reader` while acknowledging `Stalled` / `Resumed` producer state
/// edges via [`Reader::next_event`]. Acknowledging stall edges ensures a subsequent
/// [`Reader::wait`] sleeps on the kernel doorbell instead of waking immediately in a spin loop
/// while the producer is retrying.
fn poll_frame(reader: &mut Reader) -> Result<Option<Frame>, ReadError> {
    loop {
        match reader.next_event()? {
            Next::Frame(frame) => return Ok(Some(frame)),
            Next::Stalled(_) | Next::Resumed { .. } => continue,
            Next::Idle => return Ok(None),
        }
    }
}

/// The next frame the reader has, as a value. The value holds the frame's buffer and the ring's
/// hold on it until it drops, so the producer keeps the buffer while the graph has the value.
pub fn next_value(reader: &mut Reader) -> Result<Option<StyxFrame>, ReadError> {
    Ok(poll_frame(reader)?.map(StyxFrame::from_ring))
}

/// The newest frame the reader has, as a value; older ones are passed over and counted as
/// superseded, as [`Reader::latest`] does.
pub fn latest_value(reader: &mut Reader) -> Result<Option<StyxFrame>, ReadError> {
    if let Some(frame) = reader.latest()? {
        return Ok(Some(StyxFrame::from_ring(frame)));
    }
    Ok(poll_frame(reader)?.map(StyxFrame::from_ring))
}

/// Pairing counters reported by [`PairedFeed::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PairedStats {
    /// `isp0` frames delivered with a matching `isp1` companion (`frame.second().is_some()`).
    pub paired: u64,
    /// `isp0` frames delivered without a matching `isp1` companion (`frame.second().is_none()`).
    pub second_missing: u64,
    /// `isp1` frames dropped without matching an `isp0` frame (older than an arriving `isp0`, or
    /// discarded when `isp0` jumped past them).
    pub unpaired: u64,
}

/// Pairs frames from an `isp0` ring reader with their matching-id companions from an `isp1` ring
/// reader, attaching each matched `isp1` frame as [`StyxFrame::second`].
///
/// The two rings remain separate with their own pools and reserves, so neither ring's hold limit
/// is halved: a held paired [`StyxFrame`] pins one buffer on `isp0` and one buffer on `isp1`,
/// releasing both when the last handle drops.
///
/// The feed keeps at most one unmatched `isp1` frame ahead of `isp0` and never waits on `isp1`:
/// `styx-service` publishes output 1 before output 0 for each frame, so `isp1 n` is already queued
/// when `isp0 n` arrives. If a companion is absent or ahead, `isp0` is delivered immediately with
/// `second() == None` and [`PairedStats::second_missing`] incremented.
pub struct PairedFeed {
    isp0: Reader,
    isp1: Reader,
    /// At most one unmatched `isp1` frame whose id is ahead of the last `isp0` seen.
    pending_second: Option<Frame>,
    stats: PairedStats,
}

impl fmt::Debug for PairedFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairedFeed")
            .field(
                "pending_second_id",
                &self.pending_second.as_ref().map(|frame| frame.lease().id()),
            )
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl PairedFeed {
    /// Creates a feed pairing `isp0` frames with same-id companions from `isp1`.
    pub fn new(isp0: Reader, isp1: Reader) -> Self {
        Self {
            isp0,
            isp1,
            pending_second: None,
            stats: PairedStats::default(),
        }
    }

    /// Takes the next `isp0` frame and pairs it with the same-id `isp1` frame if already queued,
    /// never waiting on `isp1`.
    pub fn next_value(&mut self) -> Result<Option<StyxFrame>, ReadError> {
        let Some(f0) = poll_frame(&mut self.isp0)? else {
            if !matches!(self.isp0.producer(), ProducerState::Running)
                && self.pending_second.take().is_some()
            {
                self.stats.unpaired += 1;
            }
            return Ok(None);
        };
        let second = self
            .take_second_for(f0.lease().id())?
            .map(StyxFrame::from_ring);
        Ok(Some(StyxFrame::from_ring_with_second(f0, second)))
    }

    /// Takes the newest `isp0` frame (passing over older queued `isp0` frames, as
    /// [`Reader::latest`] does) and pairs it with the same-id `isp1` frame if already queued,
    /// dropping any older `isp1` frames as [`PairedStats::unpaired`]. Never waits on `isp1`.
    pub fn latest_value(&mut self) -> Result<Option<StyxFrame>, ReadError> {
        let f0 = match self.isp0.latest()? {
            Some(frame) => frame,
            None => match poll_frame(&mut self.isp0)? {
                Some(frame) => frame,
                None => {
                    if !matches!(self.isp0.producer(), ProducerState::Running)
                        && self.pending_second.take().is_some()
                    {
                        self.stats.unpaired += 1;
                    }
                    return Ok(None);
                }
            },
        };
        let second = self
            .take_second_for(f0.lease().id())?
            .map(StyxFrame::from_ring);
        Ok(Some(StyxFrame::from_ring_with_second(f0, second)))
    }

    /// Waits for `isp0` to become readable (up to `timeout`). Because output 1 is published before
    /// output 0, waking on `isp0` means the matching `isp1` is already queued when present.
    pub fn wait(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.isp0.wait(timeout).map(|_| ())
    }

    /// Pairing counts accumulated so far.
    pub fn stats(&self) -> PairedStats {
        self.stats
    }

    /// Borrows the `isp0` ring reader.
    pub fn isp0(&self) -> &Reader {
        &self.isp0
    }

    /// Mutably borrows the `isp0` ring reader.
    pub fn isp0_mut(&mut self) -> &mut Reader {
        &mut self.isp0
    }

    /// Borrows the `isp1` ring reader.
    pub fn isp1(&self) -> &Reader {
        &self.isp1
    }

    /// Mutably borrows the `isp1` ring reader.
    pub fn isp1_mut(&mut self) -> &mut Reader {
        &mut self.isp1
    }

    /// Drops any unmatched `isp1` frame and returns the two underlying readers.
    pub fn into_readers(mut self) -> (Reader, Reader) {
        self.pending_second = None;
        (self.isp0, self.isp1)
    }

    /// Non-blocking match for `target_id` against `pending_second` and `isp1`.
    fn take_second_for(&mut self, target_id: u64) -> Result<Option<Frame>, ReadError> {
        if let Some(pending) = self.pending_second.take() {
            match pending.lease().id().cmp(&target_id) {
                Ordering::Equal => {
                    self.stats.paired += 1;
                    return Ok(Some(pending));
                }
                Ordering::Greater => {
                    // Already holding one future `isp1` frame: keep it and deliver `isp0` without
                    // waiting or pulling a second unmatched `isp1` frame.
                    self.pending_second = Some(pending);
                    self.stats.second_missing += 1;
                    return Ok(None);
                }
                Ordering::Less => {
                    drop(pending);
                    self.stats.unpaired += 1;
                }
            }
        }
        loop {
            let Some(f1) = self.isp1.next_frame()? else {
                self.stats.second_missing += 1;
                return Ok(None);
            };
            match f1.lease().id().cmp(&target_id) {
                Ordering::Equal => {
                    self.stats.paired += 1;
                    return Ok(Some(f1));
                }
                Ordering::Less => {
                    drop(f1);
                    self.stats.unpaired += 1;
                }
                Ordering::Greater => {
                    self.pending_second = Some(f1);
                    self.stats.second_missing += 1;
                    return Ok(None);
                }
            }
        }
    }
}

/// Pairing counters reported by [`StereoFeed::stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StereoStats {
    /// Timestamp-aligned `(left, right)` pairs matched within `max_skew_ns`.
    pub paired: u64,
    /// Left frames let go unpaired: no right frame within `max_skew_ns` can still come for them,
    /// or a closer left frame was kept for the right frame expected next.
    pub left_dropped: u64,
    /// Right frames let go unpaired, as [`StereoStats::left_dropped`] for the right camera.
    pub right_dropped: u64,
    /// Older aligned pairs discarded by [`StereoFeed::latest_pair`] when a newer pair was ready.
    pub superseded: u64,
    /// Absolute timestamp skew `|t_left - t_right|` (nanoseconds) of the last matched pair.
    pub last_skew_ns: u64,
    /// Each camera's frame-time jitter: how far each frame time lies from where the camera's
    /// smoothed phase and period put it, `|t - expected|` in nanoseconds, summed over the frames
    /// measured, with their count and the largest. A camera whose stamps jitter by more than the
    /// skew pairs only some of its frames however many wait.
    pub left_jitter_sum_ns: u64,
    pub left_jitter_samples: u64,
    pub left_jitter_max_ns: u64,
    pub right_jitter_sum_ns: u64,
    pub right_jitter_samples: u64,
    pub right_jitter_max_ns: u64,
}

/// Which camera's read failed last, and whether its ring cut the reader off
/// ([`StereoFeed::last_failure`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StereoFailure {
    /// The left camera's read failed; otherwise the right's.
    pub left: bool,
    /// The ring cut the reader off (`StreamEnd::ConsumerFault`): it held more frames than the
    /// ring's reserve allows.
    pub cut_off: bool,
}

/// The most frames a camera of a [`StereoFeed`] may keep waiting for a partner
/// ([`StereoFeed::set_history`]).
pub const STEREO_HISTORY_MAX: usize = 4;

/// The most a [`StereoFeed`]'s skew limit that follows the streams may be: a camera whose period
/// or stamps go wild does not pair frames this far apart ([`StereoFeed::max_skew_ns`]).
pub const AUTO_SKEW_CAP_NS: u64 = 20_000_000;

/// A [`StereoFeed`]'s skew limit that follows the streams, until a camera's frame period is known
/// ([`StereoFeed::max_skew_ns`]).
pub const AUTO_SKEW_FALLBACK_NS: u64 = 4_000_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Eye {
    Left,
    Right,
}

/// One camera of a [`StereoFeed`]: its reader, the frames it keeps waiting for a partner (oldest
/// first), and its frame times so far.
struct EyeState {
    reader: Reader,
    waiting: [Option<Frame>; STEREO_HISTORY_MAX],
    /// How many partner frames ahead frames wait for (slots), 1 to [`STEREO_HISTORY_MAX`].
    depth: usize,
    /// How many of `waiting` may be used: two a slot, at most [`STEREO_HISTORY_MAX`] and the
    /// ring's hold room ([`Reader::hold_room`]); one a slot when the ring does not say.
    frames: usize,
    /// The newest frame time seen on this camera.
    last_ns: Option<u64>,
    /// The camera's frame period, estimated from its frame times; 0 until two frames are seen.
    period_ns: u64,
    /// The camera's smoothed phase, for the jitter it reports ([`StereoStats`]): where its newest
    /// frame time lies once its stamps' jitter is averaged out. Pairing does not use it: a camera
    /// that drops frames unevenly (a USB camera set to 30 fps that gives 20) has no steady phase,
    /// and waiting frames kept for one missed their partners on Raze #2 (3.55 pairs/s against
    /// 14.2/s from the newest stamp).
    phase_ns: Option<u64>,
    /// The camera's stamp jitter lately: `|t - expected|` averaged over about 8 frames.
    jitter_avg_ns: u64,
}

impl EyeState {
    fn new(reader: Reader) -> Self {
        Self {
            reader,
            waiting: [const { None }; STEREO_HISTORY_MAX],
            depth: 1,
            frames: 1,
            last_ns: None,
            period_ns: 0,
            phase_ns: None,
            jitter_avg_ns: 0,
        }
    }

    fn running(&self) -> bool {
        matches!(self.reader.producer(), ProducerState::Running)
    }

    /// Follows the frame period from successive frame times. A gap of more than 1.5 periods (a
    /// dropped frame, a stall) is passed over, so the period stays the camera's own.
    /// Takes in a frame time: the period, the smoothed phase and the newest time. Returns the
    /// frame's jitter, `|t - expected|`, once the phase is known.
    fn observe(&mut self, t: u64) -> Option<u64> {
        if let Some(last) = self.last_ns
            && t > last
        {
            let delta = t - last;
            if self.period_ns == 0 {
                self.period_ns = delta;
            } else if delta < self.period_ns + self.period_ns / 2 {
                self.period_ns = (self.period_ns * 3 + delta) / 4;
            }
        }
        if self.last_ns.is_none_or(|last| t > last) {
            self.last_ns = Some(t);
        }
        let period = self.period_ns;
        let mut jitter = None;
        match self.phase_ns {
            Some(phase) if period > 0 && t > phase => {
                let periods = ((t - phase + period / 2) / period).max(1);
                let expected = phase + periods * period;
                let off = t.abs_diff(expected);
                if off > period / 3 {
                    // Out of step (a restart, a long gap): take this frame's time as the phase.
                    self.phase_ns = Some(t);
                } else {
                    // A quarter of the way to the stamp: the phase follows a drift and averages
                    // out a stamp's jitter.
                    self.phase_ns = Some(if t >= expected {
                        expected + off / 4
                    } else {
                        expected - off / 4
                    });
                    jitter = Some(off);
                    self.jitter_avg_ns = (self.jitter_avg_ns * 7 + off) / 8;
                }
            }
            Some(_) => {}
            None => self.phase_ns = Some(t),
        }
        jitter
    }

    fn waiting_len(&self) -> usize {
        self.waiting.iter().filter(|slot| slot.is_some()).count()
    }

    /// Lets go every waiting frame older than `before_ns`; returns how many.
    fn drop_older_than(&mut self, before_ns: u64) -> u64 {
        let mut dropped = 0;
        for slot in &mut self.waiting {
            if slot
                .as_ref()
                .is_some_and(|frame| frame.lease().timestamp_ns() < before_ns)
            {
                *slot = None;
                dropped += 1;
            }
        }
        self.compact();
        dropped
    }

    /// Lets go every waiting frame; returns how many.
    fn clear(&mut self) -> u64 {
        let mut dropped = 0;
        for slot in &mut self.waiting {
            if slot.take().is_some() {
                dropped += 1;
            }
        }
        dropped
    }

    /// The waiting frame closest in time to `t` within `max_skew_ns`, taken out.
    fn take_match(&mut self, t: u64, max_skew_ns: u64) -> Option<Frame> {
        let mut best: Option<(usize, u64)> = None;
        for (i, slot) in self.waiting.iter().enumerate() {
            if let Some(frame) = slot {
                let skew = frame.lease().timestamp_ns().abs_diff(t);
                if skew <= max_skew_ns && best.is_none_or(|(_, b)| skew < b) {
                    best = Some((i, skew));
                }
            }
        }
        let (i, _) = best?;
        let frame = self.waiting[i].take();
        self.compact();
        frame
    }

    /// Keeps the waiting frames in time order with the empty slots last.
    fn compact(&mut self) {
        let mut write = 0;
        for read in 0..STEREO_HISTORY_MAX {
            if self.waiting[read].is_some() {
                if read != write {
                    self.waiting.swap(read, write);
                }
                write += 1;
            }
        }
    }

    /// Adds `frame`, the newest of this camera, to the waiting frames. The partner's frames are
    /// expected at `partner_last_ns + k * partner_period_ns` (slot `k`, 1 the next to come). For
    /// each of the first `depth` slots up to two frames wait: the last at or before the expected
    /// time and the first after it. The partner's real time is off the expected one by its own
    /// stamps' unevenness (a USB camera's 32, 32, 36 ms), so the frame closest to the expected
    /// time is not always the one closest to the partner; one of the two either side of it is,
    /// while the expectation is off by less than this camera's period. At most `frames` wait in
    /// all ([`StereoFeed::set_history`]). A frame for a later slot waits only once the oldest
    /// waiting frame's partner is overdue (its slot more than `depth` slots back), and then takes
    /// the oldest's place. With the partner's period not known yet, only the newest frame waits.
    /// Returns how many frames were let go.
    fn push_waiting(
        &mut self,
        frame: Frame,
        partner_last_ns: Option<u64>,
        partner_period_ns: u64,
    ) -> u64 {
        let t = frame.lease().timestamp_ns();
        let len = self.waiting_len();
        let (Some(base), true) = (partner_last_ns, partner_period_ns > 0) else {
            let dropped = self.clear();
            self.waiting[0] = Some(frame);
            return dropped;
        };
        let period = partner_period_ns;
        let slot = |x: u64| ((x.saturating_sub(base) + period / 2) / period).max(1);
        let k = slot(t);
        let target = base + k * period;
        if let Some(newest) = len.checked_sub(1).and_then(|i| self.waiting[i].as_ref()) {
            let prev = newest.lease().timestamp_ns();
            if slot(prev) == k {
                if t <= target {
                    // Both at or before the expected time: the newer is closer.
                    self.waiting[len - 1] = Some(frame);
                    return 1;
                }
                if prev > target {
                    // The slot has its first frame after the expected time: this one is farther.
                    return 1;
                }
                // The first after the expected time: it waits beside the last before it, or,
                // with no room for both, the closer of the two waits.
                if len >= self.frames {
                    if t.abs_diff(target) < prev.abs_diff(target) {
                        self.waiting[len - 1] = Some(frame);
                    }
                    return 1;
                }
                self.waiting[len] = Some(frame);
                return 0;
            }
        }
        if len < self.frames {
            self.waiting[len] = Some(frame);
            return 0;
        }
        // Full. A slot within `depth` that no frame waits for comes before a slot's second frame:
        // a partner that skips a frame (a USB camera losing one) needs the later slot, and the
        // second of two either side of an expected time only helps when that time is off.
        let ts = |f: &Frame| f.lease().timestamp_ns();
        if k <= self.depth as u64
            && !self.waiting[..len]
                .iter()
                .flatten()
                .any(|f| slot(ts(f)) == k)
        {
            let pair = (0..len.saturating_sub(1)).find_map(|i| {
                let (a, b) = (self.waiting[i].as_ref()?, self.waiting[i + 1].as_ref()?);
                let s = slot(ts(a));
                (s == slot(ts(b))).then(|| {
                    let target = base + s * period;
                    if ts(a).abs_diff(target) > ts(b).abs_diff(target) {
                        i
                    } else {
                        i + 1
                    }
                })
            });
            if let Some(farther) = pair {
                self.waiting[farther] = None;
                self.compact();
                let len = self.waiting_len();
                self.waiting[len] = Some(frame);
                return 1;
            }
        }
        let oldest_slot = self.waiting[0]
            .as_ref()
            .map_or(k, |frame| slot(frame.lease().timestamp_ns()));
        if k.saturating_sub(oldest_slot) <= self.depth as u64 {
            // Every waiting frame's partner can still come first: this one goes.
            return 1;
        }
        self.waiting[0] = None;
        self.compact();
        let len = self.waiting_len();
        self.waiting[len] = Some(frame);
        1
    }
}

/// Pairs frames from two independent Styx camera ring readers (`left` and `right`) by
/// `CLOCK_MONOTONIC` capture timestamp skew (`|t_left - t_right| <= max_skew_ns`) with zero pixel
/// copies and zero steady-state heap allocations.
///
/// The two cameras need not run at one rate or reach the rings at one delay: a USB camera's frame
/// comes tens of milliseconds after its capture time, while a CSI camera's frame of that moment
/// is already out. So each camera keeps frames waiting for a partner, at most one for each
/// partner frame expected next (the partner's newest time plus whole periods), and lets a frame
/// go as soon as no partner within the skew can still come for it: the partner has a newer frame
/// past the skew. The rings stay separate, each with its own pool and reserve.
///
/// How many frames may wait ([`StereoFeed::set_history`], 1 by default) is bounded by the ring:
/// a ring cuts off a reader whose held frames, with the frames its consumers still hold and the
/// ring's own newest frame, pass `buffers - reserve`. One waiting frame pairs a partner that comes
/// less than one of its own periods late; a partner later than that needs two.
pub struct StereoFeed {
    left: EyeState,
    right: EyeState,
    /// The skew limit asked for; 0 follows the streams ([`StereoFeed::max_skew_ns`]).
    max_skew_ns: u64,
    stats: StereoStats,
    failure: Option<StereoFailure>,
}

impl fmt::Debug for StereoFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let times = |eye: &EyeState| {
            let mut out = [None; STEREO_HISTORY_MAX];
            for (o, slot) in out.iter_mut().zip(&eye.waiting) {
                *o = slot.as_ref().map(|frame| frame.lease().timestamp_ns());
            }
            out
        };
        f.debug_struct("StereoFeed")
            .field("max_skew_ns", &self.max_skew_ns())
            .field("left_waiting_ns", &times(&self.left))
            .field("right_waiting_ns", &times(&self.right))
            .field("left_period_ns", &self.left.period_ns)
            .field("right_period_ns", &self.right.period_ns)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl StereoFeed {
    /// Creates a stereo feed pairing `left` and `right` frames whose `CLOCK_MONOTONIC` timestamps
    /// differ by at most `max_skew_ns` nanoseconds (inclusive); 0 follows the streams
    /// ([`StereoFeed::max_skew_ns`]). Frames wait for one partner frame ahead, fitted to the rings
    /// ([`StereoFeed::set_history`]).
    pub fn new(left: Reader, right: Reader, max_skew_ns: u64) -> Self {
        let mut feed = Self {
            left: EyeState::new(left),
            right: EyeState::new(right),
            max_skew_ns,
            stats: StereoStats::default(),
            failure: None,
        };
        feed.set_history(1);
        feed
    }

    /// Which camera's read failed last, and whether its ring cut the reader off; `None` before
    /// any failure.
    #[must_use]
    pub fn last_failure(&self) -> Option<StereoFailure> {
        self.failure
    }

    /// The `|t_left - t_right|` limit in force, in nanoseconds. One asked for
    /// ([`StereoFeed::set_max_skew_ns`]) holds as it is. Asked for as 0, it follows the streams:
    /// half the faster camera's frame period, the farthest the nearest of its frames can be from
    /// any time, plus that camera's own stamp jitter lately, at most [`AUTO_SKEW_CAP_NS`];
    /// [`AUTO_SKEW_FALLBACK_NS`] until a camera's period is known.
    #[must_use]
    pub fn max_skew_ns(&self) -> u64 {
        if self.max_skew_ns != 0 {
            return self.max_skew_ns;
        }
        let faster = match (self.left.period_ns, self.right.period_ns) {
            (0, 0) => return AUTO_SKEW_FALLBACK_NS,
            (0, _) => &self.right,
            (_, 0) => &self.left,
            (l, r) if l <= r => &self.left,
            _ => &self.right,
        };
        (faster.period_ns / 2 + faster.jitter_avg_ns).min(AUTO_SKEW_CAP_NS)
    }

    /// Whether the skew limit follows the streams (asked for as 0).
    #[must_use]
    pub fn max_skew_follows_streams(&self) -> bool {
        self.max_skew_ns == 0
    }

    /// Updates the maximum allowed timestamp skew in nanoseconds without reconnecting; 0 follows
    /// the streams ([`StereoFeed::max_skew_ns`]).
    pub fn set_max_skew_ns(&mut self, max_skew_ns: u64) {
        self.max_skew_ns = max_skew_ns;
    }

    /// How many partner frames ahead each camera keeps frames waiting for.
    #[must_use]
    pub fn history(&self) -> usize {
        self.left.depth
    }

    /// Sets how many partner frames ahead each camera keeps frames waiting for (slots), clamped
    /// to 1 to [`STEREO_HISTORY_MAX`], and fits the frames that may wait to each ring: two a slot
    /// (either side of the partner's expected time), at most [`STEREO_HISTORY_MAX`] and the ring's
    /// hold room ([`Reader::hold_room`]), a slot's second frame given up first; one a slot when
    /// the ring does not say. Frames past a smaller depth are let go (oldest first) as the next
    /// frames come. Called again, it reads the rings' hold room again.
    pub fn set_history(&mut self, depth: usize) {
        let depth = depth.clamp(1, STEREO_HISTORY_MAX);
        for eye in [&mut self.left, &mut self.right] {
            eye.depth = depth;
            eye.frames = match eye.reader.hold_room() {
                Some(room) => (2 * depth).min(STEREO_HISTORY_MAX).min(room).max(1),
                None => depth,
            };
        }
    }

    /// How many frames each camera may keep waiting, `(left, right)`, as
    /// [`StereoFeed::set_history`] fit them to the rings.
    #[must_use]
    pub fn waiting_room(&self) -> (usize, usize) {
        (self.left.frames, self.right.frames)
    }

    /// Whether a ring's hold room left a camera fewer waiting frames than two a slot: some slots
    /// then wait with one frame, the one closest to the partner's expected time.
    #[must_use]
    pub fn history_clamped(&self) -> bool {
        [&self.left, &self.right]
            .iter()
            .any(|eye| eye.frames < (2 * eye.depth).min(STEREO_HISTORY_MAX))
    }

    /// Whether either camera's producer is currently stalled (not [`ProducerState::Running`]).
    #[must_use]
    pub fn stalled(&self) -> bool {
        !self.left.running() || !self.right.running()
    }

    /// Takes the next chronological aligned `(left, right)` pair within `max_skew_ns`, letting go
    /// of frames that can no longer pair. Non-blocking.
    pub fn next_pair(&mut self) -> Result<Option<(StyxFrame, StyxFrame)>, ReadError> {
        Ok(self
            .next_pair_frames()?
            .map(|(l, r)| (StyxFrame::from_ring(l), StyxFrame::from_ring(r))))
    }

    /// Takes the newest aligned `(left, right)` pair the queued frames give within
    /// `max_skew_ns`, dropping older aligned pairs as [`StereoStats::superseded`]. Frames that
    /// can still pair stay waiting (at most [`StereoFeed::history`] a camera).
    pub fn latest_pair(&mut self) -> Result<Option<(StyxFrame, StyxFrame)>, ReadError> {
        const MAX_DRAIN: usize = 64;
        let mut best: Option<(Frame, Frame)> = None;
        for _ in 0..MAX_DRAIN {
            match self.next_pair_frames() {
                Ok(Some(pair)) => {
                    if best.replace(pair).is_some() {
                        self.stats.superseded += 1;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    if best.is_some() {
                        // Deliver the valid matched pair already held; ring errors are sticky
                        // and will be reported on the next call.
                        break;
                    }
                    return Err(err);
                }
            }
        }
        Ok(best.map(|(l, r)| (StyxFrame::from_ring(l), StyxFrame::from_ring(r))))
    }

    /// Waits on a ring's doorbell up to `timeout` without busy-polling.
    ///
    /// When one camera is stalled (`Retrying`), sleeps on the stalled camera's doorbell so the
    /// healthy camera's frames do not wake the waiter until the stalled camera recovers. When the
    /// two cameras run at clearly different rates (periods more than a quarter apart), sleeps on
    /// the faster one: the slower camera's frames come late, and the faster camera's frames of
    /// their moment must be taken before its ring gives their buffers back. Otherwise sleeps on
    /// the camera with no frame waiting.
    pub fn wait(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        let left_stalled = !self.left.running();
        let right_stalled = !self.right.running();
        let (pl, pr) = (self.left.period_ns, self.right.period_ns);
        let eye = if right_stalled && !left_stalled {
            Eye::Right
        } else if left_stalled && !right_stalled {
            Eye::Left
        } else if pl > 0 && pr > 0 && pl.abs_diff(pr) > pl.max(pr) / 4 {
            if pl < pr { Eye::Left } else { Eye::Right }
        } else if self.left.waiting_len() > 0 && self.right.waiting_len() == 0 {
            Eye::Right
        } else {
            Eye::Left
        };
        match eye {
            Eye::Left => self.left.reader.wait(timeout).map(|_| ()),
            Eye::Right => self.right.reader.wait(timeout).map(|_| ()),
        }
    }

    /// Pairing statistics accumulated so far.
    #[must_use]
    pub fn stats(&self) -> StereoStats {
        self.stats
    }

    /// Borrows the left camera's ring reader.
    pub fn left(&self) -> &Reader {
        &self.left.reader
    }

    /// Mutably borrows the left camera's ring reader.
    pub fn left_mut(&mut self) -> &mut Reader {
        &mut self.left.reader
    }

    /// Borrows the right camera's ring reader.
    pub fn right(&self) -> &Reader {
        &self.right.reader
    }

    /// Mutably borrows the right camera's ring reader.
    pub fn right_mut(&mut self) -> &mut Reader {
        &mut self.right.reader
    }

    /// Drops any waiting unmatched frames and returns the underlying `(left, right)` readers.
    pub fn into_readers(mut self) -> (Reader, Reader) {
        self.left.clear();
        self.right.clear();
        (self.left.reader, self.right.reader)
    }

    fn eyes(&mut self, eye: Eye) -> (&mut EyeState, &mut EyeState) {
        match eye {
            Eye::Left => (&mut self.left, &mut self.right),
            Eye::Right => (&mut self.right, &mut self.left),
        }
    }

    fn count_dropped(&mut self, eye: Eye, n: u64) {
        match eye {
            Eye::Left => self.stats.left_dropped += n,
            Eye::Right => self.stats.right_dropped += n,
        }
    }

    fn next_pair_frames(&mut self) -> Result<Option<(Frame, Frame)>, ReadError> {
        loop {
            // The camera behind in time is read first, so frames are taken close to time order.
            let left_first = match (self.left.last_ns, self.right.last_ns) {
                (Some(l), Some(r)) => l <= r,
                (None, Some(_)) => true,
                (Some(_), None) => false,
                (None, None) => true,
            };
            let order = if left_first {
                [Eye::Left, Eye::Right]
            } else {
                [Eye::Right, Eye::Left]
            };
            let mut taken = None;
            for eye in order {
                let reader = match eye {
                    Eye::Left => &mut self.left.reader,
                    Eye::Right => &mut self.right.reader,
                };
                match poll_frame(reader) {
                    Ok(Some(frame)) => {
                        taken = Some((eye, frame));
                        break;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        self.failure = Some(StereoFailure {
                            left: eye == Eye::Left,
                            cut_off: matches!(
                                err,
                                ReadError::Ended(styx_socket::StreamEnd::ConsumerFault)
                            ),
                        });
                        return Err(err);
                    }
                }
            }
            let Some((eye, frame)) = taken else {
                if self.stalled() {
                    // Release every frame held while a partner is stalled, so no ring buffer stays
                    // pinned across a brownout or camera restart.
                    let l = self.left.clear();
                    let r = self.right.clear();
                    self.stats.left_dropped += l;
                    self.stats.right_dropped += r;
                }
                return Ok(None);
            };
            if let Some(pair) = self.offer(eye, frame) {
                return Ok(Some(pair));
            }
        }
    }

    /// Takes in `frame`, the newest of camera `eye`: pairs it with the partner's closest waiting
    /// frame within the skew, or keeps it waiting if a partner frame can still come for it.
    fn offer(&mut self, eye: Eye, frame: Frame) -> Option<(Frame, Frame)> {
        let max_skew_ns = self.max_skew_ns();
        let t = frame.lease().timestamp_ns();
        let jitter = match eye {
            Eye::Left => self.left.observe(t),
            Eye::Right => self.right.observe(t),
        };
        if let Some(jitter) = jitter {
            let (sum, samples, max) = match eye {
                Eye::Left => (
                    &mut self.stats.left_jitter_sum_ns,
                    &mut self.stats.left_jitter_samples,
                    &mut self.stats.left_jitter_max_ns,
                ),
                Eye::Right => (
                    &mut self.stats.right_jitter_sum_ns,
                    &mut self.stats.right_jitter_samples,
                    &mut self.stats.right_jitter_max_ns,
                ),
            };
            *sum = sum.saturating_add(jitter);
            *samples += 1;
            *max = (*max).max(jitter);
        }
        let (_, partner) = self.eyes(eye);
        if let Some(mate) = partner.take_match(t, max_skew_ns) {
            let skew = mate.lease().timestamp_ns().abs_diff(t);
            self.stats.paired += 1;
            self.stats.last_skew_ns = skew;
            return Some(match eye {
                Eye::Left => (frame, mate),
                Eye::Right => (mate, frame),
            });
        }
        // Partner frames older than this one by more than the skew can pair with nothing that
        // comes later on this camera.
        let stale = partner.drop_older_than(t.saturating_sub(max_skew_ns));
        let partner_eye = match eye {
            Eye::Left => Eye::Right,
            Eye::Right => Eye::Left,
        };
        self.count_dropped(partner_eye, stale);
        let (own, partner) = self.eyes(eye);
        // The partner has a frame newer than this one by more than the skew: every partner frame
        // still to come is newer yet, so this one can never pair.
        if partner
            .last_ns
            .is_some_and(|last| last > t.saturating_add(max_skew_ns))
        {
            self.count_dropped(eye, 1);
            return None;
        }
        let dropped = own.push_waiting(frame, partner.last_ns, partner.period_ns);
        self.count_dropped(eye, dropped);
        None
    }
}
