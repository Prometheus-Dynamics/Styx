//! `styx.source` on a camera closed because nobody reads it (`close_unread_after_ms`): a real
//! camera service, its replayed camera `idle`, no preview and no other reader. The source's
//! connect opens the camera, and its first frame comes within [`FIRST_FRAME_BOUND`]. When the
//! source goes, the camera closes again.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

use crate::common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_abi::SharedForeign;
use daedalus_backend::Backend;
use daedalus_loader::{Loader, PluginSet};
use styx_daedalus::StyxFrame;
use styx_service::{Config, Deps, Discard, Listers, Nothing, Service, camera_socket};

const CAM: &str = "walk";
const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
/// The longest from the source's first step to its first frame. The camera opens on the connect
/// (a replay opens in milliseconds); the source tries again within 250 ms of a try that failed.
const FIRST_FRAME_BOUND: Duration = Duration::from_secs(3);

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

fn state(control: &Path) -> String {
    let line = ask(control, "list")
        .into_iter()
        .find(|l| l.split_ascii_whitespace().nth(1) == Some(CAM))
        .expect("the camera is listed");
    line.split_ascii_whitespace()
        .find_map(|w| w.strip_prefix("state="))
        .expect("a state")
        .to_string()
}

fn wait_for_state(control: &Path, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let now = state(control);
        if now == want {
            return;
        }
        assert!(Instant::now() < deadline, "state {now}, waited for {want}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_folder(folder: &Path, count: u8) {
    std::fs::create_dir_all(folder).expect("the folder");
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

#[test]
fn a_source_on_an_idle_camera_opens_it_and_takes_its_first_frame_with_no_preview() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let folder = dir.path().join("walk");
    write_folder(&folder, 4);
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\nclose_unread_after_ms = 500\n[camera.{CAM}]\n\
         replay = \"{}\"\nreplay_repeat = true\nfps_milli = 30000\n",
        dir.path().display(),
        folder.display()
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
    .expect("start the service");
    let control = service.control_socket().to_path_buf();
    // Nobody reads it: closed, no frame made.
    wait_for_state(&control, "idle");

    let mut set = PluginSet::new();
    let mut registry = Registry::new();
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    let plugin = Loader::new()
        .open(common::source_cdylib())
        .expect("load libstyx_daedalus_source.so");
    set.add(plugin, &mut registry, &mut backends)
        .expect("PluginSet::add");
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let socket = camera_socket(dir.path(), CAM);
    let consts = common::source_consts_json(&socket, None, true, 50);
    let graph_json = format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{"frame": "styx:frame"}}}},
              {{"id": "styx.source", "consts": {consts}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "frame"}}, "to": {{"node": 0, "port": "frame"}}}}
            ]
          }}
        }}"#
    );
    let graph = GraphDoc::parse(&graph_json).expect("parse graph").graph;
    let planned = plan(
        &graph,
        &registry,
        &refs,
        &daedalus::prelude::Config::default(),
    )
    .expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load host");

    let started = Instant::now();
    let frame = loop {
        host.step().expect("step");
        if let Some(value) = host.host().take_value("frame").expect("take_value") {
            let handle = value.foreign_handle().expect("a foreign value");
            break StyxFrame::checked(SharedForeign::new(handle.clone())).expect("a styx:frame");
        }
        assert!(
            started.elapsed() < FIRST_FRAME_BOUND,
            "no frame within {FIRST_FRAME_BOUND:?} of the source's first step; the camera is {}",
            state(&control)
        );
    };
    let took = started.elapsed();
    println!("first frame {took:?} after the source's first step");
    assert_eq!((frame.entry().width, frame.entry().height), (WIDTH, HEIGHT));
    let bytes = frame.bytes().expect("the frame's bytes");
    assert!(
        (1..=4).contains(&bytes[0]),
        "a frame of the folder: {}",
        bytes[0]
    );
    assert_eq!(state(&control), "streaming");
    drop(frame);

    // The source goes: nobody reads the camera, and it closes again.
    drop(host);
    wait_for_state(&control, "idle");
    service.shutdown();
}
