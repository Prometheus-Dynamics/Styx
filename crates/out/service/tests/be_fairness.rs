//! Shared PiSP back-end fairness (`BE-FAIRNESS`) on `lemnos-camera-sim`:
//!
//! Two 60 fps synthetic cameras share a single Lemnos PiSP back-end device (`cam0-isp`) via
//! `SimBuilder::pisp().shared_back_end()`. Both run `isp = "pisp"` (no soft fallback), so every
//! processed frame must cross the one shared back-end ring.
//!
//! 1. With both cameras running at 60 fps, both receive fair shares of back-end frames with zero
//!    refusals.
//! 2. Pausing `cam1` (`sim.camera/1` `pause(1, true)`) stops frames from `cam1` while `cam0`
//!    holds its full 60 fps rate uninterrupted.
//! 3. Resuming `cam1` restores dual-camera sharing on the same open back end.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::{SynthMode, SynthSensor};
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_client::Client;
use lemnos_contract_sim_camera::SimCamera;
use styx_native_run::SystemClock;
use styx_service::{Config, Daemon, Deps, Discard, Listers, Nothing, Service, isp_socket};
use styx_socket::{IspActive, Reader};

const CAM0: &str = "lemnos:cam0-sensor";
const CAM1: &str = "lemnos:cam1-sensor";

fn wait_for_isp_reader(path: &Path, timeout: Duration) -> Reader {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(stream) = UnixStream::connect(path)
            && let Ok(reader) = Reader::connect(stream)
        {
            return reader;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for ISP socket {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(15));
    }
}

/// `camera`'s status line from the control socket's `list`.
fn status_line(control: &Path, camera: &str) -> String {
    let mut stream = UnixStream::connect(control).expect("connect to the control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    writeln!(stream, "list").expect("send");
    let prefix = format!("camera {camera} ");
    let mut found = String::new();
    for answer in BufReader::new(stream).lines() {
        let answer = answer.expect("read the answer");
        if answer.starts_with(&prefix) {
            found = answer;
        } else if answer == "ok" || answer.starts_with("err") {
            break;
        }
    }
    found
}

fn next_frame(reader: &mut Reader, timeout: Duration) -> bool {
    if let Ok(Some(frame)) = reader.next_frame() {
        drop(frame);
        return true;
    }
    let _ = reader.wait(Some(timeout));
    if let Ok(Some(frame)) = reader.next_frame() {
        drop(frame);
        return true;
    }
    false
}

fn count_frames(reader: &mut Reader, stop: &AtomicBool, counter: &AtomicU64) {
    while !stop.load(Ordering::Acquire) {
        if next_frame(reader, Duration::from_millis(20)) {
            assert_eq!(reader.isp().active, IspActive::Pisp);
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn dual_cameras_share_pisp_back_end_fairly_and_pausing_cam1_holds_cam0_rate() {
    let make_sensor = || {
        SynthSensor::default()
            .modes(vec![SynthMode::new(64, 64, 60_000)])
            .expect("valid mode")
    };
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(make_sensor())
        .synth(make_sensor())
        .pisp()
        .shared_back_end()
        .start()
        .expect("lemnos-camera-sim with shared PiSP back end starts");

    let dir = tempfile::tempdir().expect("tempdir");
    let toml = format!(
        "socket_dir = {dir:?}\n\
         lemnos_socket = {lemnos:?}\n\
         scan_ms = 50\n\
         cameras = [{CAM0:?}, {CAM1:?}]\n\
         [camera.{CAM0:?}]\n\
         width = 64\n\
         height = 64\n\
         fps_milli = 60000\n\
         isp = \"pisp\"\n\
         [camera.{CAM1:?}]\n\
         width = 64\n\
         height = 64\n\
         fps_milli = 60000\n\
         isp = \"pisp\"\n",
        dir = dir.path(),
        lemnos = sim.socket(),
    );
    let config = Config::parse(&toml).expect("valid config");
    let deps = Deps {
        clock: Arc::new(SystemClock::default()),
        listers: Listers {
            native: Arc::new(Daemon::new(sim.socket().to_path_buf())),
            libcamera: Arc::new(Nothing),
            v4l2: Arc::new(Nothing),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(config, deps).expect("service starts");

    let sock0 = isp_socket(dir.path(), CAM0, 0);
    let sock1 = isp_socket(dir.path(), CAM1, 0);
    let mut reader0 = wait_for_isp_reader(&sock0, Duration::from_secs(10));
    let mut reader1 = wait_for_isp_reader(&sock1, Duration::from_secs(10));

    // Warm up until both cameras have delivered at least one PiSP frame.
    let warm_deadline = Instant::now() + Duration::from_secs(5);
    let (mut got0, mut got1) = (false, false);
    while (!got0 || !got1) && Instant::now() < warm_deadline {
        if !got0 && next_frame(&mut reader0, Duration::from_millis(20)) {
            got0 = true;
        }
        if !got1 && next_frame(&mut reader1, Duration::from_millis(20)) {
            got1 = true;
        }
    }
    assert!(
        got0 && got1,
        "both cameras must deliver warm-up frames: cam0={got0}, cam1={got1}"
    );

    let stop = Arc::new(AtomicBool::new(false));
    let count0 = Arc::new(AtomicU64::new(0));
    let count1 = Arc::new(AtomicU64::new(0));

    let s0 = Arc::clone(&stop);
    let c0 = Arc::clone(&count0);
    let t0 = thread::spawn(move || count_frames(&mut reader0, &s0, &c0));
    let s1 = Arc::clone(&stop);
    let c1 = Arc::clone(&count1);
    let t1 = thread::spawn(move || count_frames(&mut reader1, &s1, &c1));

    // Phase 1: both cameras running at 60 fps — both get fair shares of the shared back end.
    count0.store(0, Ordering::Relaxed);
    count1.store(0, Ordering::Relaxed);
    thread::sleep(Duration::from_millis(600));
    let dual0 = count0.load(Ordering::Relaxed);
    let dual1 = count1.load(Ordering::Relaxed);
    eprintln!("BE-FAIRNESS phase 1 (dual 60 fps, 600 ms): cam0={dual0}, cam1={dual1}");
    assert!(
        dual0 >= 18 && dual1 >= 18,
        "both cameras should deliver steady 60 fps frames on the shared back end: cam0={dual0}, cam1={dual1}"
    );
    let (lo, hi) = (dual0.min(dual1), dual0.max(dual1));
    assert!(
        lo * 3 >= hi * 2,
        "shared back end should alternate fairly without starving either camera: cam0={dual0}, cam1={dual1}"
    );
    // One temporal denoise average serves one camera: on a shared back end it does not run, and
    // each camera's status says why.
    for camera in [CAM0, CAM1] {
        let line = status_line(service.control_socket(), camera);
        assert!(
            line.contains("denoise.tdn_(another_camera_shares_the_back_end"),
            "temporal denoise named as left out on a shared back end: {line}"
        );
    }

    // Phase 2: pause cam1 — nothing is posted for cam1 and cam0 holds its full 60 fps rate.
    let client = Client::connect(sim.socket(), "be-fairness-test").expect("connect lemnos");
    let mut sim_ctrl = client
        .open::<dyn SimCamera>("sim-control")
        .expect("open sim-control");
    sim_ctrl.pause(1, true).expect("pause cam1");
    // Drain any in-flight cam1 frame before measuring.
    thread::sleep(Duration::from_millis(120));
    count0.store(0, Ordering::Relaxed);
    count1.store(0, Ordering::Relaxed);
    thread::sleep(Duration::from_millis(600));
    let solo0 = count0.load(Ordering::Relaxed);
    let paused1 = count1.load(Ordering::Relaxed);
    eprintln!("BE-FAIRNESS phase 2 (cam1 paused, 600 ms): cam0={solo0}, cam1={paused1}");
    assert_eq!(
        paused1, 0,
        "paused cam1 must deliver 0 frames (nothing posted for it)"
    );
    assert!(
        solo0 >= (dual0 * 4 / 5).max(20),
        "cam0 must hold its full rate while cam1 is paused: solo0={solo0}, dual0={dual0}"
    );

    // Phase 3: resume cam1 — both cameras share the same back end again cleanly.
    sim_ctrl.pause(1, false).expect("resume cam1");
    thread::sleep(Duration::from_millis(120));
    count0.store(0, Ordering::Relaxed);
    count1.store(0, Ordering::Relaxed);
    thread::sleep(Duration::from_millis(600));
    let resumed0 = count0.load(Ordering::Relaxed);
    let resumed1 = count1.load(Ordering::Relaxed);
    eprintln!("BE-FAIRNESS phase 3 (resumed, 600 ms): cam0={resumed0}, cam1={resumed1}");
    assert!(
        resumed0 >= 18 && resumed1 >= 18,
        "both cameras should resume fair sharing: cam0={resumed0}, cam1={resumed1}"
    );

    // Neither camera had any fatal back-end refusal across all three phases.
    for status in service.statuses() {
        assert_eq!(
            status.isp.active,
            Some(IspActive::Pisp),
            "{} left PiSP: {:?}",
            status.id,
            status.isp
        );
        assert_eq!(
            status.isp.refused, 0,
            "{} had unexpected refusals: {:?}",
            status.id, status.isp
        );
    }

    // Phase 4: cam1's receiver goes gone — cam1 drops out, cam0 keeps full 60 fps on the same BE.
    sim_ctrl.receiver_gone(1).expect("mark cam1 receiver gone");
    thread::sleep(Duration::from_millis(150));
    count0.store(0, Ordering::Relaxed);
    thread::sleep(Duration::from_millis(600));
    let after_gone0 = count0.load(Ordering::Relaxed);
    eprintln!("BE-FAIRNESS phase 4 (cam1 gone, 600 ms): cam0={after_gone0}");
    assert!(
        after_gone0 >= (dual0 * 4 / 5).max(20),
        "cam0 must hold its full rate after cam1 goes gone: after_gone0={after_gone0}, dual0={dual0}"
    );
    let cam0_status = service
        .statuses()
        .into_iter()
        .find(|s| s.id == CAM0)
        .expect("cam0 status");
    assert_eq!(cam0_status.isp.active, Some(IspActive::Pisp));
    assert_eq!(cam0_status.isp.refused, 0);

    stop.store(true, Ordering::Release);
    t0.join().unwrap();
    t1.join().unwrap();
    service.shutdown();
}

#[test]
fn identity_mismatch_and_busy_job_ends_do_not_drop_the_pisp_stream() {
    use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
    use styx_frame::{BufferSize, FrameEntry, FramePool, packed_layouts};
    use styx_pisp::pisp::format::{compute_stride_align, formats};
    use styx_pisp::pisp::uapi::{BayerOrder, ImageFormatConfig};
    use styx_pisp::{Ended, Geometry, IspSettings, LiveIsp, Output};

    let make_sensor = || {
        SynthSensor::default()
            .modes(vec![SynthMode::new(64, 64, 60_000)])
            .expect("valid mode")
    };
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(make_sensor())
        .pisp()
        .start()
        .expect("sim with pisp starts");

    let client = styx_lemnos::Client::connect(sim.socket(), "be-job-end-test").expect("connect");
    let isp_dev = client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "cam0-isp")
        .expect("cam0-isp present");

    let mut input = ImageFormatConfig {
        width: 64,
        height: 64,
        format: formats::BAYER16,
        stride: 0,
        stride2: 0,
    };
    compute_stride_align(&mut input, 64);
    let out = |w, h| Output {
        media: MediaFormat::new(
            FourCc::NV12,
            Resolution::new(w, h).unwrap(),
            ColorSpace::Bt709,
            ColorRange::Limited,
        ),
        stride_align: 16,
    };
    let geometry = Geometry {
        input,
        bayer: BayerOrder::Rggb,
        outputs: [out(64, 64), out(32, 32)],
        tdn: None,
        slice_at: None,
    };
    let mut live: LiveIsp<()> =
        LiveIsp::open(&client, &isp_dev, &geometry, Duration::from_secs(2)).expect("open LiveIsp");

    // 1. Trigger a real `identity-mismatch` / lend refusal on `lemnos-driver-pisp`:
    //    `cam0-isp` has `input_lend = true`; lending a frame from an unrelated pool causes the
    //    real driver to end the lent job with `identity-mismatch` (or `not-lent`). `LiveIsp`
    //    recovers via copy fallback and completes the frame without dropping the stream.
    let raw_layouts = packed_layouts(FourCc::RG16, 64, 64, Some(64), None).unwrap();
    let raw_pool: FramePool<()> =
        FramePool::host(2, BufferSize::new(raw_layouts.span().unwrap(), 0)).unwrap();
    assert!(
        live.lend_from(&raw_pool),
        "cam0-isp supports lent inputs on lemnos-camera-sim"
    );
    let raw_format = MediaFormat::with_defaults(FourCc::RG16, Resolution::new(64, 64).unwrap());
    let raw_entry = |id| FrameEntry::new(id, id * 16_000_000, raw_format, raw_layouts);
    let settings = IspSettings::neutral(0.0);

    let frame1 = raw_pool.acquire(raw_entry(101)).unwrap();
    live.post(101, &settings, 10_000.0, &frame1)
        .expect("post lent frame");
    let ended = live.wait_any().expect("wait_any recovers without error");
    assert!(
        matches!(ended, Some(Ended::Done(ref j)) if j.identity == 101),
        "lent refusal recovered cleanly: {ended:?}"
    );
    assert_eq!(live.lend_fallbacks(), 1, "counted the lend fallback");

    // 2. Subsequent normal frames keep completing cleanly on the exact same open stream.
    for id in 102..106 {
        let frame = raw_pool.acquire(raw_entry(id)).unwrap();
        live.post(id, &settings, 10_000.0, &frame).expect("post");
        let ended = live.wait_any().expect("wait_any");
        assert!(
            matches!(ended, Some(Ended::Done(ref j)) if j.identity == id),
            "job {id} completed: {ended:?}"
        );
    }
    live.stop().expect("stop cleanly");
}
