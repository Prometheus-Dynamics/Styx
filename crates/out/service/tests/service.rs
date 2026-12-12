//! The service on Lemnos's simulated backend: `lemnos-camera-sim` in this process, with two
//! synthetic cameras on one daemon, served through the control socket.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::{SynthMode, SynthSensor};
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_contract_camera_sensor::frame_length_for_fps_milli;
use styx_controls::{ControlValue, FrameMetadata};
use styx_frame::{FrameLease, copy_counters};
use styx_native_run::Clock;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::control::{Shown, parse_controls};
use styx_service::{Config, Deps, Discard, Listers, Outlet, Outlets, Service, camera_socket};
use styx_socket::{ReadError, Reader, StreamEnd};

/// Two complete chains (sensor and receiver each) on one daemon.
/// Mode 0's shortest frame in the synthetic sensor (asked at 120 fps, the contract's whole line
/// nearest that rate), and the exposure ceiling that frame gives: (frame - the mode's margin of 25
/// lines) at its 9.1 us line, rounded to the microsecond.
fn mode0_shortest() -> (u32, u32) {
    let (lines, _) =
        frame_length_for_fps_milli(9_100_000, 0, 1, u32::MAX, 120_000).expect("a frame");
    let us = (u64::from(lines) - 25) * 9_100_000;
    (
        lines,
        u32::try_from((us + 500_000) / 1_000_000).expect("us"),
    )
}

/// Placeholder kept so every test's `daemon(&socket, &two_cameras())` call site stays readable.
fn two_cameras() -> String {
    String::new()
}

/// A scratch folder for one test, removed when the guard drops.
fn test_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("styx-svc-")
        .tempdir()
        .expect("a scratch folder")
}

/// A running simulated Lemnos daemon symlinked at the test's socket path (so dropping and
/// restarting it reuses the same socket path).
struct SimDaemon {
    _sim: Sim,
    link: PathBuf,
}

impl Drop for SimDaemon {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.link);
    }
}

/// Two-mode synthetic sensor matching the service tests' expectations (320x40@120 and 640x40@60).
fn sim_sensor() -> SynthSensor {
    SynthSensor::default()
        .modes(vec![
            SynthMode::new(320, 40, 120_000),
            SynthMode::new(640, 40, 60_000),
        ])
        .expect("valid synthetic modes")
}

/// Starts a two-camera simulated Lemnos daemon symlinked at `socket`.
fn daemon(socket: &Path, _text: &str) -> SimDaemon {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(sim_sensor())
        .synth(sim_sensor())
        .start()
        .expect("start simulated cameras");
    let _ = std::fs::remove_file(socket);
    std::os::unix::fs::symlink(sim.socket(), socket).expect("symlink daemon socket");
    SimDaemon {
        _sim: sim,
        link: socket.to_path_buf(),
    }
}

/// A clock that records each backoff wait and returns after a short real pause, so a failing
/// camera does not spin.
#[derive(Default)]
struct Recorder {
    waits: Mutex<Vec<Duration>>,
}

impl Recorder {
    fn waits(&self) -> Vec<Duration> {
        self.waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Clock for Recorder {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn wait(&self, for_: Duration, _cancel: &AtomicBool) {
        self.waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(for_);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Debug)]
struct NoV4l2;

impl V4l2Lister for NoV4l2 {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl LibcameraLister for NoV4l2 {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

fn deps(clock: Arc<Recorder>, socket: &Path) -> Deps {
    Deps {
        clock,
        listers: Listers {
            native: Arc::new(styx_service::Daemon::new(socket)),
            libcamera: Arc::new(NoV4l2),
            v4l2: Arc::new(NoV4l2),
        },
        outlets: Arc::new(Discard),
    }
}

fn start_service(text: &str, clock: Arc<Recorder>, socket: &Path) -> Service {
    let config = Config::parse(text).expect("config");
    Service::start(config, deps(clock, socket)).expect("start the service")
}

fn wait_until(what: &str, within: Duration, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sends one request and reads its answer lines (through the `ok` or `err` line).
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

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

fn camera_lines(control: &Path) -> Vec<String> {
    ask(control, "list")
        .into_iter()
        .filter(|l| l.starts_with("camera "))
        .collect()
}

/// The status line of camera `id`, if the service lists it.
fn line_of(control: &Path, id: &str) -> Option<String> {
    camera_lines(control)
        .into_iter()
        .find(|l| l.split_ascii_whitespace().nth(1) == Some(id))
}

fn state_of(control: &Path, id: &str) -> String {
    line_of(control, id)
        .and_then(|l| field(&l, "state").map(str::to_string))
        .unwrap_or_default()
}

fn frames_of(control: &Path, id: &str) -> u64 {
    line_of(control, id)
        .and_then(|l| field(&l, "frames").and_then(|v| v.parse().ok()))
        .unwrap_or(0)
}

fn copies() -> usize {
    styx_frame::copy_counters().iter().map(|c| c.copies()).sum()
}

#[test]
fn two_cameras_are_served_and_a_control_request_changes_exposure_on_one() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nfps_milli = 60000\nexposure_us = 10000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\nexposure_us = 10000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();

    let cams = ["lemnos:cam0-sensor", "lemnos:cam1-sensor"];
    wait_until("both cameras streaming", Duration::from_secs(20), || {
        cams.iter()
            .all(|c| state_of(&control, c) == "streaming" && frames_of(&control, c) > 30)
    });
    for cam in cams {
        let line = line_of(&control, cam).expect("listed");
        // Whether the service's camera thread kept up with the simulated camera is the
        // machine's doing (a loaded machine holds it up and the camera drops frames), so zero
        // skips is not this test's claim. What must hold always: the counts add up.
        let number = |key: &str| -> u64 {
            field(&line, key)
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{key}: {line}"))
        };
        let (frames, skipped, last_id) = (number("frames"), number("skipped"), number("last_id"));
        assert!(
            frames + skipped <= last_id + 1,
            "{frames} frames and {skipped} skipped do not fit ids up to {last_id}: {line}"
        );
        if skipped != 0 {
            println!("{cam}: {skipped} frames skipped in {frames} (the camera thread was held up)");
        }
        assert_eq!(field(&line, "owner"), Some("native"), "{line}");
        assert_eq!(field(&line, "health"), Some("healthy"), "{line}");
    }

    // A control request that lands a few frames on: exposure 5 ms on camera 0 only.
    let last: u64 = field(&line_of(&control, cams[0]).expect("listed"), "last_id")
        .and_then(|v| v.parse().ok())
        .expect("last_id");
    let frame = last + 30;
    assert_eq!(
        ask(&control, &format!("set {} exposure 5000 {frame}", cams[0])),
        vec!["ok"]
    );
    wait_until("exposure 5000 on camera 0", Duration::from_secs(20), || {
        ask(&control, &format!("frame {}", cams[0]))
            .iter()
            .any(|l| field(l, "exposure_us") == Some("5000"))
    });
    let f0 = ask(&control, &format!("frame {}", cams[0]));
    let f1 = ask(&control, &format!("frame {}", cams[1]));
    assert_eq!(field(&f1[0], "exposure_us"), Some("10000"), "{f1:?}");
    // The change shows from the asked frame on: the newest frame read has it, so it is on or past
    // that frame.
    assert!(
        field(&f0[0], "id")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap()
            >= frame,
        "{f0:?}"
    );
    let values = ask(&control, &format!("controls {}", cams[0]));
    assert!(
        values
            .iter()
            .any(|l| l.starts_with("control exposure ") && l.ends_with("value=5000")),
        "{values:?}"
    );

    assert_eq!(copies(), 0, "frames were copied");
    service.shutdown();
}

/// A control's `value` is the one in force, and `asked` the one last set when the two differ: an
/// exposure longer than the frame allows, as configured and as set, and a rate rounded to whole
/// lines.
#[test]
fn a_control_says_the_value_in_force_and_the_one_asked() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let cam = "lemnos:cam0-sensor";
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"{cam}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\nexposure_us = 12000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, Arc::new(Recorder::default()), &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let (_, ceiling) = mode0_shortest();
    let line = |name: &str| {
        ask(&control, &format!("controls {cam}"))
            .into_iter()
            .find(|l| l.starts_with(&format!("control {name} ")))
            .unwrap_or_default()
    };
    let shows = |name: &str, value: u32, asked: Option<u32>| {
        let what = format!("{name} {value}, asked {asked:?}");
        let end = match asked {
            Some(asked) => format!(" asked={asked} value={value}"),
            None => format!(" access=read_write value={value}"),
        };
        wait_until(&what, Duration::from_secs(20), || {
            line(name).ends_with(&end)
        });
        let parsed = parse_controls(&[line(name)]);
        let shown = |v: u32| Shown::Value(ControlValue::Manual(v));
        assert_eq!(parsed[0].value, shown(value), "{parsed:?}");
        assert_eq!(parsed[0].asked, asked.map(shown), "{parsed:?}");
    };
    wait_until("streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 30
    });
    // As configured.
    shows("exposure", ceiling, Some(12_000));
    // As set, and the answer to the set says the same.
    let answer = ask(&control, &format!("set {cam} exposure 157709 0"));
    assert!(
        answer[0].starts_with(&format!("applied exposure={ceiling} asked=157709 ")),
        "{answer:?}"
    );
    shows("exposure", ceiling, Some(157_709));
    // One the frame allows is what is in force, and nothing else is said.
    assert_eq!(ask(&control, &format!("set {cam} exposure 5000 0")), ["ok"]);
    shows("exposure", 5_000, None);
    service.shutdown();
}

#[test]
fn a_rate_above_the_mode_ceiling_is_answered_with_the_ceiling_and_the_status_says_why() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    // 240 fps is above both simulated modes (120 and 60 fps): the fastest candidate runs at its
    // ceiling, and the status says what was asked, what it gives and why.
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nwidth = 320\nheight = 40\nfps_milli = 240000\n\
         exposure_us = 5000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("camera 0 streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 30
    });
    let line = line_of(&control, cam).expect("listed");
    assert_eq!(field(&line, "requested"), Some("240000"), "{line}");
    assert_eq!(field(&line, "mode"), Some("0"), "{line}");
    assert_eq!(field(&line, "format"), Some("pRAA"), "{line}");
    assert_eq!(field(&line, "bits"), Some("10"), "{line}");
    assert_eq!(
        field(&line, "mode_reason"),
        Some("rate_clamped_to_ceiling"),
        "{line}"
    );
    let why = field(&line, "mode_text").expect("the mode's reason");
    assert!(why.contains("asked_240.000_fps"), "{line}");
    let achieved: u32 = field(&line, "achieved")
        .and_then(|v| v.parse().ok())
        .expect("the achieved rate");
    assert!(
        (100_000..240_000).contains(&achieved),
        "achieved {achieved}: {line}"
    );
    service.shutdown();
}

#[test]
fn a_native_camera_with_no_rate_asked_runs_its_mode_at_the_modes_own_rate() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    // No `fps_milli` (3A proof 2, Q7: the service refused a missing one): the chosen mode runs at
    // its own rate, its shortest frame, and the status says no rate was asked.
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nwidth = 320\nheight = 40\nexposure_us = 5000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("camera 0 streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 30
    });
    let line = line_of(&control, cam).expect("listed");
    assert_eq!(field(&line, "mode_reason"), Some("exact"), "{line}");
    let why = field(&line, "mode_text").expect("the mode's reason");
    assert!(why.contains("no_rate_asked"), "{line}");
    let achieved: u32 = field(&line, "achieved")
        .and_then(|v| v.parse().ok())
        .expect("the achieved rate");
    assert!(achieved > 0, "achieved {achieved}: {line}");
    service.shutdown();
}

#[test]
fn an_exposure_the_frame_cannot_hold_streams_clamped_with_the_reason_and_no_backoff() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    // 240 fps is past mode 0's ceiling, so the frame is its shortest (`mode0_shortest`). Its exposure
    // ceiling is (the frame - 25) lines of 9.1 us. The 10 ms asked is moved to it, and the
    // camera streams: a clamp is not a failure.
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nwidth = 320\nheight = 40\nfps_milli = 240000\n\
         exposure_us = 10000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("camera 0 streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 30
    });
    let line = line_of(&control, cam).expect("listed");
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(field(&line, "failures"), Some("0"), "{line}");
    assert_eq!(field(&line, "total_failures"), Some("0"), "{line}");
    assert_eq!(field(&line, "starts"), Some("1"), "{line}");
    assert_eq!(field(&line, "exposure_requested"), Some("10000"), "{line}");
    let (lines, ceiling) = mode0_shortest();
    let ceiling = ceiling.to_string();
    assert_eq!(
        field(&line, "exposure_applied"),
        Some(ceiling.as_str()),
        "{line}"
    );
    let why = field(&line, "exposure_clamp").expect("the clamp's reason");
    assert!(
        why.contains(&format!("the_frame_is_{lines}_lines")),
        "{line}"
    );
    assert!(why.contains(&format!("at_most_{ceiling}_us")), "{line}");
    // The frames show what was applied.
    let frame = ask(&control, &format!("frame {cam}"));
    assert_eq!(
        field(&frame[0], "exposure_us"),
        Some(ceiling.as_str()),
        "{frame:?}"
    );
    service.shutdown();
}

#[test]
fn a_set_past_the_frame_is_answered_ok_and_applied_clamped_with_the_reason() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nwidth = 320\nheight = 40\nfps_milli = 240000\n\
         exposure_us = 5000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("camera 0 streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 30
    });
    let line = line_of(&control, cam).expect("listed");
    assert_eq!(field(&line, "exposure_clamp"), Some("-"), "{line}");
    assert_eq!(field(&line, "exposure_applied"), Some("4996"), "{line}");

    // 20 ms, a few frames on: past the frame's ceiling. The answer is ok, not an error, and says
    // what was applied: the ceiling of the frame in force.
    let last: u64 = field(&line, "last_id")
        .and_then(|v| v.parse().ok())
        .expect("last_id");
    let frame = last + 30;
    let answer = ask(&control, &format!("set {cam} exposure 20000 {frame}"));
    assert_eq!(answer.len(), 2, "{answer:?}");
    assert!(
        answer[0].starts_with("applied exposure=")
            && answer[0].contains(" asked=20000 clamp=ceiling "),
        "{answer:?}"
    );
    assert_eq!(answer[1], "ok");
    wait_until("the clamp in status", Duration::from_secs(20), || {
        line_of(&control, cam).is_some_and(|l| field(&l, "exposure_requested") == Some("20000"))
    });
    let (_, ceiling) = mode0_shortest();
    let ceiling = ceiling.to_string();
    wait_until("the ceiling on frames", Duration::from_secs(20), || {
        ask(&control, &format!("frame {cam}"))
            .iter()
            .any(|l| field(l, "exposure_us") == Some(ceiling.as_str()))
    });
    let line = line_of(&control, cam).expect("listed");
    let (_, ceiling) = mode0_shortest();
    let ceiling = ceiling.to_string();
    assert_eq!(
        field(&line, "exposure_applied"),
        Some(ceiling.as_str()),
        "{line}"
    );
    assert!(
        field(&line, "exposure_clamp")
            .is_some_and(|c| c.contains(&format!("at_most_{ceiling}_us"))),
        "{line}"
    );
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(field(&line, "total_failures"), Some("0"), "{line}");
    service.shutdown();
}

#[test]
fn an_unknown_format_is_a_status_error_that_names_the_formats_the_modes_have() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    // The simulated modes are both 10-bit (pRAA): an 8-bit format is not among them.
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nformat = \"RGGB\"\nfps_milli = 60000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    // last_error is free text at the end of the line: everything after `last_error=`.
    let error_of = |line: &str| line.split_once("last_error=").map(|(_, e)| e.to_string());
    wait_until("camera 0's error", Duration::from_secs(20), || {
        line_of(&control, cam)
            .is_some_and(|l| error_of(&l).is_some_and(|e| e.contains("has format RGGB")))
    });
    let line = line_of(&control, cam).expect("listed");
    assert_ne!(state_of(&control, cam), "streaming", "{line}");
    assert!(
        error_of(&line).is_some_and(|e| e.contains("the modes have pRAA")),
        "{line}"
    );
    service.shutdown();
}

#[test]
fn a_camera_that_leaves_and_returns_is_served_again_with_capped_backoff() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let board = two_cameras();
    let lemnos = daemon(&lemnos_socket, &board);
    let recorder = Arc::new(Recorder::default());
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nfps_milli = 60000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, Arc::clone(&recorder), &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    let other = "lemnos:cam1-sensor";
    wait_until("both streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && state_of(&control, other) == "streaming"
    });

    // Camera 1 is stopped by hand, so only camera 0's waits are recorded below.
    assert_eq!(ask(&control, &format!("stop {other}")), vec!["ok"]);
    wait_until("camera 1 stopped", Duration::from_secs(5), || {
        state_of(&control, other) == "stopped"
    });

    // The camera leaves: lemnosd goes away.
    drop(lemnos);
    wait_until("camera 0 backing off", Duration::from_secs(20), || {
        recorder.waits().len() >= 7
    });
    let line = line_of(&control, cam).expect("listed");
    assert_eq!(field(&line, "state"), Some("backoff"), "{line}");
    assert!(
        field(&line, "last_error").is_some_and(|e| e != "-"),
        "{line}"
    );
    assert_eq!(state_of(&control, other), "stopped");

    // It comes back: the same socket, the same board.
    let _lemnos = daemon(&lemnos_socket, &board);
    wait_until("camera 0 served again", Duration::from_secs(30), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 0
    });
    let waits = recorder.waits();
    let want = [250u64, 500, 1000, 2000, 4000, 5000, 5000];
    let got: Vec<u64> = waits
        .iter()
        .take(want.len())
        .map(|d| d.as_millis() as u64)
        .collect();
    assert_eq!(got, want, "backoff waits: {waits:?}");
    assert!(
        waits.iter().all(|d| *d <= Duration::from_secs(5)),
        "{waits:?}"
    );

    // Camera 1 starts again by hand and serves.
    assert_eq!(ask(&control, &format!("start {other}")), vec!["ok"]);
    wait_until("camera 1 streaming again", Duration::from_secs(20), || {
        state_of(&control, other) == "streaming"
    });
    assert_eq!(copies(), 0, "frames were copied");
    service.shutdown();
}

#[test]
fn auto_off_is_a_configured_policy_and_a_manual_start_brings_the_camera_back() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let board = two_cameras();
    let lemnos = daemon(&lemnos_socket, &board);
    let recorder = Arc::new(Recorder::default());
    let cam = "lemnos:cam0-sensor";
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\nauto_off_after = 3\n\
         cameras = [\"{cam}\"]\n\
         [camera.\"{cam}\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, Arc::clone(&recorder), &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    wait_until("streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 0
    });

    // The camera leaves for good: three failures in a row turn it off, with two waits between.
    drop(lemnos);
    wait_until("camera off", Duration::from_secs(20), || {
        state_of(&control, cam) == "off"
    });
    let line = line_of(&control, cam).expect("listed");
    assert_eq!(field(&line, "failures"), Some("3"), "{line}");
    assert_eq!(
        recorder.waits(),
        vec![Duration::from_millis(250), Duration::from_millis(500)]
    );

    // Off stays off, however long the daemon is back: only a manual start brings it back.
    let _lemnos = daemon(&lemnos_socket, &board);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(state_of(&control, cam), "off");
    assert_eq!(ask(&control, &format!("start {cam}")), vec!["ok"]);
    wait_until(
        "streaming after a manual start",
        Duration::from_secs(20),
        || state_of(&control, cam) == "streaming",
    );
    service.shutdown();
}

#[test]
fn requests_are_checked_and_never_panic() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let service = start_service(
        &format!("socket_dir = \"{}\"\nscan_ms = 100\n", dir.path().display()),
        Arc::new(Recorder::default()),
        &lemnos_socket,
    );
    let control = service.control_socket().to_path_buf();
    assert_eq!(ask(&control, "list").last().map(String::as_str), Some("ok"));
    assert!(ask(&control, "nonsense")[0].starts_with("err"));
    assert!(ask(&control, "")[0].starts_with("err"));
    assert!(ask(&control, "set no-such exposure 1 2")[0].starts_with("err"));
    assert!(ask(&control, "set no-such bogus 1 2")[0].starts_with("err"));
    assert!(ask(&control, "set no-such exposure x 2")[0].starts_with("err"));
    assert!(ask(&control, "set no-such exposure 1 x")[0].starts_with("err"));
    assert!(ask(&control, "frame no-such")[0].starts_with("err"));
    let long_id = "x".repeat(300);
    assert!(ask(&control, &format!("start {long_id}"))[0].starts_with("err"));
    assert!(ask(&control, "a b c d e f g h i j")[0].starts_with("err"));
    // A line over the limit is refused and the connection is closed.
    let mut stream = UnixStream::connect(&control).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let big = format!("list {}\n", "y".repeat(1_000));
    stream.write_all(big.as_bytes()).expect("send");
    let mut answer = String::new();
    BufReader::new(stream)
        .read_line(&mut answer)
        .expect("answer");
    assert!(answer.starts_with("err"), "{answer}");
    // The service still answers.
    assert_eq!(ask(&control, "list").last().map(String::as_str), Some("ok"));
    service.shutdown();
}

// ---------------------------------------------------------------------------------------------
// Readers in other processes. The test binary runs itself as a reader (`reader_child`), one per
// camera, and each child reports on stdout what it received.

const CHILD_SOCKET: &str = "STYX_SERVICE_TEST_READER_SOCKET";
const CHILD_STOP: &str = "STYX_SERVICE_TEST_READER_STOP";

fn fnv(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Whether the producer has closed `socket` (a reader's end of its connection).
fn closed(socket: &UnixStream) -> bool {
    let Ok(mut other) = socket.try_clone() else {
        return true;
    };
    if other.set_nonblocking(true).is_err() {
        return true;
    }
    let mut byte = [0_u8; 1];
    let ended = matches!(other.read(&mut byte), Ok(0));
    let _ = other.set_nonblocking(false);
    ended
}

/// The child process: connects to the camera socket named in the environment, takes frames, and
/// reports each on stdout, until the file named in the environment exists (the parent makes it).
/// Connects again when the producer closes its connection. Does nothing when the environment does
/// not name a socket, so the normal test run passes it by.
#[test]
#[ignore = "a child role: its parent test runs it, with --ignored"]
fn reader_child() {
    let Ok(socket) = std::env::var(CHILD_SOCKET) else {
        return;
    };
    let stop = PathBuf::from(std::env::var(CHILD_STOP).expect("the stop file's path"));
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut reader: Option<Reader> = None;
    let mut told = false;
    while !stop.exists() && Instant::now() < deadline {
        let Some(current) = reader.as_mut() else {
            match UnixStream::connect(&socket)
                .and_then(|s| Reader::connect(s).map_err(|e| std::io::Error::other(e.to_string())))
            {
                Ok(connected) => {
                    println!("STYX CONNECTED");
                    reader = Some(connected);
                }
                Err(e) => {
                    if !told {
                        eprintln!("STYX reader child: connect {socket}: {e}");
                        told = true;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            continue;
        };
        match current.next_frame() {
            Ok(Some(frame)) => {
                let id = frame.lease().id();
                let meta = FrameMetadata::from_bytes(frame.user());
                let checksum = {
                    let read = frame.lease().read().expect("mapped for the CPU");
                    fnv(read.plane(0).expect("plane").data)
                };
                match meta {
                    Some(m) => println!(
                        "STYX FRAME id={id} exposure={} checksum={checksum:016x}",
                        m.exposure_us
                    ),
                    None => println!("STYX FRAME id={id} exposure=bad checksum={checksum:016x}"),
                }
            }
            Ok(None) => {
                if closed(current.socket()) {
                    println!("STYX CLOSED");
                    reader = None;
                } else {
                    let _ = current.wait(Some(Duration::from_millis(5)));
                }
            }
            Err(_) => {
                println!("STYX CLOSED");
                reader = None;
            }
        }
    }
    let copies: usize = copy_counters().iter().map(|c| c.copies()).sum();
    println!("STYX COPIES {copies}");
}

/// A reader child process and what it prints.
struct ChildReader {
    lines: Receiver<String>,
    child: Child,
    stop: PathBuf,
    lines_seen: Vec<String>,
}

impl ChildReader {
    fn spawn(dir: &Path, socket: &Path, name: &str) -> Self {
        let stop = dir.join(format!("{name}.stop"));
        let _ = std::fs::remove_file(&stop);
        let exe = std::env::current_exe().expect("the test binary");
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "--ignored",
                &own_test("reader_child"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_SOCKET, socket)
            .env(CHILD_STOP, &stop)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn a reader process");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            lines,
            child,
            stop,
            lines_seen: Vec::new(),
        }
    }

    /// Reads what the child has printed for up to `within`, keeping it. Its markers start with
    /// `STYX `; anything before that on the line (libtest's `test reader_child ... `) is dropped.
    fn pump(&mut self, within: Duration) {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left.max(Duration::from_millis(1))) {
                Ok(line) => {
                    if let Some(at) = line.find("STYX ") {
                        self.lines_seen.push(line[at + 5..].to_string());
                    }
                }
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
        }
    }

    fn has(&self, want: impl Fn(&str) -> bool) -> bool {
        self.lines_seen.iter().any(|l| want(l))
    }

    fn frames(&self) -> Vec<(u64, u32, u64)> {
        frame_lines(&self.lines_seen)
    }

    /// Tells the child to stop, and reads until it has reported its copies and exited.
    fn finish(&mut self) {
        let _ = std::fs::write(&self.stop, b"stop");
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline && !self.has(|l| l.starts_with("COPIES")) {
            self.pump(Duration::from_millis(100));
        }
    }
}

impl Drop for ChildReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn frame_lines(lines: &[String]) -> Vec<(u64, u32, u64)> {
    lines
        .iter()
        .filter_map(|l| l.strip_prefix("FRAME "))
        .filter_map(|rest| {
            let id = field(rest, "id")?.parse().ok()?;
            let exposure = field(rest, "exposure")?.parse().ok()?;
            let checksum = u64::from_str_radix(field(rest, "checksum")?, 16).ok()?;
            Some((id, exposure, checksum))
        })
        .collect()
}

/// The checksum of each frame each camera's outlet saw, by camera and frame id.
type Seen = Arc<Mutex<BTreeMap<(String, u64), u64>>>;

struct RecordingOutlet {
    camera: String,
    seen: Seen,
}

impl Outlet for RecordingOutlet {
    fn frame(&mut self, _camera: &str, lease: &FrameLease<FrameMetadata>) {
        let read = lease.read().expect("mapped for the CPU");
        let checksum = fnv(read.plane(0).expect("plane").data);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((self.camera.clone(), lease.id()), checksum);
    }
}

struct RecordingOutlets(Seen);

impl Outlets for RecordingOutlets {
    fn attach(&self, camera: &str) -> Box<dyn Outlet> {
        Box::new(RecordingOutlet {
            camera: camera.to_string(),
            seen: Arc::clone(&self.0),
        })
    }
}

fn start_recording_service(lemnos_socket: &Path, text: &str, seen: Seen) -> Service {
    let config = Config::parse(text).expect("config");
    let mut deps = deps(Arc::new(Recorder::default()), lemnos_socket);
    deps.outlets = Arc::new(RecordingOutlets(seen));
    Service::start(config, deps).expect("start the service")
}

#[test]
fn frames_reach_readers_in_other_processes_with_their_metadata_and_bytes() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let seen: Seen = Arc::new(Mutex::new(BTreeMap::new()));
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nfps_milli = 60000\nexposure_us = 10000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\nexposure_us = 10000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_recording_service(&lemnos_socket, &text, Arc::clone(&seen));
    let control = service.control_socket().to_path_buf();
    let cams = ["lemnos:cam0-sensor", "lemnos:cam1-sensor"];
    wait_until("both cameras streaming", Duration::from_secs(20), || {
        cams.iter().all(|c| state_of(&control, c) == "streaming")
    });

    let mut readers: Vec<ChildReader> = cams
        .iter()
        .enumerate()
        .map(|(i, c)| {
            ChildReader::spawn(
                dir.path(),
                &camera_socket(dir.path(), c),
                &format!("reader{i}"),
            )
        })
        .collect();
    wait_until("both readers connected", Duration::from_secs(30), || {
        for reader in readers.iter_mut() {
            reader.pump(Duration::from_millis(20));
        }
        readers.iter().all(|r| r.has(|l| l == "CONNECTED"))
    });
    for cam in cams {
        let line = line_of(&control, cam).expect("listed");
        assert_eq!(field(&line, "publish"), Some("publishing"), "{line}");
    }

    // A control request from here on: exposure 5 ms on camera 0 only, a few frames on.
    let last: u64 = field(&line_of(&control, cams[0]).expect("listed"), "last_id")
        .and_then(|v| v.parse().ok())
        .expect("last_id");
    let landing = last + 60;
    assert_eq!(
        ask(
            &control,
            &format!("set {} exposure 5000 {landing}", cams[0])
        ),
        vec!["ok"]
    );

    // Each reader takes frames until it has seen the change and some frames after it.
    wait_until(
        "camera 0's reader sees the change",
        Duration::from_secs(60),
        || {
            for reader in readers.iter_mut() {
                reader.pump(Duration::from_millis(20));
            }
            let cam0 = readers[0].frames();
            cam0.iter().any(|f| f.1 == 5_000) && cam0.iter().filter(|f| f.1 == 5_000).count() >= 60
        },
    );
    for reader in readers.iter_mut() {
        reader.finish();
    }
    let lines: Vec<Vec<String>> = readers.iter().map(|r| r.lines_seen.clone()).collect();

    let cam0 = frame_lines(&lines[0]);
    let cam1 = frame_lines(&lines[1]);
    assert!(cam0.len() >= 100, "camera 0 frames read: {}", cam0.len());
    assert!(cam1.len() >= 100, "camera 1 frames read: {}", cam1.len());
    for (cam, frames) in [("camera 0", &cam0), ("camera 1", &cam1)] {
        assert!(
            frames.windows(2).all(|w| w[0].0 < w[1].0),
            "{cam}: ids in order"
        );
    }
    for line in lines.iter().flatten().filter(|l| l.starts_with("COPIES")) {
        assert_eq!(line, "COPIES 0", "the reader process copied frames");
    }
    assert_eq!(
        lines
            .iter()
            .flatten()
            .filter(|l| l.starts_with("COPIES"))
            .count(),
        2,
        "both readers finished and reported"
    );

    // The metadata the readers decoded: camera 0 changes exposure from the landing frame on,
    // camera 1 never does.
    assert!(
        cam1.iter().all(|f| f.1 == 10_000),
        "camera 1 exposure: {cam1:?}"
    );
    assert!(
        cam0.iter().all(|f| f.1 == 10_000 || f.1 == 5_000),
        "camera 0: {cam0:?}"
    );
    let first_changed = cam0.iter().find(|f| f.1 == 5_000).map(|f| f.0);
    let first_changed = first_changed.expect("camera 0's readers saw the exposure change");
    assert!(
        first_changed >= landing,
        "changed at {first_changed}, asked for {landing}"
    );
    assert!(
        cam0.iter()
            .filter(|f| f.0 < first_changed)
            .all(|f| f.1 == 10_000),
        "exposure is 10000 before the change"
    );

    // The bytes: each reader's checksum for a frame is the checksum the service read for it.
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut matched = 0;
    for (cam, frames) in [(cams[0], &cam0), (cams[1], &cam1)] {
        for (id, _, checksum) in frames.iter() {
            if let Some(service) = seen.get(&(cam.to_string(), *id)) {
                assert_eq!(
                    service, checksum,
                    "{cam} frame {id}: the reader's bytes differ"
                );
                matched += 1;
            }
        }
    }
    assert!(matched >= 100, "matched {matched} frames by id");
    println!(
        "proof: readers_frames cam0={} cam1={} matched_bytes={matched} first_changed={first_changed} landing={landing} copies=0",
        cam0.len(),
        cam1.len()
    );
    let copies: usize = copy_counters().iter().map(|c| c.copies()).sum();
    assert_eq!(copies, 0, "the service copied frames");
    service.shutdown();
}

#[test]
fn a_camera_that_leaves_and_returns_is_read_again_by_its_reader() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let board = two_cameras();
    let lemnos = daemon(&lemnos_socket, &board);
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let recorder = Arc::new(Recorder::default());
    let config = Config::parse(&text).expect("config");
    let service =
        Service::start(config, deps(Arc::clone(&recorder), &lemnos_socket)).expect("start");
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming"
    });
    let mut reader = ChildReader::spawn(dir.path(), &camera_socket(dir.path(), cam), "reader");
    wait_until("the reader has frames", Duration::from_secs(30), || {
        reader.pump(Duration::from_millis(20));
        reader.frames().len() >= 20
    });

    // The camera leaves: lemnosd goes away. The service retries with backoff and its producer stays
    // attached meanwhile: the reader is NOT closed while the camera retries, and the status says so.
    drop(lemnos);
    wait_until("the camera retries", Duration::from_secs(30), || {
        line_of(&control, cam)
            .and_then(|l| field(&l, "producer").map(|p| p.starts_with("retrying:")))
            .unwrap_or(false)
    });
    let retry_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < retry_deadline {
        reader.pump(Duration::from_millis(20));
    }
    assert!(
        !reader.has(|l| l == "CLOSED"),
        "the reader stays attached while the camera retries"
    );
    // It comes back on new buffers: the old ring ends (CLOSED) and the reader connects again.
    let _lemnos = daemon(&lemnos_socket, &board);
    wait_until("the reader sees the close", Duration::from_secs(60), || {
        reader.pump(Duration::from_millis(20));
        reader.has(|l| l == "CLOSED")
    });
    let before = reader.frames().len();

    // The reader connects again and takes frames from the new pool.
    wait_until("the reader connects again", Duration::from_secs(60), || {
        reader.pump(Duration::from_millis(20));
        reader
            .lines_seen
            .iter()
            .filter(|l| *l == "CONNECTED")
            .count()
            >= 2
    });
    wait_until("frames after the return", Duration::from_secs(60), || {
        reader.pump(Duration::from_millis(20));
        reader.frames().len() >= before + 30
    });
    let frames = reader.frames();
    let after: Vec<u64> = frames[before..].iter().map(|f| f.0).collect();
    assert!(
        after.windows(2).all(|w| w[0] < w[1]),
        "ids in order after the return"
    );
    let status = line_of(&control, cam).expect("listed");
    assert_eq!(field(&status, "publish"), Some("publishing"), "{status}");
    println!(
        "proof: reader_return frames_before_close={before} frames_after_return={} connects=2 copies=0",
        frames.len() - before
    );
    reader.finish();
    assert!(
        reader.has(|l| l == "COPIES 0"),
        "the reader reported copies: {:?}",
        reader.lines_seen.last()
    );
    service.shutdown();
}

// ---------------------------------------------------------------------------------------------
// A reader that never answers its handshake.

type Times = Arc<Mutex<Vec<(u64, Instant)>>>;

struct TimedOutlet(Times);

impl Outlet for TimedOutlet {
    fn frame(&mut self, _camera: &str, lease: &FrameLease<FrameMetadata>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((lease.id(), Instant::now()));
    }
}

struct TimedOutlets(Times);

impl Outlets for TimedOutlets {
    fn attach(&self, _camera: &str) -> Box<dyn Outlet> {
        Box::new(TimedOutlet(Arc::clone(&self.0)))
    }
}

#[test]
fn a_reader_that_never_answers_does_not_stall_the_camera_and_is_dropped_at_the_timeout() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let times: Times = Arc::default();
    let cam = "lemnos:cam0-sensor";
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\ncameras = [\"{cam}\"]\n\
         [camera.\"{cam}\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let config = Config::parse(&text).expect("config");
    let mut deps = deps(Arc::new(Recorder::default()), &lemnos_socket);
    deps.outlets = Arc::new(TimedOutlets(Arc::clone(&times)));
    let service = Service::start(config, deps).expect("start the service");
    let control = service.control_socket().to_path_buf();
    wait_until("streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 50
    });

    // The stuck reader: it connects, is sent the offer, and never answers. It reads what it is
    // sent (so the offer does not just sit in a buffer) and waits to be closed.
    let socket = camera_socket(dir.path(), cam);
    let mut stuck = UnixStream::connect(&socket).expect("connect the stuck reader");
    stuck
        .set_read_timeout(Some(Duration::from_millis(50)))
        .expect("timeout");
    let connected = Instant::now();
    let deadline = connected + Duration::from_secs(20);
    let mut scratch = [0_u8; 4096];
    let closed_at = loop {
        assert!(
            Instant::now() < deadline,
            "the stuck reader was never dropped"
        );
        if let Ok(0) = stuck.read(&mut scratch) {
            break Instant::now();
        }
    };
    let window = closed_at - connected;

    // The camera kept publishing through the whole handshake window: no gap between frames longer
    // than 250 ms (a stall of the handshake would be a gap of about the timeout, 5 s).
    let frames: Vec<(u64, Instant)> = times
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .copied()
        .filter(|(_, at)| *at >= connected && *at <= closed_at)
        .collect();
    let largest_gap = frames
        .windows(2)
        .map(|w| w[1].1 - w[0].1)
        .max()
        .unwrap_or(Duration::MAX);
    assert!(
        window >= Duration::from_secs(4),
        "the window was {window:?}"
    );
    assert!(
        largest_gap < Duration::from_millis(250),
        "the camera stalled for {largest_gap:?} around the stuck reader"
    );
    assert!(
        frames.windows(2).all(|w| w[1].0 > w[0].0),
        "frame ids in order"
    );
    // Dropped at the handshake timeout (5 s), not before and not much after.
    assert!(
        window >= Duration::from_millis(4_500) && window <= Duration::from_secs(10),
        "the stuck reader was dropped after {window:?}"
    );
    println!(
        "proof: stuck_reader window={window:?} frames_in_window={} largest_gap={largest_gap:?}",
        frames.len()
    );

    // A reader that does answer connects after it, and takes frames.
    let mut reader = Reader::connect(UnixStream::connect(&socket).expect("connect"))
        .expect("the handshake completes");
    let until = Instant::now() + Duration::from_secs(20);
    let mut taken = 0;
    while taken < 5 && Instant::now() < until {
        match reader.next_frame().expect("not cut off") {
            Some(_) => taken += 1,
            None => {
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
        }
    }
    assert!(
        taken >= 5,
        "the reader after the stuck one got {taken} frames"
    );
    let status = line_of(&control, cam).expect("listed");
    assert_eq!(field(&status, "publish"), Some("publishing"), "{status}");
    service.shutdown();
}

#[test]
fn a_reader_that_never_lets_go_is_cut_off_for_the_reserve_and_the_camera_keeps_streaming() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let cam = "lemnos:cam0-sensor";
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\ncameras = [\"{cam}\"]\n\
         [camera.\"{cam}\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, Arc::new(Recorder::default()), &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    wait_until("streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 50
    });
    let socket = camera_socket(dir.path(), cam);

    // The hoarder takes all the frames the readers may hold (the pool's buffers less the reserve)
    // and never lets go. That is within its limit, so the producer's limit does not cut it off; the
    // camera needs its buffer when the first of them leaves the window.
    let hoard = {
        let status = line_of(&control, cam).expect("listed");
        let number = |key: &str| -> usize {
            field(&status, key)
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{key} in {status}"))
        };
        number("buffers") - number("reserve")
    };
    let mut hoarder = Reader::connect(UnixStream::connect(&socket).expect("connect"))
        .expect("the handshake completes");
    let mut held = Vec::new();
    let until = Instant::now() + Duration::from_secs(20);
    while held.len() < hoard {
        assert!(
            Instant::now() < until,
            "the hoarder took only {} frames",
            held.len()
        );
        match hoarder.next_frame().expect("not cut off yet") {
            Some(frame) => held.push(frame),
            None => {
                let _ = hoarder.wait(Some(Duration::from_millis(5)));
            }
        }
    }

    // The good reader takes every frame and lets go. It keeps going past the hoarder's cut: the
    // loop ends once it has taken thirty frames after the cut, and the camera has counted thirty
    // more frames since the cut was seen.
    let mut good = Reader::connect(UnixStream::connect(&socket).expect("connect"))
        .expect("the handshake completes");
    let until = Instant::now() + Duration::from_secs(20);
    let mut good_after_cut = 0_u64;
    let mut last_id = None;
    let mut cut_at: Option<u64> = None;
    while !(good_after_cut >= 30 && cut_at.is_some_and(|at| frames_of(&control, cam) >= at + 30)) {
        assert!(
            Instant::now() < until,
            "after the cut the good reader took {good_after_cut} frames (cut at {cut_at:?})"
        );
        match good.next_frame().expect("the good reader is never cut off") {
            Some(frame) => {
                let id = frame.lease().id();
                assert!(last_id.is_none_or(|last| id > last), "frame ids in order");
                last_id = Some(id);
                if cut_at.is_some() {
                    good_after_cut += 1;
                }
            }
            None => {
                let _ = good.wait(Some(Duration::from_millis(5)));
            }
        }
        if cut_at.is_none()
            && line_of(&control, cam).is_some_and(|line| field(&line, "reserve_cuts") == Some("1"))
        {
            cut_at = Some(frames_of(&control, cam));
        }
    }
    let cut_at = cut_at.expect("the cut was seen");

    // The camera streamed on through the cut, dropped nothing, and kept its reserve.
    let status = line_of(&control, cam).expect("listed");
    assert_eq!(field(&status, "publish"), Some("publishing"), "{status}");
    assert_eq!(field(&status, "publish_dropped"), Some("0"), "{status}");
    assert_eq!(field(&status, "reserve_cuts"), Some("1"), "{status}");
    // The status names the reader cut off: this process, with what it held and may hold.
    let cut = field(&status, "cut_reader")
        .and_then(styx_service::control::CutReader::parse)
        .unwrap_or_else(|| panic!("no reader named in {status}"));
    let room = hoard - 1;
    assert_eq!(
        (cut.ring.as_str(), cut.pid, cut.held, cut.room),
        (
            "raw",
            Some(std::process::id() as i32),
            hoard as u64,
            room as u64
        ),
        "{status}"
    );
    // A process is named after its program, cut to 15 letters.
    let exe = std::env::current_exe().expect("this program");
    let exe = exe.file_name().and_then(|n| n.to_str()).expect("its name");
    assert!(
        !cut.name.is_empty() && exe.starts_with(&cut.name),
        "{status}"
    );
    // The reader itself is told the number it may hold.
    let end = hoarder.next_frame().expect_err("cut off");
    assert!(
        hoarder
            .why(end)
            .contains(&format!("may hold {room} older than the newest")),
        "{}",
        hoarder.why(end)
    );
    let number = |key: &str| -> usize {
        field(&status, key)
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("{key} in {status}"))
    };
    let (keep, buffers, reserve) = (number("keep"), number("buffers"), number("reserve"));
    assert!(
        keep + reserve <= buffers,
        "keep {keep} + reserve {reserve} must fit in {buffers} buffers"
    );
    assert!(
        frames_of(&control, cam) >= cut_at + 30,
        "the camera's frame count kept rising through the cut"
    );

    // The hoarder reads the end, with the reason, and takes no more frames.
    match hoarder.next_frame() {
        Err(error) => assert_eq!(error, ReadError::Ended(StreamEnd::ConsumerFault)),
        Ok(_) => panic!("the hoarder was cut off, so it reads no frame"),
    }
    drop(held);
    service.shutdown();
}

/// A test of this file by its full name in the test binary: the file is one module of the crate's
/// test binary (tests/all.rs), so its tests' names start with the module's path.
fn own_test(name: &str) -> String {
    match module_path!().split_once("::") {
        Some((_, module)) => format!("{module}::{name}"),
        None => name.to_string(),
    }
}

/// The controls answer, read back with the client's parser.
fn controls_of(control: &Path, id: &str) -> styx_service::control::ControlsAnswer {
    let lines = ask(control, &format!("controls {id}"));
    assert_eq!(lines.last().map(String::as_str), Some("ok"), "{lines:?}");
    styx_service::control::parse_controls_answer(&lines)
}

fn controls_seq_of(control: &Path, id: &str) -> u64 {
    line_of(control, id)
        .and_then(|l| field(&l, "controls_seq").and_then(|v| v.parse().ok()))
        .expect("controls_seq")
}

#[test]
fn a_native_cameras_controls_are_its_modes_ranges_with_its_test_patterns_and_a_count() {
    use lemnos_contract_camera_sensor::fps_milli_of;
    use styx_select::{Access, Span};

    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nfps_milli = 60000\nexposure_us = 10000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, Arc::new(Recorder::default()), &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("camera 0 streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 10
    });

    // The double's modes: a 9.1 us line, exposure codes in sixteenths of a line from 16, frames up
    // to 52000 lines less a margin of 25, gain codes 16 (unity) to 255, linear.
    let us = |code: u64| u32::try_from((code * 9_100_000 + 8_000_000) / 16_000_000).expect("us");
    let lines_at = |milli: u32| {
        frame_length_for_fps_milli(9_100_000, 0, 1, u32::MAX, milli)
            .expect("a frame")
            .0
    };
    let exposure_max = |lines: u32| us(u64::from(lines - 25) << 4);

    let answer = controls_of(&control, cam);
    let names: Vec<&str> = answer.standard.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        ["exposure", "gain", "frame_rate", "h_flip", "v_flip"],
        "only what the camera has"
    );
    let h_flip = &answer.standard[3];
    assert_eq!(h_flip.range, Some(Span::Flag));
    assert_eq!(
        h_flip.default,
        Some(styx_service::control::Shown::Value(
            styx_controls::ControlValue::Flag(false)
        ))
    );
    assert_eq!(
        h_flip.value,
        styx_service::control::Shown::Value(styx_controls::ControlValue::Flag(false))
    );
    let v_flip = &answer.standard[4];
    assert_eq!(v_flip.range, Some(Span::Flag));
    assert_eq!(
        v_flip.value,
        styx_service::control::Shown::Value(styx_controls::ControlValue::Flag(false))
    );
    // Toggling sensor h_flip and v_flip updates the sensor, moves controls_seq, and reflects in controls.
    let seq_before_flip = controls_seq_of(&control, cam);
    assert_eq!(ask(&control, &format!("set {cam} h_flip on 0")), vec!["ok"]);
    assert_eq!(ask(&control, &format!("set {cam} v_flip on 0")), vec!["ok"]);
    wait_until(
        "flips reflected in metadata",
        Duration::from_secs(5),
        || {
            let a = controls_of(&control, cam);
            a.standard[3].value
                == styx_service::control::Shown::Value(styx_controls::ControlValue::Flag(true))
                && a.standard[4].value
                    == styx_service::control::Shown::Value(styx_controls::ControlValue::Flag(true))
        },
    );
    assert!(controls_seq_of(&control, cam) > seq_before_flip);
    assert_eq!(
        ask(&control, &format!("set {cam} h_flip off 0")),
        vec!["ok"]
    );
    assert_eq!(
        ask(&control, &format!("set {cam} v_flip off 0")),
        vec!["ok"]
    );
    let answer = controls_of(&control, cam);
    let exposure = &answer.standard[0];
    assert_eq!(exposure.unit.as_deref(), Some("us"));
    assert_eq!(
        exposure.range,
        Some(Span::Manual {
            min: us(16),
            max: exposure_max(52_000)
        })
    );
    assert_eq!(
        exposure.effective,
        Some((us(16), exposure_max(lines_at(60_000)))),
        "the ceiling of the frame in force"
    );
    assert_eq!(
        exposure.step, None,
        "the sensor steps in codes, not whole microseconds"
    );
    assert_eq!(exposure.auto, Some(false));
    assert_eq!(exposure.access, Access::ReadWrite);
    let gain = &answer.standard[1];
    assert_eq!(
        gain.range,
        Some(Span::Manual {
            min: 1000,
            max: 15_938
        })
    );
    assert_eq!(gain.step, None, "a code is 62.5 thousandths: no whole step");
    let rate = &answer.standard[2];
    let Some(Span::Manual { min, max }) = rate.range else {
        panic!("a frame-rate range: {rate:?}")
    };
    assert_eq!(min, fps_milli_of(9_100_000, 0, 52_000).expect("rate"));
    assert!(max >= 60_000, "the mode runs at 60 fps: {rate:?}");

    // The test patterns: human-readable menu labels (fallback "Off" / "Pattern N" when no tuning
    // provides sensor-specific names).
    assert_eq!(answer.device.len(), 1, "{:?}", answer.device);
    let pattern = &answer.device[0];
    assert_eq!(pattern.id, styx_select::NATIVE_TEST_PATTERN);
    assert_eq!(pattern.name, "test_pattern");
    assert_eq!(pattern.standard, None);
    assert_eq!(pattern.value, Some(0));
    assert_eq!(
        pattern
            .menu
            .iter()
            .map(|e| (e.value, e.label.clone()))
            .collect::<Vec<_>>(),
        (0..=i64::from(lemnos_camera_sim::synth::TEST_PATTERNS))
            .map(|v| {
                let label = if v == 0 {
                    "Off".to_string()
                } else {
                    format!("Pattern {v}")
                };
                (v, Some(label))
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(answer.seq, Some(controls_seq_of(&control, cam)));

    // A device set: one move of the count, and the new value on the next answer.
    let seq = controls_seq_of(&control, cam);
    assert_eq!(ask(&control, &format!("setd {cam} 0x1 2")), vec!["ok"]);
    assert_eq!(controls_seq_of(&control, cam), seq + 1, "one move per set");
    let got = ask(&control, &format!("getd {cam} 1"));
    let parsed = styx_service::control::parse_controls_answer(&got);
    assert_eq!(parsed.device[0].value, Some(2), "{got:?}");
    let refused = ask(&control, &format!("setd {cam} 0x1 9"));
    assert_eq!(refused, vec!["err NoEntry { value: 9 }"]);
    assert!(
        ask(&control, &format!("setd {cam} 0x77 1"))[0]
            .starts_with("err the camera has no device control")
    );

    // Refusals carry the camera's own numbers, and a control it does not have is named. Past the
    // frame's ceiling but inside the camera's range is taken (the sensor clamps it, and says so).
    let ceiling = exposure_max(52_000);
    assert_eq!(
        ask(&control, &format!("set {cam} exposure {} 0", ceiling + 1)),
        vec![format!(
            "err OutOfRange {{ min: {}, max: {ceiling}, value: {} }}",
            us(16),
            ceiling + 1
        )]
    );
    assert_eq!(
        ask(&control, &format!("set {cam} gain 16000 0")),
        vec!["err OutOfRange { min: 1000, max: 15938, value: 16000 }"],
        "the sensor's top code, not the generic 16x"
    );
    assert_eq!(
        ask(&control, &format!("set {cam} brightness 500 0")),
        vec!["err the camera has no control brightness"]
    );

    // A slower frame rate moves exposure's ceiling, and the count with it.
    let seq = controls_seq_of(&control, cam);
    assert_eq!(
        ask(&control, &format!("set {cam} frame_rate 30000 0")),
        vec!["ok"]
    );
    wait_until(
        "exposure's ceiling at 30 fps",
        Duration::from_secs(20),
        || {
            controls_of(&control, cam).standard[0].effective
                == Some((us(16), exposure_max(lines_at(30_000))))
        },
    );
    assert!(controls_seq_of(&control, cam) > seq);
    service.shutdown();
}

/// Counts the times each lister was asked, over the real native lister.
#[derive(Debug)]
struct Counted {
    daemon: Arc<styx_service::Daemon>,
    native: std::sync::atomic::AtomicU64,
    libcamera: std::sync::atomic::AtomicU64,
    v4l2: std::sync::atomic::AtomicU64,
}

impl Counted {
    fn asked(n: &std::sync::atomic::AtomicU64) -> u64 {
        n.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn ask(n: &std::sync::atomic::AtomicU64) {
        n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl styx_select::listing::NativeLister for Counted {
    fn list_native(&self) -> Result<Vec<Listed>, ListError> {
        Self::ask(&self.native);
        self.daemon.list_native()
    }
}

impl LibcameraLister for Counted {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Self::ask(&self.libcamera);
        Ok(Vec::new())
    }
}

impl V4l2Lister for Counted {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Self::ask(&self.v4l2);
        Ok(Vec::new())
    }
}

/// Runs a service on `extra` config lines until its native lister was asked 20 times (20 scans),
/// and gives the counts back.
fn scans_of(extra: &str) -> Arc<Counted> {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let counted = Arc::new(Counted {
        daemon: Arc::new(styx_service::Daemon::new(&lemnos_socket)),
        native: Default::default(),
        libcamera: Default::default(),
        v4l2: Default::default(),
    });
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 10\n{extra}",
        dir.path().display(),
        lemnos_socket.display()
    );
    let deps = Deps {
        clock: Arc::new(Recorder::default()),
        listers: Listers {
            native: counted.clone(),
            libcamera: counted.clone(),
            v4l2: counted.clone(),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(Config::parse(&text).expect("config"), deps).expect("start");
    wait_until("20 scans", Duration::from_secs(20), || {
        Counted::asked(&counted.native) >= 20
    });
    drop(service);
    counted
}

#[test]
fn a_lemnos_board_lists_only_native_cameras_on_one_kept_connection() {
    // Default with `lemnos_socket`: the V4L2 lister (which opens every /dev/video* node) and the
    // libcamera lister never run, and the daemon sees one lister connection over every scan.
    let counted = scans_of("");
    assert_eq!(Counted::asked(&counted.v4l2), 0, "the V4L2 lister ran");
    assert_eq!(
        Counted::asked(&counted.libcamera),
        0,
        "the libcamera lister ran"
    );
    assert_eq!(
        counted.daemon.connects(),
        1,
        "lister connections over 20 scans"
    );

    // `force = "native"` lists native only, whatever else is set.
    let forced = scans_of("force = \"native\"\n");
    assert_eq!(Counted::asked(&forced.v4l2), 0);
    assert_eq!(Counted::asked(&forced.libcamera), 0);

    // Named backends are the ones asked.
    let named = scans_of("backends = [\"native\", \"v4l2\"]\n");
    assert!(
        Counted::asked(&named.v4l2) >= 20,
        "the V4L2 lister is asked when named"
    );
    assert_eq!(Counted::asked(&named.libcamera), 0);
    assert_eq!(named.daemon.connects(), 1);
}

#[test]
fn native_and_v4l2_usb_camera_discover_and_hotplug_simultaneously() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use styx_native_run::SystemClock;
    use styx_select::listing::{Anchor, Backend};
    use styx_service::Nothing;

    struct ToggleUsb {
        plugged: Arc<AtomicBool>,
    }

    impl V4l2Lister for ToggleUsb {
        fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
            if !self.plugged.load(Ordering::Acquire) {
                return Ok(Vec::new());
            }
            Ok(vec![Listed {
                key: "/dev/video-nonexistent-test".to_string(),
                anchors: vec![
                    Anchor::Usb {
                        port: "xhci-hcd.0-1".to_string(),
                        ids: None,
                    },
                    Anchor::VideoNode(PathBuf::from("/dev/video-nonexistent-test")),
                ],
                virtual_node: false,
            }])
        }
    }

    let dir = tempfile::tempdir().expect("dir");
    let lemnos = dir.path().join("lemnos.sock");
    let _daemon = daemon(&lemnos, "");
    let plugged = Arc::new(AtomicBool::new(false));
    let text = format!(
        "socket_dir = \"{}\"\n\
         lemnos_socket = \"{}\"\n\
         backends = [\"native\", \"v4l2\"]\n\
         scan_ms = 20\n\
         [camera.\"lemnos:cam0-sensor\"]\n\
         force = \"native\"\n\
         width = 320\n\
         height = 40\n",
        dir.path().display(),
        lemnos.display(),
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(styx_service::Daemon::new(lemnos)),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(ToggleUsb {
                    plugged: Arc::clone(&plugged),
                }),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start");

    // 1. Native CSI camera streams while no USB camera is plugged yet.
    wait_until("native cam0 streaming", Duration::from_secs(10), || {
        service.statuses().iter().any(|s| {
            s.id == "lemnos:cam0-sensor" && s.owner == Some(Backend::Native) && s.frames >= 1
        })
    });
    assert!(
        service.scan_errors().is_empty(),
        "{}",
        service.scan_errors()
    );

    // 2. Hot-plug USB UVC camera: selected as V4L2 without disturbing native cam0.
    plugged.store(true, Ordering::Release);
    wait_until(
        "usb camera discovered as v4l2",
        Duration::from_secs(10),
        || {
            service
                .statuses()
                .iter()
                .any(|s| s.id == "usb:xhci-hcd.0-1" && s.owner == Some(Backend::V4l2))
        },
    );
    assert!(
        service.scan_errors().is_empty(),
        "{}",
        service.scan_errors()
    );

    // Native camera still streaming cleanly alongside the V4L2 camera.
    let cam0_frames = service
        .statuses()
        .iter()
        .find(|s| s.id == "lemnos:cam0-sensor")
        .expect("cam0")
        .frames;
    wait_until(
        "native cam0 keeps streaming",
        Duration::from_secs(10),
        || {
            service
                .statuses()
                .iter()
                .find(|s| s.id == "lemnos:cam0-sensor")
                .is_some_and(|s| s.frames > cam0_frames)
        },
    );

    // 3. Unplug USB camera: selection clears cleanly while native cam0 continues.
    plugged.store(false, Ordering::Release);
    wait_until(
        "usb camera absent after unplug",
        Duration::from_secs(10),
        || {
            service
                .statuses()
                .iter()
                .find(|s| s.id == "usb:xhci-hcd.0-1")
                .is_some_and(|s| s.reason.is_none())
        },
    );

    service.shutdown();
}

/// A `controls` line's `key=lo..hi` span.
fn span(line: &str, key: &str) -> Option<(u32, u32)> {
    let (lo, hi) = field(line, key)?.split_once("..")?;
    Some((lo.parse().ok()?, hi.parse().ok()?))
}

/// One `set`, with the time it took to answer. Every answer comes within the control socket's
/// own wait (2 s) and some slack, and is `ok` or a named `err`: never "did not answer".
fn timed_set(control: &Path, cam: &str, name: &str, value: u64) -> Vec<String> {
    let started = Instant::now();
    let answer = ask(control, &format!("set {cam} {name} {value} 0"));
    let took = started.elapsed();
    assert!(
        took < Duration::from_millis(2_500),
        "set {name} {value} answered in {took:?}: {answer:?}"
    );
    let last = answer.last().map(String::as_str).unwrap_or("");
    assert!(
        last == "ok" || (last.starts_with("err ") && !last.contains("did not answer")),
        "set {name} {value}: {answer:?}"
    );
    answer
}

/// The Raze #2 hang (2026-12-10) as a sweep: every numeric control of a native camera, in each of
/// its modes, with the stream running: its lowest and highest effective value, past its effective
/// bound (applied at the bound, and the answer says so), past its range (refused), and a fast run
/// of changes. Each call answers in time, what was set reads back, and frames keep coming.
#[test]
fn every_control_at_its_bounds_past_them_and_in_a_fast_run_answers_in_time_reads_back_and_frames_flow()
 {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\n\
         exposure_us = 5000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("camera 0 streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 30
    });
    let modes: Vec<String> = ask(&control, &format!("modes {cam}"))
        .into_iter()
        .filter_map(|l| {
            let mut words = l.split_ascii_whitespace();
            (words.next() == Some("mode")).then(|| words.nth(1).map(str::to_string))?
        })
        .collect();
    assert!(!modes.is_empty(), "the camera lists its modes");
    for size in &modes {
        let switched = ask(&control, &format!("mode {cam} {size}"));
        assert_eq!(
            switched.last().map(String::as_str),
            Some("ok"),
            "{size}: {switched:?}"
        );
        wait_until(
            &format!("{size} streaming"),
            Duration::from_secs(20),
            || state_of(&control, cam) == "streaming",
        );
        let lines = ask(&control, &format!("controls {cam}"));
        let line = |name: &str| {
            lines
                .iter()
                .find(|l| l.starts_with(&format!("control {name} ")))
                .cloned()
                .unwrap_or_else(|| panic!("{size}: no control {name}: {lines:?}"))
        };
        for (name, applied_key) in [
            ("exposure", "exposure_applied"),
            ("gain", "gain_applied"),
            ("frame_rate", "achieved"),
        ] {
            let spec = line(name);
            let (range_lo, range_hi) = span(&spec, "range").expect("a range");
            let (lo, hi) = span(&spec, "effective").expect("an effective range");
            let reads_back = |value: u32| {
                // Within one line of exposure, one gain code, or 1 % of a rate.
                let near = |got: u32| {
                    let slack = (value / 100).max(match name {
                        "exposure" => 20,
                        "gain" => 70,
                        _ => 1,
                    });
                    got.abs_diff(value) <= slack
                };
                wait_until(
                    &format!("{size}: {name} {value} reads back"),
                    Duration::from_secs(10),
                    || {
                        line_of(&control, cam)
                            .and_then(|l| field(&l, applied_key).and_then(|v| v.parse().ok()))
                            .is_some_and(near)
                    },
                );
            };
            for value in [lo, hi] {
                let answer = timed_set(&control, cam, name, u64::from(value));
                assert_eq!(answer, ["ok"], "{size}: {name} {value}");
                reads_back(value);
            }
            if hi < range_hi {
                let past = hi
                    .saturating_add(1)
                    .max(range_hi.min(hi.saturating_mul(30)));
                let answer = timed_set(&control, cam, name, u64::from(past));
                assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");
                assert!(
                    answer[0]
                        .starts_with(&format!("applied {name}={hi} asked={past} clamp=ceiling")),
                    "{size}: {name} {past} past the effective {hi}: {answer:?}"
                );
                reads_back(hi);
            }
            if lo > range_lo {
                let answer = timed_set(&control, cam, name, u64::from(range_lo));
                assert!(
                    answer[0]
                        .starts_with(&format!("applied {name}={lo} asked={range_lo} clamp=floor")),
                    "{size}: {name} {range_lo} under the effective {lo}: {answer:?}"
                );
            }
            let answer = timed_set(&control, cam, name, u64::from(range_hi) + 1);
            assert!(
                answer.last().is_some_and(|l| l.starts_with("err ")),
                "{size}: {name} past its range is refused: {answer:?}"
            );
            // A fast run: 40 changes back to back across the effective range.
            let frames_before = frames_of(&control, cam);
            for k in 0..40u32 {
                let value = lo + (hi - lo) / 40 * k;
                timed_set(&control, cam, name, u64::from(value));
            }
            let end = (lo + hi) / 2;
            assert_eq!(timed_set(&control, cam, name, u64::from(end)), ["ok"]);
            reads_back(end);
            wait_until(
                &format!("{size}: frames keep coming after {name}"),
                Duration::from_secs(10),
                || frames_of(&control, cam) > frames_before + 10,
            );
            if name == "frame_rate" {
                assert_eq!(timed_set(&control, cam, name, u64::from(hi)), ["ok"]);
            }
        }
        let line = line_of(&control, cam).expect("listed");
        assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
        assert_eq!(field(&line, "health"), Some("healthy"), "{line}");
    }
    service.shutdown();
}

/// The keys of an answer line's `key=value` words, as `answer <what> key=<key>` items.
fn keys_of(what: &str, line: &str, items: &mut std::collections::BTreeSet<String>) {
    for word in line.split_ascii_whitespace() {
        if let Some((key, _)) = word.split_once('=')
            && !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            items.insert(format!("answer {what} key={key}"));
        }
    }
}

/// `<major>.<minor>`.
fn ipc_version(text: &str) -> (u16, u16) {
    let (major, minor) = text.split_once('.').expect("major.minor");
    (major.parse().expect("major"), minor.parse().expect("minor"))
}

/// styx-ipc: the inter-process surface (the control socket's requests and answers, the frame
/// sockets, their state pages, the metadata record) as this build has it. The version is the same
/// in the control socket's answers, `styx_socket::IPC_VERSION` and the C header.
///
/// Until a release, the version does not move (the user's ruling, 2026-12-09: nothing is
/// released): a change to the surface updates `tests/styx-ipc.surface` in the same commit
/// (`STYX_IPC_WRITE=1`), and the test fails only when the two differ. A release keeps its surface
/// as `tests/styx-ipc.released`; from then, a removed or changed item since the release without a
/// major bump fails, and an added one without a minor bump.
#[test]
fn the_ipc_surface_is_held_and_its_version_agrees_everywhere() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let _lemnos = daemon(&lemnos_socket, &two_cameras());
    let recorder = Arc::new(Recorder::default());
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"lemnos:cam0-sensor\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\n\
         [camera.\"lemnos:cam1-sensor\"]\nfps_milli = 60000\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, recorder, &lemnos_socket);
    let control = service.control_socket().to_path_buf();
    let cam = "lemnos:cam0-sensor";
    wait_until("camera 0 streaming", Duration::from_secs(20), || {
        state_of(&control, cam) == "streaming" && frames_of(&control, cam) > 5
    });

    // The version, as the control socket, the crate and the C header say it.
    let version = ask(&control, "version");
    assert_eq!(
        version.last().map(String::as_str),
        Some("ok"),
        "{version:?}"
    );
    let said = field(&version[0], "styx-ipc").expect("styx-ipc in version");
    assert_eq!(said, styx_socket::IPC_VERSION);
    assert_eq!(
        ipc_version(said),
        (styx_socket::IPC_MAJOR, styx_socket::IPC_MINOR)
    );
    let list = ask(&control, "list");
    assert_eq!(field(&list[0], "ipc"), Some(said), "{}", list[0]);
    let header = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../bridge/capi/include/styx.h"
    ))
    .expect("styx.h");
    let define = |name: &str| {
        header
            .lines()
            .find_map(|l| l.strip_prefix(&format!("#define {name} ")))
            .unwrap_or_else(|| panic!("{name} in styx.h"))
            .trim()
            .to_string()
    };
    assert_eq!(define("STYX_IPC_MAJOR"), styx_socket::IPC_MAJOR.to_string());
    assert_eq!(define("STYX_IPC_MINOR"), styx_socket::IPC_MINOR.to_string());
    assert_eq!(define("STYX_IPC_VERSION"), format!("\"{said}\""));

    // The surface of this build.
    let mut items = std::collections::BTreeSet::new();
    items.extend(styx_socket::ipc_wire_surface());
    items.insert(format!(
        "metadata wire_version={}",
        styx_controls::WIRE_VERSION
    ));
    items.insert(format!("metadata bytes={}", styx_controls::WIRE_BYTES));
    for (verb, args) in [
        ("version", ""),
        ("help", ""),
        ("list", ""),
        ("controls", " nosuch"),
        ("frame", " nosuch"),
        ("tone", " nosuch"),
        ("modes", " nosuch"),
        ("getd", " nosuch 0x1"),
        ("setd", " nosuch 0x1 0"),
        ("isp", " nosuch a=b"),
        ("set_preview", " nosuch"),
        ("mode", " nosuch 1x1"),
        ("mode", " nosuch 1x1 pRAA"),
        ("start", " nosuch"),
        ("stop", " nosuch"),
        ("phase", " nosuch off"),
        ("phase", " nosuch 1 2"),
        ("set", " nosuch exposure 1 0"),
    ] {
        let answer = ask(&control, &format!("{verb}{args}"));
        if !answer[0].starts_with("err unknown request") {
            items.insert(format!(
                "request {verb} words={}",
                args.split_ascii_whitespace().count()
            ));
        }
    }
    keys_of("version", &version[0], &mut items);
    keys_of("list control", &list[0], &mut items);
    let camera = line_of(&control, cam).expect("listed");
    keys_of("list camera", &camera, &mut items);
    for line in ask(&control, &format!("controls {cam}")) {
        if line.starts_with("control ") {
            keys_of("controls control", &line, &mut items);
        }
    }
    for line in ask(&control, &format!("modes {cam}")) {
        if line.starts_with("mode ") {
            keys_of("modes mode", &line, &mut items);
        }
    }
    keys_of(
        "frame",
        &ask(&control, &format!("frame {cam}"))[0],
        &mut items,
    );
    let applied = ask(&control, &format!("set {cam} exposure 400000 0"));
    assert!(applied[0].starts_with("applied "), "{applied:?}");
    keys_of("set applied", &applied[0], &mut items);
    service.shutdown();

    // Against the surface held now (`tests/styx-ipc.surface`): every change to the surface updates
    // it in the same commit (`STYX_IPC_WRITE=1`). Nothing is released, so the version does not
    // move. From the first release, the released surface is kept beside it
    // (`tests/styx-ipc.released`), and the bump rules hold against that.
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");
    let surface_text = |version: &str| {
        let mut text = format!("styx-ipc {version}\n");
        for item in &items {
            text.push_str(item);
            text.push('\n');
        }
        text
    };
    let current = format!("{dir}/styx-ipc.surface");
    if std::env::var_os("STYX_IPC_WRITE").is_some() {
        std::fs::write(&current, surface_text(styx_socket::IPC_VERSION))
            .expect("write the surface");
    }
    let read = |path: &str| {
        let text = std::fs::read_to_string(path).ok()?;
        let mut lines = text.lines();
        let version = ipc_version(
            lines
                .next()
                .and_then(|l| l.strip_prefix("styx-ipc "))
                .expect("a held surface's first line names its version"),
        );
        let held: std::collections::BTreeSet<String> = lines.map(str::to_string).collect();
        Some((version, held))
    };
    let now = (styx_socket::IPC_MAJOR, styx_socket::IPC_MINOR);
    let (held_version, held) = read(&current).expect("tests/styx-ipc.surface");
    let removed: Vec<&String> = held.difference(&items).collect();
    let added: Vec<&String> = items.difference(&held).collect();
    println!(
        "styx-ipc checked: {}.{} ({} items; against the held surface: {} removed or changed, {} \
         added)",
        now.0,
        now.1,
        items.len(),
        removed.len(),
        added.len()
    );
    assert_eq!(now, held_version, "the held surface names another version");
    assert!(
        removed.is_empty() && added.is_empty(),
        "the surface changed: update tests/styx-ipc.surface in the same commit \
         (STYX_IPC_WRITE=1).\nremoved or changed: {removed:#?}\nadded: {added:#?}"
    );

    // The promise, once a release exists: against the released surface.
    if let Some((released_version, released)) = read(&format!("{dir}/styx-ipc.released")) {
        let removed: Vec<&String> = released.difference(&items).collect();
        let added: Vec<&String> = items.difference(&released).collect();
        println!(
            "styx-ipc checked against the released {}.{}: {} removed or changed, {} added",
            released_version.0,
            released_version.1,
            removed.len(),
            added.len()
        );
        if !removed.is_empty() {
            assert!(
                now.0 > released_version.0,
                "styx-ipc {}.{}: removed or changed since the release without a major bump: \
                 {removed:#?}",
                now.0,
                now.1
            );
        } else if !added.is_empty() {
            assert!(
                now.0 > released_version.0
                    || (now.0 == released_version.0 && now.1 > released_version.1),
                "styx-ipc {}.{}: added since the release without a minor bump: {added:#?}",
                now.0,
                now.1
            );
        }
    }
}

/// A camera's socket is made before the camera can start, so a camera whose status says it is
/// publishing has one to connect to. (Made on a thread of its own, it could come after: a reader
/// on a loaded machine was told `publishing` and found no socket.)
#[test]
fn a_cameras_socket_is_there_before_the_camera_starts() {
    let dir = test_dir();
    let lemnos_socket = dir.path().join("lemnos.sock");
    let cameras: Vec<String> = (0..20).map(|n| format!("lemnos:cam{n}-sensor")).collect();
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\ncameras = {cameras:?}\n",
        dir.path().display(),
        lemnos_socket.display()
    );
    let service = start_service(&text, Arc::new(Recorder::default()), &lemnos_socket);
    let missing: Vec<&String> = cameras
        .iter()
        .filter(|id| !camera_socket(dir.path(), id).exists())
        .collect();
    assert!(missing.is_empty(), "no socket yet for {missing:?}");
    service.shutdown();
}
