//! The proof: a control value lands on the frame its delay says, on a sensor that keeps the mode's
//! delays (see `common`).

use crate::common;

use common::*;
use lemnos_contract_camera_sensor::{fps_milli_of, frame_length_for_fps_milli};
use styx_controls::{Control, ControlValue};

/// One exposure step, 1,000 times: the step frame and both delays vary, the request is made both
/// before its post frame and on it. The brightness and the metadata change on exactly that frame.
#[test]
fn an_exposure_step_lands_on_its_frame_1000_times() {
    let initial = code_for_us(8_000);
    let stepped = code_for_us(12_000);
    for i in 0..1_000u64 {
        let step = 10 + i % 97;
        let delay = (i % 4) as u8;
        let mode = mode(delay, (i / 4 % 4) as u8, 2);
        // Before the post frame (pending), or on it (posted at once).
        let request_at = if i % 2 == 0 {
            step - 4
        } else {
            step - u64::from(delay)
        };
        let end = step + 12;
        let run = run(
            &mode,
            request_at,
            &[update(Control::Exposure, 12_000, step)],
            end,
        )
        .unwrap_or_else(|e| panic!("iteration {i}: {e}"));

        assert_eq!(
            run.landings,
            [(Control::Exposure, step, step)],
            "iteration {i}"
        );
        for k in 0..=end {
            let want = if k < step { initial } else { stepped };
            assert_eq!(
                u64::from(run.sensor.exposure_at(k)),
                want,
                "iteration {i}: exposure in force on frame {k} (step on {step}, delay {delay})"
            );
            let meta = run.controls.metadata(k, 0);
            assert!(
                shown_us(u64::from(run.sensor.exposure_at(k))).contains(&(meta.exposure_us)),
                "iteration {i}: metadata on frame {k}"
            );
            assert_eq!(
                meta.control(Control::Exposure),
                ControlValue::Manual(meta.exposure_us)
            );
            assert!(
                shown_us(u64::from(run.sensor.exposure_at(k))).contains(&(meta.exposure_us)),
                "iteration {i}: metadata against the sensor on frame {k}"
            );
            assert_eq!(
                run.sensor.brightness(k),
                u64::from(run.sensor.exposure_at(k)) * code_for_milli(1_000),
                "iteration {i}: brightness on frame {k}"
            );
        }
        // One write, made in the frame the delay says before the step, for the step frame.
        assert_eq!(
            run.sensor.posts,
            vec![(step - u64::from(delay), step)],
            "iteration {i}: post frame and identity"
        );
    }
}

/// Exposure and gain stepped together, 1,000 times, with their delays varied independently: both
/// land on the step frame every time. With different delays the two writes are in different frames
/// (staggered); with the same delay they share one write.
#[test]
fn exposure_and_gain_stepped_together_land_on_the_same_frame_1000_times() {
    for i in 0..1_000u64 {
        let step = 10 + i % 89;
        let ed = (i % 4) as u8;
        let gd = (i / 4 % 4) as u8;
        let mode = mode(ed, gd, 2);
        // On time for both controls: the request comes no later than the longer delay's post frame.
        let request_at = if i % 3 == 0 {
            step - 4
        } else {
            step - u64::from(ed.max(gd))
        };
        let end = step + 12;
        let run = run(
            &mode,
            request_at,
            &[
                update(Control::Exposure, 12_000, step),
                update(Control::Gain, 2_000, step),
            ],
            end,
        )
        .unwrap_or_else(|e| panic!("iteration {i}: {e}"));

        assert_eq!(
            run.landings,
            [(Control::Exposure, step, step), (Control::Gain, step, step)],
            "iteration {i}"
        );
        for k in 0..=end {
            let (exp, gain) = if k < step {
                (code_for_us(8_000), code_for_milli(1_000))
            } else {
                (code_for_us(12_000), code_for_milli(2_000))
            };
            assert_eq!(
                u64::from(run.sensor.exposure_at(k)),
                exp,
                "iteration {i}: exposure on {k}"
            );
            assert_eq!(
                u64::from(run.sensor.gain_at(k)),
                gain,
                "iteration {i}: gain on {k}"
            );
            let meta = run.controls.metadata(k, 0);
            assert_eq!(
                meta.analogue_gain_milli,
                if k < step { 1_000 } else { 2_000 },
                "iteration {i}: metadata gain on {k}"
            );
            assert!(
                shown_us(u64::from(run.sensor.exposure_at(k))).contains(&(meta.exposure_us)),
                "iteration {i}: metadata exposure on {k}"
            );
            assert_eq!(
                run.sensor.brightness(k),
                exp * gain,
                "iteration {i}: brightness on {k}"
            );
        }
        let want_posts: Vec<(u64, u64)> = if ed == gd {
            vec![(step - u64::from(ed), step)]
        } else {
            let mut v = vec![(step - u64::from(ed), step), (step - u64::from(gd), step)];
            v.sort_unstable();
            v
        };
        let mut got = run.sensor.posts.clone();
        got.sort_unstable();
        assert_eq!(got, want_posts, "iteration {i}: post frames");
    }
}

/// A request made after its frame has passed is posted at once and lands later; the landing says so.
#[test]
fn a_late_request_lands_late_and_says_so() {
    for delay in 0..4u8 {
        let mode = mode(delay, delay, 2);
        let run = run(&mode, 21, &[update(Control::Exposure, 12_000, 20)], 30).unwrap();
        assert_eq!(
            run.landings,
            [(Control::Exposure, 20, 21 + u64::from(delay))],
            "delay {delay}"
        );
        assert_eq!(
            run.sensor.exposure_at(20 + u64::from(delay)),
            code_for_us(8_000) as u32
        );
        assert_eq!(
            run.sensor.exposure_at(21 + u64::from(delay)),
            code_for_us(12_000) as u32
        );
        assert!(
            shown_us(code_for_us(8_000)).contains(
                &(run
                    .controls
                    .metadata(21 + u64::from(delay) - 1, 0)
                    .exposure_us)
            ),
        );
        assert!(
            shown_us(code_for_us(12_000))
                .contains(&(run.controls.metadata(21 + u64::from(delay), 0).exposure_us)),
        );
    }
}

/// A frame rate lands on its frame length delay, and the metadata reports the rate the whole frame
/// length gives (the contract's rate for the whole-line frame, not the rate asked for).
#[test]
fn a_frame_rate_lands_on_the_frame_length_delay() {
    let mode = mode(2, 2, 2);
    let (lines_60, rate_60) =
        frame_length_for_fps_milli(LINE_TIME_PS, 0, 1, u32::MAX, 60_000).unwrap();
    let (lines_30, _) = frame_length_for_fps_milli(LINE_TIME_PS, 0, 1, u32::MAX, 30_000).unwrap();
    assert_eq!(rate_60, fps_milli_of(LINE_TIME_PS, 0, lines_60).unwrap());
    // Written in frame 8, shown from frame 10.
    let run = run(&mode, 8, &[update(Control::FrameRate, 30_000, 10)], 16).unwrap();
    assert_eq!(run.landings, [(Control::FrameRate, 10, 10)]);
    assert_eq!(run.sensor.frame_length, vec![(0, lines_60), (10, lines_30)]);
    assert_eq!(
        run.controls.metadata(9, 0).control(Control::FrameRate),
        ControlValue::Manual(rate_60)
    );
    assert_eq!(
        run.controls.metadata(10, 0).control(Control::FrameRate),
        ControlValue::Manual(30_000)
    );
}

/// Frames `0..=end` with the controls' frame starts skipped for `held_off` (the capture thread
/// held off the CPU while the sensor goes on), making `updates` at `request_at`.
fn run_held_off(
    mode: &lemnos_contract_camera_sensor::Mode,
    frame_posts: bool,
    request_at: u64,
    updates: &[styx_controls::Update],
    held_off: std::ops::RangeInclusive<u64>,
    end: u64,
) -> (Sensor, styx_native_controls::NativeControls) {
    let mut controls = styx_native_controls::NativeControls::new(mode, START).unwrap();
    let mut sensor = Sensor::new(mode);
    sensor.frame_posts = frame_posts;
    controls.prepare(&mut sensor).unwrap();
    for k in 0..=end {
        sensor.frame = k;
        if held_off.contains(&k) {
            continue;
        }
        controls.frame_start(&mut sensor, k).unwrap();
        if k == request_at {
            controls.request(&mut sensor, updates).unwrap();
        }
    }
    (sensor, controls)
}

/// Q14: a capture thread held off past a post frame. Posted in that frame, a value lands late (the
/// write is made when the thread runs again); posted for its frame (`post_values_for`) as soon as
/// it is asked for, the sensor writes it in time and it lands on its frame, for every delay and
/// every hold-off that covers the post frame.
#[test]
fn a_value_posted_for_its_frame_lands_on_it_however_late_the_capture_thread_runs() {
    let initial = code_for_us(8_000) as u32;
    let stepped = code_for_us(12_000) as u32;
    for delay in 1..4u8 {
        for hold in 1..5u64 {
            let mode = mode(delay, delay, 2);
            let step = 20;
            let post = step - u64::from(delay);
            let held_off = post..=post + hold - 1;
            let updates = [update(Control::Exposure, 12_000, step)];
            let (sensor, controls) = run_held_off(&mode, true, 10, &updates, held_off.clone(), 30);
            assert_eq!(
                sensor.exposure_at(step - 1),
                initial,
                "delay {delay} hold {hold}"
            );
            assert_eq!(
                sensor.exposure_at(step),
                stepped,
                "delay {delay} hold {hold}"
            );
            assert_eq!(
                sensor.posts,
                vec![(post, step)],
                "delay {delay} hold {hold}"
            );
            for k in step..=30 {
                assert!(
                    shown_us(u64::from(stepped)).contains(&controls.metadata(k, 0).exposure_us),
                    "delay {delay} hold {hold}: metadata on {k}"
                );
            }
            // The same run on a sensor without frame-addressed posts lands once the thread is back.
            let (sensor, _) = run_held_off(&mode, false, 10, &updates, held_off, 30);
            let late = post + hold + u64::from(delay);
            assert_eq!(
                sensor.exposure_at(late - 1),
                initial,
                "delay {delay} hold {hold}"
            );
            assert_eq!(
                sensor.exposure_at(late),
                stepped,
                "delay {delay} hold {hold}"
            );
        }
    }
}
