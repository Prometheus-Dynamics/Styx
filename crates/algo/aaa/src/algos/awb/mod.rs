//! AWB: automatic white balance.
//!
//! Ported from Raspberry Pi's `awb.cpp` / `awb_bayes.cpp` (BSD-2-Clause, Copyright (C)
//! 2019-2025 Raspberry Pi Ltd). The original runs the search on a thread and picks the result
//! up a frame or more later; here it runs synchronously every `frame_period` frames (every
//! frame during start-up), which keeps the algorithm deterministic. Between estimates the
//! gains move towards the estimate by `speed` per frame.
//!
//! Styx changes: start-up (an estimate every frame, applied at once) counts only frames whose
//! exposure is usable (mean luma between [`USABLE_Y`]'s bounds), so a camera that starts in
//! the dark or saturated still gets `startup_frames` good estimates before the slow filter
//! takes over (and leaves start-up after four times as many frames whatever they were). A warm
//! start ([`crate::WarmStart`]) starts from the last session's gains.
//!
//! Estimators: the Bayesian search when the tuning has a CT curve, priors and modes (steps along
//! the CT curve minimising the zones' colour error minus the prior log likelihood for the
//! current lux, then searches across the curve; feature `awb-bayes`, on with `std`); grey world
//! otherwise.

use alloc::vec::Vec;

mod search;
pub mod tuning;
mod zones;

#[cfg(all(feature = "awb-bayes", not(feature = "std-core")))]
use styx_math::Float as _;

use crate::config::CameraConfig;
use crate::error::Result;
use crate::frame::FrameMetadata;
use crate::params::Params;
use crate::pipeline::Algorithm;
use crate::pwl::{Pwl, PwlScratch};
use crate::stats::Statistics;
use crate::warm::WarmStart;

#[cfg(feature = "awb-bayes")]
use search::Search;
use search::{Estimate, SearchBuffers, Zone};
#[cfg(feature = "awb-bayes")]
use tuning::AwbMode;
use tuning::{AwbTuning, CtCurve};
use zones::Binned;

/// Colour temperature reported by grey world, which cannot estimate one.
const DEFAULT_CT: f64 = 4500.0;

/// Mean luma range of a frame whose colours count as a start-up estimate: neither lost in the
/// noise floor nor mostly clipped.
pub const USABLE_Y: (f64, f64) = (0.02, 0.7);

/// The curve's point (within `mode`'s range) nearest `(r/g, b/g)` in the search's relative
/// measure: `(r/g ÷ curve r − 1)² + (b/g ÷ curve b − 1)²`, over 256 steps in mired.
#[cfg(feature = "awb-bayes")]
fn nearest_on_curve(curve: &CtCurve, mode: &AwbMode, (x, y): (f64, f64)) -> (f64, f64, f64) {
    let (lo, hi) = curve.r.domain();
    let (lo, hi) = (mode.lo.clamp(lo, hi), mode.hi.clamp(lo, hi));
    let (m_lo, m_hi) = (1e6 / hi, 1e6 / lo);
    let mut best = (f64::INFINITY, lo, 1.0, 1.0);
    for i in 0..=256 {
        let ct = 1e6 / (m_lo + (m_hi - m_lo) * f64::from(i) / 256.0);
        let (r, b) = (curve.r.eval(ct), curve.b.eval(ct));
        let cost = (x / r - 1.0).powi(2) + (y / b - 1.0).powi(2);
        if cost < best.0 {
            best = (cost, ct, r, b);
        }
    }
    (best.1, best.2, best.3)
}

/// The AWB algorithm. See the [module documentation](self).
#[derive(Debug, Clone)]
pub struct Awb {
    tuning: AwbTuning,
    curve: Option<CtCurve>,
    bayes: bool,
    monochrome: bool,
    frame_count: u32,
    frames_seen: u32,
    unsettled_frames: u32,
    frame_phase: u32,
    /// The temperature of the best minimum of the last estimate made on a usable frame (or
    /// the warm start's): the search's hysteresis holds on to it.
    anchor: Option<f64>,
    estimate: Estimate,
    filtered: Estimate,
    /// The zones' mean (R/G, B/G) when the last estimate's scene was outside the tuning's
    /// colour range (see [`crate::AwbStatus::outside`]).
    outside: core::cell::Cell<Option<(f64, f64)>>,
    /// Buffers the estimates reuse (kept across frames).
    scratch: Scratch,
}

/// What an estimate builds, kept across estimates: no allocation per estimate once grown.
#[derive(Debug, Default, Clone)]
#[cfg_attr(not(feature = "awb-bayes"), allow(dead_code))]
struct Scratch {
    zones: Vec<Zone>,
    ratios: Vec<(f64, f64)>,
    prior: Pwl,
    pwl: PwlScratch,
    /// The grey world's sorts (R/G, B/G).
    sorts: [Vec<(f64, u32)>; 2],
    search: SearchBuffers,
    /// The zones binned for the search.
    bins: Binned,
}

impl Awb {
    /// AWB with a tuning.
    pub fn new(tuning: AwbTuning) -> Result<Self> {
        tuning.validate()?;
        let curve = tuning.curve()?;
        // Grey world without feature `awb-bayes`, whatever the tuning says.
        let bayes = cfg!(feature = "awb-bayes") && tuning.uses_bayes();
        let mut awb = Self {
            tuning,
            curve,
            bayes,
            monochrome: false,
            frame_count: 0,
            frames_seen: 0,
            unsettled_frames: 0,
            frame_phase: 0,
            anchor: None,
            estimate: (DEFAULT_CT, 1.0, 1.0),
            filtered: (DEFAULT_CT, 1.0, 1.0),
            outside: core::cell::Cell::new(None),
            scratch: Scratch::default(),
        };
        awb.reset();
        Ok(awb)
    }

    /// Uses the Bayesian search (else grey world).
    pub fn is_bayes(&self) -> bool {
        self.bayes
    }

    fn reset(&mut self) {
        self.frame_count = 0;
        self.frames_seen = 0;
        self.frame_phase = 0;
        self.anchor = None;
        self.outside.set(None);
        self.estimate = match (&self.curve, self.bayes && !self.monochrome) {
            (Some(c), true) => self.gains_for_ct(c, 4000.0),
            _ => (DEFAULT_CT, 1.0, 1.0),
        };
        self.filtered = self.estimate;
    }

    fn gains_for_ct(&self, c: &CtCurve, ct: f64) -> Estimate {
        let ct = ct.clamp(c.r.domain().0, c.r.domain().1);
        (ct, 1.0 / c.r.eval(ct), 1.0 / c.b.eval(ct))
    }

    /// Usable zones into `out`: enough pixels, enough green, biased and shading-compensated as
    /// tuned.
    fn zones(&self, stats: &Statistics, params: &Params, out: &mut Vec<Zone>) {
        let t = &self.tuning;
        let bias = match (&self.curve, self.bayes && t.bias_proportion > 0.0) {
            (Some(c), true) => Some((c.r.eval(t.bias_ct), c.b.eval(t.bias_ct))),
            _ => None,
        };
        let lsc = params.lens_shading.as_ref().filter(|l| {
            stats.before_lsc
                && (l.width, l.height) == (stats.colour.width, stats.colour.height)
                && l.r.len() == stats.colour.len()
        });
        out.clear();
        for (i, z) in stats.colour.zones.iter().enumerate() {
            if f64::from(z.counted) < t.min_pixels || z.counted == 0 {
                continue;
            }
            let (mut r, mut g, mut b) = z.mean();
            if g < t.min_g {
                continue;
            }
            if let Some((br, bb)) = bias {
                // Mix in grey pixels of the bias temperature at this zone's green level.
                let p = t.bias_proportion;
                (r, b, g) = (r + p * g * br, b + p * g * bb, g * (1.0 + p));
            }
            if let Some(l) = lsc {
                (r, g, b) = (r * l.r[i], g * l.g[i], b * l.b[i]);
            }
            out.push((r * t.sensitivity_r, g, b * t.sensitivity_b));
        }
    }

    /// One estimate from the statistics: (estimate, the temperature of its best minimum).
    /// `None` when too few zones are usable. The buffers come from `self.scratch` (taken for
    /// the call, so that the estimate can read `self`).
    fn estimate(
        &mut self,
        stats: &Statistics,
        meta: &FrameMetadata,
        params: &Params,
    ) -> Option<(Estimate, f64)> {
        let mut sc = core::mem::take(&mut self.scratch);
        let found = self.estimate_with(&mut sc, stats, meta, params);
        self.scratch = sc;
        found
    }

    #[cfg_attr(not(feature = "awb-bayes"), allow(unused_variables))]
    fn estimate_with(
        &self,
        sc: &mut Scratch,
        stats: &Statistics,
        meta: &FrameMetadata,
        params: &Params,
    ) -> Option<(Estimate, f64)> {
        self.zones(stats, params, &mut sc.zones);
        if sc.zones.len() <= self.tuning.min_regions as usize {
            return None;
        }
        match (&self.curve, self.bayes) {
            #[cfg(feature = "awb-bayes")]
            (Some(c), true) => Some(self.search(c, sc, stats, meta, params)),
            _ => {
                let [by_r, by_b] = &mut sc.sorts;
                let est = search::grey_world_into(&sc.zones, DEFAULT_CT, by_r, by_b);
                Some((est, DEFAULT_CT))
            }
        }
    }

    /// The Bayesian search along `curve` (feature `awb-bayes`).
    #[cfg(feature = "awb-bayes")]
    fn search(
        &self,
        curve: &CtCurve,
        sc: &mut Scratch,
        stats: &Statistics,
        meta: &FrameMetadata,
        params: &Params,
    ) -> (Estimate, f64) {
        let t = &self.tuning;
        sc.ratios.clear();
        sc.ratios.extend(
            sc.zones
                .iter()
                .filter(|z| z.1 > 0.0)
                .map(|z| (z.0 / z.1, z.2 / z.1)),
        );
        let lux = meta.lux.unwrap_or(params.lux);
        let scale = sc.ratios.len() as f64 / stats.colour.len().max(1) as f64;
        search::interpolate_prior_into(&t.priors, lux, &mut sc.prior, &mut sc.pwl);
        sc.prior.map_y_in_place(|_, y| y * scale);
        let mode = meta
            .controls
            .awb_mode
            .as_ref()
            .and_then(|m| t.modes.get(m))
            .unwrap_or(&t.modes[&t.default_mode]);
        sc.bins.fill(&sc.ratios);
        let s = Search {
            tuning: t,
            curve,
            zones: &sc.bins,
            prior: &sc.prior,
            anchor: self.anchor.map(|t| 1e6 / t),
        };
        let ((ct, r, b), best) = s.run(*mode, &mut sc.search);
        // Could the data choose? Zones within `delta_limit` of a grey point. With fewer than
        // `min_regions` at the point chosen and at the point the zones alone choose (the search
        // without the prior), no candidate fitted any zone, every cost was the same capped sum
        // and the prior alone chose: on a scene beyond the curve's warm end, a daylight answer
        // that turns the picture further orange (the first 3A board proof). The curve's point
        // nearest the zones' mean then goes the right way, as far as the tuning reaches, and is
        // said. Where some point fits (a tie between the data and the prior), the search's
        // answer stands.
        let enough = t.min_regions as usize;
        let within = |ratios: &[(f64, f64)], r: f64, b: f64| {
            ratios
                .iter()
                .filter(|&&(x, y)| {
                    let (dr, db) = (x / r - 1.0 - t.whitepoint_r, y / b - 1.0 - t.whitepoint_b);
                    dr * dr + db * db < t.delta_limit
                })
                .count()
        };
        let chosen = ((ct, t.sensitivity_r / r, t.sensitivity_b / b), best);
        let n = sc.ratios.len() as f64;
        let mean = |ratios: &[(f64, f64)]| {
            ratios
                .iter()
                .fold((0.0, 0.0), |(a, b), &(x, y)| (a + x / n, b + y / n))
        };
        // A temperature past the curve's measured ends (a mode's range may carry the curve on, as
        // auto's 2500 K does past the warm end's 2860 K): the data chose it, so it stands, but the
        // scene is outside the tuning's colour range all the same, and is said (3A proof 2:
        // 2435 K, `awb_outside` was `-`).
        let (first, last) = curve.r.domain();
        let past_ends = |ct: f64| ct < first || ct > last;
        if sc.ratios.is_empty() {
            self.outside.set(None);
            return chosen;
        }
        if within(&sc.ratios, r, b) >= enough {
            self.outside.set(past_ends(ct).then(|| mean(&sc.ratios)));
            return chosen;
        }
        // The scratch prior is made again for the next frame.
        sc.prior.map_y_in_place(|_, _| 0.0);
        let data = Search {
            tuning: t,
            curve,
            zones: &sc.bins,
            prior: &sc.prior,
            anchor: None,
        };
        let ((_, dr, db), _) = data.run(*mode, &mut sc.search);
        if within(&sc.ratios, dr, db) >= enough {
            self.outside.set(past_ends(ct).then(|| mean(&sc.ratios)));
            return chosen;
        }
        let mean = mean(&sc.ratios);
        let near = nearest_on_curve(curve, mode, mean);
        self.outside.set(Some(mean));
        let (ct, r, b) = near;
        ((ct, t.sensitivity_r / r, t.sensitivity_b / b), 1e6 / ct)
    }

    /// Manual gains or temperature, if the controls ask for them.
    fn manual(&self, meta: &FrameMetadata) -> Option<Estimate> {
        let c = &meta.controls;
        if let Some((r, b)) = c.colour_gains.filter(|_| !c.awb_enable) {
            let ct = match &self.curve {
                Some(cv) if self.bayes => match (&cv.r_inv, &cv.b_inv) {
                    (Some(ri), Some(bi)) => {
                        (ri.eval_clamped(1.0 / r) + bi.eval_clamped(1.0 / b)) / 2.0
                    }
                    _ => self.filtered.0,
                },
                _ => self.filtered.0,
            };
            return Some((ct, r, b));
        }
        if let (Some(ct), Some(cv), false) = (c.colour_temperature, &self.curve, c.awb_enable) {
            return Some(self.gains_for_ct(cv, ct));
        }
        None
    }
}

impl Algorithm for Awb {
    fn name(&self) -> &'static str {
        "awb"
    }

    fn prepare(&mut self, config: &CameraConfig) -> Result<()> {
        self.unsettled_frames = config.unsettled_frames;
        self.monochrome = config.monochrome;
        self.reset();
        Ok(())
    }

    fn warm_start(&mut self, warm: &WarmStart) {
        if self.monochrome || !warm.is_valid() {
            return;
        }
        let g = warm.colour_gains;
        let e = (warm.colour_temperature, g[0] / g[1], g[2] / g[1]);
        self.estimate = e;
        self.filtered = e;
        self.anchor = Some(e.0);
    }

    fn initial(&self, params: &mut Params) {
        params.colour_gains = [self.filtered.1, 1.0, self.filtered.2];
        params.colour_temperature = self.filtered.0;
    }

    fn process(&mut self, stats: &Statistics, meta: &FrameMetadata, params: &mut Params) {
        if self.monochrome {
            // Monochrome sensors have no CFA: bypass AWB estimation and lock unity gains.
            params.colour_gains = [1.0, 1.0, 1.0];
            params.colour_temperature = DEFAULT_CT;
            params.awb.auto = false;
            params.awb.mode.clear();
            params.awb.mode.push_str("mono");
            params.awb.estimate = (DEFAULT_CT, 1.0, 1.0);
            params.awb.converged = true;
            params.awb.outside = None;
            return;
        }
        let auto;
        if let Some(m) = self.manual(meta) {
            // Manual values apply at once.
            (self.estimate, self.filtered, auto) = (m, m, false);
            self.anchor = None;
        } else if !meta.controls.awb_enable {
            auto = false;
            self.estimate = self.filtered;
        } else if meta.frame < u64::from(self.unsettled_frames) {
            // Levels not settled yet (see `CameraConfig::unsettled_frames`): keep the gains.
            auto = true;
        } else {
            auto = true;
            let y = stats.mean_luma();
            let usable = (USABLE_Y.0..=USABLE_Y.1).contains(&y);
            self.frames_seen = self.frames_seen.saturating_add(1);
            if self.frame_count < self.tuning.startup_frames && usable {
                self.frame_count += 1;
            }
            let startup = self.frame_count < self.tuning.startup_frames
                && self.frames_seen < self.tuning.startup_frames.saturating_mul(4);
            self.frame_phase = self.frame_phase.saturating_add(1);
            if startup || self.frame_phase >= self.tuning.frame_period {
                if let Some((e, best)) = self.estimate(stats, meta, params) {
                    self.estimate = e;
                    // Hysteresis only from usable frames, so a dark or saturated start cannot
                    // hold on to a wrong first guess.
                    if usable {
                        self.anchor = Some(best);
                    }
                }
                self.frame_phase = 0;
            }
            let speed = if startup { 1.0 } else { self.tuning.speed };
            let mix = |a: f64, b: f64| speed * a + (1.0 - speed) * b;
            self.filtered = (
                mix(self.estimate.0, self.filtered.0),
                mix(self.estimate.1, self.filtered.1),
                mix(self.estimate.2, self.filtered.2),
            );
        }
        let (e, f) = (self.estimate, self.filtered);
        let close = |a: f64, b: f64| (a - b).abs() <= 0.01 * b.abs();
        params.colour_gains = [f.1, 1.0, f.2];
        params.colour_temperature = f.0;
        // The mode's name is copied into the status' own string (no allocation per frame).
        let mode = meta
            .controls
            .awb_mode
            .as_deref()
            .filter(|m| self.tuning.modes.contains_key(*m))
            .unwrap_or(self.tuning.default_mode.as_str());
        params.awb.auto = auto;
        params.awb.mode.clear();
        params.awb.mode.push_str(mode);
        params.awb.estimate = e;
        params.awb.converged = close(f.1, e.1) && close(f.2, e.2);
        params.awb.outside = if auto { self.outside.get() } else { None };
    }
}

#[cfg(test)]
mod tests;
