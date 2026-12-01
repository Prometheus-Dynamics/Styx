//! Frames handed out at their starts (`Frames::with_starts`), on the simulated receiver that
//! announces each frame half an interval before it publishes it and abandons every fourth.

use styx_sim::paced as sim;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use lemnos_contract_camera_receiver::{CameraReceiver, Packing};
use lemnos_contract_camera_sensor::CameraSensor;
use lemnos_host::board::parse;
use lemnos_host::{Options, entry};
use lemnos_sim::SimBoard;
use lemnosd::{Config, Service};
use styx_format::FourCc;
use styx_frame::{FrameLease, ProgressState, copy_counters};
use styx_lemnos::{Client, Event, Frames, find_chain, open_frames};

#[test]
fn a_frame_is_handed_out_at_its_start_and_ends_complete_or_failed() {
    let dir = tempfile::Builder::new()
        .prefix("styx-lem-")
        .tempdir()
        .expect("a scratch folder");
    let socket = dir.path().join("sock");
    let board = sim::board_from(sim::Board {
        sensor_link: Some("csi0"),
        starts: true,
        abandon_every: 4,
        ..sim::Board::default()
    });
    let service = Service::start(Config {
        socket: socket.clone(),
        name: "styx-lemnos-test".to_string(),
        board: parse(&board).expect("board"),
        drivers: vec![
            entry::<sim::SimSensor>(),
            entry::<sim::SimReceiver>(),
            entry::<sim::SimIsp>(),
        ],
        backend: Box::new(SimBoard::new()),
        options: Options {
            call_deadline: Duration::from_millis(200),
            ..Options::default()
        },
    })
    .expect("start lemnosd");
    let client = Client::connect(&socket, "styx-lemnos-test").expect("connect");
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

    // Long waits: a reader blocked for its next frame is woken at the frame's start (Lemnos
    // `FrameStream::next_or_start`), so every frame is told at its start, before it comes.
    let mut started: BTreeMap<u64, FrameLease> = BTreeMap::new();
    let mut ended: Vec<(u64, ProgressState)> = Vec::new();
    let mut whole = 0usize;
    let deadline = Instant::now() + Duration::from_secs(20);
    while (whole < 12
        || ended
            .iter()
            .filter(|e| e.1 == ProgressState::Failed)
            .count()
            < 2)
        && Instant::now() < deadline
    {
        match frames
            .next_event(Duration::from_millis(500))
            .expect("event")
        {
            Event::Started(lease) => {
                let p = lease.progress().expect("a started frame has progress");
                assert_eq!(p.state(), ProgressState::Running, "frame {}", lease.id());
                assert!(p.rows() < layout.height, "a running frame is never whole");
                assert!(
                    started.insert(lease.id(), lease).is_none(),
                    "one start per frame"
                );
            }
            Event::Frame(lease) => {
                whole += 1;
                assert_ne!(lease.id() % 4, 3, "an abandoned frame is never published");
                let early = started
                    .remove(&lease.id())
                    .unwrap_or_else(|| panic!("frame {} was not told at its start", lease.id()));
                // The same lease: the same buffer, and the share sees it complete.
                assert_eq!(early.buffer_index(), lease.buffer_index());
                let p = early.progress().expect("progress");
                assert_eq!(p.state(), ProgressState::Complete);
                assert_eq!(p.rows(), layout.height);
                ended.push((lease.id(), ProgressState::Complete));
            }
            Event::TimedOut => {}
            other => panic!("unexpected event {other:?}"),
        }
        // A start whose frame was abandoned fails, and its share is let go.
        let failed: Vec<u64> = started
            .iter()
            .filter(|(_, l)| l.progress().is_some_and(|p| p.is_failed()))
            .map(|(&id, _)| id)
            .collect();
        for id in failed {
            started.remove(&id);
            ended.push((id, ProgressState::Failed));
        }
    }
    let complete = ended
        .iter()
        .filter(|e| e.1 == ProgressState::Complete)
        .count();
    let failed: Vec<u64> = ended
        .iter()
        .filter(|e| e.1 == ProgressState::Failed)
        .map(|e| e.0)
        .collect();
    assert!(
        complete >= 12,
        "frames told at their start then completed: {ended:?}"
    );
    assert!(failed.len() >= 2, "abandoned starts failed: {ended:?}");
    assert!(
        failed.iter().all(|id| id % 4 == 3),
        "only the abandoned frames fail: {failed:?}"
    );
    assert!(
        frames.line_time_ns() > 0,
        "the line time is learnt from frames that end"
    );
    for counter in copy_counters() {
        assert_eq!(counter.copies(), 0, "{} copied", counter.site());
    }

    // At the stop every start still open fails, so no wait outlives the stream.
    drop(started);
    sensor.stop().expect("sensor stop");
    receiver.stop().expect("receiver stop");
    drop(frames);
    drop((sensor, receiver, client));
    service.stop();
}
