//! Parameters compiled into the fixed-point tables the row loop uses.

use alloc::{format, vec::Vec};

/// Shared handle for immutable prepared tables (`Arc` on atomic-pointer targets, `Rc` otherwise).
#[cfg(target_has_atomic = "ptr")]
pub(crate) type Shared<T> = alloc::sync::Arc<T>;
/// Shared handle for immutable prepared tables (`Arc` on atomic-pointer targets, `Rc` otherwise).
#[cfg(not(target_has_atomic = "ptr"))]
pub(crate) type Shared<T> = alloc::rc::Rc<T>;

use crate::format::{CfaPattern, RawFormat, RawPacking};
use crate::params::ToneCurve;
use crate::params::{Arithmetic, Demosaic, IspParams, LensShading, YuvMatrix};
use crate::post::PostPrep;
use crate::prepare_half::{HalfPrep, close};
use crate::simd::poly::PolyTone;
use crate::simd::scalar::WORK_MAX;
use crate::simd::{ToneLut, YuvCoeffs};
use crate::{IspError, StatsConfig};
#[cfg(not(feature = "std"))]
use styx_math::Float as _;

/// Q12 gain limit (16x).
const GAIN_MAX: f32 = 65535.0 / 4096.0;

/// Per-row gains: one row per row parity, or, with lens shading, one per parity and grid row
/// to interpolate between.
#[derive(Debug)]
pub(crate) enum GainRows {
    Flat([Vec<u16>; 2]),
    Shaded {
        /// `rows[parity][grid row]`, each `width` Q12 gains.
        rows: [Vec<Vec<u16>>; 2],
        /// Per image row: lower grid row and Q16 weight of the next.
        y_map: Vec<(u16, u32)>,
    },
}

#[derive(Debug)]
pub(crate) struct Prepared {
    pub width: usize,
    pub height: usize,
    pub pattern: CfaPattern,
    pub monochrome: bool,
    pub demosaic: Demosaic,
    /// The per-pixel stages' tables.
    pub arith: Arith,
    pub yuv: YuvCoeffs,
    pub stats: Option<StatsSetup>,
    /// White balance times digital gain, reported with the statistics.
    pub channel_gains: [f32; 3],
    /// The output picture's denoise and sharpening, when they are on ([`crate::post`]).
    pub post: Option<PostPrep>,
}

/// Tables of the arithmetic in use.
#[derive(Debug)]
pub(crate) enum Arith {
    Int(IntPrep),
    Half(HalfPrep),
}

/// [`Arithmetic::Int`]'s tables.
#[derive(Debug)]
pub(crate) struct IntPrep {
    /// Left shift putting input samples' top bit at bit 15.
    pub shift: u32,
    /// `black[row parity][column parity]`.
    pub black: [[u16; 2]; 2],
    /// Shared with the previous tables when they are still valid ([`GainSource`]).
    pub gains: Shared<GainRows>,
    /// What `gains` was built from.
    gain_src: GainSource,
    /// Luma routes read the source bytes directly: every sample is exactly 16 times its byte
    /// (see [`Paths::direct_u8`]).
    pub direct_u8: bool,
    /// The GREY luma routes apply the tone table in one pass ([`Paths::luma_lut8`]): the
    /// integer table, not the quadratics, and only with `direct_u8`.
    pub luma_lut8: bool,
    /// Q12 colour matrix.
    pub ccm: Option<[i16; 9]>,
    pub lut: Option<Shared<ToneLut>>,
    /// The table as quadratics ([`Arithmetic::ApproxTone`]), when they fit it.
    pub poly: Option<Shared<PolyTone>>,
    /// The curve `lut` came from, and whether quadratics were wanted for it.
    curve: (Option<Shared<ToneCurve>>, bool),
}

/// What [`IntPrep::gains`] was built from: the cell gains (channel gains with the black
/// levels' range loss, as bit patterns: they are folded into the Q12 values) and the lens
/// shading grid, if any.
#[derive(Clone, Debug)]
struct GainSource {
    cells: [u32; 4],
    grid: Option<Shared<LensShading>>,
}

/// Statistics geometry.
#[derive(Clone, Debug)]
pub(crate) struct StatsSetup {
    pub config: StatsConfig,
    /// Zone column boundaries in quads (`zones_x + 1` entries).
    pub col_edges: Vec<usize>,
    pub quad_rows: usize,
    pub saturation: u16,
}

impl StatsSetup {
    /// Quads across the frame.
    pub fn quad_cols(&self) -> usize {
        self.col_edges.last().copied().unwrap_or(0)
    }
}

/// `round(g 4096)` (halves away from zero), clamped to `0..=65535`. Truncation plus a
/// comparison: the same result as `f32::round`, which x86 without SSE4.1 calls `roundf` for
/// (a lens shading table rebuild took 0.27 instead of 0.03 ms on Zen 3).
#[inline]
pub fn q12(g: f32) -> u16 {
    let y = g.clamp(0.0, GAIN_MAX) * 4096.0;
    // Exact for 0 <= y < 2^24: `y - trunc(y)` is representable.
    let r = y as i32;
    (r + i32::from(y - r as f32 >= 0.5)) as u16
}

/// Sample positions of `n` output points spread over `nodes` grid nodes: index and Q16 weight.
pub fn grid_map(n: usize, nodes: usize) -> Vec<(u16, u32)> {
    let mut out = Vec::new();
    grid_map_into(&mut out, n, nodes);
    out
}

/// [`grid_map`] into `out` (its buffer reused).
pub fn grid_map_into(out: &mut Vec<(u16, u32)>, n: usize, nodes: usize) {
    out.clear();
    out.extend((0..n).map(|i| {
        if nodes < 2 || n < 2 {
            return (0, 0);
        }
        // `floor` and `round` (halves away from zero) of non-negative values by
        // truncation: x86 without SSE4.1 calls libm for them.
        let pos = i as f64 * (nodes - 1) as f64 / (n - 1) as f64;
        let idx = (pos as usize).min(nodes - 2);
        let y = (pos - idx as f64) * 65536.0;
        let frac = y as u32 + u32::from(y - f64::from(y as u32) >= 0.5);
        (idx as u16, frac.min(65536))
    }));
}

/// Tables of parameters gone by ([`Spare::keep`]), written in place by the next
/// [`Prepared::build`], and its working buffers: parameters changing every frame (white
/// balance, lens shading, tone) rebuild their tables without allocating.
#[derive(Debug, Default)]
pub(crate) struct Spare {
    gains: Spares<GainRows>,
    grid: Spares<LensShading>,
    lut: Spares<ToneLut>,
    poly: Spares<PolyTone>,
    curve: Spares<ToneCurve>,
    col_edges: Vec<usize>,
    pub half_lsc: Spares<crate::prepare_half::HalfLsc>,
    pub half_curve: Option<ToneCurve>,
    pub scratch: Scratch,
}

/// Working rows of the table builders.
#[derive(Debug, Default)]
pub(crate) struct Scratch {
    pub x_map: Vec<(u16, u32)>,
    /// Per column parity: each column's weight of its second grid node, and runs of columns
    /// between the same two nodes (`k0, k1, node, next node`).
    ts: [Vec<f32>; 2],
    runs: [Vec<(usize, usize, usize, usize)>; 2],
    pub rows: [Vec<f32>; 3],
    half: [Vec<u16>; 2],
    pub lanes: Vec<(usize, usize, f32)>,
    weight: Vec<f64>,
}

/// Up to two tables held by nothing else: a table that comes and goes (a tone fit that fails
/// on some curves) needs a second one while the current parameters have none.
#[derive(Debug)]
pub(crate) struct Spares<T>([Option<Shared<T>>; 2]);

impl<T> Default for Spares<T> {
    fn default() -> Self {
        Self([None, None])
    }
}

impl<T> Spares<T> {
    fn take(&mut self) -> Option<Shared<T>> {
        self.0.iter_mut().find_map(Option::take)
    }

    /// Keeps `a` when nothing else holds it and there is room.
    fn put(&mut self, a: Option<Shared<T>>) {
        if let Some(mut a) = a
            && Shared::get_mut(&mut a).is_some()
            && let Some(slot) = self.0.iter_mut().find(|s| s.is_none())
        {
            *slot = Some(a);
        }
    }
}

impl Spare {
    /// Keeps the tables of `old` that nothing else holds (those shared with the current
    /// parameters stay where they are).
    pub fn keep(&mut self, old: Prepared) {
        if let Some(s) = old.stats {
            self.col_edges = s.col_edges;
        }
        match old.arith {
            Arith::Int(i) => {
                self.gains.put(Some(i.gains));
                self.grid.put(i.gain_src.grid);
                self.lut.put(i.lut);
                self.poly.put(i.poly);
                self.curve.put(i.curve.0);
            }
            Arith::Half(h) => {
                let (lsc, curve) = h.into_spare();
                self.half_lsc.put(lsc);
                if curve.is_some() {
                    self.half_curve = curve;
                }
            }
        }
    }
}

/// The spare `Shared` handle (held by nothing else: [`Spare::keep`]), else a new one of `new`,
/// and its value to write.
pub(crate) fn writable<T>(
    spare: &mut Spares<T>,
    new: impl FnOnce() -> T,
    fill: impl FnOnce(&mut T),
) -> Shared<T> {
    let mut a = spare.take().unwrap_or_else(|| Shared::new(new()));
    fill(Shared::get_mut(&mut a).expect("a spare is held by nothing else"));
    a
}

impl Prepared {
    /// Tables for `params`; lens shading tables of `previous` are kept when its grid differs
    /// from the new one by at most `lsc_tolerance` (relative) in every node.
    pub fn new(
        format: &RawFormat,
        params: &IspParams,
        previous: Option<&Prepared>,
        lsc_tolerance: f32,
    ) -> Result<Self, IspError> {
        Self::build(
            format,
            params,
            previous,
            &mut Spare::default(),
            lsc_tolerance,
        )
    }

    /// [`Self::new`] writing new tables into those of `spare`.
    pub fn build(
        format: &RawFormat,
        params: &IspParams,
        previous: Option<&Prepared>,
        spare: &mut Spare,
        lsc_tolerance: f32,
    ) -> Result<Self, IspError> {
        let (w, h) = (format.width as usize, format.height as usize);
        if w < 4 || h < 4 || w % 2 != 0 || h % 2 != 0 {
            return Err(IspError::Unsupported(format!(
                "{w}x{h}: Bayer frames need even sizes of at least 4x4"
            )));
        }
        let bits = format.packing.bit_depth();
        if !(8..=16).contains(&bits) {
            return Err(IspError::Unsupported(format!("{bits}-bit samples")));
        }
        let full = ((1u32 << bits) - 1) as f32;
        let black_cells = params.black_level.map_or([0; 4], |b| b.cells());
        if black_cells.iter().any(|&b| b as f32 >= full) {
            return Err(IspError::InvalidParams(
                "black level at or above full scale".into(),
            ));
        }
        let wb = params.white_balance.map_or([1.0; 3], |wb| wb.gains());
        let digital = params.digital_gain;
        if wb
            .iter()
            .chain([&digital])
            .any(|g| !g.is_finite() || *g < 0.0)
        {
            return Err(IspError::InvalidParams(
                "gains must be finite and non-negative".into(),
            ));
        }
        let channel_gains = if format.monochrome {
            [digital, digital, digital]
        } else {
            wb.map(|g| g * digital)
        };
        let pattern = format.pattern;
        if let Some(ls) = &params.lens_shading {
            check_lens_shading(ls)?;
        }
        if let Some(c) = &params.ccm
            && c.m
                .iter()
                .flatten()
                .any(|v| !v.is_finite() || v.abs() > 4.0)
        {
            return Err(IspError::InvalidParams("CCM coefficient outside ±4".into()));
        }
        let previous_half = previous.and_then(|p| match &p.arith {
            Arith::Half(h) => Some(h),
            Arith::Int(_) => None,
        });
        let arith = match HalfPrep::eligible(format, params, previous_half) {
            Some(tone) => Arith::Half(HalfPrep::new(
                format,
                params,
                tone,
                channel_gains,
                previous_half,
                spare,
                lsc_tolerance,
            )),
            None => {
                let previous = previous.and_then(|p| match &p.arith {
                    Arith::Int(i) => Some(i),
                    Arith::Half(_) => None,
                });
                Arith::Int(IntPrep::new(
                    format,
                    params,
                    channel_gains,
                    previous,
                    spare,
                    lsc_tolerance,
                )?)
            }
        };
        let yuv = match params.yuv {
            YuvMatrix::Bt601Full => YuvCoeffs::BT601_FULL,
            YuvMatrix::Bt709Limited => YuvCoeffs::BT709_LIMITED,
        };
        let stats = params
            .stats
            .map(|c| stats_setup(c, w, h, core::mem::take(&mut spare.col_edges)))
            .transpose()?;
        let post = if cfg!(feature = "post") {
            PostPrep::new(params.denoise.as_ref(), params.sharpen.as_ref(), yuv)
        } else {
            None
        };
        Ok(Self {
            width: w,
            height: h,
            pattern,
            monochrome: format.monochrome,
            demosaic: params.demosaic,
            arith,
            yuv,
            stats,
            channel_gains,
            post,
        })
    }

    /// The arithmetic in use.
    pub fn arithmetic(&self) -> Arithmetic {
        match &self.arith {
            Arith::Int(i) if i.poly.is_some() => Arithmetic::ApproxTone,
            Arith::Int(_) => Arithmetic::Int,
            Arith::Half(_) => Arithmetic::Half,
        }
    }
}

impl IntPrep {
    fn new(
        format: &RawFormat,
        params: &IspParams,
        channel_gains: [f32; 3],
        previous: Option<&IntPrep>,
        spare: &mut Spare,
        lsc_tolerance: f32,
    ) -> Result<Self, IspError> {
        let w = format.width as usize;
        let bits = format.packing.bit_depth();
        let full = ((1u32 << bits) - 1) as f32;
        let black_cells = params.black_level.map_or([0; 4], |b| b.cells());
        let pattern = format.pattern;
        let black = if format.monochrome {
            [[black_cells[0]; 2]; 2]
        } else {
            [0, 1].map(|y| [0, 1].map(|x| black_cells[pattern.cell_at(x, y)]))
        };
        let cell_gain = |x: usize, y: usize| {
            let bl = if format.monochrome {
                black_cells[0] as f32
            } else {
                black_cells[pattern.cell_at(x, y)] as f32
            };
            let ch = if format.monochrome {
                1
            } else {
                pattern.channel_at(x, y).index()
            };
            channel_gains[ch] * full / (full - bl)
        };
        let cells = [0, 1, 2, 3].map(|i| cell_gain(i & 1, i >> 1).to_bits());
        // Kept while the cell gains are the same and the grid is within `lsc_tolerance` of the
        // one the rows were built from (as the fp16 path keeps its lens shading).
        let kept = previous.filter(|p| {
            p.gain_src.cells == cells
                && match (&p.gain_src.grid, &params.lens_shading) {
                    (None, None) => true,
                    (Some(old), Some(ls)) => close(old, ls, lsc_tolerance),
                    _ => false,
                }
        });
        let (gains, gain_src) = match kept {
            Some(p) => (Shared::clone(&p.gains), p.gain_src.clone()),
            None => {
                let empty = || GainRows::Flat(Default::default());
                let rows = writable(&mut spare.gains, empty, |rows| match &params.lens_shading {
                    None => flat_gains(rows, w, &cell_gain),
                    Some(ls) => shaded_gains(rows, ls, format, &cell_gain, &mut spare.scratch),
                });
                let grid = params.lens_shading.as_ref().map(|ls| {
                    writable(&mut spare.grid, LensShading::default, |g| g.clone_from(ls))
                });
                (rows, GainSource { cells, grid })
            }
        };
        let skip = params.paths.skip_noops;
        // The identity matrix is left out (it maps every sample to itself, see `ccm_row`).
        let ccm = if format.monochrome {
            None
        } else {
            params
                .ccm
                .map(|c| {
                    let mut m = [0i16; 9];
                    for (k, v) in c.m.iter().flatten().enumerate() {
                        m[k] = (v * 4096.0).round() as i16;
                    }
                    m
                })
                .filter(|m| !(skip && *m == IDENTITY_Q12))
        };
        // Only when named: `Auto` is the exact table on every host. Never without feature
        // `poly-tone`.
        let poly_wanted =
            cfg!(feature = "poly-tone") && matches!(params.arithmetic, Arithmetic::ApproxTone);
        // The same curve keeps its table and quadratics (fitting costs tens of microseconds),
        // shared rather than copied.
        let (lut, poly, curve) = match previous {
            Some(p) if p.curve.1 == poly_wanted && p.curve.0.as_deref() == params.tone.as_ref() => {
                (p.lut.clone(), p.poly.clone(), p.curve.0.clone())
            }
            _ => {
                let lut = params.tone.as_ref().map(|curve| {
                    let blank = || ToneLut::from_nodes([0; 257]);
                    writable(&mut spare.lut, blank, |l| l.set_curve(|x| curve.eval(x)))
                });
                let poly = lut
                    .as_ref()
                    .filter(|_| poly_wanted)
                    .and_then(|l| PolyTone::fit_with(l.full(), &mut spare.scratch.weight))
                    .map(|p| writable(&mut spare.poly, || p.clone(), |q| q.clone_from(&p)));
                let curve = params
                    .tone
                    .as_ref()
                    .map(|t| writable(&mut spare.curve, || ToneCurve::Srgb, |c| c.clone_from(t)));
                (lut, poly, curve)
            }
        };
        // Exactly 16 times the byte: 8-bit samples, no black level, Q12 gains of 4096 (unit) and
        // no shading, so `front_row` returns `(v << 8) * 4096 >> 16 = 16 v`, never clamped.
        let unit = match &*gains {
            GainRows::Flat(rows) => rows.iter().all(|r| r.iter().all(|&g| g == 4096)),
            GainRows::Shaded { .. } => false,
        };
        let direct_u8 = params.paths.direct_u8
            && format.packing == RawPacking::U8
            && black == [[0; 2]; 2]
            && unit;
        Ok(Self {
            shift: 16 - bits as u32,
            black,
            gains,
            gain_src,
            direct_u8,
            luma_lut8: direct_u8 && params.paths.luma_lut8 && lut.is_some() && poly.is_none(),
            ccm,
            lut,
            poly,
            curve: (curve, poly_wanted),
        })
    }
}

/// The Q12 identity colour matrix.
const IDENTITY_Q12: [i16; 9] = [4096, 0, 0, 0, 4096, 0, 0, 0, 4096];

/// Lens shading grids must be complete and hold finite, non-negative gains.
fn check_lens_shading(ls: &LensShading) -> Result<(), IspError> {
    let (gw, gh) = (ls.width as usize, ls.height as usize);
    let nodes = gw * gh;
    if gw == 0 || gh == 0 || [&ls.r, &ls.g, &ls.b].iter().any(|g| g.len() != nodes) {
        return Err(IspError::InvalidParams(format!(
            "lens shading grids must hold {gw}x{gh} gains"
        )));
    }
    if [&ls.r, &ls.g, &ls.b]
        .iter()
        .flat_map(|g| g.iter())
        .any(|g| !g.is_finite() || *g < 0.0)
    {
        return Err(IspError::InvalidParams(
            "lens shading gains must be finite and non-negative".into(),
        ));
    }
    Ok(())
}

/// Flat gains (no lens shading) into `out`, its buffers reused.
fn flat_gains(out: &mut GainRows, w: usize, cell_gain: &dyn Fn(usize, usize) -> f32) {
    if !matches!(out, GainRows::Flat(_)) {
        *out = GainRows::Flat(Default::default());
    }
    let GainRows::Flat(rows) = out else {
        unreachable!("made flat above")
    };
    for (y, row) in rows.iter_mut().enumerate() {
        row.clear();
        row.extend((0..w).map(|x| q12(cell_gain(x, y))));
    }
}

/// Lens shading gain rows into `out`, its buffers reused (`s` holds the working rows).
fn shaded_gains(
    out: &mut GainRows,
    ls: &LensShading,
    format: &RawFormat,
    cell_gain: &dyn Fn(usize, usize) -> f32,
    s: &mut Scratch,
) {
    let (gw, gh) = (ls.width as usize, ls.height as usize);
    let (w, h) = (format.width as usize, format.height as usize);
    let grids = if format.monochrome {
        [&ls.g, &ls.g, &ls.g]
    } else {
        [&ls.r, &ls.g, &ls.b]
    };
    grid_map_into(&mut s.x_map, w, gw);
    // Columns of each parity: their weights of the second grid node, and runs of them between
    // the same two grid nodes.
    for p in 0..2 {
        let (ts, runs) = (&mut s.ts[p], &mut s.runs[p]);
        ts.clear();
        runs.clear();
        for (k, &(i, f)) in s.x_map.iter().skip(p).step_by(2).enumerate() {
            let i = i as usize;
            let (i, j) = (i.min(gw - 1), (i + 1).min(gw - 1));
            ts.push(f as f32 / 65536.0);
            match runs.last_mut() {
                Some(r) if (r.2, r.3) == (i, j) => r.1 = k + 1,
                _ => runs.push((k, k + 1, i, j)),
            }
        }
    }
    // Each column's two nodes, filled run by run, so that the arithmetic is one vector loop
    // over the row (0.21 instead of 0.31 ms per rebuild on the Cortex-A76 with the rounding
    // below; 0.25 vectorised per run).
    let [a, b, _] = &mut s.rows;
    a.resize(w.div_ceil(2), 0.0);
    b.resize(w.div_ceil(2), 0.0);
    s.half[0].resize(w.div_ceil(2), 0);
    s.half[1].resize(w / 2, 0);
    if !matches!(out, GainRows::Shaded { .. }) {
        *out = GainRows::Shaded {
            rows: Default::default(),
            y_map: Vec::new(),
        };
    }
    let GainRows::Shaded { rows, y_map } = out else {
        unreachable!("made shaded above")
    };
    for (parity, rows) in rows.iter_mut().enumerate() {
        // Everything but the shading depends on the column's parity only.
        let gain = [0, 1].map(|x| cell_gain(x, parity));
        let grid = [0, 1].map(|x| grids[format.pattern.channel_at(x, parity).index()]);
        rows.resize_with(gh, Vec::new);
        for (gy, row) in rows.iter_mut().enumerate() {
            for (p, out) in s.half.iter_mut().enumerate() {
                let node = &grid[p][gy * gw..][..gw];
                for &(k0, k1, i, j) in &s.runs[p] {
                    a[k0..k1].fill(node[i]);
                    b[k0..k1].fill(node[j]);
                }
                q12_row(out, a, b, &s.ts[p], gain[p]);
            }
            row.resize(w, 0);
            for ((pair, &even), &odd) in row
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&s.half[0])
                .zip(&s.half[1])
            {
                pair[0] = even;
                pair[1] = odd;
            }
            if w % 2 == 1 {
                row[w - 1] = s.half[0][w / 2];
            }
        }
    }
    grid_map_into(y_map, h, gh);
}

/// `out[k] = q12(g (a[k] (1 - t[k]) + b[k] t[k]))`.
///
/// Kept out-of-line so `styx-soft` and `styx-gpu` execute the exact same rounding/contraction.
#[inline(never)]
pub fn q12_row(out: &mut [u16], a: &[f32], b: &[f32], t: &[f32], g: f32) {
    for (((d, &a), &b), &t) in out.iter_mut().zip(a).zip(b).zip(t) {
        let interp = a
            .algebraic_mul(1.0_f32.algebraic_sub(t))
            .algebraic_add(b.algebraic_mul(t));
        *d = q12(g.algebraic_mul(interp));
    }
}

/// The statistics geometry, its column edges in `col_edges` (reused).
fn stats_setup(
    c: StatsConfig,
    w: usize,
    h: usize,
    mut col_edges: Vec<usize>,
) -> Result<StatsSetup, IspError> {
    let (qw, qh) = (w / 2, h / 2);
    if c.zones_x == 0 || c.zones_y == 0 || c.zones_x as usize > qw || c.zones_y as usize > qh {
        return Err(IspError::InvalidParams(format!(
            "{}x{} statistics zones for {qw}x{qh} quads",
            c.zones_x, c.zones_y
        )));
    }
    if !(1..=4096).contains(&c.histogram_bins) || c.row_step == 0 {
        return Err(IspError::InvalidParams(
            "histogram bins must be 1 to 4096 and the row step at least 1".into(),
        ));
    }
    let zx = c.zones_x as usize;
    Ok(StatsSetup {
        config: c,
        col_edges: {
            col_edges.clear();
            col_edges.extend((0..=zx).map(|z| z * qw / zx));
            col_edges
        },
        quad_rows: qh,
        saturation: (c.saturation.clamp(0.0, 1.0) * WORK_MAX as f32).round() as u16,
    })
}

impl GainRows {
    /// The gains of image row `y`, columns `x0 .. x0 + n` (`scratch` receives interpolated
    /// lens shading rows).
    pub fn row<'a>(
        &'a self,
        y: usize,
        x0: usize,
        n: usize,
        scratch: &'a mut Vec<u16>,
    ) -> &'a [u16] {
        match self {
            Self::Flat(rows) => &rows[y & 1][x0..x0 + n],
            Self::Shaded { rows, y_map } => {
                let rows = &rows[y & 1];
                let (i, f) = y_map[y];
                let f_q15 = (f >> 1) as u16;
                let a = &rows[i as usize][x0..x0 + n];
                if f_q15 == 0 {
                    return a;
                }
                let b = &rows[(i as usize + 1).min(rows.len() - 1)][x0..x0 + n];
                if f_q15 == 32768 {
                    return b;
                }
                scratch.resize(n, 0);
                crate::simd::lsc_lerp_row(a, b, scratch, f_q15, n);
                scratch
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `q12` and `grid_map` round by truncation: the same as `round` (and `floor`) for every
    /// value they meet, halves included.
    #[test]
    fn rounding_by_truncation_matches_round() {
        let old = |g: f32| (g.clamp(0.0, GAIN_MAX) * 4096.0).round() as u16;
        let halves = (0..70_000u32).map(|k| (k as f32 + 0.5) / 4096.0);
        let near = (0..200_000u32).map(|k| f32::from_bits(0x3F00_0000 + k * 977) / 3.0);
        let edges = [-1.0, 0.0, f32::NAN, f32::INFINITY, GAIN_MAX, 20.0, 1e-9];
        for g in halves.chain(near).chain(edges) {
            assert_eq!(q12(g), old(g), "{g}");
        }
        for (n, nodes) in [(1280, 32), (800, 32), (640, 16), (1281, 17), (7, 3), (1, 1)] {
            let want: Vec<(u16, u32)> = (0..n)
                .map(|i| {
                    if nodes < 2 || n < 2 {
                        return (0, 0);
                    }
                    let pos = i as f64 * (nodes - 1) as f64 / (n - 1) as f64;
                    let idx = (pos.floor() as usize).min(nodes - 2);
                    let frac = ((pos - idx as f64) * 65536.0).round() as u32;
                    (idx as u16, frac.min(65536))
                })
                .collect();
            assert_eq!(grid_map(n, nodes), want, "{n} {nodes}");
        }
    }

    /// Which new paths the parameters take: the identity matrix is left out (and only then),
    /// and the byte-source luma only for 8-bit samples with unit gains and no black level.
    #[test]
    fn new_paths_are_taken_only_when_exact() {
        let u8_fmt = RawFormat::new(16, 8, CfaPattern::Rggb, RawPacking::U8);
        let base = IspParams {
            arithmetic: Arithmetic::Int,
            ccm: Some(crate::params::ColorMatrix::saturation(1.0)),
            ..IspParams::default()
        };
        let state = |format: &RawFormat, p: &IspParams| match Prepared::new(format, p, None, 0.0)
            .unwrap()
            .arith
        {
            Arith::Int(i) => (i.ccm.is_some(), i.direct_u8),
            Arith::Half(_) => panic!("integer arithmetic"),
        };
        assert_eq!(state(&u8_fmt, &base), (false, true), "identity and unit");
        let legacy = IspParams {
            paths: crate::params::Paths::LEGACY,
            ..base.clone()
        };
        assert_eq!(state(&u8_fmt, &legacy), (true, false), "legacy paths");
        let mut wb = base.clone();
        wb.white_balance = Some(crate::params::WhiteBalance {
            r: 1.1,
            g: 1.0,
            b: 1.0,
        });
        assert_eq!(
            state(&u8_fmt, &wb),
            (false, false),
            "white balance: not unit"
        );
        let mut black = base.clone();
        black.black_level = Some(crate::params::BlackLevel {
            r: 1,
            gr: 1,
            gb: 1,
            b: 1,
        });
        assert_eq!(state(&u8_fmt, &black), (false, false), "black level");
        // The tone folded into the sums needs the integer table and the 8-bit direct route.
        let fused = |p: &IspParams| match Prepared::new(&u8_fmt, p, None, 0.0).unwrap().arith {
            Arith::Int(i) => i.luma_lut8,
            Arith::Half(_) => panic!("integer arithmetic"),
        };
        let mut toned = base.clone();
        toned.tone = Some(crate::params::ToneCurve::Srgb);
        toned.paths = crate::params::Paths {
            luma_lut8: true,
            ..crate::params::Paths::CURRENT
        };
        assert!(fused(&toned), "8-bit with a table takes the fused tone");
        let legacy_toned = IspParams {
            paths: crate::params::Paths::LEGACY,
            ..toned.clone()
        };
        assert!(!fused(&legacy_toned), "legacy paths do not");
        assert!(!fused(&base), "no table, nothing to fold");
        let ten = RawFormat::new(16, 8, CfaPattern::Rggb, RawPacking::U16Le { bits: 10 });
        assert_eq!(state(&ten, &base), (false, false), "10-bit samples");
    }

    /// Integer tables keep their shaded gains while the lens shading grid moves by less than
    /// the tolerance, and are rebuilt for a larger move or for new cell gains.
    #[test]
    fn int_gains_reused_within_tolerance() {
        let format = RawFormat::new(
            64,
            48,
            CfaPattern::Rggb,
            crate::format::RawPacking::Csi2Raw10,
        );
        let build = |ls: &LensShading, digital: f32, prev: Option<&Prepared>| {
            let params = IspParams {
                lens_shading: Some(ls.clone()),
                digital_gain: digital,
                arithmetic: Arithmetic::Int,
                ..IspParams::default()
            };
            Prepared::new(&format, &params, prev, 0.002).unwrap()
        };
        let gains = |p: &Prepared| match &p.arith {
            Arith::Int(i) => Shared::clone(&i.gains),
            Arith::Half(_) => panic!("integer arithmetic"),
        };
        let base = LensShading::radial(8, 6, 0.5);
        let p0 = build(&base, 1.0, None);
        // 0.05 % on one node: within the 0.2 % tolerance.
        let mut tiny = base.clone();
        tiny.r[5] *= 1.0005;
        let p1 = build(&tiny, 1.0, Some(&p0));
        assert!(
            Shared::ptr_eq(&gains(&p0), &gains(&p1)),
            "a tiny change rebuilt the gains"
        );
        // 5 % on one node: rebuilt.
        let mut big = base.clone();
        big.r[5] *= 1.05;
        let p2 = build(&big, 1.0, Some(&p1));
        assert!(
            !Shared::ptr_eq(&gains(&p1), &gains(&p2)),
            "a large change reused the gains"
        );
        // The same grid with another digital gain: the gains fold it in, so rebuilt.
        let p3 = build(&tiny, 1.5, Some(&p1));
        assert!(
            !Shared::ptr_eq(&gains(&p1), &gains(&p3)),
            "new cell gains reused the gains"
        );
        // Flat gains (no lens shading) are shared as well.
        let flat = IspParams {
            digital_gain: 1.0,
            arithmetic: Arithmetic::Int,
            ..IspParams::default()
        };
        let f0 = Prepared::new(&format, &flat, None, 0.0).unwrap();
        let f1 = Prepared::new(&format, &flat, Some(&f0), 0.0).unwrap();
        assert!(Shared::ptr_eq(&gains(&f0), &gains(&f1)));
    }
}
