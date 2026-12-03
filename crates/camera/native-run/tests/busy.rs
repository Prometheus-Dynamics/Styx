//! A real register-model sensor that settles asynchronously after start/stop (returning
//! `Status::BUSY` while waiting out its 5 ms software reset) must not fault `Session::start`,
//! `set_test_pattern`, `request_controls`, or a mode switch under `AutoOff::AfterFailures(1)`.

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use lemnos_camera_sim::{Memory, Pace, Sim};
use styx_controls::{Control, ControlValue, Update};
use styx_lemnos::Client;
use styx_native_run::{AutoOff, Initial, Policy, Request, Session, State, SystemClock};

const START: Initial = Initial {
    exposure_us: 8_000,
    gain_milli: 1_000,
    frame_rate_milli: 60_000,
};

fn mode_request(width: u32, height: u32, fps_milli: u32) -> Request {
    Request {
        width,
        height,
        fps_milli,
        bit_depth: Some(10),
        format: None,
        bayer: None,
    }
}

#[test]
fn settling_sensor_busy_windows_do_not_fault_controls_or_mode_switches() {
    // No `.synth(...)`: runs the real register-model sensor driver with its real 5 ms software
    // reset settle window (`Status::BUSY`) over the simulated I2C bus.
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .start()
        .expect("start register-model simulation");
    let client = Client::connect(sim.socket(), "styx-native-run-busy").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    let camera = &found.cameras[0];
    let clock = SystemClock::default();

    // Same AutoOff(1) policy styx-service uses so any unhandled BUSY would immediately abort start.
    let policy = Policy {
        auto_off: AutoOff::AfterFailures(NonZeroU32::MIN),
        frame_timeout: Duration::from_millis(500),
        ..Policy::default()
    };

    let mut session = Session::new(
        &client,
        camera,
        mode_request(1280, 800, 60_000),
        policy,
        &clock,
    )
    .with_controls(START);
    session
        .start()
        .expect("initial start succeeds through sensor reset settle");
    assert_eq!(session.status().state, State::Streaming);
    assert_eq!(session.status().total_failures, 0);
    let initial_mode = session.status().mode;

    // Immediately after start(), set_test_pattern must wait out any settle BUSY and succeed.
    session
        .set_test_pattern(1)
        .expect("set_test_pattern retries through reset settle");
    assert_eq!(session.test_pattern(), 1);

    // Wait for a frame so controls have a live frame id, then post an exposure update.
    let deadline = Instant::now() + Duration::from_secs(5);
    let first_id = loop {
        assert!(Instant::now() < deadline, "timed out waiting for frame 0");
        if let Some(lease) = session
            .next_frame(Duration::from_millis(100))
            .expect("next_frame")
        {
            break lease.id();
        }
    };
    const WANT_EXPOSURE_US: u32 = 12_000;
    session
        .request_controls(&[Update {
            control: Control::Exposure,
            value: ControlValue::Manual(WANT_EXPOSURE_US),
            frame: first_id,
        }])
        .expect("request_controls");

    let mut landed = false;
    while Instant::now() < deadline {
        if let Some(lease) = session
            .next_frame(Duration::from_millis(100))
            .expect("next_frame after request")
            && lease.meta().exposure_us.abs_diff(WANT_EXPOSURE_US) <= 50
        {
            landed = true;
            break;
        }
    }
    assert!(landed, "exposure update landed cleanly");

    // Mode switch: stop() arms the sensor's settle window; immediately starting a new session on
    // 640x400 under AutoOff(1) must retry through BUSY and stream without faulting.
    session.stop().expect("stop");
    drop(session);

    let mut switched = Session::new(
        &client,
        camera,
        mode_request(640, 400, 60_000),
        policy,
        &clock,
    )
    .with_controls(START);
    switched
        .start()
        .expect("mode switch retries through BUSY settle without faulting");
    assert_eq!(switched.status().state, State::Streaming);
    assert_eq!(switched.status().total_failures, 0);
    assert_ne!(switched.status().mode, initial_mode);

    let mut got_frame = false;
    while Instant::now() < deadline {
        if switched
            .next_frame(Duration::from_millis(100))
            .expect("next_frame after switch")
            .is_some()
        {
            got_frame = true;
            break;
        }
    }
    assert!(got_frame, "frames flow after mode switch");
    switched.stop().expect("final stop");
    drop(switched);
    drop(client);
    drop(sim);
}
