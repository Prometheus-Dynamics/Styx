//! The queued recorder: a caller never waits for the disk, what does not fit is dropped and
//! counted, in its stats and in the recording, and the recording replays whole.
//!
//! The disk is a sink in memory that a test can hold: closed, every write waits until the test
//! opens it (a disk that stalls for as long as the test likes), or stalled for set times.

use std::io::{self, Cursor};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use styx_controls::FrameMetadata;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_record::{
    ChannelSpec, Item, Queued, QueuedRecorder, Recorder, RecordingHeader, Replay, Sink, SyncMode,
    WriteBehind,
};

/// A sink in memory. While its gate is shut, a write waits for it to open; each stall in
/// `stalls` (bytes written before it, how long) holds the write that reaches it that long.
#[derive(Clone, Default)]
struct HeldSink {
    bytes: Arc<Mutex<Vec<u8>>>,
    open: Arc<(Mutex<bool>, Condvar)>,
    stalls: Arc<Mutex<Vec<(u64, Duration)>>>,
    syncs: Arc<Mutex<u64>>,
    /// Bytes held at each write-back call.
    write_backs: Arc<Mutex<Vec<u64>>>,
}

impl HeldSink {
    fn shut() -> Self {
        Self::default()
    }

    fn opened() -> Self {
        let sink = Self::default();
        sink.open();
        sink
    }

    fn open(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }

    fn bytes(&self) -> Vec<u8> {
        self.bytes.lock().unwrap().clone()
    }
}

impl Sink for HeldSink {
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut open = self.open.0.lock().unwrap();
        while !*open {
            open = self.open.1.wait(open).unwrap();
        }
        drop(open);
        let at = self.bytes.lock().unwrap().len() as u64;
        let stall = {
            let mut stalls = self.stalls.lock().unwrap();
            stalls
                .iter()
                .position(|&(after, _)| at >= after)
                .map(|i| stalls.remove(i).1)
        };
        if let Some(d) = stall {
            std::thread::sleep(d);
        }
        self.bytes.lock().unwrap().extend_from_slice(bytes);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        *self.syncs.lock().unwrap() += 1;
        Ok(())
    }

    fn write_back(&mut self) -> io::Result<()> {
        let at = self.bytes.lock().unwrap().len() as u64;
        self.write_backs.lock().unwrap().push(at);
        Ok(())
    }
}

const W: u32 = 200;
const H: u32 = 100;

fn header() -> RecordingHeader {
    RecordingHeader {
        device: "queued".into(),
        keys: vec![],
        backend: "native".into(),
        format: MediaFormat::with_defaults(FourCc::GREY, Resolution::new(W, H).unwrap()),
        interval: None,
        payload: u64::from(W * H),
    }
}

fn frame(id: u64) -> (FrameEntry, Vec<u8>) {
    let layouts = packed_layouts(FourCc::GREY, W, H, None, None).unwrap();
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(W, H).unwrap());
    let ts = 1_000_000_000 + id * 8_333_333;
    (
        FrameEntry::new(id, ts, format, layouts),
        vec![id as u8; (W * H) as usize],
    )
}

fn imu_spec() -> ChannelSpec {
    ChannelSpec {
        name: "/imu".into(),
        encoding: "raw".into(),
        ..ChannelSpec::default()
    }
}

/// The bytes the file header takes, and one frame record, as the plain recorder writes them
/// (the same bytes the queued one queues).
fn sizes() -> (usize, usize) {
    let head = Recorder::new(Vec::new(), &header())
        .unwrap()
        .finish()
        .unwrap()
        .len()
        - 1;
    let mut one = Recorder::new(Vec::new(), &header()).unwrap();
    let (entry, data) = frame(0);
    one.record_frame(&entry, &FrameMetadata::default(), &data)
        .unwrap();
    let with_frame = one.finish().unwrap().len() - 1;
    (head, with_frame - head)
}

/// 1 MiB in 64 KiB chunks, the default reserve (an eighth: 128 KiB), and no partly filled
/// chunk sent on a timer: what fits depends on bytes alone.
fn small() -> WriteBehind {
    let mut how = WriteBehind::with_queue_bytes(1 << 20);
    how.chunk_bytes = 64 << 10;
    how.hold = Duration::from_secs(3600);
    how.sync = SyncMode::Fdatasync {
        every_bytes: 128 << 10,
    };
    how
}

/// The disk held from the first write to the last call: every call returns (nothing waits on
/// the disk), exactly the frames that fit the queue's room for frames are taken and the rest
/// dropped, samples still go in after frames drop, and once the disk is back the recording
/// replays with one gap that says exactly what was dropped.
#[test]
fn a_held_disk_drops_exactly_what_does_not_fit_and_the_recording_says_so() {
    let (head, frame_len) = sizes();
    let sink = HeldSink::shut();
    let mut rec = QueuedRecorder::with_sink(sink.clone(), &header(), small()).unwrap();
    let imu = rec.declare(imu_spec()).unwrap();
    let declared = {
        let mut r = Recorder::new(Vec::new(), &header()).unwrap();
        r.declare(imu_spec()).unwrap();
        r.finish().unwrap().len() - 1 - head
    };

    const FRAMES: u64 = 600;
    let total = 1 << 20;
    let reserve = 128 << 10;
    let fit = ((total - head - declared - reserve) / frame_len) as u64;
    assert!(fit > 10 && fit < FRAMES, "{fit} frames fit");
    let meta = FrameMetadata::default();
    for id in 0..FRAMES {
        let (entry, data) = frame(id);
        let got = rec.record_frame(&entry, &meta, &data).unwrap();
        assert_eq!(got == Queued::Taken, id < fit, "frame {id}");
    }
    // The reserve takes samples, and the gap record ahead of the first of them.
    for i in 0..100u64 {
        let ts = 1_000_000_000 + i * 1_000_000;
        assert_eq!(rec.sample(imu, ts, &[7u8; 24]).unwrap(), Queued::Taken);
    }
    let stats = rec.stats();
    assert_eq!(stats.frames, fit);
    assert_eq!(stats.frames_dropped, FRAMES - fit);
    assert_eq!(stats.frame_bytes_dropped, (FRAMES - fit) * frame_len as u64);
    assert_eq!(
        (stats.samples, stats.samples_dropped, stats.gaps),
        (100, 0, 1)
    );
    // Samples fill the reserve, then drop too: one 24-byte sample is 43 bytes.
    let mut sample_drops = 0u64;
    for i in 0..10_000u64 {
        if rec.sample(imu, 2_000_000_000 + i, &[9u8; 24]).unwrap() == Queued::Dropped {
            sample_drops += 1;
        }
    }
    assert!(sample_drops > 0, "the reserve held 10 000 samples");
    let samples_taken = 100 + 10_000 - sample_drops;
    assert_eq!(rec.stats().samples_dropped, sample_drops);

    sink.open();
    let stats = rec.finish().unwrap();
    assert_eq!(stats.gaps, 2);
    assert!(stats.syncs > 0);
    assert_eq!(stats.written_bytes as usize, sink.bytes().len());

    let mut replay = Replay::new(Cursor::new(sink.bytes())).unwrap();
    assert_eq!(replay.version(), 3);
    let (mut frames, mut samples, mut gaps) = (Vec::new(), 0u64, Vec::new());
    while let Some(item) = replay.next_item().unwrap() {
        match item {
            Item::Frame(f) => {
                assert_eq!(f.read().unwrap().bytes()[0], f.id() as u8);
                frames.push(f.id());
            }
            Item::Sample(_) => samples += 1,
            Item::Gap(g) => gaps.push(g),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(frames, (0..fit).collect::<Vec<_>>());
    assert_eq!(samples, samples_taken);
    // Both gaps come after the last frame: the frames dropped, then the samples dropped.
    assert_eq!(gaps.len(), 1, "gaps after the last frame come out summed");
    let g = gaps[0];
    assert_eq!(
        (g.frames, g.first_frame_id, g.last_frame_id),
        (FRAMES - fit, fit, FRAMES - 1)
    );
    assert_eq!(g.frame_bytes, (FRAMES - fit) * frame_len as u64);
    assert_eq!(g.first_frame_ns, frame(fit).0.timestamp_ns);
    assert_eq!(g.last_frame_ns, frame(FRAMES - 1).0.timestamp_ns);
    assert_eq!(g.samples, sample_drops);
    assert_eq!(replay.recorder_dropped(), g);
    assert_eq!(replay.recorder_dropped_samples_of(imu), sample_drops);
    assert!(replay.end_marker() && !replay.truncated());
}

/// Frames dropped between frames taken: each gap comes out just before the frame after it,
/// and names exactly the frames missing between the two.
#[test]
fn a_gap_comes_out_before_the_next_frame_and_names_the_missing_ids() {
    let (head, frame_len) = sizes();
    let sink = HeldSink::shut();
    let mut rec = QueuedRecorder::with_sink(sink.clone(), &header(), small()).unwrap();
    let fit = ((1 << 20) - head - (128 << 10)) as u64 / frame_len as u64;
    let meta = FrameMetadata::default();
    let mut taken = Vec::new();
    for id in 0..fit + 30 {
        let (entry, data) = frame(id);
        if rec.record_frame(&entry, &meta, &data).unwrap() == Queued::Taken {
            taken.push(id);
        }
    }
    // The disk comes back: the writer drains, and later frames fit again.
    sink.open();
    let resumed = fit + 30;
    let start = Instant::now();
    let mut id = resumed;
    // Every full chunk was sent; the one being filled stays (no timer). A chunk is back in the
    // queue before the writer counts its bytes.
    let sent = ((head + fit as usize * frame_len - 1) / (64 << 10)) * (64 << 10);
    while (rec.stats().written_bytes as usize) < sent {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the writer drained"
        );
        std::thread::yield_now();
    }
    for _ in 0..5 {
        let (entry, data) = frame(id);
        assert_eq!(
            rec.record_frame(&entry, &meta, &data).unwrap(),
            Queued::Taken
        );
        taken.push(id);
        id += 1;
    }
    rec.finish().unwrap();

    let mut replay = Replay::new(Cursor::new(sink.bytes())).unwrap();
    let mut order = Vec::new();
    while let Some(item) = replay.next_item().unwrap() {
        match item {
            Item::Frame(f) => order.push(format!("f{}", f.id())),
            Item::Gap(g) => order.push(format!(
                "gap{}..{}x{}",
                g.first_frame_id, g.last_frame_id, g.frames
            )),
            other => panic!("{other:?}"),
        }
    }
    let mut expected: Vec<String> = (0..fit).map(|i| format!("f{i}")).collect();
    expected.push(format!("gap{fit}..{}x30", fit + 29));
    expected.extend((resumed..resumed + 5).map(|i| format!("f{i}")));
    assert_eq!(order, expected);
    assert_eq!(replay.recorder_dropped().frames, 30);
}

/// A disk that stalls 2.2 s while 120 fps of frames keep coming. Reports how long the longest
/// call took and the stall; fails on the accounting only, never on a time (the times depend on
/// the machine's load).
#[test]
fn a_two_second_stall_is_ridden_with_counted_drops() {
    const FRAMES: u64 = 360;
    let frame_ns = 8_333_333u64;
    let sink = HeldSink::opened();
    sink.stalls
        .lock()
        .unwrap()
        .push((2 << 20, Duration::from_millis(2_200)));
    let mut how = small();
    how.queue_bytes = 4 << 20;
    how.hold = Duration::from_millis(100);
    let mut rec = QueuedRecorder::with_sink(sink.clone(), &header(), how).unwrap();
    let meta = FrameMetadata::default();
    let (mut longest, mut taken, mut dropped) = (Duration::ZERO, 0u64, Vec::new());
    let start = Instant::now();
    for id in 0..FRAMES {
        let due = start + Duration::from_nanos(id * frame_ns);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let (entry, data) = frame(id);
        let t = Instant::now();
        let got = rec.record_frame(&entry, &meta, &data).unwrap();
        longest = longest.max(t.elapsed());
        match got {
            Queued::Taken => taken += 1,
            Queued::Dropped => dropped.push(id),
        }
    }
    let stats = rec.finish().unwrap();
    println!(
        "stall 2200 ms at 120 fps, 20 KB frames, 4 MiB queue: longest record_frame {:.3} ms, \
         frames taken {taken}, dropped {}, longest write {:.1} ms, queue high water {} KiB",
        longest.as_secs_f64() * 1e3,
        dropped.len(),
        stats.longest_write_ns as f64 / 1e6,
        stats.queue_high_water_bytes >> 10,
    );
    assert_eq!(taken + dropped.len() as u64, FRAMES);
    assert_eq!(stats.frames, taken);
    assert_eq!(stats.frames_dropped, dropped.len() as u64);

    let mut replay = Replay::new(Cursor::new(sink.bytes())).unwrap();
    let (mut ids, mut gap_ids) = (Vec::new(), Vec::new());
    while let Some(item) = replay.next_item().unwrap() {
        match item {
            Item::Frame(f) => ids.push(f.id()),
            Item::Gap(g) => {
                assert_eq!(g.frames, g.last_frame_id - g.first_frame_id + 1);
                gap_ids.extend(g.first_frame_id..=g.last_frame_id);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(ids.len() as u64, taken);
    assert_eq!(gap_ids, dropped, "the gaps name exactly the frames dropped");
    let mut all: Vec<u64> = ids.iter().chain(&gap_ids).copied().collect();
    all.sort_unstable();
    assert_eq!(all, (0..FRAMES).collect::<Vec<_>>());
    assert!(replay.end_marker());
}

/// A sink that fails: the next call says so, and every call after.
#[test]
fn a_failed_disk_is_said_on_the_next_call() {
    struct Full;
    impl Sink for Full {
        fn write_all(&mut self, _: &[u8]) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::StorageFull))
        }
        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut how = small();
    how.hold = Duration::ZERO;
    let mut rec = QueuedRecorder::with_sink(Full, &header(), how).unwrap();
    let meta = FrameMetadata::default();
    let start = Instant::now();
    let mut id = 0;
    let err = loop {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the failure came back"
        );
        let (entry, data) = frame(id);
        match rec.record_frame(&entry, &meta, &data) {
            Ok(_) => id += 1,
            Err(e) => break e,
        }
        std::thread::yield_now();
    };
    match err {
        styx_record::RecordError::Io(e) => assert_eq!(e.kind(), io::ErrorKind::StorageFull),
        other => panic!("{other:?}"),
    }
    let (entry, data) = frame(id);
    assert!(rec.record_frame(&entry, &meta, &data).is_err());
    assert!(rec.finish().is_err());
}

#[test]
fn a_queue_too_small_for_a_frame_is_refused() {
    let mut how = small();
    how.queue_bytes = 128 << 10;
    let mut h = header();
    h.payload = 200 << 10;
    assert!(QueuedRecorder::with_sink(HeldSink::opened(), &h, how).is_err());
    how.chunk_bytes = 1024;
    assert!(QueuedRecorder::with_sink(HeldSink::opened(), &header(), how).is_err());
}

/// `SyncMode::SyncRange`: the writer calls `write_back` once each window (every `every_bytes`,
/// at whole chunks) and `sync` once, at the end, never in between; the recording replays whole.
#[test]
fn sync_range_writes_back_each_window_and_syncs_once_at_the_end() {
    let sink = HeldSink::opened();
    let mut how = small();
    how.hold = Duration::ZERO;
    how.sync = SyncMode::SyncRange {
        every_bytes: 128 << 10,
    };
    let mut rec = QueuedRecorder::with_sink(sink.clone(), &header(), how).unwrap();
    let meta = FrameMetadata::default();
    const FRAMES: u64 = 200;
    for id in 0..FRAMES {
        let (entry, data) = frame(id);
        // Paced so the queue never fills: nothing drops.
        assert_eq!(
            rec.record_frame(&entry, &meta, &data).unwrap(),
            Queued::Taken,
            "frame {id}"
        );
        std::thread::sleep(Duration::from_micros(200));
    }
    let stats = rec.finish().unwrap();
    let total = sink.bytes().len() as u64;
    assert_eq!(stats.written_bytes, total);
    assert_eq!(*sink.syncs.lock().unwrap(), 1, "one sync, at the end");
    let backs = sink.write_backs.lock().unwrap().clone();
    // Each window is at least `every_bytes` past the one before, and short of it by less than a
    // chunk; no write-back is left after the last whole window but the end's sync.
    let mut last = 0u64;
    for &at in &backs {
        assert!(
            at - last >= 128 << 10,
            "a window of {} bytes: {backs:?}",
            at - last
        );
        assert!(at - last < (128 << 10) + (64 << 10), "{backs:?}");
        last = at;
    }
    assert!(
        total - last < (128 << 10) + (64 << 10),
        "{backs:?}, {total}"
    );
    assert_eq!(stats.syncs, backs.len() as u64 + 1);
    let mut replay = Replay::new(Cursor::new(sink.bytes())).unwrap();
    let mut frames = 0u64;
    while let Some(item) = replay.next_item().unwrap() {
        if matches!(item, Item::Frame(_)) {
            frames += 1;
        }
    }
    assert_eq!(frames, FRAMES);
}
