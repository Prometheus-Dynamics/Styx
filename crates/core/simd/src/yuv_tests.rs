//! The YUV → RGB rows against the scalar oracle, and the oracle against the formula it
//! replaced: every width around the block sizes, every Y, U and V value, guard bytes after
//! the row, and the vector leaf running where there is one.

use super::*;

const GUARD: u8 = 0xA7;

const MATRICES: [YuvMatrix; 6] = [
    YuvMatrix::BT709,
    YuvMatrix::BT2020,
    YuvMatrix::BT601_LIMITED,
    YuvMatrix::BT709_FULL,
    YuvMatrix::BT2020_FULL,
    YuvMatrix::BT601_FULL,
];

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

/// Whether this target has a YUV → RGB leaf that runs here.
fn has_leaf() -> bool {
    cfg!(target_arch = "aarch64")
        || strongest_backend() == SimdBackend::Neon
        || X86FeatureSet::detect().avx2
        || has_rvv()
}

/// The three rows, in both byte orders, over `y`, `u`, `v` (one chroma per pixel pair) against the oracle.
fn check(y: &[u8], u: &[u8], v: &[u8], m: &YuvMatrix, vector: &mut bool) {
    let width = y.len();
    let want: Vec<u8> = (0..width)
        .flat_map(|i| m.rgb(y[i], u[i / 2], v[i / 2]))
        .collect();
    let uv: Vec<u8> = u.iter().zip(v).flat_map(|(&a, &b)| [a, b]).collect();
    let yuyv: Vec<u8> = (0..u.len())
        .flat_map(|p| [y[2 * p], u[p], *y.get(2 * p + 1).unwrap_or(&0), v[p]])
        .collect();
    type Row<'a> = Box<dyn Fn(&mut [u8]) -> SimdBackend + 'a>;
    let bgr: Vec<u8> = want
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|&[r, g, b]| [b, g, r])
        .collect();
    let rows: [(&str, &[u8], Row); 6] = [
        (
            "nv12",
            &want,
            Box::new(|d| nv12_rgb_row(y, &uv, d, width, m)),
        ),
        (
            "nv12 bgr",
            &bgr,
            Box::new(|d| nv12_bgr_row(y, &uv, d, width, m)),
        ),
        (
            "i420",
            &want,
            Box::new(|d| i420_rgb_row(y, u, v, d, width, m)),
        ),
        (
            "i420 bgr",
            &bgr,
            Box::new(|d| i420_bgr_row(y, u, v, d, width, m)),
        ),
        (
            "yuyv",
            &want,
            Box::new(|d| yuyv_rgb_row(&yuyv, d, width, m)),
        ),
        (
            "yuyv bgr",
            &bgr,
            Box::new(|d| yuyv_bgr_row(&yuyv, d, width, m)),
        ),
    ];
    for (name, want, row) in rows {
        let mut got = vec![GUARD; width * 3 + 64];
        *vector |= row(&mut got[..width * 3]) != SimdBackend::Scalar;
        assert_eq!(got[..width * 3], want[..], "{name}: width {width}, {m:?}");
        assert!(
            got[width * 3..].iter().all(|&b| b == GUARD),
            "{name}: wrote past the row"
        );
    }
}

#[test]
fn rows_match_the_oracle_at_every_width() {
    let mut vector = false;
    for m in &MATRICES {
        for width in (0..=100usize).chain([127, 128, 129, 255, 256, 257, 1280]) {
            let half = width.div_ceil(2);
            let (y, u, v) = (
                bytes(width, width as u64),
                bytes(half, 7 + width as u64),
                bytes(half, 11),
            );
            check(&y, &u, &v, m, &mut vector);
        }
    }
    assert_eq!(vector, has_leaf());
}

#[test]
fn rows_match_the_oracle_for_every_value() {
    let mut vector = false;
    for m in &MATRICES {
        // Each row: every luma twice, against every V with one U.
        let y: Vec<u8> = (0..512).map(|i| (i % 256) as u8).collect();
        let v: Vec<u8> = (0..=255).collect();
        for u in 0..=255 {
            check(&y, &[u; 256], &v, m, &mut vector);
        }
    }
    assert_eq!(vector, has_leaf());
}

/// The formula the decoders used before the matrix type, for every input.
#[test]
fn the_oracle_is_the_old_formula() {
    for (m, full, rv, gu, gv, bu) in [
        (YuvMatrix::BT709, false, 459, 55, 136, 541),
        (YuvMatrix::BT2020, false, 430, 48, 166, 549),
        (YuvMatrix::BT601_FULL, true, 359, 88, 183, 454),
    ] {
        for y in 0..=255i32 {
            for u in 0..=255i32 {
                for v in (0..=255i32).step_by(3) {
                    let (d, e) = (u - 128, v - 128);
                    let (c, s) = if full {
                        (y, 256)
                    } else {
                        ((y - 16).max(0), 298)
                    };
                    let old = [
                        (s * c + rv * e + 128) >> 8,
                        (s * c - gu * d - gv * e + 128) >> 8,
                        (s * c + bu * d + 128) >> 8,
                    ]
                    .map(|x| x.clamp(0, 255) as u8);
                    assert_eq!(m.rgb(y as u8, u as u8, v as u8), old, "{y} {u} {v}");
                }
            }
        }
    }
}

/// Each label's matrix is the one its standard's constants give: `kr` and `kb`, at full range or
/// spread over the limited range's 219 luma and 224 chroma steps.
#[test]
fn a_labels_matrix_is_its_standards() {
    use styx_format::{ColorRange, ColorSpace};
    let standard = |kr: f64, kb: f64, full: bool| {
        let kg = 1.0 - kr - kb;
        let (l, c) = if full {
            (1.0, 1.0)
        } else {
            (255.0 / 219.0, 255.0 / 224.0)
        };
        [
            l,
            2.0 * (1.0 - kr) * c,
            2.0 * (1.0 - kb) * kb / kg * c,
            2.0 * (1.0 - kr) * kr / kg * c,
            2.0 * (1.0 - kb) * c,
        ]
    };
    let (bt601, bt709, bt2020) = ((0.299, 0.114), (0.2126, 0.0722), (0.2627, 0.0593));
    use {ColorRange as R, ColorSpace as C};
    for (color, range, (kr, kb), full) in [
        (C::Bt601, R::Limited, bt601, false),
        (C::Bt601, R::Full, bt601, true),
        (C::Bt601, R::Unknown, bt601, false),
        (C::Bt709, R::Limited, bt709, false),
        (C::Bt709, R::Full, bt709, true),
        (C::Bt709, R::Unknown, bt709, false),
        (C::Bt2020, R::Limited, bt2020, false),
        (C::Bt2020, R::Full, bt2020, true),
        (C::Bt2020, R::Unknown, bt2020, false),
        (C::Srgb, R::Full, bt601, true),
        (C::Srgb, R::Limited, bt601, false),
        (C::Srgb, R::Unknown, bt601, true),
        // Untagged: what OpenCV and cscore take it as.
        (C::Unknown, R::Unknown, bt601, false),
        (C::Unknown, R::Limited, bt601, false),
        (C::Unknown, R::Full, bt601, true),
    ] {
        let m = YuvMatrix::for_color(color, range);
        assert_eq!(m.y_offset, if full { 0 } else { 16 }, "{color:?} {range:?}");
        let ours = [m.y_scale, m.r_v, m.g_u, m.g_v, m.b_u].map(f64::from);
        for (ours, want) in ours.iter().zip(standard(kr, kb, full)) {
            assert!(
                (ours - want * 256.0).abs() < 1.0,
                "{color:?} {range:?}: {m:?}, {ours} for {}",
                want * 256.0
            );
        }
    }
}

/// Every colour a display can show comes out within 1 of the published equations, in floating
/// point: `R = Y + 2(1 - Kr) Cr`, `B = Y + 2(1 - Kb) Cb`, and `G` from what is left of `Y`.
/// (ffmpeg's swscale is within 1 of the rows too.)
#[test]
fn a_pixel_is_within_one_of_the_published_equations() {
    for (m, (kr, kb), full) in [
        (YuvMatrix::BT601_LIMITED, (0.299, 0.114), false),
        (YuvMatrix::BT601_FULL, (0.299, 0.114), true),
        (YuvMatrix::BT709, (0.2126, 0.0722), false),
        (YuvMatrix::BT709_FULL, (0.2126, 0.0722), true),
        (YuvMatrix::BT2020, (0.2627, 0.0593), false),
        (YuvMatrix::BT2020_FULL, (0.2627, 0.0593), true),
    ] {
        let mut colours = 0;
        for y in (0..=255u8).step_by(3) {
            for u in (0..=255u8).step_by(3) {
                for v in (0..=255u8).step_by(3) {
                    let (l, c) = if full {
                        (f64::from(y) / 255.0, 255.0)
                    } else {
                        ((f64::from(y) - 16.0) / 219.0, 224.0)
                    };
                    let (cb, cr) = ((f64::from(u) - 128.0) / c, (f64::from(v) - 128.0) / c);
                    let (r, b) = (l + 2.0 * (1.0 - kr) * cr, l + 2.0 * (1.0 - kb) * cb);
                    let g = (l - kr * r - kb * b) / (1.0 - kr - kb);
                    let want = [r, g, b];
                    if want.iter().any(|v| !(0.0..=1.0).contains(v)) {
                        continue;
                    }
                    colours += 1;
                    for (got, want) in m.rgb(y, u, v).iter().zip(want) {
                        assert!(
                            (f64::from(*got) - want * 255.0).abs() <= 1.0,
                            "{m:?} {y} {u} {v}: {got} for {}",
                            want * 255.0
                        );
                    }
                }
            }
        }
        assert!(colours > 50_000, "{colours} colours");
    }
}
