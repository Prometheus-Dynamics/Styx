//! `sync_file_range(2)` as rustix carries it (vendor/rustix, upstream bytecodealliance/rustix#1718),
//! and `FileSink`'s write-back by windows on a real file: the file holds every byte written, and a
//! queued recording paced by `SyncMode::SyncRange` replays whole.
#![cfg(any(target_os = "linux", target_os = "android"))]

use std::io::Write as _;
use std::path::PathBuf;

use rustix::fs::{SyncFileRangeFlags, sync_file_range};
use styx_controls::FrameMetadata;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_record::{
    FileSink, Item, Queued, QueuedRecorder, RecordingHeader, Replay, Sink, SyncMode, WriteBehind,
};

fn scratch(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

/// The call itself: start write-out of a range, wait for the whole file, no flags, a range past
/// the end (all succeed), and a pipe (`ESPIPE`). The upstream PR's test, here because the
/// published crate leaves its tests out.
#[test]
fn sync_file_range_starts_and_waits_and_refuses_a_pipe() {
    let path = scratch("sync_file_range_call");
    let mut file = std::fs::File::create(&path).unwrap();
    file.write_all(&[7_u8; 3 * 4096]).unwrap();
    sync_file_range(&file, 0, 4096, SyncFileRangeFlags::WRITE).unwrap();
    sync_file_range(
        &file,
        0,
        0,
        SyncFileRangeFlags::WAIT_BEFORE
            | SyncFileRangeFlags::WRITE
            | SyncFileRangeFlags::WAIT_AFTER,
    )
    .unwrap();
    sync_file_range(&file, 4096, 4096, SyncFileRangeFlags::empty()).unwrap();
    sync_file_range(&file, 1 << 40, 4096, SyncFileRangeFlags::WRITE).unwrap();
    drop(file);
    std::fs::remove_file(&path).unwrap();

    let (reader, _writer) = std::io::pipe().unwrap();
    assert_eq!(
        sync_file_range(&reader, 0, 0, SyncFileRangeFlags::WRITE),
        Err(rustix::io::Errno::SPIPE)
    );
}

/// `FileSink::write_back` between writes of uneven windows, a call with nothing new, then the
/// end's sync: the file is exactly the bytes written, in order.
#[test]
fn file_sink_write_back_keeps_every_byte() {
    let path = scratch("file_sink_write_back");
    let mut sink = FileSink::create(&path).unwrap();
    let mut want = Vec::new();
    for (i, len) in [5000usize, 70_000, 1, 300_000, 4096]
        .into_iter()
        .enumerate()
    {
        let bytes: Vec<u8> = (0..len).map(|j| (i * 31 + j) as u8).collect();
        sink.write_all(&bytes).unwrap();
        want.extend_from_slice(&bytes);
        sink.write_back().unwrap();
    }
    sink.write_back().unwrap();
    sink.sync().unwrap();
    drop(sink);
    assert_eq!(std::fs::read(&path).unwrap(), want);
    std::fs::remove_file(&path).unwrap();
}

/// A queued recording to a file, paced by `SyncMode::SyncRange` in 64 KiB windows: every frame
/// is taken, the writer made a write-back per window plus the end's sync, and it replays whole.
#[test]
fn a_sync_range_recording_replays_whole() {
    const W: u32 = 160;
    const H: u32 = 120;
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(W, H).unwrap());
    let header = RecordingHeader {
        device: "sync-range".into(),
        keys: vec![],
        backend: "native".into(),
        format,
        interval: None,
        payload: u64::from(W * H),
    };
    let path = scratch("sync_range_recording.styxrec");
    let mut how = WriteBehind::with_queue_bytes(4 << 20);
    how.sync = SyncMode::SyncRange {
        every_bytes: 64 << 10,
    };
    let mut rec = QueuedRecorder::create(&path, &header, how).unwrap();
    const FRAMES: u64 = 120;
    let meta = FrameMetadata::default();
    for id in 0..FRAMES {
        let layouts = packed_layouts(FourCc::GREY, W, H, None, None).unwrap();
        let entry = FrameEntry::new(id, 1_000_000_000 + id * 8_333_333, format, layouts);
        let data = vec![id as u8; (W * H) as usize];
        assert_eq!(
            rec.record_frame(&entry, &meta, &data).unwrap(),
            Queued::Taken
        );
    }
    let stats = rec.finish().unwrap();
    assert_eq!(stats.frames_dropped, 0);
    let len = std::fs::metadata(&path).unwrap().len();
    assert_eq!(stats.written_bytes, len);
    // At least one window per 64 KiB written in whole chunks, and the end's sync.
    assert!(stats.syncs >= 2, "{stats:?}");
    let mut replay = Replay::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut ids = Vec::new();
    while let Some(item) = replay.next_item().unwrap() {
        if let Item::Frame(frame) = item {
            ids.push(frame.id());
        }
    }
    assert_eq!(ids, (0..FRAMES).collect::<Vec<_>>());
    std::fs::remove_file(&path).unwrap();
}
