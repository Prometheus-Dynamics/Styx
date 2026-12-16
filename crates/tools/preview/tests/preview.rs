//! Preview behaviour over real rings: frames in from a source ring, JPEG frames out on the
//! preview's own ring, read by a reader in another thread.

use crate::common;

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use styx_preview::{Offer, Preview, PreviewConfig};
use styx_socket::{Frame, Reader};

use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};

use common::{assert_black_and_white, connect, is_jpeg, next_frame, now_ns, publish, size, source};

const WIDTH: u32 = 128;
const HEIGHT: u32 = 96;
const FRAME_NS: u64 = 16_666_667;

/// Offers a frame read from a ring. The preview keeps the reader's `Frame`, so the ring's hold
/// lasts as long as the preview holds the frame.
fn offer(preview: &Preview<(), Frame>, frame: Frame) -> Offer {
    let share = frame.lease().share();
    preview.offer_held(frame, &share)
}

/// Waits until `done` holds, for at most a minute: a guard against a hang, not a tolerance. Every
/// count the test checks is exact, whatever the machine's load.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Reads JPEG frames from `reader` until `want` have arrived, counting each in `read` as it comes.
fn collect(reader: &mut Reader, want: usize, read: &AtomicUsize) -> Vec<(u32, u32, bool)> {
    let mut seen = Vec::new();
    while seen.len() < want {
        match reader.next_frame().expect("output reader") {
            Some(frame) => {
                let lease = frame.lease();
                let (w, h) = size(lease);
                let bytes = lease.read().expect("readable");
                seen.push((w, h, is_jpeg(bytes.plane(0).expect("one plane").data)));
                read.fetch_add(1, Ordering::SeqCst);
            }
            None => thread::sleep(Duration::from_millis(1)),
        }
    }
    seen
}

/// The cap runs on the frames' own clock, their timestamps: 60 frames 1/60 s apart are offered,
/// and frames 0, 4, 8, ... pass a 15 fps cap. Nothing in the test runs on the wall clock: the
/// viewer is attached before the first frame, and each admitted frame is published and read
/// before the next is offered, so the counts are exact on any machine under any load.
#[test]
fn sixty_fps_source_previews_at_fifteen_as_jpeg_frames() {
    let mut ring = source(WIDTH, HEIGHT, 8);
    let mut input = connect(&mut ring);
    let preview = Preview::<(), Frame>::new(PreviewConfig::new(WIDTH, HEIGHT)).expect("preview");
    let (ours, theirs) = UnixStream::pair().expect("pair");
    preview.attach(ours);
    let read = Arc::new(AtomicUsize::new(0));
    let viewer = {
        let read = Arc::clone(&read);
        thread::spawn(move || {
            let mut output = Reader::connect(theirs).expect("output reader");
            collect(&mut output, 15, &read)
        })
    };
    wait_until("the viewer attached", || preview.stats().readers == 1);

    let base = now_ns();
    let mut admitted = 0_usize;
    for i in 0..60_u64 {
        assert!(publish(&mut ring, WIDTH, HEIGHT, i, base + i * FRAME_NS));
        let frame = next_frame(&mut input);
        match offer(&preview, frame) {
            Offer::Queued => {
                admitted += 1;
                wait_until(&format!("frame {i} published"), || {
                    preview.stats().published == admitted as u64
                });
                wait_until(&format!("frame {i} read"), || {
                    read.load(Ordering::SeqCst) == admitted
                });
            }
            Offer::RateCapped => {}
            Offer::Refused => panic!("frame {i} refused"),
        }
    }
    let frames = viewer.join().expect("viewer");
    assert_eq!(admitted, 15, "frames 0, 4, 8, ... pass the cap: 15 of 60");
    assert_eq!(frames.len(), 15, "output frames: {frames:?}");
    assert!(
        frames
            .iter()
            .all(|&(w, h, jpeg)| (w, h) == (WIDTH, HEIGHT) && jpeg)
    );
    let stats = preview.stats();
    assert_eq!(stats.offered, 60, "{stats:?}");
    assert_eq!(stats.published, 15, "{stats:?}");
    assert_eq!(stats.rate_capped, 45, "{stats:?}");
    assert_eq!(stats.refused, 0, "{stats:?}");
    assert_eq!(stats.no_buffer, 0, "{stats:?}");
    assert_eq!(stats.failed, 0, "{stats:?}");
    assert_eq!(stats.replaced, 0, "{stats:?}");
    assert_eq!(stats.readers, 1, "{stats:?}");
    assert!(stats.jpeg_bytes > 0, "{stats:?}");
}

/// An ISP's limited-range black and white reach the viewer as black and white, on a JPEG labelled
/// as one is, at the frame's own size and scaled down.
#[test]
fn black_and_white_reach_the_viewer_as_black_and_white() {
    for scale in [0, WIDTH / 2] {
        let mut ring = source(WIDTH, HEIGHT, 4);
        let mut input = connect(&mut ring);
        let config = PreviewConfig::new(WIDTH, HEIGHT).scale_width(scale);
        let preview = Preview::<(), Frame>::new(config).expect("preview");
        let (ours, theirs) = UnixStream::pair().expect("pair");
        preview.attach(ours);
        let mut output = Reader::connect(theirs).expect("output reader");
        wait_until("the viewer attached", || preview.stats().readers == 1);

        let size = Resolution::new(WIDTH, HEIGHT).expect("size");
        let format = MediaFormat::with_defaults(FourCc::NV12, size);
        assert_eq!(
            (format.color, format.range),
            (ColorSpace::Bt709, ColorRange::Limited),
            "what an ISP makes"
        );
        let layouts = packed_layouts(FourCc::NV12, WIDTH, HEIGHT, None, None).expect("layouts");
        let mut lease = ring
            .begin(FrameEntry::new(1, now_ns(), format, layouts))
            .expect("a buffer");
        {
            let mut planes = lease.write().expect("sole owner");
            planes.plane(1).expect("chroma").data.fill(128);
            let luma = planes.plane(0).expect("luma");
            for (i, y) in luma.data.iter_mut().enumerate() {
                let right = i % luma.stride >= WIDTH as usize / 2;
                *y = if right { 235 } else { 16 };
            }
        }
        ring.publish(lease).expect("publish");
        assert_eq!(offer(&preview, next_frame(&mut input)), Offer::Queued);

        let jpeg = next_frame(&mut output);
        let label = jpeg.lease().format();
        assert_eq!(
            (label.color, label.range),
            (ColorSpace::Srgb, ColorRange::Full)
        );
        let read = jpeg.lease().read().expect("readable");
        let data = read.plane(0).expect("one plane").data;
        assert_black_and_white(data);
    }
}

#[test]
fn frames_larger_than_configured_are_refused() {
    let mut ring = source(WIDTH * 2, HEIGHT * 2, 4);
    let mut input = connect(&mut ring);
    let preview = Preview::<(), Frame>::new(PreviewConfig::new(WIDTH, HEIGHT)).expect("preview");
    assert!(publish(&mut ring, WIDTH * 2, HEIGHT * 2, 1, now_ns()));
    let frame = next_frame(&mut input);
    assert_eq!(offer(&preview, frame), Offer::Refused);
    assert_eq!(preview.stats().refused, 1);
}

#[test]
fn in_process_frames_offer_without_a_ring_hold() {
    let mut ring = source(WIDTH, HEIGHT, 4);
    let mut input = connect(&mut ring);
    let preview = Preview::<()>::new(PreviewConfig::new(WIDTH, HEIGHT)).expect("preview");
    assert!(publish(&mut ring, WIDTH, HEIGHT, 1, now_ns()));
    let frame = next_frame(&mut input);
    assert_eq!(preview.offer(frame.lease()), Offer::Queued);
    assert_eq!(preview.stats().offered, 1);
}

#[test]
fn bad_configuration_is_refused_at_construction() {
    assert!(Preview::<()>::new(PreviewConfig::new(WIDTH, HEIGHT).max_fps(0.0)).is_err());
    assert!(Preview::<()>::new(PreviewConfig::new(WIDTH, HEIGHT).quality(0)).is_err());
    assert!(Preview::<()>::new(PreviewConfig::new(0, HEIGHT)).is_err());
}
