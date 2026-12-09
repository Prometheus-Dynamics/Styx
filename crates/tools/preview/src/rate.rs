//! The rate cap: which source frames a preview encodes, decided from the frames' own
//! timestamps (`CLOCK_MONOTONIC` nanoseconds), so the cap is the same whatever the clock source.

/// Admits frames at most `max_fps` per second, spread evenly.
///
/// The first frame is admitted. After that a frame is admitted when its timestamp reaches the
/// next due time, less a tolerance of one eighth of an interval (so a 60 fps source capped at 15
/// gives every fourth frame even when the timestamps jitter). The due times stay on one grid, so a
/// source that is not a whole multiple of the cap still gives the cap (20.2 fps capped at 15 gives
/// three frames of four). After a gap (a frame a whole interval past its due time) the due time
/// restarts from the frame that ends it, not from the past.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateCap {
    interval_ns: u64,
    tolerance_ns: u64,
    /// The next due time; `None` until the first frame.
    next_due_ns: Option<u64>,
}

impl RateCap {
    /// A cap at `max_fps`. The caller checks that `max_fps` is finite and positive.
    #[cfg(any(target_os = "linux", feature = "orion", test))]
    pub fn new(max_fps: f64) -> Self {
        let interval_ns = (1_000_000_000.0 / max_fps).round() as u64;
        let interval_ns = interval_ns.max(1);
        Self {
            interval_ns,
            tolerance_ns: interval_ns / 8,
            next_due_ns: None,
        }
    }

    /// The interval between admitted frames, in nanoseconds.
    pub const fn interval_ns(&self) -> u64 {
        self.interval_ns
    }

    /// The jitter tolerance (one eighth of an interval), in nanoseconds.
    pub const fn tolerance_ns(&self) -> u64 {
        self.tolerance_ns
    }

    /// The next due timestamp, or `None` before the first frame.
    pub const fn next_due_ns(&self) -> Option<u64> {
        self.next_due_ns
    }

    /// Whether the frame stamped `timestamp_ns` is encoded. Dropped frames cost nothing else.
    pub fn admit(&mut self, timestamp_ns: u64) -> bool {
        let Some(due) = self.next_due_ns else {
            self.next_due_ns = Some(timestamp_ns.saturating_add(self.interval_ns));
            return true;
        };
        if timestamp_ns.saturating_add(self.tolerance_ns) < due {
            return false;
        }
        let on_schedule = due.saturating_add(self.interval_ns);
        self.next_due_ns = Some(if timestamp_ns < on_schedule {
            on_schedule
        } else {
            // A gap: restart from this frame, or the frames after it would all be due at once.
            timestamp_ns
                .saturating_add(self.interval_ns)
                .saturating_sub(self.tolerance_ns)
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::RateCap;

    #[test]
    fn sixty_to_fifteen_takes_every_fourth_frame() {
        let mut cap = RateCap::new(15.0);
        // A 60 fps source with nanosecond timestamps from a monotonic clock.
        let admitted: Vec<usize> = (0..240_usize)
            .filter(|&i| cap.admit(1_000_000_000 + i as u64 * 16_666_667))
            .collect();
        assert_eq!(admitted.len(), 60);
        assert!(
            admitted.windows(2).all(|w| w[1] - w[0] == 4),
            "{admitted:?}"
        );
    }

    /// DEV-ROUND-1 on Raze #2: a USB camera at 20.2 fps under a 15 fps cap gave 10.0 fps (every
    /// other frame).
    #[test]
    fn a_source_not_a_multiple_of_the_cap_still_gives_the_cap() {
        let mut cap = RateCap::new(15.0);
        let period = 49_504_950_u64; // 20.2 fps
        let frames = (10_000_000_000 / period) as usize;
        let admitted: Vec<u64> = (0..frames)
            .map(|i| 1_000_000_000 + i as u64 * period)
            .filter(|&t| cap.admit(t))
            .collect();
        // 10 s at 15 fps.
        assert!((147..=151).contains(&admitted.len()), "{}", admitted.len());
        // Spread, not bunched: never two source frames in a row dropped.
        assert!(
            admitted.windows(2).all(|w| w[1] - w[0] <= 2 * period),
            "{admitted:?}"
        );
    }

    #[test]
    fn jittered_timestamps_still_keep_the_rate() {
        let mut cap = RateCap::new(15.0);
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut t = 0_u64;
        let mut admitted = 0;
        for _ in 0..600 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            t += 16_666_667 + state % 2_000_000 - 1_000_000;
            admitted += usize::from(cap.admit(t));
        }
        assert!((148..=152).contains(&admitted), "{admitted}");
    }

    #[test]
    fn a_gap_restarts_the_schedule_from_the_frame_that_ends_it() {
        let mut cap = RateCap::new(10.0);
        assert!(cap.admit(0));
        // Ten seconds of nothing, then a frame: admitted, and the next one is one interval on.
        assert!(cap.admit(10_000_000_000));
        assert!(!cap.admit(10_000_000_000 + 50_000_000));
        assert!(cap.admit(10_000_000_000 + 100_000_000));
    }
}
