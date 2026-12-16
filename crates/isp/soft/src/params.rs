//! Pipeline parameters: plain data, serde-able, one optional block per stage.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

#[cfg(not(feature = "std"))]
use styx_math::Float as _;

/// Every stage of the pipeline, in processing order. `None` skips a stage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IspParams {
    /// Subtracted from each sample, per CFA cell, in input sample units.
    pub black_level: Option<BlackLevel>,
    /// Per-channel gains (white balance).
    pub white_balance: Option<WhiteBalance>,
    /// A gain for every channel, applied with the white balance.
    pub digital_gain: f32,
    /// Spatially varying per-channel gains from a coarse grid.
    pub lens_shading: Option<LensShading>,
    pub demosaic: Demosaic,
    /// Colour correction from camera RGB to output RGB, in linear light.
    pub ccm: Option<ColorMatrix>,
    /// Tone / gamma curve from linear light to 8-bit output. `None`: linear.
    pub tone: Option<ToneCurve>,
    /// Edge-preserving noise reduction of the output picture (after the tone curve). `None`: off.
    pub denoise: Option<Denoise>,
    /// Unsharp-mask sharpening of the output picture's luma (after denoise). `None`: off. Both
    /// need the `post` feature (on with `std`).
    pub sharpen: Option<Sharpen>,
    /// RGB to YCbCr matrix of the YUV outputs.
    pub yuv: YuvMatrix,
    /// 3A statistics gathered in the same pass.
    pub stats: Option<StatsConfig>,
    /// The arithmetic of the per-pixel stages.
    pub arithmetic: Arithmetic,
    /// Which equivalent row paths run (see [`Paths`]).
    pub paths: Paths,
}

impl IspParams {
    /// These parameters without their lens shading grid and tone curve: a copy that never
    /// allocates.
    pub fn without_tables(&self) -> Self {
        Self {
            lens_shading: None,
            tone: None,
            ..*self
        }
    }
}

impl Default for IspParams {
    fn default() -> Self {
        Self {
            black_level: None,
            white_balance: None,
            digital_gain: 1.0,
            lens_shading: None,
            demosaic: Demosaic::Bilinear,
            ccm: None,
            tone: None,
            denoise: None,
            sharpen: None,
            yuv: YuvMatrix::Bt709Limited,
            stats: None,
            arithmetic: Arithmetic::Auto,
            paths: Paths::CURRENT,
        }
    }
}

/// Which of two equivalent row paths run, per stage. [`Paths::CURRENT`] (the default) takes each
/// new path; [`Paths::LEGACY`] takes the path each one replaced, so a board run can compare the
/// two in one session (`styx-measure read --isp-variant legacy`). Every flag is bit-exact in
/// both settings: the tests of this crate compare them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Paths {
    /// Leave out the colour matrix when it is the identity (decided when the tables are built;
    /// a tone curve is never a no-op, its table rounds where the plain shift truncates). Off:
    /// the identity matrix runs too.
    pub skip_noops: bool,
    /// Integer luma routes read 8-bit source bytes directly when every sample is exactly 16
    /// times its byte: 8-bit packing, zero black level, unit gains and no lens shading. Off: the
    /// front end unpacks every row into 12-bit samples first.
    pub direct_u8: bool,
    /// With `direct_u8`, the GREY luma routes apply the tone table to the weighted byte sum
    /// (full size) or to the quad's byte sum times 4 (half size) in one pass, with no 12-bit
    /// luma row between. The table is the same one the tone pass uses, so the output is
    /// bit-identical; only the passes change. Off: the luma row, then the tone pass.
    pub luma_lut8: bool,
}

impl Paths {
    /// The new paths (the default).
    pub const CURRENT: Self = Self {
        skip_noops: true,
        direct_u8: true,
        luma_lut8: false,
    };
    /// The paths the new ones replace.
    pub const LEGACY: Self = Self {
        skip_noops: false,
        direct_u8: false,
        luma_lut8: false,
    };

    /// `current`, `legacy`, or a list of flags: `current,-direct-u8` takes the new paths but the
    /// legacy front end; `legacy,+skip-noops` the reverse. Flags: `skip-noops`, `direct-u8`,
    /// `luma-lut8`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut out = Self::CURRENT;
        for (i, item) in text.split(',').map(str::trim).enumerate() {
            match (i, item) {
                (0, "current") => out = Self::CURRENT,
                (0, "legacy") => out = Self::LEGACY,
                (_, _) => {
                    let (on, name) = match item.strip_prefix('+') {
                        Some(name) => (true, name),
                        None => match item.strip_prefix('-') {
                            Some(name) => (false, name),
                            None => {
                                return Err(format!("ISP path {item:?}: expected +flag or -flag"));
                            }
                        },
                    };
                    match name {
                        "skip-noops" => out.skip_noops = on,
                        "direct-u8" => out.direct_u8 = on,
                        "luma-lut8" => out.luma_lut8 = on,
                        other => return Err(format!("unknown ISP path flag {other:?}")),
                    }
                }
            }
        }
        Ok(out)
    }
}

impl Default for Paths {
    fn default() -> Self {
        Self::CURRENT
    }
}

/// Noise reduction of the output picture, in its YCbCr (JFIF) form. Luma: a sigma filter over
/// the 3x3 neighbourhood (a neighbour counts when it differs from the centre by at most the
/// threshold, so edges larger than the noise stay sharp). Chroma: the 3x3 binomial low-pass,
/// taken only where it differs from the sample by at most the threshold (so colour edges stay).
/// Each is blended in by its strength.
///
/// Thresholds are on the 16-bit scale of the tuning's denoise parameters (a code is 257 here).
///
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Denoise {
    /// Luma: the noise variance at 16-bit code `x` is `constant + slope * x`; the threshold is
    /// its square root. Off with `None`.
    pub luma: Option<LumaDenoise>,
    /// Chroma: one threshold for both Cb and Cr (a low-pass, see [`Denoise`]). Off with `None`.
    pub chroma: Option<ChromaDenoise>,
}

/// The luma part of [`Denoise`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LumaDenoise {
    /// Noise variance at code zero (16-bit codes squared).
    pub constant: f32,
    /// Noise variance per 16-bit code.
    pub slope: f32,
    /// 0 (no change) to 1 (the filtered value).
    pub strength: f32,
}

/// The chroma part of [`Denoise`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChromaDenoise {
    /// Largest Cb or Cr difference (16-bit codes) that counts as noise.
    pub threshold: f32,
    /// 0 (no change) to 1 (the filtered value).
    pub strength: f32,
}

/// Unsharp-mask sharpening of luma: `Y + amount * (Y - blur(Y))`, the detail cored by
/// `threshold` (smaller details are left alone) and the correction limited to `limit`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sharpen {
    /// Gain on the detail (0.5 is gentle, 1 strong).
    pub amount: f32,
    /// Detail below this many 8-bit codes is not sharpened.
    pub threshold: f32,
    /// Largest correction, in 8-bit codes.
    pub limit: f32,
}

/// How the per-pixel stages compute.
///
/// [`Self::Auto`], [`Self::Int`] and [`Self::Half`] are the arithmetic a picture is defined by:
/// the same bits on every host and backend for the same parameters, except that [`Self::Half`]
/// is a different arithmetic (fp16) from [`Self::Int`] and is chosen only by name. The one
/// approximation is [`Self::ApproxTone`], which is excluded from every bit-for-bit claim.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Arithmetic {
    /// The integer arithmetic with the exact tone table ([`Self::Int`]), on every host. Never
    /// chosen by CPU features: a picture is the same on a PC and on a board. Pick
    /// [`Self::Half`] or [`Self::ApproxTone`] by name.
    #[default]
    Auto,
    /// 12-bit fixed point with the exact 4096-entry tone table: the reference, on every CPU
    /// (SIMD on x86, AArch64 and RISC-V; every leaf equals the scalar oracle).
    Int,
    /// fp16 in the front end, the bilinear demosaic, the colour matrix and the tone curve
    /// (whose 257-node table becomes 48 segments looked up by the fp16 exponent); 2-3 times
    /// faster on CPUs with FP16 arithmetic (ARMv8.2 and later: Cortex-A55, A76, ...), emulated
    /// (slowly) elsewhere. Applies to inputs of 10 bits or fewer, the bilinear demosaic and
    /// tone curves that never fall; other set-ups use [`Self::Int`]. A different arithmetic
    /// from [`Self::Int`] (its own goldens), so it is never chosen for [`Self::Auto`].
    Half,
    /// APPROXIMATE. [`Self::Int`] with the tone curve as a quadratic per octave (16-bit fixed
    /// point) instead of the table, used only when it lands within one code of the table for
    /// every input (sRGB, gamma 1.8-2.2 and S-shaped contrast curves do; steeper ones keep the
    /// table, and [`SoftIsp::arithmetic`](crate::SoftIsp::arithmetic) then says [`Self::Int`]).
    /// Its output may differ from [`Self::Int`] by one code on some samples. It is excluded from
    /// every bit-for-bit claim (goldens, GPU equality, cross-host equality). Faster than the
    /// table on x86 with AVX2 (2.3x on Zen 3), slower than NEON's table lookups on the Cortex-A76.
    ApproxTone,
}

/// Black level per CFA cell: red, green on red rows, green on blue rows, blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlackLevel {
    pub r: u16,
    pub gr: u16,
    pub gb: u16,
    pub b: u16,
}

impl BlackLevel {
    pub const fn uniform(level: u16) -> Self {
        Self {
            r: level,
            gr: level,
            gb: level,
            b: level,
        }
    }

    /// In [`crate::CfaPattern::cell_at`] order.
    pub fn cells(&self) -> [u16; 4] {
        [self.r, self.gr, self.gb, self.b]
    }
}

/// Channel gains (1.0 = unchanged). The product with the digital gain and the lens shading
/// gain is limited to 16.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WhiteBalance {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl WhiteBalance {
    pub fn gains(&self) -> [f32; 3] {
        [self.r, self.g, self.b]
    }
}

/// A `width` x `height` grid of gains per channel (row-major), spread evenly over the frame
/// with the outer nodes on the corner pixels, interpolated bilinearly.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LensShading {
    pub width: u32,
    pub height: u32,
    pub r: Vec<f32>,
    pub g: Vec<f32>,
    pub b: Vec<f32>,
}

impl Clone for LensShading {
    fn clone(&self) -> Self {
        let mut out = Self::default();
        out.clone_from(self);
        out
    }

    /// Copies into this grid's own buffers (no allocation once they have grown).
    fn clone_from(&mut self, source: &Self) {
        let Self {
            width,
            height,
            r,
            g,
            b,
        } = self;
        (*width, *height) = (source.width, source.height);
        r.clone_from(&source.r);
        g.clone_from(&source.g);
        b.clone_from(&source.b);
    }
}

impl LensShading {
    /// A radial falloff correction: gain `1 + strength * (r / r_corner)^2` on every channel.
    pub fn radial(width: u32, height: u32, strength: f32) -> Self {
        let grid: Vec<f32> = (0..height)
            .flat_map(|y| {
                (0..width).map(move |x| {
                    let fx = 2.0 * x as f32 / (width.max(2) - 1) as f32 - 1.0;
                    let fy = 2.0 * y as f32 / (height.max(2) - 1) as f32 - 1.0;
                    1.0 + strength * (fx * fx + fy * fy) / 2.0
                })
            })
            .collect();
        Self {
            width,
            height,
            r: grid.clone(),
            g: grid.clone(),
            b: grid,
        }
    }
}

/// How missing colours are interpolated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Demosaic {
    /// Mean of the nearest samples of each colour (3x3).
    #[default]
    Bilinear,
    /// Malvar-He-Cutler: bilinear corrected by the local gradient of the sampled colour (5x5).
    /// Much less colour fringing and zipper on edges; about 1.8 ms more per 1280x800 frame on
    /// a Cortex-A76.
    Mhc,
    /// Edge-directed, gradient-corrected (Hamilton-Adams style, 5x5): green is interpolated
    /// along the horizontal or vertical direction with the smaller gradient, and red or blue
    /// at the other sites along the diagonal with the smaller gradient. Fewer zipper and
    /// colour artefacts on edges than [`Self::Mhc`]'s fixed kernels, at a higher cost (scalar).
    /// Integer arithmetic only (the fp16 path keeps the bilinear demosaic).
    EdgeDirected,
}

/// A 3x3 matrix; row `k` gives output channel `k` (R, G, B) from input R, G, B. Coefficients
/// must lie within ±4 (applied in Q12).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ColorMatrix {
    pub m: [[f32; 3]; 3],
}

impl ColorMatrix {
    pub const IDENTITY: Self = Self {
        m: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    };

    /// Identity blended with a saturation change keeping luma (`1.0` = unchanged).
    pub fn saturation(s: f32) -> Self {
        let l = [0.2126f32, 0.7152, 0.0722];
        let mut m = [[0.0; 3]; 3];
        for (k, row) in m.iter_mut().enumerate() {
            for (j, v) in row.iter_mut().enumerate() {
                *v = (1.0 - s) * l[j] + if j == k { s } else { 0.0 };
            }
        }
        Self { m }
    }
}

/// Linear light (0..1) to output code values.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToneCurve {
    /// `out = in^(1 / gamma)`.
    Gamma { gamma: f32 },
    /// The sRGB transfer function.
    Srgb,
    /// Piecewise linear through `[input, output]` points in 0..1, sorted by input.
    Points { points: Vec<[f32; 2]> },
}

impl Clone for ToneCurve {
    fn clone(&self) -> Self {
        match self {
            Self::Gamma { gamma } => Self::Gamma { gamma: *gamma },
            Self::Srgb => Self::Srgb,
            Self::Points { points } => Self::Points {
                points: points.clone(),
            },
        }
    }

    /// Points copied into this curve's own buffer when both are points.
    fn clone_from(&mut self, source: &Self) {
        match (self, source) {
            (Self::Points { points }, Self::Points { points: from }) => points.clone_from(from),
            (to, from) => *to = from.clone(),
        }
    }
}

impl ToneCurve {
    /// The curve at `x` in 0..1.
    pub fn eval(&self, x: f32) -> f32 {
        let x = x.clamp(0.0, 1.0);
        match self {
            // `styx_math`'s powf (libm, the same bits on every host), not the platform's libm,
            // whose last bit may differ between hosts (glibc's FMA variants on x86 and not on
            // AArch64): a table entry at a rounding boundary would then differ between a PC and a
            // board.
            Self::Gamma { gamma } => styx_math::Float::powf(x, 1.0 / gamma.max(1e-3)),
            Self::Srgb => {
                if x <= 0.003_130_8 {
                    12.92 * x
                } else {
                    1.055 * styx_math::Float::powf(x, 1.0 / 2.4) - 0.055
                }
            }
            Self::Points { points } => {
                let Some(first) = points.first() else {
                    return x;
                };
                if x <= first[0] {
                    return first[1];
                }
                // The first segment whose end is at or after `x` (a binary search: the curve
                // is sampled a few thousand times whenever it changes, which adaptive contrast
                // makes it do on most frames).
                let k = points[1..].partition_point(|p| p[0] < x);
                let Some(&[x1, y1]) = points.get(k + 1) else {
                    return points[points.len() - 1][1];
                };
                let [x0, y0] = points[k];
                let t = if x1 > x0 { (x - x0) / (x1 - x0) } else { 1.0 };
                y0 + t * (y1 - y0)
            }
        }
    }
}

/// RGB to YCbCr conversion of the YUV outputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum YuvMatrix {
    /// BT.601, full range (JFIF / sYCC).
    Bt601Full,
    /// BT.709, limited range (video).
    #[default]
    Bt709Limited,
}

/// Which statistics to gather, on 2x2 quads of the mosaic after black level, gains and lens
/// shading (see [`crate::IspStats`]).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsConfig {
    /// Zones across and down the frame.
    pub zones_x: u32,
    pub zones_y: u32,
    /// Luma histogram bins (1 to 4096).
    pub histogram_bins: u32,
    /// Quads with any channel at or above this fraction of full scale are left out of the
    /// colour sums (clipped colours mislead white balance).
    pub saturation: f32,
    /// Sample every `row_step`-th quad row (1: all).
    pub row_step: u32,
    /// Focus statistics ([`crate::IspStats::focus`]): per zone, the energy of the green
    /// gradient between neighbouring quads (horizontally, and vertically when every quad row
    /// is sampled), for autofocus. Off by default (it costs a pass over each sampled row).
    pub focus: bool,
    /// Focus statistics' noise floor: a gradient `d` (12-bit codes) counts `d² − t²` when
    /// `|d| > t`, so sensor noise adds little energy.
    pub focus_threshold: f32,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self {
            zones_x: 16,
            zones_y: 12,
            histogram_bins: 256,
            saturation: 0.95,
            row_step: 1,
            focus: false,
            focus_threshold: 6.0,
        }
    }
}
