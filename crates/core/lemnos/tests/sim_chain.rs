//! The camera chain on Lemnos's camera simulation, through the real socket.
//!
//! `lemnos-camera-sim` runs `lemnosd` in this process over the reference board's sensor and
//! receiver (or its synthetic cameras). This crate finds the chain by tag and link through
//! `lemnos-client`, starts it with contract calls in the order the Lemnos contracts set, and reads
//! frames from the receiver's stream as `FrameLease`s.

use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Sim, VARY_LINES};
use lemnos_contract_camera_receiver::{CameraReceiver, Packing};
use lemnos_contract_camera_sensor::CameraSensor;
use styx_format::FourCc;
use styx_frame::copy_counters;
use styx_lemnos::{ChainError, Client, Frames, find_chain, open_frames};

#[test]
fn two_sensors_on_the_simulated_board_are_refused_by_tag() {
    let sim = Sim::builder()
        .synth(SynthSensor::default())
        .synth(SynthSensor::default())
        .start()
        .expect("two synthetic cameras");
    let client = Client::connect(sim.socket(), "styx-lemnos-test").expect("connect");
    let devices = client.list().expect("list");
    assert_eq!(find_chain(&devices), Err(ChainError::SensorCount(2)));
    drop(client);
}

#[test]
fn chain_found_by_tag_and_link_and_frames_arrive_with_no_copies() {
    let sim = Sim::builder().vary_bytes().start().expect("the simulation");
    let client = Client::connect(sim.socket(), "styx-lemnos-test").expect("connect");

    let devices = client.list().expect("list");
    let chain = find_chain(&devices).expect("chain by tag and link");
    assert_eq!(chain.sensor.name, "cam0-sensor");
    assert_eq!(chain.receiver.name, "cam0-receiver");
    // No PiSP blocks in this instance, so the receiver links nothing.
    assert!(chain.isps.is_empty(), "{:?}", chain.isps);

    // Sensor and receiver contract calls, in the order the Lemnos contracts set.
    let mut sensor = client
        .open::<dyn CameraSensor>(&chain.sensor.name)
        .expect("sensor contract");
    let mut receiver = client
        .open::<dyn CameraReceiver>(&chain.receiver.name)
        .expect("receiver contract");
    let mode = sensor.mode(0).expect("mode 0");
    sensor.select_mode(0).expect("select_mode");
    let layout = receiver
        .configure(mode.link, Packing::Packed)
        .expect("configure receiver");

    // The receiver's frame stream, opened through the client and mapped without copies.
    let mut frames: Frames = open_frames(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::RGGB10P,
        layout.width,
        layout.height,
    )
    .expect("open frame stream");
    assert_eq!(frames.buffers(), 8);

    receiver.start().expect("receiver start");
    sensor.start().expect("sensor start");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = 0usize;
    let mut last_id = None;
    while seen < 12 && Instant::now() < deadline {
        if let Some(lease) = frames.next(Duration::from_millis(200)).expect("next") {
            assert!(lease.timestamp_ns() > 0);
            // The id is the frame's sequence in the stream: each frame is the one before plus 1.
            if let Some(last) = last_id {
                assert_eq!(lease.id(), last + 1, "frame ids must count the stream");
            }
            last_id = Some(lease.id());
            let mapped = lease.read().expect("mapped for the CPU").plane(0).is_some();
            assert!(mapped);
            frames.release(lease);
            seen += 1;
        }
    }
    assert!(seen >= 12, "frames seen: {seen}");
    // Every frame delivered was one acquire of the pool: the probe-free sweep adds none.
    assert_eq!(
        frames.stats().acquired,
        seen,
        "pool acquires vs frames delivered"
    );

    for counter in copy_counters() {
        assert_eq!(counter.copies(), 0, "{} copied", counter.site());
    }
    drop(frames);
    drop(sensor);
    drop(receiver);
    drop(client);
}

#[test]
fn compressed_stream_leases_are_one_plane_of_each_frames_bytes() {
    let sim = Sim::builder().vary_bytes().start().expect("the simulation");
    let client = Client::connect(sim.socket(), "styx-lemnos-test").expect("connect");

    let devices = client.list().expect("list");
    let chain = find_chain(&devices).expect("chain by tag and link");
    let mut sensor = client
        .open::<dyn CameraSensor>(&chain.sensor.name)
        .expect("sensor contract");
    let mut receiver = client
        .open::<dyn CameraReceiver>(&chain.receiver.name)
        .expect("receiver contract");
    let mode = sensor.mode(0).expect("mode 0");
    sensor.select_mode(0).expect("select_mode");
    let layout = receiver
        .configure(mode.link, Packing::Packed)
        .expect("configure receiver");

    // A compressed code: each frame's lease is one plane, as long as that frame's bytes.
    let mut frames: Frames = open_frames(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::MJPG,
        layout.width,
        layout.height,
    )
    .expect("open compressed frame stream");

    receiver.start().expect("receiver start");
    sensor.start().expect("sensor start");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = 0usize;
    let mut lengths = std::collections::BTreeSet::new();
    while seen < 12 && Instant::now() < deadline {
        if let Some(lease) = frames.next(Duration::from_millis(200)).expect("next") {
            // The lease id is the frame's sequence: frame n carries `height - (n mod VARY_LINES)`
            // lines of the stride.
            let lines = u64::from(layout.height) - lease.id() % VARY_LINES;
            let expect = (lines * u64::from(layout.stride)) as usize;
            {
                let read = lease.read().expect("mapped for the CPU");
                let plane = read.plane(0).expect("one plane");
                assert_eq!(plane.data.len(), expect, "frame {} length", lease.id());
                assert!(read.plane(1).is_none(), "a compressed frame has one plane");
                lengths.insert(plane.data.len());
            }
            frames.release(lease);
            seen += 1;
        }
    }
    assert!(seen >= 12, "frames seen: {seen}");
    assert!(
        lengths.len() > 1,
        "frame lengths did not differ: {lengths:?}"
    );
    assert_eq!(
        frames.stats().acquired,
        seen,
        "pool acquires vs frames delivered"
    );
    assert_eq!(frames.oversize_drops(), 0);

    for counter in copy_counters() {
        assert_eq!(counter.copies(), 0, "{} copied", counter.site());
    }
    drop(frames);
    drop(sensor);
    drop(receiver);
    drop(client);
}
