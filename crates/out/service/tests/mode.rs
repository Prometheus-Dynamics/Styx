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
