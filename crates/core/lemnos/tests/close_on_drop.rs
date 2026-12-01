//! A dropped `Frames` closes its stream on the daemon, so the same stream opens again.
//!
//! Before this, a dropped `Frames` left its stream open on `lemnosd`, and the next `open_frames`
//! of that stream waited on it. This runs the receiver's stream open, read and drop 20 times on the
//! simulated backend, then an explicit `close()`.

use lemnos_camera_sim::Sim;
use lemnos_contract_camera_receiver::{CameraReceiver, Packing};
use lemnos_contract_camera_sensor::CameraSensor;
use std::time::{Duration, Instant};
use styx_format::FourCc;
use styx_lemnos::{Client, Frames, find_chain, open_frames};

#[test]
fn a_dropped_frame_stream_reopens_twenty_times_and_close_returns_the_answer() {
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
    receiver.start().expect("receiver start");
    sensor.start().expect("sensor start");

    for round in 0..20 {
        let started = Instant::now();
        let mut frames: Frames = open_frames(
            &client,
            chain.receiver.index,
            "frames",
            FourCc::RGGB10P,
            layout.width,
            layout.height,
        )
        .unwrap_or_else(|e| panic!("round {round}: open_frames: {e}"));
        let mut seen = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !seen && Instant::now() < deadline {
            if let Some(lease) = frames.next(Duration::from_millis(200)).expect("next") {
                frames.release(lease);
                seen = true;
            }
        }
        assert!(seen, "round {round}: no frame");
        // Dropped, not closed: the drop must give the stream back.
        drop(frames);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "round {round} took {:?}",
            started.elapsed()
        );
    }

    // The explicit close returns the daemon's answer, and the stream opens again after it.
    let frames: Frames = open_frames(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::RGGB10P,
        layout.width,
        layout.height,
    )
    .expect("open after 20 drops");
    frames.close().expect("close");
    let again: Frames = open_frames(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::RGGB10P,
        layout.width,
        layout.height,
    )
    .expect("open after close");
    drop(again);

    drop(sensor);
    drop(receiver);
    drop(client);
}
