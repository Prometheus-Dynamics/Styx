//! The two stream ends a session cannot cause itself, provoked on Lemnos's simulated backend: a
//! receiver the host turns off for good ends the stream as device-failed, and a receiver that
//! ends its consumer for breaking the rules ends it as a consumer fault. Each comes back from the
//! session as `Error::StreamEnded` with its kind, its words, and the session stopped.

use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim, SimBuilder};
use lemnos_contract_camera_receiver::BayerOrder;
use styx_lemnos::{Client, StreamEnd};
use styx_native_run::{Error, Event, Initial, Policy, Request, Session, State, SystemClock};

const CONTROLS: Initial = Initial {
    exposure_us: 8_000,
    gain_milli: 1_000,
    frame_rate_milli: 60_000,
};

const REQUEST: Request = Request {
    width: 320,
    height: 40,
    fps_milli: 60_000,
    bit_depth: Some(10),
    format: None,
    bayer: Some(BayerOrder::Rggb),
};

/// Runs a session on `builder` until it streams, sets the fault with `provoke`, and returns the
/// session's error and status once its stream has ended.
fn ended_by(name: &str, builder: SimBuilder, provoke: impl FnOnce(&Sim)) -> (Error, State, String) {
    let sim = builder
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    let client = Client::connect(sim.socket(), "styx-native-run-test").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    let camera = &found.cameras[0];
    let clock = SystemClock::default();
    let policy = Policy {
        frame_timeout: Duration::from_millis(500),
        ..Policy::default()
    };
    let mut session =
        Session::new(&client, camera, REQUEST, policy, &clock).with_controls(CONTROLS);
    session.start().expect("start");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut frames = 0;
    while frames < 4 {
        assert!(
            Instant::now() < deadline,
            "{name}: no frames before the fault"
        );
        if let Event::Frame(_) = session
            .next_event(Duration::from_millis(50))
            .expect("next_event before the fault")
        {
            frames += 1;
        }
    }

    provoke(&sim);
    let deadline = Instant::now() + Duration::from_secs(10);
    let error = loop {
        assert!(Instant::now() < deadline, "{name}: the stream did not end");
        match session.next_event(Duration::from_millis(50)) {
            Ok(_) => {}
            Err(error) => break error,
        }
    };
    let status = session.status().clone();
    drop(session);
    drop(client);
    drop(sim);
    (error, status.state, status.last_error.unwrap_or_default())
}

#[test]
fn a_receiver_turned_off_ends_as_device_failed_and_a_faulted_consumer_as_consumer_fault() {
    // 1. The receiver is gone and its board entry allows one attempt: the host turns it off for good
    //    and ends its stream, device failed.
    let (error, state, last) = ended_by("off", Sim::builder().auto_off_after(1), |sim| {
        sim.receiver_gone("the receiver is gone");
    });
    match error {
        Error::StreamEnded { end, text } => {
            assert_eq!(end, StreamEnd::DeviceFailed);
            assert!(text.contains("the device producing it failed"), "{text}");
        }
        other => panic!("device failed: expected StreamEnded, got {other:?}"),
    }
    assert_eq!(state, State::Stopped);
    assert!(last.contains("the device producing it failed"), "{last}");

    // 2. The receiver ends its consumer for breaking the rules: a consumer fault, which says the
    //    reader (Styx) is at fault, not the camera.
    let (error, state, last) = ended_by("fault", Sim::builder(), |sim| {
        sim.fault_consumer();
    });
    match error {
        Error::StreamEnded { end, text } => {
            assert_eq!(end, StreamEnd::ConsumerFault);
            assert!(text.contains("this reader broke the rules"), "{text}");
        }
        other => panic!("consumer fault: expected StreamEnded, got {other:?}"),
    }
    assert_eq!(state, State::Stopped);
    assert!(last.contains("this reader broke the rules"), "{last}");
}
