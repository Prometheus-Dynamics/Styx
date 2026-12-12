//! A folder of JPEG images replayed as an MJPEG camera: each image's bytes one `MJPG` frame, as
//! they are, in name order, at the rate given; ids and times, a restart, a held pool dropping and
//! counting, and the refusals naming the file. Nothing is decoded, so the images here are only
//! what the size is read from: a start-of-image, a frame header and bytes after it.

use std::path::Path;

use styx_format::FourCc;
use styx_record::{JpegFolder, RecordError, holds_jpeg, jpeg_size};

/// A JPEG-shaped image of `w` x `h`: SOI, an APP0, a SOF0 header, then `tail` bytes of `seed`.
fn image(w: u16, h: u16, seed: u8, tail: usize) -> Vec<u8> {
    let mut b = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x4A, 0x46];
    let [h1, h0] = h.to_be_bytes();
    let [w1, w0] = w.to_be_bytes();
    b.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 8, h1, h0, w1, w0, 1, 1, 0x11, 0]);
    b.extend((0..tail).map(|i| seed.wrapping_add(i as u8)));
    b.extend_from_slice(&[0xFF, 0xD9]);
    b
}

fn write(dir: &Path, name: &str, bytes: &[u8]) {
    std::fs::write(dir.join(name), bytes).expect("write");
}

fn bytes(frame: &styx_frame::FrameLease<styx_controls::FrameMetadata>) -> Vec<u8> {
    let span = frame.entry().layouts.span().expect("span");
    frame.read().expect("readable").bytes()[..span].to_vec()
}

#[test]
fn a_jpeg_folder_plays_each_image_as_one_mjpg_frame_of_its_own_bytes() {
    let dir = tempfile::tempdir().expect("dir");
    // Written out of order and of three lengths: the names order them, each frame is its image.
    let images = [
        image(64, 32, 1, 40),
        image(64, 32, 2, 7),
        image(64, 32, 3, 300),
    ];
    write(dir.path(), "c.jpg", &images[2]);
    write(dir.path(), "a.JPG", &images[0]);
    write(dir.path(), "b.jpeg", &images[1]);
    write(dir.path(), "notes.txt", b"not an image");
    assert!(holds_jpeg(dir.path()));
    assert_eq!(jpeg_size(&images[0]), Ok((64, 32)));

    // 25 frames a second: 40 ms apart.
    let mut folder = JpegFolder::open(dir.path(), 25_000).expect("open");
    assert_eq!(folder.images(), 3);
    let format = folder.format();
    assert_eq!(format.code, FourCc::MJPG);
    assert_eq!(
        (
            format.resolution.width.get(),
            format.resolution.height.get()
        ),
        (64, 32)
    );
    for (n, want) in images.iter().enumerate() {
        let frame = folder.next_frame().expect("read").expect("a frame");
        assert_eq!(frame.id(), n as u64);
        assert_eq!(frame.timestamp_ns(), n as u64 * 40_000_000);
        assert_eq!(frame.format().code, FourCc::MJPG);
        assert_eq!(frame.entry().layouts.len(), 1, "one plane");
        assert_eq!(bytes(&frame), *want, "frame {n} is its image's bytes");
    }
    assert!(folder.next_frame().expect("end").is_none());
    assert_eq!(folder.delivered(), 3);

    // Played again from the first image, ids and times from 0; then restamped.
    folder.restart();
    let first = folder.next_frame().expect("read").expect("a frame");
    assert_eq!((first.id(), first.timestamp_ns()), (0, 0));
    assert_eq!(bytes(&first), images[0]);
    folder.restamp_from(100, 5_000_000_000);
    let next = folder.next_frame().expect("read").expect("a frame");
    assert_eq!((next.id(), next.timestamp_ns()), (100, 5_000_000_000));
    assert_eq!(folder.last_stamped(), Some(100));
}

#[test]
fn a_held_pool_skips_an_image_and_counts_it() {
    let dir = tempfile::tempdir().expect("dir");
    for n in 0..12u8 {
        write(dir.path(), &format!("{n:02}.jpg"), &image(8, 8, n, 4));
    }
    let mut folder = JpegFolder::open(dir.path(), 30_000).expect("open");
    let buffers = folder.pool().stats().buffers;
    let held: Vec<_> = (0..buffers)
        .map(|_| folder.next_frame().expect("read").expect("a frame"))
        .collect();
    // Every buffer held: the rest of the folder is skipped, each counted.
    assert!(folder.next_frame().expect("read").is_none());
    assert_eq!(folder.dropped(), 12 - buffers as u64);
    drop(held);
}

#[test]
fn an_image_of_another_size_or_no_jpeg_is_refused_by_name() {
    let dir = tempfile::tempdir().expect("dir");
    write(dir.path(), "a.jpg", &image(64, 32, 1, 4));
    write(dir.path(), "b.jpg", &image(32, 32, 1, 4));
    let err = JpegFolder::open(dir.path(), 30_000).expect_err("two sizes");
    let text = err.to_string();
    assert!(text.contains("b.jpg") && text.contains("32x32"), "{text}");

    let dir = tempfile::tempdir().expect("dir");
    write(dir.path(), "a.jpg", b"\xFF\xD8 cut");
    let err = JpegFolder::open(dir.path(), 30_000).expect_err("no frame header");
    assert!(err.to_string().contains("a.jpg"), "{err}");

    let dir = tempfile::tempdir().expect("dir");
    assert!(!holds_jpeg(dir.path()));
    assert!(matches!(
        JpegFolder::open(dir.path(), 30_000),
        Err(RecordError::Frame(_))
    ));
}
