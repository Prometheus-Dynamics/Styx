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

/// A forward and a backward Gauss-Seidel sweep with over-relaxation; returns the largest
/// change (signed).
fn sweep(m: &[[f64; 4]], omega: f64, l: &mut [f64], old: &mut [f64], w: usize, bound: f64) -> f64 {
    let (lo, hi) = (1.0 - bound, 1.0 + bound);
    old.copy_from_slice(l);
    let n = l.len();
    if w >= 2 && n >= 2 * w && n.is_multiple_of(w) && m.len() == n {
        let h = n / w;
        // Forward pass: top row, disjoint interior rows, bottom row.
        for i in 0..w {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
        for y in 1..(h - 1) {
            let row = y * w;
            let (above_all, rest) = l.split_at_mut(row);
            let (cur, below_all) = rest.split_at_mut(w);
            let top = &above_all[row - w..row];
            let bot = &below_all[..w];
            let mr = &m[row..row + w];
            let m0 = mr[0];
            let mut left = (m0[0] * top[0] + m0[1] * cur[1] + m0[2] * bot[0]).clamp(lo, hi);
            cur[0] = left;
            for x in 1..(w - 1) {
                let mx = mr[x];
                let v = ((mx[0] * top[x] + mx[1] * cur[x + 1]) + mx[2] * bot[x]) + mx[3] * left;
                left = v.clamp(lo, hi);
                cur[x] = left;
            }
            let ml = mr[w - 1];
            cur[w - 1] = ((ml[0] * top[w - 1] + ml[2] * bot[w - 1]) + ml[3] * left).clamp(lo, hi);
        }
        for i in (n - w)..n {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
        // Backward pass: bottom row, disjoint interior rows in reverse, top row in reverse.
        for i in ((n - w)..n).rev() {
            l[i] = zone(i, m, l, w).clamp(lo, hi);
        }
        for y in (1..(h - 1)).rev() {
            let row = y * w;
            let (above_all, rest) = l.split_at_mut(row);
            let (cur, below_all) = rest.split_at_mut(w);
            let top = &above_all[row - w..row];
            let bot = &below_all[..w];
            let mr = &m[row..row + w];
            let ml = mr[w - 1];
            let mut right =
                ((ml[0] * top[w - 1] + ml[2] * bot[w - 1]) + ml[3] * cur[w - 2]).clamp(lo, hi);
            cur[w - 1] = right;
            for x in (1..(w - 1)).rev() {
                let mx = mr[x];
                let v = ((mx[0] * top[x] + mx[1] * right) + mx[2] * bot[x]) + mx[3] * cur[x - 1];
                right = v.clamp(lo, hi);
                cur[x] = right;
            }
            let m0 = mr[0];
            cur[0] = ((m0[0] * top[0] + m0[1] * right) + m0[2] * bot[0]).clamp(lo, hi);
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
    let mut max_diff = 0.0f64;
    let mut best_abs = 0.0f64;
    for (v, o) in l.iter_mut().zip(old.iter()) {
        *v = o + (*v - o) * omega;
        let d = *v - o;
        let da = d.abs();
        if da > best_abs {
            best_abs = da;
            max_diff = d;
        }
    }
    max_diff
}

fn iterate(
    c: &[f64],
    lambda: &mut [f64],
    w: usize,
    sigma: f64,
    s: &Settings,
    ws: &mut Workspace,
) -> u32 {
    weights_into(&mut ws.weights, c, w, sigma);
    matrix_into(&mut ws.matrix, c, &ws.weights, w);
    ws.old.clear();
    ws.old.resize(lambda.len(), 0.0);
    for i in 0..s.n_iter {
        if sweep(&ws.matrix, s.omega, lambda, &mut ws.old, w, s.lambda_bound).abs() < s.threshold {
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
