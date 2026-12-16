//! Run-time mode switches (`modes`, `mode`) on Lemnos's simulated backend (`lemnos-camera-sim`),
//! whose synthetic sensor has modes 320x40 at 120 fps and 640x40 at 60 fps.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::{SynthMode, SynthSensor};
use lemnos_camera_sim::{Memory, Pace, Sim};
use styx_native_run::SystemClock;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::{Config, Deps, Discard, Listers, Service, camera_socket};
use styx_socket::{ReadError, Reader, StreamEnd};

const CAM: &str = "lemnos:cam0-sensor";
const WAIT: Duration = Duration::from_secs(30);

fn daemon() -> Sim {
    let sensor = SynthSensor::default()
        .modes(vec![
            SynthMode::new(320, 40, 120_000),
            SynthMode::new(640, 40, 60_000),
        ])
        .expect("valid synthetic modes");
    Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(sensor)
        .start()
        .expect("start simulated camera")
}

struct NoLister;

impl V4l2Lister for NoLister {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl LibcameraLister for NoLister {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

/// lemnosd and the service on it, camera 0 streaming mode 0 at 60 fps.
struct Fixture {
    service: Service,
    dir: tempfile::TempDir,
    sim: Sim,
}

impl Fixture {
    fn start() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("styx-mode-")
            .tempdir()
            .expect("a scratch folder");
        let sim = daemon();
        let lemnos_socket = sim.socket().to_path_buf();
        let text = format!(
            "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
             [camera.\"{CAM}\"]\nfps_milli = 60000\n",
            dir.path().display(),
            lemnos_socket.display()
        );
        let deps = Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(styx_service::Daemon::new(lemnos_socket)),
                libcamera: Arc::new(NoLister),
                v4l2: Arc::new(NoLister),
            },
            outlets: Arc::new(Discard),
        };
        let service =
            Service::start(Config::parse(&text).expect("config"), deps).expect("the service");
        let fixture = Self { service, dir, sim };
        wait_until("camera 0 streams", || {
            fixture
                .status()
                .is_some_and(|l| field(&l, "state") == Some("streaming"))
                && fixture.frames() > 0
        });
        fixture
    }

    fn ask(&self, line: &str) -> Vec<String> {
        let mut stream =
            UnixStream::connect(self.service.control_socket()).expect("the control socket");
        stream.set_read_timeout(Some(WAIT)).expect("a read timeout");
        writeln!(stream, "{line}").expect("send");
        let mut reader = BufReader::new(stream);
        let mut out = Vec::new();
        loop {
            let mut answer = String::new();
            let n = reader.read_line(&mut answer).expect("the answer");
            assert!(n > 0, "the control socket closed before answering {line:?}");
            let answer = answer.trim_end().to_string();
            let last = answer == "ok" || answer.starts_with("err");
            out.push(answer);
            if last {
                return out;
            }
        }
    }

    fn status(&self) -> Option<String> {
        self.ask("list")
            .into_iter()
            .find(|l| l.split_ascii_whitespace().nth(1) == Some(CAM))
    }

    fn frames(&self) -> u64 {
        self.status()
            .and_then(|l| field(&l, "frames").and_then(|v| v.parse().ok()))
            .unwrap_or(0)
    }

    fn reader(&self) -> Reader {
        let socket = camera_socket(self.dir.path(), CAM);
        let deadline = Instant::now() + WAIT;
        loop {
            match UnixStream::connect(&socket).map(Reader::connect) {
                Ok(Ok(reader)) => return reader,
                _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                Ok(Err(e)) => panic!("connect a reader: {e}"),
                Err(e) => panic!("connect a reader: {e}"),
            }
        }
    }
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The width of the next frame `reader` takes.
fn next_width(reader: &mut Reader) -> u32 {
    let deadline = Instant::now() + WAIT;
    loop {
        match reader.next_frame() {
            Ok(Some(frame)) => return frame.lease().format().resolution.width.get(),
            Ok(None) => {
                assert!(Instant::now() < deadline, "no frame in time");
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
            Err(e) => panic!("the reader: {e}"),
        }
    }
}

/// Reads until the stream ends; the end.
fn end_of(reader: &mut Reader) -> ReadError {
    let deadline = Instant::now() + WAIT;
    loop {
        match reader.next_frame() {
            Ok(Some(_)) => {}
            Ok(None) => {
                assert!(Instant::now() < deadline, "the stream did not end");
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
            Err(end) => return end,
        }
    }
}

#[test]
fn a_switch_ends_the_socket_as_reconfigured_and_readers_connect_again_to_the_new_mode() {
    let fixture = Fixture::start();

    let modes = fixture.ask(&format!("modes {CAM}"));
    assert_eq!(modes.len(), 3, "{modes:?}");
    assert!(
        modes[0].starts_with("mode 0 320x40 max_fps=") && modes[0].ends_with(" current"),
        "{modes:?}"
    );
    assert!(modes[1].starts_with("mode 1 640x40 max_fps="), "{modes:?}");
    assert!(!modes[1].ends_with(" current"), "{modes:?}");
    assert_eq!(modes[2], "ok");

    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 320);

    let answer = fixture.ask(&format!("mode {CAM} 640x40"));
    assert_eq!(answer.len(), 2, "{answer:?}");
    assert!(
        answer[0].starts_with("switched mode=1 size=640x40 fps="),
        "{answer:?}"
    );
    assert_eq!(field(&answer[0], "aaa"), Some("off"), "{answer:?}");
    assert!(
        field(&answer[0], "generation").is_some_and(|g| g.parse::<u64>().is_ok()),
        "{answer:?}"
    );
    assert_eq!(answer[1], "ok");

    // The old ring ends as reconfigured: the reader connects again, to the new mode's frames.
    assert_eq!(
        end_of(&mut reader),
        ReadError::Ended(StreamEnd::Reconfigured)
    );
    drop(reader);
    // Single immediate reconnect after `Reconfigured` (no retry loop): must not close before offer.
    let stream = UnixStream::connect(camera_socket(fixture.dir.path(), CAM))
        .expect("raw socket exists after Reconfigured");
    let mut reader = Reader::connect(stream)
        .expect("first raw reconnect after mode switch must receive the new offer");
    assert_eq!(next_width(&mut reader), 640);

    let status = fixture.status().expect("listed");
    assert_eq!(field(&status, "mode"), Some("1"), "{status}");
    assert_eq!(field(&status, "mode_asked"), Some("640x40"), "{status}");
    assert_eq!(field(&status, "switches"), Some("1"), "{status}");
    let modes = fixture.ask(&format!("modes {CAM}"));
    assert!(modes[1].ends_with(" current"), "{modes:?}");

    // Back to mode 0, at a rate asked: the switch flag was cleared by the first.
    let answer = fixture.ask(&format!("mode {CAM} 320x40@60"));
    assert!(
        answer[0].starts_with("switched mode=0 size=320x40 fps=59."),
        "{answer:?}"
    );
    assert_eq!(
        end_of(&mut reader),
        ReadError::Ended(StreamEnd::Reconfigured)
    );
    fixture.service.shutdown();
}

#[test]
fn a_mode_the_sensor_lacks_is_refused_and_nothing_changes() {
    let fixture = Fixture::start();
    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 320);
    for (line, starts) in [
        ("800x600", "err no mode 800x600; modes: 320x40@"),
        (
            "640x40@120",
            "err no mode 640x40@120.000: the fastest 640x40 runs at ",
        ),
        ("640x40 YUYV", "err no mode 640x40 YUYV; modes: "),
        ("640x", "err a mode's width and height"),
    ] {
        let answer = fixture.ask(&format!("mode {CAM} {line}"));
        assert_eq!(answer.len(), 1, "{line}: {answer:?}");
        assert!(answer[0].starts_with(starts), "{line}: {answer:?}");
    }
    // The camera streams on, untouched: the reader keeps its connection.
    assert_eq!(next_width(&mut reader), 320);
    let status = fixture.status().expect("listed");
    assert_eq!(field(&status, "switches"), Some("0"), "{status}");
    assert_eq!(field(&status, "mode_asked"), Some("-"), "{status}");
    fixture.service.shutdown();
}

#[test]
fn a_mode_that_does_not_start_goes_back_to_the_mode_before_and_streams_on() {
    let fixture = Fixture::start();
    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 320);

    // The new mode's receiver start is refused once; the start after it (the old mode) is not.
    fixture.sim.refuse_receiver_starts(1);
    let answer = fixture.ask(&format!("mode {CAM} 640x40"));
    fixture.sim.refuse_receiver_starts(0);
    assert_eq!(answer.len(), 1, "{answer:?}");
    assert!(
        answer[0].starts_with("err mode 640x40 did not start: "),
        "{answer:?}"
    );
    assert!(
        answer[0].ends_with("; back on the config's mode"),
        "{answer:?}"
    );

    // The switch ended the old ring; the camera comes back in the old mode on the same socket.
    assert_eq!(
        end_of(&mut reader),
        ReadError::Ended(StreamEnd::Reconfigured)
    );
    drop(reader);
    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 320);
    let status = fixture.status().expect("listed");
    assert_eq!(field(&status, "mode"), Some("0"), "{status}");
    assert_eq!(field(&status, "mode_asked"), Some("-"), "{status}");
    assert_eq!(field(&status, "switches"), Some("0"), "{status}");
    assert_eq!(field(&status, "failures"), Some("0"), "{status}");
    fixture.service.shutdown();
}

#[test]
fn a_switch_on_a_stopped_camera_is_kept_for_its_next_start() {
    let fixture = Fixture::start();
    assert_eq!(fixture.ask(&format!("stop {CAM}")), vec!["ok"]);
    wait_until("stopped", || {
        fixture
            .status()
            .is_some_and(|l| field(&l, "state") == Some("stopped"))
    });
    assert_eq!(
        fixture.ask(&format!("mode {CAM} 640x40")),
        vec!["pending size=640x40 fps=- format=-", "ok"]
    );
    assert_eq!(fixture.ask(&format!("start {CAM}")), vec!["ok"]);
    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 640);
    let status = fixture.status().expect("listed");
    assert_eq!(field(&status, "mode"), Some("1"), "{status}");
    assert_eq!(field(&status, "mode_asked"), Some("640x40"), "{status}");
    fixture.service.shutdown();
}

#[test]
fn mode_switch_preserves_flips_test_pattern_manual_controls_and_tuning_labels() {
    let dir = tempfile::Builder::new()
        .prefix("styx-mode-preserve-")
        .tempdir()
        .expect("a scratch folder");
    let sim = daemon();
    let lemnos_socket = sim.socket().to_path_buf();
    let tuning_dir =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/tuning");
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\ntuning_dirs = [\"{}\"]\n\
         [camera.\"{CAM}\"]\nwidth = 640\nheight = 40\nfps_milli = 60000\ntuning = \"ov9782.toml\"\n",
        dir.path().display(),
        lemnos_socket.display(),
        tuning_dir.display(),
    );
    let deps = Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native: Arc::new(styx_service::Daemon::new(lemnos_socket)),
            libcamera: Arc::new(NoLister),
            v4l2: Arc::new(NoLister),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(Config::parse(&text).expect("config"), deps).expect("service");
    let fixture = Fixture { service, dir, sim };
    wait_until("camera streams in mode 1", || {
        fixture
            .status()
            .is_some_and(|l| field(&l, "state") == Some("streaming"))
            && fixture.frames() > 0
    });

    // Tuning-backed human-readable labels for `test_pattern` appear in `controls` and `getd`.
    let before_ctrl =
        styx_service::control::parse_controls_answer(&fixture.ask(&format!("controls {CAM}")));
    let pat = before_ctrl
        .device
        .iter()
        .find(|d| d.id == styx_select::NATIVE_TEST_PATTERN)
        .expect("test_pattern device control");
    assert_eq!(pat.menu[0].label.as_deref(), Some("Off"));
    assert_eq!(pat.menu[1].label.as_deref(), Some("Color Bars"));
    assert_eq!(pat.menu[2].label.as_deref(), Some("Color Bars (Fade Down)"));
    let getd = styx_service::control::parse_controls_answer(&fixture.ask(&format!("getd {CAM} 1")));
    assert_eq!(getd.device[0].menu[1].label.as_deref(), Some("Color Bars"));

    // Set flips, test pattern and manual exposure/gain before switching to the faster mode.
    assert_eq!(fixture.ask(&format!("set {CAM} h_flip on 0")), vec!["ok"]);
    assert_eq!(fixture.ask(&format!("set {CAM} v_flip on 0")), vec!["ok"]);
    assert_eq!(fixture.ask(&format!("setd {CAM} 1 2")), vec!["ok"]);
    assert_eq!(
        fixture.ask(&format!("set {CAM} exposure 3000 0")),
        vec!["ok"]
    );
    assert_eq!(fixture.ask(&format!("set {CAM} gain 2000 0")), vec!["ok"]);

    // Switch from 640x40@60 (mode 1) to 320x40@120 (mode 0, no fps specified -> fastest).
    let answer = fixture.ask(&format!("mode {CAM} 320x40"));
    assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");

    wait_until(
        "flips, test_pattern and manual controls preserved after switch",
        || {
            let ctrl = styx_service::control::parse_controls_answer(
                &fixture.ask(&format!("controls {CAM}")),
            );
            let h_flip = ctrl.standard.iter().find(|c| c.name == "h_flip");
            let v_flip = ctrl.standard.iter().find(|c| c.name == "v_flip");
            let exp = ctrl.standard.iter().find(|c| c.name == "exposure");
            let gain = ctrl.standard.iter().find(|c| c.name == "gain");
            let pat = ctrl
                .device
                .iter()
                .find(|d| d.id == styx_select::NATIVE_TEST_PATTERN);
            let exp_ok = matches!(
                exp.map(|c| &c.value),
                Some(styx_service::control::Shown::Value(styx_controls::ControlValue::Manual(us)))
                    if us.abs_diff(3000) <= 200
            );
            let gain_ok = matches!(
                gain.map(|c| &c.value),
                Some(styx_service::control::Shown::Value(styx_controls::ControlValue::Manual(g)))
                    if g.abs_diff(2000) <= 100
            );
            matches!(
                h_flip.map(|c| &c.value),
                Some(styx_service::control::Shown::Value(
                    styx_controls::ControlValue::Flag(true)
                ))
            ) && matches!(
                v_flip.map(|c| &c.value),
                Some(styx_service::control::Shown::Value(
                    styx_controls::ControlValue::Flag(true)
                ))
            ) && exp_ok
                && gain_ok
                && pat.and_then(|p| p.value) == Some(2)
                && pat
                    .and_then(|p| p.menu.get(2))
                    .and_then(|e| e.label.as_deref())
                    == Some("Color Bars (Fade Down)")
        },
    );
    fixture.service.shutdown();
}

#[test]
fn mode_switch_with_aaa_preserves_controls_and_seeds_warm_start() {
    let dir = tempfile::Builder::new()
        .prefix("styx-mode-aaa-")
        .tempdir()
        .expect("a scratch folder");
    let sensor = SynthSensor::default()
        .modes(vec![
            SynthMode::new(320, 40, 120_000),
            SynthMode::new(640, 40, 60_000),
        ])
        .expect("valid synthetic modes");
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(sensor)
        .start()
        .expect("start simulated camera");
    let lemnos_socket = sim.socket().to_path_buf();
    let tuning_dir =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../data/tuning");
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\ntuning_dirs = [\"{}\"]\n\
         [camera.\"{CAM}\"]\nwidth = 640\nheight = 40\nfps_milli = 60000\n\
         isp = \"soft\"\naaa = true\ntuning = \"ov9782.toml\"\n",
        dir.path().display(),
        lemnos_socket.display(),
        tuning_dir.display(),
    );
    let deps = Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native: Arc::new(styx_service::Daemon::new(lemnos_socket)),
            libcamera: Arc::new(NoLister),
            v4l2: Arc::new(NoLister),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(Config::parse(&text).expect("config"), deps).expect("service");
    let fixture = Fixture { service, dir, sim };
    wait_until("3A running in mode 1", || {
        fixture
            .status()
            .is_some_and(|l| field(&l, "isp_3a") == Some("ae,awb"))
            && fixture.frames() >= 8
    });

    assert_eq!(fixture.ask(&format!("set {CAM} h_flip on 0")), vec!["ok"]);
    assert_eq!(fixture.ask(&format!("set {CAM} awb off 0")), vec!["ok"]);
    assert_eq!(
        fixture.ask(&format!("set {CAM} red_gain 1600 0")),
        vec!["ok"]
    );
    assert_eq!(
        fixture.ask(&format!("set {CAM} blue_gain 1400 0")),
        vec!["ok"]
    );
    assert_eq!(
        fixture.ask(&format!("set {CAM} sharpness 2.0 0")),
        vec!["ok"]
    );
    assert_eq!(
        fixture.ask(&format!("set {CAM} exposure 3000 0")),
        vec!["ok"]
    );

    // Switch to fast mode (320x40@120) and verify seeded 3A + preserved manual exposure, flips & WB.
    let answer = fixture.ask(&format!("mode {CAM} 320x40"));
    assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");
    assert!(
        answer[0].contains("aaa=seeded"),
        "expected seeded 3A warm start on mode switch: {answer:?}"
    );

    wait_until("3A and manual controls preserved after mode switch", || {
        let lines = fixture.ask(&format!("controls {CAM}"));
        let has = |prefix: &str, suffix: &str| {
            lines
                .iter()
                .any(|l| l.starts_with(prefix) && l.ends_with(suffix))
        };
        let ctrl = styx_service::control::parse_controls_answer(&lines);
        let h_flip_ok = matches!(
            ctrl.standard
                .iter()
                .find(|c| c.name == "h_flip")
                .map(|c| &c.value),
            Some(styx_service::control::Shown::Value(
                styx_controls::ControlValue::Flag(true)
            ))
        );
        let exp_ok = matches!(
            ctrl.standard
                .iter()
                .find(|c| c.name == "exposure")
                .map(|c| &c.value),
            Some(styx_service::control::Shown::Value(styx_controls::ControlValue::Manual(us)))
                if us.abs_diff(3000) <= 200
        );
        h_flip_ok
            && exp_ok
            && has("control awb ", "value=off")
            && has("control red_gain ", "value=1600")
            && has("control blue_gain ", "value=1400")
            && has("control sharpness ", "value=2.00")
    });
    fixture.service.shutdown();
}

/// A camera given back (`unclaim`) runs as the config starts it: its readers connect again, once,
/// to the config's mode at the config's exposure. One nobody changed is not touched.
#[test]
fn a_camera_given_back_runs_as_the_config_starts_it() {
    const ADDON: u32 = 962;
    let fixture = Fixture::start();
    let ask = |uid, line: &str| fixture.service.ask_as(uid, &format!("{line} "));
    let claim = || assert_eq!(ask(0, &format!("claim {CAM} {ADDON} photonvision")), ["ok"]);
    let unclaim = || assert_eq!(ask(0, &format!("unclaim {CAM}")), ["ok"]);
    let shown = |key| {
        let line = fixture.status().expect("listed");
        field(&line, key).map(str::to_string).unwrap_or_default()
    };
    let exposure = shown("exposure_requested");
    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 320);

    // Nothing was set: the stream goes on.
    claim();
    unclaim();
    let frames = fixture.frames();
    wait_until("more frames", || fixture.frames() > frames + 10);
    assert_eq!(shown("starts"), "1");
    assert_eq!(next_width(&mut reader), 320);

    claim();
    let answer = ask(ADDON, &format!("mode {CAM} 640x40"));
    assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");
    let answer = ask(ADDON, &format!("set {CAM} exposure 1000 0"));
    assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");
    wait_until("the exposure asked", || {
        shown("exposure_requested") == "1000"
    });
    assert_ne!(exposure, "1000");
    assert_eq!(
        end_of(&mut reader),
        ReadError::Ended(StreamEnd::Reconfigured)
    );
    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 640);

    unclaim();
    assert_eq!(shown("mode_asked"), "-", "with the answer");
    assert_eq!(
        end_of(&mut reader),
        ReadError::Ended(StreamEnd::Reconfigured)
    );
    let mut reader = fixture.reader();
    assert_eq!(next_width(&mut reader), 320);
    wait_until("the config's exposure", || {
        shown("exposure_requested") == exposure
    });
    assert_eq!(shown("mode"), "0");
    assert_eq!(
        shown("starts"),
        "3",
        "opened once for the mode, once for its return"
    );
    assert_eq!(shown("total_failures"), "0");

    // Given back, it takes a set at once: whose camera it is now may set it up.
    let deadline = Instant::now() + WAIT;
    loop {
        let answer = ask(0, &format!("set {CAM} exposure 2000 0"));
        if answer.last().is_some_and(|l| l == "ok") {
            break;
        }
        assert!(Instant::now() < deadline, "{answer:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    wait_until("the owner's exposure", || {
        shown("exposure_requested") == "2000"
    });
    fixture.service.shutdown();
}

/// A native camera whose tuning names the sensor's timing (`[timing]`) publishes each frame at the
/// middle of its exposure: the frame's time, the metadata's time and its `Exposure` stamp agree,
/// and the step back from the receiver's stamp is half the exposure in force plus the stamp delay.
#[test]
fn a_camera_whose_tuning_names_the_sensor_timing_publishes_frames_at_their_exposure_middle() {
    use styx_controls::{FrameMetadata, Hop};
    let dir = tempfile::Builder::new()
        .prefix("styx-mode-timing-")
        .tempdir()
        .expect("a scratch folder");
    let tuning_dir = dir.path().join("tuning");
    std::fs::create_dir(&tuning_dir).expect("a tuning folder");
    std::fs::write(
        tuning_dir.join("timed.toml"),
        "[timing]\nshutter = \"global\"\nstamp_delay_ns = 2000\n",
    )
    .expect("a tuning file");
    let sim = daemon();
    let lemnos_socket = sim.socket().to_path_buf();
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\ntuning_dirs = [\"{}\"]\n\
         [camera.\"{CAM}\"]\nfps_milli = 60000\ntuning = \"timed.toml\"\n",
        dir.path().display(),
        lemnos_socket.display(),
        tuning_dir.display(),
    );
    let deps = Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native: Arc::new(styx_service::Daemon::new(lemnos_socket)),
            libcamera: Arc::new(NoLister),
            v4l2: Arc::new(NoLister),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(Config::parse(&text).expect("config"), deps).expect("service");
    let fixture = Fixture { service, dir, sim };
    wait_until("the camera streams", || {
        fixture
            .status()
            .is_some_and(|l| field(&l, "state") == Some("streaming"))
            && fixture.frames() > 0
    });
    let mut reader = fixture.reader();
    let mut checked = 0;
    let deadline = Instant::now() + WAIT;
    while checked < 10 {
        assert!(Instant::now() < deadline, "no frames in time");
        let Some(frame) = reader.next_frame().expect("the reader") else {
            let _ = reader.wait(Some(Duration::from_millis(5)));
            continue;
        };
        let meta = FrameMetadata::from_bytes(frame.user()).expect("a metadata blob");
        let middle = meta.hops.get(Hop::Exposure).expect("an exposure stamp");
        assert_eq!(frame.lease().timestamp_ns(), middle, "the frame's time");
        assert_eq!(meta.sensor_timestamp_ns, middle, "the metadata's time");
        let offset = meta.exposure_offset_ns().expect("an offset");
        let want = i64::from(meta.exposure_us) * 500 + 2_000;
        assert!(
            (offset - want).abs() <= 500,
            "offset {offset} ns for {} us exposed",
            meta.exposure_us
        );
        checked += 1;
    }
    fixture.service.shutdown();
}

/// `phase` is refused on a camera whose config does not allow it; on one with `phase_lock = true`
/// it puts the frames on the grid it names, `list` shows the lock (`phase=locked`), and `off`
/// lets the camera run at its own phase again.
#[test]
fn phase_puts_the_frames_on_its_grid_only_where_the_config_allows_it() {
    let plain = Fixture::start();
    let answer = plain.ask(&format!("phase {CAM} 1000 16666667"));
    assert!(
        answer
            .last()
            .is_some_and(|l| l.contains("phase lock is not supported")),
        "{answer:?}"
    );
    let status = plain.status().expect("listed");
    assert_eq!(field(&status, "phase"), Some("-"), "{status}");
    plain.service.shutdown();

    let dir = tempfile::Builder::new()
        .prefix("styx-mode-phase-")
        .tempdir()
        .expect("a scratch folder");
    let sim = daemon();
    let lemnos_socket = sim.socket().to_path_buf();
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"{CAM}\"]\nfps_milli = 60000\nphase_lock = true\n",
        dir.path().display(),
        lemnos_socket.display(),
    );
    let deps = Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native: Arc::new(styx_service::Daemon::new(lemnos_socket)),
            libcamera: Arc::new(NoLister),
            v4l2: Arc::new(NoLister),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(Config::parse(&text).expect("config"), deps).expect("service");
    let fixture = Fixture { service, dir, sim };
    wait_until("the camera streams", || {
        fixture
            .status()
            .is_some_and(|l| field(&l, "state") == Some("streaming"))
            && fixture.frames() > 0
    });
    let status = fixture.status().expect("listed");
    assert_eq!(field(&status, "phase"), Some("off"), "{status}");
    // The camera's period, from its frames.
    let mut reader = fixture.reader();
    let mut times = Vec::new();
    let deadline = Instant::now() + WAIT;
    while times.len() < 12 {
        assert!(Instant::now() < deadline, "no frames in time");
        match reader.next_frame().expect("the reader") {
            Some(frame) => times.push(frame.lease().timestamp_ns()),
            None => {
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
        }
    }
    let period = (times[11] - times[1]) / 10;
    let reference = times[11] + period / 2;
    for bad in ["x 5", "5 0", "5"] {
        let answer = fixture.ask(&format!("phase {CAM} {bad}"));
        assert!(
            answer.last().is_some_and(|l| l.starts_with("err phase")),
            "{bad}: {answer:?}"
        );
    }
    assert_eq!(
        fixture.ask(&format!("phase {CAM} {reference} {period}")),
        vec!["ok"]
    );
    wait_until("the lock holds", || {
        fixture.status().is_some_and(|l| {
            field(&l, "phase") == Some("locked")
                && field(&l, "phase_nudges").and_then(|n| n.parse::<u64>().ok()) > Some(0)
        })
    });
    assert_eq!(fixture.ask(&format!("phase {CAM} off")), vec!["ok"]);
    wait_until("the lock is off", || {
        fixture
            .status()
            .is_some_and(|l| field(&l, "phase") == Some("off"))
    });
    fixture.service.shutdown();
}
