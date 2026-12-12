//! Two independent camera clocks on the same grid. The periods and starting error
//! magnitudes are the medians and p99 errors from testing/board-runs/phase-grid.md.
//! Those runs used one camera. Signs, exposures, clock origins and faults are synthetic.

use super::{
    ExposureTiming, FrameMetadata, Hop, Initial, NativeControls, PhaseLock, PhaseTarget,
    stamp_frame,
};
use crate::{PhaseState, Shutter};
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FramePool, packed_layouts};

// Reuse the sensor contract double so only writes accepted by the sensor can move a clock.
#[path = "../../native-controls/tests/common/mod.rs"]
mod common;

const PERIOD: u64 = 8_333_333;
const FIRST: u64 = 200_000_000_000 * PERIOD;
const LINE: u64 = 9_100;
const BASE: u32 = 915;
const TIMING: ExposureTiming = ExposureTiming {
    shutter: Shutter::Global,
    exposure_end_lines: 0,
    stamp_delay_ns: 0,
};

struct Camera {
    controls: NativeControls,
    sensor: common::Sensor,
    phase: PhaseLock,
    pool: FramePool<FrameMetadata>,
    stamp: u64,
    wall_offset: i64,
    period: u64,
    write_lag: u64,
    timed: bool,
}

impl Camera {
    fn new(period: u64, origin: u64, error: i64, exposure_us: u32) -> Self {
        let mut mode = common::mode(2, 2, 2);
        mode.frame_length_min = 910;
        mode.frame_offset_ps = u64::from(common::LINE_TIME_PS);
        let mut sensor = common::Sensor::new(&mode);
        let mut controls = NativeControls::new(
            &mode,
            Initial {
                exposure_us,
                frame_rate_milli: 120_000,
                ..common::START
            },
        )
        .unwrap();
        controls.prepare(&mut sensor).unwrap();
        controls.set_exposure_timing(Some(TIMING));
        assert_eq!(sensor.frame_length, [(0, BASE)]);
        let mut phase = PhaseLock::default();
        phase.set_target(Some(PhaseTarget::shared(PERIOD)));
        let stamp = origin.saturating_add_signed(error) + half_exposure(&sensor, 0);
        Self {
            controls,
            sensor,
            phase,
            pool: FramePool::host(1, BufferSize::new(64, 0)).unwrap(),
            stamp,
            wall_offset: i64::try_from(FIRST - origin).unwrap(),
            period,
            write_lag: 0,
            timed: true,
        }
    }

    fn lease(&self, id: u64) -> super::Lease {
        let layouts = packed_layouts(FourCc::GREY, 8, 8, None, None).unwrap();
        let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(8, 8).unwrap());
        self.pool
            .acquire(FrameEntry::new(id, self.stamp, format, layouts))
            .unwrap()
    }

    /// Return the published time on the shared clock. The lease and wire metadata
    /// must agree even when the camera lacks timing facts.
    fn frame(&mut self, id: u64, busy: bool) -> u64 {
        let mut lease = self.lease(id);
        self.sensor.frame = id;
        self.controls.frame_start(&mut self.sensor, id).unwrap();
        // The receiver may advance while the control write is in progress.
        self.sensor.frame += self.write_lag;
        self.sensor.busy = busy;
        let before = self.phase.status();
        let posts = self.sensor.posts.len();
        stamp_frame(
            &mut lease,
            &mut self.controls,
            &mut self.sensor,
            &mut self.phase,
            true,
            None,
            || self.wall_offset,
        );
        self.sensor.busy = false;
        let status = self.phase.status();
        if busy {
            assert_eq!(self.sensor.posts.len(), posts);
            assert_eq!(status.nudges, before.nudges);
            assert_eq!(status.lines_moved, before.lines_moved);
        }

        let mut wire = [0; styx_controls::WIRE_BYTES];
        lease.meta().to_bytes(&mut wire);
        let meta = FrameMetadata::from_bytes(&wire).unwrap();
        let middle = self.stamp - half_exposure(&self.sensor, id);
        let expected = if self.timed { middle } else { self.stamp };
        assert_eq!(meta.hops.get(Hop::Sensor), Some(self.stamp));
        assert_eq!(meta.hops.get(Hop::Exposure), self.timed.then_some(middle));
        assert_eq!(meta.sensor_timestamp_ns, expected);
        assert_eq!(lease.timestamp_ns(), expected);
        let shared = lease.timestamp_ns().saturating_add_signed(self.wall_offset);
        let error = i128::from(shared) - i128::from(FIRST + id * PERIOD);
        assert_eq!(status.error_ns.map(i128::from), Some(error), "frame {id}");
        assert_eq!(
            status.state == PhaseState::Locked,
            error.abs() <= i128::from(LINE)
        );

        // A write that first shows on frame k moves k+1. Read the final length
        // for k from the sensor, independently of the controller's prediction.
        let &(_, lines) = self
            .sensor
            .frame_length
            .iter()
            .rev()
            .find(|&&(k, _)| k <= id)
            .unwrap();
        self.stamp += self.period + u64::from(lines) * LINE - u64::from(BASE) * LINE;
        shared
    }
}

fn half_exposure(sensor: &common::Sensor, id: u64) -> u64 {
    // The sensor reports exposure in sixteenths of a line.
    (u64::from(sensor.exposure_at(id)) * LINE + 16) / 32
}

fn pair() -> (Camera, Camera) {
    (
        Camera::new(8_335_777, 10_000_000_000, 4_122_200, 7_500),
        Camera::new(8_335_704, 32_000_000_000, -4_126_800, 4_000),
    )
}

#[test]
fn two_cameras_hold_the_same_exposure_grid_after_busy_and_late_writes() {
    let (mut a, mut b) = pair();
    a.write_lag = 1;
    let mut worst = [0; 3];
    let mut both_locked = 0;
    for id in 0..400 {
        let left = a.frame(id, id == 0 || id == 2);
        let right = b.frame(id, id == 1);
        if id == 2 {
            // The first accepted shortening was posted on frame 1. The sensor
            // was already on 2, so frame 4 gets the step and 5 its restore.
            assert_eq!(&a.sensor.frame_length[1..], &[(4, 910), (5, BASE)]);
            assert_eq!(a.phase.status().nudges, 1);
            assert_eq!(a.phase.status().lines_moved, 5);
            assert_eq!(b.phase.status().nudges, 2);
        }
        if id >= 160 {
            let grid = FIRST + id * PERIOD;
            worst[0] = worst[0].max(left.abs_diff(grid));
            worst[1] = worst[1].max(right.abs_diff(grid));
            worst[2] = worst[2].max(left.abs_diff(right));
            if a.phase.status().state == PhaseState::Locked
                && b.phase.status().state == PhaseState::Locked
            {
                both_locked += 1;
            }
        }
    }
    println!("peak settled error in ns [left, right, pair] = {worst:?}");
    assert!(both_locked > 0);
    // Allow for four frames of free-running drift plus rounding to a whole line.
    assert!(worst[0] <= 2 * LINE && worst[1] <= 2 * LINE && worst[2] <= 2 * LINE);
}

#[test]
fn a_missing_timing_table_leaves_only_that_camera_on_receiver_time() {
    let (mut a, mut b) = pair();
    b.write_lag = 1;
    b.controls.set_exposure_timing(None);
    b.timed = false;
    let mut receiver_locked = false;
    for id in 0..240 {
        let left = a.frame(id, false);
        let right = b.frame(id, false);
        if id >= 160 {
            assert!(left.abs_diff(right) <= 4 * LINE);
            receiver_locked |= b.phase.status().state == PhaseState::Locked;
            // A small timestamp difference here hides a real half-exposure offset.
            assert!(left.abs_diff(right - half_exposure(&b.sensor, id)) > 1_900_000);
        }
    }
    assert!(receiver_locked);
}

#[test]
fn an_arrival_stamp_neither_drives_the_lock_nor_claims_sensor_time() {
    let (mut a, mut b) = pair();
    a.frame(0, false);
    assert_eq!(a.phase.status().nudges, 1);
    let mut lease = b.lease(0);
    b.controls.frame_start(&mut b.sensor, 0).unwrap();
    stamp_frame(
        &mut lease,
        &mut b.controls,
        &mut b.sensor,
        &mut b.phase,
        false,
        None,
        || panic!("no sensor time to move onto the grid"),
    );
    assert_eq!(lease.timestamp_ns(), b.stamp);
    assert_eq!(lease.meta().sensor_timestamp_ns, b.stamp);
    assert_eq!(lease.meta().hops.get(Hop::Sensor), None);
    assert_eq!(lease.meta().hops.get(Hop::Exposure), None);
    assert_eq!(b.phase.status().error_ns, None);
    assert!(b.sensor.posts.is_empty());
}
