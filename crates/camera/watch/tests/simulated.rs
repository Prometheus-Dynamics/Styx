//! The watcher on Lemnos's camera simulation: `lemnosd` in this process with two synthetic
//! cameras (`lemnos-camera-sim`). Adding a camera is starting an instance; removing one is
//! dropping it. The watcher's socket path is a link to the running instance's socket, so a new
//! instance is found on the same path. A device going off and coming back is `set_power` on its
//! sensor through a second client.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use lemnos_camera_sim::Sim;
use lemnos_camera_sim::synth::SynthSensor;
use styx_lemnos::Client;
use styx_watch::{Event, Kind, Watch, WatchConfig};

/// The tests of this file share one process, and the leak test counts the process's descriptors
/// and threads, so each test holds this lock for its whole run.
static SERIAL: Mutex<()> = Mutex::new(());

const CAM0: &str = "lemnos:cam0-sensor";
const CAM1: &str = "lemnos:cam1-sensor";
const NAME: &str = "styx-watch-test";

fn test_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("styx-watch-")
        .tempdir()
        .expect("a scratch folder")
}

/// A running instance with two synthetic cameras, reached at `socket` (a link to its own socket,
/// removed when the instance is dropped).
struct Daemon {
    _sim: Sim,
    link: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.link);
    }
}

/// An instance with two cameras (`cam0-sensor`, `cam1-sensor`), reached at `socket`.
fn daemon(socket: &Path) -> Daemon {
    let sim = Sim::builder()
        .synth(SynthSensor::default())
        .synth(SynthSensor::default())
        .start()
        .expect("start the simulation");
    let _ = fs::remove_file(socket);
    std::os::unix::fs::symlink(sim.socket(), socket).expect("link the instance's socket");
    Daemon {
        _sim: sim,
        link: socket.to_path_buf(),
    }
}

/// A watcher on lemnosd at `socket`, with no sysfs nodes and no uevent socket: only native
/// cameras, so every event is the simulated backend's.
fn watch_of(socket: &Path, dir: &Path) -> Watch {
    watch_with(Client::connecting(socket, NAME), dir)
}

/// [`watch_of`], with a client of the test's.
fn watch_with(client: Client, dir: &Path) -> Watch {
    let empty = dir.join("no-video");
    fs::create_dir_all(&empty).expect("empty class dir");
    Watch::new(WatchConfig {
        client: Some(client),
        class_dir: empty,
        dev_dir: dir.join("dev"),
        netlink: false,
        libcamera: false,
    })
}

/// Polls until `done` says so, returning every event seen. Panics with what was seen on timeout.
fn until(
    watch: &mut Watch,
    within: Duration,
    what: &str,
    mut done: impl FnMut(&[Event]) -> bool,
) -> Vec<Event> {
    let deadline = Instant::now() + within;
    let mut seen = Vec::new();
    while !done(&seen) {
        assert!(
            Instant::now() < deadline,
            "{what}: timed out with {:?}",
            labels(&seen)
        );
        if let Some(event) = watch.poll(Duration::from_millis(100)) {
            seen.push(event);
        }
    }
    seen
}

fn labels(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|e| format!("{:?} {}", e.kind, e.camera.name()))
        .collect()
}

fn has(events: &[Event], kind: Kind, name: &str) -> bool {
    events
        .iter()
        .any(|e| e.kind == kind && e.camera.name() == name)
}

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fd_count() -> usize {
    fs::read_dir("/proc/self/fd")
        .map(|d| d.count())
        .unwrap_or(0)
}

fn thread_count() -> usize {
    fs::read_dir("/proc/self/task")
        .map(|d| d.count())
        .unwrap_or(0)
}

#[test]
fn add_and_remove_give_events_in_order() {
    let _serial = serial();
    let dir = test_dir();
    let socket = dir.path().join("lemnos.sock");
    let mut watch = watch_of(&socket, dir.path());
    let lemnos = daemon(&socket);

    // Added: both cameras arrive. Arrivals are in the board's order or any order, but both come
    // before anything leaves.
    let arrived = until(&mut watch, Duration::from_secs(20), "both arrive", |seen| {
        has(seen, Kind::Arrived, CAM0) && has(seen, Kind::Arrived, CAM1)
    });
    assert!(
        !arrived.iter().any(|e| e.kind == Kind::Left),
        "{:?}",
        labels(&arrived)
    );
    assert_eq!(watch.cameras().len(), 2);

    // Removed: lemnosd goes away, both leave, once each.
    drop(lemnos);
    let left = until(&mut watch, Duration::from_secs(20), "both leave", |seen| {
        has(seen, Kind::Left, CAM0) && has(seen, Kind::Left, CAM1)
    });
    assert!(
        !left.iter().any(|e| e.kind == Kind::Arrived),
        "{:?}",
        labels(&left)
    );
    assert_eq!(watch.cameras().len(), 0);

    // Added again on the same socket: they arrive again, after they left.
    let lemnos = daemon(&socket);
    let again = until(&mut watch, Duration::from_secs(20), "both return", |seen| {
        has(seen, Kind::Arrived, CAM0) && has(seen, Kind::Arrived, CAM1)
    });
    assert!(
        !again.iter().any(|e| e.kind == Kind::Left),
        "{:?}",
        labels(&again)
    );
    assert_eq!(watch.lost(), 0);
    drop(lemnos);
    drop(watch);
}

/// A daemon that is gone and back between two looks: the client is connected at both, and what the
/// first connection listed went with it.
#[test]
fn a_connection_lost_and_made_again_between_two_looks_is_noticed() {
    let _serial = serial();
    let dir = test_dir();
    let socket = dir.path().join("lemnos.sock");
    let client = Client::connecting(&socket, NAME);
    let mut watch = watch_with(client.clone(), dir.path());
    let lemnos = daemon(&socket);
    let within = Duration::from_secs(20);
    until(&mut watch, within, "both arrive", |seen| {
        has(seen, Kind::Arrived, CAM0) && has(seen, Kind::Arrived, CAM1)
    });

    // The test's copy of the client makes the connection again while the watch is not looking.
    let generation = client.generation();
    drop(lemnos);
    let lemnos = daemon(&socket);
    let deadline = Instant::now() + within;
    while client.generation() == generation || !client.is_connected() {
        assert!(Instant::now() < deadline, "the client connects again");
        let _ = client.wait_job_event(Duration::from_millis(10));
    }

    let seen = until(&mut watch, within, "both leave and return", |seen| {
        [CAM0, CAM1]
            .iter()
            .all(|cam| has(seen, Kind::Left, cam) && has(seen, Kind::Arrived, cam))
    });
    assert_eq!(seen.len(), 4, "{:?}", labels(&seen));
    assert_eq!(watch.cameras().len(), 2);
    drop(lemnos);
}

#[test]
fn a_device_that_goes_off_and_comes_back_gives_leave_then_arrive() {
    let _serial = serial();
    let dir = test_dir();
    let socket = dir.path().join("lemnos.sock");
    let mut watch = watch_of(&socket, dir.path());
    let lemnos = daemon(&socket);
    until(
        &mut watch,
        Duration::from_secs(20),
        "cam0 arrives",
        |seen| has(seen, Kind::Arrived, CAM0),
    );

    // A second client turns the sensor off, and waits until lemnosd reports it off. Lemnos sends
    // a device's state about once every 250 ms and each send carries the state then, so the off
    // has to last past one look for a client to see it (see the PR text for the sub-look case).
    let control = Client::connect(&socket, "styx-watch-control").expect("control client");
    let sensor = control
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "cam0-sensor")
        .expect("sensor")
        .index;
    control.set_power(sensor, false).expect("power off");
    let off_since = Instant::now();
    while Instant::now() < off_since + Duration::from_secs(10) {
        let state = control
            .list()
            .expect("list")
            .into_iter()
            .find(|d| d.index == sensor)
            .map(|d| d.state);
        if state == Some(lemnos_client::DeviceState::Off) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_millis(600));
    control.set_power(sensor, true).expect("power on");

    let seen = until(
        &mut watch,
        Duration::from_secs(20),
        "leave then arrive",
        |seen| has(seen, Kind::Left, CAM0) && has(seen, Kind::Arrived, CAM0),
    );
    let cam0: Vec<Kind> = seen
        .iter()
        .filter(|e| e.camera.name() == CAM0)
        .map(|e| e.kind)
        .collect();
    assert_eq!(cam0, vec![Kind::Left, Kind::Arrived], "{:?}", labels(&seen));
    println!("off for over one look: {:?}", labels(&seen));
    drop(control);
    drop(lemnos);
    drop(watch);
}

#[test]
fn cycles_of_add_and_remove_leak_no_fds_or_threads() {
    let _serial = serial();
    let dir = test_dir();
    let socket = dir.path().join("lemnos.sock");
    let cycle = |watch: &mut Watch| {
        let lemnos = daemon(&socket);
        until(watch, Duration::from_secs(20), "arrive", |seen| {
            has(seen, Kind::Arrived, CAM0) && has(seen, Kind::Arrived, CAM1)
        });
        drop(lemnos);
        until(watch, Duration::from_secs(20), "leave", |seen| {
            has(seen, Kind::Left, CAM0) && has(seen, Kind::Left, CAM1)
        });
    };
    let mut watch = watch_of(&socket, dir.path());
    // One warm-up cycle: the first use of each library opens its own descriptors once.
    cycle(&mut watch);
    let fds_before = fd_count();
    let threads_before = thread_count();
    const N: usize = 5;
    for _ in 0..N {
        cycle(&mut watch);
    }
    let fds_after = fd_count();
    let threads_after = thread_count();
    println!(
        "{N} add/remove cycles: fds {fds_before} -> {fds_after}, threads {threads_before} -> {threads_after}"
    );
    drop(watch);
    assert_eq!(fds_before, fds_after, "descriptors leaked");
    assert_eq!(threads_before, threads_after, "threads leaked");
}
