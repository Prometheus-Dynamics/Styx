//! Where a frame's exposure sits against the receiver's frame-start stamp, so the frame's time can
//! be its exposure's middle. The shutter and the fixed delays are chip facts, given as data (the
//! sensor's tuning file, `[timing]`); the exposure, line time and readout are the frame's own, as
//! the controls have them in force.

/// How the sensor's rows are exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shutter {
    /// Every row's exposure starts and ends together; the rows are then read out one line at a
    /// time. The exposure ends before the first line is read.
    Global,
    /// Each row's exposure ends as that row is read, so the rows' exposures are staggered by the
    /// line time. The frame's middle row stands for the frame.
    Rolling,
}

/// The sensor's timing facts that place a frame's exposure against the receiver's stamp, which is
/// taken at the frame's start (the first line's readout, the CSI-2 frame start).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExposureTiming {
    /// The sensor's shutter.
    pub shutter: Shutter,
    /// Global shutter: whole lines from the end of the exposure to the first line's readout. Not
    /// used for a rolling shutter.
    pub exposure_end_lines: u32,
    /// The receiver's stamp after the first line's readout began (the frame-start packet's way to
    /// the receiver and its interrupt), in nanoseconds.
    pub stamp_delay_ns: u32,
}

impl ExposureTiming {
    /// How far before the receiver's stamp the exposure's middle is, in nanoseconds, rounded to the
    /// nearest: for a frame exposed `exposure_ps`, with lines of `line_time_ps` and a readout of
    /// `readout_ps` (the mode's, `active lines × line time`).
    ///
    /// Global: `exposure / 2 + exposure_end_lines × line time + stamp delay`.
    /// Rolling: the middle row is read `readout / 2` after the stamp and its exposure ends there, so
    /// `exposure / 2 − readout / 2 + stamp delay`, negative when the exposure is shorter than the
    /// readout.
    pub fn offset_ns(&self, exposure_ps: u64, line_time_ps: u32, readout_ps: u64) -> i64 {
        let half = i128::from(exposure_ps) / 2;
        let delay = i128::from(self.stamp_delay_ns) * 1_000;
        let place = match self.shutter {
            Shutter::Global => i128::from(self.exposure_end_lines) * i128::from(line_time_ps),
            Shutter::Rolling => -(i128::from(readout_ps) / 2),
        };
        let ps = half + delay + place;
        i64::try_from((ps + 500).div_euclid(1_000)).unwrap_or(if ps < 0 {
            i64::MIN
        } else {
            i64::MAX
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 7.58 us a line: a 728-clock line at 96 MHz.
    const LINE_PS: u32 = 7_583_333;

    #[test]
    fn a_global_shutter_puts_the_middle_half_the_exposure_and_the_fixed_part_before_the_stamp() {
        let none = ExposureTiming {
            shutter: Shutter::Global,
            exposure_end_lines: 0,
            stamp_delay_ns: 0,
        };
        // 8 ms of exposure: its middle is 4 ms before the stamp, whatever the readout.
        assert_eq!(
            none.offset_ns(8_000_000_000, LINE_PS, 6_066_666_400),
            4_000_000
        );
        let fixed = ExposureTiming {
            exposure_end_lines: 2,
            stamp_delay_ns: 1_500,
            ..none
        };
        // Two lines (15.17 us) and the stamp's 1.5 us on top.
        assert_eq!(fixed.offset_ns(8_000_000_000, LINE_PS, 0), 4_016_667);
    }

    #[test]
    fn a_rolling_shutter_s_middle_row_can_fall_after_the_stamp() {
        let rolling = ExposureTiming {
            shutter: Shutter::Rolling,
            exposure_end_lines: 99,
            stamp_delay_ns: 0,
        };
        // 1 ms exposed, 10 ms read out: the middle row's exposure middle is 4.5 ms after the stamp.
        assert_eq!(
            rolling.offset_ns(1_000_000_000, LINE_PS, 10_000_000_000),
            -4_500_000
        );
        // 30 ms exposed: 10 ms before.
        assert_eq!(
            rolling.offset_ns(30_000_000_000, LINE_PS, 10_000_000_000),
            10_000_000
        );
    }
}
