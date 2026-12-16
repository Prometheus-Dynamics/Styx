//! A native session on Lemnos's simulated camera. The session runs the chain through the socket
//! (sensor, receiver, frame stream) as the service does; faults are injected through
//! `lemnos-camera-sim`.

use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, SensorFault, Sim};
use lemnos_contract_camera_receiver::BayerOrder;
use styx_controls::{Control, ControlValue, Update};
use styx_lemnos::{Carried, Client};
use styx_native_run::{Clock, Event, Initial, Policy, Request, Session, SystemClock};

use crate::stepped;

/// The sensor's reason for its failure: the device's own text, as the status shows it.
const REASON: &str = "bus error while streaming: restarting the sensor";
const WAIT: Duration = Duration::from_secs(10);

const CONTROLS: Initial = Initial {
    exposure_us: 8_000,
    gain_milli: 1_000,
    frame_rate_milli: 60_000,
};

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

/// Polls the session until `done` accepts an event, with a deadline. Returns that event and the
/// ids of the frames met before it.
fn until<C: Clock>(
    session: &mut Session<'_, C>,
    what: &str,
    mut done: impl FnMut(&Event) -> bool,
) -> (Event, Vec<u64>) {
    let deadline = Instant::now() + WAIT;
    let mut ids = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "{what}");
        let event = session
            .next_event(Duration::from_millis(20))
            .expect("next_event");
        if let Event::Frame(lease) = &event {
            ids.push(lease.id());
            // The receiver's frames are the sensor's samples: linear light.
            assert_eq!(
                lease.format().transfer,
                styx_format::Transfer::Linear,
                "a raw frame's transfer"
            );
        }
        if done(&event) {
            return (event, ids);
        }
    }
}

/// Reads `count` frames and returns the last one's id. Every frame's id goes on from the last.
fn frames<C: Clock>(session: &mut Session<'_, C>, count: u32) -> u64 {
    let mut last = None;
    let mut seen = 0;
    while seen < count {
        let (_, ids) = until(session, "frames", |e| matches!(e, Event::Frame(_)));
        for id in ids {
            if let Some(prev) = last {
                assert!(id > prev, "frame {id} after {prev}");
            }
            last = Some(id);
            seen += 1;
        }
    }
    last.expect("a frame")
}

fn start_sim() -> Sim {
    Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera")
}

/// The simulated camera's daemon, the client to it, and its camera, found as a session takes it.
fn camera(sim: &Sim) -> (Client, styx_native::Camera) {
    let client = Client::connect(sim.socket(), "session-sim").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    assert!(found.refused.is_empty(), "refused: {:?}", found.refused);
    let camera = found.cameras.into_iter().next().expect("a camera");
    (client, camera)
}

#[test]
fn a_transient_failure_is_one_stall_then_a_kept_return_and_the_sequence_goes_on() {
    let sim = start_sim();
    let (client, camera) = camera(&sim);
    let clock = SystemClock::default();
    let mut session = Session::new(&client, &camera, request(), Policy::default(), &clock)
        .with_controls(CONTROLS);
    session.start().expect("start");
    let mut last = frames(&mut session, 3);

    // The sensor fails: the stream stays attached and one stall is reported, with its time and the
    // device's reason. Frames stop while it lasts.
    sim.sensor_fault(SensorFault::Failed(REASON));
    let (event, ids) = until(&mut session, "the stall", |e| {
        matches!(e, Event::Stalled { .. })
    });
    if let Some(&id) = ids.last() {
        last = id;
    }
    match event {
        Event::Stalled { since_ns, text } => {
            assert!(since_ns > 0, "the failure has a time");
            assert!(
                text.starts_with("camera failed, retrying since ") && text.ends_with(REASON),
                "{text}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(
        session
            .status()
            .stall
            .as_deref()
            .is_some_and(|s| s.ends_with(REASON)),
        "{:?}",
        session.status().stall
    );
    for _ in 0..3 {
        let event = session.next_event(Duration::from_millis(30)).expect("wait");
        assert!(matches!(event, Event::Idle), "{event:?}");
    }

    // The reader's skips from here on are the only gap the sequence can show: none is made in the
    // stall, which numbers no frame.
    let skipped_at_stall = session.skipped();

    // The sensor is back: the same stream resumes, Kept. In real time the receiver's 1 ms tick
    // can emit a frame once the fault clears before the sensor's watch tick records Resumed; any
    // such frame is still counted as the first frame after the stall.
    sim.clear_sensor_fault();
    let (event, ids) = until(&mut session, "the return", |e| {
        matches!(e, Event::Resumed(_))
    });
    assert!(matches!(event, Event::Resumed(Carried::Kept)), "{event:?}");
    assert_eq!(session.status().stall, None);

    // The sequence goes on: the first frame after the return is the next number, plus any frames
    // the reader was too late for (which the session counts).
    let next = ids
        .first()
        .copied()
        .unwrap_or_else(|| frames(&mut session, 1));
    let late = session.skipped() - skipped_at_stall;
    assert_eq!(next, last + 1 + late, "a stall numbers no frame");
    // No restart was counted: the same session streams on.
    assert_eq!(session.status().starts, 1);
    assert_eq!(session.status().total_failures, 0);
    frames(&mut session, 3);
}

#[test]
fn a_device_bound_again_resumes_on_the_same_mode_with_the_asked_controls() {
    let sim = start_sim();
    let (client, camera) = camera(&sim);
    let clock = SystemClock::default();
    let mut session = Session::new(&client, &camera, request(), Policy::default(), &clock)
        .with_controls(CONTROLS);
    session.start().expect("start");
    let last = frames(&mut session, 3);
    let mode = session.status().mode;

    // Asked for, from a few frames on: exposure, gain and frame rate.
    let at = last + 4;
    session
        .request_controls(&[
            Update {
                control: Control::Exposure,
                value: ControlValue::Manual(4_000),
                frame: at,
            },
            Update {
                control: Control::Gain,
                value: ControlValue::Manual(2_000),
                frame: at,
            },
            Update {
                control: Control::FrameRate,
                value: ControlValue::Manual(50_000),
                frame: at,
            },
        ])
        .expect("controls");
    frames(&mut session, 6);
    let written = sim.synth_written("cam0").expect("synth written");
    let exposure = written[0].expect("exposure written");
    let gain = written[1].expect("gain written");

    // The device is dead, then bound again: the session stalls, then the freshly bound sensor
    // driver resumes from its resume record (`Carried::Kept`), keeping the same mode and controls.
    sim.sensor_fault(SensorFault::Gone("the sensor's handle is dead"));
    let (event, _) = until(&mut session, "the stall", |e| {
        matches!(e, Event::Stalled { .. })
    });
    assert!(matches!(event, Event::Stalled { .. }), "{event:?}");
    sim.clear_sensor_fault();
    let (event, _) = until(&mut session, "the return", |e| {
        matches!(e, Event::Resumed(_))
    });
    assert!(matches!(event, Event::Resumed(Carried::Kept)), "{event:?}");

    assert_eq!(session.status().mode, mode, "the same mode");
    assert_eq!(session.status().starts, 1, "no reopen: the same stream");
    let after_written = sim.synth_written("cam0").expect("synth written after");
    assert_eq!(after_written[0], Some(exposure));
    assert_eq!(after_written[1], Some(gain));
    frames(&mut session, 4);
    assert_eq!(session.status().stall, None);
}

/// End-to-end check on Lemnos's real `ov9282` (monochrome) and `ov4688` (4MP BGGR10) sensor
/// drivers over `lemnos-camera-sim`: `styx_native_run::Session` discovers each sensor, selects
/// the right format (`Y10P` for mono, `pBAA` for BGGR10), starts the chain, and delivers frames.
#[test]
fn ov9282_monochrome_and_ov4688_bggr10_stream_through_native_session() {
    use styx_format::FourCc;

    let cases: &[(&str, u32, u32, u32, BayerOrder, FourCc)] = &[
        ("ov9282", 1280, 800, 60_000, BayerOrder::Mono, FourCc::Y10P),
        (
            "ov4688",
            2688,
            1520,
            30_000,
            BayerOrder::Bggr,
            FourCc::BGGR10P,
        ),
    ];

    for &(driver, width, height, fps_milli, bayer, want_fourcc) in cases {
        let sim = stepped::builder()
            .sensor_driver(driver)
            .start()
            .unwrap_or_else(|e| panic!("start {driver} sim: {e}"));
        let (client, cam) = camera(&sim);

        let req = Request {
            width,
            height,
            fps_milli,
            bit_depth: Some(10),
            format: None,
            bayer: Some(bayer),
        };
        let clock = SystemClock::default();
        let mut session = Session::new(&client, &cam, req, Policy::default(), &clock)
            .with_controls(Initial {
                exposure_us: 8_000,
                gain_milli: 1_000,
                frame_rate_milli: stepped::FRAME_RATE_MILLI,
            });
        session
            .start()
            .unwrap_or_else(|e| panic!("start {driver} session: {e}"));
        let sel = session.selection().expect("selection in force");
        assert_eq!(sel.format, want_fourcc, "{driver}: selected format");
        assert_eq!(sel.bit_depth, 10, "{driver}: selected bit depth");
        let ids = [(); 3].map(|()| stepped::next_frame(&sim, &client, &mut session).id());
        assert!(ids.is_sorted_by(|a, b| a < b), "{driver}: frames {ids:?}");
        session.stop().expect("stop session");
        drop(session);
        drop(client);
        drop(sim);
    }
}
