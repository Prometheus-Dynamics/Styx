//! What a data channel costs the recorder.
//!
//! `channel_cost samples <file> [count]`: ns per `Recorder::sample` at 24, 48 and 256 bytes,
//! `count` samples each (default one million), through the recorder's own 1 MiB buffered file.
//!
//! `channel_cost stream <file> <seconds> [imu | imu-batch]`: a 120 fps 1280x800 GREY stream
//! recorded to `<file>` from a producer thread, with a 1 kHz channel of 24-byte samples beside
//! it: `imu` hands each sample to the recorder thread on its own, `imu-batch` hands them over
//! eight at a time and writes them with `Recorder::sample_batch`. The producer drops a frame when every pool buffer is still queued for the
//! recorder (as a camera drops). `<file>` may be `/dev/null`, to leave the disk out. Prints the recorder thread's CPU time per second of
//! recording, the frames and samples written, the frames dropped, and how long `record` blocked:
//! the longest call and the calls longer than a frame interval (a write the kernel held, as on a
//! writeback stall). It also samples the kernel's dirty pages (`Dirty:` in `/proc/meminfo`) every
//! 100 ms and prints the most it saw.
//!
//! A fifth word picks the recorder: `plain` (the default, [`Recorder`]: the recorder thread
//! writes, and waits when the kernel holds a write), `queued` ([`QueuedRecorder`]: the recorder
//! thread copies into a queue, a writer thread writes and `fdatasync`s every 8 MiB),
//! `queued-nosync` (the queue, with the kernel left to write back when it chooses) or
//! `queued-range` (the queue, its write-back paced by `sync_file_range` in 8 MiB windows, one
//! `fdatasync` at the end). The queue is sized for the machine
//! ([`WriteBehind::for_this_machine`]); the rule is printed at start. The queued ones also print
//! the queue's drops, its high water, and the writer's longest write and sync.

use std::fs::File;
use std::io::{self, BufWriter};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use styx_controls::FrameMetadata;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FrameLease, FramePool, packed_layouts};
use styx_record::{
    ChannelId, ChannelSpec, FileSink, QueuedRecorder, Recorder, RecordingHeader, Sink, SyncMode,
    WriteBehind,
};

fn format_dist_ms(label: &str, samples: &mut [u64]) -> String {
    if samples.is_empty() {
        return format!("{label} (0 samples)");
    }
    samples.sort_unstable();
    let n = samples.len();
    let pct = |p: usize| -> f64 {
        let idx = ((n * p).div_ceil(100)).saturating_sub(1).min(n - 1);
        samples[idx] as f64 / 1e6
    };
    let avg = samples.iter().map(|&v| u128::from(v)).sum::<u128>() as f64 / n as f64 / 1e6;
    format!(
        "{label} (n={n}): AVG={avg:.3} P50={:.3} P90={:.3} P99={:.3} MAX={:.3} ms",
        pct(50),
        pct(90),
        pct(99),
        samples[n - 1] as f64 / 1e6,
    )
}

#[derive(Default)]
struct SinkTimings {
    writes_ns: Vec<u64>,
    syncs_ns: Vec<u64>,
}

struct TimedSink {
    inner: FileSink,
    timings: Arc<Mutex<SinkTimings>>,
}

impl Sink for TimedSink {
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let t0 = monotonic_ns();
        let r = self.inner.write_all(bytes);
        let dt = monotonic_ns() - t0;
        self.timings.lock().unwrap().writes_ns.push(dt);
        r
    }

    fn sync(&mut self) -> io::Result<()> {
        let t0 = monotonic_ns();
        let r = self.inner.sync();
        let dt = monotonic_ns() - t0;
        self.timings.lock().unwrap().syncs_ns.push(dt);
        r
    }

    fn write_back(&mut self) -> io::Result<()> {
        let t0 = monotonic_ns();
        let r = self.inner.write_back();
        let dt = monotonic_ns() - t0;
        self.timings.lock().unwrap().syncs_ns.push(dt);
        r
    }
}

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;
const FPS: u64 = 120;
const POOL: usize = 4;

fn thread_cpu_ns() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn monotonic_ns() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

fn header(payload: u64) -> RecordingHeader {
    RecordingHeader {
        device: "channel cost".into(),
        keys: vec![],
        backend: "bench".into(),
        format: MediaFormat::with_defaults(FourCc::GREY, Resolution::new(WIDTH, HEIGHT).unwrap()),
        interval: None,
        payload,
    }
}

fn imu() -> ChannelSpec {
    ChannelSpec {
        name: "/imu".into(),
        encoding: "raw".into(),
        ..ChannelSpec::default()
    }
}

fn samples(path: &str, n: u64) {
    for size in [24usize, 48, 256] {
        let mut recorder = Recorder::create(path, &header(4096)).unwrap();
        let id = recorder.declare(imu()).unwrap();
        let data = vec![0x3Cu8; size];
        // Warm the writer's buffer and the caches.
        for i in 0..10_000 {
            recorder.sample(id, i, &data).unwrap();
        }
        let start = Instant::now();
        let cpu = thread_cpu_ns();
        for i in 0..n {
            recorder.sample(id, i, &data).unwrap();
        }
        let cpu = thread_cpu_ns() - cpu;
        let wall = start.elapsed().as_nanos() as u64;
        recorder.finish().unwrap();
        println!(
            "sample {size:>3} B: {:.1} ns wall, {:.1} ns cpu per sample ({} samples)",
            wall as f64 / n as f64,
            cpu as f64 / n as f64,
            n
        );
    }
}

enum Msg {
    Frame(FrameLease<FrameMetadata>),
    Sample(u64, [u8; 24]),
    Batch(u64, [[u8; 24]; BATCH]),
}

/// Samples per batch in `imu-batch`: 8 ms of a 1 kHz IMU.
const BATCH: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Plain,
    Queued,
    QueuedNoSync,
    QueuedRange,
}

/// The recorder `stream` drives: the plain one, or the queue.
enum Rec {
    Plain(Recorder<BufWriter<File>>),
    Queued(Box<QueuedRecorder>),
}

impl Rec {
    fn declare(&mut self, spec: ChannelSpec) -> ChannelId {
        match self {
            Rec::Plain(r) => r.declare(spec).unwrap(),
            Rec::Queued(r) => r.declare(spec).unwrap(),
        }
    }

    fn record(&mut self, lease: &FrameLease<FrameMetadata>) {
        match self {
            Rec::Plain(r) => r.record(lease).unwrap(),
            Rec::Queued(r) => {
                let _ = r.record(lease).unwrap();
            }
        }
    }

    fn sample(&mut self, id: ChannelId, ts: u64, data: &[u8]) {
        match self {
            Rec::Plain(r) => r.sample(id, ts, data).unwrap(),
            Rec::Queued(r) => {
                let _ = r.sample(id, ts, data).unwrap();
            }
        }
    }

    fn sample_batch<'a>(
        &mut self,
        id: ChannelId,
        batch: impl IntoIterator<Item = (u64, &'a [u8])>,
    ) {
        match self {
            Rec::Plain(r) => {
                r.sample_batch(id, batch).unwrap();
            }
            Rec::Queued(r) => {
                r.sample_batch(id, batch).unwrap();
            }
        }
    }

    /// Frames and samples written (plain) or taken into the queue, and a line of the queue's
    /// own counts.
    fn finish(self) -> (u64, u64, String) {
        match self {
            Rec::Plain(r) => {
                let counts = (r.frames(), r.samples());
                r.finish().unwrap();
                (counts.0, counts.1, String::new())
            }
            Rec::Queued(r) => {
                let s = (*r).finish().unwrap();
                (
                    s.frames,
                    s.samples,
                    format!(
                        "; queue: {} frames and {} samples dropped in {} gaps, high water {} MiB, \
                         {} syncs, longest write {:.1} ms, longest sync {:.1} ms",
                        s.frames_dropped,
                        s.samples_dropped,
                        s.gaps,
                        s.queue_high_water_bytes >> 20,
                        s.syncs,
                        s.longest_write_ns as f64 / 1e6,
                        s.longest_sync_ns as f64 / 1e6,
                    ),
                )
            }
        }
    }
}

/// `Dirty:` from `/proc/meminfo`, in KiB.
fn dirty_kib() -> u64 {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|m| {
            m.lines()
                .find(|l| l.starts_with("Dirty:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Imu {
    Off,
    Each,
    Batch,
}

fn stream(path: &str, seconds: u64, imu_mode: Imu, which: Which) {
    let layouts = packed_layouts(FourCc::GREY, WIDTH, HEIGHT, None, None).unwrap();
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(WIDTH, HEIGHT).unwrap());
    let span = layouts.span().unwrap();
    let pool: FramePool<FrameMetadata> = FramePool::host(POOL, BufferSize::new(span, 0)).unwrap();
    let (tx, rx) = mpsc::sync_channel::<Msg>(4096);
    let end = monotonic_ns() + seconds * 1_000_000_000;

    let path = path.to_owned();
    let sink_timings = Arc::new(Mutex::new(SinkTimings::default()));
    let mut recorder = match which {
        Which::Plain => {
            let file = File::create(&path).unwrap();
            Rec::Plain(
                Recorder::new(
                    BufWriter::with_capacity(1 << 20, file),
                    &header(span as u64),
                )
                .unwrap(),
            )
        }
        Which::Queued | Which::QueuedNoSync | Which::QueuedRange => {
            let (mut how, rule) = WriteBehind::for_this_machine();
            println!("{rule}");
            if which == Which::QueuedRange {
                // The same window as the default fdatasync's.
                how.sync = SyncMode::SyncRange {
                    every_bytes: 8 << 20,
                };
            }
            if which == Which::QueuedNoSync {
                how.sync = SyncMode::None;
            }
            let sink = TimedSink {
                inner: FileSink::create(&path).unwrap(),
                timings: Arc::clone(&sink_timings),
            };
            Rec::Queued(Box::new(
                QueuedRecorder::with_sink(sink, &header(span as u64), how).unwrap(),
            ))
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let dirty_max = Arc::new(AtomicU64::new(0));
    let dirty = {
        let (stop, dirty_max) = (Arc::clone(&stop), Arc::clone(&dirty_max));
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                dirty_max.fetch_max(dirty_kib(), Ordering::Relaxed);
                thread::sleep(Duration::from_millis(100));
            }
        })
    };
    let recorder = thread::spawn(move || {
        let id = recorder.declare(imu());
        let cpu = thread_cpu_ns();
        let wall = monotonic_ns();
        let frame_ns = 1_000_000_000 / FPS;
        let (mut longest, mut over) = (0u64, 0u64);
        let mut call_ns: Vec<u64> = Vec::with_capacity((seconds * FPS) as usize);
        for msg in rx {
            match msg {
                Msg::Frame(lease) => {
                    let start = monotonic_ns();
                    recorder.record(&lease);
                    let took = monotonic_ns() - start;
                    call_ns.push(took);
                    longest = longest.max(took);
                    over += u64::from(took > frame_ns);
                }
                Msg::Sample(ts, data) => recorder.sample(id, ts, &data),
                Msg::Batch(first, data) => {
                    let batch = data
                        .iter()
                        .enumerate()
                        .map(|(i, d)| (first + i as u64 * 1_000_000, &d[..]));
                    recorder.sample_batch(id, batch);
                }
            }
        }
        let cpu = thread_cpu_ns() - cpu;
        let wall = monotonic_ns() - wall;
        let (frames, samples, queue) = recorder.finish();
        (cpu, wall, frames, samples, longest, over, queue, call_ns)
    });

    let imu_thread = (imu_mode != Imu::Off).then(|| {
        let tx = tx.clone();
        thread::spawn(move || {
            let mut next = monotonic_ns();
            let mut n = 0u64;
            let mut batch = [[0u8; 24]; BATCH];
            let mut first = 0;
            while next < end {
                let now = monotonic_ns();
                if now < next {
                    thread::sleep(Duration::from_nanos(next - now));
                }
                let mut data = [0u8; 24];
                data[..8].copy_from_slice(&n.to_le_bytes());
                if imu_mode == Imu::Each {
                    tx.send(Msg::Sample(next, data)).unwrap();
                } else {
                    let k = (n % BATCH as u64) as usize;
                    if k == 0 {
                        first = next;
                    }
                    batch[k] = data;
                    if k == BATCH - 1 {
                        tx.send(Msg::Batch(first, batch)).unwrap();
                    }
                }
                n += 1;
                next += 1_000_000;
            }
        })
    });

    let mut dropped = 0u64;
    let mut sent = 0u64;
    let mut next = monotonic_ns();
    let frame_ns = 1_000_000_000 / FPS;
    let mut id = 0u64;
    while next < end {
        let now = monotonic_ns();
        if now < next {
            thread::sleep(Duration::from_nanos(next - now));
        }
        match pool.acquire(FrameEntry::new(id, next, format, layouts)) {
            Ok(mut lease) => {
                lease.write().unwrap().bytes()[0] = id as u8;
                tx.send(Msg::Frame(lease)).unwrap();
                sent += 1;
            }
            Err(_) => dropped += 1,
        }
        id += 1;
        next += frame_ns;
    }
    drop(tx);
    if let Some(t) = imu_thread {
        t.join().unwrap();
    }
    let (cpu, wall, frames, samples, longest, over, queue, mut call_ns) = recorder.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    dirty.join().unwrap();
    println!(
        "stream {WIDTH}x{HEIGHT} GREY {FPS} fps, {seconds} s, imu {}: recorder cpu {:.2}% of a core \
         ({:.1} ms/s), frames {frames}/{} written, {dropped} dropped, samples {samples}, \
         longest record {:.1} ms, {over} records over a frame interval, dirty at most {} MiB{queue}",
        match imu_mode {
            Imu::Off => "off",
            Imu::Each => "1 kHz x 24 B, each sample sent",
            Imu::Batch => "1 kHz x 24 B, sent in batches of 8",
        },
        cpu as f64 * 100.0 / wall as f64,
        cpu as f64 / (wall as f64 / 1e9) / 1e6,
        sent + dropped,
        longest as f64 / 1e6,
        dirty_max.load(Ordering::Relaxed) >> 10,
    );
    println!("  {}", format_dist_ms("record()", &mut call_ns));
    let mut t = sink_timings.lock().unwrap();
    if !t.writes_ns.is_empty() {
        println!("  {}", format_dist_ms("sink.write_all()", &mut t.writes_ns));
    }
    if !t.syncs_ns.is_empty() {
        println!(
            "  {}",
            format_dist_ms("sink.sync/write_back()", &mut t.syncs_ns)
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("samples") => samples(
            &args[2],
            args.get(3).map_or(1_000_000, |n| n.parse().unwrap()),
        ),
        Some("stream") => stream(
            &args[2],
            args[3].parse().unwrap(),
            match args.get(4).map(String::as_str) {
                Some("imu") => Imu::Each,
                Some("imu-batch") => Imu::Batch,
                _ => Imu::Off,
            },
            match args.get(5).map(String::as_str) {
                Some("queued") => Which::Queued,
                Some("queued-nosync") => Which::QueuedNoSync,
                Some("queued-range") => Which::QueuedRange,
                _ => Which::Plain,
            },
        ),
        _ => {
            eprintln!(
                "usage: channel_cost samples <file> [count] | stream <file> <seconds> [off | imu | imu-batch] [plain | queued | queued-nosync | queued-range]"
            )
        }
    }
}
