//! The preview as an Orion topic, over an in-process comm core (Orion's broker on a Unix socket,
//! as styx-orion's tests start it): nothing is encoded until a viewer subscribes; then each
//! sample is the header and a JPEG at the preview's width; a JPEG over the limit is not sent.

use crate::common;

use std::time::Duration;

use orion::topics::FieldId;
use orion::{Address, Orion};
use styx_preview::PreviewHeader;

use common::orion::{META, comm_core, feed, setup, wait_until};
use common::{assert_black_and_white, is_jpeg};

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
    wait_until("yuyv spv1 sample", || {
        id += 1;
        let entry = FrameEntry::new(id, id * 20_000_000, format_yuyv, layouts);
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
    wait_until("mjpg passthrough spv1 sample", || {
        id += 1;
        let entry = FrameEntry::new(id, id * 20_000_000, format_mjpg, mjpg_layouts);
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
        jpeg2,
        captured_jpeg.as_slice(),
        "MJPG passthrough must wrap JPEG bytes verbatim with zero re-encode"
    );
}
