//! A camera's preview (`[camera.<id>.preview]`, feature `preview`) end to end: `lemnosd` in this
//! process with the paced camera, the service running its soft ISP, the preview publishing to an
//! Orion comm core in this process, and a viewer subscribed to the topic.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use orion::topics::FieldId;
use orion::{Address, Orion};
use orion_broker::{Broker, BrokerConfig};
use orion_server::{Admits, Comm, Limits as CommLimits, Policy, Security};
use orion_unix::UnixCarrier;
use styx_preview::PreviewHeader;
use styx_select::listing::{LibcameraLister, ListError, Listed, NativeLister, V4l2Lister};
use styx_service::control::parse_camera_line;
use styx_service::{Config, Deps, Discard, Listers, Service};

const CAMERA: &str = "lemnos:cam0-sensor";
const TOPIC: &str = "cam0.preview";

#[derive(Debug)]
struct Nothing;

impl V4l2Lister for Nothing {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl NativeLister for Nothing {
    fn list_native(&self) -> Result<Vec<Listed>, ListError> {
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

    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(SynthSensor::default())
        .pisp()
        .start()
        .expect("start simulated camera");
    let lemnos = sim.socket().to_path_buf();
    // The paced camera's 320 x 40 frames, NV12 from the soft ISP, previewed 160 wide at 120 a
    // second (matching the camera rate).
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\ncameras = [\"{CAMERA}\"]\nscan_ms = 100\n\
         [camera.\"{CAMERA}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\nisp = \"soft\"\n\
         [camera.\"{CAMERA}\".preview]\nfps_milli = 120000\nmax_width = 160\ntopic = \"{TOPIC}\"\n\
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
        line.preview_viewers == Some(1)
            && line.preview_sent >= Some(2)
            && line.preview_bytes_per_sec.unwrap_or(0) > 0
            && line.preview_avg_frame_bytes.unwrap_or(0) > 0
            && line.preview_achieved_fps_milli.unwrap_or(0) > 0
    });
    let line = camera(&control);
    assert_eq!(line.preview_too_big, Some(0));
    assert_eq!(line.preview_failed, Some(0), "{line:?}");

    // Preview controls appear in `controls <id>` and can be set through `set` as well as `set_preview`.
    let ctrls =
        styx_service::control::parse_controls_answer(&ask(&control, &format!("controls {CAMERA}")));
    for name in ["preview_fps_milli", "preview_max_width", "preview_quality"] {
        assert!(
            ctrls.standard.iter().any(|c| c.name == name),
            "preview control {name} listed: {:?}",
            ctrls.standard
        );
    }
    assert_eq!(
        ask(&control, &format!("set {CAMERA} preview_quality 72 0")),
        vec!["ok"]
    );
    let after_set =
        styx_service::control::parse_controls_answer(&ask(&control, &format!("controls {CAMERA}")));
    let pq = after_set
        .standard
        .iter()
        .find(|c| c.name == "preview_quality")
        .expect("preview_quality");
    assert_eq!(
        pq.value,
        styx_service::control::Shown::Value(styx_controls::ControlValue::Manual(72))
    );

    // Tune preview live (width 160 -> 320, fps 120000 -> 15000, quality 60 -> 75) without
    // dropping the live subscriber.
    let tuned = ask(
        &control,
        &format!("set_preview {CAMERA} fps_milli=15000 max_width=320 quality=75"),
    );
    assert_eq!(
        tuned.last().map(String::as_str),
        Some("ok"),
        "set_preview failed: {tuned:?}"
    );
    let parsed = styx_service::control::parse_preview_answer(&tuned[0]).expect("preview answer");
    assert_eq!(parsed.topic, TOPIC);
    assert_eq!(parsed.fps_milli, 15_000);
    assert_eq!(parsed.max_width, 320);
    assert_eq!(parsed.quality, 75);

    // Out-of-range fps is refused cleanly without disrupting active settings.
    let bad = ask(&control, &format!("set_preview {CAMERA} fps_milli=120001"));
    assert!(bad[0].starts_with("err "), "{bad:?}");

    // Wait for a newly encoded frame at full 320x40 on the SAME subscriber.
    wait_until("resized preview frame on same subscriber", || {
        let _ = subscriber.wait(Duration::from_millis(20));
        let Some(sample) = subscriber.latest(FieldId(0)) else {
            return false;
        };
        let Some((hdr, _)) = PreviewHeader::read(sample.payload) else {
            return false;
        };
        hdr.width == 320 && hdr.height == 40
    });

    service.shutdown();
}

/// The time a preview viewer waits for its first picture when it opens a closed camera
/// (`close_unread_after_ms = 500`, the simulated 320x40 sensor at 120 fps, soft ISP, previews at
/// 30 a second): ten opens, each from the subscribe to the first sample in hand. A viewer that
/// leaves lets the camera close. Printed for the record (`--nocapture`); bounded loosely.
#[test]
fn a_preview_viewers_first_picture_from_a_closed_camera() {
    let dir = tempfile::Builder::new()
        .prefix("styx-preview-")
        .tempdir()
        .expect("a scratch folder");
    let orion_socket = dir.path().join("orion.sock");
    let (started, _stop) = comm_core(orion_socket.clone());
    started.recv().expect("the comm core starts");
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(SynthSensor::default())
        .pisp()
        .start()
        .expect("start simulated camera");
    let lemnos = sim.socket().to_path_buf();
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\ncameras = [\"{CAMERA}\"]\nscan_ms = 100\n\
         close_unread_after_ms = 500\n\
         [camera.\"{CAMERA}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\nisp = \"soft\"\n\
         [camera.\"{CAMERA}\".preview]\nfps_milli = 30000\nmax_width = 160\ntopic = \"{TOPIC}\"\n\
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
    let viewer = Orion::connect(&Address::Local(orion_socket), "viewer").expect("viewer");
    let mut times = Vec::new();
    for _ in 0..10 {
        wait_until("the camera to close", || {
            camera(&control).state.as_deref() == Some("idle")
        });
        let asked = Instant::now();
        let asked_ns = styx_socket::clock_ns();
        let mut subscriber = viewer.subscribe(TOPIC).expect("subscribe");
        // The topic keeps its last picture for a new subscriber: only one taken since counts.
        loop {
            let _ = subscriber.wait(Duration::from_millis(5));
            let fresh = subscriber
                .latest(FieldId(0))
                .and_then(|sample| PreviewHeader::read(sample.payload))
                .is_some_and(|(header, _)| header.timestamp_ns >= asked_ns);
            if fresh {
                break;
            }
            assert!(
                asked.elapsed() < Duration::from_secs(5),
                "no picture in 5 s"
            );
        }
        times.push(asked.elapsed());
        drop(subscriber);
    }
    times.sort();
    let (median, max) = (times[times.len() / 2], times[times.len() - 1]);
    println!(
        "simulated camera, preview viewer: first picture median {median:?}, max {max:?} of 10 opens"
    );
    assert!(max < Duration::from_secs(3), "{times:?}");
    service.shutdown();
}

#[cfg(feature = "replay")]
#[test]
fn default_preview_serves_raw_yuyv_camera_without_isp() {
    use styx_controls::FrameMetadata;
    use styx_format::{FourCc, MediaFormat, Resolution};
    use styx_frame::{BufferSize, FrameEntry, FramePool, packed_layouts};
    use styx_record::{Recorder, RecordingHeader};

    let dir = tempfile::Builder::new()
        .prefix("styx-raw-preview-")
        .tempdir()
        .expect("scratch dir");
    let orion_socket = dir.path().join("orion.sock");
    let (started, _stop) = comm_core(orion_socket.clone());
    started.recv().expect("comm core starts");

    // Write a short YUYV 1280x480 recording simulating a raw USB UVC stereo stream (no ISP).
    let rec_path = dir.path().join("uvc.styxrec");
    let (w, h) = (1280u32, 480u32);
    let format = MediaFormat::with_defaults(FourCc::YUYV, Resolution::new(w, h).unwrap());
    let layouts = packed_layouts(FourCc::YUYV, w, h, None, None).expect("yuyv layouts");
    let span = layouts.span().expect("span");
    let pool: FramePool<FrameMetadata> =
        FramePool::host(2, BufferSize::new(span, 0)).expect("pool");
    let header = RecordingHeader {
        device: "usb:0".into(),
        keys: Vec::new(),
        backend: "v4l2".into(),
        format,
        interval: None,
        payload: span as u64,
    };
    let mut rec = Recorder::create(&rec_path, &header).expect("create rec");
    for i in 0..4u64 {
        let mut lease = pool
            .acquire(FrameEntry::new(i, (i + 1) * 10_000_000, format, layouts))
            .expect("lease");
        if let Some(mut wr) = lease.write() {
            wr.bytes()[..span].fill(0x80);
        }
        rec.record(&lease).expect("record frame");
    }
    rec.finish().expect("finish rec");

    // No `isp` and no `[camera."usb:0".preview]`: inherited from `[default_preview]`.
    let text = format!(
        "socket_dir = \"{}\"\n\
         scan_ms = 100\n\
         [default_preview]\n\
         fps_milli = 60000\n\
         max_width = 640\n\
         quality = 60\n\
         orion = \"unix:{}\"\n\
         [camera.\"usb:0\"]\n\
         replay = \"{}\"\n\
         replay_repeat = true\n",
        dir.path().join("styx").display(),
        orion_socket.display(),
        rec_path.display(),
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(styx_native_run::SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(Nothing),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start service");
    let control = service.control_socket().to_path_buf();

    let viewer = Orion::connect(&Address::Local(orion_socket), "viewer").expect("viewer");
    let mut sub = viewer.subscribe("styx.usb:0.preview").expect("subscribe");
    wait_until("raw YUYV preview sample via default_preview", || {
        let _ = sub.wait(Duration::from_millis(20));
        sub.latest(FieldId(0)).is_some()
    });
    let sample = sub.latest(FieldId(0)).expect("sample");
    let (hdr, jpeg) = PreviewHeader::read(sample.payload).expect("spv1 header");
    assert_eq!((hdr.width, hdr.height), (640, 240));
    assert_eq!(jpeg[..2], [0xFF, 0xD8]);
    assert_eq!(jpeg[jpeg.len() - 2..], [0xFF, 0xD9]);

    // A picture is counted just after it goes out, so a viewer may have it first.
    wait_until("the picture sent to be counted", || {
        let line = ask(&control, "list")
            .into_iter()
            .find(|l| l.starts_with("camera usb:0 "))
            .and_then(|l| parse_camera_line(&l))
            .expect("usb:0 camera line");
        assert_eq!(line.preview.as_deref(), Some("styx.usb:0.preview"));
        line.preview_sent >= Some(1)
    });

    service.shutdown();
}
