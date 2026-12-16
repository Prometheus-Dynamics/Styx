//! Frames handed out at their starts (`Frames::with_starts`), on the simulated receiver that
//! announces each frame half an interval before it publishes it and abandons every fourth.

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_contract_camera_receiver::{CameraReceiver, Packing};
use lemnos_contract_camera_sensor::CameraSensor;
use styx_format::FourCc;
use styx_frame::{FrameLease, ProgressState, copy_counters};
use styx_lemnos::{Client, Error, Event, Frames, find_chain, open_frames};

#[test]
fn a_frame_is_handed_out_at_its_start_and_ends_complete_or_failed() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().starts(4))
        .start()
        .expect("start simulated camera");
    let client = Client::connect(sim.socket(), "styx-lemnos-test").expect("connect");
    let chain = find_chain(&client.list().expect("list")).expect("chain");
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
    let mut frames: Frames = open_frames(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::RGGB10P,
        layout.width,
        layout.height,
    )
    .expect("open frame stream")
    .with_starts();
    assert!(frames.starts_on(), "the stream says when frames begin");
    receiver.start().expect("receiver start");
    sensor.start().expect("sensor start");

    // A downstream consumer holds each started lease and waits on its progress without polling,
    // dropping it as soon as it completes or fails (so an abandoned frame's buffer is freed as
    // soon as the receiver abandons it and reuses it).
    let (start_tx, start_rx) = mpsc::channel::<FrameLease>();
    let (done_tx, done_rx) = mpsc::channel::<(u64, usize, ProgressState)>();
    let height = layout.height;
    let watcher = thread::spawn(move || {
        while let Ok(lease) = start_rx.recv() {
            let id = lease.id();
            let buf = lease.buffer_index();
            let p = lease.progress().expect("progress");
            let _ = p.wait_complete(Duration::from_secs(5));
            let state = p.state();
            if state == ProgressState::Complete {
                assert_eq!(p.rows(), height);
            }
            drop(lease);
            let _ = done_tx.send((id, buf, state));
        }
    });

    // Long waits: a reader blocked for its next frame is woken at the frame's start (Lemnos
    // `FrameStream::next_or_start`), so every frame is told at its start, before it comes.
    let mut started: BTreeMap<u64, usize> = BTreeMap::new();
    let mut ended: Vec<(u64, ProgressState)> = Vec::new();
    let mut started_and_completed = 0usize;
    let mut not_told_at_start = 0u64;
    // The buffers of the abandoned starts handed out, and the frames dropped because one of their
    // leases was still out when the receiver reused the buffer (`Error::Held`). The sim's receiver
    // runs on its own clock and takes an abandoned buffer back at once: when the watcher is off
    // CPU past the next frame on that buffer, that frame is dropped and counted. A started frame
    // that completes is never reused while its lease is out, so only an abandoned one may do it.
    let mut abandoned_buffers: Vec<usize> = Vec::new();
    let mut held: Vec<u32> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while (started_and_completed < 12
        || ended
            .iter()
            .filter(|e| e.1 == ProgressState::Failed)
            .count()
            < 2)
        && Instant::now() < deadline
    {
        match frames.next_event(Duration::from_millis(500)) {
            Err(Error::Held(buffer)) => held.push(buffer),
            Err(e) => panic!("event: {e:?}"),
            Ok(Event::Started(lease)) => {
                let p = lease.progress().expect("a started frame has progress");
                assert_eq!(p.state(), ProgressState::Running, "frame {}", lease.id());
                assert!(p.rows() < layout.height, "a running frame is never whole");
                assert!(
                    started.insert(lease.id(), lease.buffer_index()).is_none(),
                    "one start per frame"
                );
                if lease.id() % 4 == 3 {
                    abandoned_buffers.push(lease.buffer_index());
                }
                start_tx.send(lease).expect("watcher alive");
            }
            Ok(Event::Frame(lease)) => {
                assert_ne!(lease.id() % 4, 3, "an abandoned frame is never published");
                if let Some(early_buf) = started.remove(&lease.id()) {
                    // The same lease: the same buffer, and the share sees it complete.
                    assert_eq!(early_buf, lease.buffer_index());
                    let p = lease.progress().expect("progress");
                    assert_eq!(p.state(), ProgressState::Complete);
                    assert_eq!(p.rows(), layout.height);
                    started_and_completed += 1;
                } else {
                    // When the receiver immediately reuses an abandoned buffer on the next start
                    // before the watcher drops the abandoned lease, `Frames` passes that start
                    // (`starts_passed`) and still delivers the completed frame.
                    not_told_at_start += 1;
                }
            }
            Ok(Event::TimedOut) => {}
            Ok(other) => panic!("unexpected event {other:?}"),
        }
        while let Ok((id, _buf, state)) = done_rx.try_recv() {
            if state == ProgressState::Failed {
                started.remove(&id);
            }
            ended.push((id, state));
        }
    }

    // Snapshot failures seen while streaming (before stop fails any still-open start).
    let abandoned_while_running: Vec<u64> = ended
        .iter()
        .filter(|e| e.1 == ProgressState::Failed)
        .map(|e| e.0)
        .collect();

    // At the stop every start still open fails, so no wait outlives the stream.
    let passed = frames.starts_passed();
    assert_eq!(
        held.len() as u64,
        frames.held_drops(),
        "every frame dropped for a held buffer is said so"
    );
    assert!(
        held.iter()
            .all(|b| abandoned_buffers.contains(&(*b as usize))),
        "only an abandoned frame's buffer is ever still held at its reuse: held {held:?}, \
         abandoned on {abandoned_buffers:?}"
    );
    assert!(
        held.len() <= abandoned_buffers.len(),
        "at most one dropped frame per abandoned start: {} > {}",
        held.len(),
        abandoned_buffers.len()
    );
    let line_time_ns = frames.line_time_ns();
    drop(start_tx);
    sensor.stop().expect("sensor stop");
    receiver.stop().expect("receiver stop");
    drop(frames);
    watcher.join().expect("watcher exits cleanly");
    while let Ok((id, _buf, state)) = done_rx.try_recv() {
        if state == ProgressState::Failed {
            started.remove(&id);
        }
        ended.push((id, state));
    }

    let complete = ended
        .iter()
        .filter(|e| e.1 == ProgressState::Complete)
        .count();
    assert!(
        started_and_completed >= 12 && complete >= 12,
        "frames told at their start then completed: {started_and_completed}, {ended:?}"
    );
    assert!(
        not_told_at_start <= passed,
        "every frame not told at its start was accounted for by starts_passed: \
         {not_told_at_start} > {passed}"
    );
    assert!(
        abandoned_while_running.len() >= 2,
        "abandoned starts failed: {ended:?}"
    );
    assert!(
        abandoned_while_running.iter().all(|id| id % 4 == 3),
        "only the abandoned frames fail while running: {abandoned_while_running:?}"
    );
    assert!(
        line_time_ns > 0,
        "the line time is learnt from frames that end"
    );
    for counter in copy_counters() {
        assert_eq!(counter.copies(), 0, "{} copied", counter.site());
    }

    drop((sensor, receiver, client));
    drop(sim);
}

/// The held path itself, on purpose: an abandoned frame's lease kept across the receiver's reuse
/// of its buffer. The next frame on that buffer is dropped with `Error::Held(buffer)` and counted
/// in `held_drops`; once the lease is given back, the next frame on that buffer comes whole.
#[test]
fn a_frame_on_a_buffer_still_held_is_dropped_and_said_so_and_the_next_on_it_is_whole() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().starts(4))
        .start()
        .expect("start simulated camera");
    let client = Client::connect(sim.socket(), "styx-lemnos-test").expect("connect");
    let chain = find_chain(&client.list().expect("list")).expect("chain");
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
    let mut frames: Frames = open_frames(
        &client,
        chain.receiver.index,
        "frames",
        FourCc::RGGB10P,
        layout.width,
        layout.height,
    )
    .expect("open frame stream")
    .with_starts();
    receiver.start().expect("receiver start");
    sensor.start().expect("sensor start");

    let deadline = Instant::now() + Duration::from_secs(20);
    let next = |frames: &mut Frames| {
        assert!(
            Instant::now() < deadline,
            "the stream stopped making frames"
        );
        frames.next_event(Duration::from_millis(500))
    };

    // Keep the first abandoned start's lease; every other lease is given back at once.
    let kept = loop {
        match next(&mut frames).expect("event") {
            Event::Started(lease) if lease.id() % 4 == 3 => break lease,
            _ => {}
        }
    };
    let buffer = kept.buffer_index();

    // The receiver reuses that buffer: its next frame is dropped and said so.
    loop {
        match next(&mut frames) {
            Err(Error::Held(b)) => {
                assert_eq!(b as usize, buffer, "only the kept buffer is held");
                break;
            }
            Err(e) => panic!("event: {e:?}"),
            Ok(Event::Frame(lease)) => assert_ne!(lease.buffer_index(), buffer),
            Ok(_) => {}
        }
    }
    assert_eq!(frames.held_drops(), 1, "the dropped frame is counted");
    let progress = kept.progress().expect("progress");
    assert_eq!(
        progress.state(),
        ProgressState::Failed,
        "the kept start ended failed"
    );

    // Given back, the buffer's next frame comes whole.
    drop(kept);
    let whole = loop {
        match next(&mut frames).expect("event") {
            Event::Frame(lease) if lease.buffer_index() == buffer => break lease,
            _ => {}
        }
    };
    let p = whole.progress().expect("progress");
    assert_eq!(p.state(), ProgressState::Complete);
    assert_eq!(p.rows(), layout.height);
    assert_ne!(whole.id() % 4, 3, "an abandoned frame is never published");
    assert_eq!(frames.held_drops(), 1, "nothing else was dropped");
    drop(whole);

    sensor.stop().expect("sensor stop");
    receiver.stop().expect("receiver stop");
    drop(frames);
    drop((sensor, receiver, client));
    drop(sim);
}
