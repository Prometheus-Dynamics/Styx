//! lemnosd's calls stall while the frames keep coming: the Raze #2 hang of 2026-12-10, where a
//! lane busy with the sensor's bus left the camera worker in a call and its frames stopped for good.
//!
//! A proxy between the session and the simulated daemon holds the daemon's answers while it is
//! told to. The frames come over the shared ring and its doorbell, not the socket, so they keep
//! coming; every call waits. The session's calls fail at the client's deadline, and the session
//! must come back from each of them: halt, schedule its retry, and return, so its owner reads its
//! commands and shows the backoff with its reason. When the answers flow again, it streams again.

use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Memory, Pace, Sim};
use lemnos_contract_camera_receiver::BayerOrder;
use lemnos_linux_sys::scm;
use styx_lemnos::Client;
use styx_native_run::{Event, Initial, Policy, Request, Session, State, SystemClock};

const CONTROLS: Initial = Initial {
    exposure_us: 8_000,
    gain_milli: 1_000,
    frame_rate_milli: 60_000,
};

/// The deadline the test gives each call, as the service gives its worker's.
const DEADLINE: Duration = Duration::from_millis(300);
/// The longest one `next_event` may take while the calls stall: the failing call, the halt's two
/// calls, and slack for a loaded machine.
const STEP_BOUND: Duration = Duration::from_millis(3_000);

/// Copies one direction of a connection, descriptors and all. While `hold` is set (answers only),
/// what the daemon sent waits here.
fn pump(from: UnixStream, mut to: UnixStream, hold: Option<Arc<AtomicBool>>) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut fds: Vec<OwnedFd> = Vec::new();
    loop {
        fds.clear();
        let read = match scm::recv_with_fds(from.as_fd(), &mut buf, &mut fds) {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        if let Some(hold) = &hold {
            while hold.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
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

/// A proxy at `path` for the daemon at `daemon`; `hold` holds the daemon's answers.
fn proxy(path: &Path, daemon: PathBuf, hold: Arc<AtomicBool>) {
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
            std::thread::spawn(move || pump(client, server, None));
            let hold = Arc::clone(&hold);
            std::thread::spawn(move || pump(s2, c2, Some(hold)));
        }
    });
}

#[test]
fn a_session_whose_calls_stall_comes_back_from_each_and_streams_when_they_answer() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .expect("start simulated camera");
    let dir = tempfile::Builder::new()
        .prefix("st")
        .tempdir()
        .expect("temp dir");
    let socket = dir.path().join("p.sock");
    let hold = Arc::new(AtomicBool::new(false));
    proxy(&socket, sim.socket().to_path_buf(), Arc::clone(&hold));
    let client = Client::connect(&socket, "styx-native-run-stall").expect("connect");
    client.set_timeout(DEADLINE);
    let found = styx_native::discover(&client).expect("discover");
    let camera = found.cameras.into_iter().next().expect("a camera");
    let request = Request {
        width: 320,
        height: 40,
        fps_milli: 60_000,
        bit_depth: Some(10),
        format: None,
        bayer: Some(BayerOrder::Rggb),
    };
    let clock = SystemClock::default();
    // Each `next_event` reports its time and the session's state here; the test thread judges.
    let (tx, rx) = mpsc::channel::<(Duration, bool, State, Option<String>)>();
    let stop = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let worker = {
            let stop = Arc::clone(&stop);
            let (client, camera) = (&client, &camera);
            scope.spawn(move || {
                let mut session = Session::new(client, camera, request, Policy::default(), &clock)
                    .with_controls(CONTROLS);
                session.start().expect("start");
                while !stop.load(Ordering::Acquire) {
                    let started = Instant::now();
                    let frame = matches!(
                        session.next_event(Duration::from_millis(50)),
                        Ok(Event::Frame(_))
                    );
                    let status = session.status();
                    let sent = tx.send((
                        started.elapsed(),
                        frame,
                        status.state,
                        status.last_error.clone(),
                    ));
                    if sent.is_err() {
                        break;
                    }
                }
                let _ = session.stop();
            })
        };
        let mut frames = 0;
        let next = |what: &str| {
            rx.recv_timeout(STEP_BOUND * 4).unwrap_or_else(|_| {
                // Free the session before failing, so the scope can end.
                hold.store(false, Ordering::Release);
                stop.store(true, Ordering::Release);
                panic!(
                    "{what}: a next_event did not come back in {:?}",
                    STEP_BOUND * 4
                )
            })
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while frames < 30 {
            assert!(Instant::now() < deadline, "no frames before the stall");
            frames += usize::from(next("streaming").1);
        }

        // The daemon's answers stall. Each call fails at its deadline; each next_event comes back
        // within its bound, and the session says it is backing off, with the reason.
        hold.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut backoff = None;
        while backoff.is_none() {
            assert!(
                Instant::now() < deadline,
                "no backoff while the calls stall"
            );
            let (took, _, state, last_error) = next("the stall");
            assert!(
                took < STEP_BOUND,
                "a next_event took {took:?} while the calls stall"
            );
            if state == State::Backoff {
                backoff = last_error;
            }
        }
        let reason = backoff.unwrap_or_default();
        println!(
            "stalled: backoff after {:?} of stalled calls: {reason}",
            Instant::now() - (deadline - Duration::from_secs(15))
        );
        assert!(!reason.is_empty(), "the backoff names its reason");
        // More steps while it stalls: each still comes back in time.
        let mut longest = Duration::ZERO;
        for _ in 0..20 {
            let (took, ..) = next("the stall, later");
            assert!(
                took < STEP_BOUND,
                "a next_event took {took:?} while the calls stall"
            );
            longest = longest.max(took);
        }
        println!("stalled: the longest of 20 next_event calls while stalled took {longest:?}");

        // The answers flow again: the session starts and frames come.
        hold.store(false, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut after = 0;
        while after < 30 {
            assert!(
                Instant::now() < deadline,
                "frames did not come back after the stall ({reason})"
            );
            let (_, frame, state, _) = next("the return");
            if frame {
                assert_eq!(state, State::Streaming);
                after += 1;
            }
        }
        stop.store(true, Ordering::Release);
        drop(rx);
        worker.join().expect("the session thread");
    });
}
