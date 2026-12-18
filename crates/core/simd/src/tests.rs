//! Every SIMD leaf against the scalar oracle: widths around each vector size, random data,
//! guard bytes after the row (nothing may be written past it), and the public dispatchers.

use super::*;

const GUARD: u8 = 0xA7;

const LAYOUTS: [ColorLayout; 4] = [
    ColorLayout::Rgb24,
    ColorLayout::Bgr24,
    ColorLayout::Rgba32,
    ColorLayout::Bgra32,
];

/// Deterministic random bytes.
fn bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Widths around every block size the leaves use.
fn widths() -> impl Iterator<Item = usize> {
    (0..=100).chain([127, 128, 129, 255, 256, 257, 1280])
}

/// Run `leaf` (returning pixels done) on rows of `width` pixels and check its output prefix
/// against `oracle` and that the guard after the row is intact.
fn check_row(
    name: &str,
    src_bpp: usize,
    dst_bpp: usize,
    leaf: impl Fn(&[u8], &mut [u8], usize) -> usize,
    oracle: impl Fn(&[u8], &mut [u8], usize),
) {
    for width in widths() {
        let src = bytes(width * src_bpp, width as u64);
        let mut want = vec![0u8; width * dst_bpp];
        oracle(&src, &mut want, width);
        let mut got = vec![GUARD; width * dst_bpp + 64];
        let done = leaf(&src, &mut got[..width * dst_bpp], width);
        assert!(done <= width, "{name}: width {width}: did {done}");
        assert_eq!(
            got[..done * dst_bpp],
            want[..done * dst_bpp],
            "{name}: width {width}"
        );
        assert!(
            got[width * dst_bpp..].iter().all(|&b| b == GUARD),
            "{name}: width {width}: wrote past the row"
        );
    }
}

/// The public dispatchers against the oracles, for whatever backend this machine runs.
#[test]
fn dispatchers_match_the_oracle() {
    type Pair<'a> = (
        &'a str,
        usize,
        usize,
        Box<dyn Fn(&[u8], &mut [u8], usize)>,
        Box<dyn Fn(&[u8], &mut [u8], usize)>,
    );
    let cases: Vec<Pair> = vec![
        (
            "swap_rb24",
            3,
            3,
            Box::new(|s, d, w| {
                swap_rb24_row(s, d, w);
            }),
            Box::new(scalar::swap_rb24_row),
        ),
        (
            "swap_rb32",
            4,
            4,
            Box::new(|s, d, w| {
                swap_rb32_row(s, d, w);
            }),
            Box::new(scalar::swap_rb32_row),
        ),
        (
            "rgbx",
            4,
            3,
            Box::new(|s, d, w| {
                x32_to_rgb24_row(s, d, w, false);
            }),
            Box::new(|s, d, w| scalar::x32_to_rgb24_row(s, d, w, false)),
        ),
        (
            "bgrx",
            4,
            3,
            Box::new(|s, d, w| {
                x32_to_rgb24_row(s, d, w, true);
            }),
            Box::new(|s, d, w| scalar::x32_to_rgb24_row(s, d, w, true)),
        ),
        (
            "gray8",
            1,
            3,
            Box::new(|s, d, w| {
                gray8_to_rgb24_row(s, d, w);
            }),
            Box::new(scalar::gray8_to_rgb24_row),
        ),
        (
            "gray16",
            2,
            3,
            Box::new(|s, d, w| {
                gray16le_to_rgb24_row(s, d, w);
            }),
            Box::new(scalar::gray16le_to_rgb24_row),
        ),
        (
            "rgb48",
            6,
            3,
            Box::new(|s, d, w| {
                rgb48le_to_rgb24_row(s, d, w, false);
            }),
            Box::new(|s, d, w| scalar::rgb48le_to_rgb24_row(s, d, w, false)),
        ),
        (
            "bgr48",
            6,
            3,
            Box::new(|s, d, w| {
                rgb48le_to_rgb24_row(s, d, w, true);
            }),
            Box::new(|s, d, w| scalar::rgb48le_to_rgb24_row(s, d, w, true)),
        ),
        (
            "yuyv",
            2,
            1,
            Box::new(|s, d, w| {
                yuyv_luma_row(s, d, w);
            }),
            Box::new(scalar::yuyv_luma_row),
        ),
        (
            "reverse1",
            1,
            1,
            Box::new(|s, d, w| {
                reverse_row(s, d, w, 1);
            }),
            Box::new(|s, d, w| scalar::reverse_row(s, d, w, 1)),
        ),
        (
            "reverse2",
            2,
            2,
            Box::new(|s, d, w| {
                reverse_row(s, d, w, 2);
            }),
            Box::new(|s, d, w| scalar::reverse_row(s, d, w, 2)),
        ),
        (
            "reverse3",
            3,
            3,
            Box::new(|s, d, w| {
                reverse_row(s, d, w, 3);
            }),
            Box::new(|s, d, w| scalar::reverse_row(s, d, w, 3)),
        ),
        (
            "reverse4",
            4,
            4,
            Box::new(|s, d, w| {
                reverse_row(s, d, w, 4);
            }),
            Box::new(|s, d, w| scalar::reverse_row(s, d, w, 4)),
        ),
    ];
    for (name, sb, db, run, oracle) in cases {
        // The whole row must match: `done` = width.
        check_row(
            name,
            sb,
            db,
            |s, d, w| {
                run(s, d, w);
                w
            },
            oracle,
        );
    }
    for layout in LAYOUTS {
        let bpp = layout.bytes_per_pixel();
        check_row(
            "luma",
            bpp,
            1,
            |s, d, w| {
                rgb_to_luma_row(s, d, w, layout);
                w
            },
            |s, d, w| scalar::rgb_to_luma_row(s, d, w, layout),
        );
    }
    check_row(
        "rgba",
        3,
        4,
        |s, d, w| {
            rgb24_to_rgba_row(s, d, w);
            w
        },
        scalar::rgb24_to_rgba_row,
    );
    for width in widths() {
        let (top, bottom) = (bytes(width * 2, 1), bytes(width * 2, 2));
        let (mut got, mut want) = (vec![0; width], vec![0; width]);
        box2_row(&top, &bottom, &mut got, width);
        scalar::box2_row(&top, &bottom, &mut want, width);
        assert_eq!(got, want, "box2 width {width}");
        yuyv_chroma_row(&top, &bottom, &mut got, width);
        scalar::yuyv_chroma_row(&top, &bottom, &mut want, width);
        assert_eq!(got, want, "yuyv chroma width {width}");
        let (uv_top, uv_bot) = (bytes(width * 4, 3), bytes(width * 4, 4));
        let (mut uv_got, mut uv_want) = (vec![0; width * 2], vec![0; width * 2]);
        box2_uv_row(&uv_top, &uv_bot, &mut uv_got, width);
        scalar::box2_uv_row(&uv_top, &uv_bot, &mut uv_want, width);
        assert_eq!(uv_got, uv_want, "box2_uv pairs {width}");

        let (mut u_got, mut v_got) = (vec![0xAA; width], vec![0xBB; width]);
        let (mut u_want, mut v_want) = (vec![0; width], vec![0; width]);
        box2_uv_planar_row(&uv_top, &uv_bot, &mut u_got, &mut v_got, width);
        scalar::box2_uv_planar_row(&uv_top, &uv_bot, &mut u_want, &mut v_want, width);
        assert_eq!(u_got, u_want, "box2_uv_planar u pairs {width}");
        assert_eq!(v_got, v_want, "box2_uv_planar v pairs {width}");
        for i in 0..width {
            assert_eq!(u_got[i], uv_want[i * 2], "box2_uv_planar vs uv u[{i}]");
            assert_eq!(v_got[i], uv_want[i * 2 + 1], "box2_uv_planar vs uv v[{i}]");
        }

        let (yt, yb) = (bytes(width * 4, 5), bytes(width * 4, 6));
        let (mut yl_got, mut yl_want) = (vec![0x55; width], vec![0; width]);
        yuyv_box2_luma_row(&yt, &yb, &mut yl_got, width);
        scalar::yuyv_box2_luma_row(&yt, &yb, &mut yl_want, width);
        assert_eq!(yl_got, yl_want, "yuyv_box2_luma width {width}");

        let (c0, c1, c2, c3) = (
            bytes(width * 8, 7),
            bytes(width * 8, 8),
            bytes(width * 8, 9),
            bytes(width * 8, 10),
        );
        let (mut cu_got, mut cv_got) = (vec![0xCC; width], vec![0xDD; width]);
        let (mut cu_want, mut cv_want) = (vec![0; width], vec![0; width]);
        yuyv_box2_chroma_row(&c0, &c1, &c2, &c3, &mut cu_got, &mut cv_got, width);
        scalar::yuyv_box2_chroma_row(&c0, &c1, &c2, &c3, &mut cu_want, &mut cv_want, width);
        assert_eq!(cu_got, cu_want, "yuyv_box2_chroma u pairs {width}");
        assert_eq!(cv_got, cv_want, "yuyv_box2_chroma v pairs {width}");

        let (mut qy0_got, mut qy1_got) = (vec![0xAA; width * 2], vec![0xBB; width * 2]);
        let (mut qy0_want, mut qy1_want) = (vec![0; width * 2], vec![0; width * 2]);
        let (mut qu_got, mut qv_got) = (vec![0xCC; width], vec![0xDD; width]);
        let (mut qu_want, mut qv_want) = (vec![0; width], vec![0; width]);
        yuyv_box2_i420_quad_row(
            &c0,
            &c1,
            &c2,
            &c3,
            &mut qy0_got,
            &mut qy1_got,
            &mut qu_got,
            &mut qv_got,
            width,
        );
        scalar::yuyv_box2_i420_quad_row(
            &c0,
            &c1,
            &c2,
            &c3,
            &mut qy0_want,
            &mut qy1_want,
            &mut qu_want,
            &mut qv_want,
            width,
        );
        assert_eq!(qy0_got, qy0_want, "yuyv_box2_i420_quad y0 pairs {width}");
        assert_eq!(qy1_got, qy1_want, "yuyv_box2_i420_quad y1 pairs {width}");
        assert_eq!(qu_got, qu_want, "yuyv_box2_i420_quad u pairs {width}");
        assert_eq!(qv_got, qv_want, "yuyv_box2_i420_quad v pairs {width}");

        let (p0, p1) = (bytes(width * 4, 11), bytes(width * 4, 12));
        let (mut py0_got, mut py1_got) = (vec![0xAA; width * 2], vec![0xBB; width * 2]);
        let (mut py0_want, mut py1_want) = (vec![0; width * 2], vec![0; width * 2]);
        let (mut pu_got, mut pv_got) = (vec![0xCC; width], vec![0xDD; width]);
        let (mut pu_want, mut pv_want) = (vec![0; width], vec![0; width]);
        yuyv_to_i420_pair_row(
            &p0,
            &p1,
            &mut py0_got,
            &mut py1_got,
            &mut pu_got,
            &mut pv_got,
            width,
        );
        scalar::yuyv_to_i420_pair_row(
            &p0,
            &p1,
            &mut py0_want,
            &mut py1_want,
            &mut pu_want,
            &mut pv_want,
            width,
        );
        assert_eq!(py0_got, py0_want, "yuyv_to_i420_pair y0 pairs {width}");
        assert_eq!(py1_got, py1_want, "yuyv_to_i420_pair y1 pairs {width}");
        assert_eq!(pu_got, pu_want, "yuyv_to_i420_pair u pairs {width}");
        assert_eq!(pv_got, pv_want, "yuyv_to_i420_pair v pairs {width}");
        // Must match the 3-step luma + chroma + deinterleave pipeline bit for bit.
        let mut ref_y0 = vec![0; width * 2];
        let mut ref_y1 = vec![0; width * 2];
        let mut ref_uv = vec![0; width * 2];
        let (mut ref_u, mut ref_v) = (vec![0; width], vec![0; width]);
        yuyv_luma_row(&p0, &mut ref_y0, width * 2);
        yuyv_luma_row(&p1, &mut ref_y1, width * 2);
        yuyv_chroma_row(&p0, &p1, &mut ref_uv, width * 2);
        deinterleave_uv_row(&ref_uv, &mut ref_u, &mut ref_v, width);
        assert_eq!(py0_got, ref_y0);
        assert_eq!(py1_got, ref_y1);
        assert_eq!(pu_got, ref_u);
        assert_eq!(pv_got, ref_v);
    }
}

#[test]
fn scalar_box2_uv_swar_matches_naive_oracle() {
    fn naive(top: &[u8], bottom: &[u8], dst: &mut [u8], pairs: usize) {
        for i in 0..pairs {
            let u = top[i * 4] as u16
                + top[i * 4 + 2] as u16
                + bottom[i * 4] as u16
                + bottom[i * 4 + 2] as u16;
            let v = top[i * 4 + 1] as u16
                + top[i * 4 + 3] as u16
                + bottom[i * 4 + 1] as u16
                + bottom[i * 4 + 3] as u16;
            dst[i * 2] = ((u + 2) >> 2) as u8;
            dst[i * 2 + 1] = ((v + 2) >> 2) as u8;
        }
    }

    let top_buf = bytes(280, 17);
    let bot_buf = bytes(280, 41);
    let mut got_buf = [0u8; 140];
    let mut want_buf = [0u8; 140];
    for pairs in 0..=67 {
        for off_t in 0..4 {
            for off_b in 0..4 {
                for off_d in 0..4 {
                    let t = &top_buf[off_t..off_t + pairs * 4];
                    let b = &bot_buf[off_b..off_b + pairs * 4];
                    let g = &mut got_buf[off_d..off_d + pairs * 2];
                    let w = &mut want_buf[off_d..off_d + pairs * 2];
                    g.fill(0xaa);
                    scalar::box2_uv_row(t, b, g, pairs);
                    naive(t, b, w, pairs);
                    assert_eq!(g, w, "pairs={pairs} off=({off_t},{off_b},{off_d})");
                }
            }
        }
    }
}

#[test]
fn scalar_box2_swar_matches_naive_oracle() {
    fn naive(top: &[u8], bottom: &[u8], dst: &mut [u8], width: usize) {
        for i in 0..width {
            let sum = top[i * 2] as u16
                + top[i * 2 + 1] as u16
                + bottom[i * 2] as u16
                + bottom[i * 2 + 1] as u16;
            dst[i] = ((sum + 2) >> 2) as u8;
        }
    }

    // Rounding edge cases packed into aligned quads (including 0, 1, 2, 254, 255 combinations).
    let edge_top: [u8; 16] = [0, 0, 1, 0, 1, 1, 2, 0, 255, 255, 254, 255, 255, 0, 0, 255];
    let edge_bot: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 254, 255, 255, 0, 255, 0];
    let mut got = [0u8; 8];
    let mut want = [0u8; 8];
    scalar::box2_row(&edge_top, &edge_bot, &mut got, 8);
    naive(&edge_top, &edge_bot, &mut want, 8);
    assert_eq!(got, want);
    assert_eq!(got, [0, 0, 1, 1, 255, 255, 128, 128]);

    // Exhaustive widths and all 4-byte alignment combinations.
    let top_buf = bytes(200, 11);
    let bot_buf = bytes(200, 29);
    let mut got_buf = [0u8; 100];
    let mut want_buf = [0u8; 100];
    for width in 0..=67 {
        for off_t in 0..4 {
            for off_b in 0..4 {
                for off_d in 0..4 {
                    let t = &top_buf[off_t..off_t + width * 2];
                    let b = &bot_buf[off_b..off_b + width * 2];
                    let g = &mut got_buf[off_d..off_d + width];
                    let w = &mut want_buf[off_d..off_d + width];
                    g.fill(0xaa);
                    scalar::box2_row(t, b, g, width);
                    naive(t, b, w, width);
                    assert_eq!(g, w, "width={width} off=({off_t},{off_b},{off_d})");
                }
            }
        }
    }
}

#[test]
fn deinterleave_uv_row_matches_scalar_oracle() {
    for pairs in widths() {
        let src = bytes(pairs * 2, 73);
        let (mut gu, mut gv) = (vec![0xaa; pairs], vec![0x55; pairs]);
        let (mut wu, mut wv) = (vec![0; pairs], vec![0; pairs]);
        let _ = deinterleave_uv_row(&src, &mut gu, &mut gv, pairs);
        scalar::deinterleave_uv_row(&src, &mut wu, &mut wv, pairs);
        assert_eq!((&gu, &gv), (&wu, &wv), "deinterleave_uv pairs {pairs}");
    }
}

#[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
mod x86_leaves {
    use super::super::x86::rows;
    use super::*;

    #[test]
    fn row_leaves_match_the_oracle() {
        let f = X86FeatureSet::detect();
        // SAFETY: each leaf runs only when its feature was detected.
        if f.sse2 {
            check_row(
                "swap_rb32 sse2",
                4,
                4,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::swap_rb32_sse2(s, d, w) },
                scalar::swap_rb32_row,
            );
            check_row(
                "rgb48 sse2",
                6,
                3,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::rgb48le_to_rgb24_sse2(s, d, w) },
                |s, d, w| scalar::rgb48le_to_rgb24_row(s, d, w, false),
            );
            check_row(
                "yuyv sse2",
                2,
                1,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::yuyv_luma_sse2(s, d, w) },
                scalar::yuyv_luma_row,
            );
            for bpp in [1, 2, 4] {
                check_row(
                    "reverse sse2",
                    bpp,
                    bpp,
                    |s, d, w| {
                        // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                        let n = unsafe { rows::reverse_sse2(s, d, w, bpp) };
                        finish_reverse(s, d, w, bpp, 0..n)
                    },
                    |s, d, w| scalar::reverse_row(s, d, w, bpp),
                );
            }
            // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
            box2_leaf("box2 sse2", |t, b, d, w| unsafe {
                rows::box2_sse2(t, b, d, w)
            });
            for pairs in widths() {
                let (t, b) = (bytes(pairs * 4, 19), bytes(pairs * 4, 23));
                let (mut got, mut want) = (vec![0xaa; pairs * 2], vec![0; pairs * 2]);
                // SAFETY: SSE2 detected above; buffers sized for `pairs`.
                let done = unsafe { rows::box2_uv_sse2(&t, &b, &mut got, pairs) };
                scalar::box2_uv_row(
                    &t[done * 4..],
                    &b[done * 4..],
                    &mut got[done * 2..],
                    pairs - done,
                );
                scalar::box2_uv_row(&t, &b, &mut want, pairs);
                assert_eq!(got, want, "box2_uv sse2 pairs {pairs}");
            }
            // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
            chroma_leaf("yuyv chroma sse2", |t, b, d, w| unsafe {
                rows::yuyv_chroma_sse2(t, b, d, w)
            });
        }
        if f.ssse3 {
            for layout in LAYOUTS {
                check_row(
                    "luma ssse3",
                    layout.bytes_per_pixel(),
                    1,
                    // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                    |s, d, w| unsafe { rows::rgb_to_luma_ssse3(s, d, w, layout) },
                    |s, d, w| scalar::rgb_to_luma_row(s, d, w, layout),
                );
            }
            check_row(
                "rgba ssse3",
                3,
                4,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::rgb24_to_rgba_ssse3(s, d, w) },
                scalar::rgb24_to_rgba_row,
            );
            check_row(
                "swap_rb32 ssse3",
                4,
                4,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::swap_rb32_ssse3(s, d, w) },
                scalar::swap_rb32_row,
            );
            for pairs in widths() {
                let src = bytes(pairs * 2, 41);
                let (mut gu, mut gv) = (vec![0xaa; pairs], vec![0x55; pairs]);
                let (mut wu, mut wv) = (vec![0; pairs], vec![0; pairs]);
                // SAFETY: SSSE3 detected above; buffers sized for `pairs`.
                let done = unsafe { rows::deinterleave_uv_ssse3(&src, &mut gu, &mut gv, pairs) };
                scalar::deinterleave_uv_row(
                    &src[done * 2..],
                    &mut gu[done..],
                    &mut gv[done..],
                    pairs - done,
                );
                scalar::deinterleave_uv_row(&src, &mut wu, &mut wv, pairs);
                assert_eq!(
                    (&gu, &gv),
                    (&wu, &wv),
                    "deinterleave_uv ssse3 pairs {pairs}"
                );
            }
            check_row(
                "swap_rb24 ssse3",
                3,
                3,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::swap_rb24_ssse3(s, d, w) },
                scalar::swap_rb24_row,
            );
            for swap in [false, true] {
                check_row(
                    "x32 ssse3",
                    4,
                    3,
                    // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                    |s, d, w| unsafe { rows::x32_to_rgb24_ssse3(s, d, w, swap) },
                    |s, d, w| scalar::x32_to_rgb24_row(s, d, w, swap),
                );
            }
            check_row(
                "gray8 ssse3",
                1,
                3,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::gray8_to_rgb24_ssse3(s, d, w) },
                scalar::gray8_to_rgb24_row,
            );
            check_row(
                "gray16 ssse3",
                2,
                3,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::gray16le_to_rgb24_ssse3(s, d, w) },
                scalar::gray16le_to_rgb24_row,
            );
            check_row(
                "bgr48 ssse3",
                6,
                3,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::rgb48le_to_rgb24_swap_ssse3(s, d, w) },
                |s, d, w| scalar::rgb48le_to_rgb24_row(s, d, w, true),
            );
            check_row(
                "reverse1 ssse3",
                1,
                1,
                |s, d, w| {
                    // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                    let n = unsafe { rows::reverse_u8_ssse3(s, d, w) };
                    finish_reverse(s, d, w, 1, 0..n)
                },
                |s, d, w| scalar::reverse_row(s, d, w, 1),
            );
            check_row(
                "reverse3 ssse3",
                3,
                3,
                |s, d, w| {
                    // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                    let (a, b) = unsafe { rows::reverse_rgb_ssse3(s, d, w) };
                    finish_reverse(s, d, w, 3, a..b)
                },
                |s, d, w| scalar::reverse_row(s, d, w, 3),
            );
        }
        if f.avx2 {
            check_row(
                "swap_rb32 avx2",
                4,
                4,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::swap_rb32_avx2(s, d, w) },
                scalar::swap_rb32_row,
            );
            check_row(
                "swap_rb24 avx2",
                3,
                3,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::swap_rb24_avx2(s, d, w) },
                scalar::swap_rb24_row,
            );
            for swap in [false, true] {
                check_row(
                    "x32 avx2",
                    4,
                    3,
                    // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                    |s, d, w| unsafe { rows::x32_to_rgb24_avx2(s, d, w, swap) },
                    |s, d, w| scalar::x32_to_rgb24_row(s, d, w, swap),
                );
            }
            check_row(
                "gray8 avx2",
                1,
                3,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::gray8_to_rgb24_avx2(s, d, w) },
                scalar::gray8_to_rgb24_row,
            );
            check_row(
                "yuyv avx2",
                2,
                1,
                // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::yuyv_luma_avx2(s, d, w) },
                scalar::yuyv_luma_row,
            );
            // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
            box2_leaf("box2 avx2", |t, b, d, w| unsafe {
                rows::box2_avx2(t, b, d, w)
            });
            for pairs in widths() {
                let (t, b) = (bytes(pairs * 4, 31), bytes(pairs * 4, 37));
                let (mut got, mut want) = (vec![0xaa; pairs * 2], vec![0; pairs * 2]);
                // SAFETY: AVX2 detected above; buffers sized for `pairs`.
                let done = unsafe { rows::box2_uv_avx2(&t, &b, &mut got, pairs) };
                scalar::box2_uv_row(
                    &t[done * 4..],
                    &b[done * 4..],
                    &mut got[done * 2..],
                    pairs - done,
                );
                scalar::box2_uv_row(&t, &b, &mut want, pairs);
                assert_eq!(got, want, "box2_uv avx2 pairs {pairs}");
            }
            // SAFETY: the enclosing test detected this leaf's feature before running it; the buffers are sized for the widths it passes.
            chroma_leaf("yuyv chroma avx2", |t, b, d, w| unsafe {
                rows::yuyv_chroma_avx2(t, b, d, w)
            });
        }
    }
}

#[cfg(all(feature = "neon", target_arch = "aarch64"))]
mod neon_leaves {
    use super::super::neon::rows;
    use super::*;

    #[test]
    fn row_leaves_match_the_oracle() {
        // SAFETY: NEON is part of the AArch64 baseline.
        for layout in LAYOUTS {
            check_row(
                "luma neon",
                layout.bytes_per_pixel(),
                1,
                // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::rgb_to_luma(s, d, w, layout) },
                |s, d, w| scalar::rgb_to_luma_row(s, d, w, layout),
            );
        }
        check_row(
            "rgba neon",
            3,
            4,
            // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
            |s, d, w| unsafe { rows::rgb24_to_rgba(s, d, w) },
            scalar::rgb24_to_rgba_row,
        );
        check_row(
            "swap_rb32 neon",
            4,
            4,
            // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
            |s, d, w| unsafe { rows::swap_rb32(s, d, w) },
            scalar::swap_rb32_row,
        );
        check_row(
            "swap_rb24 neon",
            3,
            3,
            // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
            |s, d, w| unsafe { rows::swap_rb24(s, d, w) },
            scalar::swap_rb24_row,
        );
        for swap in [false, true] {
            check_row(
                "x32 neon",
                4,
                3,
                // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::x32_to_rgb24(s, d, w, swap) },
                |s, d, w| scalar::x32_to_rgb24_row(s, d, w, swap),
            );
            check_row(
                "rgb48 neon",
                6,
                3,
                // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
                |s, d, w| unsafe { rows::rgb48le_to_rgb24(s, d, w, swap) },
                |s, d, w| scalar::rgb48le_to_rgb24_row(s, d, w, swap),
            );
        }
        check_row(
            "gray8 neon",
            1,
            3,
            // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
            |s, d, w| unsafe { rows::gray8_to_rgb24(s, d, w) },
            scalar::gray8_to_rgb24_row,
        );
        check_row(
            "gray16 neon",
            2,
            3,
            // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
            |s, d, w| unsafe { rows::gray16le_to_rgb24(s, d, w) },
            scalar::gray16le_to_rgb24_row,
        );
        check_row(
            "yuyv neon",
            2,
            1,
            // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
            |s, d, w| unsafe { rows::yuyv_luma(s, d, w) },
            scalar::yuyv_luma_row,
        );
        for bpp in 1..=4 {
            check_row(
                "reverse neon",
                bpp,
                bpp,
                |s, d, w| {
                    // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
                    let n = unsafe { rows::reverse(s, d, w, bpp) };
                    finish_reverse(s, d, w, bpp, 0..n)
                },
                |s, d, w| scalar::reverse_row(s, d, w, bpp),
            );
        }
        // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
        box2_leaf("box2 neon", |t, b, d, w| unsafe { rows::box2(t, b, d, w) });
        // SAFETY: the guard above detected this leaf's feature before the test runs it; the buffers are sized for the widths it passes.
        chroma_leaf("yuyv chroma neon", |t, b, d, w| unsafe {
            rows::yuyv_chroma(t, b, d, w)
        });
    }
}

/// Complete a reverse leaf's partial result (it did source pixels `done`) so `check_row` can
/// compare the whole row; returns `width`.
#[allow(dead_code)]
fn finish_reverse(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    bpp: usize,
    done: std::ops::Range<usize>,
) -> usize {
    for i in (0..done.start).chain(done.end..width) {
        let d = (width - 1 - i) * bpp;
        dst[d..d + bpp].copy_from_slice(&src[i * bpp..(i + 1) * bpp]);
    }
    width
}

#[allow(dead_code)]
fn box2_leaf(name: &str, leaf: impl Fn(&[u8], &[u8], &mut [u8], usize) -> usize) {
    pair_leaf(name, scalar::box2_row, leaf);
}

/// YUYV chroma leaf against the scalar kernel.
#[allow(dead_code)]
fn chroma_leaf(name: &str, leaf: impl Fn(&[u8], &[u8], &mut [u8], usize) -> usize) {
    pair_leaf(name, scalar::yuyv_chroma_row, leaf);
}

/// A leaf of two `2 * width`-byte rows into `width` bytes against `oracle`, writing nothing
/// past `width`.
#[allow(dead_code)]
fn pair_leaf(
    name: &str,
    oracle: fn(&[u8], &[u8], &mut [u8], usize),
    leaf: impl Fn(&[u8], &[u8], &mut [u8], usize) -> usize,
) {
    for width in widths() {
        let (top, bottom) = (bytes(width * 2, 3), bytes(width * 2, 4));
        let mut want = vec![0; width];
        oracle(&top, &bottom, &mut want, width);
        let mut got = vec![GUARD; width + 64];
        let done = leaf(&top, &bottom, &mut got[..width], width);
        assert_eq!(got[..done], want[..done], "{name} width {width}");
        assert!(
            got[width..].iter().all(|&b| b == GUARD),
            "{name} width {width}"
        );
    }
}

/// Every row leaf of a run-time-detected backend module (`neon32`, `rvv`) against
/// the oracle; `$backend` is the one it reports.
#[allow(unused_macros)]
macro_rules! detected_leaves {
    ($m:ident, $backend:expr) => {
        let done = |r: Option<(SimdBackend, usize)>| {
            r.map_or(0, |(b, n)| {
                assert_eq!(b, $backend);
                n
            })
        };
        check_row(
            "swap_rb24",
            3,
            3,
            |s, d, w| done($m::swap_rb24_row(s, d, w)),
            scalar::swap_rb24_row,
        );
        check_row(
            "swap_rb32",
            4,
            4,
            |s, d, w| done($m::swap_rb32_row(s, d, w)),
            scalar::swap_rb32_row,
        );
        for swap in [false, true] {
            check_row(
                "x32",
                4,
                3,
                |s, d, w| done($m::x32_to_rgb24_row(s, d, w, swap)),
                |s, d, w| scalar::x32_to_rgb24_row(s, d, w, swap),
            );
            check_row(
                "rgb48",
                6,
                3,
                |s, d, w| done($m::rgb48le_to_rgb24_row(s, d, w, swap)),
                |s, d, w| scalar::rgb48le_to_rgb24_row(s, d, w, swap),
            );
        }
        for layout in LAYOUTS {
            check_row(
                "luma",
                layout.bytes_per_pixel(),
                1,
                |s, d, w| done($m::rgb_to_luma_row(s, d, w, layout)),
                |s, d, w| scalar::rgb_to_luma_row(s, d, w, layout),
            );
        }
        check_row(
            "rgba",
            3,
            4,
            |s, d, w| done($m::rgb24_to_rgba_row(s, d, w)),
            scalar::rgb24_to_rgba_row,
        );
        check_row(
            "gray8",
            1,
            3,
            |s, d, w| done($m::gray8_to_rgb24_row(s, d, w)),
            scalar::gray8_to_rgb24_row,
        );
        check_row(
            "gray16",
            2,
            3,
            |s, d, w| done($m::gray16le_to_rgb24_row(s, d, w)),
            scalar::gray16le_to_rgb24_row,
        );
        check_row(
            "yuyv",
            2,
            1,
            |s, d, w| done($m::yuyv_luma_row(s, d, w)),
            scalar::yuyv_luma_row,
        );
        for bpp in 1..=4 {
            check_row(
                "reverse",
                bpp,
                bpp,
                |s, d, w| match $m::reverse_row(s, d, w, bpp) {
                    Some((_, range)) => finish_reverse(s, d, w, bpp, range),
                    None => finish_reverse(s, d, w, bpp, 0..0),
                },
                |s, d, w| scalar::reverse_row(s, d, w, bpp),
            );
        }
        box2_leaf("box2", |t, b, d, w| done($m::box2_row(t, b, d, w)));
        chroma_leaf("yuyv chroma", |t, b, d, w| {
            done($m::yuyv_chroma_row(t, b, d, w))
        });
        // Saturated input: the widest sum (4 * 255 + 2) narrows back to 255.
        let row = vec![255u8; 2 * 300];
        let mut all = vec![0u8; 300];
        assert_eq!(box2_row(&row, &row, &mut all, 300), $backend);
        assert!(all.iter().all(|&b| b == 255));
        assert_eq!(strongest_backend(), $backend);
    };
}

#[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
#[test]
fn rvv_leaves_match_scalar() {
    assert!(has_rvv(), "the riscv gate runs QEMU with v=true");
    detected_leaves!(rvv, SimdBackend::Rvv);
}

#[cfg(all(
    feature = "neon",
    feature = "std",
    target_arch = "arm",
    target_os = "linux"
))]
#[test]
fn neon32_leaves_match_scalar() {
    assert!(has_neon32(), "the armv7 gate runs QEMU on a Cortex-A7");
    detected_leaves!(neon32, SimdBackend::Neon);
}
