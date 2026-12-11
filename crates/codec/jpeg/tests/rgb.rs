//! Packed colour in: the bytes are those of the same picture given as planes, at every size about
//! the MCU's, in every byte order.

use styx_jpeg::{ColorLayout, JpegEncoder, PlanarInput, RgbInput};
use styx_simd::jpeg::rgb_ycc420_rows;

fn noise(len: usize, mut x: u32) -> Vec<u8> {
    (0..len)
        .map(|i| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (i as u8 / 3).wrapping_add((x & 63) as u8)
        })
        .collect()
}

#[test]
fn packed_colour_codes_as_its_planes_do() {
    let mut e = JpegEncoder::new(75);
    let (mut got, mut want) = (Vec::new(), Vec::new());
    for layout in [
        ColorLayout::Rgb24,
        ColorLayout::Bgr24,
        ColorLayout::Rgba32,
        ColorLayout::Bgra32,
    ] {
        let bpp = layout.bytes_per_pixel();
        for (w, h) in (1..=34)
            .flat_map(|h| [1, 2, 15, 16, 17, 33, 64].map(|w| (w, h)))
            .chain([(321, 47), (640, 48)])
        {
            let stride = w * bpp + 5;
            // The last row holds its pixels and no more.
            let pixels = noise(stride * (h - 1) + w * bpp, (w * 37 + h) as u32);
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let mut y = vec![0; w * 2 * ch];
            let (mut u, mut v) = (vec![0; cw * ch], vec![0; cw * ch]);
            for r in 0..ch {
                let (top, bottom) = y[2 * r * w..][..2 * w].split_at_mut(w);
                rgb_ycc420_rows(
                    &pixels[2 * r * stride..],
                    &pixels[(2 * r + 1).min(h - 1) * stride..],
                    top,
                    bottom,
                    &mut u[r * cw..][..cw],
                    &mut v[r * cw..][..cw],
                    w,
                    layout,
                );
            }
            let planes = PlanarInput::I420 {
                y: &y,
                u: &u,
                v: &v,
                width: w,
                height: h,
                y_stride: w,
                c_stride: cw,
            };
            e.encode(&planes, &mut want).unwrap();
            let packed = RgbInput {
                pixels: &pixels,
                layout,
                width: w,
                height: h,
                stride,
            };
            e.encode_rgb(&packed, &mut got).unwrap();
            assert!(got == want, "{layout:?} {w}x{h}");
        }
    }
}

/// The camera's colour label is the planes': packed colour after it is coded as before.
#[test]
fn the_planes_label_is_not_the_packed_pixels() {
    use styx_format::{ColorRange, ColorSpace};
    let pixels = noise(3 * 48 * 32, 9);
    let input = RgbInput {
        pixels: &pixels,
        layout: ColorLayout::Bgr24,
        width: 48,
        height: 32,
        stride: 144,
    };
    let (mut plain, mut labelled) = (Vec::new(), Vec::new());
    let mut e = JpegEncoder::new(75);
    e.encode_rgb(&input, &mut plain).unwrap();
    e.set_source(ColorSpace::Bt709, ColorRange::Limited);
    e.encode_rgb(&input, &mut labelled).unwrap();
    assert_eq!(plain, labelled);
}

#[test]
fn pixels_smaller_than_their_size_are_refused() {
    let pixels = noise(3 * 48 * 32, 9);
    let mut out = Vec::new();
    for (stride, len) in [(143, 3 * 48 * 32), (144, 3 * 48 * 32 - 1)] {
        let input = RgbInput {
            pixels: &pixels[..len],
            layout: ColorLayout::Bgr24,
            width: 48,
            height: 32,
            stride,
        };
        assert!(JpegEncoder::new(75).encode_rgb(&input, &mut out).is_err());
    }
}
