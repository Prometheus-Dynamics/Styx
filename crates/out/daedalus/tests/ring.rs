//! Frames from the shared ring as `styx:frame` values. The producer and the reader are a real
//! pair over a Unix socket; the value holds the reader's ring hold until it drops.
#![cfg(all(feature = "ring", target_os = "linux"))]

use crate::support;

use std::os::unix::net::UnixStream;
use std::thread;

use styx_daedalus::{
    AUTO_SKEW_FALLBACK_NS, StereoFailure, StereoFeed, StyxFrame, latest_value, next_value,
};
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

/// A ring frame's transfer and tone curve, in this build and through `styx:frame_tone` as a
/// plugin reads them: the curve the frame was made with, and none once a later curve is sent.
#[test]
fn a_ring_frame_gives_its_transfer_and_curve_and_never_a_curve_sent_after_it() {
    let (mut producer, mut reader) = connected();
    let a = styx_format::ToneCurve::new(&[[0, 0], [16384, 30_000], [65535, 65535]]).unwrap();
    let b = styx_format::ToneCurve::new(&[[0, 0], [16384, 40_000], [65535, 65535]]).unwrap();
    let publish_curve = |producer: &mut Producer, id: u64| {
        let e = support::entry(id);
        let format = e.format.with_transfer(styx_format::Transfer::Curve);
        let entry = FrameEntry::new(id, e.timestamp_ns, format, e.layouts);
        let lease = producer.begin(entry).expect("a free buffer");
        producer.publish(lease).expect("published");
    };
    // What a plugin reads: the tone interface's own calls.
    let through_interface = |value: &StyxFrame| {
        let view = value
            .shared()
            .view::<styx_daedalus::FrameToneInterface>()
            .expect("a frame gives styx:frame_tone v1");
        // SAFETY: the view is the handle's own, called with its data while the value is held.
        let transfer = unsafe { (view.vtable().transfer)(view.data()) };
        let mut knots = [0_u16; 2 * styx_format::MAX_TONE_KNOTS];
        let mut stamp = 0_u8;
        // SAFETY: as above, with room for every knot and a byte for the stamp.
        let n = unsafe {
            (view.vtable().tone)(
                view.data(),
                knots.as_mut_ptr(),
                styx_format::MAX_TONE_KNOTS as u32,
                &mut stamp,
            )
        } as usize;
        (transfer, stamp, knots[..2 * n].to_vec())
    };
    let flat = |c: &styx_format::ToneCurve| c.knots().iter().flatten().copied().collect::<Vec<_>>();

    producer.set_tone(Some(&a));
    publish_curve(&mut producer, 1);
    let with_a = next_value(&mut reader).unwrap().expect("a frame");
    assert_eq!(with_a.transfer(), styx_format::Transfer::Curve);
    assert_eq!(with_a.tone(), Some(a));
    let (transfer, stamp, knots) = through_interface(&with_a);
    assert_eq!(transfer, u32::from(styx_format::Transfer::Curve.code()));
    assert_eq!((stamp, knots), (with_a.tone_seq(), flat(&a)));

    producer.set_tone(Some(&b));
    assert_eq!(with_a.tone(), None, "b was sent after the frame was made");
    assert!(
        through_interface(&with_a).2.is_empty(),
        "nor through the interface"
    );
    publish_curve(&mut producer, 2);
    let with_b = next_value(&mut reader).unwrap().expect("a frame");
    assert_eq!(with_b.tone(), Some(b));
    assert_ne!(with_b.tone_seq(), with_a.tone_seq());
    assert_eq!(through_interface(&with_b).2, flat(&b));

    // A frame from a lease (not a ring) has no curve to give.
    let pool: styx_frame::FramePool<()> = styx_frame::FramePool::host(1, support::SIZE).unwrap();
    let lease =
        StyxFrame::from_lease(pool.acquire(support::entry(9)).unwrap(), support::SIZE).unwrap();
    assert_eq!((lease.tone(), lease.tone_seq()), (None, 0));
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

/// A ring says on its state page how many frames a reader may hold before its reserve cuts the
/// reader off, and a stereo feed fits the frames each camera keeps waiting to it, saying so when
/// that leaves a slot one frame.
#[test]
fn a_stereo_feed_fits_its_waiting_frames_to_each_rings_hold_room() {
    let (mut left, left_reader) = connected();
    let (right, right_reader) = connected();
    // 3 buffers: a reader may hold 2 past the newest; with 1 kept back for the camera, 1.
    assert_eq!(left_reader.hold_room(), Some(2));
    left.set_keep(2);
    assert_eq!(left.set_reserve(1), 1);
    assert_eq!(left_reader.hold_room(), Some(1));
    assert_eq!(right_reader.hold_room(), Some(2));

    let mut feed = StereoFeed::new(left_reader, right_reader, 4_000_000);
    feed.set_history(1);
    assert_eq!(feed.waiting_room(), (1, 2));
    assert!(feed.history_clamped(), "left has room for 1 of 2");
    left.set_reserve(0);
    feed.set_history(1);
    assert_eq!(feed.waiting_room(), (2, 2));
    assert!(!feed.history_clamped());
    feed.set_history(2);
    assert_eq!(feed.waiting_room(), (2, 2), "4 wanted, 2 allowed");
    assert!(feed.history_clamped());
    drop((left, right));
}

/// Asked for as 0, the skew limit follows the streams: half the faster camera's period plus its
/// own stamp jitter. A limit asked for holds as it is.
#[test]
fn a_stereo_feed_skew_limit_of_0_follows_the_faster_cameras_period_and_jitter() {
    let (mut left, left_reader) = connected();
    let (mut right, right_reader) = connected();
    let mut feed = StereoFeed::new(left_reader, right_reader, 0);
    assert!(feed.max_skew_follows_streams());
    assert_eq!(feed.max_skew_ns(), AUTO_SKEW_FALLBACK_NS, "no period yet");
    // Left every 10 ms exactly; right every 40 ms, 2 ms early or late in turn.
    let base = 1_000_000_000u64;
    let mut right_id = 1000;
    for i in 0..200u64 {
        publish_at(&mut left, i + 1, base + i * 10_000_000);
        if i % 4 == 0 {
            let r = base + (i / 4) * 40_000_000;
            right_id += 1;
            publish_at(
                &mut right,
                right_id,
                if (i / 4) % 2 == 0 {
                    r - 2_000_000
                } else {
                    r + 2_000_000
                },
            );
        }
        while feed.next_pair().expect("no failure").is_some() {}
    }
    assert_eq!(
        feed.max_skew_ns(),
        5_000_000,
        "half the left camera's 10 ms, its jitter 0; the right camera's jitter not added"
    );
    feed.set_max_skew_ns(3_000_000);
    assert!(!feed.max_skew_follows_streams());
    assert_eq!(feed.max_skew_ns(), 3_000_000);
    drop((left, right));
}

#[test]
fn stereo_feed_wait_wakes_promptly_on_either_eye() {
    use std::time::{Duration, Instant};

    let (mut left, left_reader) = connected();
    let (mut right, right_reader) = connected();
    let mut feed = StereoFeed::new(left_reader, right_reader, 4_000_000);

    // Right publishes alone from a background thread while wait sleeps with a long timeout:
    // polling both eye doorbells wakes immediately rather than waiting for the timeout.
    let (tx, rx) = std::sync::mpsc::channel();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        publish_at(&mut right, 1, 1_000_000_000);
        let _ = tx.send(());
        right
    });
    let started = Instant::now();
    feed.wait(Some(Duration::from_secs(2))).expect("wait");
    let elapsed = started.elapsed();
    let _ = rx.recv();
    let mut right = t.join().expect("right thread");
    assert!(
        elapsed < Duration::from_millis(500),
        "wait on right took {elapsed:?}"
    );
    publish_at(&mut left, 1, 1_000_000_000);
    let (l, r) = feed.next_pair().expect("no err").expect("paired");
    assert_eq!((l.id(), r.id()), (1, 1));
    drop((l, r));

    // And left waking alone wakes wait immediately as well.
    let (tx2, rx2) = std::sync::mpsc::channel();
    let t2 = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        publish_at(&mut left, 2, 1_020_000_000);
        let _ = tx2.send(());
        left
    });
    let started2 = Instant::now();
    feed.wait(Some(Duration::from_secs(2))).expect("wait");
    let elapsed2 = started2.elapsed();
    let _ = rx2.recv();
    let left = t2.join().expect("left thread");
    assert!(
        elapsed2 < Duration::from_millis(500),
        "wait on left took {elapsed2:?}"
    );
    publish_at(&mut right, 2, 1_020_000_000);
    let (l, r) = feed.next_pair().expect("no err").expect("paired");
    assert_eq!((l.id(), r.id()), (2, 2));
    drop((l, r, left, right));
}
