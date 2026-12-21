//! 3A statistics, gathered on 2x2 quads of the mosaic in the processing pass.

use alloc::{vec, vec::Vec};

use serde::{Deserialize, Serialize};
use styx_aaa::{ColourZone, Statistics, ZoneGrid};

use crate::prepare::StatsSetup;
use crate::simd::{self, scalar::WORK_MAX};
#[cfg(not(feature = "std"))]
use styx_math::Float as _;

/// One zone. Sums are of quad values in the 12-bit working range (0..=4095) after black level,
/// white balance / digital gain and lens shading; divide by [`IspStats::gains`] for values
/// before the gains. The colour sums leave out quads with a clipped channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ZoneStats {
    pub r_sum: u64,
    pub g_sum: u64,
    pub b_sum: u64,
    /// Quads in the colour sums.
    pub count: u32,
    /// Mean quad luma `(R + 2G + B) / 4` over all quads of the zone, 0..1.
    pub luma: f32,
}

impl ZoneStats {
    /// Mean R, G, B of the unclipped quads, 0..1 (`None` when every quad clipped).
    pub fn mean_rgb(&self) -> Option<[f32; 3]> {
        (self.count > 0).then(|| {
            let n = self.count as f32 * WORK_MAX as f32;
            [
                self.r_sum as f32 / n,
                self.g_sum as f32 / n,
                self.b_sum as f32 / n,
            ]
        })
    }
}

/// Histogram bins counted after the gains, moved back to before them (as the controller reads
/// them, and as the back end counts them): the quads include the white balance and digital
/// gains, so each bin moves down by the gain the quad luma `(R + 2G + B) / 4` of a quad grey after
/// them took (the harmonic mean of the gains, weighted 1, 2, 1: what the white balance makes of a
/// grey), and its counts land where they were before the gains. The bins stay evenly over the
/// same range.
pub fn histogram_before_gains<T: Copy + Into<u64>>(
    counted: &[T],
    gains: [f32; 3],
) -> impl Iterator<Item = u64> + '_ {
    let [r, g, b] = gains.map(|g| if g > 0.0 { f64::from(g) } else { 1.0 });
    let k = 4.0 / (1.0 / r + 2.0 / g + 1.0 / b);
    let bins = counted.len();
    let edge = move |j: usize| ((j as f64 * k - 0.5).ceil().max(0.0) as usize).min(bins);
    (0..bins).map(move |j| {
        let hi = if j + 1 == bins { bins } else { edge(j + 1) };
        counted[edge(j)..hi].iter().map(|&n| n.into()).sum::<u64>()
    })
}

/// Statistics of one frame.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct IspStats {
    pub zones_x: u32,
    pub zones_y: u32,
    /// Row-major, `zones_x * zones_y`.
    pub zones: Vec<ZoneStats>,
    /// Quad luma histogram (bins evenly over 0..=4095).
    pub histogram: Vec<u32>,
    /// Quads sampled.
    pub samples: u32,
    /// The R, G, B gains (white balance times digital gain) the sums include.
    pub gains: [f32; 3],
    /// Focus figure of merit per zone (row-major) when [`crate::StatsConfig::focus`] is on,
    /// else empty: the mean over the zone's quads of the green gradient energy above the
    /// noise floor, on the 0..1 scale (gains included). Larger is sharper.
    #[serde(default)]
    pub focus: Vec<f64>,
}

impl IspStats {
    /// Writes these statistics into `out` (the 3A controller's form), reusing its buffers.
    ///
    /// The controller takes pixel values on 0..1, so the 12-bit sums are divided by
    /// [`WORK_MAX`]; colour sums are also taken back to before the white balance gains, so
    /// `before_wb` holds. Lens shading is applied before the statistics, so `before_lsc` does
    /// not. The histogram's bins are moved back to before the gains as a grey's luma took them.
    pub fn write_into(&self, out: &mut Statistics) {
        let full = f64::from(WORK_MAX);
        let scale = self
            .gains
            .map(|g| if g > 0.0 { full * g as f64 } else { full });
        let colour = &mut out.colour;
        colour.width = self.zones_x;
        colour.height = self.zones_y;
        colour.zones.clear();
        colour.zones.extend(self.zones.iter().map(|z| ColourZone {
            r: z.r_sum as f64 / scale[0],
            g: z.g_sum as f64 / scale[1],
            b: z.b_sum as f64 / scale[2],
            counted: z.count,
        }));
        out.luma = None;
        out.histogram
            .set_bins(histogram_before_gains(&self.histogram, self.gains));
        if self.focus.is_empty() {
            out.focus = None;
        } else {
            let grid = out.focus.get_or_insert_with(|| ZoneGrid {
                width: 0,
                height: 0,
                zones: Vec::new(),
            });
            grid.width = self.zones_x;
            grid.height = self.zones_y;
            grid.zones.clear();
            grid.zones.extend_from_slice(&self.focus);
        }
        out.before_wb = true;
        out.before_lsc = false;
    }

    pub fn zone(&self, x: u32, y: u32) -> &ZoneStats {
        &self.zones[(y * self.zones_x + x) as usize]
    }

    /// Mean luma over the frame, 0..1.
    pub fn mean_luma(&self) -> f32 {
        let total: u64 = self.histogram.iter().map(|&c| c as u64).sum();
        if total == 0 {
            return 0.0;
        }
        let bins = self.histogram.len() as f32;
        let weighted: f64 = self
            .histogram
            .iter()
            .enumerate()
            .map(|(i, &c)| (i as f64 + 0.5) * c as f64)
            .sum();
        (weighted / total as f64) as f32 / bins
    }

    /// Grey-world white balance: gains (relative to green, on top of the gains already
    /// applied) making the mean of the unclipped quads grey. `None` without usable quads.
    pub fn grey_world_gains(&self) -> Option<[f32; 3]> {
        let (r, g, b) = self.zones.iter().fold((0u64, 0u64, 0u64), |(r, g, b), z| {
            (r + z.r_sum, g + z.g_sum, b + z.b_sum)
        });
        if r == 0 || g == 0 || b == 0 {
            return None;
        }
        Some([g as f32 / r as f32, 1.0, g as f32 / b as f32])
    }
}

/// Per-worker accumulation, merged at the end of the frame.
#[derive(Clone, Debug)]
pub(crate) struct StatsAccum {
    rgb: Vec<[u64; 3]>,
    count: Vec<u32>,
    luma: Vec<u64>,
    quads: Vec<u32>,
    /// Four interleaved histograms (quad `i` counts in copy `i % 4`), so runs of one bin do not
    /// serialise on a single counter; summed at the end.
    pub histogram: Vec<u32>,
    bins: usize,
    samples: u32,
    /// The bins of the row being added.
    bin_row: Vec<u16>,
    /// Focus: gradient energy per zone, and the previous sampled quad row's green.
    focus: Vec<u64>,
    prev_green: Vec<u16>,
    prev_row: Option<usize>,
}

impl StatsAccum {
    pub fn new(setup: &StatsSetup) -> Self {
        let zones = (setup.config.zones_x * setup.config.zones_y) as usize;
        Self {
            rgb: vec![[0; 3]; zones],
            count: vec![0; zones],
            luma: vec![0; zones],
            quads: vec![0; zones],
            histogram: vec![0; 4 * setup.config.histogram_bins as usize],
            bins: setup.config.histogram_bins as usize,
            samples: 0,
            // Sized here, not on the first row: a thread may add none for many frames.
            bin_row: Vec::with_capacity(setup.quad_cols()),
            focus: if setup.config.focus {
                vec![0; zones]
            } else {
                Vec::new()
            },
            prev_green: Vec::with_capacity(if setup.config.focus {
                setup.quad_cols()
            } else {
                0
            }),
            prev_row: None,
        }
    }

    /// Whether this accumulator has the shape `setup` gathers into.
    pub fn fits(&self, setup: &StatsSetup) -> bool {
        let zones = (setup.config.zones_x * setup.config.zones_y) as usize;
        self.rgb.len() == zones
            && self.bins == setup.config.histogram_bins as usize
            && self.focus.is_empty() != setup.config.focus
    }

    pub fn reset(&mut self) {
        self.rgb.fill([0; 3]);
        self.count.fill(0);
        self.luma.fill(0);
        self.quads.fill(0);
        self.histogram.fill(0);
        self.samples = 0;
        self.focus.fill(0);
        self.prev_row = None;
    }

    /// Green gradient energy of quad row `qy` (horizontal, and vertical against the row
    /// above when it was the previous quad row) above the noise floor, into its zones.
    fn add_focus(&mut self, setup: &StatsSetup, qy: usize, zy: usize, green: &[u16]) {
        let t2 = {
            let t = f64::from(setup.config.focus_threshold.max(0.0));
            (t * t) as u64
        };
        let energy = |d: i32| (u64::from(d.unsigned_abs()).pow(2)).saturating_sub(t2);
        let above = self
            .prev_row
            .filter(|row| row + 1 == qy && self.prev_green.len() == green.len())
            .map(|_| self.prev_green.as_slice());
        let zx_count = setup.config.zones_x as usize;
        for zx in 0..zx_count {
            let (c0, c1) = (
                setup.col_edges[zx],
                setup.col_edges[zx + 1].min(green.len()),
            );
            let mut e = 0u64;
            for i in c0..c1 {
                if i + 1 < c1 {
                    e += energy(i32::from(green[i + 1]) - i32::from(green[i]));
                }
                if let Some(a) = above {
                    e += energy(i32::from(green[i]) - i32::from(a[i]));
                }
            }
            self.focus[zy * zx_count + zx] += e;
        }
        self.prev_row = Some(qy);
        self.prev_green.clear();
        self.prev_green.extend_from_slice(green);
    }

    /// Count `self.bin_row[..quads]` into the four interleaved histogram copies.
    fn count_bins(&mut self, quads: usize) {
        let bins = self.bins;
        let (h0, rest) = self.histogram.split_at_mut(bins);
        let (h1, rest) = rest.split_at_mut(bins);
        let (h2, h3) = rest.split_at_mut(bins);
        let (four, remainder) = self.bin_row[..quads].as_chunks::<4>();
        if bins.is_power_of_two()
            && h0.len() == bins
            && h1.len() == bins
            && h2.len() == bins
            && h3.len() == bins
        {
            let mask = bins - 1;
            for q in four {
                h0[usize::from(q[0]) & mask] += 1;
                h1[usize::from(q[1]) & mask] += 1;
                h2[usize::from(q[2]) & mask] += 1;
                h3[usize::from(q[3]) & mask] += 1;
            }
            for &b in remainder {
                h0[usize::from(b) & mask] += 1;
            }
        } else {
            for q in four {
                h0[q[0] as usize] += 1;
                h1[q[1] as usize] += 1;
                h2[q[2] as usize] += 1;
                h3[q[3] as usize] += 1;
            }
            for &b in remainder {
                h0[b as usize] += 1;
            }
        }
        self.samples += quads as u32;
    }

    /// Add quad row `qy` (R, G, B of each quad).
    pub fn add_row(&mut self, setup: &StatsSetup, qy: usize, rgb: [&[u16]; 3]) {
        let zy = qy * setup.config.zones_y as usize / setup.quad_rows;
        let zx_count = setup.config.zones_x as usize;
        let quads = rgb[0].len().min(rgb[1].len()).min(rgb[2].len());
        if self.bin_row.len() < quads {
            self.bin_row.resize(quads, 0);
        }
        let bins = self.bins as u16;
        for zx in 0..zx_count {
            let (c0, c1) = (setup.col_edges[zx], setup.col_edges[zx + 1]);
            let seg = [&rgb[0][c0..c1], &rgb[1][c0..c1], &rgb[2][c0..c1]];
            let ([rs, gs, bs, n, ls], _) = simd::zone_sums_and_bins(
                seg,
                &mut self.bin_row[c0..c1],
                bins,
                c1 - c0,
                setup.saturation,
            );
            let z = zy * zx_count + zx;
            let acc = &mut self.rgb[z];
            acc[0] += rs as u64;
            acc[1] += gs as u64;
            acc[2] += bs as u64;
            self.count[z] += n;
            self.luma[z] += ls as u64;
            self.quads[z] += (c1 - c0) as u32;
        }
        if !self.focus.is_empty() {
            self.add_focus(setup, qy, zy, rgb[1]);
        }
        self.count_bins(quads);
    }

    /// Add monochrome quad row `qy` from a single luma plane (`r_sum = g_sum = b_sum = sum`).
    pub fn add_mono_row(&mut self, setup: &StatsSetup, qy: usize, luma: &[u16]) {
        let zy = qy * setup.config.zones_y as usize / setup.quad_rows;
        let zx_count = setup.config.zones_x as usize;
        let sat = setup.saturation;
        let quads = luma.len();
        if self.bin_row.len() < quads {
            self.bin_row.resize(quads, 0);
        }
        let bins = self.bins as u16;
        for zx in 0..zx_count {
            let (c0, c1) = (setup.col_edges[zx], setup.col_edges[zx + 1]);
            let ([kept_sum, n, luma_sum], _) = simd::mono_zone_sums_and_bins(
                &luma[c0..c1],
                &mut self.bin_row[c0..c1],
                bins,
                c1 - c0,
                sat,
            );
            let z = zy * zx_count + zx;
            let acc = &mut self.rgb[z];
            let kept_sum = u64::from(kept_sum);
            acc[0] += kept_sum;
            acc[1] += kept_sum;
            acc[2] += kept_sum;
            self.count[z] += n;
            self.luma[z] += u64::from(luma_sum);
            self.quads[z] += (c1 - c0) as u32;
        }
        if !self.focus.is_empty() {
            self.add_focus(setup, qy, zy, luma);
        }
        self.count_bins(quads);
    }

    pub fn merge(&mut self, other: &Self) {
        for (a, b) in self.rgb.iter_mut().zip(&other.rgb) {
            for k in 0..3 {
                a[k] += b[k];
            }
        }
        let add = |a: &mut [u32], b: &[u32]| a.iter_mut().zip(b).for_each(|(a, b)| *a += b);
        add(&mut self.count, &other.count);
        add(&mut self.quads, &other.quads);
        add(&mut self.histogram, &other.histogram);
        self.luma
            .iter_mut()
            .zip(&other.luma)
            .for_each(|(a, b)| *a += b);
        self.focus
            .iter_mut()
            .zip(&other.focus)
            .for_each(|(a, b)| *a += b);
        self.samples += other.samples;
    }

    /// The statistics, written into `out` (its buffers reused).
    pub fn finish_into(&self, setup: &StatsSetup, gains: [f32; 3], out: &mut IspStats) {
        out.zones_x = setup.config.zones_x;
        out.zones_y = setup.config.zones_y;
        out.zones.clear();
        out.zones.extend((0..self.rgb.len()).map(|z| ZoneStats {
            r_sum: self.rgb[z][0],
            g_sum: self.rgb[z][1],
            b_sum: self.rgb[z][2],
            count: self.count[z],
            luma: if self.quads[z] == 0 {
                0.0
            } else {
                (self.luma[z] as f64 / (self.quads[z] as f64 * WORK_MAX as f64)) as f32
            },
        }));
        out.histogram.clear();
        out.histogram.extend((0..self.bins).map(|b| {
            (0..4)
                .map(|c| self.histogram[c * self.bins + b])
                .sum::<u32>()
        }));
        out.samples = self.samples;
        out.gains = gains;
        out.focus.clear();
        out.focus
            .extend(self.focus.iter().zip(&self.quads).map(|(&e, &q)| {
                let full = f64::from(WORK_MAX) * f64::from(WORK_MAX);
                if q == 0 {
                    0.0
                } else {
                    e as f64 / (f64::from(q) * full)
                }
            }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::StatsConfig;

    #[test]
    fn add_mono_row_matches_add_row_exactly() {
        let setup = StatsSetup {
            config: StatsConfig {
                zones_x: 4,
                zones_y: 3,
                histogram_bins: 64,
                row_step: 1,
                saturation: 0.95,
                focus: true,
                focus_threshold: 16.0,
            },
            col_edges: vec![0, 32, 65, 97, 130],
            quad_rows: 24,
            saturation: 3900,
        };
        let qcols = setup.quad_cols();
        let qrows = setup.quad_rows;
        let mut mono = StatsAccum::new(&setup);
        let mut rgb3 = StatsAccum::new(&setup);

        for qy in 0..qrows {
            let row: Vec<u16> = (0..qcols)
                .map(|x| (((qy * 137 + x * 251) * 19) % 4096) as u16)
                .collect();
            mono.add_mono_row(&setup, qy, &row);
            rgb3.add_row(&setup, qy, [&row, &row, &row]);
        }

        let mut want = IspStats::default();
        let mut got = IspStats::default();
        rgb3.finish_into(&setup, [1.0, 1.0, 1.0], &mut want);
        mono.finish_into(&setup, [1.0, 1.0, 1.0], &mut got);
        assert_eq!(got, want);
    }
}
