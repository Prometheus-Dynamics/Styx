//! A sensor that settles asynchronously after start/stop (returning `Status::BUSY`, as a driver
//! waiting out a 5 ms software reset does) must not fault `Session::start`, `set_test_pattern`,
//! `request_controls`, or a mode switch under `AutoOff::AfterFailures(1)`.

use styx_sim::paced as sim;

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use lemnos_contract_camera_receiver::BayerOrder;
use lemnos_host::board::parse;
use lemnos_host::{Options, entry};
use lemnos_sim::SimBoard;
use lemnosd::{Config, Service};
use styx_controls::{Control, ControlValue, Update};
use styx_lemnos::Client;
use styx_native_run::{AutoOff, Initial, Policy, Request, Session, State, SystemClock};

const START: Initial = Initial {
    exposure_us: 8_000,
    gain_milli: 1_000,
    frame_rate_milli: 60_000,
};

fn settling_board(settle_ms: u64) -> String {
    let camera = format!("busy-cam-{}", sim::next_board());
    format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"styx-busy-sim\"\n\
         [[devices]]\nid = \"isp0\"\ndriver = \"sim-isp\"\n\
         [[devices]]\nid = \"csi0\"\ndriver = \"sim-receiver\"\nlink = \"isp0\"\n\
         config = {{ camera = \"{camera}\" }}\n\
         [devices.streams.frames]\nbuffers = 8\nbuffer_bytes = 65536\n\
         [[devices]]\nid = \"cam0-sensor\"\ndriver = \"sim-sensor\"\nlink = \"csi0\"\n\
         config = {{ camera = \"{camera}\", settle_ms = {settle_ms}, drop_frames = 0 }}\n"
    )
}

fn start_daemon(name: &str, settle_ms: u64) -> (tempfile::TempDir, Service, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("styx-nrun-busy-")
        .tempdir()
        .expect("a scratch folder");
    let folder = dir.path().join(name);
    std::fs::create_dir_all(&folder).unwrap();
    let socket = folder.join("sock");
    let config = Config {
        socket: socket.clone(),
        name: "styx-native-run-busy".to_string(),
        board: parse(&settling_board(settle_ms)).expect("board"),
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
    };
    (dir, Service::start(config).expect("start lemnosd"), socket)
}

fn mode_request(width: u32, fps_milli: u32) -> Request {
    Request {
        width,
        height: 40,
        fps_milli,
        bit_depth: Some(10),
        format: None,
        bayer: Some(BayerOrder::Rggb),
    }
}

#[test]
fn settling_sensor_busy_windows_do_not_fault_controls_or_mode_switches() {
    let (_dir, _service, socket) = start_daemon("settle", 10);
    let client = Client::connect(&socket, "styx-native-run-busy").expect("connect");
    let found = styx_native::discover(&client).expect("discover");
    let camera = &found.cameras[0];
    let clock = SystemClock::default();

    // Same AutoOff(1) policy styx-service uses so any unhandled BUSY would immediately abort start.
    let policy = Policy {
        auto_off: AutoOff::AfterFailures(NonZeroU32::MIN),
        frame_timeout: Duration::from_millis(500),
        ..Policy::default()
    };

    let mut session = Session::new(&client, camera, mode_request(320, 120_000), policy, &clock)
        .with_controls(START);
    session
        .start()
        .expect("initial start succeeds despite drop_frames = 0");
    assert_eq!(session.status().state, State::Streaming);
    assert_eq!(session.status().total_failures, 0);

    // Immediately after start(), the sensor is still inside its 10 ms settle window (answering
    // BUSY). set_test_pattern must wait out the settle and succeed instead of refusing BUSY.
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
            && lease.meta().exposure_us == WANT_EXPOSURE_US
        {
            landed = true;
            break;
        }
    }
    assert!(landed, "exposure update landed cleanly");

    // Simulate a mode switch: stop() arms a 10 ms BUSY settle window; immediately starting a new
    // session on mode 1 under AutoOff(1) must retry through BUSY and stream without faulting.
    session.stop().expect("stop");
    drop(session);

    let mut switched = Session::new(&client, camera, mode_request(640, 60_000), policy, &clock)
        .with_controls(START);
    switched
        .start()
        .expect("mode switch retries through BUSY settle without faulting");
    assert_eq!(switched.status().state, State::Streaming);
    assert_eq!(switched.status().total_failures, 0);
    assert_eq!(switched.status().mode, Some(1));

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
}
