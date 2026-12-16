//! A manual exposure on a camera whose 3A loop runs, against a daemon that answers every call in
//! 2.5 ms: the C2 stall on Raze #2 (2026-12-10 05:54:58). The set must not stop the frame loop:
//! frames keep being read and the ISP keeps being given them, through the set and after it.
//!
//! A proxy between the service and the simulated daemon holds each of the daemon's answers for
//! 2.5 ms (what each call took on the board). Frames come over the shared ring, not the socket.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_linux_sys::scm;
use styx_native_run::Clock;
use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
use styx_service::{Config, Deps, Discard, Listers, Service};

const CAMERA: &str = "lemnos:cam0-sensor";
/// What one call to lemnosd took on the board while the sensor's lane was busy.
const ANSWER_DELAY: Duration = Duration::from_micros(2_500);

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
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Copies one direction of a connection, descriptors and all; `delay` holds each message first.
fn pump(from: UnixStream, mut to: UnixStream, delay: Duration) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut fds: Vec<OwnedFd> = Vec::new();
    loop {
        fds.clear();
        let read = match scm::recv_with_fds(from.as_fd(), &mut buf, &mut fds) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        let mut sent = 0;
        if !fds.is_empty() {
            let borrowed: Vec<BorrowedFd<'_>> = fds.iter().map(AsFd::as_fd).collect();
            match scm::send_with_fds(to.as_fd(), &buf[..read], &borrowed) {
                Ok(n) => sent = n,
                Err(_) => break,
            }
        }
        if to.write_all(&buf[sent..read]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(std::net::Shutdown::Both);
    let _ = from.shutdown(std::net::Shutdown::Both);
}

/// A proxy at `path` for the daemon at `daemon` whose answers each take `ANSWER_DELAY`.
fn proxy(path: &Path, daemon: PathBuf) {
    let listener = UnixListener::bind(path).expect("bind the proxy");
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else { return };
            let Ok(server) = UnixStream::connect(&daemon) else {
                continue;
            };
            let (c2, s2) = (
                client.try_clone().expect("clone"),
                server.try_clone().expect("clone"),
            );
            std::thread::spawn(move || pump(client, server, Duration::ZERO));
            std::thread::spawn(move || pump(s2, c2, ANSWER_DELAY));
        }
    });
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

fn field(line: &str, key: &str) -> Option<String> {
    line.split_ascii_whitespace()
        .find_map(|w| w.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .map(str::to_string)
}

/// Frames read and frames the ISP made, from one `list`.
fn counts(control: &Path) -> (u64, u64) {
    let line = ask(control, "list")
        .into_iter()
        .find(|l| l.starts_with(&format!("camera {CAMERA} ")))
        .unwrap_or_default();
    let frames = field(&line, "frames")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let made = field(&line, "isp_made")
        .and_then(|v| v.split('/').next().and_then(|m| m.parse().ok()))
        .unwrap_or(0);
    (frames, made)
}

/// The counts sampled every 5 ms on a thread of their own, from before a control operation to
/// after it (an operation's answer may come only after the work it set off).
struct Sampler {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<Vec<(Instant, u64, u64)>>,
}

impl Sampler {
    fn start(control: &Path) -> Self {
        let control = control.to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut out = Vec::new();
            while !flag.load(std::sync::atomic::Ordering::Acquire) {
                let (frames, made) = counts(&control);
                out.push((Instant::now(), frames, made));
                std::thread::sleep(Duration::from_millis(5));
            }
            out
        });
        Self { stop, thread }
    }

    fn finish(self) -> Vec<(Instant, u64, u64)> {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.thread.join().expect("the sampler")
    }
}

/// Over samples from `from` to `to`: the longest time the frames read did not move, the longest
/// the ISP's frames did not, and how far each moved.
fn gaps(
    samples: &[(Instant, u64, u64)],
    from: Instant,
    to: Instant,
) -> (Duration, Duration, u64, u64) {
    let span: Vec<_> = samples
        .iter()
        .filter(|(at, ..)| *at >= from && *at <= to)
        .collect();
    let (Some(first), Some(last)) = (span.first(), span.last()) else {
        return (Duration::MAX, Duration::MAX, 0, 0);
    };
    let (mut frames_gap, mut made_gap) = (Duration::ZERO, Duration::ZERO);
    let (mut frames_at, mut made_at) = (first.0, first.0);
    let (mut frames, mut made) = (first.1, first.2);
    for (at, f, m) in &span {
        if *f != frames {
            frames = *f;
            frames_at = *at;
        }
        if *m != made {
            made = *m;
            made_at = *at;
        }
        frames_gap = frames_gap.max(*at - frames_at);
        made_gap = made_gap.max(*at - made_at);
    }
    (frames_gap, made_gap, last.1 - first.1, last.2 - first.2)
}

#[test]
fn a_manual_exposure_under_the_3a_loop_never_stops_the_frames_or_the_isp() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(SynthSensor::default())
        .pisp()
        .start()
        .expect("start simulated camera with PiSP");
    let dir = tempfile::Builder::new()
        .prefix("mh")
        .tempdir()
        .expect("a scratch folder");
    let lemnos = dir.path().join("p.sock");
    proxy(&lemnos, sim.socket().to_path_buf());
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\ncameras = [\"{CAMERA}\"]\nscan_ms = 100\n\
         [camera.\"{CAMERA}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\nisp = \"auto\"\n\
         aaa = true\n",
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
    let control = service.control_socket().to_path_buf();
    // Several seconds of the loop first: its newest request is far from frame 0, as on a board
    // that has streamed for minutes.
    let deadline = Instant::now() + Duration::from_secs(30);
    while counts(&control).1 < 600 {
        assert!(Instant::now() < deadline, "the ISP made 600 frames");
        std::thread::sleep(Duration::from_millis(20));
    }
    let sampler = Sampler::start(&control);
    let t0 = Instant::now();
    std::thread::sleep(Duration::from_secs(1));

    // The loop asks up to the frames being read (on the board it had for minutes): a change of
    // EV keeps it asking.
    for ev in ["0.5", "-0.5", "0"] {
        let answer = ask(&control, &format!("set {CAMERA} ev {ev} 0"));
        assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");
        std::thread::sleep(Duration::from_millis(200));
    }

    // The write on the board: an exposure far past the frame (157709 us at 120 fps), from the
    // next frame (frame 0).
    let t1 = Instant::now();
    let set = ask(&control, &format!("set {CAMERA} exposure 157709 0"));
    assert_eq!(set.last().map(String::as_str), Some("ok"), "{set:?}");
    std::thread::sleep(Duration::from_secs(2));
    let t2 = Instant::now();
    let cleared = ask(&control, &format!("set {CAMERA} exposure auto 0"));
    assert_eq!(
        cleared.last().map(String::as_str),
        Some("ok"),
        "{cleared:?}"
    );
    std::thread::sleep(Duration::from_secs(1));
    let t3 = Instant::now();
    // A burst: 30 sets from 6 clients at once (the control socket takes 8 connections; the
    // sampler holds one). Each set is a request of sensor calls.
    let burst: Vec<_> = (0..6u32)
        .map(|c| {
            let control = control.clone();
            std::thread::spawn(move || {
                for i in 0..5u32 {
                    let value = 1_000 + (c * 5 + i) * 50;
                    let answer = ask(&control, &format!("set {CAMERA} gain {value} 0"));
                    assert_eq!(answer.last().map(String::as_str), Some("ok"), "{answer:?}");
                }
            })
        })
        .collect();
    for client in burst {
        client.join().expect("a client");
    }
    let t4 = Instant::now();
    std::thread::sleep(Duration::from_millis(500));
    let t5 = Instant::now();
    let samples = sampler.finish();
    let burst = gaps(&samples, t3, t5);
    let before = gaps(&samples, t0, t1);
    let after = gaps(&samples, t1, t2);
    let back = gaps(&samples, t2, t3);
    service.shutdown();

    println!(
        "manual hold: before frames_gap={:?} isp_gap={:?} frames={} made={}; after the set \
         frames_gap={:?} isp_gap={:?} frames={} made={}; after auto frames_gap={:?} isp_gap={:?} \
         frames={} made={}; a burst of 30 sets from 6 clients ({:?}) frames_gap={:?} isp_gap={:?} frames={} made={}",
        before.0,
        before.1,
        before.2,
        before.3,
        after.0,
        after.1,
        after.2,
        after.3,
        back.0,
        back.1,
        back.2,
        back.3,
        t4 - t3,
        burst.0,
        burst.1,
        burst.2,
        burst.3
    );
    // 120 fps: a frame every 8.3 ms. The counts are sampled over the control socket on a loaded
    // machine (gaps of 50 to 80 ms are seen with no control work at all); 150 ms (18 frames)
    // without one is the frame loop stopped by control work. The set replayed frame by frame
    // stopped it for seconds.
    let gap = Duration::from_millis(150);
    assert!(
        before.0 < gap && before.1 < gap,
        "frames or the ISP stopped before the set: {before:?}"
    );
    assert!(
        after.0 < gap,
        "frames stopped for {:?} after the set",
        after.0
    );
    assert!(
        after.1 < gap,
        "the ISP was given no frame for {:?} after the set",
        after.1
    );
    assert!(
        back.0 < gap && back.1 < gap,
        "frames or the ISP stopped after auto: {back:?}"
    );
    // A burst is spread over frames, one set a pass: at most one set's calls between two frames.
    // Six clients queue at most six sets; the bound leaves room for the load.
    let burst_gap = Duration::from_millis(250);
    assert!(
        burst.0 < burst_gap && burst.1 < burst_gap,
        "frames or the ISP stopped in a burst of sets: {burst:?}"
    );
    // And the rate holds: at least three quarters of what it was before the set, per second.
    let rate = |frames: u64, span: Duration| frames as f64 / span.as_secs_f64();
    let (rate_before, rate_after) = (rate(before.2, t1 - t0), rate(after.2, t2 - t1));
    assert!(
        rate_after * 4.0 >= rate_before * 3.0,
        "frames read a second after the set: {rate_after:.1}, before: {rate_before:.1}"
    );
}
