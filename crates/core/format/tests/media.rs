//! Sizes, intervals and colour.

use styx_format::{
    BitDepth, Channel, ColorRange, ColorSpace, FourCc, Interval, IntervalStepwise, LayoutError,
    MediaFormat, PackedChannelOrder, PlaneGeometry, PlaneSize, Resolution, Storage, plane_geometry,
    plane_sizes,
};

#[test]
fn zero_sizes_and_rates_are_refused() {
    assert!(Resolution::new(0, 480).is_none());
    assert!(Interval::from_fps(0).is_none());
    assert_eq!(Interval::from_fps(30).unwrap().fps(), 30.0);
}

#[test]
fn stepwise_intervals_take_whole_rate_steps() {
    let range = IntervalStepwise {
        min: Interval::from_fps(60).unwrap(),
        max: Interval::from_fps(30).unwrap(),
        step: Interval::from_fps(10).unwrap(),
    };
    assert!(range.contains(Interval::from_fps(60).unwrap()));
    assert!(range.contains(Interval::from_fps(40).unwrap()));
    assert!(range.contains(Interval::from_fps(30).unwrap()));
    assert!(!range.contains(Interval::from_fps(45).unwrap()));
    assert!(!range.contains(Interval::from_fps(20).unwrap()));
    assert!(!range.contains(Interval::from_fps(120).unwrap()));
}

#[test]
fn colour_codes_round_trip() {
    for c in [
        ColorSpace::Srgb,
        ColorSpace::Bt709,
        ColorSpace::Bt2020,
        ColorSpace::Bt601,
        ColorSpace::Unknown,
    ] {
        assert_eq!(ColorSpace::from_code(c.code()), c);
    }
}

#[test]
fn formats_take_their_defaults() {
    let size = Resolution::new(640, 480).unwrap();
    let nv12 = MediaFormat::with_defaults(FourCc::NV12, size);
    assert_eq!(
        (nv12.color, nv12.range),
        (ColorSpace::Bt709, ColorRange::Limited)
    );
    for code in [FourCc::NV12, FourCc::I420, FourCc::YUYV, FourCc::UYVY] {
        let f = MediaFormat::undeclared(code, size);
        assert!(code.info().unwrap().is_yuv(), "{code}");
        assert_eq!(
            (f.color, f.range),
            (ColorSpace::Bt601, ColorRange::Limited),
            "{code}"
        );
    }
    for code in [FourCc::RG24, FourCc::GREY, FourCc::BG10, FourCc::MJPG] {
        assert!(!code.info().unwrap().is_yuv(), "{code}");
        assert_eq!(
            MediaFormat::undeclared(code, size),
            MediaFormat::with_defaults(code, size)
        );
    }
    let rgb = MediaFormat::with_defaults(FourCc::RG24, size);
    assert_eq!((rgb.color, rgb.range), (ColorSpace::Srgb, ColorRange::Full));
    let raw = MediaFormat::with_defaults(FourCc::BG10, size);
    assert_eq!(
        (raw.color, raw.range),
        (ColorSpace::Unknown, ColorRange::Full)
    );
    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(&nv12).unwrap();
        assert_eq!(serde_json::from_str::<MediaFormat>(&json).unwrap(), nv12);
    }
}

#[test]
fn rgb565_fourcc_info_and_geometry() {
    for (code, text, expected_order) in [
        (FourCc::RGBP, "RGBP", PackedChannelOrder::Rgb565Le),
        (FourCc::RGBR, "RGBR", PackedChannelOrder::Rgb565Be),
    ] {
        assert_eq!(code.to_string(), text);
        assert_eq!(text.parse::<FourCc>(), Ok(code));
        assert_eq!(FourCc::from(code.to_u32()), code);
        assert!(!code.is_compressed());
        assert!(!code.is_jpeg());
        assert!(!code.is_bayer());
        assert!(!code.has_luma_plane());

        let info = code.info().expect("rgb565 format info");
        assert_eq!(info.fourcc, code);
        assert_eq!(info.storage, Storage::Packed);
        assert_eq!(info.planes, 1);
        assert_eq!(info.bit_depth, BitDepth::Rgb565);
        assert_eq!(info.sample_bits, 6);
        assert_eq!(info.default_color, Some(ColorSpace::Srgb));
        assert_eq!(info.default_range, ColorRange::Full);
        let packed = info.packed.expect("packed pixel");
        assert_eq!(packed.bytes_per_pixel, 2);
        assert_eq!(packed.order, expected_order);
        assert_eq!(
            packed.order.channels(),
            &[Channel::Red, Channel::Green, Channel::Blue]
        );
        assert_eq!(info.first_plane_row_bytes(172), Some(344));

        let fmt = MediaFormat::with_defaults(code, Resolution::new(172, 320).unwrap());
        assert_eq!((fmt.color, fmt.range), (ColorSpace::Srgb, ColorRange::Full));

        let geom = plane_geometry(code, 172, 320).unwrap();
        assert_eq!(
            &geom[..],
            &[PlaneGeometry {
                row_bytes: 344,
                rows: 320,
            }]
        );

        let tightly_packed = plane_sizes(code, 172, 320, None, None).unwrap();
        assert_eq!(
            &tightly_packed[..],
            &[PlaneSize {
                stride: 344,
                len: 110_080,
            }]
        );

        let aligned = plane_sizes(code, 172, 320, Some(64), None).unwrap();
        assert_eq!(
            &aligned[..],
            &[PlaneSize {
                stride: 384,
                len: 122_880,
            }]
        );

        let odd = plane_sizes(code, 3, 5, Some(16), Some(64)).unwrap();
        assert_eq!(
            &odd[..],
            &[PlaneSize {
                stride: 16,
                len: 128,
            }]
        );

        let wide = plane_sizes(code, 320, 820, None, None).unwrap();
        assert_eq!(
            &wide[..],
            &[PlaneSize {
                stride: 640,
                len: 524_800,
            }]
        );

        assert_eq!(
            plane_sizes(code, 172, 320, Some(3), None),
            Err(LayoutError::InvalidAlignment(3))
        );
    }
}
