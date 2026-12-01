//! `modes` on a V4L2 camera: the service serves vivid's capture node (its webcam input, which
//! lists discrete sizes) and lists the node's formats and sizes as the probe gives them, the size
//! it runs marked `current`.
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
use styx_service::{Config, Deps, Discard, Listers, Nothing, Service};
use styx_v4l2::{Device, Queue, Sizes, probe, probe_input, probe_node};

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
    // Switching is its own item: refused with words for now, and the camera runs on.
    let refused = ask(&control, &format!("mode {id} {width}x{height}"));
    assert!(
        refused.len() == 1 && refused[0].contains("does not switch at run time yet"),
        "{refused:?}"
    );
    println!("proof: v4l2 modes on {}: {answer:?}", device.path.display());
    service.shutdown();
}
