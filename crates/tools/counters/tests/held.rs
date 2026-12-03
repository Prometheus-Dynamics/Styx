//! The simulated camera's counters, read as a consumer that keeps up: frames delivered are counted
//! exactly, no identity is skipped, and the achieved rate is the sensor's frame length over its
//! line time, within one line step.

use std::time::Duration;

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_contract_camera_receiver::{CameraReceiver, Packing};
use lemnos_contract_camera_sensor::CameraSensor;
use lemnos_contract_sim_camera::SimCamera as SimControl;
use styx_counters::{CameraCounters, DropReason, achieved_fps_milli, now_ns};
use styx_format::FourCc;
use styx_lemnos::{Client, find_chain, open_frames};

const FRAMES: u64 = 120;

#[test]
fn frames_are_counted_exactly_and_the_rate_is_the_sensors() {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    let client = Client::connect(sim.socket(), "styx-counters-test").expect("connect");
    let chain = find_chain(&client.list().expect("list")).expect("chain");
    let mut sensor = client
        .open::<dyn CameraSensor>(&chain.sensor.name)
        .expect("sensor");
    let mut receiver = client
        .open::<dyn CameraReceiver>(&chain.receiver.name)
        .expect("receiver");
    let mut control = client
        .open::<dyn SimControl>("sim-control")
        .expect("sim-control");

    // Mode 1: 640 x 40 at 60 fps.
    let mode = sensor.mode(1).expect("mode 1");
    sensor.select_mode(1).expect("select mode 1");
    let layout = receiver
        .configure(mode.link, Packing::Packed)
        .expect("configure receiver");
    let mut frames = open_frames::<()>(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::RGGB10P,
        layout.width,
        layout.height,
    )
    .expect("open frames");
    receiver.start().expect("receiver start");
    sensor.start().expect("sensor start");

    let counters = CameraCounters::new();
    let mut ids = Vec::new();
    for expected in 0..FRAMES {
        let granted = control.grant(0).expect("grant frame");
        assert_eq!(granted, expected);
        let lease = frames
            .next(Duration::from_secs(5))
            .expect("the simulated camera delivers")
            .expect("a frame");
        counters.record_frame(lease.id(), lease.timestamp_ns(), now_ns());
        ids.push((lease.id(), lease.timestamp_ns()));
        frames.release(lease);
    }

    let delivered = ids.len() as u64;
    assert_eq!(
        counters.frames(),
        delivered,
        "frames counted exactly as delivered"
    );
    assert_eq!(
        counters.drops(DropReason::Unattributed),
        0,
        "no identity was skipped"
    );
    let (first_id, first_ns) = ids[0];
    let (last_id, last_ns) = *ids.last().expect("frames");
    assert_eq!(last_id - first_id + 1, delivered, "consecutive identities");

    let line_time_ns = u64::from(mode.line_time_ps) / 1_000;
    let expected_interval_ns = u64::from(mode.frame_length_min) * line_time_ns;
    let fps = achieved_fps_milli(first_id, first_ns, last_id, last_ns);
    let achieved_interval_ns = 1_000_000_000_000_u64 / u64::from(fps);
    let difference = achieved_interval_ns.abs_diff(expected_interval_ns);
    assert!(
        difference <= line_time_ns,
        "achieved {achieved_interval_ns} ns per frame, sensor {expected_interval_ns} ns: {difference} ns apart"
    );
    println!(
        "delivered {delivered}, achieved {fps} milli-fps, interval {achieved_interval_ns} ns, sensor {expected_interval_ns} ns (difference {difference} ns, one line is {line_time_ns} ns)"
    );

    let _ = sensor.stop();
    let _ = receiver.stop();
    drop(frames);
    drop((sensor, receiver, control, client));
    drop(sim);
}
