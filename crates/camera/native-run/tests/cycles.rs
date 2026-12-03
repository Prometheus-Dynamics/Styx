//! Start and stop 100 times on Lemnos's simulated backend.
//!
//! `lemnos-camera-sim` runs `lemnosd` in this process with a synthetic sensor and receiver. Each
//! cycle goes through the real socket: it selects the mode, configures the receiver with the
//! mode's link, starts receiver then sensor, drops the mode's first frames, streams, and stops
//! receiver then sensor, checked against `sim.camera/1`'s call log.

use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_contract_camera_receiver::BayerOrder;
use lemnos_contract_sim_camera::{SimCamera as SimControl, read_log};
use styx_lemnos::Client;
use styx_native_run::{Initial, Policy, Request, Session, State, SystemClock};

/// The sensor's initial values: exposure 8 ms, gain 1.0x, 60 fps.
const CONTROLS: Initial = Initial {
    exposure_us: 8_000,
    gain_milli: 1_000,
    frame_rate_milli: 60_000,
};

fn take_lifecycle_log(control: &mut dyn SimControl) -> Vec<(String, String)> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        let n = control.take_log(&mut buf).expect("take_log");
        if n == 0 {
            break;
        }
        for rec in read_log(&buf[..n]) {
            let rec = rec.expect("log record");
            if matches!(
                rec.method,
                "select_mode" | "configure" | "set_controls" | "start" | "stop"
            ) {
                out.push((rec.device.to_string(), rec.method.to_string()));
            }
        }
    }
    out
}

#[test]
fn start_and_stop_100_times_on_the_simulated_backend() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    let client = Client::connect(sim.socket(), "styx-native-run-test").expect("connect");
    let mut control = client
        .open::<dyn SimControl>("sim-control")
        .expect("sim-control");
    let found = styx_native::discover(&client).expect("discover");
    assert!(found.refused.is_empty(), "refused: {:?}", found.refused);
    assert_eq!(found.cameras.len(), 1);
    let camera = &found.cameras[0];

    let request = Request {
        width: 320,
        height: 40,
        fps_milli: 60_000,
        bit_depth: Some(10),
        format: None,
        bayer: Some(BayerOrder::Rggb),
    };
    let clock = SystemClock::default();
    let mut session =
        Session::new(&client, camera, request, Policy::default(), &clock).with_controls(CONTROLS);
    let order: Vec<(String, String)> = [
        ("cam0-sensor", "select_mode"),
        ("cam0-receiver", "configure"),
        ("cam0-sensor", "set_controls"),
        ("cam0-receiver", "start"),
        ("cam0-sensor", "start"),
        ("cam0-receiver", "stop"),
        ("cam0-sensor", "stop"),
    ]
    .into_iter()
    .map(|(d, m)| (d.to_string(), m.to_string()))
    .collect();
    let _ = take_lifecycle_log(&mut control);

    for cycle in 0..100 {
        session
            .start()
            .unwrap_or_else(|e| panic!("cycle {cycle}: start: {e}"));
        assert_eq!(session.status().state, State::Streaming, "cycle {cycle}");
        assert_eq!(session.status().mode, Some(3), "cycle {cycle}");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = 0;
        while seen < 4 {
            assert!(
                Instant::now() < deadline,
                "cycle {cycle}: frames stopped at {seen}"
            );
            if let Some(lease) = session
                .next_frame(Duration::from_millis(200))
                .expect("next_frame")
            {
                assert!(lease.timestamp_ns() > 0);
                seen += 1;
            }
        }

        session.stop().expect("stop");
        assert_eq!(session.status().state, State::Stopped, "cycle {cycle}");
        assert_eq!(
            take_lifecycle_log(&mut control),
            order,
            "cycle {cycle}: call order"
        );
    }

    let status = session.status();
    assert_eq!(status.starts, 100);
    assert_eq!(status.total_failures, 0);
    for counter in styx_frame::copy_counters() {
        assert_eq!(counter.copies(), 0, "{} copied", counter.site());
    }
    drop(session);
    drop(control);
    drop(client);
    drop(sim);
}
