//! Controls on a running camera: each delivered frame carries the metadata of its session's native
//! controls, and a value posted through the session lands on the frame it names.
//!
//! Runs on Lemnos's `lemnos-camera-sim` synthetic sensor through the real socket. The sensor's
//! delays are the mode's: exposure two frames, gain one.

use std::time::Duration;

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_contract_camera_receiver::BayerOrder;
use styx_controls::{Control, ControlValue, Update};
use styx_lemnos::Client;
use styx_native_run::{Error, Initial, Policy, Request, Session, State, SystemClock};

const START: Initial = Initial {
    exposure_us: 8_000,
    gain_milli: 1_000,
    frame_rate_milli: 60_000,
};

fn start() -> Sim {
    Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera")
}

fn request() -> Request {
    Request {
        width: 320,
        height: 40,
        fps_milli: 60_000,
        bit_depth: Some(10),
        format: None,
        bayer: Some(BayerOrder::Rggb),
    }
}

#[test]
fn a_value_posted_to_a_running_camera_lands_on_its_frame_and_each_frame_carries_its_metadata() {
    let sim = start();
    let client = Client::connect(sim.socket(), "styx-native-run-test").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    let camera = &found.cameras[0];
    let clock = SystemClock::default();
    let mut session =
        Session::new(&client, camera, request(), Policy::default(), &clock).with_controls(START);

    // Before the session streams there is no frame to land on.
    assert!(matches!(
        session.request_controls(&[]),
        Err(Error::NotStreaming)
    ));
    session.start().expect("start");
    assert_eq!(session.status().state, State::Streaming);

    // Exposure 8 ms until a step to 12 ms on frame TARGET. The step is posted during frame TARGET
    // minus the exposure delay (2), so it lands on TARGET. Frame ids come from the stream.
    const EXPOSURE_STEP_US: u32 = 12_000;
    let mut target = None;
    let mut seen = 0u64;
    let mut last_id = None;
    let mut stepped_on = None;
    while seen < 40 {
        let Some(lease) = session
            .next_frame(Duration::from_millis(500))
            .expect("next_frame")
        else {
            continue;
        };
        let id = lease.id();
        if let Some(last) = last_id {
            assert!(id > last, "frames arrive in order: {id} after {last}");
        }
        last_id = Some(id);
        if target.is_none() && id >= 5 {
            let want = id + 6;
            let landings = session
                .request_controls(&[Update {
                    control: Control::Exposure,
                    value: ControlValue::Manual(EXPOSURE_STEP_US),
                    frame: want,
                }])
                .expect("request accepted");
            let landing = landings.iter().next().expect("one landing");
            assert_eq!(landing.frame, want, "predicted to land on its frame");
            assert!(!landing.late());
            target = Some(want);
        }
        let meta = lease.meta();
        let exposure = meta.exposure_us;
        let want_exposure = match target {
            Some(t) if id >= t => EXPOSURE_STEP_US,
            _ => START.exposure_us,
        };
        assert_eq!(
            exposure, want_exposure,
            "frame {id}: exposure in its metadata"
        );
        assert_eq!(
            meta.analogue_gain_milli, START.gain_milli,
            "frame {id}: gain in its metadata"
        );
        assert_eq!(
            meta.control(Control::Exposure),
            ControlValue::Manual(want_exposure),
            "frame {id}: the exposure control in force"
        );
        if stepped_on.is_none() && exposure == EXPOSURE_STEP_US {
            stepped_on = Some(id);
        }
        drop(lease);
        seen += 1;
    }
    let t = target.expect("requested");
    assert!(
        stepped_on.is_some_and(|s| s >= t),
        "the step shows from the frame it named ({t}), got {stepped_on:?}"
    );
    session.stop().expect("stop");
    drop(session);
    drop(client);
    drop(sim);
}

#[test]
fn controls_must_be_configured() {
    let sim = start();
    let client = Client::connect(sim.socket(), "styx-native-run-test").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    let camera = &found.cameras[0];
    let clock = SystemClock::default();

    let mut none = Session::new(&client, camera, request(), Policy::default(), &clock);
    assert_eq!(none.start(), Err(Error::NoControls));
    assert_eq!(none.status().state, State::Stopped);
    drop(none);
    drop(client);
    drop(sim);
}

/// With the sensor's timing facts, each frame's time is its exposure's middle: the lease's time,
/// the metadata's `sensor_timestamp_ns` and its `Exposure` hop agree, `Sensor` keeps the
/// receiver's stamp, and the step between them is half the exposure in force plus the fixed
/// delay, so it follows an exposure change on the frame the change lands on. Without the facts the
/// frame's time is the receiver's stamp.
#[test]
fn with_the_sensor_s_timing_each_frame_s_time_is_its_exposure_s_middle() {
    use styx_controls::Hop;
    use styx_native_run::{ExposureTiming, Shutter};

    const DELAY_NS: u32 = 1_000;
    let timing = ExposureTiming {
        shutter: Shutter::Global,
        exposure_end_lines: 0,
        stamp_delay_ns: DELAY_NS,
    };
    let sim = start();
    let client = Client::connect(sim.socket(), "styx-native-run-test").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    let camera = &found.cameras[0];
    let clock = SystemClock::default();
    for with_timing in [true, false] {
        let mut session = Session::new(&client, camera, request(), Policy::default(), &clock)
            .with_controls(START)
            .with_exposure_timing(with_timing.then_some(timing));
        session.start().expect("start");
        const STEP_US: u32 = 12_000;
        let (mut seen, mut target, mut offsets) = (0, None, Vec::new());
        while seen < 30 {
            let Some(lease) = session
                .next_frame(Duration::from_millis(500))
                .expect("next_frame")
            else {
                continue;
            };
            let id = lease.id();
            if target.is_none() && id >= 5 {
                session
                    .request_controls(&[Update {
                        control: Control::Exposure,
                        value: ControlValue::Manual(STEP_US),
                        frame: id + 6,
                    }])
                    .expect("request accepted");
                target = Some(id + 6);
            }
            let meta = lease.meta();
            let stamp = meta
                .hops
                .get(Hop::Sensor)
                .expect("the receiver's own stamp");
            if with_timing {
                let middle = meta.hops.get(Hop::Exposure).expect("an exposure stamp");
                assert_eq!(lease.timestamp_ns(), middle, "frame {id}: the lease's time");
                assert_eq!(
                    meta.sensor_timestamp_ns, middle,
                    "frame {id}: the metadata's"
                );
                let offset = meta.exposure_offset_ns().expect("an offset");
                assert_eq!(i128::from(stamp) - i128::from(middle), i128::from(offset));
                // Half the exposure in force (its code, not the rounded microseconds: within
                // half a microsecond's half) and the fixed delay.
                let want = i64::from(meta.exposure_us) * 500 + i64::from(DELAY_NS);
                assert!(
                    (offset - want).abs() <= 500,
                    "frame {id}: offset {offset} ns for {} us exposed",
                    meta.exposure_us
                );
                offsets.push((id, meta.exposure_us, offset));
            } else {
                assert_eq!(meta.hops.get(Hop::Exposure), None, "frame {id}: no timing");
                assert_eq!(meta.exposure_offset_ns(), None);
                assert_eq!(
                    lease.timestamp_ns(),
                    stamp,
                    "frame {id}: the receiver's stamp"
                );
                assert_eq!(meta.sensor_timestamp_ns, stamp);
            }
            drop(lease);
            seen += 1;
        }
        if with_timing {
            let t = target.expect("requested");
            let before = offsets.iter().filter(|o| o.0 < t).map(|o| o.2).max();
            let after = offsets.iter().filter(|o| o.1 == STEP_US).map(|o| o.2).min();
            let (before, after) = (before.expect("frames before"), after.expect("frames after"));
            // 8 ms to 12 ms of exposure moves the middle 2 ms further back.
            assert!(
                (after - before - 2_000_000).abs() <= 1_000,
                "the step follows the exposure: {offsets:?}"
            );
        }
        session.stop().expect("stop");
    }
    drop(client);
    drop(sim);
}

/// A phase target brings the frames onto its grid and holds them there: started half a period off,
/// the session lengthens or shortens single frames by whole lines until each frame's time (its
/// exposure's middle) is within a few lines of the grid, and the status says locked. The simulated
/// sensor paces its frames by the frame length its registers hold, as the chip does.
#[test]
fn a_phase_target_brings_the_frames_onto_its_grid_and_holds_them() {
    use styx_native_run::{ExposureTiming, PhaseState, PhaseTarget, Shutter};

    let sim = start();
    let client = Client::connect(sim.socket(), "styx-native-run-test").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    let camera = &found.cameras[0];
    let clock = SystemClock::default();
    let mut session = Session::new(&client, camera, request(), Policy::default(), &clock)
        .with_controls(START)
        .with_exposure_timing(Some(ExposureTiming {
            shutter: Shutter::Global,
            exposure_end_lines: 0,
            stamp_delay_ns: 0,
        }));
    session.start().expect("start");
    let next = |session: &mut Session<'_, &SystemClock>| loop {
        if let Some(lease) = session
            .next_frame(Duration::from_millis(500))
            .expect("next_frame")
        {
            return lease.timestamp_ns();
        }
    };
    // The camera's own period, from its frames (the exposure stays as started).
    for _ in 0..5 {
        next(&mut session);
    }
    let first = next(&mut session);
    let mut last = first;
    for _ in 0..10 {
        last = next(&mut session);
    }
    let period = (last - first) / 10;
    // Half a period off: the worst start.
    let target = PhaseTarget::monotonic(last + period / 2, period);
    session.set_phase_target(Some(target));
    let error_of = |time: u64| -> i64 {
        let p = i128::from(period);
        let mut e = (i128::from(time) - i128::from(target.reference_ns)).rem_euclid(p);
        if e >= p - p / 2 {
            e -= p;
        }
        i64::try_from(e).expect("fits")
    };
    let start_error = error_of(next(&mut session));
    assert!(
        start_error.unsigned_abs() > period / 4,
        "starts far off: {start_error} ns of {period}"
    );
    let mut errors = Vec::new();
    for _ in 0..400 {
        errors.push(error_of(next(&mut session)));
    }
    let settled = &errors[errors.len() - 60..];
    assert!(
        settled.iter().all(|e| e.abs() <= 40_000),
        "held on the grid (within 40 us): {settled:?}"
    );
    let status = session.phase_status();
    assert_eq!(status.state, PhaseState::Locked, "{status:?}");
    assert!(status.nudges > 0, "{status:?}");
    println!(
        "phase: period {period} ns, start error {start_error} ns, settled max {} ns, {} steps, {} lines",
        settled.iter().map(|e| e.abs()).max().unwrap_or(0),
        status.nudges,
        status.lines_moved
    );
    // A grid 100 ppm slower than the camera (two boards' crystals): held by steps of a line or
    // so, as the frames drift off it.
    let slow = PhaseTarget::monotonic(target.reference_ns, period + period / 10_000);
    session.set_phase_target(Some(slow));
    let drift_error = |time: u64| -> i64 {
        let p = i128::from(slow.period_ns);
        let mut e = (i128::from(time) - i128::from(slow.reference_ns)).rem_euclid(p);
        if e >= p - p / 2 {
            e -= p;
        }
        i64::try_from(e).expect("fits")
    };
    let mut drifting = Vec::new();
    for _ in 0..300 {
        drifting.push(drift_error(next(&mut session)));
    }
    let held = &drifting[drifting.len() - 120..];
    assert!(
        held.iter().all(|e| e.abs() <= 40_000),
        "held on a grid 100 ppm off (within 40 us): {held:?}"
    );
    println!(
        "phase: 100 ppm grid, held max {} ns, {} steps",
        held.iter().map(|e| e.abs()).max().unwrap_or(0),
        session.phase_status().nudges
    );
    // A grid in shared time (the wall clock time sync keeps the same on every board): exposure
    // middles at whole periods of it, whatever this board's monotonic clock reads.
    let shared = PhaseTarget::shared(period);
    session.set_phase_target(Some(shared));
    let wall_less_monotonic = || -> i64 {
        let before = styx_lemnos::monotonic_ns();
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after 1970")
            .as_nanos() as i64;
        wall - (before / 2 + styx_lemnos::monotonic_ns() / 2) as i64
    };
    let shared_error = |time: u64| -> i64 {
        let p = i128::from(period);
        let mut e = (i128::from(time) + i128::from(wall_less_monotonic())).rem_euclid(p);
        if e >= p - p / 2 {
            e -= p;
        }
        i64::try_from(e).expect("fits")
    };
    let mut on_shared = Vec::new();
    for _ in 0..400 {
        on_shared.push(shared_error(next(&mut session)));
    }
    let held = &on_shared[on_shared.len() - 60..];
    assert!(
        held.iter().all(|e| e.abs() <= 40_000),
        "held on the shared grid (within 40 us): {held:?}"
    );
    println!(
        "phase: shared grid, start error {} ns, held max {} ns",
        on_shared[0],
        held.iter().map(|e| e.abs()).max().unwrap_or(0)
    );
    // Off: no more steps.
    session.set_phase_target(None);
    for _ in 0..10 {
        next(&mut session);
    }
    let status = session.phase_status();
    assert_eq!(
        (status.state, status.nudges),
        (PhaseState::Off, 0),
        "{status:?}"
    );
    session.stop().expect("stop");
    drop(session);
    drop(client);
    drop(sim);
}
