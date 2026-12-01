//! A camera's preview (`[camera.<id>.preview]`, feature `preview`) end to end: `lemnosd` in this
//! process with the paced camera, the service running its soft ISP, the preview publishing to an
//! Orion comm core in this process, and a viewer subscribed to the topic.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lemnos_host::board::parse;
use lemnos_host::{Options, entry};
use lemnos_sim::SimBoard;
use lemnosd::{Config as DaemonConfig, Service as LemnosDaemon};
use orion::topics::FieldId;
use orion::{Address, Orion};
use orion_broker::{Broker, BrokerConfig};
use orion_server::{Admits, Comm, Limits as CommLimits, Policy, Security};
use orion_unix::UnixCarrier;
use styx_preview::PreviewHeader;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::control::parse_camera_line;
use styx_service::{Config, Deps, Discard, Listers, Service};
use styx_sim::paced as sim;

const CAMERA: &str = "lemnos:cam0-sensor";
const TOPIC: &str = "cam0.preview";

#[derive(Debug)]
struct Nothing;

impl V4l2Lister for Nothing {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl LibcameraLister for Nothing {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

/// Orion's broker on a Unix socket, until `stop` is sent.
fn comm_core(socket: PathBuf) -> (mpsc::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
    let (ready, started) = mpsc::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        tokio::task::LocalSet::new().block_on(&runtime, async move {
            let comm = Comm::new(
                "board".parse().expect("name"),
                Security::Off,
                None,
                CommLimits::default(),
            );
            let anyone = Policy::new(Admits::ANYONE).without_grant();
            let config = BrokerConfig {
                declare: anyone,
                subscribe: anyone,
                ..BrokerConfig::default()
            };
            comm.add_service(Broker::new("board".parse().expect("name"), config));
            let unix = UnixCarrier::bind(&socket, Some(0o600), &[]).expect("socket");
            tokio::task::spawn_local({
                let comm = comm.clone();
                async move { comm.serve(unix).await }
            });
            ready.send(()).expect("ready");
            let _ = stopped.await;
        });
    });
    (started, stop)
}

fn ask(control: &Path, line: &str) -> Vec<String> {
    let mut stream = UnixStream::connect(control).expect("connect to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    writeln!(stream, "{line}").expect("send");
    let mut reader = BufReader::new(stream);
    let mut out = Vec::new();
    loop {
        let mut answer = String::new();
        let n = reader.read_line(&mut answer).expect("read the answer");
        assert!(n > 0, "the control socket closed before answering {line:?}");
        let answer = answer.trim_end().to_string();
        let last = answer == "ok" || answer.starts_with("err");
        out.push(answer);
        if last {
            return out;
        }
    }
}

fn camera(control: &Path) -> styx_service::control::CameraLine {
    ask(control, "list")
        .iter()
        .find(|l| l.starts_with(&format!("camera {CAMERA} ")))
        .and_then(|l| parse_camera_line(l))
        .expect("the camera's line")
}

/// Waits until `done` holds, for at most a minute: a guard against a hang, not a tolerance.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_processed_stream_reaches_a_viewer_scaled_and_only_while_one_is_subscribed() {
    let dir = tempfile::Builder::new()
        .prefix("styx-preview-")
        .tempdir()
        .expect("a scratch folder");
    let orion_socket = dir.path().join("orion.sock");
    let (started, _stop) = comm_core(orion_socket.clone());
    started.recv().expect("the comm core starts");

    let lemnos = dir.path().join("lemnosd.sock");
    let board = sim::board_from(sim::Board {
        sensor_link: Some("csi0"),
        pisp_be: true,
        receiver_buffers: Some(12),
        ..sim::Board::default()
    });
    let _daemon = LemnosDaemon::start(DaemonConfig {
        socket: lemnos.clone(),
        name: "styx-preview-test".to_string(),
        board: parse(&board).expect("board"),
        drivers: vec![
            entry::<sim::SimSensor>(),
            entry::<sim::SimReceiver>(),
            entry::<styx_sim::pisp_be::SimPisp>(),
        ],
        backend: Box::new(SimBoard::new()),
        options: Options {
            call_deadline: Duration::from_millis(200),
            ..Options::default()
        },
    })
    .expect("start lemnosd");
    // The paced camera's 320 x 40 frames, NV12 from the soft ISP, previewed 160 wide at 50 a
    // second (the camera runs at 120).
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\ncameras = [\"{CAMERA}\"]\nscan_ms = 100\n\
         [camera.\"{CAMERA}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\nisp = \"soft\"\n\
         [camera.\"{CAMERA}\".preview]\nfps_milli = 5000\nmax_width = 160\ntopic = \"{TOPIC}\"\n\
         orion = \"unix:{}\"\n",
        dir.path().join("styx").display(),
        lemnos.display(),
        orion_socket.display(),
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(styx_native_run::SystemClock::default()),
            listers: Listers {
                native: Arc::new(styx_service::Daemon::new(lemnos)),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(Nothing),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();

    // No viewer: processed frames reach the preview and are dropped unencoded.
    wait_until("idle previews", || camera(&control).preview_idle >= Some(3));
    let line = camera(&control);
    assert_eq!(line.preview.as_deref(), Some(TOPIC));
    assert_eq!(line.preview_sent, Some(0));

    let viewer = Orion::connect(&Address::Local(orion_socket), "viewer").expect("viewer");
    let mut subscriber = viewer.subscribe(TOPIC).expect("subscribe");
    wait_until("a preview", || {
        let _ = subscriber.wait(Duration::from_millis(20));
        subscriber.latest(FieldId(0)).is_some()
    });
    let sample = subscriber.latest(FieldId(0)).expect("a sample");
    let (header, jpeg) = PreviewHeader::read(sample.payload).expect("a preview header");
    assert_eq!((header.width, header.height), (160, 20));
    assert_eq!(header.jpeg_len as usize, jpeg.len());
    assert_eq!(jpeg[..2], [0xFF, 0xD8], "a JPEG");
    assert_eq!(jpeg[jpeg.len() - 2..], [0xFF, 0xD9], "a whole JPEG");
    wait_until("the viewer counted", || {
        let line = camera(&control);
        line.preview_viewers == Some(1) && line.preview_sent >= Some(1)
    });
    let line = camera(&control);
    assert_eq!(line.preview_too_big, Some(0));
    assert_eq!(line.preview_failed, Some(0), "{line:?}");
    service.shutdown();
}
