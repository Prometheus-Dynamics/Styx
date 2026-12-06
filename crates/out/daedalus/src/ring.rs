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
    /// Left frames dropped because `right` was newer by more than `max_skew_ns`.
    pub left_dropped: u64,
    /// Right frames dropped because `left` was newer by more than `max_skew_ns`.
    pub right_dropped: u64,
    /// Older aligned pairs discarded by [`StereoFeed::latest_pair`] when a newer pair was ready.
    pub superseded: u64,
    /// Absolute timestamp skew `|t_left - t_right|` (nanoseconds) of the last matched pair.
    pub last_skew_ns: u64,
}

/// Pairs frames from two independent Styx camera ring readers (`left` and `right`) by
/// `CLOCK_MONOTONIC` capture timestamp skew (`|t_left - t_right| <= max_skew_ns`) with zero pixel
/// copies and zero steady-state heap allocations.
///
/// The two rings remain separate with independent buffer pools and reserves. At most one unmatched
/// frame is ever held across the two rings (never both simultaneously, since holding both either
/// pairs them or drops the older one immediately).
pub struct StereoFeed {
    left: Reader,
    right: Reader,
    max_skew_ns: u64,
    pending_left: Option<Frame>,
    pending_right: Option<Frame>,
    stats: StereoStats,
}

impl fmt::Debug for StereoFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StereoFeed")
            .field("max_skew_ns", &self.max_skew_ns)
            .field(
                "pending_left_ns",
                &self
                    .pending_left
                    .as_ref()
                    .map(|frame| frame.lease().timestamp_ns()),
            )
            .field(
                "pending_right_ns",
                &self
                    .pending_right
                    .as_ref()
                    .map(|frame| frame.lease().timestamp_ns()),
            )
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl StereoFeed {
    /// Creates a stereo feed pairing `left` and `right` frames whose `CLOCK_MONOTONIC` timestamps
    /// differ by at most `max_skew_ns` nanoseconds (inclusive).
    pub fn new(left: Reader, right: Reader, max_skew_ns: u64) -> Self {
        Self {
            left,
            right,
            max_skew_ns,
            pending_left: None,
            pending_right: None,
            stats: StereoStats::default(),
        }
    }

    /// Maximum allowed `|t_left - t_right|` skew in nanoseconds.
    #[must_use]
    pub fn max_skew_ns(&self) -> u64 {
        self.max_skew_ns
    }

    /// Updates the maximum allowed timestamp skew in nanoseconds without reconnecting.
    pub fn set_max_skew_ns(&mut self, max_skew_ns: u64) {
        self.max_skew_ns = max_skew_ns;
    }

    /// Whether either camera's producer is currently stalled (not [`ProducerState::Running`]).
    #[must_use]
    pub fn stalled(&self) -> bool {
        !matches!(self.left.producer(), ProducerState::Running)
            || !matches!(self.right.producer(), ProducerState::Running)
    }

    /// Takes the next chronological aligned `(left, right)` pair within `max_skew_ns`, dropping
    /// any strictly older unmatched frames so the lagging stream catches up. Non-blocking.
    pub fn next_pair(&mut self) -> Result<Option<(StyxFrame, StyxFrame)>, ReadError> {
        Ok(self
            .next_pair_frames()?
            .map(|(l, r)| (StyxFrame::from_ring(l), StyxFrame::from_ring(r))))
    }

    /// Takes the newest aligned `(left, right)` pair currently queued across both rings within
    /// `max_skew_ns`, dropping older aligned pairs as [`StereoStats::superseded`] and stale
    /// unmatched frames as [`StereoStats::left_dropped`] / [`StereoStats::right_dropped`].
    ///
    /// Stops draining as soon as either ring has no further queued frames, so a returned pair
    /// holds at most one buffer on each ring without pinning an extra unmatched frame ahead.
    /// If one camera falls silently behind by more than one frame while the other keeps streaming,
    /// the pending frame on the healthy ring slides forward to the newest frame so older buffers
    /// are never pinned across wrap-around.
    pub fn latest_pair(&mut self) -> Result<Option<(StyxFrame, StyxFrame)>, ReadError> {
        const MAX_DRAIN: usize = 64;
        let mut best: Option<(Frame, Frame)> = None;
        for _ in 0..MAX_DRAIN {
            if best.is_some() {
                let has_left = self.pending_left.is_some() || self.left.pending() > 0;
                let has_right = self.pending_right.is_some() || self.right.pending() > 0;
                if !has_left || !has_right {
                    break;
                }
            }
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
        if best.is_none() {
            if self.pending_left.is_some()
                && self.pending_right.is_none()
                && self.left.pending() > 1
            {
                let superseded_before = self.left.stats().superseded;
                if let Some(newer) = self.left.latest()? {
                    let extra = self
                        .left
                        .stats()
                        .superseded
                        .saturating_sub(superseded_before);
                    self.pending_left = Some(newer);
                    self.stats.left_dropped += 1 + extra;
                }
            } else if self.pending_right.is_some()
                && self.pending_left.is_none()
                && self.right.pending() > 1
            {
                let superseded_before = self.right.stats().superseded;
                if let Some(newer) = self.right.latest()? {
                    let extra = self
                        .right
                        .stats()
                        .superseded
                        .saturating_sub(superseded_before);
                    self.pending_right = Some(newer);
                    self.stats.right_dropped += 1 + extra;
                }
            }
        }
        Ok(best.map(|(l, r)| (StyxFrame::from_ring(l), StyxFrame::from_ring(r))))
    }

    /// Waits on the missing ring's doorbell up to `timeout` without busy-polling.
    ///
    /// When one camera is stalled (`Retrying`), sleeps on the stalled camera's doorbell so the
    /// healthy camera's frames do not wake the waiter until the stalled camera recovers. Otherwise,
    /// sleeps on `right` when holding a pending `left` frame, or on `left`.
    pub fn wait(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        let left_stalled = !matches!(self.left.producer(), ProducerState::Running);
        let right_stalled = !matches!(self.right.producer(), ProducerState::Running);
        if right_stalled && !left_stalled {
            self.right.wait(timeout).map(|_| ())
        } else if left_stalled && !right_stalled {
            self.left.wait(timeout).map(|_| ())
        } else if self.pending_left.is_some() && self.pending_right.is_none() {
            self.right.wait(timeout).map(|_| ())
        } else {
            self.left.wait(timeout).map(|_| ())
        }
    }

    /// Pairing statistics accumulated so far.
    #[must_use]
    pub fn stats(&self) -> StereoStats {
        self.stats
    }

    /// Borrows the left camera's ring reader.
    pub fn left(&self) -> &Reader {
        &self.left
    }

    /// Mutably borrows the left camera's ring reader.
    pub fn left_mut(&mut self) -> &mut Reader {
        &mut self.left
    }

    /// Borrows the right camera's ring reader.
    pub fn right(&self) -> &Reader {
        &self.right
    }

    /// Mutably borrows the right camera's ring reader.
    pub fn right_mut(&mut self) -> &mut Reader {
        &mut self.right
    }

    /// Drops any pending unmatched frame and returns the underlying `(left, right)` readers.
    pub fn into_readers(mut self) -> (Reader, Reader) {
        self.pending_left = None;
        self.pending_right = None;
        (self.left, self.right)
    }

    fn next_pair_frames(&mut self) -> Result<Option<(Frame, Frame)>, ReadError> {
        loop {
            if self.pending_left.is_none() {
                self.pending_left = poll_frame(&mut self.left)?;
            }
            if self.pending_right.is_none() {
                self.pending_right = poll_frame(&mut self.right)?;
            }
            if self.pending_left.is_none() || self.pending_right.is_none() {
                if self.stalled() {
                    // Release any frame held on the healthy camera while its partner is stalled
                    // so zero ring buffers remain pinned across a brownout or camera restart.
                    if self.pending_left.take().is_some() {
                        self.stats.left_dropped += 1;
                    }
                    if self.pending_right.take().is_some() {
                        self.stats.right_dropped += 1;
                    }
                }
                return Ok(None);
            }
            let left = self.pending_left.take().expect("checked above");
            let right = self.pending_right.take().expect("checked above");
            let tl = left.lease().timestamp_ns();
            let tr = right.lease().timestamp_ns();
            let skew = tl.abs_diff(tr);
            if skew <= self.max_skew_ns {
                self.stats.paired += 1;
                self.stats.last_skew_ns = skew;
                return Ok(Some((left, right)));
            }
            if tl < tr {
                drop(left);
                self.pending_right = Some(right);
                self.stats.left_dropped += 1;
            } else {
                drop(right);
                self.pending_left = Some(left);
                self.stats.right_dropped += 1;
            }
        }
    }
}
