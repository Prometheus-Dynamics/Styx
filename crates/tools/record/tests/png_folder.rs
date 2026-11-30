//! A folder of PNG images replayed as frames (the `png` feature): name order, the first image's
//! form (grey or colour) and size, every PNG colour type and depth converted to it exactly, ids
//! and times at the rate given, a restart and restamp, a held pool dropping and counting, and the
//! refusals naming the file.

#![cfg(feature = "png")]

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use styx_format::FourCc;
use styx_record::{PngFolder, RecordError};

const W: u32 = 6;
const H: u32 = 4;

/// Writes a PNG of `color` and `depth` with `data` as its rows (and `palette` when indexed).
fn write_png(
    path: &Path,
    (w, h): (u32, u32),
    color: png::ColorType,
    depth: png::BitDepth,
    palette: Option<&[u8]>,
    data: &[u8],
) {
    let file = BufWriter::new(File::create(path).expect("create"));
    let mut encoder = png::Encoder::new(file, w, h);
    encoder.set_color(color);
    encoder.set_depth(depth);
    if let Some(palette) = palette {
        encoder.set_palette(palette.to_vec());
    }
    let mut writer = encoder.write_header().expect("header");
    writer.write_image_data(data).expect("data");
    writer.finish().expect("finish");
}

/// A grey image whose pixel `i` is `seed + i`.
fn grey(seed: u8) -> Vec<u8> {
    (0..W * H).map(|i| seed.wrapping_add(i as u8)).collect()
}

fn bytes(frame: &styx_frame::FrameLease<styx_controls::FrameMetadata>) -> Vec<u8> {
    let span = frame.entry().layouts.span().expect("span");
    frame.read().expect("readable").bytes()[..span].to_vec()
}

#[test]
fn a_grey_folder_plays_in_name_order_at_its_rate_and_converts_grey_with_alpha() {
    let dir = tempfile::tempdir().expect("dir");
    let g = png::ColorType::Grayscale;
    let eight = png::BitDepth::Eight;
    // Written out of order: the names order them.
    write_png(&dir.path().join("b.png"), (W, H), g, eight, None, &grey(20));
    write_png(&dir.path().join("a.PNG"), (W, H), g, eight, None, &grey(10));
    let with_alpha: Vec<u8> = grey(30).iter().flat_map(|&v| [v, 255 - v]).collect();
    write_png(
        &dir.path().join("c.png"),
        (W, H),
        png::ColorType::GrayscaleAlpha,
        eight,
        None,
        &with_alpha,
    );
    // 16-bit grey keeps its high byte.
    let sixteen: Vec<u8> = grey(40).iter().flat_map(|&v| [v, 0x7f]).collect();
    write_png(
        &dir.path().join("d.png"),
        (W, H),
        g,
        png::BitDepth::Sixteen,
        None,
        &sixteen,
    );
    std::fs::write(dir.path().join("notes.txt"), b"not an image").expect("write");

    let mut folder = PngFolder::open(dir.path(), 50_000).expect("open");
    assert_eq!(folder.images(), 4);
    assert_eq!(folder.format().code, FourCc::GREY);
    for (n, seed) in [10u8, 20, 30, 40].into_iter().enumerate() {
        let frame = folder.next_frame().expect("read").expect("a frame");
        assert_eq!(frame.id(), n as u64);
        assert_eq!(frame.timestamp_ns(), n as u64 * 20_000_000, "50 fps");
        assert_eq!(bytes(&frame), grey(seed), "image {n}");
    }
    assert!(folder.next_frame().expect("read").is_none());
    assert_eq!(folder.delivered(), 4);
}

#[test]
fn a_colour_folder_takes_every_colour_type_as_rgb() {
    let dir = tempfile::tempdir().expect("dir");
    let eight = png::BitDepth::Eight;
    let rgb: Vec<u8> = (0..W * H * 3).map(|i| i as u8).collect();
    write_png(
        &dir.path().join("0.png"),
        (W, H),
        png::ColorType::Rgb,
        eight,
        None,
        &rgb,
    );
    let rgba: Vec<u8> = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2], 9])
        .collect();
    write_png(
        &dir.path().join("1.png"),
        (W, H),
        png::ColorType::Rgba,
        eight,
        None,
        &rgba,
    );
    write_png(
        &dir.path().join("2.png"),
        (W, H),
        png::ColorType::Grayscale,
        eight,
        None,
        &grey(5),
    );
    // A palette of two colours, one index a pixel.
    let palette = [1, 2, 3, 200, 201, 202];
    let indices: Vec<u8> = (0..W * H).map(|i| (i % 2) as u8).collect();
    write_png(
        &dir.path().join("3.png"),
        (W, H),
        png::ColorType::Indexed,
        eight,
        Some(&palette),
        &indices,
    );

    let mut folder = PngFolder::open(dir.path(), 30_000).expect("open");
    assert_eq!(folder.format().code, FourCc::RGB3);
    let first = folder.next_frame().expect("read").expect("frame");
    assert_eq!(bytes(&first), rgb, "RGB as it is");
    let second = folder.next_frame().expect("read").expect("frame");
    assert_eq!(bytes(&second), rgb, "RGBA without its alpha");
    let third = folder.next_frame().expect("read").expect("frame");
    let spread: Vec<u8> = grey(5).iter().flat_map(|&v| [v; 3]).collect();
    assert_eq!(bytes(&third), spread, "grey spread to three channels");
    let fourth = folder.next_frame().expect("read").expect("frame");
    let expanded: Vec<u8> = indices
        .iter()
        .flat_map(|&i| palette[i as usize * 3..i as usize * 3 + 3].to_vec())
        .collect();
    assert_eq!(bytes(&fourth), expanded, "the palette expanded");
}

#[test]
fn a_restart_restamps_and_a_held_pool_drops_and_counts() {
    let dir = tempfile::tempdir().expect("dir");
    for n in 0..8u8 {
        write_png(
            &dir.path().join(format!("{n:02}.png")),
            (W, H),
            png::ColorType::Grayscale,
            png::BitDepth::Eight,
            None,
            &grey(n),
        );
    }
    let mut folder = PngFolder::open(dir.path(), 25_000).expect("open");
    folder.restamp_from(100, 7_000_000_000);
    let mut held = Vec::new();
    while let Some(frame) = folder.next_frame().expect("read") {
        held.push(frame);
    }
    // Every buffer held: the images past the pool are dropped and counted.
    let buffers = folder.pool().buffers();
    assert_eq!(held.len(), buffers);
    assert_eq!(folder.dropped(), 8 - buffers as u64);
    assert_eq!(held[1].id(), 101);
    assert_eq!(
        held[1].timestamp_ns(),
        7_040_000_000,
        "25 fps from the restamp"
    );
    drop(held);

    folder.restart();
    folder.restamp_from(500, 9_000_000_000);
    let frame = folder.next_frame().expect("read").expect("a frame again");
    assert_eq!((frame.id(), frame.timestamp_ns()), (500, 9_000_000_000));
    assert_eq!(bytes(&frame), grey(0), "from the first image");
}

#[test]
fn refusals_name_the_file() {
    let dir = tempfile::tempdir().expect("dir");
    let empty = PngFolder::open(dir.path(), 30_000).expect_err("no images");
    assert!(empty.to_string().contains("no PNG images"), "{empty}");

    let eight = png::BitDepth::Eight;
    write_png(
        &dir.path().join("a.png"),
        (W, H),
        png::ColorType::Grayscale,
        eight,
        None,
        &grey(0),
    );
    write_png(
        &dir.path().join("b.png"),
        (W + 1, H),
        png::ColorType::Grayscale,
        eight,
        None,
        &vec![0; ((W + 1) * H) as usize],
    );
    let rgb = vec![0; (W * H * 3) as usize];
    write_png(
        &dir.path().join("c.png"),
        (W, H),
        png::ColorType::Rgb,
        eight,
        None,
        &rgb,
    );
    std::fs::write(dir.path().join("d.png"), b"not a png").expect("write");

    assert!(matches!(
        PngFolder::open(dir.path(), 0),
        Err(RecordError::Frame(_))
    ));
    let mut folder = PngFolder::open(dir.path(), 30_000).expect("open");
    folder.next_frame().expect("a.png").expect("a frame");
    let size = folder.next_frame().expect_err("b.png is wider");
    assert!(
        size.to_string().contains("b.png") && size.to_string().contains("7x4"),
        "{size}"
    );
    let colour = folder.next_frame().expect_err("c.png is colour");
    assert!(colour.to_string().contains("c.png"), "{colour}");
    let broken = folder.next_frame().expect_err("d.png is not a PNG");
    assert!(broken.to_string().contains("d.png"), "{broken}");
    assert!(folder.next_frame().expect("the end").is_none());
}
