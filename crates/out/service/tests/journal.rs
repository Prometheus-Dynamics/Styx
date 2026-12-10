//! The service's journal: a camera made to fault once leaves a line with its id and the reason,
//! its return leaves another, and streaming writes none per frame. Its own process: the journal's
//! record of lines ([`styx_service::journal::recent`]) is the process's, and other tests' cameras
//! would write to it.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use styx_native_run::Clock;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::journal::recent;
use styx_service::{Config, Deps, Discard, Listers, Service};

const CAMERA: &str = "lemnos:cam0-sensor";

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

struct Quick;

impl Clock for Quick {
    fn now(&self) -> Duration {
        Duration::ZERO
    }

    fn wait(&self, _for: Duration, _cancel: &AtomicBool) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn sim() -> Sim {
    Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera")
}

fn link(sim: &Sim, at: &Path) {
    let _ = std::fs::remove_file(at);
    std::os::unix::fs::symlink(sim.socket(), at).expect("link the daemon's socket");
}

fn mine() -> Vec<String> {
    recent()
        .into_iter()
        .filter(|l| l.starts_with(&format!("camera {CAMERA}: ")))
        .collect()
}

fn wait_for_line(what: &str, ok: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(line) = mine().into_iter().find(|l| ok(l)) {
            return line;
        }
        assert!(
            Instant::now() < deadline,
            "no journal line for {what}: {:#?}",
            mine()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_camera_that_faults_once_leaves_a_line_and_streaming_writes_none_per_frame() {
    let dir = tempfile::Builder::new()
        .prefix("jr")
        .tempdir()
        .expect("a scratch folder");
    let lemnos = dir.path().join("lemnos.sock");
    let daemon = sim();
    link(&daemon, &lemnos);
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\ncameras = [\"{CAMERA}\"]\nscan_ms = 100\n\
         [camera.\"{CAMERA}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\n",
        dir.path().join("styx").display(),
        lemnos.display()
    );
    let service = Service::start(
        Config::parse(&text).expect("config"),
        Deps {
            clock: Arc::new(Quick),
            listers: Listers {
                native: Arc::new(styx_service::Daemon::new(lemnos.clone())),
                libcamera: Arc::new(Nothing),
                v4l2: Arc::new(Nothing),
            },
            outlets: Arc::new(Discard),
        },
    )
    .expect("start the service");
    wait_for_line("streaming", |l| l.ends_with("streaming"));
    // Two seconds of frames (240 at 120 fps): no line for them.
    let before = mine().len();
    std::thread::sleep(Duration::from_secs(2));
    let quiet = mine();
    assert!(
        quiet.len() <= before + 1,
        "lines while streaming: {:#?}",
        &quiet[before..]
    );

    // lemnosd stops: the fault is a line with the camera's id and the reason.
    drop(daemon);
    let fault = wait_for_line("the fault", |l| {
        l.contains("state streaming -> ") && l.contains(": ")
    });
    println!("journal: {fault}");

    // It comes back: a line again.
    let daemon = sim();
    link(&daemon, &lemnos);
    let back = wait_for_line("the return", |l| l.ends_with("-> streaming"));
    println!("journal: {back}");
    service.shutdown();
    drop(daemon);
}
