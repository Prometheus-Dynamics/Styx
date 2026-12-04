//! The preview as an Orion topic, over an in-process comm core (Orion's broker on a Unix socket,
//! as styx-orion's tests start it): nothing is encoded until a viewer subscribes; then each
//! sample is the header and a JPEG at the preview's width; a JPEG over the limit is not sent.

use crate::common;

use std::time::Duration;

use orion::topics::FieldId;
use orion::{Address, Orion};
use styx_preview::PreviewHeader;

use common::is_jpeg;
use common::orion::{META, comm_core, feed, setup, wait_until};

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
    let stats = preview.stats();
    assert!(stats.published >= 1);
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
