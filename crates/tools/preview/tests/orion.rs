//! The preview as an Orion topic, over an in-process comm core (Orion's broker on a Unix socket,
//! as styx-orion's tests start it): nothing is encoded until a viewer subscribes; then each
//! sample is the header and a JPEG at the preview's width; a JPEG over the limit is not sent.

use crate::common;

use std::time::Duration;

use orion::topics::FieldId;
use orion::{Address, Orion};
use styx_preview::{Offer, OrionTarget, Preview, PreviewConfig, PreviewHeader};
use styx_socket::Frame;

use common::orion::{META, comm_core, feed, setup, wait_until};
use common::{assert_black_and_white, connect, is_jpeg, now_ns, publish, source};

#[test]
fn nothing_is_encoded_until_a_viewer_subscribes_then_each_sample_is_a_header_and_a_jpeg() {
    let dir = tempfile::tempdir().expect("dir");
    let socket = dir.path().join("orion.sock");
    let (started, _stop) = comm_core(socket.clone());
    started.recv().expect("the comm core starts");
    let (mut producer, mut reader, preview) = setup(&socket, "camera0.preview", 64 * 1024);

    // No viewer: every frame the worker takes is dropped unencoded.
    let mut id = 0;
    wait_until("idle frames", || {
        id += 1;
        feed(&mut producer, &mut reader, &preview, id);
        preview.stats().idle >= 3
    });
    assert_eq!(preview.stats().published, 0);

    let viewer = Orion::connect(&Address::Local(socket.clone()), "viewer").expect("viewer");
    let mut subscriber = viewer.subscribe("camera0.preview").expect("subscribe");
    wait_until("a sample", || {
        id += 1;
        feed(&mut producer, &mut reader, &preview, id);
        let _ = subscriber.wait(Duration::from_millis(20));
        subscriber.latest(FieldId(0)).is_some()
    });
    let sample = subscriber.latest(FieldId(0)).expect("a sample");
    let (header, jpeg) = PreviewHeader::read(sample.payload).expect("a preview header");
    assert_eq!((header.width, header.height), (640, 400));
    assert_eq!(header.meta, META);
    assert_eq!(header.jpeg_len as usize, jpeg.len());
    assert!(jpeg.len() <= 64 * 1024);
    assert!(is_jpeg(jpeg), "a whole JPEG");
    // The sample is visible to the subscriber as soon as it is sent; the worker counts it under
    // its lock just after. Wait for the count, not only the sample.
    wait_until("the publish counted", || preview.stats().published >= 1);
    let stats = preview.stats();
    assert_eq!(stats.too_big, 0);
    assert_eq!(stats.readers, 1, "one subscriber");

    // Feed additional frames with spacing so live bandwidth telemetry reports non-zero rates.
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(15));
        id += 1;
        feed(&mut producer, &mut reader, &preview, id);
    }
    wait_until("bandwidth telemetry populated", || {
        let s = preview.stats();
        s.published >= 4 && s.bytes_per_sec > 0 && s.avg_frame_bytes > 0 && s.achieved_fps_milli > 0
    });
    let live = preview.stats();
    assert!(live.bytes_per_sec > 0, "{live:?}");
    assert!(live.avg_frame_bytes > 0, "{live:?}");
    assert!(live.achieved_fps_milli > 0, "{live:?}");
}

#[test]
fn a_jpeg_over_the_limit_is_not_sent() {
    let dir = tempfile::tempdir().expect("dir");
    let socket = dir.path().join("orion.sock");
    let (started, _stop) = comm_core(socket.clone());
    started.recv().expect("the comm core starts");
    // No JPEG of a 640 x 400 frame fits 64 bytes, at any quality.
    let (mut producer, mut reader, preview) = setup(&socket, "camera1.preview", 64);
    let viewer = Orion::connect(&Address::Local(socket.clone()), "viewer").expect("viewer");
    let _subscriber = viewer.subscribe("camera1.preview").expect("subscribe");
    let mut id = 0;
    wait_until("JPEGs over the limit", || {
        id += 1;
        feed(&mut producer, &mut reader, &preview, id);
        let _ = viewer.pump(Duration::from_millis(5));
        preview.stats().too_big >= 7
    });
    assert_eq!(preview.stats().published, 0);
}

#[test]
fn yuyv_and_mjpg_frames_publish_spv1_samples_with_zero_mjpg_reencode() {
    use styx_format::{FourCc, MediaFormat, Resolution};
    use styx_frame::{
        BufferMemory, BufferSize, FrameEntry, FramePool, HostMemory, Layouts, PlaneLayout,
        packed_layouts,
    };
    use styx_preview::{OrionTarget, Preview, PreviewConfig};

    let dir = tempfile::tempdir().expect("dir");
    let socket = dir.path().join("orion_uvc.sock");
    let (started, _stop) = comm_core(socket.clone());
    started.recv().expect("comm core starts");

    // 1. YUYV 1280x480 -> downscaled to 640x240 JPEG on Orion.
    let preview_yuyv = Preview::<()>::orion(
        PreviewConfig::new(2560, 1080)
            .max_fps(120.0)
            .quality(65)
            .scale_width(640),
        OrionTarget {
            address: Address::Local(socket.clone()),
            program: "styx-yuyv-test".into(),
            topic: "styx.usb:0.preview".into(),
            max_bytes: 64 * 1024,
        },
    )
    .expect("yuyv preview");

    let viewer = Orion::connect(&Address::Local(socket.clone()), "viewer").expect("viewer");
    let mut sub_yuyv = viewer.subscribe("styx.usb:0.preview").expect("sub yuyv");

    let (w, h) = (1280u32, 480u32);
    let layouts = packed_layouts(FourCc::YUYV, w, h, None, None).expect("yuyv layouts");
    let pool_yuyv: FramePool<()> = FramePool::new(
        BufferSize::new((w * h * 2) as usize, 0),
        (0..4).map(|_| Box::new(HostMemory::new((w * h * 2) as usize)) as Box<dyn BufferMemory>),
    )
    .expect("yuyv pool");
    let format_yuyv = MediaFormat::with_defaults(FourCc::YUYV, Resolution::new(w, h).unwrap());

    let mut id = 0u64;
    let base_ns = now_ns();
    wait_until("yuyv spv1 sample", || {
        id += 1;
        let entry = FrameEntry::new(id, base_ns + id * 20_000_000, format_yuyv, layouts);
        if let Ok(mut lease) = pool_yuyv.acquire(entry) {
            if let Some(mut wr) = lease.write() {
                // Limited-range black on the left, white on the right.
                for (i, px) in wr.bytes().as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let right = i % w as usize >= w as usize / 2;
                    *px = [if right { 235 } else { 16 }, 128];
                }
            }
            preview_yuyv.offer_meta(&lease, META);
        }
        let _ = sub_yuyv.wait(Duration::from_millis(20));
        sub_yuyv.latest(FieldId(0)).is_some()
    });
    let sample = sub_yuyv.latest(FieldId(0)).expect("yuyv sample");
    let (hdr, jpeg) = PreviewHeader::read(sample.payload).expect("yuyv spv1 header");
    assert_eq!((hdr.width, hdr.height), (640, 240));
    assert_eq!(hdr.meta, META);
    assert_eq!(
        sample.time.as_nanos(),
        hdr.timestamp_ns,
        "Orion sample time matches sensor capture timestamp"
    );
    assert!(is_jpeg(jpeg), "valid JPEG from YUYV");
    assert_black_and_white(jpeg);
    let captured_jpeg = jpeg.to_vec();

    // 2. MJPG passthrough: wrap the exact JPEG bytes straight into SPV1 with zero re-encode.
    let preview_mjpg = Preview::<()>::orion(
        PreviewConfig::new(2560, 1080)
            .max_fps(120.0)
            .quality(65)
            .scale_width(640),
        OrionTarget {
            address: Address::Local(socket.clone()),
            program: "styx-mjpg-test".into(),
            topic: "styx.usb:1.preview".into(),
            max_bytes: 64 * 1024,
        },
    )
    .expect("mjpg preview");
    let mut sub_mjpg = viewer.subscribe("styx.usb:1.preview").expect("sub mjpg");

    let mjpg_layouts = Layouts::new(&[PlaneLayout::new(
        0,
        captured_jpeg.len(),
        captured_jpeg.len(),
    )])
    .expect("mjpg layouts");
    let pool_mjpg: FramePool<()> = FramePool::new(
        BufferSize::new(captured_jpeg.len(), 0),
        (0..4).map(|_| Box::new(HostMemory::new(captured_jpeg.len())) as Box<dyn BufferMemory>),
    )
    .expect("mjpg pool");
    let format_mjpg = MediaFormat::with_defaults(FourCc::MJPG, Resolution::new(640, 240).unwrap());

    id = 0;
    let base_mjpg_ns = now_ns();
    wait_until("mjpg passthrough spv1 sample", || {
        id += 1;
        let entry = FrameEntry::new(
            id,
            base_mjpg_ns + id * 20_000_000,
            format_mjpg,
            mjpg_layouts,
        );
        if let Ok(mut lease) = pool_mjpg.acquire(entry) {
            if let Some(mut wr) = lease.write() {
                wr.bytes().copy_from_slice(&captured_jpeg);
            }
            preview_mjpg.offer_meta(&lease, META);
        }
        let _ = sub_mjpg.wait(Duration::from_millis(20));
        sub_mjpg.latest(FieldId(0)).is_some()
    });
    let sample2 = sub_mjpg.latest(FieldId(0)).expect("mjpg sample");
    let (hdr2, jpeg2) = PreviewHeader::read(sample2.payload).expect("mjpg spv1 header");
    assert_eq!((hdr2.width, hdr2.height), (640, 240));
    assert_eq!(
        sample2.time.as_nanos(),
        hdr2.timestamp_ns,
        "Orion MJPG sample time matches sensor capture timestamp"
    );
    assert_eq!(
        jpeg2,
        captured_jpeg.as_slice(),
        "MJPG passthrough must wrap JPEG bytes verbatim with zero re-encode"
    );
}

#[test]
fn preview_header_and_orion_sample_carry_exact_sensor_timestamp_and_sequence() {
    let dir = tempfile::tempdir().expect("dir");
    let socket = dir.path().join("orion_ts.sock");
    let (started, _stop) = comm_core(socket.clone());
    started.recv().expect("comm core");
    let (mut producer, mut reader, preview) = setup(&socket, "camera2.preview", 64 * 1024);

    let viewer = Orion::connect(&Address::Local(socket.clone()), "viewer").expect("viewer");
    let mut subscriber = viewer.subscribe("camera2.preview").expect("subscribe");

    // Wait until the preview worker notices the subscriber and publishes a warmup frame.
    let mut seq = 100_u64;
    wait_until("warmup preview", || {
        seq += 1;
        feed(&mut producer, &mut reader, &preview, seq);
        let _ = subscriber.wait(Duration::from_millis(10));
        subscriber.latest(FieldId(0)).is_some()
    });
    wait_until("warmup counted", || preview.stats().published >= 1);

    // Now publish a specific frame with a distinct non-contiguous sensor sequence and capture_ns
    // (simulating frames skipped/rate-capped earlier) and verify the SPV1 header AND Orion sample
    // timestamp carry the exact sensor `timestamp_ns` and `id`.
    let target_id = seq + 42;
    let target_ts = now_ns();
    assert!(publish(
        &mut producer,
        common::orion::WIDTH,
        common::orion::HEIGHT,
        target_id,
        target_ts
    ));
    let frame = common::next_frame(&mut reader);
    let share = frame.lease().share();
    preview.offer_held_meta(frame, &share, META);

    wait_until("target preview sample", || {
        let _ = subscriber.wait(Duration::from_millis(10));
        subscriber
            .latest(FieldId(0))
            .and_then(|s| PreviewHeader::read(s.payload).map(|(h, _)| h.sequence == target_id))
            .unwrap_or(false)
    });
    let sample = subscriber.latest(FieldId(0)).expect("target sample");
    let (hdr, _) = PreviewHeader::read(sample.payload).expect("spv1 header");
    assert_eq!(
        hdr.sequence, target_id,
        "SPV1 sequence must match sensor frame id"
    );
    assert_eq!(
        hdr.timestamp_ns, target_ts,
        "SPV1 timestamp_ns must match sensor capture_ns"
    );
    assert_eq!(
        sample.time.as_nanos(),
        target_ts,
        "Orion sample.time must match sensor capture_ns, not post-encode publish time"
    );
}

#[test]
fn wants_at_is_false_when_idle_and_skips_rate_capped_timestamps() {
    let dir = tempfile::tempdir().expect("dir");
    let socket = dir.path().join("orion_wants.sock");
    let (started, _stop) = comm_core(socket.clone());
    started.recv().expect("comm core");

    let mut producer = source(common::orion::WIDTH, common::orion::HEIGHT, 8);
    let mut reader = connect(&mut producer);
    let config = PreviewConfig::new(common::orion::WIDTH, common::orion::HEIGHT)
        .max_fps(10.0)
        .quality(60);
    let preview = Preview::<(), Frame>::orion(
        config,
        OrionTarget {
            address: Address::Local(socket.clone()),
            program: "wants".into(),
            topic: "camera.wants.preview".into(),
            max_bytes: 64 * 1024,
        },
    )
    .expect("preview");

    // Zero viewers: `wants_at` is false, zero encodes occur, and `encode_ns` stays strictly 0.
    assert!(!preview.wants_at(1_000_000_000));
    for i in 0..5_u64 {
        feed(&mut producer, &mut reader, &preview, i + 1);
    }
    let idle_stats = preview.stats();
    assert_eq!(idle_stats.published, 0);
    assert_eq!(idle_stats.encode_ns, 0);
    assert_eq!(idle_stats.idle, 5);

    // Connect a viewer and wait for the preview worker to mark itself wanted.
    let viewer = Orion::connect(&Address::Local(socket.clone()), "viewer").expect("viewer");
    let mut sub = viewer.subscribe("camera.wants.preview").expect("subscribe");
    wait_until("preview becomes wanted", || preview.is_wanted());

    let t0 = 10_000_000_000_u64;
    assert!(preview.wants_at(t0), "first frame due immediately");
    assert!(publish(
        &mut producer,
        common::orion::WIDTH,
        common::orion::HEIGHT,
        10,
        t0
    ));
    let frame = common::next_frame(&mut reader);
    let share = frame.lease().share();
    assert_eq!(preview.offer_held_meta(frame, &share, META), Offer::Queued);
    // At 10 fps (100 ms interval, 12.5 ms tolerance), a frame 8.3 ms later (120 fps) is rate-capped.
    assert!(
        !preview.wants_at(t0 + 8_333_333),
        "120 fps frame inside 10 fps cap must not be wanted"
    );
    assert!(
        preview.wants_at(t0 + 100_000_000),
        "frame at next 100 ms interval must be wanted"
    );
    wait_until("first wanted sample received", || {
        let _ = sub.wait(Duration::from_millis(10));
        sub.latest(FieldId(0)).is_some()
    });
}
