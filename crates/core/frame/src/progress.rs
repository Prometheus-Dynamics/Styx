//! A frame handed out while its buffer is still being written, top to bottom (a receiver that says
//! at the frame's start which buffer it writes): how many rows are final so far, and whether the
//! frame completed or failed. A lease without progress ([`crate::FrameLease::progress`] `None`) is
//! a complete frame.
//!
//! The rows are worked out from time, as the producer's rule says (Lemnos `docs/streams.md`,
//! "Frames in progress"): the frame began at `start_ns`, a row lands every `line_ns`, so after
//! `t` nanoseconds about `t / line_ns` rows have landed. One row is held back as a guard against
//! the write still in flight, and a running frame never reports its last row: only completion
//! says every row is final. A line time of 0 (none known yet) reports 0 rows until completion.
//!
//! Whether rows already written read back right through the CPU's view of the buffer is the
//! memory's matter ([`crate::CpuAccess`]): a read window is opened per read, as for any lease.
//!
//! Nothing here allocates: the progress is a field of the buffer's slot, set when the lease is
//! made ([`crate::FramePool::acquire_started`]) and ended by the producer
//! ([`crate::FrameLease::complete_progress`], [`crate::FrameLease::fail_progress`]). Every share
//! of the lease sees the same progress. The progress lives as long as a lease on the slot does.

use core::cell::UnsafeCell;

use crate::sync::{AtomicU32, Ordering};

/// No progress: the lease was made over a complete frame.
const NONE: u32 = 0;
const RUNNING: u32 = 1;
const COMPLETE: u32 = 2;
const FAILED: u32 = 3;

/// When a frame in progress began and how fast its rows land: see the module docs.
#[derive(Clone, Copy, Debug)]
pub struct SliceTiming {
    /// The frame's start, on `clock`'s timeline (`CLOCK_MONOTONIC` nanoseconds for a receiver).
    pub start_ns: u64,
    /// Time per row; 0 when not known (rows then stay 0 until the frame completes).
    pub line_ns: u64,
    /// The frame's height in rows.
    pub rows: u32,
    /// Now, on `start_ns`'s timeline.
    pub clock: fn() -> u64,
}

impl SliceTiming {
    const EMPTY: Self = Self {
        start_ns: 0,
        line_ns: 0,
        rows: 0,
        clock: zero,
    };

    /// Timing for a frame whose row progress is driven explicitly by the producer via
    /// [`crate::FrameLease::advance_progress`] and [`crate::FrameLease::complete_progress`]
    /// rather than estimated from a sensor line clock.
    pub const fn explicit(rows: u32) -> Self {
        Self {
            start_ns: 0,
            line_ns: 0,
            rows,
            clock: zero,
        }
    }

    /// Rows final at `now`: whole rows since the start, less the one in flight, and never the
    /// last one while the frame runs.
    pub fn rows_at(&self, now: u64) -> u32 {
        if self.line_ns == 0 {
            return 0;
        }
        let landed = now.saturating_sub(self.start_ns) / self.line_ns;
        let final_rows = landed.saturating_sub(1);
        let cap = u64::from(self.rows.saturating_sub(1));
        final_rows.min(cap) as u32
    }

    /// When at least `rows` rows will be final, by [`Self::rows_at`] (`None` when no line time is
    /// known or the frame's own rows will not get there while it runs).
    pub fn time_of(&self, rows: u32) -> Option<u64> {
        if self.line_ns == 0 || rows >= self.rows {
            return None;
        }
        let lines = u64::from(rows).checked_add(1)?;
        self.start_ns.checked_add(lines.checked_mul(self.line_ns)?)
    }
}

fn zero() -> u64 {
    0
}

/// How far a frame has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressState {
    /// Being written: the rows reported are final.
    Running,
    /// Every row is final.
    Complete,
    /// It will not complete: the producer abandoned it.
    Failed,
}

/// What a wait for rows ended with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressWait {
    /// At least the rows asked for are final (the count now).
    Rows(u32),
    /// The frame is complete: every row is final.
    Complete,
    /// The frame failed: it will not complete (drop it).
    Failed,
    /// Neither within the timeout.
    TimedOut,
}

/// A slot's progress. `timing` is written only while the slot's one lease is being made (refs
/// just moved 0 to 1), and read only through a lease; `state` orders the ends.
pub(crate) struct SlotProgress {
    state: AtomicU32,
    explicit_rows: AtomicU32,
    timing: UnsafeCell<SliceTiming>,
    #[cfg(feature = "std")]
    lock: std::sync::Mutex<()>,
    #[cfg(feature = "std")]
    changed: std::sync::Condvar,
}

impl SlotProgress {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU32::new(NONE),
            explicit_rows: AtomicU32::new(0),
            timing: UnsafeCell::new(SliceTiming::EMPTY),
            #[cfg(feature = "std")]
            lock: std::sync::Mutex::new(()),
            #[cfg(feature = "std")]
            changed: std::sync::Condvar::new(),
        }
    }

    /// The slot's acquire: no progress, or `timing`'s.
    ///
    /// # Safety
    ///
    /// The caller holds the slot alone (its `refs` just moved 0 to 1) and no lease exists yet.
    pub(crate) unsafe fn reset(&self, timing: Option<SliceTiming>) {
        self.explicit_rows.store(0, Ordering::Relaxed);
        match timing {
            None => self.state.store(NONE, Ordering::Release),
            Some(timing) => {
                // SAFETY: the caller's contract: nothing else reads the slot's timing now.
                unsafe { *self.timing.get() = timing };
                self.state.store(RUNNING, Ordering::Release);
            }
        }
    }

    /// Producer reports at least `rows` rows are final while the frame runs (clamped below the
    /// final row until [`Self::end`] completes the frame). Returns `true` if the reported count
    /// increased and wakes every waiting consumer.
    pub(crate) fn advance(&self, rows: u32) -> bool {
        if self.state.load(Ordering::Acquire) != RUNNING {
            return false;
        }
        let cap = self.timing().rows.saturating_sub(1);
        let target = rows.min(cap);
        let prev = self.explicit_rows.fetch_max(target, Ordering::AcqRel);
        let advanced = target > prev;
        if advanced {
            #[cfg(feature = "std")]
            {
                let _held = self
                    .lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.changed.notify_all();
            }
        }
        advanced
    }

    /// Running to `end`; `false` when there was no progress or it had already ended.
    pub(crate) fn end(&self, complete: bool) -> bool {
        let end = if complete { COMPLETE } else { FAILED };
        let moved = self
            .state
            .compare_exchange(RUNNING, end, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if moved {
            #[cfg(feature = "std")]
            {
                let _held = self
                    .lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.changed.notify_all();
            }
        }
        moved
    }

    pub(crate) fn has_progress(&self) -> bool {
        self.state.load(Ordering::Acquire) != NONE
    }

    fn timing(&self) -> SliceTiming {
        // SAFETY: written only before the first lease on the slot existed (see `reset`); a
        // reader holds a lease, so the write happened before (ordered by the slot's `refs`).
        unsafe { *self.timing.get() }
    }
}

/// A frame's progress, through one of its leases: [`crate::FrameLease::progress`].
#[derive(Clone, Copy)]
pub struct FrameProgressRef<'a> {
    pub(crate) progress: &'a SlotProgress,
}

impl core::fmt::Debug for FrameProgressRef<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FrameProgress")
            .field("state", &self.state())
            .field("rows", &self.rows())
            .finish()
    }
}

impl FrameProgressRef<'_> {
    /// When the frame began, its line time, height and clock.
    pub fn timing(&self) -> SliceTiming {
        self.progress.timing()
    }

    /// The frame's state now.
    pub fn state(&self) -> ProgressState {
        match self.progress.state.load(Ordering::Acquire) {
            RUNNING => ProgressState::Running,
            FAILED => ProgressState::Failed,
            _ => ProgressState::Complete,
        }
    }

    /// Every row is final.
    pub fn is_complete(&self) -> bool {
        self.state() == ProgressState::Complete
    }

    /// The frame will not complete.
    pub fn is_failed(&self) -> bool {
        self.state() == ProgressState::Failed
    }

    /// Rows final so far, from the top: the frame's height once complete.
    pub fn rows(&self) -> u32 {
        let timing = self.timing();
        match self.state() {
            ProgressState::Complete => timing.rows,
            ProgressState::Running | ProgressState::Failed => timing
                .rows_at((timing.clock)())
                .max(self.progress.explicit_rows.load(Ordering::Acquire)),
        }
    }

    /// Without waiting: what [`Self::wait`] would return now, `None` while fewer than
    /// `at_least` rows are final and the frame runs.
    pub fn ready(&self, at_least: u32) -> Option<ProgressWait> {
        match self.state() {
            ProgressState::Complete => Some(ProgressWait::Complete),
            ProgressState::Failed => Some(ProgressWait::Failed),
            ProgressState::Running => {
                let rows = self.rows();
                (rows >= at_least).then_some(ProgressWait::Rows(rows))
            }
        }
    }

    /// Waits up to `timeout` until at least `at_least` rows are final, or the frame completes or
    /// fails. It sleeps until the time those rows land, or until the producer ends the frame,
    /// whichever comes first: no polling. Completion is told by whoever reads the producer's
    /// frames (`styx_lemnos::Frames`), so that reader must keep reading.
    #[cfg(feature = "std")]
    pub fn wait(&self, at_least: u32, timeout: std::time::Duration) -> ProgressWait {
        let deadline = std::time::Instant::now() + timeout;
        let p = self.progress;
        let mut held = p
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(w) = self.ready(at_least) {
                return w;
            }
            let now = std::time::Instant::now();
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                return ProgressWait::TimedOut;
            }
            let timing = self.timing();
            let until_rows = timing
                .time_of(at_least)
                .map(|at| std::time::Duration::from_nanos(at.saturating_sub((timing.clock)())));
            let sleep = until_rows.map_or(left, |d| d.min(left));
            held = p
                .changed
                .wait_timeout(held, sleep)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Waits up to `timeout` for the frame to complete (or fail).
    #[cfg(feature = "std")]
    pub fn wait_complete(&self, timeout: std::time::Duration) -> ProgressWait {
        self.wait(u32::MAX, timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_come_from_time_less_a_guard_and_never_the_last() {
        let t = SliceTiming {
            start_ns: 1_000,
            line_ns: 10,
            rows: 8,
            clock: zero,
        };
        assert_eq!(t.rows_at(500), 0, "before the start");
        assert_eq!(
            t.rows_at(1_015),
            0,
            "one row landed, held back as in flight"
        );
        assert_eq!(t.rows_at(1_030), 2);
        assert_eq!(
            t.rows_at(1_000_000),
            7,
            "a running frame never reports its last row"
        );
        assert_eq!(t.time_of(2), Some(1_030));
        assert_eq!(t.time_of(8), None);
        let unknown = SliceTiming { line_ns: 0, ..t };
        assert_eq!(unknown.rows_at(1_000_000), 0);
        assert_eq!(unknown.time_of(1), None);
    }
}
