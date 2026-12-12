//! Phase lock: keeps a camera's frames on a time grid another board gives (stereo from two
//! boards), by lengthening or shortening single frames by whole lines.
//!
//! The grid is `reference_ns + k × period_ns` on this board's `CLOCK_MONOTONIC`: whoever runs the
//! pair (HeliOS) maps the leader's exposure middles onto this board's clock and sends them. Each
//! frame's time (its exposure's middle where the sensor's timing is known) is compared with the
//! nearest grid point, and one frame, the frame length's delay ahead, is lengthened or shortened by
//! the lines that close the error. Corrections still on their way are counted, so the loop does
//! not overshoot. Within half a line it holds: one line is the step.
//!
//! Plain arithmetic on a fixed ring: no allocation per frame.

/// The grid a camera's frames are put on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhaseTarget {
    /// A time a frame's exposure middle should fall on: `CLOCK_MONOTONIC` ns on this board, or
    /// with `shared`, ns of shared time.
    pub reference_ns: u64,
    /// The grid's period, ns. Not 0.
    pub period_ns: u64,
    /// The grid is in shared time: the wall clock, which Orion's time sync keeps the same on
    /// every board (`CLOCK_REALTIME`, ns since 1970). Each frame's time is moved onto it by the
    /// wall clock less the monotonic one, read as the frame comes, so the grid holds while time
    /// sync slews the wall clock. Boards locked to one shared grid line up with no messages
    /// between them but the time sync.
    pub shared: bool,
}

impl PhaseTarget {
    /// A grid in this board's `CLOCK_MONOTONIC`.
    pub const fn monotonic(reference_ns: u64, period_ns: u64) -> Self {
        Self {
            reference_ns,
            period_ns,
            shared: false,
        }
    }

    /// Exposure middles at every whole multiple of `period_ns` of shared time.
    pub const fn shared(period_ns: u64) -> Self {
        Self {
            reference_ns: 0,
            period_ns,
            shared: true,
        }
    }
}

/// What the phase lock is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PhaseState {
    /// No target: the camera runs at its own phase.
    #[default]
    Off,
    /// The error is more than a line: steps are being taken.
    Slewing,
    /// The error is within a line of the grid.
    Locked,
}

impl PhaseState {
    /// The name a status line gives it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Slewing => "slewing",
            Self::Locked => "locked",
        }
    }
}

/// The phase lock's state, for a status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PhaseStatus {
    pub state: PhaseState,
    /// The last frame's error: its time less the nearest grid point, ns. `None` before a frame.
    pub error_ns: Option<i64>,
    /// Steps taken since the target was set.
    pub nudges: u64,
    /// Lines moved since the target was set, each step's size summed.
    pub lines_moved: u64,
}

/// The most lines one frame is lengthened or shortened by: 16 lines is 121 µs at 7.58 µs a line,
/// so a half-period error at 60 fps (8.3 ms) closes in about 70 frames, and a frame's length moves
/// by under 1 %.
pub const MAX_STEP_LINES: i32 = 16;

/// Steps in flight at once: one per frame, for the frame length's delay and a little more.
const IN_FLIGHT: usize = 8;

/// The loop.
#[derive(Debug, Clone, Default)]
pub struct PhaseLock {
    target: Option<PhaseTarget>,
    /// Steps posted, by the frame each lands on, and their lines. A step landing on frame `j`
    /// lengthens frame `j`, so it moves frame `j + 1` and every later one.
    in_flight: [(u64, i32); IN_FLIGHT],
    status: PhaseStatus,
}

impl PhaseLock {
    /// Puts the frames on `target`'s grid from the next frame, or lets them run (`None`).
    pub fn set_target(&mut self, target: Option<PhaseTarget>) {
        let target = target.filter(|t| t.period_ns > 0);
        if target != self.target {
            self.status = PhaseStatus::default();
            self.in_flight = [(0, 0); IN_FLIGHT];
        }
        self.target = target;
    }

    /// The grid, if one is set.
    pub fn target(&self) -> Option<PhaseTarget> {
        self.target
    }

    pub fn status(&self) -> PhaseStatus {
        self.status
    }

    /// Takes frame `frame`'s time and answers the step to take, if any: the frame to lengthen
    /// (the frame length's `delay` ahead) and by how many lines (negative: shorten). Call
    /// [`PhaseLock::posted`] with what was posted.
    pub fn step(
        &mut self,
        frame: u64,
        time_ns: u64,
        line_ps: u32,
        delay: u32,
    ) -> Option<(u64, i32)> {
        let target = self.target?;
        let period = i128::from(target.period_ns);
        let raw = i128::from(time_ns) - i128::from(target.reference_ns);
        let mut error = raw.rem_euclid(period);
        if error >= period - period / 2 {
            error -= period;
        }
        self.status.error_ns = i64::try_from(error).ok();
        let line_ns = i128::from(line_ps) / 1_000;
        // Steps that land on this frame or later have not moved this frame's time yet.
        let pending_lines: i128 = self
            .in_flight
            .iter()
            .filter(|&&(landing, lines)| lines != 0 && landing >= frame)
            .map(|&(_, lines)| i128::from(lines))
            .sum();
        let predicted = error + pending_lines * i128::from(line_ps) / 1_000;
        self.status.state = if error.abs() * 2 <= line_ns.max(1) * 2 {
            PhaseState::Locked
        } else {
            PhaseState::Slewing
        };
        if line_ps == 0 {
            return None;
        }
        // The lines that close the predicted error, to the nearest.
        let ps = -predicted * 1_000;
        let lines = (ps + ps.signum() * i128::from(line_ps) / 2) / i128::from(line_ps);
        let lines =
            i32::try_from(lines.clamp(i128::from(-MAX_STEP_LINES), i128::from(MAX_STEP_LINES)))
                .unwrap_or(0);
        (lines != 0).then_some((frame + u64::from(delay), lines))
    }

    /// Records a step posted: it lands on `landing` and moves `lines` lines (0: none was taken).
    pub fn posted(&mut self, landing: u64, lines: i32) {
        if lines == 0 {
            return;
        }
        // Two dequeues can catch up in one sensor frame. Frame length is an absolute
        // write, so only the last step for that landing can move the following frame.
        // Otherwise take a free slot or the oldest one.
        if let Some(slot) = self
            .in_flight
            .iter_mut()
            .min_by_key(|(at, _)| (*at != landing, *at))
        {
            *slot = (landing, lines);
        }
        self.status.nudges += 1;
        self.status.lines_moved += u64::from(lines.unsigned_abs());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE_PS: u32 = 7_583_333;
    const DELAY: u32 = 2;

    #[test]
    fn a_replaced_length_counts_only_once_in_the_predicted_phase() {
        let mut lock = PhaseLock::default();
        let period = 8_333_333;
        lock.set_target(Some(PhaseTarget::shared(period)));
        lock.posted(13, -5);
        lock.posted(13, -2);
        // Frame 12 is two lines late. The final write to frame 13 covers the full error.
        assert_eq!(lock.step(12, 12 * period + 18_200, 9_100_000, DELAY), None);
        assert_eq!(lock.status().error_ns, Some(18_200));
    }

    /// A camera whose frame period is `period_ns + drift_ns` and whose steps land as asked: runs
    /// `frames` frames from `start_ns` under the lock and returns the errors.
    fn run(
        lock: &mut PhaseLock,
        start_ns: u64,
        period_ns: u64,
        drift_ns: i64,
        frames: u64,
    ) -> Vec<i64> {
        let mut time = i128::from(start_ns);
        let mut lengthen: std::collections::BTreeMap<u64, i32> = Default::default();
        let mut errors = Vec::new();
        for frame in 0..frames {
            if let Some((landing, lines)) = lock.step(frame, time as u64, LINE_PS, DELAY) {
                *lengthen.entry(landing).or_default() += lines;
                lock.posted(landing, lines);
            }
            errors.push(lock.status().error_ns.unwrap());
            let extra = lengthen.remove(&frame).unwrap_or(0);
            time += i128::from(period_ns)
                + i128::from(drift_ns)
                + i128::from(extra) * i128::from(LINE_PS) / 1_000;
        }
        errors
    }

    #[test]
    fn a_half_period_error_closes_and_holds_within_a_line() {
        let period = 16_666_667;
        let mut lock = PhaseLock::default();
        lock.set_target(Some(PhaseTarget::monotonic(1_000_000_000, period)));
        // 8 ms off the grid at the start, and the camera's crystal 50 ppm fast (0.83 us a frame).
        let errors = run(&mut lock, 1_000_000_000 + 8_000_000, period, -833, 300);
        assert!(errors[0].abs() > 7_000_000, "{}", errors[0]);
        let line_ns = i64::from(LINE_PS) / 1_000;
        let settled = &errors[150..];
        assert!(
            settled.iter().all(|e| e.abs() <= line_ns),
            "held within a line: {:?}",
            &settled[..20]
        );
        assert_eq!(lock.status().state, PhaseState::Locked);
        // No overshoot on the way in: the error never changes sign by more than a line.
        let first_cross = errors
            .iter()
            .position(|e| e.abs() <= line_ns)
            .expect("reached");
        assert!(
            errors[first_cross..].iter().all(|e| e.abs() <= 2 * line_ns),
            "no overshoot: {:?}",
            &errors[first_cross..first_cross + 20]
        );
        assert!(lock.status().nudges > 0);
    }

    #[test]
    fn a_target_off_takes_no_steps_and_a_new_one_starts_afresh() {
        let mut lock = PhaseLock::default();
        assert_eq!(lock.step(0, 5, LINE_PS, DELAY), None);
        assert_eq!(lock.status().state, PhaseState::Off);
        lock.set_target(Some(PhaseTarget::monotonic(0, 0)));
        assert_eq!(lock.target(), None, "a period of 0 is no grid");
        lock.set_target(Some(PhaseTarget::monotonic(0, 1_000_000)));
        // 300 us late on a 1 ms grid: shorten by the most a step allows.
        assert_eq!(
            lock.step(10, 300_000, LINE_PS, DELAY),
            Some((12, -MAX_STEP_LINES))
        );
        lock.posted(12, -MAX_STEP_LINES);
        // 600 us late wraps to 400 us early: lengthen.
        let mut fresh = PhaseLock::default();
        fresh.set_target(Some(PhaseTarget::monotonic(0, 1_000_000)));
        assert_eq!(
            fresh.step(10, 600_000, LINE_PS, DELAY),
            Some((12, MAX_STEP_LINES))
        );
        // A step of 20 us (about 3 lines), with nothing in flight.
        assert_eq!(
            fresh.step(11, 1_020_000, LINE_PS, DELAY).map(|s| s.1),
            Some(-3)
        );
        lock.set_target(None);
        assert_eq!(lock.status(), PhaseStatus::default());
    }
}
