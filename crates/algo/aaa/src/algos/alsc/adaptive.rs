//! The adaptive part of ALSC: refines the red and blue tables from the colour statistics so
//! that neighbouring zones of similar colour come out the same colour.
//!
//! Ported from Raspberry Pi's `alsc.cpp` (BSD-2-Clause, Copyright (C) 2019 Raspberry Pi Ltd):
//! `calculateCrCb`, `applyCalTable`, `computeW`, `constructM`, `gaussSeidel2Sor` and
//! `runMatrixIterations`. For every zone `i` it solves for gains `λ` such that
//! `λ_i C_i ≈ λ_j C_j` for each neighbour `j` whose colour ratio `C` is close (a weight
//! `exp(-((C_i - C_j) / σ)² / 2)`), by Gauss-Seidel iterations with over-relaxation, each gain
//! bounded to `1 ± lambda_bound`. The original's `reaverage` (and `normalise` of the final
//! tables) leave their input unchanged (their `std::for_each` lambdas return a value instead of
//! assigning it), so this port does not rescale either: the results match what libcamera runs.

use alloc::vec::Vec;

use crate::stats::ZoneGrid;
#[cfg(not(feature = "std-core"))]
use styx_math::Float as _;

/// Marks a zone without usable colour statistics.
const INSUFFICIENT: f64 = -1.0;

/// The settings the iterations need (from [`super::AlscTuning`]).
#[derive(Debug, Clone, Copy)]
pub(super) struct Settings {
    pub sigma_cr: f64,
    pub sigma_cb: f64,
    pub min_count: f64,
    pub min_g: f64,
    pub omega: f64,
    pub n_iter: u32,
    pub threshold: f64,
    pub lambda_bound: f64,
}

/// One zone's colour (sums of normalised values and pixels counted), as the iterations see
/// it: already divided by any lens shading applied before the statistics.
pub(super) type Zone = (f64, f64, f64, u32);

/// Buffers the iterations use, kept across runs (no allocation per run once they have grown).
#[derive(Debug, Default, Clone)]
pub(super) struct Workspace {
    cr: Vec<f64>,
    cb: Vec<f64>,
    weights: Vec<[f64; 4]>,
    matrix: Vec<[f64; 4]>,
    #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
    fwd_blocks: Vec<[[f64; 4]; 4]>,
    #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
    bwd_blocks: Vec<[[f64; 4]; 4]>,
    old: Vec<f64>,
}

/// R/G and B/G per zone into `cr` and `cb`, or [`INSUFFICIENT`] where the zone is too dark or
/// too empty. The green and channel limits compare the mean on the 16-bit scale truncated to
/// an integer, as the original does with its integer sums.
fn cr_cb_into(zones: &[Zone], s: &Settings, cr: &mut Vec<f64>, cb: &mut Vec<f64>) {
    let min_g16 = s.min_g * 65536.0;
    cr.clear();
    cb.clear();
    for &(r, g, b, counted) in zones {
        let n = f64::from(counted.max(1));
        let low = |v: f64| (v / n * 65536.0).floor() <= min_g16;
        let (x, y) = if f64::from(counted) <= s.min_count || low(g) || low(r) || low(b) {
            (INSUFFICIENT, INSUFFICIENT)
        } else {
            (r / g, b / g)
        };
        cr.push(x);
        cb.push(y);
    }
}

#[inline(always)]
fn weight(ci: f64, cj: f64, neg_half_inv_sigma2: f64) -> f64 {
    if ci == INSUFFICIENT || cj == INSUFFICIENT {
        return 0.0;
    }
    let d = ci - cj;
    (d * d * neg_half_inv_sigma2).exp()
}

/// Neighbour weights, `[above, right, below, left]` per zone, into `out`.
/// Exploits symmetry (`w(i, j) == w(j, i)`) so each edge calls `exp` once.
fn weights_into(out: &mut Vec<[f64; 4]>, c: &[f64], w: usize, sigma: f64) {
    let n = c.len();
    out.clear();
    out.resize(n, [0.0; 4]);
    if w == 0 || n == 0 {
        return;
    }
    let neg_half_inv_sigma2 = -0.5 / (sigma * sigma);
    let h = n / w;
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let i = row + x;
            let ci = c[i];
            if x + 1 < w {
                let wr = weight(ci, c[i + 1], neg_half_inv_sigma2);
                out[i][1] = wr;
                out[i + 1][3] = wr;
            }
            if y + 1 < h {
                let wd = weight(ci, c[i + w], neg_half_inv_sigma2);
                out[i][2] = wd;
                out[i + w][0] = wd;
            }
        }
    }
}

/// The sparse matrix `M` (`M λ = λ`), diagonal divided out, into `out`.
fn matrix_into(out: &mut Vec<[f64; 4]>, c: &[f64], wts: &[[f64; 4]], w: usize) {
    const EPSILON: f64 = 0.001;
    let n = c.len();
    out.clear();
    if w == 0 || n == 0 {
        return;
    }
    if w >= 2 && n.is_multiple_of(w) && n >= w {
        let h = n / w;
        out.resize(n, [0.0; 4]);
        for y in 0..h {
            let row = y * w;
            let has_up = y > 0;
            let has_dn = y + 1 < h;
            let v_nb = usize::from(has_up) + usize::from(has_dn);
            for x in 0..w {
                let i = row + x;
                let has_left = x > 0;
                let has_right = x + 1 < w;
                let m = (v_nb + usize::from(has_left) + usize::from(has_right)) as f64;
                let wt = wts[i];
                let ci = c[i];
                let inv_diag = 1.0 / ((EPSILON + wt[0] + wt[1] + wt[2] + wt[3]) * ci);
                let eps_term = (EPSILON / m) * ci;
                let r = &mut out[i];
                if has_up {
                    r[0] = (wt[0] * c[i - w] + eps_term) * inv_diag;
                }
                if has_right {
                    r[1] = (wt[1] * c[i + 1] + eps_term) * inv_diag;
                }
                if has_dn {
                    r[2] = (wt[2] * c[i + w] + eps_term) * inv_diag;
                }
                if has_left {
                    r[3] = (wt[3] * c[i - 1] + eps_term) * inv_diag;
                }
            }
        }
        return;
    }
    out.extend((0..n).map(|i| {
        let has = [i >= w, i % w < w - 1, i < n - w, i % w != 0];
        let m = has.iter().filter(|&&h| h).count() as f64;
        let wt = wts[i];
        let inv_diag = 1.0 / ((EPSILON + wt[0] + wt[1] + wt[2] + wt[3]) * c[i]);
        let eps_term = (EPSILON / m) * c[i];
        let nb = [i.wrapping_sub(w), i + 1, i + w, i.wrapping_sub(1)];
        let mut row = [0.0; 4];
        for k in 0..4 {
            if has[k] {
                row[k] = (wt[k] * c[nb[k]] + eps_term) * inv_diag;
            }
        }
        row
    }));
}

/// One zone's new value from its neighbours (zero coefficients where there are none).
#[inline(always)]
fn zone(i: usize, m: &[[f64; 4]], l: &[f64], w: usize) -> f64 {
    let n = l.len();
    let mut v = 0.0;
    if i >= w {
        v += m[i][0] * l[i - w];
    }
    if i + 1 < n {
        v += m[i][1] * l[i + 1];
    }
    if i + w < n {
        v += m[i][2] * l[i + w];
    }
    if i >= 1 {
        v += m[i][3] * l[i - 1];
    }
    v
}

#[inline(always)]
fn fwd_row(m: &[[f64; 4]], top: &[f64], cur: &mut [f64], bot: &[f64], w: usize, lo: f64, hi: f64) {
    let m0 = m[0];
    let mut left = (m0[0] * top[0] + m0[1] * cur[1] + m0[2] * bot[0]).clamp(lo, hi);
    cur[0] = left;
    for x in 1..(w - 1) {
        let mx = m[x];
        let v = ((mx[0] * top[x] + mx[1] * cur[x + 1]) + mx[2] * bot[x]) + mx[3] * left;
        left = v.clamp(lo, hi);
        cur[x] = left;
    }
    let ml = m[w - 1];
    cur[w - 1] = ((ml[0] * top[w - 1] + ml[2] * bot[w - 1]) + ml[3] * left).clamp(lo, hi);
}

#[inline(always)]
fn bwd_row(m: &[[f64; 4]], top: &[f64], cur: &mut [f64], bot: &[f64], w: usize, lo: f64, hi: f64) {
    let ml = m[w - 1];
    let mut right =
        ((ml[0] * top[w - 1] + ml[2] * bot[w - 1]) + ml[3] * cur[w - 2]).clamp(lo, hi);
    cur[w - 1] = right;
    for x in (1..(w - 1)).rev() {
        let mx = m[x];
        let v = ((mx[0] * top[x] + mx[1] * right) + mx[2] * bot[x]) + mx[3] * cur[x - 1];
        right = v.clamp(lo, hi);
        cur[x] = right;
    }
    let m0 = m[0];
    cur[0] = ((m0[0] * top[0] + m0[1] * right) + m0[2] * bot[0]).clamp(lo, hi);
}

/// Forward wavefront over 4 consecutive interior rows (`y0..y0+4`), bit-identical to `fwd_row`
/// run row-by-row, exposing 4 independent dependency chains (`w >= 5`).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn forward_block4(
    m: &[[f64; 4]],
    top: &[f64],
    r0: &mut [f64],
    r1: &mut [f64],
    r2: &mut [f64],
    r3: &mut [f64],
    bot: &[f64],
    w: usize,
    y0: usize,
    lo: f64,
    hi: f64,
) {
    let m0 = &m[y0 * w..(y0 + 1) * w];
    let m1 = &m[(y0 + 1) * w..(y0 + 2) * w];
    let m2 = &m[(y0 + 2) * w..(y0 + 3) * w];
    let m3 = &m[(y0 + 3) * w..(y0 + 4) * w];
    let (top, bot) = (&top[..w], &bot[..w]);
    let (r0, r1, r2, r3) = (&mut r0[..w], &mut r1[..w], &mut r2[..w], &mut r3[..w]);

    let mid = |mc: [f64; 4], t: f64, r: f64, b: f64, left: f64| -> f64 {
        (((mc[0] * t + mc[1] * r) + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };
    let left_edge = |mc: [f64; 4], t: f64, r: f64, b: f64| -> f64 {
        (mc[0] * t + mc[1] * r + mc[2] * b).clamp(lo, hi)
    };
    let right_edge = |mc: [f64; 4], t: f64, b: f64, left: f64| -> f64 {
        ((mc[0] * t + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };

    // Ramp-up: diagonal cols (0), (1,0), (2,1,0), (3,2,1,0).
    let mut l0 = left_edge(m0[0], top[0], r0[1], r1[0]);
    r0[0] = l0;

    l0 = mid(m0[1], top[1], r0[2], r1[1], l0);
    r0[1] = l0;
    let mut l1 = left_edge(m1[0], r0[0], r1[1], r2[0]);
    r1[0] = l1;

    l0 = mid(m0[2], top[2], r0[3], r1[2], l0);
    r0[2] = l0;
    l1 = mid(m1[1], r0[1], r1[2], r2[1], l1);
    r1[1] = l1;
    let mut l2 = left_edge(m2[0], r1[0], r2[1], r3[0]);
    r2[0] = l2;

    l0 = mid(m0[3], top[3], r0[4], r1[3], l0);
    r0[3] = l0;
    l1 = mid(m1[2], r0[2], r1[3], r2[2], l1);
    r1[2] = l1;
    l2 = mid(m2[1], r1[1], r2[2], r3[1], l2);
    r2[1] = l2;
    let mut l3 = left_edge(m3[0], r2[0], r3[1], bot[0]);
    r3[0] = l3;

    // Lockstep diagonal interior columns: 4 independent cells per step.
    for x in 4..(w - 1) {
        let nl0 = mid(m0[x], top[x], r0[x + 1], r1[x], l0);
        let nl1 = mid(m1[x - 1], r0[x - 1], r1[x], r2[x - 1], l1);
        let nl2 = mid(m2[x - 2], r1[x - 2], r2[x - 1], r3[x - 2], l2);
        let nl3 = mid(m3[x - 3], r2[x - 3], r3[x - 2], bot[x - 3], l3);
        l0 = nl0;
        l1 = nl1;
        l2 = nl2;
        l3 = nl3;
        r0[x] = nl0;
        r1[x - 1] = nl1;
        r2[x - 2] = nl2;
        r3[x - 3] = nl3;
    }

    // Ramp-down to the right edge.
    r0[w - 1] = right_edge(m0[w - 1], top[w - 1], r1[w - 1], l0);
    l1 = mid(m1[w - 2], r0[w - 2], r1[w - 1], r2[w - 2], l1);
    r1[w - 2] = l1;
    l2 = mid(m2[w - 3], r1[w - 3], r2[w - 2], r3[w - 3], l2);
    r2[w - 3] = l2;
    l3 = mid(m3[w - 4], r2[w - 4], r3[w - 3], bot[w - 4], l3);
    r3[w - 4] = l3;

    r1[w - 1] = right_edge(m1[w - 1], r0[w - 1], r2[w - 1], l1);
    l2 = mid(m2[w - 2], r1[w - 2], r2[w - 1], r3[w - 2], l2);
    r2[w - 2] = l2;
    l3 = mid(m3[w - 3], r2[w - 3], r3[w - 2], bot[w - 3], l3);
    r3[w - 3] = l3;

    r2[w - 1] = right_edge(m2[w - 1], r1[w - 1], r3[w - 1], l2);
    l3 = mid(m3[w - 2], r2[w - 2], r3[w - 1], bot[w - 2], l3);
    r3[w - 2] = l3;

    r3[w - 1] = right_edge(m3[w - 1], r2[w - 1], bot[w - 1], l3);
}

/// Backward wavefront over 4 consecutive interior rows (`y0+3` down to `y0`), bit-identical to
/// `bwd_row` run row-by-row (`w >= 5`).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn backward_block4(
    m: &[[f64; 4]],
    top: &[f64],
    r0: &mut [f64],
    r1: &mut [f64],
    r2: &mut [f64],
    r3: &mut [f64],
    bot: &[f64],
    w: usize,
    y0: usize,
    lo: f64,
    hi: f64,
) {
    let m0 = &m[y0 * w..(y0 + 1) * w];
    let m1 = &m[(y0 + 1) * w..(y0 + 2) * w];
    let m2 = &m[(y0 + 2) * w..(y0 + 3) * w];
    let m3 = &m[(y0 + 3) * w..(y0 + 4) * w];
    let (top, bot) = (&top[..w], &bot[..w]);
    let (r0, r1, r2, r3) = (&mut r0[..w], &mut r1[..w], &mut r2[..w], &mut r3[..w]);

    let mid = |mc: [f64; 4], t: f64, r: f64, b: f64, left: f64| -> f64 {
        (((mc[0] * t + mc[1] * r) + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };
    let right_edge = |mc: [f64; 4], t: f64, b: f64, left: f64| -> f64 {
        ((mc[0] * t + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };
    let left_edge = |mc: [f64; 4], t: f64, r: f64, b: f64| -> f64 {
        ((mc[0] * t + mc[1] * r) + mc[2] * b).clamp(lo, hi)
    };

    // Ramp-up from the right edge: (r3, w-1) down to (r0, w-1).
    let mut rgt3 = right_edge(m3[w - 1], r2[w - 1], bot[w - 1], r3[w - 2]);
    r3[w - 1] = rgt3;

    rgt3 = mid(m3[w - 2], r2[w - 2], rgt3, bot[w - 2], r3[w - 3]);
    r3[w - 2] = rgt3;
    let mut rgt2 = right_edge(m2[w - 1], r1[w - 1], r3[w - 1], r2[w - 2]);
    r2[w - 1] = rgt2;

    rgt3 = mid(m3[w - 3], r2[w - 3], rgt3, bot[w - 3], r3[w - 4]);
    r3[w - 3] = rgt3;
    rgt2 = mid(m2[w - 2], r1[w - 2], rgt2, r3[w - 2], r2[w - 3]);
    r2[w - 2] = rgt2;
    let mut rgt1 = right_edge(m1[w - 1], r0[w - 1], r2[w - 1], r1[w - 2]);
    r1[w - 1] = rgt1;

    rgt3 = mid(m3[w - 4], r2[w - 4], rgt3, bot[w - 4], r3[w - 5]);
    r3[w - 4] = rgt3;
    rgt2 = mid(m2[w - 3], r1[w - 3], rgt2, r3[w - 3], r2[w - 4]);
    r2[w - 3] = rgt2;
    rgt1 = mid(m1[w - 2], r0[w - 2], rgt1, r2[w - 2], r1[w - 3]);
    r1[w - 2] = rgt1;
    let mut rgt0 = right_edge(m0[w - 1], top[w - 1], r1[w - 1], r0[w - 2]);
    r0[w - 1] = rgt0;

    // Lockstep diagonal interior columns in reverse.
    for x in (1..(w - 4)).rev() {
        let nr3 = mid(m3[x], r2[x], rgt3, bot[x], r3[x - 1]);
        let nr2 = mid(m2[x + 1], r1[x + 1], rgt2, r3[x + 1], r2[x]);
        let nr1 = mid(m1[x + 2], r0[x + 2], rgt1, r2[x + 2], r1[x + 1]);
        let nr0 = mid(m0[x + 3], top[x + 3], rgt0, r1[x + 3], r0[x + 2]);
        rgt3 = nr3;
        rgt2 = nr2;
        rgt1 = nr1;
        rgt0 = nr0;
        r3[x] = nr3;
        r2[x + 1] = nr2;
        r1[x + 2] = nr1;
        r0[x + 3] = nr0;
    }

    // Ramp-down to column 0.
    r3[0] = left_edge(m3[0], r2[0], rgt3, bot[0]);
    rgt2 = mid(m2[1], r1[1], rgt2, r3[1], r2[0]);
    r2[1] = rgt2;
    rgt1 = mid(m1[2], r0[2], rgt1, r2[2], r1[1]);
    r1[2] = rgt1;
    rgt0 = mid(m0[3], top[3], rgt0, r1[3], r0[2]);
    r0[3] = rgt0;

    r2[0] = left_edge(m2[0], r1[0], rgt2, r3[0]);
    rgt1 = mid(m1[1], r0[1], rgt1, r2[1], r1[0]);
    r1[1] = rgt1;
    rgt0 = mid(m0[2], top[2], rgt0, r1[2], r0[1]);
    r0[2] = rgt0;

    r1[0] = left_edge(m1[0], r0[0], rgt1, r2[0]);
    rgt0 = mid(m0[1], top[1], rgt0, r1[1], r0[0]);
    r0[1] = rgt0;

    r0[0] = left_edge(m0[0], top[0], rgt0, r1[0]);
}

#[cfg(all(feature = "std-core", target_arch = "x86_64"))]
/// Pre-transposes 4-row diagonal matrix blocks for `forward_block4_avx2` and
/// `backward_block4_avx2` once per solve, removing 12 shuffle/permute ops per column from the
/// 80-iteration Gauss-Seidel inner loop.
fn pack_diag_blocks_x86(
    m: &[[f64; 4]],
    w: usize,
    h: usize,
    fwd: &mut Vec<[[f64; 4]; 4]>,
    bwd: &mut Vec<[[f64; 4]; 4]>,
) {
    fwd.clear();
    bwd.clear();
    if w < 5 || h < 6 || m.len() != w * h {
        return;
    }
    let diag_w = w - 5;
    if diag_w == 0 {
        return;
    }
    let transpose4 = |a: [f64; 4], b: [f64; 4], c: [f64; 4], d: [f64; 4]| -> [[f64; 4]; 4] {
        [
            [a[0], b[0], c[0], d[0]],
            [a[1], b[1], c[1], d[1]],
            [a[2], b[2], c[2], d[2]],
            [a[3], b[3], c[3], d[3]],
        ]
    };

    let n_blocks = (h - 2) / 4;
    fwd.reserve(n_blocks * diag_w);
    bwd.reserve(n_blocks * diag_w);

    let mut y = 1;
    while y + 3 < h - 1 {
        let m0 = &m[y * w..(y + 1) * w];
        let m1 = &m[(y + 1) * w..(y + 2) * w];
        let m2 = &m[(y + 2) * w..(y + 3) * w];
        let m3 = &m[(y + 3) * w..(y + 4) * w];
        for x in 4..(w - 1) {
            fwd.push(transpose4(m0[x], m1[x - 1], m2[x - 2], m3[x - 3]));
        }
        y += 4;
    }

    let mut yb = h - 1;
    while yb >= 5 {
        let y0 = yb - 4;
        let m0 = &m[y0 * w..(y0 + 1) * w];
        let m1 = &m[(y0 + 1) * w..(y0 + 2) * w];
        let m2 = &m[(y0 + 2) * w..(y0 + 3) * w];
        let m3 = &m[(y0 + 3) * w..(y0 + 4) * w];
        for x in (1..(w - 4)).rev() {
            bwd.push(transpose4(m3[x], m2[x + 1], m1[x + 2], m0[x + 3]));
        }
        yb -= 4;
    }
}

#[cfg(all(feature = "std-core", target_arch = "x86_64"))]
/// AVX2 4-row forward wavefront (`w >= 5`), bit-identical to [`forward_block4`].
///
/// # Safety
/// Caller must ensure `w >= 5`, slices each have length `>= w`, `m.len() >= (y0 + 4) * w`,
/// `packed.len() == w - 5`, and AVX2 is supported on the current CPU.
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn forward_block4_avx2(
    m: &[[f64; 4]],
    packed: &[[[f64; 4]; 4]],
    top: &[f64],
    r0: &mut [f64],
    r1: &mut [f64],
    r2: &mut [f64],
    r3: &mut [f64],
    bot: &[f64],
    w: usize,
    y0: usize,
    lo: f64,
    hi: f64,
) {
    use core::arch::x86_64::*;

    let m0 = &m[y0 * w..(y0 + 1) * w];
    let m1 = &m[(y0 + 1) * w..(y0 + 2) * w];
    let m2 = &m[(y0 + 2) * w..(y0 + 3) * w];
    let m3 = &m[(y0 + 3) * w..(y0 + 4) * w];
    let (top, bot) = (&top[..w], &bot[..w]);
    let (r0, r1, r2, r3) = (&mut r0[..w], &mut r1[..w], &mut r2[..w], &mut r3[..w]);

    let mid = |mc: [f64; 4], t: f64, r: f64, b: f64, left: f64| -> f64 {
        (((mc[0] * t + mc[1] * r) + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };
    let left_edge = |mc: [f64; 4], t: f64, r: f64, b: f64| -> f64 {
        (mc[0] * t + mc[1] * r + mc[2] * b).clamp(lo, hi)
    };
    let right_edge = |mc: [f64; 4], t: f64, b: f64, left: f64| -> f64 {
        ((mc[0] * t + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };

    // Ramp-up: diagonal cols (0), (1,0), (2,1,0), (3,2,1,0).
    let mut l0 = left_edge(m0[0], top[0], r0[1], r1[0]);
    r0[0] = l0;

    l0 = mid(m0[1], top[1], r0[2], r1[1], l0);
    r0[1] = l0;
    let mut l1 = left_edge(m1[0], r0[0], r1[1], r2[0]);
    r1[0] = l1;

    l0 = mid(m0[2], top[2], r0[3], r1[2], l0);
    r0[2] = l0;
    l1 = mid(m1[1], r0[1], r1[2], r2[1], l1);
    r1[1] = l1;
    let mut l2 = left_edge(m2[0], r1[0], r2[1], r3[0]);
    r2[0] = l2;

    l0 = mid(m0[3], top[3], r0[4], r1[3], l0);
    r0[3] = l0;
    l1 = mid(m1[2], r0[2], r1[3], r2[2], l1);
    r1[2] = l1;
    l2 = mid(m2[1], r1[1], r2[2], r3[1], l2);
    r2[1] = l2;
    let l3 = left_edge(m3[0], r2[0], r3[1], bot[0]);
    r3[0] = l3;

    let lo_v = _mm256_set1_pd(lo);
    let hi_v = _mm256_set1_pd(hi);
    let mut l_vec = _mm256_setr_pd(l0, l1, l2, l3);

    for (x, p) in (4..(w - 1)).zip(packed.iter()) {
        // SAFETY: `4 <= x < w - 1`, so `x`, `x - 1`, `x - 2`, `x - 3`, `x + 1` are all `< w`,
        // and `p` points to four contiguous `[f64; 4]` vectors.
        unsafe {
            let ptr = p.as_ptr().cast::<f64>();
            let mt = _mm256_loadu_pd(ptr);
            let mr = _mm256_loadu_pd(ptr.add(4));
            let mb = _mm256_loadu_pd(ptr.add(8));
            let ml = _mm256_loadu_pd(ptr.add(12));

            let top_b = _mm256_broadcast_sd(top.get_unchecked(x));
            let t_vec = _mm256_blend_pd::<0x1>(_mm256_permute4x64_pd::<0x90>(l_vec), top_b);

            let r_vec = _mm256_setr_pd(
                *r0.get_unchecked(x + 1),
                *r1.get_unchecked(x),
                *r2.get_unchecked(x - 1),
                *r3.get_unchecked(x - 2),
            );
            let bot_b = _mm256_broadcast_sd(bot.get_unchecked(x - 3));
            let b_vec = _mm256_blend_pd::<0x8>(_mm256_permute4x64_pd::<0xF9>(r_vec), bot_b);

            let s0 = _mm256_add_pd(_mm256_mul_pd(mt, t_vec), _mm256_mul_pd(mr, r_vec));
            let s1 = _mm256_add_pd(s0, _mm256_mul_pd(mb, b_vec));
            let v = _mm256_add_pd(s1, _mm256_mul_pd(ml, l_vec));
            l_vec = _mm256_min_pd(_mm256_max_pd(v, lo_v), hi_v);

            let lo128 = _mm256_castpd256_pd128(l_vec);
            let hi128 = _mm256_extractf128_pd::<1>(l_vec);
            _mm_store_sd(r0.as_mut_ptr().add(x), lo128);
            _mm_storeh_pd(r1.as_mut_ptr().add(x - 1), lo128);
            _mm_store_sd(r2.as_mut_ptr().add(x - 2), hi128);
            _mm_storeh_pd(r3.as_mut_ptr().add(x - 3), hi128);
        }
    }

    let mut lanes = [0.0f64; 4];
    // SAFETY: `lanes` is 32 bytes on the stack.
    unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), l_vec) };
    let [l0, mut l1, mut l2, mut l3] = lanes;

    // Ramp-down to the right edge.
    r0[w - 1] = right_edge(m0[w - 1], top[w - 1], r1[w - 1], l0);
    l1 = mid(m1[w - 2], r0[w - 2], r1[w - 1], r2[w - 2], l1);
    r1[w - 2] = l1;
    l2 = mid(m2[w - 3], r1[w - 3], r2[w - 2], r3[w - 3], l2);
    r2[w - 3] = l2;
    l3 = mid(m3[w - 4], r2[w - 4], r3[w - 3], bot[w - 4], l3);
    r3[w - 4] = l3;

    r1[w - 1] = right_edge(m1[w - 1], r0[w - 1], r2[w - 1], l1);
    l2 = mid(m2[w - 2], r1[w - 2], r2[w - 1], r3[w - 2], l2);
    r2[w - 2] = l2;
    l3 = mid(m3[w - 3], r2[w - 3], r3[w - 2], bot[w - 3], l3);
    r3[w - 3] = l3;

    r2[w - 1] = right_edge(m2[w - 1], r1[w - 1], r3[w - 1], l2);
    l3 = mid(m3[w - 2], r2[w - 2], r3[w - 1], bot[w - 2], l3);
    r3[w - 2] = l3;

    r3[w - 1] = right_edge(m3[w - 1], r2[w - 1], bot[w - 1], l3);
}

#[cfg(all(feature = "std-core", target_arch = "x86_64"))]
/// AVX2 4-row backward wavefront (`w >= 5`), bit-identical to [`backward_block4`].
///
/// # Safety
/// Caller must ensure `w >= 5`, slices each have length `>= w`, `m.len() >= (y0 + 4) * w`,
/// `packed.len() == w - 5`, and AVX2 is supported on the current CPU.
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn backward_block4_avx2(
    m: &[[f64; 4]],
    packed: &[[[f64; 4]; 4]],
    top: &[f64],
    r0: &mut [f64],
    r1: &mut [f64],
    r2: &mut [f64],
    r3: &mut [f64],
    bot: &[f64],
    w: usize,
    y0: usize,
    lo: f64,
    hi: f64,
) {
    use core::arch::x86_64::*;

    let m0 = &m[y0 * w..(y0 + 1) * w];
    let m1 = &m[(y0 + 1) * w..(y0 + 2) * w];
    let m2 = &m[(y0 + 2) * w..(y0 + 3) * w];
    let m3 = &m[(y0 + 3) * w..(y0 + 4) * w];
    let (top, bot) = (&top[..w], &bot[..w]);
    let (r0, r1, r2, r3) = (&mut r0[..w], &mut r1[..w], &mut r2[..w], &mut r3[..w]);

    let mid = |mc: [f64; 4], t: f64, r: f64, b: f64, left: f64| -> f64 {
        (((mc[0] * t + mc[1] * r) + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };
    let right_edge = |mc: [f64; 4], t: f64, b: f64, left: f64| -> f64 {
        ((mc[0] * t + mc[2] * b) + mc[3] * left).clamp(lo, hi)
    };
    let left_edge = |mc: [f64; 4], t: f64, r: f64, b: f64| -> f64 {
        ((mc[0] * t + mc[1] * r) + mc[2] * b).clamp(lo, hi)
    };

    // Ramp-up from the right edge: (r3, w-1) down to (r0, w-1).
    let mut rgt3 = right_edge(m3[w - 1], r2[w - 1], bot[w - 1], r3[w - 2]);
    r3[w - 1] = rgt3;

    rgt3 = mid(m3[w - 2], r2[w - 2], rgt3, bot[w - 2], r3[w - 3]);
    r3[w - 2] = rgt3;
    let mut rgt2 = right_edge(m2[w - 1], r1[w - 1], r3[w - 1], r2[w - 2]);
    r2[w - 1] = rgt2;

    rgt3 = mid(m3[w - 3], r2[w - 3], rgt3, bot[w - 3], r3[w - 4]);
    r3[w - 3] = rgt3;
    rgt2 = mid(m2[w - 2], r1[w - 2], rgt2, r3[w - 2], r2[w - 3]);
    r2[w - 2] = rgt2;
    let mut rgt1 = right_edge(m1[w - 1], r0[w - 1], r2[w - 1], r1[w - 2]);
    r1[w - 1] = rgt1;

    rgt3 = mid(m3[w - 4], r2[w - 4], rgt3, bot[w - 4], r3[w - 5]);
    r3[w - 4] = rgt3;
    rgt2 = mid(m2[w - 3], r1[w - 3], rgt2, r3[w - 3], r2[w - 4]);
    r2[w - 3] = rgt2;
    rgt1 = mid(m1[w - 2], r0[w - 2], rgt1, r2[w - 2], r1[w - 3]);
    r1[w - 2] = rgt1;
    let rgt0 = right_edge(m0[w - 1], top[w - 1], r1[w - 1], r0[w - 2]);
    r0[w - 1] = rgt0;

    let lo_v = _mm256_set1_pd(lo);
    let hi_v = _mm256_set1_pd(hi);
    let mut rgt_vec = _mm256_setr_pd(rgt3, rgt2, rgt1, rgt0);

    for (x, p) in (1..(w - 4)).rev().zip(packed.iter()) {
        // SAFETY: `1 <= x < w - 4`, so `x - 1` .. `x + 3` are all within `0..w`, and `p` points
        // to four contiguous `[f64; 4]` vectors.
        unsafe {
            let ptr = p.as_ptr().cast::<f64>();
            let mt = _mm256_loadu_pd(ptr);
            let mr = _mm256_loadu_pd(ptr.add(4));
            let mb = _mm256_loadu_pd(ptr.add(8));
            let ml = _mm256_loadu_pd(ptr.add(12));

            let bot_b = _mm256_broadcast_sd(bot.get_unchecked(x));
            let b_vec = _mm256_blend_pd::<0x1>(_mm256_permute4x64_pd::<0x90>(rgt_vec), bot_b);

            let l_in_vec = _mm256_setr_pd(
                *r3.get_unchecked(x - 1),
                *r2.get_unchecked(x),
                *r1.get_unchecked(x + 1),
                *r0.get_unchecked(x + 2),
            );
            let top_b = _mm256_broadcast_sd(top.get_unchecked(x + 3));
            let t_vec = _mm256_blend_pd::<0x8>(_mm256_permute4x64_pd::<0xF9>(l_in_vec), top_b);

            let s0 = _mm256_add_pd(_mm256_mul_pd(mt, t_vec), _mm256_mul_pd(mr, rgt_vec));
            let s1 = _mm256_add_pd(s0, _mm256_mul_pd(mb, b_vec));
            let v = _mm256_add_pd(s1, _mm256_mul_pd(ml, l_in_vec));
            rgt_vec = _mm256_min_pd(_mm256_max_pd(v, lo_v), hi_v);

            let lo128 = _mm256_castpd256_pd128(rgt_vec);
            let hi128 = _mm256_extractf128_pd::<1>(rgt_vec);
            _mm_store_sd(r3.as_mut_ptr().add(x), lo128);
            _mm_storeh_pd(r2.as_mut_ptr().add(x + 1), lo128);
            _mm_store_sd(r1.as_mut_ptr().add(x + 2), hi128);
            _mm_storeh_pd(r0.as_mut_ptr().add(x + 3), hi128);
        }
    }

    let mut lanes = [0.0f64; 4];
    // SAFETY: `lanes` is 32 bytes on the stack.
    unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), rgt_vec) };
    let [rgt3, mut rgt2, mut rgt1, mut rgt0] = lanes;

    // Ramp-down to column 0.
    r3[0] = left_edge(m3[0], r2[0], rgt3, bot[0]);
    rgt2 = mid(m2[1], r1[1], rgt2, r3[1], r2[0]);
    r2[1] = rgt2;
    rgt1 = mid(m1[2], r0[2], rgt1, r2[2], r1[1]);
    r1[2] = rgt1;
    rgt0 = mid(m0[3], top[3], rgt0, r1[3], r0[2]);
    r0[3] = rgt0;

    r2[0] = left_edge(m2[0], r1[0], rgt2, r3[0]);
    rgt1 = mid(m1[1], r0[1], rgt1, r2[1], r1[0]);
    r1[1] = rgt1;
    rgt0 = mid(m0[2], top[2], rgt0, r1[2], r0[1]);
    r0[2] = rgt0;

    r1[0] = left_edge(m1[0], r0[0], rgt1, r2[0]);
    rgt0 = mid(m0[1], top[1], rgt0, r1[1], r0[0]);
    r0[1] = rgt0;

    r0[0] = left_edge(m0[0], top[0], rgt0, r1[0]);
}

#[cfg(all(feature = "std-core", target_arch = "x86_64"))]
/// AVX2 SOR relaxation + max-abs-diff epilogue, bit-identical to the scalar loop.
///
/// # Safety
/// Caller must ensure `l.len() == old.len()` and AVX2 is supported on the current CPU.
#[target_feature(enable = "avx2")]
unsafe fn relax_diff_avx2(l: &mut [f64], old: &[f64], omega: f64) -> f64 {
    use core::arch::x86_64::*;

    let n = l.len();
    let n4 = n / 4;
    let omega_v = _mm256_set1_pd(omega);
    let abs_mask = _mm256_set1_pd(f64::from_bits(0x7FFF_FFFF_FFFF_FFFF));
    let mut best_v = _mm256_setzero_pd();
    let lp = l.as_mut_ptr();
    let op = old.as_ptr();
    for i in 0..n4 {
        // SAFETY: `i < n / 4` keeps 4 `f64`s in bounds of both `l` and `old`.
        unsafe {
            let v = _mm256_loadu_pd(lp.add(i * 4));
            let o = _mm256_loadu_pd(op.add(i * 4));
            let nv = _mm256_add_pd(o, _mm256_mul_pd(_mm256_sub_pd(v, o), omega_v));
            _mm256_storeu_pd(lp.add(i * 4), nv);
            let diff = _mm256_and_pd(_mm256_sub_pd(nv, o), abs_mask);
            best_v = _mm256_max_pd(best_v, diff);
        }
    }
    let mut lanes = [0.0f64; 4];
    // SAFETY: `lanes` is 32 bytes on the stack.
    unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), best_v) };
    let mut best_abs = lanes[0].max(lanes[1]).max(lanes[2]).max(lanes[3]);
    for (v, &o) in l[n4 * 4..].iter_mut().zip(&old[n4 * 4..]) {
        let nv = o + (*v - o) * omega;
        *v = nv;
        best_abs = best_abs.max((nv - o).abs());
    }
    best_abs
}

/// A forward and a backward Gauss-Seidel sweep with over-relaxation; returns the largest
/// absolute change.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn sweep<const AVX2: bool>(
    m: &[[f64; 4]],
    fwd_blocks: &[[[f64; 4]; 4]],
    bwd_blocks: &[[[f64; 4]; 4]],
    omega: f64,
    l: &mut [f64],
    old: &mut [f64],
    w: usize,
    bound: f64,
) -> f64 {
    let _ = (fwd_blocks, bwd_blocks);
    let (lo, hi) = (1.0 - bound, 1.0 + bound);
    old.copy_from_slice(l);
    let n = l.len();
    if w >= 2 && n >= 2 * w && n.is_multiple_of(w) && m.len() == n {
        let h = n / w;
        // Forward pass: top row, disjoint interior rows, bottom row.
        for i in 0..w {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
        let mut y = 1;
        #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
        let mut fb = 0usize;
        if w >= 5 {
            let diag_w = w - 5;
            while y + 3 < h - 1 {
                let (_, rest) = l.split_at_mut((y - 1) * w);
                let (top, rest) = rest.split_at_mut(w);
                let (r0, rest) = rest.split_at_mut(w);
                let (r1, rest) = rest.split_at_mut(w);
                let (r2, rest) = rest.split_at_mut(w);
                let (r3, bot) = rest.split_at_mut(w);
                #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
                if AVX2 && diag_w > 0 {
                    // SAFETY: `AVX2` is only true when invoked from `iterate_avx2` after
                    // checking `is_x86_feature_detected!("avx2")`, `w >= 5`, and `y + 3 < h - 1`,
                    // and `pack_diag_blocks_x86` populated `fwd_blocks` with `diag_w` entries per block.
                    unsafe {
                        forward_block4_avx2(
                            m,
                            &fwd_blocks[fb..fb + diag_w],
                            top,
                            r0,
                            r1,
                            r2,
                            r3,
                            bot,
                            w,
                            y,
                            lo,
                            hi,
                        );
                    }
                    fb += diag_w;
                    y += 4;
                    continue;
                }
                let _ = diag_w;
                forward_block4(m, top, r0, r1, r2, r3, bot, w, y, lo, hi);
                y += 4;
            }
        }
        while y < h - 1 {
            let row = y * w;
            let (above_all, rest) = l.split_at_mut(row);
            let (cur, below_all) = rest.split_at_mut(w);
            fwd_row(
                &m[row..row + w],
                &above_all[row - w..row],
                cur,
                &below_all[..w],
                w,
                lo,
                hi,
            );
            y += 1;
        }
        for i in (n - w)..n {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
        // Backward pass: bottom row, disjoint interior rows in reverse, top row in reverse.
        for i in ((n - w)..n).rev() {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
        let mut yb = h - 1;
        #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
        let mut bb = 0usize;
        if w >= 5 {
            let diag_w = w - 5;
            while yb >= 5 {
                let y0 = yb - 4;
                let (_, rest) = l.split_at_mut((y0 - 1) * w);
                let (top, rest) = rest.split_at_mut(w);
                let (r0, rest) = rest.split_at_mut(w);
                let (r1, rest) = rest.split_at_mut(w);
                let (r2, rest) = rest.split_at_mut(w);
                let (r3, bot) = rest.split_at_mut(w);
                #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
                if AVX2 && diag_w > 0 {
                    // SAFETY: `AVX2` is only true when invoked from `iterate_avx2` after
                    // checking `is_x86_feature_detected!("avx2")`, `w >= 5`, and `yb >= 5`,
                    // and `pack_diag_blocks_x86` populated `bwd_blocks` with `diag_w` entries per block.
                    unsafe {
                        backward_block4_avx2(
                            m,
                            &bwd_blocks[bb..bb + diag_w],
                            top,
                            r0,
                            r1,
                            r2,
                            r3,
                            bot,
                            w,
                            y0,
                            lo,
                            hi,
                        );
                    }
                    bb += diag_w;
                    yb -= 4;
                    continue;
                }
                let _ = diag_w;
                backward_block4(m, top, r0, r1, r2, r3, bot, w, y0, lo, hi);
                yb -= 4;
            }
        }
        for yr in (1..yb).rev() {
            let row = yr * w;
            let (above_all, rest) = l.split_at_mut(row);
            let (cur, below_all) = rest.split_at_mut(w);
            bwd_row(
                &m[row..row + w],
                &above_all[row - w..row],
                cur,
                &below_all[..w],
                w,
                lo,
                hi,
            );
        }
        for i in (0..w).rev() {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
    } else {
        for i in 0..n {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
        // The original then solves from the top down: the last zone again, then all of them.
        for i in (0..n).rev() {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
    }
    #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
    if AVX2 {
        // SAFETY: `AVX2` is true only after checking `is_x86_feature_detected!("avx2")`, and
        // `old.copy_from_slice(l)` guarantees equal lengths.
        return unsafe { relax_diff_avx2(l, old, omega) };
    }
    let mut best_abs = 0.0f64;
    for (v, &o) in l.iter_mut().zip(old.iter()) {
        let nv = o + (*v - o) * omega;
        *v = nv;
        best_abs = best_abs.max((nv - o).abs());
    }
    best_abs
}

#[cfg(all(feature = "std-core", target_arch = "x86_64"))]
/// AVX2 specialization of [`iterate`] keeping the relaxation sweeps and wavefront in `ymm` ops.
///
/// # Safety
/// Caller must ensure AVX2 is supported on the current CPU.
#[target_feature(enable = "avx2")]
unsafe fn iterate_avx2(
    c: &[f64],
    lambda: &mut [f64],
    w: usize,
    sigma: f64,
    s: &Settings,
    ws: &mut Workspace,
) -> u32 {
    weights_into(&mut ws.weights, c, w, sigma);
    matrix_into(&mut ws.matrix, c, &ws.weights, w);
    let h = c.len().checked_div(w).unwrap_or(0);
    pack_diag_blocks_x86(&ws.matrix, w, h, &mut ws.fwd_blocks, &mut ws.bwd_blocks);
    ws.old.clear();
    ws.old.resize(lambda.len(), 0.0);
    for i in 0..s.n_iter {
        if sweep::<true>(
            &ws.matrix,
            &ws.fwd_blocks,
            &ws.bwd_blocks,
            s.omega,
            lambda,
            &mut ws.old,
            w,
            s.lambda_bound,
        ) < s.threshold
        {
            return i + 1;
        }
    }
    s.n_iter
}

fn iterate(
    c: &[f64],
    lambda: &mut [f64],
    w: usize,
    sigma: f64,
    s: &Settings,
    ws: &mut Workspace,
) -> u32 {
    #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was just verified.
        return unsafe { iterate_avx2(c, lambda, w, sigma, s, ws) };
    }
    weights_into(&mut ws.weights, c, w, sigma);
    matrix_into(&mut ws.matrix, c, &ws.weights, w);
    ws.old.clear();
    ws.old.resize(lambda.len(), 0.0);
    for i in 0..s.n_iter {
        if sweep::<false>(
            &ws.matrix,
            &[],
            &[],
            s.omega,
            lambda,
            &mut ws.old,
            w,
            s.lambda_bound,
        ) < s.threshold
        {
            return i + 1;
        }
    }
    s.n_iter
}

/// Runs the iterations for red and blue: `zones` are the statistics, `cal_r` / `cal_b` the
/// calibrated tables for the current temperature (folded into the statistics first, so the
/// iterations only make the extra adjustment), `lambda_r` / `lambda_b` the gains from the last
/// run, updated in place. Returns the number of iterations (red, blue).
pub(super) fn run(
    zones: &[Zone],
    grid: (u32, u32),
    cal: (&[f64], &[f64]),
    lambda: (&mut [f64], &mut [f64]),
    s: &Settings,
    ws: &mut Workspace,
) -> (u32, u32) {
    let w = grid.0 as usize;
    // The colour ratios are taken out of the workspace while the iterations run on them.
    let (mut cr, mut cb) = (Vec::new(), Vec::new());
    core::mem::swap(&mut cr, &mut ws.cr);
    core::mem::swap(&mut cb, &mut ws.cb);
    cr_cb_into(zones, s, &mut cr, &mut cb);
    for (c, t) in [(&mut cr, cal.0), (&mut cb, cal.1)] {
        for (v, k) in c.iter_mut().zip(t) {
            if *v != INSUFFICIENT {
                *v *= k;
            }
        }
    }
    let done = (
        iterate(&cr, lambda.0, w, s.sigma_cr, s, ws),
        iterate(&cb, lambda.1, w, s.sigma_cb, s, ws),
    );
    ws.cr = cr;
    ws.cb = cb;
    done
}

/// The statistics as zones for [`run`] into `out`, dividing out `applied` (r, g, b tables)
/// when the statistics were taken after lens shading; `false` (and `out` untouched) when the
/// grid is not the tables' grid.
pub(super) fn zones_of_into(
    colour: &ZoneGrid<crate::stats::ColourZone>,
    grid: (u32, u32),
    applied: Option<[&[f64]; 3]>,
    out: &mut Vec<Zone>,
) -> bool {
    if (colour.width, colour.height) != grid || !colour.is_valid() {
        return false;
    }
    out.clear();
    out.extend(colour.zones.iter().enumerate().map(|(i, z)| match applied {
        Some([r, g, b]) => (z.r / r[i], z.g / g[i], z.b / b[i], z.counted),
        None => (z.r, z.g, z.b, z.counted),
    }));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            sigma_cr: 0.01,
            sigma_cb: 0.01,
            min_count: 10.0,
            min_g: 50.0 / 65536.0,
            omega: 1.3,
            n_iter: 64,
            threshold: 1e-3,
            lambda_bound: 0.05,
        }
    }

    #[test]
    fn evens_out_a_colour_step_within_a_uniform_surface() {
        // A grey surface whose right half reads 2% redder (a shading residual): the gains
        // bring the halves together.
        let (w, h) = (8u32, 6u32);
        let zones: Vec<Zone> = (0..w * h)
            .map(|i| {
                let r = if i % w >= w / 2 { 0.204 } else { 0.2 };
                (r * 100.0, 0.2 * 100.0, 0.2 * 100.0, 100)
            })
            .collect();
        let n = (w * h) as usize;
        let ones = vec![1.0; n];
        let (mut lr, mut lb) = (vec![1.0; n], vec![1.0; n]);
        let s = Settings {
            sigma_cr: 0.05,
            ..settings()
        };
        run(
            &zones,
            (w, h),
            (&ones, &ones),
            (&mut lr, &mut lb),
            &s,
            &mut Workspace::default(),
        );
        let ratio = |i: usize| zones[i].0 / zones[i].1 * lr[i];
        let (left, right) = (ratio(2 * 8 + 1), ratio(2 * 8 + 6));
        assert!((right / left - 1.0).abs() < 0.01, "{left} {right}");
        assert!(lb.iter().all(|v| (v - 1.0).abs() < 1e-6));
    }

    /// Against the original's iterations (`computeW`, `constructM`, `gaussSeidel2Sor`,
    /// `runMatrixIterations` from the libcamera tree the device runs, compiled on the host with
    /// stand-ins for its array types): same colour ratios in, same gains out.
    #[test]
    fn matches_the_original_iterations() {
        let gz: &[u8] = include_bytes!("../../../tests/data/alsc_gs_reference.json.gz");
        let data: serde_json::Value =
            serde_json::from_reader(flate2::read::GzDecoder::new(gz)).unwrap();
        let nums = |v: &serde_json::Value| -> Vec<f64> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_f64().unwrap())
                .collect()
        };
        for case in data["cases"].as_array().unwrap() {
            let c = nums(&case["c"]);
            let want = nums(&case["lambda"]);
            let s = Settings {
                n_iter: case["n_iter"].as_u64().unwrap() as u32,
                ..settings()
            };
            let mut lambda = vec![1.0; c.len()];
            iterate(
                &c,
                &mut lambda,
                32,
                case["sigma"].as_f64().unwrap(),
                &s,
                &mut Workspace::default(),
            );
            let worst = lambda
                .iter()
                .zip(&want)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f64::max);
            assert!(worst < 1e-12, "largest difference {worst}");
        }
    }

    #[test]
    fn leaves_distinct_colours_and_empty_zones_alone() {
        let (w, h) = (4u32, 4u32);
        // Two very different colours: no weight between them, nothing to even out.
        let zones: Vec<Zone> = (0..w * h)
            .map(|i| {
                if i == 5 {
                    (0.0, 0.0, 0.0, 0)
                } else if i % w >= 2 {
                    (40.0, 20.0, 10.0, 100)
                } else {
                    (10.0, 20.0, 40.0, 100)
                }
            })
            .collect();
        let n = (w * h) as usize;
        let ones = vec![1.0; n];
        let (mut lr, mut lb) = (vec![1.0; n], vec![1.0; n]);
        run(
            &zones,
            (w, h),
            (&ones, &ones),
            (&mut lr, &mut lb),
            &settings(),
            &mut Workspace::default(),
        );
        assert!(lr.iter().chain(&lb).all(|v| (0.95..=1.05).contains(v)));
        let (mut cr, mut cb) = (Vec::new(), Vec::new());
        cr_cb_into(&zones, &settings(), &mut cr, &mut cb);
        assert_eq!(cr[5], INSUFFICIENT);
    }
}
