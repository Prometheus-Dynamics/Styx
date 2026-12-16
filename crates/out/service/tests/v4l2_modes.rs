//! `modes` on a V4L2 camera: the service serves vivid's capture node (its webcam input, which
//! lists discrete sizes) and lists the node's formats and sizes as the probe gives them, the size
//! it runs marked `current`; `mode` switches the node at run time to another listed size, and
//! refuses one the node does not list.
//!
//! Its own process, in nextest's `vivid` group, and under the machine's V4L2 device lock: the
//! node's input, format and stream are the device's.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use styx_format::FourCc;
use styx_native_run::SystemClock;
use styx_select::{Anchor, ListError, Listed, V4l2Lister};
use styx_service::control::Rates;
use styx_service::{Config, Deps, Discard, Listers, Nothing, Service, camera_socket};
use styx_socket::{ReadError, Reader, StreamEnd};
use styx_v4l2::{Device, Intervals, Queue, Sizes, probe, probe_input, probe_node, rate_milli};

/// The tests on the machine's capture devices run one at a time across every test run: the same
/// lock as styx-v4l2's vivid tests (`$XDG_RUNTIME_DIR/styx-v4l2-devices.lock`).
fn device_lock() -> File {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let path = dir.join("styx-v4l2-devices.lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    file.lock()
        .unwrap_or_else(|e| panic!("lock {}: {e}", path.display()));
    file
}

/// vivid's webcam input: the one that lists discrete sizes.
const WEBCAM_INPUT: u32 = 0;

/// The first vivid capture node, probed on its webcam input (selected here: the input is the
/// device's). Virtual nodes are never opened.
fn vivid() -> Option<Device> {
    for node in probe().nodes {
        let is_video = node
            .path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("video"));
        if !is_video || node.virtual_node || !node.name.to_ascii_lowercase().contains("vivid") {
            continue;
        }
        let Ok(Some(device)) = probe_node(&node.path) else {
            continue;
        };
        if device.queue != Queue::Single {
            continue;
        }
        return probe_input(&node.path, WEBCAM_INPUT).expect("vivid's webcam input is selectable");
    }
    None
}

const WAIT: Duration = Duration::from_secs(30);

fn reader(dir: &Path, id: &str) -> Reader {
    let socket = camera_socket(dir, id);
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

/// The size of the next frame `reader` takes.
fn next_size(reader: &mut Reader) -> (u32, u32) {
    let deadline = Instant::now() + WAIT;
    loop {
        match reader.next_frame() {
            Ok(Some(frame)) => {
                let r = frame.lease().format().resolution;
                return (r.width.get(), r.height.get());
            }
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

/// The one node the service is given.
struct One(PathBuf);

impl V4l2Lister for One {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(vec![Listed {
            key: self.0.display().to_string(),
            anchors: vec![Anchor::VideoNode(self.0.clone())],
            virtual_node: false,
        }])
    }
}

fn ask(control: &Path, line: &str) -> Vec<String> {
    let mut stream = UnixStream::connect(control).expect("connect to the control socket");
    stream.set_read_timeout(Some(WAIT)).expect("timeout");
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

#[test]
fn modes_lists_a_v4l2_nodes_sizes_with_the_one_it_runs_marked() {
    let _guard = device_lock();
    let Some(device) = vivid() else {
        styx_frame::not_run::not_run(
            "vivid",
            "styx-service v4l2 modes",
            "no vivid capture node on this machine",
        );
        return;
    };
    let yuyv = device
        .formats
        .iter()
        .find(|f| f.code == FourCc::YUYV)
        .expect("vivid's webcam input offers YUYV");
    let Sizes::Discrete(sizes) = &yuyv.sizes else {
        panic!("vivid's webcam input lists discrete YUYV sizes");
    };
    let (width, height) = (sizes[0].width, sizes[0].height);
    let expected: usize = device
        .formats
        .iter()
        .map(|f| match &f.sizes {
            Sizes::Discrete(s) => s.len(),
            Sizes::Stepwise(_) | Sizes::Continuous(_) => 1,
        })
        .sum();
    let id = Anchor::VideoNode(device.path.clone()).name();

    let dir = tempfile::Builder::new()
        .prefix("styx-v4l2-modes-")
        .tempdir()
        .expect("a scratch folder");
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\n[camera.\"{id}\"]\nformat = \"YUYV\"\nwidth = {width}\n\
         height = {height}\n",
        dir.path().display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(One(device.path.clone())),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();

    let deadline = Instant::now() + Duration::from_secs(20);
    let answer = loop {
        let answer = ask(&control, &format!("modes {id}"));
        if answer.last().map(String::as_str) == Some("ok") {
            break answer;
        }
        assert!(Instant::now() < deadline, "modes never listed: {answer:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let lines = &answer[..answer.len() - 1];
    assert_eq!(
        lines.len(),
        expected,
        "one line per size or range: {answer:?}"
    );
    let current: Vec<&String> = lines.iter().filter(|l| l.ends_with(" current")).collect();
    assert_eq!(current.len(), 1, "{answer:?}");
    assert!(
        current[0].starts_with("mode ")
            && current[0].contains(&format!(" {width}x{height} "))
            && current[0].contains(" format=YUYV"),
        "{answer:?}"
    );
    for size in sizes {
        let at = format!(" {}x{} ", size.width, size.height);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("mode ") && l.contains(&at) && l.contains("format=YUYV")),
            "YUYV {at} listed: {answer:?}"
        );
    }
    let parsed: Vec<_> = lines
        .iter()
        .filter_map(|l| styx_service::control::parse_mode_line(l))
        .collect();
    let ranges: Vec<_> = lines
        .iter()
        .filter_map(|l| styx_service::control::parse_range_line(l))
        .collect();
    assert_eq!(
        parsed.len() + ranges.len(),
        lines.len(),
        "every line reads: {answer:?}"
    );
    assert!(
        parsed.iter().any(|m| m.current && m.max_fps_milli > 0),
        "the size in force has its rate: {answer:?}"
    );
    println!("proof: v4l2 modes on {}: {answer:?}", device.path.display());

    // The camera's status names the mode it runs and its format (DEV-ROUND-1: a V4L2 camera's
    // line said `mode=- format=- bits=-`), and so does its last frame.
    let listed = ask(&control, "list");
    let line = listed
        .iter()
        .find(|l| l.starts_with(&format!("camera {id} ")))
        .unwrap_or_else(|| panic!("no line for {id}: {listed:?}"));
    assert!(
        !line.contains(" mode=- ")
            && line.contains(" format=YUYV ")
            && line.contains(" mode_text=v4l2"),
        "{line}"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let frame = loop {
        let answer = ask(&control, &format!("frame {id}"));
        if answer.last().map(String::as_str) == Some("ok") {
            break answer;
        }
        assert!(Instant::now() < deadline, "no frame: {answer:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(frame[0].ends_with(" format=YUYV"), "{frame:?}");

    // A size the node does not list is refused with words, and the camera runs on.
    let mut frames = reader(dir.path(), &id);
    assert_eq!(next_size(&mut frames), (width, height));
    let refused = ask(&control, &format!("mode {id} 7x5"));
    assert!(
        refused.len() == 1 && refused[0].starts_with("err no size 7x5 in YUYV; sizes: "),
        "{refused:?}"
    );
    let absent = "ZZZZ";
    assert!(
        device.formats.iter().all(|f| f.code.to_string() != absent),
        "vivid offers {absent}"
    );
    let refused = ask(&control, &format!("mode {id} {width}x{height} {absent}"));
    assert!(
        refused.len() == 1
            && refused[0].starts_with(&format!("err the node has no format {absent}")),
        "{refused:?}"
    );
    assert_eq!(next_size(&mut frames), (width, height));

    // Another listed size: the node is opened again in it, the socket ends as reconfigured, and
    // a reader that connects again takes frames of the new size.
    let (w2, h2) = (sizes[1].width, sizes[1].height);
    let switched = ask(&control, &format!("mode {id} {w2}x{h2}"));
    assert_eq!(switched.len(), 2, "{switched:?}");
    // The mode is the size's line in `modes`; the rate is the driver's, `-` until counted.
    assert!(
        switched[0].starts_with("switched mode=")
            && !switched[0].starts_with("switched mode=-")
            && switched[0].contains(&format!(" size={w2}x{h2} "))
            && switched[0].contains(" format=YUYV "),
        "{switched:?}"
    );
    assert_eq!(switched[1], "ok");
    assert_eq!(
        end_of(&mut frames),
        ReadError::Ended(StreamEnd::Reconfigured)
    );
    drop(frames);
    let mut frames = reader(dir.path(), &id);
    assert_eq!(next_size(&mut frames), (w2, h2));
    let listed = ask(&control, &format!("modes {id}"));
    let current: Vec<&String> = listed.iter().filter(|l| l.ends_with(" current")).collect();
    assert!(
        current.len() == 1 && current[0].contains(&format!(" {w2}x{h2} ")),
        "the size in force moves: {listed:?}"
    );
    println!(
        "proof: v4l2 switch on {}: {switched:?}",
        device.path.display()
    );
    service.shutdown();
}

/// A camera the config says nothing of picks its own mode: `modes` marks it `current`, and a switch
/// that names no format keeps the one it picked. (It was refused, `name a format; the camera's is
/// not known`, while the camera streamed.)
#[test]
fn a_camera_that_picked_its_own_mode_switches_size_without_a_format_named() {
    let _guard = device_lock();
    let Some(device) = vivid() else {
        styx_frame::not_run::not_run(
            "vivid",
            "styx-service a switch from an automatic mode",
            "no vivid capture node on this machine",
        );
        return;
    };
    let id = Anchor::VideoNode(device.path.clone()).name();
    let dir = tempfile::Builder::new()
        .prefix("styx-v4l2-auto-")
        .tempdir()
        .expect("a scratch folder");
    let text = format!("socket_dir = \"{}\"\nscan_ms = 100\n", dir.path().display());
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(One(device.path.clone())),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();
    let deadline = Instant::now() + WAIT;
    while !ask(&control, "list")
        .iter()
        .any(|l| l.contains(" state=streaming "))
    {
        assert!(Instant::now() < deadline, "never streamed");
        std::thread::sleep(Duration::from_millis(50));
    }
    let modes = || -> Vec<_> {
        ask(&control, &format!("modes {id}"))
            .iter()
            .filter_map(|l| styx_service::control::parse_mode_line(l))
            .collect()
    };
    let listed = modes();
    let current: Vec<_> = listed.iter().filter(|m| m.current).collect();
    assert_eq!(current.len(), 1, "the mode it picked is marked: {listed:?}");
    let current = current[0].clone();
    let other = listed
        .iter()
        .find(|m| m.format == current.format && m.width != current.width)
        .expect("another size in the format");
    let switched = ask(
        &control,
        &format!("mode {id} {}x{}", other.width, other.height),
    );
    let format = current.format.as_deref().expect("a format");
    assert!(
        switched[0].starts_with("switched mode=")
            && switched[0].contains(&format!(" size={}x{} ", other.width, other.height))
            && switched[0].contains(&format!(" format={format} ")),
        "{switched:?}"
    );
    let now: Vec<_> = modes().into_iter().filter(|m| m.current).collect();
    assert!(
        now.len() == 1 && (now[0].width, now[0].height) == (other.width, other.height),
        "{now:?}"
    );
    service.shutdown();
}

/// The machine's own lister and a config that names vivid by its device node: the camera streams
/// under that name. (It was `absent`: only its sysfs name was the camera.)
#[test]
fn a_camera_named_by_its_device_path_streams_under_that_name() {
    let _guard = device_lock();
    let Some(device) = vivid() else {
        styx_frame::not_run::not_run(
            "vivid",
            "styx-service camera by device path",
            "no vivid capture node on this machine",
        );
        return;
    };
    let id = device.path.display().to_string();
    let dir = tempfile::Builder::new()
        .prefix("styx-v4l2-path-")
        .tempdir()
        .expect("a scratch folder");
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\nbackends = [\"v4l2\"]\ncameras = [\"{id}\"]\n",
        dir.path().display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(styx_select::real::Probe),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    // Streaming first, so a node another program holds fails here with the camera's own words.
    let deadline = Instant::now() + WAIT;
    let listed = loop {
        let listed = ask(service.control_socket(), "list");
        if listed.iter().any(|l| l.contains(" state=streaming ")) {
            break listed;
        }
        assert!(Instant::now() < deadline, "never streamed: {listed:?}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let (width, height) = next_size(&mut reader(dir.path(), &id));
    assert!(width > 0 && height > 0);
    let cameras: Vec<&String> = listed.iter().filter(|l| l.starts_with("camera ")).collect();
    assert!(
        cameras.len() == 1
            && cameras[0].starts_with(&format!("camera {id} state=streaming owner=v4l2 ")),
        "{listed:?}"
    );
    println!("proof: {id} streams {width}x{height}");
    service.shutdown();
}

/// A reader that holds as many frames as it may (four, the one it just took among them) takes
/// frame after frame and is never cut off.
/// (With four buffers asked of the driver, one that held two was cut off at its third frame, and
/// came back some 17 times a second.)
#[test]
fn a_reader_holding_all_it_may_is_never_cut_off() {
    const HELD: usize = 3;
    let _guard = device_lock();
    let Some(device) = vivid() else {
        styx_frame::not_run::not_run(
            "vivid",
            "styx-service a reader at its limit",
            "no vivid capture node on this machine",
        );
        return;
    };
    let id = Anchor::VideoNode(device.path.clone()).name();
    let dir = tempfile::Builder::new()
        .prefix("styx-v4l2-hold-")
        .tempdir()
        .expect("a scratch folder");
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\n[camera.\"{id}\"]\nformat = \"YUYV\"\n\
         width = 1280\nheight = 720\nfps_milli = 60000\n",
        dir.path().display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(One(device.path.clone())),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    let mut frames = reader(dir.path(), &id);
    let mut held = std::collections::VecDeque::new();
    let deadline = Instant::now() + WAIT;
    let mut taken = 0;
    while taken < 120 {
        match frames.next_frame() {
            Ok(Some(frame)) => {
                taken += 1;
                held.push_back(frame);
                // Three stay held while the next is waited for: with it, four.
                if held.len() > HELD {
                    held.pop_front();
                }
            }
            Ok(None) => {
                assert!(Instant::now() < deadline, "{taken} frames in time");
                let _ = frames.wait(Some(Duration::from_millis(5)));
            }
            Err(end) => panic!("cut off after {taken} frames: {end}"),
        }
    }
    drop(held);
    let listed = ask(service.control_socket(), "list");
    assert!(
        listed.iter().any(|l| l.contains(" reserve_cuts=0 ")),
        "{listed:?}"
    );
    service.shutdown();
}

/// A driver takes the rate nearest the one asked. The camera's status says the rate the driver
/// gave, at the start and after a switch, and why it is not the one asked.
#[test]
fn the_status_says_the_rate_the_driver_gave() {
    let _guard = device_lock();
    let Some(device) = vivid() else {
        styx_frame::not_run::not_run(
            "vivid",
            "styx-service the rate a driver gave",
            "no vivid capture node on this machine",
        );
        return;
    };
    let id = Anchor::VideoNode(device.path.clone()).name();
    let dir = tempfile::Builder::new()
        .prefix("styx-v4l2-rate-")
        .tempdir()
        .expect("a scratch folder");
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\n[camera.\"{id}\"]\nformat = \"YUYV\"\n\
         width = 1280\nheight = 720\nfps_milli = 47000\n",
        dir.path().display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(One(device.path.clone())),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    let word = |key: &str| {
        let listed = ask(service.control_socket(), "list");
        let line = listed
            .iter()
            .find(|l| l.starts_with("camera "))
            .unwrap_or_else(|| panic!("{listed:?}"));
        line.split(' ')
            .find_map(|w| w.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in {line}"))
            .to_string()
    };

    let mut frames = reader(dir.path(), &id);
    next_size(&mut frames);
    assert_eq!(word("requested="), "47000");
    let given = word("achieved=");
    let rate: u32 = given.parse().unwrap_or_else(|_| panic!("{given}"));
    assert_ne!(rate, 47000, "vivid has no such rate");
    assert_eq!(
        word("rate_reason="),
        format!("asked_47000_milli-fps,_runs_at_{rate}:_the_driver's_rate_nearest_it")
    );
    let controls = ask(service.control_socket(), &format!("controls {id}"));
    assert!(
        controls.iter().any(|l| l.starts_with("control frame_rate ")
            && l.ends_with(&format!(" asked=47000 value={rate}"))),
        "{controls:?}"
    );

    let said = ask(service.control_socket(), &format!("mode {id} 1280x720@30"));
    assert!(said[0].contains("fps=30.000"), "{said:?}");
    next_size(&mut reader(dir.path(), &id));
    assert_eq!(
        (word("requested="), word("achieved=")),
        ("30000".to_string(), "30000".to_string())
    );
    service.shutdown();
}

/// `modes` lists every rate the driver lists for a size, a switch takes each of them, and the
/// frames a reader gets come at that rate. The camera is configured at 30: a switch to another
/// rate is what its reader sees, not only what the status says.
#[test]
fn every_rate_listed_for_a_size_is_one_a_switch_runs_at() {
    let _guard = device_lock();
    let Some(device) = vivid() else {
        styx_frame::not_run::not_run(
            "vivid",
            "styx-service the rates of a mode",
            "no vivid capture node on this machine",
        );
        return;
    };
    let yuyv = device
        .formats
        .iter()
        .find(|f| f.code == FourCc::YUYV)
        .expect("vivid's webcam input offers YUYV");
    let Sizes::Discrete(sizes) = &yuyv.sizes else {
        panic!("vivid's webcam input lists discrete YUYV sizes");
    };
    let size = sizes
        .iter()
        .max_by_key(|s| match &s.intervals {
            Intervals::Discrete(list) => list.len(),
            _ => 0,
        })
        .expect("a size");
    let Intervals::Discrete(intervals) = &size.intervals else {
        panic!("vivid's webcam input lists discrete intervals");
    };
    let mut expected: Vec<u32> = intervals.iter().filter_map(rate_milli).collect();
    expected.sort_unstable_by(|a, b| b.cmp(a));
    expected.dedup();
    assert!(
        expected.len() > 2,
        "vivid offers several rates: {expected:?}"
    );
    let (width, height) = (size.width, size.height);

    let id = Anchor::VideoNode(device.path.clone()).name();
    let dir = tempfile::Builder::new()
        .prefix("styx-v4l2-rates-")
        .tempdir()
        .expect("a scratch folder");
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\n[camera.\"{id}\"]\nformat = \"YUYV\"\n\
         width = {width}\nheight = {height}\nfps_milli = 30000\n",
        dir.path().display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(One(device.path.clone())),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    let control = service.control_socket().to_path_buf();
    next_size(&mut reader(dir.path(), &id));
    let current = ask(&control, &format!("modes {id}"))
        .iter()
        .filter_map(|l| styx_service::control::parse_mode_line(l))
        .find(|m| m.current)
        .expect("the mode in force");
    assert_eq!(current.rates, Rates::Listed(expected.clone()));
    assert_eq!(current.max_fps_milli, expected[0]);

    for rate in expected {
        // Several frames of the slowest rates take seconds: the switch is checked at every rate,
        // the frames at those of ten a second and more.
        let text = format!("{}.{:03}", rate / 1000, rate % 1000);
        let said = ask(&control, &format!("mode {id} {width}x{height}@{text}"));
        assert!(
            said[0].starts_with("switched ") && said[0].contains(&format!(" fps={text} ")),
            "{text}: {said:?}"
        );
        if rate < 10_000 {
            continue;
        }
        let mut frames = reader(dir.path(), &id);
        let (mut first, mut last) = (None, (0, 0));
        let deadline = Instant::now() + WAIT;
        // A second of them: what the machine's load moves a frame's time by is a little of that.
        while first.is_none_or(|(_, at)| last.1 < at + 1_000_000_000) {
            match frames.next_frame() {
                Ok(Some(frame)) => {
                    last = (frame.lease().id(), frame.lease().timestamp_ns());
                    first.get_or_insert(last);
                }
                Ok(None) => {
                    assert!(Instant::now() < deadline, "no frames at {text}");
                    let _ = frames.wait(Some(Duration::from_millis(5)));
                }
                Err(e) => panic!("the reader at {text}: {e}"),
            }
        }
        // A frame the driver missed is a gap in the ids, so a busy machine does not slow this.
        let (id0, t0) = first.expect("a first frame");
        let seen = (last.0 - id0) as f64 * 1e12 / (last.1 - t0) as f64;
        assert!(
            (seen - f64::from(rate)).abs() < f64::from(rate) * 0.15,
            "asked {text} and the frames come at {seen:.0} milli-fps"
        );
        println!("proof: {text} asked, {seen:.0} milli-fps seen");
    }
    service.shutdown();
}

/// A V4L2 node keeps what is set on it, through a close too: a camera given back (`unclaim`) gets
/// the values from before the first set, one that another holds back (the gain, while it is
/// automatic) among them, and its own size.
#[test]
fn a_camera_given_back_has_the_values_it_had() {
    const ADDON: u32 = 962;
    const BRIGHTNESS: u32 = 0x0098_0900;
    const AUTOGAIN: u32 = 0x0098_0912;
    const GAIN: u32 = 0x0098_0913;
    let _guard = device_lock();
    let Some(device) = vivid() else {
        styx_frame::not_run::not_run(
            "vivid",
            "styx-service v4l2 camera given back",
            "no vivid capture node on this machine",
        );
        return;
    };
    let yuyv = device.formats.iter().find(|f| f.code == FourCc::YUYV);
    let Sizes::Discrete(sizes) = &yuyv.expect("YUYV").sizes else {
        panic!("vivid's webcam input lists discrete YUYV sizes");
    };
    let (first, second) = (&sizes[0], &sizes[1]);
    let id = Anchor::VideoNode(device.path.clone()).name();
    let dir = tempfile::tempdir().expect("a scratch folder");
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\n[camera.\"{id}\"]\nformat = \"YUYV\"\nwidth = {}\n\
         height = {}\n",
        dir.path().display(),
        first.width,
        first.height,
    );
    // What the node has when the service opens it: set here, and the driver's own again at the end,
    // however the test ends.
    let kept = [(AUTOGAIN, 0), (BRIGHTNESS, 90), (GAIN, 33)];
    let config = styx_v4l2::StreamConfig::new(FourCc::YUYV, first.width, first.height);
    let stream = styx_v4l2::Stream::start(&device.path, config.clone()).expect("open the node");
    let own = [BRIGHTNESS, GAIN, AUTOGAIN].map(|id| {
        let all = stream.device_controls();
        (
            id,
            all.iter()
                .find(|c| c.id == id)
                .expect("vivid has it")
                .default,
        )
    });
    for (control, value) in kept {
        stream.set_device_control(control, value).expect("set");
    }
    drop(stream);
    let _own = PutBack(&device.path, config, own);
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(SystemClock::default()),
            listers: Listers {
                native: Arc::new(Nothing),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(One(device.path.clone())),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    let line = || {
        let listed = service.ask_as(0, "list");
        let camera = listed.into_iter().find(|l| l.starts_with("camera "));
        camera.unwrap_or_default()
    };
    let streaming = |what: &str, starts: &str| {
        let deadline = Instant::now() + WAIT;
        loop {
            let line = line();
            if line.contains(" state=streaming ") && line.contains(&format!(" starts={starts} ")) {
                break;
            }
            assert!(Instant::now() < deadline, "{what}: {line}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let value = |control: u32| -> i64 {
        let answer = service.ask_as(0, &format!("getd {id} {control:#x}"));
        let words = answer.first().expect("an answer").split_ascii_whitespace();
        words
            .filter_map(|w| w.strip_prefix("value="))
            .find_map(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("{answer:?}"))
    };
    streaming("the first frames", "1");
    assert_eq!(kept.map(|(c, _)| (c, value(c))), kept);
    let claim = format!("claim {id} {ADDON} photonvision");
    assert_eq!(service.ask_as(0, &claim), ["ok"]);
    let set = |line: &str| {
        let answer = service.ask_as(ADDON, line);
        assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");
    };
    set(&format!("setd {id} {BRIGHTNESS:#x} 200"));
    set(&format!("setd {id} {GAIN:#x} 77"));
    set(&format!("setd {id} {AUTOGAIN:#x} 1"));
    set(&format!("mode {id} {}x{}", second.width, second.height));
    assert_eq!(
        next_size(&mut reader(dir.path(), &id)),
        (second.width, second.height)
    );
    assert_eq!(service.ask_as(0, &format!("unclaim {id}")), ["ok"]);
    streaming("the config's mode", "3");
    assert_eq!(
        next_size(&mut reader(dir.path(), &id)),
        (first.width, first.height)
    );
    let back = kept.map(|(c, _)| (c, value(c)));
    service.shutdown();
    assert_eq!(back, kept);
}

/// Sets a node's controls when the test ends.
struct PutBack<'a>(&'a Path, styx_v4l2::StreamConfig, [(u32, i64); 3]);

impl Drop for PutBack<'_> {
    fn drop(&mut self) {
        match styx_v4l2::Stream::start(self.0, self.1.clone()) {
            Ok(stream) => {
                for (control, value) in self.2 {
                    if let Err(e) = stream.set_device_control(control, value) {
                        eprintln!("{control:#x} not put back: {e}");
                    }
                }
            }
            Err(e) => eprintln!("{} not put back: {e}", self.0.display()),
        }
    }
}
