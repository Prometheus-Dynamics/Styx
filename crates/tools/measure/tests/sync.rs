//! `styx-measure sync` and `grid` on real frame sockets: producers in this process publish frames
//! with times chosen here, and the tool reads them as it reads a board's cameras.

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_measure::sync::{
    GridArgs, SyncArgs, grid_run, next_grid_point, run, wall_minus_monotonic_ns,
};
use styx_socket::{Limits, Producer, ProducerConfig};

const PERIOD: u64 = 8_333_333;

/// A camera socket at `path` whose `k`th frame has time `time(k)`, published every millisecond
/// until `stop`.
fn camera(
    path: &Path,
    stop: Arc<AtomicBool>,
    time: impl Fn(u64) -> u64 + Send + 'static,
) -> JoinHandle<()> {
    let listener = UnixListener::bind(path).expect("bind");
    thread::spawn(move || {
        let mut producer = Producer::new(ProducerConfig {
            payload: 4096,
            buffers: 4,
            history: 8,
        })
        .expect("a producer");
        let (stream, _) = listener.accept().expect("the tool connects");
        producer
            .accept(stream, Limits::default())
            .expect("accepted");
        let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(64, 32).unwrap());
        let layouts = packed_layouts(FourCc::GREY, 64, 32, None, None).unwrap();
        let mut k = 0;
        while !stop.load(Ordering::Relaxed) {
            if let Ok(lease) = producer.begin(FrameEntry::new(k, time(k), format, layouts)) {
                let _ = producer.publish(lease);
                k += 1;
            }
            producer.reclaim();
            thread::sleep(Duration::from_millis(1));
        }
    })
}

fn scratch() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let path = dir.path().to_path_buf();
    (dir, path)
}

#[test]
fn sync_pairs_two_cameras_and_reports_their_offset() {
    let (_dir, at) = scratch();
    let stop = Arc::new(AtomicBool::new(false));
    let (a, b) = (at.join("a.sock"), at.join("b.sock"));
    let base = 1_000_000_000;
    let cams = [
        camera(&a, Arc::clone(&stop), move |k| base + k * PERIOD),
        camera(&b, Arc::clone(&stop), move |k| base + k * PERIOD + 300_000),
    ];
    let result = run(&SyncArgs {
        sockets: vec![a, b],
        seconds: 0.4,
        csv: None,
    });
    stop.store(true, Ordering::Relaxed);
    cams.into_iter()
        .for_each(|c| c.join().expect("camera thread"));
    let (cameras, offsets) = result.expect("the run");
    assert!(cameras[0].times.len() > 50, "{:?}", cameras[0].times.len());
    assert_eq!(cameras[0].metadata_refused, cameras[0].times.len() as u64);
    assert_eq!(cameras[0].period_ns(), PERIOD);
    let o = &offsets[0];
    assert!(o.ns.len() + 1 >= cameras[0].times.len().min(cameras[1].times.len()));
    assert_eq!(
        (o.abs_percentile(50), o.abs_percentile(99), o.worst()),
        (300_000, 300_000, 300_000)
    );
}

#[test]
fn grid_measures_a_camera_against_whole_periods_of_shared_time() {
    let (_dir, at) = scratch();
    let stop = Arc::new(AtomicBool::new(false));
    let path = at.join("cam.sock");
    // Every frame 1.5 µs after a grid point of shared time.
    let first = next_grid_point(
        styx_measure::clock::monotonic_ns(),
        wall_minus_monotonic_ns(),
        PERIOD,
    );
    let cam = camera(&path, Arc::clone(&stop), move |k| {
        first + 1_500 + k * PERIOD
    });
    let result = grid_run(&GridArgs {
        socket: path,
        period_ns: PERIOD,
        seconds: 0.3,
        settle: 0.0,
        lock: None,
        csv: None,
    });
    stop.store(true, Ordering::Relaxed);
    cam.join().expect("camera thread");
    let run = result.expect("the run");
    assert!(run.errors.len() > 50);
    assert_eq!(run.camera.metadata_refused, run.errors.len() as u64);
    // The wall clock less the monotonic one is read at each frame: unless time sync slews the
    // wall clock meanwhile, it is the same within its read's own spread.
    for e in &run.errors {
        assert!((e - 1_500).abs() < 50_000, "error {e} ns");
    }
}

#[test]
fn shared_grid_reports_the_stamp_from_the_installed_tuning() {
    use crate::support::{
        CAMERA, daemon, socket_of, start_service_keys, test_dir, wait_publishing,
    };

    // Replacing the service alone leaves a tuning from before [timing] in place.
    let current = include_str!("../../../../data/tuning/ov9782.toml");
    let (older, _) = current.split_once("\n[timing]").expect("bundled timing");
    for (file, timed) in [(older, false), (current, true)] {
        let dir = test_dir("grid");
        let lemnos = dir.path().join("lemnos.sock");
        let _daemon = daemon(&lemnos);
        std::fs::write(dir.path().join("sensor.toml"), file).unwrap();
        let service = start_service_keys(
            dir.path(),
            &lemnos,
            &format!("tuning_dirs = [\"{}\"]\n", dir.path().display()),
            "tuning = \"sensor.toml\"\nphase_lock = true\n",
        );
        wait_publishing(&service);
        let run = grid_run(&GridArgs {
            socket: socket_of(dir.path()),
            period_ns: PERIOD,
            seconds: 0.3,
            settle: 0.0,
            lock: Some((service.control_socket().to_owned(), CAMERA.into(), true)),
            csv: None,
        })
        .expect("grid on the simulated camera");
        service.shutdown();
        assert_eq!(
            run.sent,
            Some((format!("phase {CAMERA} shared {PERIOD}"), "ok".into()))
        );
        let n = run.camera.times.len() as u64;
        assert!(n > 0);
        assert_eq!(
            (run.camera.mid_exposure, run.camera.sensor_stamp),
            if timed { (n, 0) } else { (0, n) }
        );
    }
}
