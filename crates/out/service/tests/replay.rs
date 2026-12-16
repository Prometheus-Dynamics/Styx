//! A recording served as a camera (`replay`, the `replay` feature): its frames reach the outlet and
//! a reader on the camera's socket with their bytes and metadata as recorded, restamped from id 0
//! on the service's clock with their recorded spacing, and paced to it. The end stops the camera,
//! a manual `start` plays it again, and with `replay_repeat` it plays on without a gap, its ids
//! and times carrying on. A file that cannot be read backs off like any failing camera.

#![cfg(feature = "replay")]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use styx_controls::{ControlValue, FrameMetadata};
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FrameLease, FramePool, packed_layouts};
use styx_native_run::SystemClock;
use styx_record::{Recorder, RecordingHeader};
use styx_select::listing::{LibcameraLister, ListError, Listed, NativeLister, V4l2Lister};
use styx_service::control::{ControlsAnswer, Shown, parse_controls_answer, parse_mode_line};
use styx_service::{Config, Deps, Listers, Outlet, Outlets, Service, camera_socket};
use styx_socket::Reader;

const FRAMES: u64 = 5;
const SPACING_NS: u64 = 20_000_000;
const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
const CAM: &str = "replayed";

/// No backend lists anything: the only camera is the recording.
#[derive(Debug)]
struct Nothing;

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

impl V4l2Lister for Nothing {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

/// What the outlet saw of one frame: its id, time, first byte, exposure, and when it came (on
/// `CLOCK_MONOTONIC`, the clock its time is stamped on).
#[derive(Debug, Clone, Copy)]
struct Seen {
    id: u64,
    ns: u64,
    first_byte: u8,
    exposure_us: u32,
    at_ns: u64,
}

type Log = Arc<Mutex<Vec<Seen>>>;

struct Logged(Log);

impl Outlet for Logged {
    fn frame(&mut self, _camera: &str, lease: &FrameLease<FrameMetadata>) {
        let first_byte = lease.read().expect("readable").bytes()[0];
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen {
                id: lease.id(),
                ns: lease.timestamp_ns(),
                first_byte,
                exposure_us: lease.meta().exposure_us,
                at_ns: styx_socket::clock_ns(),
            });
    }
}

struct LogAll(Log);

impl Outlets for LogAll {
    fn attach(&self, _camera: &str) -> Box<dyn Outlet> {
        Box::new(Logged(Arc::clone(&self.0)))
    }
}

/// Writes a recording of `FRAMES` GREY frames to `path`: ids from 100, 20 ms apart, frame `i`
/// filled with byte `i + 1` and exposure `1000 + i`.
fn write_recording(path: &Path) {
    write_recording_of(path, WIDTH, HEIGHT);
}

fn write_recording_of(path: &Path, width: u32, height: u32) {
    let code = FourCc::GREY;
    let layouts = packed_layouts(code, width, height, None, None).expect("layouts");
    let format = MediaFormat::with_defaults(code, Resolution::new(width, height).expect("size"));
    let span = layouts.span().expect("span");
    let header = RecordingHeader {
        device: "test".into(),
        keys: Vec::new(),
        backend: "test".into(),
        format,
        interval: None,
        payload: span as u64,
    };
    let pool: FramePool<FrameMetadata> =
        FramePool::host(2, BufferSize::new(span, 0)).expect("pool");
    let mut recorder = Recorder::create(path, &header).expect("recorder");
    for i in 0..FRAMES {
        let entry = FrameEntry::new(100 + i, 5_000_000_000 + i * SPACING_NS, format, layouts);
        let mut lease = pool.acquire(entry).expect("a buffer");
        lease.write().expect("writable").bytes()[..span].fill(i as u8 + 1);
        lease.meta_mut().expect("meta").exposure_us = 1_000 + i as u32;
        recorder.record(&lease).expect("record");
    }
    recorder.finish().expect("finish");
}

fn start(dir: &Path, camera: &str, log: &Log) -> Service {
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\n[camera.{CAM}]\n{camera}",
        dir.display()
    );
    let config = Config::parse(&text).expect("config");
    let deps = Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native: Arc::new(Nothing),
            libcamera: Arc::new(Nothing),
            v4l2: Arc::new(Nothing),
        },
        outlets: Arc::new(LogAll(Arc::clone(log))),
    };
    Service::start(config, deps).expect("start the service")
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

fn status(control: &Path) -> String {
    ask(control, "list")
        .into_iter()
        .find(|l| l.split_ascii_whitespace().nth(1) == Some(CAM))
        .expect("the replayed camera is listed")
}

fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_ascii_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn seen(log: &Log) -> Vec<Seen> {
    log.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The frames of one play, as recorded but restamped: ids from `first_id`, 20 ms apart from the
/// first one's time, each frame's bytes and metadata its recorded ones.
fn check_play(play: &[Seen], first_id: u64) {
    let ns0 = play[0].ns;
    for (k, frame) in play.iter().enumerate() {
        let i = (frame.id - first_id) % FRAMES;
        assert_eq!(
            frame.id,
            first_id + k as u64,
            "ids in order from {first_id}"
        );
        assert_eq!(
            frame.ns,
            ns0 + k as u64 * SPACING_NS,
            "the recorded spacing"
        );
        assert_eq!(
            frame.first_byte,
            i as u8 + 1,
            "frame {}: its bytes",
            frame.id
        );
        assert_eq!(
            frame.exposure_us,
            1_000 + i as u32,
            "frame {}: its metadata",
            frame.id
        );
    }
    // Paced: no frame is handed out before its time. Each is due at its own stamp, so a late one
    // does not delay the next; only this bound holds under load.
    for frame in play {
        assert!(
            frame.at_ns >= frame.ns,
            "frame {} came {} ns before its time",
            frame.id,
            frame.ns - frame.at_ns
        );
    }
}

#[test]
fn a_recording_is_served_as_a_camera_stops_at_its_end_and_plays_again_on_start() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let file = dir.path().join("cam.styxrec");
    write_recording(&file);
    let log: Log = Arc::default();
    let opened_ns = styx_socket::clock_ns();
    let service = start(
        dir.path(),
        &format!("replay = \"{}\"\n", file.display()),
        &log,
    );
    let control = service.control_socket().to_path_buf();

    wait_until("the recording's end", || {
        field(&status(&control), "state") == Some("stopped")
    });
    let line = status(&control);
    assert_eq!(field(&line, "owner"), Some("replay"), "{line}");
    let first = seen(&log);
    assert_eq!(first.len() as u64, FRAMES, "every recorded frame, once");
    check_play(&first, 0);
    let now_ns = styx_socket::clock_ns();
    assert!(
        (opened_ns..now_ns).contains(&first[0].ns),
        "the first frame is stamped on the service's clock, at the open"
    );

    // Controls are refused by name; the camera does not fail for it.
    let refused = ask(&control, &format!("set {CAM} exposure 5000 0"));
    assert!(
        refused.last().is_some_and(|l| l.starts_with("err")),
        "{refused:?}"
    );

    // A manual start plays it again, from id 0 on a new timeline.
    assert_eq!(ask(&control, &format!("start {CAM}")), ["ok"]);
    wait_until("the second play", || seen(&log).len() as u64 == 2 * FRAMES);
    let all = seen(&log);
    let second = &all[FRAMES as usize..];
    check_play(second, 0);
    assert!(second[0].ns > first[FRAMES as usize - 1].ns);
    wait_until("the second end", || {
        field(&status(&control), "state") == Some("stopped")
    });
    let line = status(&control);
    assert_eq!(
        field(&line, "failures"),
        Some("0"),
        "an end is not a failure: {line}"
    );
    println!(
        "proof: replay plays={} frames={} first_play_span={:?}",
        2,
        all.len(),
        Duration::from_nanos(first[FRAMES as usize - 1].at_ns - first[0].at_ns)
    );
    service.shutdown();
}

#[test]
fn a_repeating_recording_plays_on_and_a_reader_on_its_socket_takes_its_frames() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let file = dir.path().join("cam.styxrec");
    write_recording(&file);
    let log: Log = Arc::default();
    let service = start(
        dir.path(),
        &format!(
            "replay = \"{}\"\nreplay_repeat = true\nlabel = \"replay: a walk\"\n",
            file.display()
        ),
        &log,
    );
    let control = service.control_socket().to_path_buf();

    // Three plays and more: the ids and the spacing run on across each repeat, pass `k` from id
    // `k·FRAMES`, and the list says how many ids a pass has, with the camera's label.
    wait_until("three plays", || seen(&log).len() as u64 > 3 * FRAMES);
    check_play(&seen(&log), 0);
    let line = status(&control);
    assert_eq!(field(&line, "replay_frames"), Some("5"), "{line}");
    assert!(line.contains(" label=replay: a walk last_error="), "{line}");

    let socket = camera_socket(dir.path(), CAM);
    let mut reader = Reader::connect(UnixStream::connect(&socket).expect("connect"))
        .expect("the handshake completes");
    let until = Instant::now() + Duration::from_secs(20);
    let mut ids = Vec::new();
    while ids.len() < 3 {
        assert!(Instant::now() < until, "the reader took {ids:?}");
        match reader.next_frame().expect("a frame or none") {
            Some(frame) => ids.push(frame.lease().id()),
            None => {
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
        }
    }
    assert!(ids.windows(2).all(|w| w[1] > w[0]), "rising ids: {ids:?}");
    let line = status(&control);
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(field(&line, "publish"), Some("publishing"), "{line}");
    service.shutdown();
}

/// `close_unread_after_ms` on a replay: nobody reads it, so it starts closed (`idle`) and decodes
/// nothing. A reader's one connect opens it and is answered at its first frame; once the reader
/// leaves, it is closed again no sooner than the set time. An outlet that takes frames keeps a
/// camera open with no reader.
#[test]
fn a_replay_nobody_reads_is_closed_and_opens_for_its_first_reader() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let file = dir.path().join("cam.styxrec");
    write_recording(&file);
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\nclose_unread_after_ms = 500\n[camera.{CAM}]\n\
         replay = \"{}\"\nreplay_repeat = true\n",
        dir.path().display(),
        file.display()
    );
    let deps = |outlets: Arc<dyn Outlets>| Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native: Arc::new(Nothing),
            libcamera: Arc::new(Nothing),
            v4l2: Arc::new(Nothing),
        },
        outlets,
    };
    let service = Service::start(
        Config::parse(&text).expect("config"),
        deps(Arc::new(styx_service::Discard)),
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();
    let state = || status(&control);
    wait_until("the unread replay to stay closed", || {
        field(&state(), "state") == Some("idle")
    });
    std::thread::sleep(Duration::from_millis(300));
    let line = state();
    assert_eq!(field(&line, "state"), Some("idle"), "{line}");
    assert_eq!(field(&line, "frames"), Some("0"), "{line}");

    let socket = camera_socket(dir.path(), CAM);
    let take = |reader: &mut Reader, n: usize| {
        let until = Instant::now() + Duration::from_secs(20);
        let mut got = 0;
        while got < n {
            assert!(Instant::now() < until, "the reader took {got} frames");
            match reader.next_frame().expect("a frame or none") {
                Some(_) => got += 1,
                None => {
                    let _ = reader.wait(Some(Duration::from_millis(5)));
                }
            }
        }
    };
    for start in 1..=2 {
        let mut reader = Reader::connect(UnixStream::connect(&socket).expect("connect"))
            .expect("the reader that opened the replay is answered");
        take(&mut reader, 3);
        let line = state();
        assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
        assert_eq!(
            field(&line, "starts"),
            Some(start.to_string().as_str()),
            "{line}"
        );
        drop(reader);
        let left = Instant::now();
        wait_until("the replay to close", || {
            field(&state(), "state") == Some("idle")
        });
        assert!(
            left.elapsed() >= Duration::from_millis(500),
            "closed {:?} after its reader left",
            left.elapsed()
        );
    }
    service.shutdown();

    // An outlet that takes frames (the default) reads the camera: it opens with no reader.
    let log: Log = Arc::default();
    let service = Service::start(
        Config::parse(&text).expect("config"),
        deps(Arc::new(LogAll(Arc::clone(&log)))),
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();
    wait_until("frames to the outlet", || {
        seen(&log).len() > 2 * FRAMES as usize
    });
    let line = status(&control);
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(field(&line, "starts"), Some("1"), "{line}");
    service.shutdown();
}

/// Median and largest of `times`, for the record.
#[cfg(feature = "replay-png")]
fn median_max(times: &mut [Duration]) -> (Duration, Duration) {
    times.sort();
    (times[times.len() / 2], times[times.len() - 1])
}

/// Writes `count` RGB images of `width` x `height`: a gradient with noise in its low bits, so
/// they decode as a camera's picture would, not as a flat field.
#[cfg(feature = "replay-png")]
fn write_rgb_folder(folder: &Path, count: u32, width: u32, height: u32) {
    let mut seed = 0x2545_f491_u32;
    for i in 0..count {
        let mut data = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let noise = (seed & 7) as u8;
                data.push(((x * 255 / width) as u8).wrapping_add(noise));
                data.push(((y * 255 / height) as u8).wrapping_add(noise));
                data.push((i as u8).wrapping_mul(40).wrapping_add(noise));
            }
        }
        let file = std::io::BufWriter::new(
            std::fs::File::create(folder.join(format!("{i:03}.png"))).expect("create"),
        );
        let mut encoder = png::Encoder::new(file, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer.write_image_data(&data).expect("data");
        writer.finish().expect("finish");
    }
}

/// The time a raw reader waits for its first frame when it opens a closed replay: a folder of
/// 1280x800 RGB PNG images, `close_unread_after_ms = 500`, ten opens, each from the reader's
/// connect to its first frame in hand. Printed for the record (`--nocapture`); bounded loosely.
#[cfg(feature = "replay-png")]
#[test]
fn a_raw_readers_first_frame_from_a_closed_1280x800_replay() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let folder = dir.path().join("walk");
    std::fs::create_dir(&folder).expect("the folder");
    write_rgb_folder(&folder, 3, 1280, 800);
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\nclose_unread_after_ms = 500\n[camera.{CAM}]\n\
         replay = \"{}\"\nreplay_repeat = true\nfps_milli = 30000\n",
        dir.path().display(),
        folder.display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(Nothing),
            },
            outlets: Arc::new(styx_service::Discard),
        },
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();
    let socket = camera_socket(dir.path(), CAM);
    let mut times = Vec::new();
    for _ in 0..10 {
        wait_until("the replay to close", || {
            field(&status(&control), "state") == Some("idle")
        });
        let asked = Instant::now();
        let mut reader = Reader::connect(UnixStream::connect(&socket).expect("connect"))
            .expect("the reader that opened the replay is answered");
        loop {
            match reader.next_frame().expect("a frame or none") {
                Some(frame) => {
                    let format = frame.lease().format();
                    assert_eq!(
                        (
                            format.resolution.width.get(),
                            format.resolution.height.get()
                        ),
                        (1280, 800)
                    );
                    break;
                }
                None => {
                    assert!(asked.elapsed() < Duration::from_secs(5), "no frame in 5 s");
                    let _ = reader.wait(Some(Duration::from_millis(5)));
                }
            }
        }
        times.push(asked.elapsed());
    }
    let (median, max) = median_max(&mut times);
    println!(
        "replay 1280x800 PNG, raw reader: first frame median {median:?}, max {max:?} of 10 opens"
    );
    assert!(max < Duration::from_secs(3), "{times:?}");
    service.shutdown();
}

#[test]
fn a_recording_that_cannot_be_read_backs_off_and_names_the_file() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let file = dir.path().join("missing.styxrec");
    let log: Log = Arc::default();
    // Explicitly requested in `cameras`: backs off and names the missing file.
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\ncameras = [\"{CAM}\"]\n[camera.{CAM}]\nreplay = \"{}\"\n",
        dir.path().display(),
        file.display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(Nothing),
            },
            outlets: Arc::new(LogAll(Arc::clone(&log))),
        },
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();
    wait_until("a failure", || {
        field(&status(&control), "failures").is_some_and(|f| f != "0")
    });
    let line = status(&control);
    assert!(line.contains("missing.styxrec"), "{line}");
    assert!(seen(&log).is_empty());
    service.shutdown();

    // A corrupt/unreadable file present on disk (not listed in `cameras`) also backs off and names it.
    let corrupt = dir.path().join("corrupt.styxrec");
    std::fs::write(&corrupt, b"not a valid styxrec").expect("write corrupt file");
    let log2: Log = Arc::default();
    let service = start(
        dir.path(),
        &format!("replay = \"{}\"\n", corrupt.display()),
        &log2,
    );
    let control = service.control_socket().to_path_buf();
    wait_until("a corrupt file failure", || {
        field(&status(&control), "failures").is_some_and(|f| f != "0")
    });
    let line = status(&control);
    assert!(line.contains("corrupt.styxrec"), "{line}");
    assert!(seen(&log2).is_empty());
    service.shutdown();
}

/// A configured replay camera whose source directory does not exist on disk (and is not explicitly
/// listed in `cameras`) is NOT advertised as a broken/failing camera in `list`. Once the directory
/// is created on disk, the service discovers and streams it automatically.
#[test]
fn a_missing_replay_directory_is_not_listed_until_present_on_disk() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let replay_dir = dir.path().join("replay-room");
    assert!(!replay_dir.exists());
    let log: Log = Arc::default();
    let service = start(
        dir.path(),
        &format!(
            "replay = \"{}\"\nreplay_repeat = true\nfps_milli = 50000\n",
            replay_dir.display()
        ),
        &log,
    );
    let control = service.control_socket().to_path_buf();

    // Wait across a couple of scans to be sure no broken slot is created while absent.
    std::thread::sleep(Duration::from_millis(250));
    let listed: Vec<String> = ask(&control, "list")
        .into_iter()
        .filter(|l| l.starts_with("camera "))
        .collect();
    assert!(
        listed.is_empty(),
        "missing replay directory must not be advertised in list: {listed:?}"
    );
    assert!(seen(&log).is_empty());

    // Now create the directory with JPEG images on disk: scan() picks it up and starts streaming.
    std::fs::create_dir(&replay_dir).expect("create replay-room");
    std::fs::write(replay_dir.join("000.jpg"), jpeg_image(10, 64)).expect("write 000.jpg");
    std::fs::write(replay_dir.join("001.jpg"), jpeg_image(20, 64)).expect("write 001.jpg");

    wait_until("replay camera discovered after directory appears", || {
        ask(&control, "list")
            .iter()
            .any(|l| l.split_ascii_whitespace().nth(1) == Some(CAM))
    });
    wait_until(
        "frames streaming from newly created replay directory",
        || !seen(&log).is_empty(),
    );
    let line = status(&control);
    assert_eq!(field(&line, "owner"), Some("replay"), "{line}");
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(field(&line, "failures"), Some("0"), "{line}");
    service.shutdown();
}

/// Writes `count` grey PNG images of `WIDTH` x `HEIGHT`, image `i` filled with byte `i + 1`.
#[cfg(feature = "replay-png")]
fn write_folder(folder: &Path, count: u8) {
    for i in 0..count {
        let file = std::io::BufWriter::new(
            std::fs::File::create(folder.join(format!("{i:03}.png"))).expect("create"),
        );
        let mut encoder = png::Encoder::new(file, WIDTH, HEIGHT);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer
            .write_image_data(&vec![i + 1; (WIDTH * HEIGHT) as usize])
            .expect("data");
        writer.finish().expect("finish");
    }
}

fn controls(control: &Path) -> ControlsAnswer {
    parse_controls_answer(&ask(control, &format!("controls {CAM}")))
}

/// The value in force of standard control `name`, from the frames.
fn value(control: &Path, name: &str) -> Shown {
    let answer = controls(control);
    answer
        .standard
        .iter()
        .find(|c| c.name == name)
        .map(|c| c.value.clone())
        .expect("the control is listed")
}

/// Each mode listed as `(width, height, current)`.
fn listed_modes(control: &Path) -> Vec<(u32, u32, bool)> {
    ask(control, &format!("modes {CAM}"))
        .iter()
        .filter_map(|line| parse_mode_line(line))
        .map(|mode| (mode.width, mode.height, mode.current))
        .collect()
}

const DEVICE: &str = r#"
[[camera.replayed.replay_device.control]]
control = "exposure"
min = 100
max = 30000
step = 100
auto = true

[[camera.replayed.replay_device.control]]
control = "brightness"
min = 0
max = 1000
default = 500

[[camera.replayed.replay_device.control]]
control = "frame_rate"
min = 1000
max = 100000

[[camera.replayed.replay_device.control]]
control = "power_line_frequency"
min = 0
max = 2

[[camera.replayed.replay_device.device_control]]
id = 0x00980900
name = "Brightness"
kind = "integer"
min = -64
max = 64
standard = "brightness"

[[camera.replayed.replay_device.device_control]]
id = 0x00980918
name = "Power Line Frequency"
kind = "menu"
default = 1
standard = "power_line_frequency"
entries = [
    { value = 0, label = "Disabled" },
    { value = 1, label = "50 Hz" },
    { value = 2, label = "60 Hz" },
]

[[camera.replayed.replay_device.device_control]]
id = 0x00980001
name = "Firmware"
kind = "integer"
min = 0
max = 9
default = 3
access = "read_only"
"#;

/// A recording that declares a device answers as that device would: its modes and controls are
/// listed, a set shows on the frames after it and moves the device control that is the same one, a
/// value no such device would take is refused, and a mode switch plays the mode's own recording
/// and keeps what was set.
#[test]
fn a_recording_stands_in_for_a_device_with_modes_and_controls() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let (large, small) = (
        dir.path().join("large.styxrec"),
        dir.path().join("small.styxrec"),
    );
    write_recording(&large);
    write_recording_of(&small, 32, 16);
    let log: Log = Arc::default();
    let service = start(
        dir.path(),
        &format!(
            "replay = \"{}\"\nreplay_repeat = true\nfps_milli = 50000\n\
             [[camera.{CAM}.replay_device.mode]]\nreplay = \"{}\"\nfps_milli = 100000\n{DEVICE}",
            large.display(),
            small.display()
        ),
        &log,
    );
    let control = service.control_socket().to_path_buf();
    let control = control.as_path();
    wait_until("a frame", || !seen(&log).is_empty());

    // What it is.
    assert_eq!(field(&status(control), "owner"), Some("replay"));
    assert_eq!(
        listed_modes(control),
        [(WIDTH, HEIGHT, true), (32, 16, false)]
    );
    let answer = controls(control);
    let exposure = answer
        .standard
        .iter()
        .find(|c| c.name == "exposure")
        .expect("exposure");
    assert_eq!(exposure.effective, Some((100, 30_000)));
    assert_eq!((exposure.step, exposure.auto), (Some(100), Some(true)));
    assert_eq!(exposure.default, Some(Shown::Value(ControlValue::Auto)));
    assert_eq!(exposure.value, Shown::Value(ControlValue::Auto));
    let line = answer
        .device
        .iter()
        .find(|d| d.id == 0x0098_0918)
        .expect("the menu");
    let labels: Vec<_> = line
        .menu
        .iter()
        .map(|e| (e.value, e.label.clone()))
        .collect();
    assert_eq!(
        labels,
        [(0, "Disabled"), (1, "50 Hz"), (2, "60 Hz")].map(|(v, l)| (v, Some(l.to_string())))
    );
    assert_eq!(
        value(control, "frame_rate"),
        Shown::Value(ControlValue::Manual(50_000)),
        "the mode's rate"
    );

    // A set is in the frames after it, and in `controls`.
    let set = |text: &str| ask(control, &format!("set {CAM} {text} 0"));
    assert_eq!(set("exposure 5000"), ["ok"]);
    wait_until("the exposure on a frame", || {
        seen(&log).last().is_some_and(|f| f.exposure_us == 5_000)
    });
    assert_eq!(
        value(control, "exposure"),
        Shown::Value(ControlValue::Manual(5_000))
    );
    assert_eq!(set("exposure auto"), ["ok"]);
    wait_until("the exposure automatic again", || {
        value(control, "exposure") == Shown::Value(ControlValue::Auto)
    });
    let seq = controls(control).seq;
    assert_eq!(set("brightness 1000"), ["ok"]);
    assert!(controls(control).seq > seq, "the count moves with a set");
    let own = |id: u32| {
        let answer = controls(control);
        answer
            .device
            .iter()
            .find(|d| d.id == id)
            .and_then(|d| d.value)
    };
    assert_eq!(
        own(0x0098_0900),
        Some(64),
        "the device's own brightness moved with it"
    );

    // The device's own controls.
    let set_own = |text: &str| ask(control, &format!("setd {CAM} {text}"));
    assert_eq!(set_own("0x00980918 2"), ["ok"]);
    assert_eq!(own(0x0098_0918), Some(2));
    wait_until("the standard one with it", || {
        value(control, "power_line_frequency") == Shown::Value(ControlValue::Manual(2))
    });

    // Values no such device takes.
    for (refused, why) in [
        (set("exposure 5050"), "NotStep"),
        (set("exposure 99"), "OutOfRange"),
        (set("brightness auto"), "wrong kind"),
        (set("gain 2000"), "no control gain"),
        (set_own("0x00980918 3"), "NoEntry"),
        (set_own("0x00980001 4"), "read_only"),
    ] {
        assert!(
            refused[0].starts_with("err ") && refused[0].contains(why),
            "{why}: {refused:?}"
        );
    }
    let refused = ask(control, &format!("mode {CAM} 640x480"));
    assert!(refused[0].contains("no size 640x480"), "{refused:?}");

    // Another mode: its own recording, at its own rate, with what was set kept.
    let switched = ask(control, &format!("mode {CAM} 32x16"));
    assert!(
        switched[0].starts_with("switched mode=1 size=32x16 fps=100"),
        "{switched:?}"
    );
    assert_eq!(
        listed_modes(control),
        [(WIDTH, HEIGHT, false), (32, 16, true)]
    );
    assert_eq!(
        value(control, "brightness"),
        Shown::Value(ControlValue::Manual(1_000))
    );
    let after = seen(&log).len();
    wait_until("frames of the new mode", || seen(&log).len() > after + 3);
    let frames = seen(&log);
    let last = &frames[frames.len() - 2..];
    assert_eq!(last[1].ns - last[0].ns, 10_000_000, "100 fps");
    let switched = ask(control, &format!("mode {CAM} {WIDTH}x{HEIGHT}@25"));
    assert!(switched[0].contains("fps=25"), "{switched:?}");
    // The frame rate paces the frames.
    assert_eq!(set("frame_rate 100000"), ["ok"]);
    wait_until("frames 10 ms apart", || {
        let frames = seen(&log);
        frames
            .windows(2)
            .last()
            .is_some_and(|pair| pair[1].ns - pair[0].ns == 10_000_000)
    });
    service.shutdown();
}

#[cfg(feature = "replay-png")]
#[test]
fn a_folder_of_png_images_is_served_at_the_cameras_rate_and_repeats() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let folder = dir.path().join("images");
    std::fs::create_dir(&folder).expect("the folder");
    write_folder(&folder, FRAMES as u8);
    let log: Log = Arc::default();
    let service = start(
        dir.path(),
        &format!(
            "replay = \"{}\"\nreplay_repeat = true\nfps_milli = 50000\n",
            folder.display()
        ),
        &log,
    );
    let control = service.control_socket().to_path_buf();
    // Two plays and more: the images in name order, 20 ms apart, the ids running on.
    wait_until("two plays", || seen(&log).len() as u64 > 2 * FRAMES);
    let frames = seen(&log);
    let ns0 = frames[0].ns;
    for (k, frame) in frames.iter().enumerate() {
        assert_eq!(frame.id, k as u64);
        assert_eq!(frame.ns, ns0 + k as u64 * SPACING_NS, "50 fps");
        assert_eq!(frame.first_byte, (k as u64 % FRAMES) as u8 + 1, "image {k}");
        assert!(
            frame.at_ns >= frame.ns,
            "frame {} came before its time",
            frame.id
        );
    }
    let line = status(&control);
    assert_eq!(field(&line, "owner"), Some("replay"), "{line}");
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    // A folder's ids per pass are its images, known from the start.
    assert_eq!(field(&line, "replay_frames"), Some("5"), "{line}");
    assert!(line.contains(" label=- last_error="), "{line}");
    service.shutdown();
}

/// A JPEG-shaped image of `WIDTH` x `HEIGHT`: SOI, a SOF0 header, then `tail` bytes of `seed`.
/// Nothing decodes it: the service passes MJPEG bytes on as they are.
fn jpeg_image(seed: u8, tail: usize) -> Vec<u8> {
    let [h1, h0] = (HEIGHT as u16).to_be_bytes();
    let [w1, w0] = (WIDTH as u16).to_be_bytes();
    let mut b = vec![
        0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 8, h1, h0, w1, w0, 1, 1, 0x11, 0,
    ];
    b.extend((0..tail).map(|i| seed.wrapping_add(i as u8)));
    b.extend_from_slice(&[0xFF, 0xD9]);
    b
}

/// A folder of JPEG images is an MJPEG camera (the `replay` feature alone): a reader on its socket
/// takes `MJPG` frames whose bytes are the images', each its own length, in name order and
/// repeating, at the camera's rate.
#[test]
fn a_folder_of_jpeg_images_is_an_mjpeg_camera_whose_frames_are_the_images_bytes() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let folder = dir.path().join("jpegs");
    std::fs::create_dir(&folder).expect("the folder");
    let images = [jpeg_image(10, 100), jpeg_image(20, 3), jpeg_image(30, 1000)];
    for (i, image) in images.iter().enumerate() {
        std::fs::write(folder.join(format!("{i:03}.jpg")), image).expect("write");
    }
    let log: Log = Arc::default();
    let service = start(
        dir.path(),
        &format!(
            "replay = \"{}\"\nreplay_repeat = true\nfps_milli = 50000\n",
            folder.display()
        ),
        &log,
    );
    let control = service.control_socket().to_path_buf();
    wait_until("two plays", || seen(&log).len() > 2 * images.len());
    let frames = seen(&log);
    let ns0 = frames[0].ns;
    for (k, frame) in frames.iter().enumerate() {
        assert_eq!(frame.id, k as u64);
        assert_eq!(frame.ns, ns0 + k as u64 * SPACING_NS, "50 fps");
        assert_eq!(frame.first_byte, 0xFF, "frame {k} starts as a JPEG");
    }

    let socket = camera_socket(dir.path(), CAM);
    let mut reader = Reader::connect(UnixStream::connect(&socket).expect("connect"))
        .expect("the handshake completes");
    let until = Instant::now() + Duration::from_secs(20);
    let mut taken = 0;
    while taken < 2 * images.len() {
        assert!(Instant::now() < until, "the reader took {taken} frames");
        match reader.next_frame().expect("a frame or none") {
            Some(frame) => {
                let lease = frame.lease();
                assert_eq!(lease.format().code, FourCc::MJPG);
                let res = lease.format().resolution;
                assert_eq!((res.width.get(), res.height.get()), (WIDTH, HEIGHT));
                let want = &images[(lease.id() % images.len() as u64) as usize];
                let plane = lease.entry().layouts[0];
                assert_eq!(
                    plane.len,
                    want.len(),
                    "frame {}: its image's length",
                    lease.id()
                );
                let read = lease.read().expect("readable");
                assert_eq!(
                    &read.bytes()[plane.offset..plane.offset + plane.len],
                    want.as_slice(),
                    "frame {}: its image's bytes",
                    lease.id()
                );
                taken += 1;
            }
            None => {
                let _ = reader.wait(Some(Duration::from_millis(5)));
            }
        }
    }
    let line = status(&control);
    assert_eq!(field(&line, "owner"), Some("replay"), "{line}");
    assert_eq!(field(&line, "state"), Some("streaming"), "{line}");
    assert_eq!(field(&line, "replay_frames"), Some("3"), "{line}");
    service.shutdown();
}
