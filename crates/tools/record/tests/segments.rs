//! A recording across a camera's run-time mode switch: the segment open ends at its last whole
//! frame, and the next opens with the new mode's format in its header.

use styx_controls::FrameMetadata;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_record::{Replay, SegmentSource, Segments};

/// A frame of `w` x `h` grey, `id`, its bytes counting from `id`.
fn frame(id: u64, w: u32, h: u32) -> (FrameEntry, FrameMetadata, Vec<u8>) {
    let layouts = packed_layouts(FourCc::GREY, w, h, None, None).unwrap();
    let format = MediaFormat::with_defaults(FourCc::GREY, Resolution::new(w, h).unwrap());
    let span = layouts.span().unwrap();
    let data = (0..span).map(|i| (id as usize + i) as u8).collect();
    let meta = FrameMetadata {
        sensor_timestamp_ns: id * 1_000,
        ..FrameMetadata::default()
    };
    (FrameEntry::new(id, id * 1_000, format, layouts), meta, data)
}

fn source() -> SegmentSource {
    SegmentSource {
        device: "cam0".into(),
        keys: vec!["lemnos:cam0-sensor".into()],
        backend: "native".into(),
    }
}

/// A frame replayed: its id and bytes.
type Replayed = (u64, Vec<u8>);

/// Replays `path`: its header's size and each frame's id and bytes; and whether it was cut short.
fn replay(path: &std::path::Path) -> ((u32, u32), Vec<Replayed>, bool) {
    let mut replay = Replay::open(path).unwrap();
    let size = replay.header().format.resolution;
    let mut frames = Vec::new();
    while let Some(lease) = replay.next_frame().unwrap() {
        let span = lease.entry().layouts.span().unwrap();
        let bytes = lease.read().unwrap().bytes()[..span].to_vec();
        frames.push((lease.id(), bytes));
    }
    (
        (size.width.get(), size.height.get()),
        frames,
        replay.truncated(),
    )
}

#[test]
fn a_recording_across_a_mode_switch_ends_its_segment_on_the_last_whole_frame_and_opens_the_next_in_the_new_format()
 {
    let dir = tempfile::tempdir().unwrap();
    let mut segments = Segments::new(dir.path().join("cam0"), source());
    let before: Vec<_> = (1..=3).map(|id| frame(id, 320, 40)).collect();
    let after: Vec<_> = (4..=5).map(|id| frame(id, 640, 40)).collect();
    for (entry, meta, data) in &before {
        segments.record_frame(entry, meta, data).unwrap();
    }
    // The reader saw the stream end as reconfigured: the open segment is finished there.
    let first = segments.cut().unwrap().map(std::path::Path::to_path_buf);
    assert_eq!(first, Some(dir.path().join("cam0.0.styxrec")));
    assert_eq!(segments.cut().unwrap(), None, "nothing open after a cut");
    for (entry, meta, data) in &after {
        segments.record_frame(entry, meta, data).unwrap();
    }
    let paths = segments.finish().unwrap();
    assert_eq!(
        paths,
        vec![
            dir.path().join("cam0.0.styxrec"),
            dir.path().join("cam0.1.styxrec")
        ]
    );

    let (size, frames, truncated) = replay(&paths[0]);
    assert_eq!(
        size,
        (320, 40),
        "the first segment's header is the old mode"
    );
    assert!(!truncated, "the first segment ends on a whole frame");
    let want: Vec<_> = before.iter().map(|(e, _, d)| (e.id, d.clone())).collect();
    assert_eq!(frames, want, "every frame before the switch, whole");

    let (size, frames, truncated) = replay(&paths[1]);
    assert_eq!(size, (640, 40), "the next segment's header is the new mode");
    assert!(!truncated);
    let want: Vec<_> = after.iter().map(|(e, _, d)| (e.id, d.clone())).collect();
    assert_eq!(frames, want);
}

#[test]
fn a_frame_of_another_format_opens_the_next_segment_without_a_cut() {
    let dir = tempfile::tempdir().unwrap();
    let mut segments = Segments::new(dir.path().join("cam0"), source());
    for (entry, meta, data) in [frame(1, 320, 40), frame(2, 640, 40)] {
        segments.record_frame(&entry, &meta, &data).unwrap();
    }
    let paths = segments.finish().unwrap();
    assert_eq!(paths.len(), 2);
    assert_eq!(replay(&paths[0]).1.len(), 1);
    assert_eq!(replay(&paths[1]).0, (640, 40));
}
