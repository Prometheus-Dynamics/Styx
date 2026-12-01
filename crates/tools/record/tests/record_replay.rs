//! Record then replay: the frames, their identities, timestamps, layouts, metadata and bytes come
//! back exactly, from memory and from a file, and a consumer that holds every buffer has frames
//! dropped and counted.

use crate::support;

use std::io::Cursor;
use std::path::Path;

use styx_controls::FrameMetadata;
use styx_frame::{BufferSize, FramePool};
use styx_record::{Item, LOOKAHEAD_FRAMES, REPLAY_BUFFERS, Recorder, RecordingHeader, Replay};

use support::{Sample, fps30, payload_of, samples};

fn header_for(samples: &[Sample]) -> RecordingHeader {
    RecordingHeader {
        device: "sim camera".into(),
        keys: vec!["sensor-1".into(), "serial-42".into()],
        backend: "native".into(),
        format: samples[0].entry.format,
        interval: fps30(),
        payload: payload_of(samples),
    }
}

/// Records `samples` the way a camera does: each frame is a lease from the producer's pool,
/// written by the producer, then recorded from the lease.
fn record_leases(samples: &[Sample], header: &RecordingHeader) -> Vec<u8> {
    let producer: FramePool<FrameMetadata> =
        FramePool::host(REPLAY_BUFFERS, BufferSize::new(header.payload as usize, 0)).unwrap();
    let mut recorder = Recorder::new(Vec::new(), header).unwrap();
    for sample in samples {
        let mut lease = producer.acquire(sample.entry).unwrap();
        let span = sample.entry.layouts.span().unwrap();
        lease.write().unwrap().bytes()[..span].copy_from_slice(&sample.data);
        *lease.meta_mut().unwrap() = sample.meta;
        recorder.record(&lease).unwrap();
    }
    assert_eq!(recorder.frames(), samples.len() as u64);
    recorder.finish().unwrap()
}

fn assert_same(replayed: &styx_frame::FrameLease<FrameMetadata>, original: &Sample) {
    assert_eq!(replayed.id(), original.entry.id);
    assert_eq!(replayed.timestamp_ns(), original.entry.timestamp_ns);
    assert_eq!(*replayed.entry(), original.entry);
    assert_eq!(*replayed.meta(), original.meta);
    let span = original.entry.layouts.span().unwrap();
    let read = replayed.read().unwrap();
    assert_eq!(
        &read.bytes()[..span],
        &original.data[..],
        "frame bytes differ"
    );
}

#[test]
fn lease_record_then_replay_is_identical() {
    let frames = samples(7);
    let header = header_for(&frames);
    let bytes = record_leases(&frames, &header);

    let mut replay = Replay::new(Cursor::new(bytes)).unwrap();
    assert_eq!(replay.header(), &header);
    for original in &frames {
        let lease = replay.next_frame().unwrap().expect("a recorded frame");
        assert_same(&lease, original);
    }
    assert!(replay.next_frame().unwrap().is_none());
    assert_eq!(replay.delivered(), frames.len() as u64);
    assert_eq!(replay.dropped(), 0);
    assert!(!replay.truncated());
}

#[test]
fn parts_record_then_replay_is_identical() {
    let frames = samples(11);
    let header = header_for(&frames);
    let mut recorder = Recorder::new(Vec::new(), &header).unwrap();
    for f in &frames {
        recorder.record_frame(&f.entry, &f.meta, &f.data).unwrap();
    }
    let bytes = recorder.finish().unwrap();
    let mut replay = Replay::new(Cursor::new(bytes)).unwrap();
    for original in &frames {
        let lease = replay.next_frame().unwrap().expect("a recorded frame");
        assert_same(&lease, original);
    }
    assert!(replay.next_frame().unwrap().is_none());
}

#[test]
fn file_round_trip() {
    let frames = samples(23);
    let header = header_for(&frames);
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("record_replay_round_trip.styxrec");
    let mut recorder = Recorder::create(&path, &header).unwrap();
    for f in &frames {
        recorder.record_frame(&f.entry, &f.meta, &f.data).unwrap();
    }
    recorder.finish().unwrap();

    let mut replay = Replay::open(&path).unwrap();
    for original in &frames {
        let lease = replay.next_frame().unwrap().expect("a recorded frame");
        assert_same(&lease, original);
    }
    assert!(replay.next_frame().unwrap().is_none());
    assert!(!replay.truncated());
}

#[test]
fn held_buffers_drop_frames_and_count_them() {
    let frames = samples(31);
    let header = header_for(&frames);
    // Record every sample twice: eight frames, four buffers.
    let mut doubled = frames.clone();
    doubled.extend(frames.iter().cloned());
    let bytes = record_leases(&doubled, &header);

    let mut replay = Replay::new(Cursor::new(bytes)).unwrap();
    let mut held = Vec::new();
    while let Some(lease) = replay.next_frame().unwrap() {
        held.push(lease);
    }
    // `next_frame` holds no lookahead: its consumer gets every buffer.
    let buffers = REPLAY_BUFFERS + LOOKAHEAD_FRAMES;
    assert_eq!(held.len(), buffers);
    assert_eq!(replay.dropped(), (doubled.len() - buffers) as u64);
    for (lease, original) in held.iter().zip(&doubled) {
        assert_same(lease, original);
    }
}

#[test]
fn held_buffers_under_lookahead_still_leave_the_consumer_its_share() {
    let frames = samples(33);
    let header = header_for(&frames);
    let mut doubled = frames.clone();
    doubled.extend(frames.iter().cloned());
    doubled.extend(frames.iter().cloned());
    let bytes = record_leases(&doubled, &header);

    let mut replay = Replay::new(Cursor::new(bytes)).unwrap();
    let mut held = Vec::new();
    while let Some(item) = replay.next_item().unwrap() {
        if let Item::Frame(lease) = item {
            held.push(lease);
        }
    }
    // The consumer filled its REPLAY_BUFFERS while the lookahead held its own two; the frames
    // read with no buffer free were dropped; at the end the lookahead's two came out too.
    assert_eq!(held.len(), REPLAY_BUFFERS + LOOKAHEAD_FRAMES);
    assert_eq!(replay.dropped(), (doubled.len() - held.len()) as u64);
    for lease in &held[..REPLAY_BUFFERS] {
        let i = doubled
            .iter()
            .position(|d| d.entry == *lease.entry())
            .unwrap();
        assert_same(lease, &doubled[i]);
    }
}

#[test]
fn recording_cut_short_ends_at_its_last_whole_frame() {
    let frames = samples(41);
    let header = header_for(&frames);
    let mut recorder = Recorder::new(Vec::new(), &header).unwrap();
    for f in &frames {
        recorder.record_frame(&f.entry, &f.meta, &f.data).unwrap();
    }
    // No end marker: the file just stops after the last frame.
    let whole = recorder.finish().unwrap();
    let without_end = whole[..whole.len() - 1].to_vec();

    let mut replay = Replay::new(Cursor::new(without_end.clone())).unwrap();
    for original in &frames {
        assert_same(&replay.next_frame().unwrap().expect("frame"), original);
    }
    assert!(replay.next_frame().unwrap().is_none());
    assert!(
        !replay.truncated(),
        "a file that stops between records is complete"
    );

    // Every cut past the header: whole frames before it replay, the rest is refused as cut short.
    let header_end = 14 + u32::from_le_bytes(without_end[10..14].try_into().unwrap()) as usize + 4;
    for cut in header_end..without_end.len() {
        let mut replay = Replay::new(Cursor::new(without_end[..cut].to_vec()))
            .unwrap_or_else(|e| panic!("cut {cut} is past the header and must open: {e}"));
        let mut count = 0usize;
        while let Some(lease) = replay.next_frame().unwrap() {
            assert_same(&lease, &frames[count]);
            count += 1;
        }
        assert!(count < frames.len(), "cut {cut} kept every frame");
    }
}

/// `restamp_from`: the next frame gets the id and time asked for, the frames after it keep the
/// recorded spacing in ids and in time, and the sensor time moves with them.
#[test]
fn restamped_frames_keep_their_spacing_on_the_new_timeline() {
    let mut frames = samples(41);
    for f in &mut frames {
        f.meta.sensor_timestamp_ns = f.entry.timestamp_ns - 500;
    }
    let header = header_for(&frames);
    let mut replay = Replay::new(Cursor::new(record_leases(&frames, &header))).unwrap();
    // The first frame as recorded, then the rest restamped from the second on.
    let first = replay.next_frame().unwrap().unwrap();
    assert_same(&first, &frames[0]);
    replay.restamp_from(5, 7_000_000);
    let (id0, ns0) = (frames[1].entry.id, frames[1].entry.timestamp_ns);
    for original in &frames[1..] {
        let lease = replay.next_frame().unwrap().expect("a recorded frame");
        let moved = |v: u64| v + 7_000_000 - ns0;
        assert_eq!(lease.id(), original.entry.id - id0 + 5);
        assert_eq!(lease.timestamp_ns(), moved(original.entry.timestamp_ns));
        let meta = lease.meta();
        assert_eq!(
            meta.sensor_timestamp_ns,
            moved(original.meta.sensor_timestamp_ns)
        );
        assert_eq!(meta.exposure_us, original.meta.exposure_us);
        let span = original.entry.layouts.span().unwrap();
        assert_eq!(&lease.read().unwrap().bytes()[..span], &original.data[..]);
    }
}

/// `restart`: the recording plays again from its start out of the same pool (frames held from the
/// first pass still take its buffers), its stamping starts again, and another recording's frame
/// size is refused.
#[test]
fn a_restart_plays_again_from_the_same_pool() {
    let frames = samples(43);
    let header = header_for(&frames);
    let bytes = record_leases(&frames, &header);
    let mut replay = Replay::new(Cursor::new(bytes.clone())).unwrap();
    replay.restamp_from(100, 1_000);
    let mut held = Vec::new();
    while let Some(lease) = replay.next_frame().unwrap() {
        held.push(lease);
    }
    assert_eq!(held.len(), frames.len());
    let last_id = held.last().unwrap().id();

    // Again, holding every buffer but one: one frame is made, the rest are dropped, so the
    // buffers are the first pass's.
    let buffers = REPLAY_BUFFERS + LOOKAHEAD_FRAMES;
    for _ in held.len()..buffers - 1 {
        held.push(replay.pool().acquire(frames[0].entry).unwrap());
    }
    replay.restart(Cursor::new(bytes.clone())).unwrap();
    replay.restamp_from(last_id + 1, 50_000);
    let again = replay.next_frame().unwrap().expect("one free buffer");
    assert_eq!(again.id(), last_id + 1);
    assert_eq!(again.timestamp_ns(), 50_000);
    assert!(replay.next_frame().unwrap().is_none());
    assert_eq!(replay.dropped(), frames.len() as u64 - 1);
    drop(held);

    // Without a restamp, a restart plays the recording as recorded.
    replay.restart(Cursor::new(bytes)).unwrap();
    drop(again);
    assert_same(&replay.next_frame().unwrap().unwrap(), &frames[0]);

    // Another recording's frame size is refused.
    let mut other = header.clone();
    other.payload += 1;
    let other = Recorder::new(Vec::new(), &other).unwrap().finish().unwrap();
    assert!(replay.restart(Cursor::new(other)).is_err());
}
