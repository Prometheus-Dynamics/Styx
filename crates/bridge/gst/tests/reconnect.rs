//! `styxsrc`'s Rust half over a real producer that goes away mid-stream and comes back on the same
//! socket: the same [`Source`] keeps running, backs off while the producer is away (its status
//! says so, with the delay until the next attempt), and delivers the new producer's frames when it
//! returns. Needs no GStreamer and no PipeWire.

use std::fmt::Write as _;
use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gststyx::{BACKOFF_CAP, LinkState, LinkStatus, Source};
use shm_ring::SampleTime;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_socket::{BeginError, Limits, Producer, ProducerConfig};

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
const PAYLOAD: usize = (WIDTH * HEIGHT * 3 / 2) as usize;

fn entry(id: u64) -> FrameEntry {
    let format = MediaFormat::with_defaults(
        FourCc::NV12,
        Resolution::new(WIDTH, HEIGHT).expect("resolution"),
    );
    let layouts = packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).expect("layouts");
    FrameEntry::new(id, SampleTime::now().as_nanos(), format, layouts)
}

fn publish(producer: &mut Producer, id: u64) {
    match producer.begin(entry(id)) {
        Ok(mut lease) => {
            let mut planes = lease.write().expect("sole owner of a new frame");
            let bytes = planes.bytes();
            let luma = (WIDTH * HEIGHT) as usize;
            bytes[..luma].fill(id as u8);
            bytes[luma..].fill(0x80);
            producer.publish(lease).expect("publish");
        }
        Err(BeginError::NoFreeBuffer) => {}
        Err(err) => panic!("begin: {err}"),
    }
}

/// A producer on `socket`, publishing until stopped. Stopping drops it, so its readers' sockets
/// close: that is what a producer going away looks like to a reader. [`start`] returns once the
/// producer is listening, so a reader's first attempt finds it: a source that tried before the
/// bind would back off (250 ms, 500, 1000, ...) and a loaded machine could push its first connect
/// past any fixed window.
struct Going {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

fn start(socket: &Path) -> Going {
    let socket: PathBuf = socket.to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let (listening, ready) = mpsc::channel();
    let thread = thread::spawn(move || {
        let _ = fs::remove_file(&socket);
        let mut producer = Producer::new(ProducerConfig {
            payload: PAYLOAD,
            buffers: 4,
            history: 8,
        })
        .expect("producer");
        let listener = UnixListener::bind(&socket).expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let _ = listening.send(());
        let mut id = 1_u64;
        while !flag.load(Ordering::Acquire) {
            while let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).expect("blocking");
                let _ = producer.accept(
                    stream,
                    Limits {
                        max_held: 2,
                        max_hold: None,
                    },
                );
            }
            publish(&mut producer, id);
            id += 1;
            thread::sleep(Duration::from_millis(3));
        }
        drop(producer);
        drop(listener);
        let _ = fs::remove_file(&socket);
    });
    ready
        .recv_timeout(HANG)
        .expect("the producer listens on its socket");
    Going { stop, thread }
}

impl Going {
    fn stop(self) {
        self.stop.store(true, Ordering::Release);
        self.thread.join().expect("producer thread");
    }
}

/// How long a phase may wait for the event it claims before the test calls it a hang. Each phase
/// ends on its event (frames counted, attempts counted), never on the clock; this bound only stops
/// a source that never gets there. It is six backoff caps: a phase's own waits are at most three
/// of the source's backoff delays (each no longer than [`BACKOFF_CAP`]) plus a connect, so twice
/// that is left for a loaded machine, and no healthy run comes near it.
const HANG: Duration = Duration::from_secs(6 * BACKOFF_CAP.as_secs());

/// What each phase saw, for the failure message: its name, how long it took, the frames it got
/// (first and last id), and the source's status at its end.
#[derive(Default)]
struct Trail {
    text: String,
    start: Option<Instant>,
}

impl Trail {
    fn phase(&mut self, name: &str, took: Duration, ids: &[u64], status: &LinkStatus) {
        let t0 = *self.start.get_or_insert_with(Instant::now);
        let _ = writeln!(
            self.text,
            "  {name}: {took:?} (at {:?}), {} frames (ids {:?}..{:?}), status {status:?}",
            t0.elapsed(),
            ids.len(),
            ids.first(),
            ids.last(),
        );
    }

    /// Fails with `what`, the source's status now, and every phase so far.
    #[track_caller]
    fn check(&self, ok: bool, what: impl FnOnce() -> String, source: &Source) {
        assert!(
            ok,
            "{}\n  source now: {:?}\nphases:\n{}",
            what(),
            source.status(),
            self.text
        );
    }
}

/// Pulls frames from `source` until `done` holds on the ids so far and the source's status, or
/// until [`HANG`] has passed, and returns the ids and how long it took. A phase ends on the event
/// it claims, not after a fixed time: the producer's pace and the backoff's own delays decide
/// when that is.
fn pull_until(
    source: &mut Source,
    mut done: impl FnMut(&[u64], &LinkStatus) -> bool,
) -> (Vec<u64>, Duration) {
    let t0 = Instant::now();
    let mut ids = Vec::new();
    while t0.elapsed() < HANG && !done(&ids, &source.status()) {
        if let Some(frame) = source.next(Duration::from_millis(5)) {
            ids.push(frame.id());
        }
    }
    (ids, t0.elapsed())
}

/// Pulls frames from `source` for `for_` and returns their ids.
fn pull(source: &mut Source, for_: Duration) -> Vec<u64> {
    let until = Instant::now() + for_;
    let mut ids = Vec::new();
    while Instant::now() < until {
        if let Some(frame) = source.next(Duration::from_millis(5)) {
            ids.push(frame.id());
        }
    }
    ids
}

#[test]
fn the_source_keeps_running_across_its_producer_going_away_and_coming_back() {
    let socket = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("gst-reconnect.sock");
    let mut trail = Trail::default();
    let t0 = Instant::now();
    let first = start(&socket);
    let mut source = Source::new(&socket);
    trail.phase(
        "first producer listening",
        t0.elapsed(),
        &[],
        &source.status(),
    );

    // The source connects and the first producer's frames arrive: thirty of them.
    let (before, took) = pull_until(&mut source, |ids, _| ids.len() >= 30);
    trail.phase("first producer's frames", took, &before, &source.status());
    trail.check(
        before.len() >= 30,
        || format!("frames from the first producer: {}", before.len()),
        &source,
    );
    trail.check(
        source.status().state == LinkState::Streaming,
        || "streaming from the first producer".into(),
        &source,
    );
    println!(
        "proof: first producer delivered {} frames, status {:?}",
        before.len(),
        source.status()
    );

    // The producer goes away. The source records it and waits out the backoff, without giving up:
    // three failed attempts, each after one of its waits.
    let t0 = Instant::now();
    first.stop();
    trail.phase(
        "first producer stopped",
        t0.elapsed(),
        &[],
        &source.status(),
    );
    let (away, took) = pull_until(&mut source, |_, status| status.failures >= 3);
    let status = source.status();
    trail.phase("producer away", took, &away, &status);
    println!(
        "proof: producer away, delivered {}, status {status:?}",
        away.len()
    );
    trail.check(
        away.is_empty(),
        || "no frames while the producer is away".into(),
        &source,
    );
    trail.check(
        status.state == LinkState::Waiting,
        || "waiting while away".into(),
        &source,
    );
    trail.check(
        status.failures >= 3,
        || format!("reconnect attempts while away: {}", status.failures),
        &source,
    );
    trail.check(
        status.next_delay.is_some(),
        || "the next delay is reported".into(),
        &source,
    );
    trail.check(
        status.last_error.is_some(),
        || "the last error is reported".into(),
        &source,
    );

    // A new producer on the same socket: the same source delivers its frames again, after the wait
    // it is in (no longer than the cap) and its reconnect. Thirty frames, then on.
    let t0 = Instant::now();
    let second = start(&socket);
    trail.phase(
        "second producer listening",
        t0.elapsed(),
        &[],
        &source.status(),
    );
    let (resumed, took) = pull_until(&mut source, |ids, _| ids.len() >= 30);
    let status = source.status();
    trail.phase("second producer's frames", took, &resumed, &status);
    println!(
        "proof: producer returned, delivered {} frames, status {status:?}",
        resumed.len()
    );
    trail.check(
        resumed.len() >= 30,
        || format!("frames resumed: {}", resumed.len()),
        &source,
    );
    trail.check(
        status.state == LinkState::Streaming,
        || "streaming from the second producer".into(),
        &source,
    );
    trail.check(
        status.connects == 2,
        || format!("connects: {}", status.connects),
        &source,
    );
    trail.check(
        resumed.windows(2).all(|pair| pair[0] < pair[1]),
        || "the resumed frames arrive in publication order".into(),
        &source,
    );

    // A manual stop ends delivery and the connection. Nothing may come for a while after it: this
    // window is the claim itself (no frame after a stop), so a slow machine only makes it stricter.
    source.stop();
    trail.check(
        source.status().state == LinkState::Stopped,
        || "stopped".into(),
        &source,
    );
    let after = pull(&mut source, Duration::from_millis(200));
    trail.check(
        after.is_empty(),
        || format!("frames after the stop: {}", after.len()),
        &source,
    );
    second.stop();
}
