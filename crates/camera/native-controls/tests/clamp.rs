//! The clamp reports on a mode like the board's: a 915-line shortest frame, with the sensor's margin
//! (25 lines), minimum (16 codes, one line) and fraction bits (4). The sensor clamps (the test
//! double does, as the driver does) and reports; these tests check that the native controls take the
//! applied value and the clamp, and the reason, from that report.

use crate::common;

use lemnos_contract_camera_sensor::{GainRange, Mode};
use styx_controls::{Control, ControlValue, Update};
use styx_native_controls::{ClampReason, Initial, NativeControls};

use common::Sensor;

/// The board-like mode: a 915-line shortest frame at `line_time_ps`, the sensor's limits as the
/// sim and the contract's test doubles report them.
fn board_mode(line_time_ps: u32) -> Mode {
    Mode {
        line_time_ps,
        line_length: 1456,
        frame_length_min: 915,
        frame_length_max: 52_000,
        exposure_min: 16,
        exposure_margin: 25,
        exposure_fraction_bits: 4,
        analogue_gain: GainRange {
            min: 16,
            max: 255,
            unity: 16,
            step: 1,
            law: lemnos_contract_camera_sensor::GainLaw::Linear,
        },
        exposure_delay: 2,
        gain_delay: 2,
        frame_length_delay: 2,
        frame_offset_ps: 0,
        ..Mode::default()
    }
}

fn start(exposure_us: u32, frame_rate_milli: u32) -> Initial {
    Initial {
        exposure_us,
        gain_milli: 1_000,
        frame_rate_milli,
    }
}

/// Controls and a double streaming on frames `0..=frames`: the setup is written and each frame
/// started, so the driver's report of what is in force is read at each.
fn streaming(mode: &Mode, initial: Initial, frames: u64) -> (NativeControls, Sensor) {
    let mut controls = NativeControls::new(mode, initial).unwrap();
    let mut sensor = Sensor::new(mode);
    controls.prepare(&mut sensor).unwrap();
    for k in 0..=frames {
        sensor.frame = k;
        controls.frame_start(&mut sensor, k).unwrap();
    }
    (controls, sensor)
}

#[test]
fn a_10_ms_exposure_at_the_915_line_ceiling_is_clamped_to_the_frame_less_the_margin() {
    // 240 fps is past the mode's ceiling: the frame is its shortest, 915 lines. The exposure can be
    // (915 - 25) = 890 lines: 890 x 7.583 us = 6 748.9 us, applied as 6 749 us.
    let (controls, _) = streaming(&board_mode(7_583_000), start(10_000, 240_000), 0);
    assert_eq!(controls.initial_rate().lines, 915);
    assert!(
        controls.initial_rate().clamped,
        "the driver clamped the frame length"
    );
    let report = controls.exposure_report();
    assert_eq!(
        (report.requested_us, report.applied_us),
        (10_000, Some(6_749))
    );
    let clamp = report.clamp.expect("a clamp");
    assert_eq!(clamp.reason, ClampReason::Ceiling);
    assert_eq!(clamp.frame_lines, Some(915));
    assert_eq!(
        clamp.text,
        "exposure asked 10000 us, the frame is 915 lines, exposure can be at most 6749 us: applied 6749 us"
    );
    // The frame shows what was applied.
    assert_eq!(controls.metadata(0, 0).exposure_us, 6_749);
}

#[test]
fn at_9_1_us_a_line_the_same_frame_allows_8_099_us() {
    // The line time of the simulated board: (915 - 25) x 9.1 us = 8 099 us.
    let (controls, _) = streaming(&board_mode(9_100_000), start(10_000, 240_000), 0);
    let report = controls.exposure_report();
    assert_eq!(report.applied_us, Some(8_099));
    assert!(
        report
            .clamp
            .expect("a clamp")
            .text
            .contains("at most 8099 us")
    );
}

#[test]
fn an_exposure_the_frame_holds_is_applied_as_asked_with_no_clamp() {
    let (controls, _) = streaming(&board_mode(7_583_000), start(5_000, 240_000), 0);
    let report = controls.exposure_report();
    assert_eq!(report.requested_us, 5_000);
    assert!(report.clamp.is_none(), "{report:?}");
    // The report is in whole lines (659 lines of 7.583 us): 4 997 us, not the 5 000 asked.
    assert_eq!(report.applied_us, Some(4_997));
    assert!(controls.clamp(Control::Exposure).is_none());
}

#[test]
fn an_exposure_below_the_sensors_minimum_is_clamped_up_to_one_line() {
    // One line is 7.583 us: the minimum is 16 codes, which is 8 us after rounding.
    let (controls, _) = streaming(&board_mode(7_583_000), start(1, 240_000), 0);
    let report = controls.exposure_report();
    assert_eq!(report.applied_us, Some(8));
    let clamp = report.clamp.expect("a clamp");
    assert_eq!(clamp.reason, ClampReason::Floor);
    assert_eq!(
        clamp.text,
        "exposure asked 1 us, the frame is 915 lines, exposure can be at least 8 us: applied 8 us"
    );
}

#[test]
fn a_frame_rate_asked_inside_the_frame_lengths_keeps_the_exposure_it_holds() {
    // 60 fps at 7.583 us is 2 198 lines: the ceiling there is 2 173 lines, far above 10 ms.
    let (controls, _) = streaming(&board_mode(7_583_000), start(10_000, 60_000), 0);
    assert!(controls.exposure_report().clamp.is_none());
    assert!(!controls.initial_rate().clamped);
    // The report is in whole lines (1318 lines of 7.583 us): 9 994 us, not the 10 000 asked.
    assert_eq!(controls.exposure_report().applied_us, Some(9_994));
}

#[test]
fn a_running_request_past_the_ceiling_is_fitted_to_it_before_the_post_and_reported_clamped() {
    let mode = board_mode(7_583_000);
    let (mut controls, mut sensor) = streaming(&mode, start(5_000, 240_000), 5);
    let landings = controls
        .request(
            &mut sensor,
            &[Update {
                control: Control::Exposure,
                value: ControlValue::Manual(20_000),
                frame: 7,
            }],
        )
        .expect("clamped, not refused");
    assert_eq!(landings.len(), 1);
    assert!(
        landings.iter().all(|l| l.clamped),
        "the answer says it was clamped"
    );
    // Fitted before the post: the frame's ceiling, 915 lines less the margin, goes to the sensor,
    // and the clamp is known at once, before any report.
    assert_eq!(
        controls
            .clamp(Control::Exposure)
            .map(|c| (c.requested, c.applied)),
        Some((20_000, 6_749))
    );
    assert_eq!(
        sensor.exposure.last().map(|&(_, code)| code),
        Some(890 << 4)
    );
    for k in 6..=7 {
        sensor.frame = k;
        controls.frame_start(&mut sensor, k).unwrap();
    }
    assert_eq!(controls.metadata(7, 0).exposure_us, 6_749);
    assert_eq!(controls.exposure_report().requested_us, 20_000);
    assert_eq!(controls.exposure_report().applied_us, Some(6_749));
    assert_eq!(
        controls.clamp(Control::Exposure).map(|c| c.frame_lines),
        Some(Some(915))
    );
}

#[test]
fn the_gain_range_is_clamped_both_ways() {
    let mode = board_mode(7_583_000);
    let (mut controls, mut sensor) = streaming(&mode, start(5_000, 240_000), 2);
    // Above the top code: asked 16 000 milli, the codes stop at 255.
    controls
        .request(
            &mut sensor,
            &[Update {
                control: Control::Gain,
                value: ControlValue::Manual(16_000),
                frame: 3,
            }],
        )
        .unwrap();
    for k in 3..=5 {
        sensor.frame = k;
        controls.frame_start(&mut sensor, k).unwrap();
    }
    let clamp = controls.clamp(Control::Gain).expect("a gain clamp");
    assert_eq!(
        (clamp.applied, clamp.reason),
        (15_938, ClampReason::Ceiling)
    );
    // Inside the codes: 2.0x is a code, so no clamp.
    controls
        .request(
            &mut sensor,
            &[Update {
                control: Control::Gain,
                value: ControlValue::Manual(2_000),
                frame: 6,
            }],
        )
        .unwrap();
    for k in 6..=8 {
        sensor.frame = k;
        controls.frame_start(&mut sensor, k).unwrap();
    }
    assert!(controls.clamp(Control::Gain).is_none(), "2.0x is a code");
}

/// The Raze #2 hang's pattern (2026-12-10): a manual 157 709 us exposure at 120 fps, repeated by
/// the 3A loop on every frame with its gain. The value no frame can take is fitted once and posted
/// once; a repeat of what the sensor already holds posts nothing; and a settled camera reads the
/// driver's report only every 64 frames, not on every frame start.
#[test]
fn a_loop_repeating_an_exposure_past_the_ceiling_posts_it_once_and_reads_the_report_rarely() {
    let mode = board_mode(7_583_000);
    let (mut controls, mut sensor) = streaming(&mode, start(5_000, 240_000), 5);
    let (posts_before, reads_before) = (sensor.posts.len(), sensor.reads);
    for k in 6..=205 {
        controls
            .request(
                &mut sensor,
                &[
                    Update {
                        control: Control::Exposure,
                        value: ControlValue::Manual(157_709),
                        frame: k + 2,
                    },
                    Update {
                        control: Control::Gain,
                        value: ControlValue::Manual(1_000),
                        frame: k + 2,
                    },
                ],
            )
            .expect("fitted, not refused");
        sensor.frame = k + 1;
        controls.frame_start(&mut sensor, k + 1).unwrap();
    }
    let posts = sensor.posts.len() - posts_before;
    let reads = sensor.reads - reads_before;
    assert_eq!(
        sensor
            .exposure
            .iter()
            .filter(|&&(_, code)| code == 890 << 4)
            .count(),
        1,
        "the fitted exposure is posted once: {:?}",
        sensor.exposure
    );
    assert!(posts <= 1, "200 frames of the same request: {posts} posts");
    assert!(
        reads <= 8,
        "200 settled frames: {reads} reads of the report"
    );
    let report = controls.exposure_report();
    assert_eq!(report.requested_us, 157_709);
    assert_eq!(report.applied_us, Some(6_749));
    let clamp = report.clamp.expect("the clamp stands");
    assert_eq!(clamp.reason, ClampReason::Ceiling);
    assert_eq!(controls.metadata(205, 0).exposure_us, 6_749);
}

/// lemnosd refuses a call that waited for a busy lane its whole deadline with `BUSY` (nothing
/// applied). The frame's other calls would wait out the same lane: a frame whose post met `BUSY`
/// makes no other call, and the value is posted on a later frame once the sensor takes it.
#[test]
fn a_post_refused_busy_ends_the_frames_calls_and_is_posted_once_the_sensor_takes_it() {
    let mode = board_mode(7_583_000);
    let (mut controls, mut sensor) = streaming(&mode, start(5_000, 240_000), 5);
    sensor.busy = true;
    controls
        .request(
            &mut sensor,
            &[Update {
                control: Control::Exposure,
                value: ControlValue::Manual(3_000),
                frame: 6,
            }],
        )
        .expect("a busy sensor is not a fault");
    let reads = sensor.reads;
    sensor.frame = 6;
    controls.frame_start(&mut sensor, 6).unwrap();
    assert_eq!(
        sensor.reads, reads,
        "no report read in a frame a post met BUSY"
    );
    sensor.busy = false;
    for k in 7..=10 {
        sensor.frame = k;
        controls.frame_start(&mut sensor, k).unwrap();
    }
    assert!(
        sensor
            .exposure
            .iter()
            .any(|&(_, code)| code == controls_code(3_000)),
        "posted once the sensor takes it: {:?}",
        sensor.exposure
    );
}

/// 3 000 us in sixteenths of a 7.583 us line, as the controls round it.
fn controls_code(us: u32) -> u32 {
    ((u64::from(us) * 1_000_000 * 16 + 7_583_000 / 2) / 7_583_000) as u32
}

#[test]
fn a_frame_read_while_a_new_exposure_is_on_its_way_never_shows_more_than_it_holds() {
    // Started at 12 ms where the frame holds 8 099 us: the driver fitted it, and said so.
    let mode = board_mode(9_100_000);
    let (mut controls, mut sensor) = streaming(&mode, start(12_000, 240_000), 5);
    assert_eq!(controls.metadata(5, 0).exposure_us, 8_099);
    // A new exposure is asked: until it lands, the driver's reports leave the exposure out, and
    // the frames read meanwhile show the start-up value as the driver applied it, not as asked.
    controls
        .request(
            &mut sensor,
            &[Update {
                control: Control::Exposure,
                value: ControlValue::Manual(5_000),
                frame: 6,
            }],
        )
        .unwrap();
    let mut shown = Vec::new();
    for k in 6..=12 {
        sensor.frame = k;
        controls.frame_start(&mut sensor, k).unwrap();
        shown.push(controls.metadata(k, 0).exposure_us);
    }
    assert!(shown.iter().all(|&us| us <= 8_099), "{shown:?}");
    assert_eq!(shown.last(), Some(&5_000), "{shown:?}");
}
