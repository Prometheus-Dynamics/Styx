//! A ring reader's frames as `styx:frame` values, and [`PairedFeed`] for pairing `isp0` and
//! `isp1` ring readers by frame id.

use std::cmp::Ordering;
use std::fmt;
use std::time::Duration;

use styx_socket::{Frame, ReadError, Reader};

use crate::value::StyxFrame;

/// The next frame the reader has, as a value. The value holds the frame's buffer and the ring's
/// hold on it until it drops, so the producer keeps the buffer while the graph has the value.
pub fn next_value(reader: &mut Reader) -> Result<Option<StyxFrame>, ReadError> {
    Ok(reader.next_frame()?.map(StyxFrame::from_ring))
}

/// The newest frame the reader has, as a value; older ones are passed over and counted as
/// superseded, as [`Reader::latest`] does.
pub fn latest_value(reader: &mut Reader) -> Result<Option<StyxFrame>, ReadError> {
    Ok(reader.latest()?.map(StyxFrame::from_ring))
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
        let Some(f0) = self.isp0.next_frame()? else {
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
        let Some(f0) = self.isp0.latest()? else {
            return Ok(None);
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
