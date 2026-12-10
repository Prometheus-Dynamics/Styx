//! Frames from the shared ring as `styx:frame` values. The producer and the reader are a real
//! pair over a Unix socket; the value holds the reader's ring hold until it drops.
#![cfg(all(feature = "ring", target_os = "linux"))]

use crate::support;

use std::os::unix::net::UnixStream;
use std::thread;

use styx_daedalus::{StereoFailure, StereoFeed, StyxFrame, latest_value, next_value};
use styx_frame::{FrameEntry, MemoryKind};
use styx_socket::{Limits, Producer, ProducerConfig, Reader, StreamEnd};

fn connected() -> (Producer, Reader) {
    let mut producer = Producer::new(ProducerConfig {
        payload: 4096,
        buffers: 3,
        history: 8,
    })
    .expect("a producer");
    let (ours, theirs) = UnixStream::pair().expect("a socket pair");
    let reader = thread::spawn(move || Reader::connect(theirs).expect("a reader"));
    producer.accept(ours, Limits::default()).expect("accepted");
    (producer, reader.join().expect("the reader thread"))
}

fn publish_at(producer: &mut Producer, id: u64, t: u64) {
    let e = support::entry(id);
    let entry = FrameEntry::new(id, t, e.format, e.layouts);
    let lease = producer.begin(entry).expect("a free buffer");
    producer.publish(lease).expect("published");
    producer.reclaim();
}

fn publish(producer: &mut Producer, id: u64) {
    let mut lease = producer.begin(support::entry(id)).expect("a free buffer");
    lease.write().expect("sole owner").bytes().fill(id as u8);
    producer.publish(lease).expect("published");
}

#[test]
fn a_ring_frame_is_a_styx_frame_value_that_holds_its_buffer_until_it_drops() {
    let (mut producer, mut reader) = connected();
    publish(&mut producer, 11);
    let value: StyxFrame = next_value(&mut reader).unwrap().expect("a frame");
    assert_eq!(value.id(), 11);
    assert_eq!(value.timestamp_ns(), 1_011);
    assert_eq!(value.memory_kind(), MemoryKind::Memfd);
    assert!(
        value.dmabuf().is_none(),
        "a ring frame is memfd, not a dma-buf"
    );
    assert_eq!(reader.stats().held, 1, "the value holds the ring's buffer");

    drop(value);
    assert_eq!(
        reader.stats().held,
        0,
        "the last value went: the hold is released"
    );
}

#[test]
fn the_latest_ring_frame_is_one_value_and_the_older_ones_are_passed_over() {
    let (mut producer, mut reader) = connected();
    for id in 1..=3 {
        publish(&mut producer, id);
    }
    let value = latest_value(&mut reader).unwrap().expect("a frame");
    assert_eq!(value.id(), 3);
    assert_eq!(reader.stats().superseded, 2);
    drop(value);
    assert_eq!(reader.stats().held, 0);
}

#[test]
fn a_ring_frame_exposes_its_user_metadata_through_the_frame_interface() {
    let (mut producer, mut reader) = connected();
    let mut lease = producer.begin(support::entry(42)).expect("a free buffer");
    lease.write().expect("sole owner").bytes().fill(0x5A);

    let meta = styx_controls::FrameMetadata {
        exposure_us: 12_345,
        analogue_gain_milli: 2_500,
        ..Default::default()
    };
    let mut wire = [0_u8; styx_controls::WIRE_BYTES];
    let len = meta.to_bytes(&mut wire);
    producer
        .publish_with(lease, &wire[..len])
        .expect("published with metadata");

    let value = next_value(&mut reader).unwrap().expect("a frame");
    assert_eq!(
        value.meta(&mut [0_u8; 8]),
        0,
        "buffer shorter than metadata writes nothing"
    );
    let mut out = [0_u8; styx_controls::WIRE_BYTES];
    assert_eq!(value.meta(&mut out), len);
    let decoded = styx_controls::FrameMetadata::from_bytes(&out[..len]).expect("decodes");
    assert_eq!(decoded.exposure_us, 12_345);
    assert_eq!(decoded.analogue_gain_milli, 2_500);
}

/// A stereo feed measures each camera's frame-time jitter against its own smoothed phase and
/// period, and names the camera whose read failed and whether its ring cut the reader off.
#[test]
fn a_stereo_feed_measures_each_cameras_jitter_and_names_the_side_that_failed() {
    let (mut left, left_reader) = connected();
    let (mut right, right_reader) = connected();
    let mut feed = StereoFeed::new(left_reader, right_reader, 4_000_000);
    // Left every 8 ms exactly; right every 48 ms, its stamps 2 ms early or late in turn.
    let (left_period, right_period, wobble) = (8_000_000u64, 48_000_000u64, 2_000_000u64);
    let base = 1_000_000_000u64;
    let mut right_id = 1000;
    for i in 0..120u64 {
        let t = base + i * left_period;
        publish_at(&mut left, i + 1, t);
        if i % 6 == 0 {
            let r = base + (i / 6) * right_period;
            let r = if (i / 6) % 2 == 0 {
                r - wobble
            } else {
                r + wobble
            };
            right_id += 1;
            publish_at(&mut right, right_id, r);
        }
        while feed.next_pair().expect("no failure yet").is_some() {}
    }
    let stats = feed.stats();
    assert!(stats.paired > 0, "{stats:?}");
    assert_eq!(stats.left_jitter_max_ns, 0, "left is exact: {stats:?}");
    let right_mean = stats.right_jitter_sum_ns / stats.right_jitter_samples.max(1);
    // Stamps 2 ms either side of a steady phase: each lies about 2 ms from where the phase,
    // which averages them, puts it.
    assert!(
        stats.right_jitter_samples >= 15 && (1_000_000..=4_000_000).contains(&right_mean),
        "right jitter {right_mean} ns: {stats:?}"
    );
    assert_eq!(feed.last_failure(), None);

    right.end(StreamEnd::ConsumerFault);
    let failed = loop {
        match feed.next_pair() {
            Ok(_) => continue,
            Err(_) => break feed.last_failure(),
        }
    };
    assert_eq!(
        failed,
        Some(StereoFailure {
            left: false,
            cut_off: true
        })
    );
    drop(left);
}
