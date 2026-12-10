//! The colours of a chart after the encoder, read by stock decoders. The reference is outside
//! Styx: the chart's YUV is computed here from its RGB by the published BT.601, BT.709 and
//! BT.2020 equations, and `jpeg-decoder` and `zune-jpeg` turn the JPEG back into RGB.

use styx_codec_api::Encoder;
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{
    BufferSize, FrameEntry, FrameLease, FramePool, Layouts, PlaneLayout, packed_layouts,
};
use styx_jpeg::StyxJpegEncoder;

/// A 24-patch colour chart's sRGB values.
const CHART: [[u8; 3]; 24] = [
    [115, 82, 68],
    [194, 150, 130],
    [98, 122, 157],
    [87, 108, 67],
    [133, 128, 177],
    [103, 189, 170],
    [214, 126, 44],
    [80, 91, 166],
    [193, 90, 99],
    [94, 60, 108],
    [157, 188, 64],
    [224, 163, 46],
    [56, 61, 150],
    [70, 148, 73],
    [175, 54, 60],
    [231, 199, 31],
    [187, 86, 149],
    [8, 133, 161],
    [255, 255, 255],
    [200, 200, 200],
    [160, 160, 160],
    [122, 122, 121],
    [85, 85, 85],
    [0, 0, 0],
];
const COLUMNS: usize = 6;
const PATCH: usize = 32;
const W: usize = COLUMNS * PATCH;
const H: usize = CHART.len() / COLUMNS * PATCH;

fn patch_at(x: usize, y: usize) -> usize {
    y / PATCH * COLUMNS + x / PATCH
}

/// `rgb` as Y, Cb, Cr by the published equations: Y = Kr R + Kg G + Kb B, Cb = (B - Y) / 2(1 - Kb),
/// Cr = (R - Y) / 2(1 - Kr), in 8 bits of the range.
fn published(rgb: [u8; 3], (kr, kb): (f64, f64), range: ColorRange) -> [u8; 3] {
    let [r, g, b] = rgb.map(|v| f64::from(v) / 255.0);
    let y = kr * r + (1.0 - kr - kb) * g + kb * b;
    let (cb, cr) = ((b - y) / (2.0 - 2.0 * kb), (r - y) / (2.0 - 2.0 * kr));
    match range {
        ColorRange::Full => [255.0 * y, 128.0 + 255.0 * cb, 128.0 + 255.0 * cr],
        _ => [16.0 + 219.0 * y, 128.0 + 224.0 * cb, 128.0 + 224.0 * cr],
    }
    .map(|v| v.round().clamp(0.0, 255.0) as u8)
}

/// A frame of the chart in `code`, labelled as it is made.
fn chart(code: FourCc, color: ColorSpace, k: (f64, f64), range: ColorRange) -> FrameLease {
    let yuv = CHART.map(|rgb| published(rgb, k, range));
    let layouts = packed_layouts(code, W as u32, H as u32, None, None).unwrap();
    let pool = FramePool::host(1, BufferSize::new(layouts.span().unwrap(), 0)).unwrap();
    let size = Resolution::new(W as u32, H as u32).unwrap();
    let format = MediaFormat::new(code, size, color, range);
    let mut frame = pool
        .acquire(FrameEntry::new(1, 0, format, layouts))
        .unwrap();
    let mut planes = frame.write().unwrap();
    for i in 0..planes.planes() {
        let plane = planes.plane(i).unwrap();
        let stride = plane.stride;
        for (at, byte) in plane.data.iter_mut().enumerate() {
            let (row, col) = (at / stride, at % stride);
            *byte = match (i, code) {
                (0, _) => yuv[patch_at(col, row)][0],
                (_, FourCc::NV12) => yuv[patch_at(col, 2 * row)][1 + col % 2],
                (c, _) => yuv[patch_at(2 * col, 2 * row)][c],
            };
        }
    }
    frame
}

/// The JPEG of `frame` at quality 100, with the label of the frame that holds it.
fn jpeg_of(frame: &FrameLease) -> (Vec<u8>, MediaFormat) {
    let cap = 1 << 18;
    let pool = FramePool::host(1, BufferSize::new(cap, 0)).unwrap();
    let empty = FrameEntry::new(
        1,
        0,
        MediaFormat::with_defaults(FourCc::MJPG, frame.format().resolution),
        Layouts::new(&[PlaneLayout::new(0, cap, cap)]).unwrap(),
    );
    let mut out = pool.acquire(empty).unwrap();
    let mut encoder = StyxJpegEncoder::new(frame.format().code, 100).unwrap();
    encoder.encode(frame, &mut out).unwrap();
    let bytes = out.read().unwrap().plane(0).unwrap().data.to_vec();
    (bytes, *out.format())
}

fn decoded(jpeg: &[u8]) -> [(&'static str, Vec<u8>); 2] {
    let one = jpeg_decoder::Decoder::new(jpeg).decode().unwrap();
    let two = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(jpeg))
        .decode()
        .unwrap();
    [("jpeg-decoder", one), ("zune-jpeg", two)]
}

/// The largest difference, in any channel, between a patch's middle and the chart.
fn worst(pixels: &[u8]) -> (i32, String) {
    let mut worst = (0, String::new());
    for (i, want) in CHART.iter().enumerate() {
        let (x, y) = (
            i % COLUMNS * PATCH + PATCH / 2,
            i / COLUMNS * PATCH + PATCH / 2,
        );
        let got = &pixels[(y * W + x) * 3..][..3];
        for c in 0..3 {
            let off = (i32::from(got[c]) - i32::from(want[c])).abs();
            if off > worst.0 {
                worst = (off, format!("patch {i} is {got:?}, should be {want:?}"));
            }
        }
    }
    worst
}

#[test]
fn a_chart_keeps_its_colours_whatever_the_frame_is_labelled() {
    use {ColorRange as R, ColorSpace as C};
    const BT601: (f64, f64) = (0.299, 0.114);
    const BT709: (f64, f64) = (0.2126, 0.0722);
    const BT2020: (f64, f64) = (0.2627, 0.0593);
    let mut wrong = Vec::new();
    for (color, k) in [(C::Bt601, BT601), (C::Bt709, BT709), (C::Bt2020, BT2020)] {
        for range in [R::Limited, R::Full] {
            for code in [FourCc::NV12, FourCc::I420] {
                let frame = chart(code, color, k, range);
                let (jpeg, label) = jpeg_of(&frame);
                // sRGB's YCbCr is JFIF's.
                if (label.color, label.range) != (C::Srgb, R::Full) {
                    wrong.push(format!("the JPEG is labelled {label:?}"));
                }
                for (decoder, pixels) in decoded(&jpeg) {
                    let (off, what) = worst(&pixels);
                    println!("{color:?} {range:?} {code} {decoder}: at most {off} off");
                    if off > 3 {
                        wrong.push(format!(
                            "{color:?} {range:?} {code} by {decoder}: {off} off: {what}"
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A grey frame is full range unless it says otherwise.
#[test]
fn a_grey_frame_keeps_its_levels() {
    use {ColorRange as R, ColorSpace as C};
    for (range, (lo, hi)) in [
        (R::Full, (0, 255)),
        (R::Unknown, (0, 255)),
        (R::Limited, (16, 235)),
    ] {
        let mut frame = chart(FourCc::GREY, C::Unknown, (0.299, 0.114), R::Full);
        let size = frame.format().resolution;
        let layouts = *frame.layouts();
        frame
            .set_entry(FrameEntry::new(
                1,
                0,
                MediaFormat::new(FourCc::GREY, size, C::Unknown, range),
                layouts,
            ))
            .unwrap();
        for (i, byte) in frame
            .write()
            .unwrap()
            .plane(0)
            .unwrap()
            .data
            .iter_mut()
            .enumerate()
        {
            *byte = if i % W < W / 2 { lo } else { hi };
        }
        let (jpeg, _) = jpeg_of(&frame);
        let pixels = jpeg_decoder::Decoder::new(&jpeg[..]).decode().unwrap();
        assert_eq!(
            (pixels[8], pixels[W - 8]),
            (0, 255),
            "black and white of a {range:?} grey"
        );
    }
}
