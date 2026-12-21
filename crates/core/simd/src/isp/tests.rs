//! Every SIMD leaf, on every backend this machine has (x86: SSE2 only, SSE2 + SSSE3, then all
//! detected features; AArch64: NEON), and the public dispatchers, against the scalar oracle:
//! widths around each vector size, random and extreme data, guard values after each output
//! row (nothing may be written past it).

use super::*;

const GUARD: u16 = 0xA5A7;

/// The sRGB transfer curve on 0..1, as the soft ISP's `ToneCurve::Srgb` evaluates it.
pub(super) fn srgb(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// Who runs a kernel.
#[derive(Clone, Copy, Debug)]
pub(super) enum Runner {
    Oracle,
    Dispatch,
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    X86(X86FeatureSet),
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    Neon,
    #[cfg(all(
        feature = "neon",
        feature = "std",
        target_arch = "arm",
        target_os = "linux"
    ))]
    Neon32,
    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
    Rvv,
}

pub(super) fn runners() -> Vec<Runner> {
    #[allow(unused_mut)]
    let mut out = vec![Runner::Dispatch];
    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
    {
        let f = X86FeatureSet::detect();
        let sse2 = X86FeatureSet {
            sse2: f.sse2,
            ..Default::default()
        };
        let ssse3 = X86FeatureSet {
            ssse3: f.ssse3,
            ..sse2
        };
        // AVX2 alone too where AVX-512 VBMI would take its place.
        let avx2 = X86FeatureSet {
            avx512vbmi: false,
            ..f
        };
        out.extend([sse2, ssse3, avx2, f].map(Runner::X86));
    }
    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
    out.push(Runner::Neon);
    #[cfg(all(
        feature = "neon",
        feature = "std",
        target_arch = "arm",
        target_os = "linux"
    ))]
    {
        assert!(crate::has_neon32(), "the armv7 gate runs QEMU's Cortex-A7");
        out.push(Runner::Neon32);
    }
    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
    {
        assert!(crate::has_rvv(), "the riscv gate runs QEMU with v=true");
        out.push(Runner::Rvv);
    }
    out
}

/// A leaf's outcome as pixels done (`None`: nothing).
pub(super) fn pixels(outcome: Option<(SimdBackend, usize)>) -> usize {
    outcome.map_or(0, |(_, n)| n)
}

/// Call leaf `$name` for a leaf runner; `Oracle` and `Dispatch` are the caller's business.
macro_rules! leaf_call {
    ($runner:expr, $name:ident($($arg:expr),* $(,)?)) => {
        match $runner {
            #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
            Runner::X86(f) => pixels(x86::$name(f, $($arg),*)),
            #[cfg(all(feature = "neon", target_arch = "aarch64"))]
            Runner::Neon => pixels(neon::$name($($arg),*)),
            #[cfg(all(feature = "neon", feature = "std", target_arch = "arm", target_os = "linux"))]
            Runner::Neon32 => pixels(neon32::$name($($arg),*)),
            #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
            Runner::Rvv => pixels(rvv::$name($($arg),*)),
            Runner::Oracle | Runner::Dispatch => unreachable!(),
        }
    };
}

pub(super) use leaf_call;

/// Deterministic random words below or at `max`; one seed in five gives only 0 and `max`.
fn words(len: usize, seed: u64, max: u16) -> Vec<u16> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let extreme = seed.is_multiple_of(5);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if extreme {
                if x & 1 == 0 { 0 } else { max }
            } else {
                (x % (max as u64 + 1)) as u16
            }
        })
        .collect()
}

pub(super) fn bytes(len: usize, seed: u64) -> Vec<u8> {
    words(len, seed, 255).into_iter().map(|w| w as u8).collect()
}

fn widths() -> impl Iterator<Item = usize> {
    (0..=80).chain([95, 96, 97, 127, 128, 129, 255, 256, 257, 1280])
}

/// Run `run` for every runner and width: it gets fresh output planes of `units * width`
/// values plus guards and returns the pixels it did; outputs must match the oracle's.
pub(super) fn check<T: Copy + PartialEq + std::fmt::Debug>(
    name: &str,
    planes: usize,
    units: usize,
    guard: T,
    run: impl Fn(Runner, usize, &mut [Vec<T>]) -> usize,
) {
    for width in widths() {
        let fresh = || vec![vec![guard; units * width + 40]; planes];
        let mut want = fresh();
        run(Runner::Oracle, width, &mut want);
        for runner in runners() {
            let mut got = fresh();
            let done = run(runner, width, &mut got);
            assert!(done <= width, "{name} {runner:?} width {width}: did {done}");
            if matches!(runner, Runner::Dispatch) {
                assert_eq!(done, width, "{name}: dispatcher must finish the row");
            }
            for (p, (g, w)) in got.iter().zip(&want).enumerate() {
                assert_eq!(
                    g[..done * units],
                    w[..done * units],
                    "{name} {runner:?} width {width} plane {p}"
                );
                assert!(
                    g[units * width..].iter().all(|&v| v == guard),
                    "{name} {runner:?} width {width} plane {p}: wrote past the row"
                );
            }
        }
    }
}

pub(super) fn split3<T>(o: &mut [Vec<T>]) -> [&mut [T]; 3] {
    let [a, b, c] = o else { panic!("three planes") };
    [a.as_mut_slice(), b.as_mut_slice(), c.as_mut_slice()]
}

#[test]
fn unpack_matches() {
    for raw12 in [false, true] {
        check("unpack", 1, 1, GUARD, |runner, w, out| {
            let len = if raw12 {
                raw12_bytes(w)
            } else {
                raw10_bytes(w)
            };
            let src = bytes(len, w as u64);
            let dst = out[0].as_mut_slice();
            match (runner, raw12) {
                (Runner::Oracle, false) => scalar::unpack_raw10_row(&src, dst, w),
                (Runner::Oracle, true) => scalar::unpack_raw12_row(&src, dst, w),
                (Runner::Dispatch, false) => drop(unpack_raw10_row(&src, dst, w)),
                (Runner::Dispatch, true) => drop(unpack_raw12_row(&src, dst, w)),
                (_, false) => return leaf_call!(runner, unpack_raw10_row(&src, dst, w)),
                (_, true) => return leaf_call!(runner, unpack_raw12_row(&src, dst, w)),
            }
            w
        });
    }
}

#[test]
fn raw10_unpacks_csi2_bit_order() {
    // Pixels 0x3FF, 0x001, 0x2AA, 0x155: high bytes then the low bits of each, pixel 0 lowest.
    let src = [0xFF, 0x00, 0xAA, 0x55, 0b01_10_01_11];
    let mut dst = [0u16; 4];
    unpack_raw10_row(&src, &mut dst, 4);
    assert_eq!(dst, [0x3FF, 0x001, 0x2AA, 0x155]);
    let src = [0xAB, 0xCD, 0x21];
    let mut dst = [0u16; 2];
    unpack_raw12_row(&src, &mut dst, 2);
    assert_eq!(dst, [0xAB1, 0xCD2]);
}

#[test]
fn front_matches() {
    for bits in [8u32, 10, 12, 16] {
        check("front", 1, 1, GUARD, |runner, w, out| {
            let max = ((1u32 << bits) - 1) as u16;
            let row = &mut out[0];
            row[..w].copy_from_slice(&words(w, w as u64 + 7, max));
            let gains = words(w, w as u64 + 3, u16::MAX);
            let black = [(w as u16 * 13) & (max / 8), (w as u16 * 7) & (max / 8)];
            let shift = 16 - bits;
            match runner {
                Runner::Oracle => scalar::front_row(row, black, &gains, shift, w),
                Runner::Dispatch => drop(front_row(row, black, &gains, shift, w)),
                _ => return leaf_call!(runner, front_row(&mut row[..w], black, &gains, shift, w)),
            }
            w
        });
    }
}

const KINDS: [RowKind; 4] = [
    RowKind {
        green_even: false,
        x_is_red: false,
    },
    RowKind {
        green_even: false,
        x_is_red: true,
    },
    RowKind {
        green_even: true,
        x_is_red: false,
    },
    RowKind {
        green_even: true,
        x_is_red: true,
    },
];

#[test]
fn demosaic_bilinear_matches() {
    for kind in KINDS {
        check("bilinear", 3, 1, GUARD, |runner, w, out| {
            let rows: Vec<Vec<u16>> = (0..3)
                .map(|i| words(w + 2, w as u64 * 3 + i, 4095))
                .collect();
            let rows = [&rows[0][..], &rows[1][..], &rows[2][..]];
            let out = split3(out);
            match runner {
                Runner::Oracle => scalar::demosaic_bilinear_row(rows, out, w, kind),
                Runner::Dispatch => drop(demosaic_bilinear_row(rows, out, w, kind)),
                _ => {
                    let [r, g, b] = out;
                    return leaf_call!(
                        runner,
                        demosaic_bilinear_row(
                            rows,
                            [&mut r[..w], &mut g[..w], &mut b[..w]],
                            w,
                            kind
                        )
                    );
                }
            }
            w
        });
    }
}

#[test]
fn demosaic_mhc_matches() {
    for kind in KINDS {
        check("mhc", 3, 1, GUARD, |runner, w, out| {
            let rows: Vec<Vec<u16>> = (0..5)
                .map(|i| words(w + 4, w as u64 * 5 + i, 4095))
                .collect();
            let rows = [
                &rows[0][..],
                &rows[1][..],
                &rows[2][..],
                &rows[3][..],
                &rows[4][..],
            ];
            let out = split3(out);
            match runner {
                Runner::Oracle => scalar::demosaic_mhc_row(rows, out, w, kind),
                Runner::Dispatch => drop(demosaic_mhc_row(rows, out, w, kind)),
                _ => {
                    let [r, g, b] = out;
                    return leaf_call!(
                        runner,
                        demosaic_mhc_row(rows, [&mut r[..w], &mut g[..w], &mut b[..w]], w, kind)
                    );
                }
            }
            w
        });
    }
}

#[test]
fn demosaic_edge_matches() {
    for kind in KINDS {
        check("edge", 3, 1, GUARD, |runner, w, out| {
            let rows: Vec<Vec<u16>> = (0..5)
                .map(|i| words(w + 4, w as u64 * 5 + i, 4095))
                .collect();
            let rows = [
                &rows[0][..],
                &rows[1][..],
                &rows[2][..],
                &rows[3][..],
                &rows[4][..],
            ];
            let out = split3(out);
            match runner {
                Runner::Oracle => scalar::demosaic_edge_row(rows, out, w, kind),
                Runner::Dispatch => drop(demosaic_edge_row(rows, out, w, kind)),
                _ => {
                    let [r, g, b] = out;
                    return leaf_call!(
                        runner,
                        demosaic_edge_row(rows, [&mut r[..w], &mut g[..w], &mut b[..w]], w, kind)
                    );
                }
            }
            w
        });
    }
}

#[test]
fn demosaic_edge_matches_at_the_extremes() {
    for kind in KINDS {
        check("edge extremes", 3, 1, GUARD, |runner, w, out| {
            let rows: Vec<Vec<u16>> = (0..5)
                .map(|i| {
                    words(w + 4, w as u64 * 5 + i, 1)
                        .into_iter()
                        .map(|v| v * 4095)
                        .collect()
                })
                .collect();
            let rows = [
                &rows[0][..],
                &rows[1][..],
                &rows[2][..],
                &rows[3][..],
                &rows[4][..],
            ];
            let out = split3(out);
            match runner {
                Runner::Oracle => scalar::demosaic_edge_row(rows, out, w, kind),
                Runner::Dispatch => drop(demosaic_edge_row(rows, out, w, kind)),
                _ => {
                    let [r, g, b] = out;
                    return leaf_call!(
                        runner,
                        demosaic_edge_row(rows, [&mut r[..w], &mut g[..w], &mut b[..w]], w, kind)
                    );
                }
            }
            w
        });
    }
}

#[test]
fn bayer_luma_matches() {
    check("bayer_luma", 1, 1, GUARD, |runner, w, out| {
        let rows: Vec<Vec<u16>> = (0..3)
            .map(|i| words(w + 2, w as u64 * 3 + i, 4095))
            .collect();
        let rows = [&rows[0][..], &rows[1][..], &rows[2][..]];
        let dst = out[0].as_mut_slice();
        match runner {
            Runner::Oracle => scalar::bayer_luma_row(rows, dst, w),
            Runner::Dispatch => drop(bayer_luma_row(rows, dst, w)),
            _ => return leaf_call!(runner, bayer_luma_row(rows, &mut dst[..w], w)),
        }
        w
    });
}

/// The byte-source luma kernels equal the 12-bit kernels on the same samples times 16 (the front
/// end's unpacked value of an 8-bit sample with unit gain), with the frame's mirrored edges.
#[test]
fn u8_luma_matches_the_12_bit_route() {
    for width in (4..=40).chain([95, 96, 97, 255, 256, 1280]) {
        for seed in 0..6u64 {
            let frame: Vec<Vec<u8>> = (0..3)
                .map(|i| bytes(width, seed * 7 + i + width as u64))
                .collect();
            // Output columns: the whole row, or an inner window of it (its own origin).
            for (x0, n) in [(0, width), (2.min(width - 2), width - 2)] {
                let n = n.min(width - x0);
                // The 12-bit rows: 16 x the bytes at x0 - 1 ..= x0 + n, mirrored.
                let mirror = |i: isize| -> usize {
                    let w = width as isize;
                    let r = if i < 0 {
                        -i
                    } else if i >= w {
                        2 * w - 2 - i
                    } else {
                        i
                    };
                    r.clamp(0, w - 1) as usize
                };
                let wide: Vec<Vec<u16>> = frame
                    .iter()
                    .map(|row| {
                        (0..n + 2)
                            .map(|j| 16 * row[mirror(x0 as isize - 1 + j as isize)] as u16)
                            .collect()
                    })
                    .collect();
                let mut want = vec![0u16; n];
                scalar::bayer_luma_row([&wide[0], &wide[1], &wide[2]], &mut want, n);
                let mut got = vec![0u16; n];
                bayer_luma_u8_row([&frame[0], &frame[1], &frame[2]], x0, &mut got, n, width);
                assert_eq!(got, want, "bayer width {width} x0 {x0} seed {seed}");
            }
            // Quads: 2 n bytes of two rows from column 0.
            let half = width / 2;
            let pairs: Vec<u16> = (0..2 * half).map(|j| 16 * frame[0][j] as u16).collect();
            let pairs_b: Vec<u16> = (0..2 * half).map(|j| 16 * frame[1][j] as u16).collect();
            let mut want = vec![0u16; half];
            scalar::quad_luma_row(&pairs, &pairs_b, &mut want, half);
            let mut got = vec![0u16; half];
            quad_luma_u8_row(&frame[0][..2 * half], &frame[1][..2 * half], &mut got, half);
            assert_eq!(got, want, "quads width {width} seed {seed}");
        }
    }
}

/// Each byte-luma leaf on its own (every feature set this machine has, and NEON on AArch64),
/// finished by the scalar kernel as the dispatcher does, equals the scalar oracle.
#[test]
fn u8_luma_leaves_match() {
    for width in (8..=40).chain([95, 96, 97, 255, 1280]) {
        for seed in 0..4u64 {
            let frame: Vec<Vec<u8>> = (0..3)
                .map(|i| bytes(width, seed * 11 + i + width as u64))
                .collect();
            let rows = [&frame[0][..], &frame[1][..], &frame[2][..]];
            // Interior columns only (the dispatcher does the mirrored edges).
            let base = 1;
            let m = width - 2;
            let mut want = vec![0u16; m];
            scalar::bayer_luma_u8_interior(rows, base, &mut want);
            #[allow(unused_mut)]
            let mut leaves: Vec<(&str, usize, Vec<u16>)> = Vec::new();
            #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
            for f in [
                X86FeatureSet {
                    sse2: true,
                    ..Default::default()
                },
                X86FeatureSet::detect(),
            ] {
                if !f.sse2 {
                    continue;
                }
                let mut got = vec![0u16; m];
                let outcome = x86::bayer_luma_u8_row(f, rows, base, &mut got);
                let n = outcome.map_or(0, |(_, n)| n);
                scalar::bayer_luma_u8_interior(rows, base + n, &mut got[n..]);
                leaves.push(("x86", n, got));
            }
            #[cfg(all(feature = "neon", target_arch = "aarch64"))]
            {
                let mut got = vec![0u16; m];
                let n = neon::bayer_luma_u8_row(rows, base, &mut got).map_or(0, |(_, n)| n);
                scalar::bayer_luma_u8_interior(rows, base + n, &mut got[n..]);
                leaves.push(("neon", n, got));
            }
            for (name, _, got) in leaves {
                assert_eq!(got, want, "{name} width {width} seed {seed}");
            }
        }
    }
}

/// The quad byte-luma leaves on their own (each feature set, NEON on AArch64) against the
/// scalar kernel.
#[test]
fn u8_quad_leaves_match() {
    for width in (1..=40).chain([63, 64, 65, 255, 640]) {
        for seed in 0..4u64 {
            let top = bytes(2 * width, seed * 5 + width as u64);
            let bottom = bytes(2 * width, seed * 5 + 1 + width as u64);
            let mut want = vec![0u16; width];
            scalar::quad_luma_u8_row(&top, &bottom, &mut want, width);
            #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
            for f in [
                X86FeatureSet {
                    sse2: true,
                    ..Default::default()
                },
                X86FeatureSet::detect(),
            ] {
                if !f.sse2 {
                    continue;
                }
                let mut got = vec![0u16; width];
                let n =
                    x86::quad_luma_u8_row(f, &top, &bottom, &mut got, width).map_or(0, |(_, n)| n);
                scalar::quad_luma_u8_row(&top[2 * n..], &bottom[2 * n..], &mut got[n..], width - n);
                assert_eq!(got, want, "x86 width {width} seed {seed}");
            }
            #[cfg(all(feature = "neon", target_arch = "aarch64"))]
            {
                let mut got = vec![0u16; width];
                let n =
                    neon::quad_luma_u8_row(&top, &bottom, &mut got, width).map_or(0, |(_, n)| n);
                scalar::quad_luma_u8_row(&top[2 * n..], &bottom[2 * n..], &mut got[n..], width - n);
                assert_eq!(got, want, "neon width {width} seed {seed}");
            }
        }
    }
}

/// The fused tone-in-sum kernels equal the luma kernel followed by the table, for random tables
/// and rows, and for every byte value as a uniform neighbourhood (the sum is then `16 b`).
#[test]
fn u8_tone_matches_luma_then_table() {
    let table: [u8; 4096] =
        core::array::from_fn(|k| (k as u32).wrapping_mul(2_654_435_761).rotate_left(7) as u8);
    for width in (4..=40).chain([95, 96, 97, 255, 1280]) {
        for seed in 0..4u64 {
            let frame: Vec<Vec<u8>> = (0..3)
                .map(|i| bytes(width, seed * 13 + i + width as u64))
                .collect();
            let rows = [&frame[0][..], &frame[1][..], &frame[2][..]];
            for (x0, n) in [(0, width), (2.min(width - 2), width - 2)] {
                let n = n.min(width - x0);
                let mut luma = vec![0u16; n];
                bayer_luma_u8_row(rows, x0, &mut luma, n, width);
                let want: Vec<u8> = luma.iter().map(|&v| table[v as usize]).collect();
                let mut got = vec![0u8; n];
                bayer_tone_u8_row(rows, x0, &mut got, n, width, &table);
                assert_eq!(got, want, "bayer width {width} x0 {x0} seed {seed}");
            }
            let half = width / 2;
            let mut luma = vec![0u16; half];
            quad_luma_u8_row(
                &frame[0][..2 * half],
                &frame[1][..2 * half],
                &mut luma,
                half,
            );
            let want: Vec<u8> = luma.iter().map(|&v| table[v as usize]).collect();
            let mut got = vec![0u8; half];
            quad_tone_u8_row(
                &frame[0][..2 * half],
                &frame[1][..2 * half],
                &mut got,
                half,
                &table,
            );
            assert_eq!(got, want, "quads width {width} seed {seed}");
        }
    }
    // Uniform neighbourhoods: a byte b in every neighbour makes the bayer sum 16 b and the quad
    // sum 4 b (times four: 16 b), so the table entry is at 16 b.
    for b in 0..=255u8 {
        let row = [b; 9];
        let rows = [&row[..], &row[..], &row[..]];
        let mut got = [0u8; 1];
        bayer_tone_u8_row(rows, 1, &mut got, 1, 9, &table);
        assert_eq!(got[0], table[16 * b as usize], "uniform byte {b}");
        let mut got = [0u8; 1];
        quad_tone_u8_row(&row[..4], &row[..4], &mut got, 1, &table);
        assert_eq!(got[0], table[16 * b as usize], "uniform quad byte {b}");
    }
}

const PATTERNS: [CfaOrder; 4] = [
    CfaOrder::Rggb,
    CfaOrder::Bggr,
    CfaOrder::Grbg,
    CfaOrder::Gbrg,
];

#[test]
fn quads_match() {
    for pattern in PATTERNS {
        check("quad_rgb", 3, 1, GUARD, |runner, w, out| {
            let (t, b) = (
                words(2 * w, w as u64, 4095),
                words(2 * w, w as u64 + 1, 4095),
            );
            let out = split3(out);
            match runner {
                Runner::Oracle => scalar::quad_rgb_row(&t, &b, out, w, pattern),
                Runner::Dispatch => drop(quad_rgb_row(&t, &b, out, w, pattern)),
                _ => {
                    let [r, g, bl] = out;
                    return leaf_call!(
                        runner,
                        quad_rgb_row(&t, &b, [&mut r[..w], &mut g[..w], &mut bl[..w]], w, pattern)
                    );
                }
            }
            w
        });
    }
    check("quad_luma", 1, 1, GUARD, |runner, w, out| {
        let (t, b) = (
            words(2 * w, w as u64, 4095),
            words(2 * w, w as u64 + 1, 4095),
        );
        let dst = out[0].as_mut_slice();
        match runner {
            Runner::Oracle => scalar::quad_luma_row(&t, &b, dst, w),
            Runner::Dispatch => drop(quad_luma_row(&t, &b, dst, w)),
            _ => return leaf_call!(runner, quad_luma_row(&t, &b, &mut dst[..w], w)),
        }
        w
    });
}

#[test]
fn ccm_matches() {
    let matrices: [[i16; 9]; 3] = [
        [1024, 0, 0, 0, 1024, 0, 0, 0, 1024],
        [1843, -614, -205, -307, 1536, -205, -102, -717, 1843],
        [
            32767, -32768, 32767, -32768, 32767, -32768, 100, -5000, 9000,
        ],
    ];
    for m in matrices {
        check("ccm", 3, 1, GUARD, |runner, w, out| {
            for (i, plane) in out.iter_mut().enumerate() {
                plane[..w].copy_from_slice(&words(w, w as u64 * 3 + i as u64, 4095));
            }
            let planes = split3(out);
            match runner {
                Runner::Oracle => scalar::ccm_row(planes, &m, w),
                Runner::Dispatch => drop(ccm_row(planes, &m, w)),
                _ => {
                    let [r, g, b] = planes;
                    return leaf_call!(
                        runner,
                        ccm_row([&mut r[..w], &mut g[..w], &mut b[..w]], &m, w)
                    );
                }
            }
            w
        });
    }
}

#[test]
fn narrow_and_lut_match() {
    check("narrow", 1, 1, 0xA7u8, |runner, w, out| {
        // Include out-of-range inputs: narrowing saturates.
        let src = words(w, w as u64, if w % 2 == 0 { 4095 } else { u16::MAX });
        let dst = out[0].as_mut_slice();
        match runner {
            Runner::Oracle => scalar::narrow_row(&src, dst, w),
            Runner::Dispatch => drop(narrow_row(&src, dst, w)),
            _ => return leaf_call!(runner, narrow_row(&src, &mut dst[..w], w)),
        }
        w
    });
    for seed in 0..3u64 {
        let nodes: [u8; 257] = std::array::from_fn(|i| bytes(257, seed)[i]);
        let lut = ToneLut::from_nodes(nodes);
        check("lut", 1, 1, 0xA7u8, |runner, w, out| {
            let src = words(w, w as u64 + seed, if w % 3 == 0 { u16::MAX } else { 4095 });
            let dst = out[0].as_mut_slice();
            match runner {
                Runner::Oracle => scalar::lut_row(&src, dst, lut.full(), w),
                Runner::Dispatch => drop(lut_row(&src, dst, &lut, w)),
                _ => return leaf_call!(runner, lut_row(&src, &mut dst[..w], &lut, w)),
            }
            w
        });
    }
    // The expanded table interpolates the nodes.
    let lut = ToneLut::from_nodes(std::array::from_fn(|i| (i as u32 * 255 / 256) as u8));
    assert_eq!(lut.full()[0], 0);
    assert_eq!(lut.full()[16 * 100], lut.nodes()[100]);
    assert_eq!(
        lut.full()[16 * 100 + 8],
        (lut.nodes()[100] as u32 + lut.nodes()[101] as u32).div_ceil(2) as u8
    );
}

/// Every input code (and some above 4095) through every node set shape: random, extreme
/// steps (0 next to 255 both ways), falling, flat.
#[test]
fn lut_every_code() {
    let (src, shapes) = lut_cases();
    for nodes in shapes {
        let lut = ToneLut::from_nodes(nodes);
        let mut want = vec![0u8; src.len()];
        scalar::lut_row(&src, &mut want, lut.full(), src.len());
        for runner in runners() {
            let mut got = vec![0u8; src.len()];
            let done = match runner {
                Runner::Oracle => unreachable!(),
                Runner::Dispatch => {
                    let _ = lut_row(&src, &mut got, &lut, src.len());
                    src.len()
                }
                _ => leaf_call!(runner, lut_row(&src, &mut got, &lut, src.len())),
            };
            assert_eq!(got[..done], want[..done], "{runner:?}");
        }
    }
}

/// Every input code (and some above 4095), and the node sets of [`lut_every_code`].
fn lut_cases() -> (Vec<u16>, [[u8; 257]; 5]) {
    let src = (0..4096 + 64)
        .map(|x| if x < 4096 { x } else { u16::MAX - x })
        .collect();
    let shapes = [
        std::array::from_fn(|i| bytes(257, 7)[i]),
        std::array::from_fn(|i| if i % 2 == 0 { 0 } else { 255 }),
        std::array::from_fn(|i| 255 - (i as u32 * 255 / 256) as u8),
        [200; 257],
        std::array::from_fn(|i| if i < 128 { 0 } else { 255 }),
    ];
    (src, shapes)
}

/// The AVX-512 VBMI tone table where the CPU has it, saying which happened: CI's log line
/// ("ran on AVX-512 VBMI", or the `NOT RUN [avx512]` line) records whether a run exercised it.
/// Built only on x86 with the `x86` feature.
#[test]
#[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
fn avx512vbmi_tone_leaf() {
    let f = X86FeatureSet::detect();
    if !f.avx512vbmi {
        styx_frame::not_run::not_run("avx512", "AVX-512 VBMI tone table", "no AVX-512 here");
        return;
    }
    let (src, shapes) = lut_cases();
    for nodes in shapes {
        let lut = ToneLut::from_nodes(nodes);
        let mut want = vec![0u8; src.len()];
        scalar::lut_row(&src, &mut want, lut.full(), src.len());
        let mut got = vec![0u8; src.len()];
        let (backend, done) = x86::lut_row(f, &src, &mut got, &lut, src.len()).unwrap();
        assert_eq!(backend, SimdBackend::X86Avx512Vbmi);
        assert_eq!(got[..done], want[..done]);
    }
    eprintln!("ran on AVX-512 VBMI");
}

/// The quadratic tone curve's leaves against its scalar evaluation, bit for bit: a fitted
/// curve and coefficients that saturate (the sums and the output, both ways).
#[test]
fn poly_tone_matches() {
    let srgb = ToneLut::from_curve(srgb);
    let polys = [
        poly::PolyTone::fit(srgb.full()).expect("sRGB fits"),
        poly::PolyTone {
            c: [
                [
                    [-900, 30000, 8, -32768, 32767, 3, 8000, 0],
                    [5, -7, 9000, 1, 2, -3, 0, 0],
                ],
                [
                    [12000, -400, 32767, 0, -32768, 7000, -3, 5],
                    [-32768, 1, 4, 0, 30000, 7, 0, 0],
                ],
                [
                    [-30000, 20000, 0, 1, 32767, -2000, 15, 0],
                    [9, 32767, -5, 6, 0, -20000, 0, 0],
                ],
            ],
        },
    ];
    for (k, p) in polys.iter().enumerate() {
        check("poly", 1, 1, 0xA7u8, |runner, w, out| {
            let src = words(
                w,
                w as u64 + k as u64,
                if w % 3 == 0 { u16::MAX } else { 4095 },
            );
            let dst = out[0].as_mut_slice();
            match runner {
                Runner::Oracle => poly::poly_row(&src, dst, p, w),
                Runner::Dispatch => drop(poly_row(&src, dst, p, w)),
                _ => return leaf_call!(runner, poly_row(&src, &mut dst[..w], p, w)),
            }
            w
        });
    }
}

#[test]
fn interleave_and_luma_match() {
    check("interleave", 1, 3, 0xA7u8, |runner, w, out| {
        let p: Vec<Vec<u8>> = (0..3).map(|i| bytes(w, w as u64 * 3 + i)).collect();
        let planes = [&p[0][..], &p[1][..], &p[2][..]];
        let dst = out[0].as_mut_slice();
        match runner {
            Runner::Oracle => scalar::interleave_rgb_row(planes, dst, w),
            Runner::Dispatch => drop(interleave_rgb_row(planes, dst, w)),
            _ => return leaf_call!(runner, interleave_rgb_row(planes, &mut dst[..3 * w], w)),
        }
        w
    });
    for c in [YuvCoeffs::BT601_FULL, YuvCoeffs::BT709_LIMITED] {
        check("rgb_to_y", 1, 1, 0xA7u8, |runner, w, out| {
            let p: Vec<Vec<u8>> = (0..3).map(|i| bytes(w, w as u64 * 3 + i)).collect();
            let planes = [&p[0][..], &p[1][..], &p[2][..]];
            let dst = out[0].as_mut_slice();
            match runner {
                Runner::Oracle => scalar::rgb_to_y_row(planes, dst, w, &c),
                Runner::Dispatch => drop(rgb_to_y_row(planes, dst, w, &c)),
                _ => return leaf_call!(runner, rgb_to_y_row(planes, &mut dst[..w], w, &c)),
            }
            w
        });
    }
}

#[test]
fn chroma_matches() {
    for c in [YuvCoeffs::BT601_FULL, YuvCoeffs::BT709_LIMITED] {
        for interleaved in [false, true] {
            // Interleaved: one plane of UV pairs; planar: U and V.
            let (planes, units) = if interleaved { (1, 2) } else { (2, 1) };
            check("rgb_to_uv", planes, units, 0xA7u8, |runner, w, out| {
                let rows: Vec<Vec<u8>> = (0..6).map(|i| bytes(2 * w, w as u64 * 6 + i)).collect();
                let top = [&rows[0][..], &rows[1][..], &rows[2][..]];
                let bottom = [&rows[3][..], &rows[4][..], &rows[5][..]];
                let mut empty = Vec::new();
                let (u, v) = match out {
                    [u, v] => (u, v),
                    [u] => (u, &mut empty),
                    _ => unreachable!(),
                };
                match runner {
                    Runner::Oracle => scalar::rgb_to_uv_row(top, bottom, u, v, w, &c, interleaved),
                    Runner::Dispatch => drop(rgb_to_uv_row(top, bottom, u, v, w, &c, interleaved)),
                    _ => {
                        let (u, v) = if interleaved {
                            (&mut u[..2 * w], &mut v[..0])
                        } else {
                            (&mut u[..w], &mut v[..w])
                        };
                        return leaf_call!(
                            runner,
                            rgb_to_uv_row(top, bottom, u, v, w, &c, interleaved)
                        );
                    }
                }
                w
            });
        }
    }
}

/// The colour at column `x`, row `y` of a mosaic with `p` (as the soft ISP's `CfaPattern`).
fn channel_at(p: CfaOrder, x: usize, y: usize) -> styx_format::Channel {
    use styx_format::Channel::{Blue, Green, Red};
    let quad = match p {
        CfaOrder::Rggb => [Red, Green, Green, Blue],
        CfaOrder::Bggr => [Blue, Green, Green, Red],
        CfaOrder::Grbg => [Green, Red, Blue, Green],
        CfaOrder::Gbrg => [Green, Blue, Red, Green],
    };
    quad[(y & 1) * 2 + (x & 1)]
}

#[test]
fn row_kinds_follow_the_pattern() {
    for pattern in PATTERNS {
        for y in 0..4 {
            let kind = RowKind::of(pattern, y);
            for x in 0..4 {
                let ch = channel_at(pattern, x, y);
                assert_eq!(kind.is_green(x), ch == styx_format::Channel::Green);
                if ch != styx_format::Channel::Green {
                    assert_eq!(kind.x_is_red, ch == styx_format::Channel::Red);
                }
            }
        }
    }
}

#[test]
fn zone_sums_match() {
    for width in widths() {
        let rows: Vec<Vec<u16>> = (0..3)
            .map(|i| words(width, width as u64 * 3 + i, 4095))
            .collect();
        let rgb = [&rows[0][..], &rows[1][..], &rows[2][..]];
        for sat in [0u16, 1, 2000, 3890, 4095, 4096] {
            let want = scalar::zone_sums(rgb, width, sat);
            assert_eq!(
                zone_sums(rgb, width, sat).0,
                want,
                "width {width} sat {sat}"
            );
            for runner in runners() {
                #[allow(unused_variables)]
                let leaf: Option<(SimdBackend, usize, [u32; 5])> = match runner {
                    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
                    Runner::X86(f) => x86::zone_sums(f, rgb, width, sat),
                    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
                    Runner::Neon => neon::zone_sums(rgb, width, sat),
                    #[cfg(all(
                        feature = "neon",
                        feature = "std",
                        target_arch = "arm",
                        target_os = "linux"
                    ))]
                    Runner::Neon32 => neon32::zone_sums(rgb, width, sat),
                    #[cfg(all(feature = "rvv", target_arch = "riscv64", target_os = "linux"))]
                    Runner::Rvv => rvv::zone_sums(rgb, width, sat),
                    _ => None,
                };
                if let Some((_, done, sums)) = leaf {
                    assert_eq!(
                        sums,
                        scalar::zone_sums(rgb, done, sat),
                        "{runner:?} width {width}"
                    );
                }
            }
        }
    }
}

#[test]
fn luma_bins_match() {
    for bins in [1u16, 7, 64, 256, 1000, 4096] {
        check("luma bins", 1, 1, GUARD, |runner, w, out| {
            let rows: Vec<Vec<u16>> = (0..3)
                .map(|i| words(w, w as u64 * 3 + i + bins as u64, 4095))
                .collect();
            let rgb = [&rows[0][..], &rows[1][..], &rows[2][..]];
            let dst = out[0].as_mut_slice();
            match runner {
                Runner::Oracle => scalar::luma_bins_row(rgb, dst, bins, w),
                Runner::Dispatch => drop(luma_bins_row(rgb, dst, bins, w)),
                _ => return leaf_call!(runner, luma_bins_row(rgb, &mut dst[..w], bins, w)),
            }
            w
        });
    }
}

#[test]
fn unpack_raw10_hi_le_matches() {
    for width in widths() {
        let src: Vec<u8> = words(raw10_bytes(width), width as u64 + 77, 255)
            .into_iter()
            .map(|v| v as u8)
            .collect();
        let mut want = vec![0xA5u8; width * 2 + 16];
        scalar::unpack_raw10_hi_le_row(&src, &mut want[..width * 2], width);
        // Cross-check against unpack_raw10_row << 6.
        let mut raw = vec![0u16; width];
        scalar::unpack_raw10_row(&src, &mut raw, width);
        for (i, &s) in raw.iter().enumerate() {
            assert_eq!(
                &want[i * 2..i * 2 + 2],
                &(s << 6).to_le_bytes(),
                "width {width} px {i}"
            );
        }
        for runner in runners() {
            let mut got = vec![0xA5u8; width * 2 + 16];
            let done = match runner {
                Runner::Oracle => unreachable!(),
                Runner::Dispatch => {
                    unpack_raw10_hi_le_row(&src, &mut got[..width * 2], width);
                    width
                }
                _ => leaf_call!(
                    runner,
                    unpack_raw10_hi_le_row(&src, &mut got[..width * 2], width)
                ),
            };
            assert_eq!(
                &got[..done * 2],
                &want[..done * 2],
                "{runner:?} width {width}"
            );
            assert!(
                got[done * 2..].iter().all(|&b| b == 0xA5),
                "{runner:?} width {width} overwrote guard"
            );
        }
    }
}

#[test]
fn widen_u8_hi_matches() {
    for width in widths() {
        let src: Vec<u8> = words(width, width as u64 + 91, 255)
            .into_iter()
            .map(|v| v as u8)
            .collect();
        let mut want = vec![0xA5u8; width * 2 + 16];
        scalar::widen_u8_hi_row(&src, &mut want[..width * 2], width);
        for runner in runners() {
            let mut got = vec![0xA5u8; width * 2 + 16];
            let done = match runner {
                Runner::Oracle => unreachable!(),
                Runner::Dispatch => {
                    widen_u8_hi_row(&src, &mut got[..width * 2], width);
                    width
                }
                _ => leaf_call!(runner, widen_u8_hi_row(&src, &mut got[..width * 2], width)),
            };
            assert_eq!(
                &got[..done * 2],
                &want[..done * 2],
                "{runner:?} width {width}"
            );
            assert!(
                got[done * 2..].iter().all(|&b| b == 0xA5),
                "{runner:?} width {width} overwrote guard"
            );
        }
    }
}

#[test]
fn shl_u16_le_matches() {
    for shift in [0u32, 4, 6, 8] {
        for width in widths() {
            let src = words(width, width as u64 * 11 + u64::from(shift), 1023);
            let mut want = vec![0xA5u8; width * 2 + 16];
            scalar::shl_u16_le_row(&src, &mut want[..width * 2], shift, width);
            for runner in runners() {
                let mut got = vec![0xA5u8; width * 2 + 16];
                let done = match runner {
                    Runner::Oracle => unreachable!(),
                    Runner::Dispatch => {
                        shl_u16_le_row(&src, &mut got[..width * 2], shift, width);
                        width
                    }
                    _ => leaf_call!(
                        runner,
                        shl_u16_le_row(&src, &mut got[..width * 2], shift, width)
                    ),
                };
                assert_eq!(
                    &got[..done * 2],
                    &want[..done * 2],
                    "{runner:?} shift {shift} width {width}"
                );
                assert!(
                    got[done * 2..].iter().all(|&b| b == 0xA5),
                    "{runner:?} shift {shift} width {width} overwrote guard"
                );
            }
        }
    }
}

#[test]
fn front_raw10_matches() {
    for (black, max_gain) in [([0u16, 0], 1024u16), ([64, 128], 4096), ([1023, 500], 65535)] {
        check("front_raw10", 1, 1, GUARD, |runner, w, out| {
            let src = bytes(raw10_bytes(w), w as u64 + u64::from(black[0]));
            let gains = words(w, w as u64 * 7 + u64::from(max_gain), max_gain);
            let dst = out[0].as_mut_slice();
            match runner {
                Runner::Oracle => scalar::front_raw10_row(&src, dst, black, &gains, w),
                Runner::Dispatch => drop(front_raw10_row(&src, dst, black, &gains, w)),
                _ => {
                    return leaf_call!(
                        runner,
                        front_raw10_row(&src, &mut dst[..w], black, &gains, w)
                    );
                }
            }
            w
        });
    }
}

#[test]
fn quad_rgb_narrow_yuv_matches() {
    for pattern in PATTERNS {
        for c in [YuvCoeffs::BT601_FULL, YuvCoeffs::BT709_LIMITED] {
            for interleaved in [false, true] {
                for width in widths().filter(|w| w % 2 == 0) {
                    let top0 = words(2 * width, width as u64 * 4, 4095);
                    let bot0 = words(2 * width, width as u64 * 4 + 1, 4095);
                    let top1 = words(2 * width, width as u64 * 4 + 2, 4095);
                    let bot1 = words(2 * width, width as u64 * 4 + 3, 4095);
                    let c_len = if interleaved { width } else { width / 2 };

                    let mut y0_want = vec![0xA7u8; width + 32];
                    let mut y1_want = vec![0xA7u8; width + 32];
                    let mut u_want = vec![0xA7u8; c_len + 32];
                    let mut v_want = vec![0xA7u8; width / 2 + 32];
                    scalar::quad_rgb_narrow_yuv_rows(
                        &top0,
                        &bot0,
                        &top1,
                        &bot1,
                        &mut y0_want[..width],
                        &mut y1_want[..width],
                        &mut u_want[..c_len],
                        &mut v_want[..if interleaved { 0 } else { width / 2 }],
                        width,
                        pattern,
                        &c,
                        interleaved,
                    );

                    for runner in runners() {
                        let mut y0_got = vec![0xA7u8; width + 32];
                        let mut y1_got = vec![0xA7u8; width + 32];
                        let mut u_got = vec![0xA7u8; c_len + 32];
                        let mut v_got = vec![0xA7u8; width / 2 + 32];
                        let v_len = if interleaved { 0 } else { width / 2 };
                        let done = match runner {
                            Runner::Oracle => unreachable!(),
                            Runner::Dispatch => {
                                quad_rgb_narrow_yuv_rows(
                                    &top0,
                                    &bot0,
                                    &top1,
                                    &bot1,
                                    &mut y0_got[..width],
                                    &mut y1_got[..width],
                                    &mut u_got[..c_len],
                                    &mut v_got[..v_len],
                                    width,
                                    pattern,
                                    &c,
                                    interleaved,
                                );
                                width
                            }
                            _ => leaf_call!(
                                runner,
                                quad_rgb_narrow_yuv_rows(
                                    &top0,
                                    &bot0,
                                    &top1,
                                    &bot1,
                                    &mut y0_got[..width],
                                    &mut y1_got[..width],
                                    &mut u_got[..c_len],
                                    &mut v_got[..v_len],
                                    width,
                                    pattern,
                                    &c,
                                    interleaved,
                                )
                            ),
                        };
                        let cdone = if interleaved { done } else { done / 2 };
                        assert_eq!(
                            y0_got[..done],
                            y0_want[..done],
                            "{runner:?} {pattern:?} width {width} y0"
                        );
                        assert_eq!(
                            y1_got[..done],
                            y1_want[..done],
                            "{runner:?} {pattern:?} width {width} y1"
                        );
                        assert_eq!(
                            u_got[..cdone],
                            u_want[..cdone],
                            "{runner:?} {pattern:?} width {width} u"
                        );
                        if !interleaved {
                            assert_eq!(
                                v_got[..cdone],
                                v_want[..cdone],
                                "{runner:?} {pattern:?} width {width} v"
                            );
                        }
                        assert!(y0_got[width..].iter().all(|&b| b == 0xA7));
                        assert!(y1_got[width..].iter().all(|&b| b == 0xA7));
                        assert!(u_got[c_len..].iter().all(|&b| b == 0xA7));
                        assert!(v_got[v_len..].iter().all(|&b| b == 0xA7));
                    }
                }
            }
        }
    }
}

#[test]
fn rgb8_pair_to_yuv420_matches() {
    for c in [YuvCoeffs::BT601_FULL, YuvCoeffs::BT709_LIMITED] {
        for interleaved in [false, true] {
            for width in widths().filter(|w| w % 2 == 0) {
                let t0 = bytes(width, width as u64 * 6);
                let t1 = bytes(width, width as u64 * 6 + 1);
                let t2 = bytes(width, width as u64 * 6 + 2);
                let b0 = bytes(width, width as u64 * 6 + 3);
                let b1 = bytes(width, width as u64 * 6 + 4);
                let b2 = bytes(width, width as u64 * 6 + 5);
                let top = [&t0[..], &t1[..], &t2[..]];
                let bottom = [&b0[..], &b1[..], &b2[..]];
                let c_len = if interleaved { width } else { width / 2 };
                let v_len = if interleaved { 0 } else { width / 2 };

                let mut y0_want = vec![0xA7u8; width + 32];
                let mut y1_want = vec![0xA7u8; width + 32];
                let mut u_want = vec![0xA7u8; c_len + 32];
                let mut v_want = vec![0xA7u8; v_len + 32];
                scalar::rgb8_pair_to_yuv420_rows(
                    top,
                    bottom,
                    &mut y0_want[..width],
                    &mut y1_want[..width],
                    &mut u_want[..c_len],
                    &mut v_want[..v_len],
                    width,
                    &c,
                    interleaved,
                );
                // Also verify bit-exactness against separate rgb_to_y + rgb_to_uv oracles.
                let mut y0_sep = vec![0u8; width];
                let mut y1_sep = vec![0u8; width];
                let mut u_sep = vec![0u8; c_len];
                let mut v_sep = vec![0u8; v_len];
                scalar::rgb_to_y_row(top, &mut y0_sep, width, &c);
                scalar::rgb_to_y_row(bottom, &mut y1_sep, width, &c);
                scalar::rgb_to_uv_row(top, bottom, &mut u_sep, &mut v_sep, width / 2, &c, interleaved);
                assert_eq!(y0_want[..width], y0_sep);
                assert_eq!(y1_want[..width], y1_sep);
                assert_eq!(u_want[..c_len], u_sep);
                assert_eq!(v_want[..v_len], v_sep);

                for runner in runners() {
                    let mut y0_got = vec![0xA7u8; width + 32];
                    let mut y1_got = vec![0xA7u8; width + 32];
                    let mut u_got = vec![0xA7u8; c_len + 32];
                    let mut v_got = vec![0xA7u8; v_len + 32];
                    let done = match runner {
                        Runner::Oracle => unreachable!(),
                        Runner::Dispatch => {
                            rgb8_pair_to_yuv420_rows(
                                top,
                                bottom,
                                &mut y0_got[..width],
                                &mut y1_got[..width],
                                &mut u_got[..c_len],
                                &mut v_got[..v_len],
                                width,
                                &c,
                                interleaved,
                            );
                            width
                        }
                        _ => leaf_call!(
                            runner,
                            rgb8_pair_to_yuv420_rows(
                                top,
                                bottom,
                                &mut y0_got[..width],
                                &mut y1_got[..width],
                                &mut u_got[..c_len],
                                &mut v_got[..v_len],
                                width,
                                &c,
                                interleaved,
                            )
                        ),
                    };
                    let cdone = if interleaved { done } else { done / 2 };
                    assert_eq!(
                        y0_got[..done],
                        y0_want[..done],
                        "{runner:?} width {width} y0"
                    );
                    assert_eq!(
                        y1_got[..done],
                        y1_want[..done],
                        "{runner:?} width {width} y1"
                    );
                    assert_eq!(
                        u_got[..cdone],
                        u_want[..cdone],
                        "{runner:?} width {width} u"
                    );
                    if !interleaved {
                        assert_eq!(
                            v_got[..cdone],
                            v_want[..cdone],
                            "{runner:?} width {width} v"
                        );
                    }
                    assert!(y0_got[width..].iter().all(|&b| b == 0xA7));
                    assert!(y1_got[width..].iter().all(|&b| b == 0xA7));
                    assert!(u_got[c_len..].iter().all(|&b| b == 0xA7));
                    assert!(v_got[v_len..].iter().all(|&b| b == 0xA7));
                }
            }
        }
    }
}

#[test]
fn mono_zone_sums_match() {
    for width in widths() {
        let luma = words(width, width as u64 * 5 + 3, 4095);
        for sat in [0u16, 1, 2000, 3890, 4095, 4096] {
            let want = scalar::mono_zone_sums(&luma, width, sat);
            assert_eq!(
                mono_zone_sums(&luma, width, sat).0,
                want,
                "width {width} sat {sat}"
            );
            for runner in runners() {
                #[allow(unused_variables)]
                let leaf: Option<(SimdBackend, usize, [u32; 3])> = match runner {
                    #[cfg(all(feature = "x86", any(target_arch = "x86", target_arch = "x86_64")))]
                    Runner::X86(f) => x86::mono_zone_sums(f, &luma, width, sat),
                    #[cfg(all(feature = "neon", target_arch = "aarch64"))]
                    Runner::Neon => neon::mono_zone_sums(&luma, width, sat),
                    _ => None,
                };
                if let Some((_, done, sums)) = leaf {
                    assert_eq!(
                        sums,
                        scalar::mono_zone_sums(&luma, done, sat),
                        "{runner:?} width {width} sat {sat}"
                    );
                }
            }
        }
    }
}

#[test]
fn mono_luma_bins_match() {
    for bins in [1u16, 7, 64, 256, 1000, 4096] {
        check("mono luma bins", 1, 1, GUARD, |runner, w, out| {
            let luma = words(w, w as u64 * 5 + bins as u64, 4095);
            let dst = out[0].as_mut_slice();
            match runner {
                Runner::Oracle => scalar::mono_luma_bins_row(&luma, dst, bins, w),
                Runner::Dispatch => drop(mono_luma_bins_row(&luma, dst, bins, w)),
                _ => return leaf_call!(runner, mono_luma_bins_row(&luma, &mut dst[..w], bins, w)),
            }
            w
        });
    }
}

#[test]
fn lsc_lerp_matches() {
    for f_q15 in [0u16, 1, 16384, 32767, 32768] {
        check("lsc lerp", 1, 1, GUARD, |runner, w, out| {
            let a = words(w, w as u64 * 13 + u64::from(f_q15), u16::MAX);
            let b = words(w, w as u64 * 17 + u64::from(f_q15), u16::MAX);
            let dst = out[0].as_mut_slice();
            match runner {
                Runner::Oracle => scalar::lsc_lerp_row(&a, &b, dst, f_q15, w),
                Runner::Dispatch => drop(lsc_lerp_row(&a, &b, dst, f_q15, w)),
                _ => {
                    if f_q15 == 0 {
                        dst[..w].copy_from_slice(&a[..w]);
                        return w;
                    }
                    if f_q15 == 32768 {
                        dst[..w].copy_from_slice(&b[..w]);
                        return w;
                    }
                    return leaf_call!(runner, lsc_lerp_row(&a, &b, &mut dst[..w], f_q15, w));
                }
            }
            w
        });
    }
}

#[test]
fn front_u8_matches_scalar_oracle() {
    for w in [0usize, 1, 2, 7, 8, 9, 15, 16, 17, 31, 32, 64, 130] {
        let src: Vec<u8> = bytes(w, 0xA733_0001 + w as u64);
        let gains = words(w, 0xA733_0002 + w as u64, u16::MAX);
        for black in [[0, 0], [4, 7], [200, 12]] {
            let mut want = vec![0u16; w];
            let mut got = vec![0u16; w];
            scalar::front_u8_row(&src, &mut want, black, &gains, w);
            front_u8_row(&src, &mut got, black, &gains, w);
            assert_eq!(got, want, "front_u8 w={w} black={black:?}");
            // Also verify equality against unpack u8 + front_row(shift = 8).
            let mut ref_row: Vec<u16> = src.iter().map(|&b| b as u16).collect();
            scalar::front_row(&mut ref_row, black, &gains, 8, w);
            assert_eq!(got, ref_row, "front_u8 vs front_row w={w} black={black:?}");
        }
    }
}

#[test]
fn zone_sums_and_bins_match_scalar_oracle() {
    for bins in [0u16, 1, 7, 64, 256, 1000, 4095, 4096] {
        for sat in [0u16, 1, 2000, 3900, 4095, 4096] {
            for w in [0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 129] {
                let mut r = words(w, 100 + w as u64 + bins as u64 + sat as u64, 4095);
                let mut g = words(w, 200 + w as u64 + bins as u64 + sat as u64, 4095);
                let mut b = words(w, 300 + w as u64 + bins as u64 + sat as u64, 4095);
                if w >= 8 {
                    let corners = [0u16, 1, 2, 3, 4092, 4093, 4094, 4095];
                    r[..8].copy_from_slice(&corners);
                    g[..8].copy_from_slice(&corners);
                    b[..8].copy_from_slice(&corners);
                }
                let mut want_bins = vec![0u16; w];
                let mut got_bins = vec![0u16; w];
                let want_sums = scalar::zone_sums_and_bins([&r, &g, &b], &mut want_bins, bins, w, sat);
                let (got_sums, _) = zone_sums_and_bins([&r, &g, &b], &mut got_bins, bins, w, sat);
                assert_eq!(got_sums, want_sums, "zone_sums_and_bins sums w={w} bins={bins} sat={sat}");
                assert_eq!(got_bins, want_bins, "zone_sums_and_bins bins w={w} bins={bins} sat={sat}");
                assert_eq!(got_sums, scalar::zone_sums([&r, &g, &b], w, sat));
                let mut separate_bins = vec![0u16; w];
                scalar::luma_bins_row([&r, &g, &b], &mut separate_bins, bins, w);
                assert_eq!(got_bins, separate_bins);

                let mut mwant_bins = vec![0u16; w];
                let mut mgot_bins = vec![0u16; w];
                let mwant = scalar::mono_zone_sums_and_bins(&g, &mut mwant_bins, bins, w, sat);
                let (mgot, _) = mono_zone_sums_and_bins(&g, &mut mgot_bins, bins, w, sat);
                assert_eq!(mgot, mwant, "mono_zone_sums_and_bins sums w={w} bins={bins} sat={sat}");
                assert_eq!(mgot_bins, mwant_bins, "mono_zone_sums_and_bins bins w={w} bins={bins} sat={sat}");
                assert_eq!(mgot, scalar::mono_zone_sums(&g, w, sat));
            }
        }
    }
}

#[test]
fn quad_rgb_lut_yuv_matches_scalar_oracle() {
    let lut = ToneLut::from_curve(|x| x.powf(1.0 / 2.2));
    for pattern in [
        CfaOrder::Rggb,
        CfaOrder::Bggr,
        CfaOrder::Grbg,
        CfaOrder::Gbrg,
    ] {
        for interleaved in [false, true] {
            for yuv in [YuvCoeffs::BT601_FULL, YuvCoeffs::BT709_LIMITED] {
                for w in [0usize, 2, 4, 14, 16, 18, 32, 34, 64] {
                    let top0 = words(2 * w, 1 + w as u64, 4095);
                    let bot0 = words(2 * w, 2 + w as u64, 4095);
                    let top1 = words(2 * w, 3 + w as u64, 4095);
                    let bot1 = words(2 * w, 4 + w as u64, 4095);
                    let (mut wy0, mut wy1) = (vec![0u8; w], vec![0u8; w]);
                    let (mut gy0, mut gy1) = (vec![0u8; w], vec![0u8; w]);
                    let c_len = if interleaved { w } else { w / 2 };
                    let (mut wu, mut wv) = (vec![0u8; c_len], vec![0u8; c_len]);
                    let (mut gu, mut gv) = (vec![0u8; c_len], vec![0u8; c_len]);
                    scalar::quad_rgb_lut_yuv_rows(
                        &top0,
                        &bot0,
                        &top1,
                        &bot1,
                        &mut wy0,
                        &mut wy1,
                        &mut wu,
                        &mut wv,
                        w,
                        pattern,
                        lut.full(),
                        &yuv,
                        interleaved,
                    );
                    quad_rgb_lut_yuv_rows(
                        &top0,
                        &bot0,
                        &top1,
                        &bot1,
                        &mut gy0,
                        &mut gy1,
                        &mut gu,
                        &mut gv,
                        w,
                        pattern,
                        lut.full(),
                        &yuv,
                        interleaved,
                    );
                    assert_eq!((&gy0, &gy1, &gu, &gv), (&wy0, &wy1, &wu, &wv));
                }
            }
        }
    }
}
