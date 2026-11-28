//! Pure `#![no_std]`, zero-float, zero-allocation, zero-`unsafe` integer AE/AWB metering and
//! 8-bit luma/gain LUT helpers for MCU camera pipelines.
//!
//! - [`bayer8_stats_band`]: single-pass 32-bit SWAR RAW8 Bayer channel sums, highlight clipping
//!   counter, and luma min/max into [`BayerStats`], with [`BayerStats::merge`] for N-core band
//!   reduction.
//! - [`compute_ae_exposure_step`]: damped proportional integer exposure controller with deadband
//!   and clamping.
//! - [`compute_gray_world_gains_q8`]: pure-integer gray-world white-balance Q8 gains (`256 == 1.0×`).
//! - [`build_gain_lut_q8`] and [`apply_luma_lut_r8_row`] / [`apply_luma_lut_r8_band`] (plus
//!   in-place variants): fast 256-entry `R8` LUT application.

use core::ops::Range;

use styx_format::CfaOrder;

use super::bayer8::gain_q8_u8;
use crate::mcu::CanvasRect;

/// Integer AE and AWB metering statistics accumulated from RAW8 Bayer quads.
///
/// Band workers accumulate independent [`BayerStats`] slices and combine them with
/// [`BayerStats::merge`] (exact associative/commutative reduction, zero allocation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BayerStats {
    pub sum_r: u64,
    pub sum_g: u64,
    pub sum_b: u64,
    pub count_r: u32,
    pub count_g: u32,
    pub count_b: u32,
    /// Number of sampled raw Bayer pixels `>= clip_threshold`.
    pub clipped_high: u32,
    /// Minimum quad luma `((R + G1 + G2 + B + 2) >> 2)` observed (`u8::MAX` when empty).
    pub min_luma: u8,
    /// Maximum quad luma `((R + G1 + G2 + B + 2) >> 2)` observed (`0` when empty).
    pub max_luma: u8,
}

impl Default for BayerStats {
    fn default() -> Self {
        Self::empty()
    }
}

impl BayerStats {
    /// Identity element for [`Self::merge`].
    pub const fn empty() -> Self {
        Self {
            sum_r: 0,
            sum_g: 0,
            sum_b: 0,
            count_r: 0,
            count_g: 0,
            count_b: 0,
            clipped_high: 0,
            min_luma: u8::MAX,
            max_luma: 0,
        }
    }

    /// Returns `true` if no samples were accumulated.
    pub const fn is_empty(&self) -> bool {
        self.count_r == 0 && self.count_g == 0 && self.count_b == 0
    }

    /// Merges `other` into `self` in place (for N-core band reduction).
    pub fn merge(&mut self, other: &Self) {
        *self = self.merged(*other);
    }

    /// Returns the combined statistics of `self` and `other`.
    pub const fn merged(self, other: Self) -> Self {
        Self {
            sum_r: self.sum_r + other.sum_r,
            sum_g: self.sum_g + other.sum_g,
            sum_b: self.sum_b + other.sum_b,
            count_r: self.count_r + other.count_r,
            count_g: self.count_g + other.count_g,
            count_b: self.count_b + other.count_b,
            clipped_high: self.clipped_high + other.clipped_high,
            min_luma: if other.min_luma < self.min_luma {
                other.min_luma
            } else {
                self.min_luma
            },
            max_luma: if other.max_luma > self.max_luma {
                other.max_luma
            } else {
                self.max_luma
            },
        }
    }

    /// Rounded integer mean of the red channel (`0` when `count_r == 0`).
    pub const fn mean_r(&self) -> u8 {
        mean_u8_32bit(self.sum_r, self.count_r as u64)
    }

    /// Rounded integer mean of the green channel (`0` when `count_g == 0`).
    pub const fn mean_g(&self) -> u8 {
        mean_u8_32bit(self.sum_g, self.count_g as u64)
    }

    /// Rounded integer mean of the blue channel (`0` when `count_b == 0`).
    pub const fn mean_b(&self) -> u8 {
        mean_u8_32bit(self.sum_b, self.count_b as u64)
    }

    /// Rounded integer mean Bayer quad luma (`(sum_r + sum_g + sum_b) / total_count`, equal to
    /// `0.25*R + 0.50*G + 0.25*B` over balanced Bayer quads; `0` when empty).
    pub const fn mean_luma(&self) -> u8 {
        let total_count = self.count_r as u64 + self.count_g as u64 + self.count_b as u64;
        let total_sum = self.sum_r + self.sum_g + self.sum_b;
        mean_u8_32bit(total_sum, total_count)
    }
}

/// Computes `num / den` using pure 32-bit `divu` (zero `__udivdi3`), shifting both down together
/// only when either operand exceeds `u32::MAX`.
#[inline(always)]
const fn div_u64_32bit(mut num: u64, mut den: u64) -> u32 {
    if den == 0 {
        return 0;
    }
    while num > u32::MAX as u64 || den > u32::MAX as u64 {
        num >>= 1;
        den >>= 1;
    }
    if den == 0 {
        return u32::MAX;
    }
    (num as u32) / (den as u32)
}

/// Rounded integer mean `((sum + count/2) / count) as u8` using pure 32-bit `divu`.
#[inline(always)]
const fn mean_u8_32bit(sum: u64, count: u64) -> u8 {
    if count == 0 {
        return 0;
    }
    let v = div_u64_32bit(sum + (count >> 1), count);
    if v > 255 { 255 } else { v as u8 }
}

#[inline(always)]
const fn fold_u16_lanes(acc: u32) -> u64 {
    ((acc & 0xFFFF) + (acc >> 16)) as u64
}

/// Accumulates two 2×2 Bayer quads packed in `tw = [t0, t1, t2, t3]` and `bw = [b0, b1, b2, b3]`
/// into 16-bit-lane SWAR accumulators (safe for up to 128 calls before folding).
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn accum_two_quads_swar(
    tw: u32,
    bw: u32,
    clip_bias: u32,
    acc_te: &mut u32,
    acc_to: &mut u32,
    acc_be: &mut u32,
    acc_bo: &mut u32,
    acc_clip: &mut u32,
    min_luma: &mut u8,
    max_luma: &mut u8,
) {
    const MASK: u32 = 0x00FF_00FF;
    const ROUND_LUMA: u32 = 0x0002_0002;
    const CLIP_BIT: u32 = 0x0100_0100;

    let t_lo = tw & MASK;
    let t_hi = (tw >> 8) & MASK;
    let b_lo = bw & MASK;
    let b_hi = (bw >> 8) & MASK;

    *acc_te = acc_te.wrapping_add(t_lo);
    *acc_to = acc_to.wrapping_add(t_hi);
    *acc_be = acc_be.wrapping_add(b_lo);
    *acc_bo = acc_bo.wrapping_add(b_hi);

    let c4 = (t_lo.wrapping_add(clip_bias) & CLIP_BIT)
        .wrapping_add(t_hi.wrapping_add(clip_bias) & CLIP_BIT)
        .wrapping_add(b_lo.wrapping_add(clip_bias) & CLIP_BIT)
        .wrapping_add(b_hi.wrapping_add(clip_bias) & CLIP_BIT);
    *acc_clip = acc_clip.wrapping_add(c4 >> 8);

    let luma = t_lo
        .wrapping_add(t_hi)
        .wrapping_add(b_lo)
        .wrapping_add(b_hi)
        .wrapping_add(ROUND_LUMA);
    let l0 = ((luma >> 2) & 0xFF) as u8;
    let l1 = (luma >> 18) as u8;
    if l0 < *min_luma {
        *min_luma = l0;
    }
    if l1 < *min_luma {
        *min_luma = l1;
    }
    if l0 > *max_luma {
        *max_luma = l0;
    }
    if l1 > *max_luma {
        *max_luma = l1;
    }
}

/// Single-pass `#![no_std]` integer AE/AWB statistics over full-resolution pixel rows `y_range`
/// of a `width × height` RAW8 Bayer frame.
///
/// Visits every complete 2×2 Bayer quad whose top row `y` is in `y_range`, even (`y & 1 == 0`),
/// has a bottom partner (`y + 1 < height`), and satisfies `(y / 2) % step == 0` where
/// `step = quad_step.max(1)`. Horizontally visits quad columns `qx = 0, step, 2 * step, ...`
/// with `2 * qx + 1 < width`.
///
/// Because quad-row ownership is tied to the even top row `y`, partitioning `0..height` at **any**
/// split points (even odd ones) and reducing with [`BayerStats::merge`] produces bit-exact
/// identical results to calling `bayer8_stats_band` on `0..height`.
///
/// Uses 32-bit SWAR accumulation (8 raw samples / 2 quads per iteration, branchless clip check)
/// for `quad_step <= 1` and `quad_step == 2`, and direct quad striding for larger steps. Zero
/// floating point, zero allocation, zero `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_stats_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
    quad_step: usize,
    clip_threshold: u8,
) -> BayerStats {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    let quads_x = width / 2;
    if quads_x == 0 || height < 2 || y_range.is_empty() {
        return BayerStats::empty();
    }

    let step = quad_step.max(1);
    let row_stride_y = 2 * step;
    // First row >= y_range.start that is a multiple of `2 * step`.
    let first_y = y_range.start.div_ceil(row_stride_y) * row_stride_y;
    let last_y_excl = y_range.end.min(height - 1);
    if first_y >= last_y_excl {
        return BayerStats::empty();
    }

    let mut sum_te = 0u64;
    let mut sum_to = 0u64;
    let mut sum_be = 0u64;
    let mut sum_bo = 0u64;
    let mut clipped_high = 0u32;
    let mut total_quads = 0u32;
    let mut min_luma = u8::MAX;
    let mut max_luma = 0u8;

    let row_bytes = quads_x * 2;
    // For any x in 0..=255 and clip_threshold in 0..=255, bias = 256 - clip_threshold in 1..=256;
    // x + bias fits in 0..=511 (no carry into bit 16) and bit 8 is 1 iff x >= clip_threshold.
    let bias = 256u32 - clip_threshold as u32;
    let clip_bias = bias | (bias << 16);

    if step == 1 {
        let mut y = first_y;
        while y < last_y_excl {
            let top = &src[y * src_stride..y * src_stride + row_bytes];
            let bot = &src[(y + 1) * src_stride..(y + 1) * src_stride + row_bytes];
            let (top_words, top_tail) = top.as_chunks::<4>();
            let (bot_words, bot_tail) = bot.as_chunks::<4>();

            // Process in blocks of at most 128 word pairs (256 quads): each 16-bit lane sums at
            // most 128 * 255 = 32640 < 65535 (and clip lane at most 128 * 4 = 512).
            for (t_blk, b_blk) in top_words.chunks(128).zip(bot_words.chunks(128)) {
                let mut acc_te = 0u32;
                let mut acc_to = 0u32;
                let mut acc_be = 0u32;
                let mut acc_bo = 0u32;
                let mut acc_clip = 0u32;

                for (tw_b, bw_b) in t_blk.iter().zip(b_blk) {
                    accum_two_quads_swar(
                        u32::from_le_bytes(*tw_b),
                        u32::from_le_bytes(*bw_b),
                        clip_bias,
                        &mut acc_te,
                        &mut acc_to,
                        &mut acc_be,
                        &mut acc_bo,
                        &mut acc_clip,
                        &mut min_luma,
                        &mut max_luma,
                    );
                }

                sum_te += fold_u16_lanes(acc_te);
                sum_to += fold_u16_lanes(acc_to);
                sum_be += fold_u16_lanes(acc_be);
                sum_bo += fold_u16_lanes(acc_bo);
                clipped_high += fold_u16_lanes(acc_clip) as u32;
            }

            if !top_tail.is_empty() {
                let (t0, t1, b0, b1) = (top_tail[0], top_tail[1], bot_tail[0], bot_tail[1]);
                sum_te += t0 as u64;
                sum_to += t1 as u64;
                sum_be += b0 as u64;
                sum_bo += b1 as u64;
                clipped_high += u32::from(t0 >= clip_threshold)
                    + u32::from(t1 >= clip_threshold)
                    + u32::from(b0 >= clip_threshold)
                    + u32::from(b1 >= clip_threshold);
                let luma = ((t0 as u16 + t1 as u16 + b0 as u16 + b1 as u16 + 2) >> 2) as u8;
                if luma < min_luma {
                    min_luma = luma;
                }
                if luma > max_luma {
                    max_luma = luma;
                }
            }

            total_quads += quads_x as u32;
            y += 2;
        }
    } else if step == 2 {
        let quads_per_row = quads_x.div_ceil(2) as u32;
        let mut y = first_y;
        while y < last_y_excl {
            let top = &src[y * src_stride..y * src_stride + row_bytes];
            let bot = &src[(y + 1) * src_stride..(y + 1) * src_stride + row_bytes];
            let (top_octs, top_tail) = top.as_chunks::<8>();
            let (bot_octs, bot_tail) = bot.as_chunks::<8>();

            for (t_blk, b_blk) in top_octs.chunks(128).zip(bot_octs.chunks(128)) {
                let mut acc_te = 0u32;
                let mut acc_to = 0u32;
                let mut acc_be = 0u32;
                let mut acc_bo = 0u32;
                let mut acc_clip = 0u32;

                for (t8, b8) in t_blk.iter().zip(b_blk) {
                    let tp = t8.as_chunks::<2>().0;
                    let bp = b8.as_chunks::<2>().0;
                    let tw = u16::from_le_bytes(tp[0]) as u32
                        | ((u16::from_le_bytes(tp[2]) as u32) << 16);
                    let bw = u16::from_le_bytes(bp[0]) as u32
                        | ((u16::from_le_bytes(bp[2]) as u32) << 16);
                    accum_two_quads_swar(
                        tw,
                        bw,
                        clip_bias,
                        &mut acc_te,
                        &mut acc_to,
                        &mut acc_be,
                        &mut acc_bo,
                        &mut acc_clip,
                        &mut min_luma,
                        &mut max_luma,
                    );
                }

                sum_te += fold_u16_lanes(acc_te);
                sum_to += fold_u16_lanes(acc_to);
                sum_be += fold_u16_lanes(acc_be);
                sum_bo += fold_u16_lanes(acc_bo);
                clipped_high += fold_u16_lanes(acc_clip) as u32;
            }

            let mut tx = 0usize;
            while tx < top_tail.len() {
                let (t0, t1, b0, b1) = (
                    top_tail[tx],
                    top_tail[tx + 1],
                    bot_tail[tx],
                    bot_tail[tx + 1],
                );
                sum_te += t0 as u64;
                sum_to += t1 as u64;
                sum_be += b0 as u64;
                sum_bo += b1 as u64;
                clipped_high += u32::from(t0 >= clip_threshold)
                    + u32::from(t1 >= clip_threshold)
                    + u32::from(b0 >= clip_threshold)
                    + u32::from(b1 >= clip_threshold);
                let luma = ((t0 as u16 + t1 as u16 + b0 as u16 + b1 as u16 + 2) >> 2) as u8;
                if luma < min_luma {
                    min_luma = luma;
                }
                if luma > max_luma {
                    max_luma = luma;
                }
                tx += 4;
            }

            total_quads += quads_per_row;
            y += row_stride_y;
        }
    } else {
        let step_bytes = step * 2;
        let quads_per_row = quads_x.div_ceil(step) as u32;
        let mut y = first_y;
        while y < last_y_excl {
            let top = &src[y * src_stride..y * src_stride + row_bytes];
            let bot = &src[(y + 1) * src_stride..(y + 1) * src_stride + row_bytes];
            let mut x = 0usize;
            while x < row_bytes {
                let (t0, t1, b0, b1) = (top[x], top[x + 1], bot[x], bot[x + 1]);
                sum_te += t0 as u64;
                sum_to += t1 as u64;
                sum_be += b0 as u64;
                sum_bo += b1 as u64;
                clipped_high += u32::from(t0 >= clip_threshold)
                    + u32::from(t1 >= clip_threshold)
                    + u32::from(b0 >= clip_threshold)
                    + u32::from(b1 >= clip_threshold);
                let luma = ((t0 as u16 + t1 as u16 + b0 as u16 + b1 as u16 + 2) >> 2) as u8;
                if luma < min_luma {
                    min_luma = luma;
                }
                if luma > max_luma {
                    max_luma = luma;
                }
                x += step_bytes;
            }
            total_quads += quads_per_row;
            y += row_stride_y;
        }
    }

    let (sum_r, sum_g, sum_b) = match pattern {
        CfaOrder::Rggb => (sum_te, sum_to + sum_be, sum_bo),
        CfaOrder::Bggr => (sum_bo, sum_to + sum_be, sum_te),
        CfaOrder::Grbg => (sum_to, sum_te + sum_bo, sum_be),
        CfaOrder::Gbrg => (sum_be, sum_te + sum_bo, sum_to),
    };

    BayerStats {
        sum_r,
        sum_g,
        sum_b,
        count_r: total_quads,
        count_g: total_quads * 2,
        count_b: total_quads,
        clipped_high,
        min_luma,
        max_luma,
    }
}

#[inline(always)]
const fn clamp_u32(v: u32, lo: u32, hi: u32) -> u32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

#[inline(always)]
const fn clamp_u64(v: u64, lo: u64, hi: u64) -> u64 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

#[inline(always)]
const fn clamp_u16(v: u16, lo: u16, hi: u16) -> u16 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Computes the next integer exposure value (e.g., sensor exposure lines or microseconds) using
/// pure-integer damped proportional control with deadband and clamping.
///
/// - When `|mean_luma - target_luma| <= deadband`, returns `current_exposure` clamped to
///   `[min_exposure, max_exposure]`.
/// - When `mean_luma == 0` and `target_luma > deadband`, targets `2 * current_exposure` (at least
///   `current_exposure + 1`) so exposure ramps out of pitch black smoothly.
/// - Otherwise computes the proportional target `desired = round(current * target / mean)` in
///   `u64`, moves toward it by `max(1, |desired - current| >> damp_shift)`, and clamps to
///   `[min_exposure, max_exposure]`.
///
/// Pure `#![no_std]`, zero floating point, overflow-safe for all `u32` inputs.
pub const fn compute_ae_exposure_step(
    current_exposure: u32,
    mean_luma: u8,
    target_luma: u8,
    deadband: u8,
    min_exposure: u32,
    max_exposure: u32,
    damp_shift: u32,
) -> u32 {
    let hi = if max_exposure < min_exposure {
        min_exposure
    } else {
        max_exposure
    };
    let cur = clamp_u32(current_exposure, min_exposure, hi);
    let diff = mean_luma.abs_diff(target_luma);
    if diff <= deadband {
        return cur;
    }

    let cur64 = cur as u64;
    let lo64 = min_exposure as u64;
    let hi64 = hi as u64;

    let mut desired = if mean_luma == 0 {
        let doubled = cur64.saturating_mul(2);
        let bumped = cur64 + 1;
        let raw = if doubled > bumped { doubled } else { bumped };
        clamp_u64(raw, lo64, hi64)
    } else {
        // Exact `(cur * target_luma + (mean_luma >> 1)) / mean_luma` using only 32-bit
        // `divu`/`remu` (zero `__udivdi3`): split `cur` into 16-bit halves.
        let cur_hi = cur >> 16;
        let cur_lo = cur & 0xFFFF;
        let t32 = target_luma as u32;
        let m32 = mean_luma as u32;
        let p_hi = cur_hi * t32;
        let q_hi = p_hi / m32;
        let r_hi = p_hi % m32;
        let p_lo = (r_hi << 16) + cur_lo * t32 + (m32 >> 1);
        let q_lo = p_lo / m32;
        let raw = ((q_hi as u64) << 16) + (q_lo as u64);
        clamp_u64(raw, lo64, hi64)
    };

    // Guarantee progress when cur == 0 or integer rounding lands on cur outside the deadband.
    if target_luma > mean_luma && desired <= cur64 {
        desired = clamp_u64(cur64 + 1, lo64, hi64);
    } else if target_luma < mean_luma && desired >= cur64 {
        desired = clamp_u64(cur64.saturating_sub(1), lo64, hi64);
    }

    let shift = if damp_shift > 16 { 16 } else { damp_shift };
    if desired > cur64 {
        let delta = desired - cur64;
        let step = delta >> shift;
        let step = if step == 0 { 1 } else { step };
        clamp_u64(cur64 + step, lo64, hi64) as u32
    } else if desired < cur64 {
        let delta = cur64 - desired;
        let step = delta >> shift;
        let step = if step == 0 { 1 } else { step };
        clamp_u64(cur64.saturating_sub(step), lo64, hi64) as u32
    } else {
        cur
    }
}

/// Priority policy for splitting total auto-exposure demand (`ev_units`) across sensor shutter
/// time (`exposure_us`), analog gain (`gain_q8`), and zero-cost LUT display boost
/// (`disp_boost_q8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AePriority {
    /// Hard-clamps shutter to `max_exposure_us` (so live streaming FPS never slows down) and
    /// favors keeping shutter crisp by engaging gentle analog gain (up to `2.0×`) at half of
    /// `max_exposure_us` before extending shutter all the way to `max_exposure_us`, then
    /// smoothly spilling remaining brightness demand into analog gain (`max_gain_q8`) and
    /// zero-cost LUT display boost (`max_disp_boost_q8`).
    FpsFirst,
    /// Minimizes sensor noise by keeping analog gain at unity (`256 = 1.0×`) while spending the
    /// full shutter budget (`min_exposure_us..=max_exposure_us`), then ramping analog gain
    /// (`256..=max_gain_q8`), and finally LUT display boost (`256..=max_disp_boost_q8`).
    /// Strictly respects `max_exposure_us` as an upper ceiling.
    LowNoiseFirst,
}

/// Configurable pure-integer auto-exposure policy with a hard shutter ceiling so camera
/// pipelines can guarantee 60/120 FPS live streaming while smoothly cascading remaining
/// brightness demand into analog gain and zero-cost LUT display boost.
///
/// Alias [`AePolicy`] refers to this same configuration struct.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AeConfig {
    /// Minimum sensor exposure time in microseconds (`>= 1`).
    pub min_exposure_us: u32,
    /// Hard maximum sensor exposure time in microseconds (e.g. `15_500` for 60 FPS, `8_000` for
    /// 120 FPS). AE **never** returns an `exposure_us` exceeding this ceiling.
    pub max_exposure_us: u32,
    /// Maximum sensor analog gain in Q8 fixed point (`256 == 1.0×`, e.g. `2048 == 8.0×`).
    pub max_gain_q8: u16,
    /// Maximum zero-cost LUT display boost in Q8 fixed point (`256 == 1.0×`, e.g. `512 == 2.0×`).
    pub max_disp_boost_q8: u16,
    /// Target scene mean luma (`0..=255`, typically `104..=128`).
    pub target_luma: u8,
    /// Deadband around `target_luma` within which AE holds steady without stepping.
    pub deadband: u8,
    /// Right-shift damping factor (`0` = full proportional step, `2` = 1/4 step per frame).
    pub step_shift: u32,
    /// Trade-off policy between crisp high-FPS shutter and minimum analog noise.
    pub priority: AePriority,
}

/// Alias for [`AeConfig`] for pipelines naming this policy type `AePolicy`.
pub type AePolicy = AeConfig;

/// Output of one pure-integer AE step or EV split under an [`AeConfig`] / [`AePolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AeDecision {
    /// Unified effective exposure-value units (`exposure_us * gain_q8/256 * disp_boost_q8/256`).
    /// Pass this value back as `current_ev_units` on the next frame for glitch-free transitions
    /// across exposure, analog gain, and display boost handoffs.
    pub ev_units: u32,
    /// Sensor shutter time in microseconds, always clamped to `[min_exposure_us, max_exposure_us]`.
    pub exposure_us: u32,
    /// Sensor analog gain in Q8 fixed point (`256 == 1.0×`, clamped to `[256, max_gain_q8]`).
    pub gain_q8: u16,
    /// Zero-cost display LUT boost in Q8 fixed point (`256 == 1.0×`, clamped to
    /// `[256, max_disp_boost_q8]`).
    pub disp_boost_q8: u16,
}

#[inline(always)]
const fn mul_q8_round_u32(val: u32, q8: u16) -> u32 {
    let prod = ((val as u64) * (q8 as u64) + 128) >> 8;
    if prod > u32::MAX as u64 {
        u32::MAX
    } else {
        prod as u32
    }
}

#[inline(always)]
const fn mul_div_round_u32(a: u32, b: u32, den: u32) -> u32 {
    if den == 0 {
        return u32::MAX;
    }
    let num = (a as u64) * (b as u64) + ((den as u64) >> 1);
    div_u64_32bit(num, den as u64)
}

impl AeDecision {
    /// Constructs an [`AeDecision`] from explicit `(exposure_us, gain_q8, disp_boost_q8)` parts
    /// and computes the corresponding unified `ev_units`.
    pub const fn from_parts(exposure_us: u32, gain_q8: u16, disp_boost_q8: u16) -> Self {
        let g = if gain_q8 < 256 { 256 } else { gain_q8 };
        let d = if disp_boost_q8 < 256 {
            256
        } else {
            disp_boost_q8
        };
        let sensor_ev = mul_q8_round_u32(exposure_us, g);
        let ev_units = mul_q8_round_u32(sensor_ev, d);
        Self {
            ev_units,
            exposure_us,
            gain_q8: g,
            disp_boost_q8: d,
        }
    }

    /// Returns `true` when shutter has reached the hard `max_exposure_us` FPS ceiling.
    #[inline(always)]
    pub const fn is_fps_clamped(&self, config: &AeConfig) -> bool {
        self.exposure_us >= config.max_exposure_us
    }
}

impl Default for AeConfig {
    fn default() -> Self {
        Self::fps_60()
    }
}

impl AeConfig {
    /// Preset for locked 60 FPS streaming (`max_exposure_us = 15_500`, `FpsFirst`, up to `8×`
    /// analog gain and `2×` LUT display boost).
    pub const fn fps_60() -> Self {
        Self {
            min_exposure_us: 100,
            max_exposure_us: 15_500,
            max_gain_q8: 2048,
            max_disp_boost_q8: 512,
            target_luma: 112,
            deadband: 6,
            step_shift: 2,
            priority: AePriority::FpsFirst,
        }
    }

    /// Preset for locked 120 FPS streaming (`max_exposure_us = 8_000`, `FpsFirst`, up to `8×`
    /// analog gain and `2×` LUT display boost).
    pub const fn fps_120() -> Self {
        Self {
            min_exposure_us: 100,
            max_exposure_us: 8_000,
            max_gain_q8: 2048,
            max_disp_boost_q8: 512,
            target_luma: 112,
            deadband: 6,
            step_shift: 2,
            priority: AePriority::FpsFirst,
        }
    }

    /// Preset for minimum-noise 30 FPS capture (`max_exposure_us = 32_000`, `LowNoiseFirst`, up
    /// to `8×` analog gain and `2×` LUT display boost).
    pub const fn low_noise_30fps() -> Self {
        Self {
            min_exposure_us: 100,
            max_exposure_us: 32_000,
            max_gain_q8: 2048,
            max_disp_boost_q8: 512,
            target_luma: 112,
            deadband: 6,
            step_shift: 2,
            priority: AePriority::LowNoiseFirst,
        }
    }

    /// Builds an [`AePriority::FpsFirst`] policy whose hard shutter ceiling leaves ~6.25%
    /// frame-blanking headroom below `1_000_000 / target_fps` microseconds.
    pub const fn for_fps(target_fps: u32) -> Self {
        let fps = if target_fps == 0 { 1 } else { target_fps };
        let frame_us = 1_000_000 / fps;
        let max_exp = (frame_us * 15) >> 4;
        let max_exposure_us = if max_exp < 100 { 100 } else { max_exp };
        Self {
            min_exposure_us: 100,
            max_exposure_us,
            max_gain_q8: 2048,
            max_disp_boost_q8: 512,
            target_luma: 112,
            deadband: 6,
            step_shift: 2,
            priority: AePriority::FpsFirst,
        }
    }

    #[inline(always)]
    const fn normalized_bounds(&self) -> (u32, u32, u16, u16) {
        let min_exp = if self.min_exposure_us == 0 {
            1
        } else {
            self.min_exposure_us
        };
        let max_exp = if self.max_exposure_us < min_exp {
            min_exp
        } else {
            self.max_exposure_us
        };
        let max_gain = if self.max_gain_q8 < 256 {
            256
        } else {
            self.max_gain_q8
        };
        let max_disp = if self.max_disp_boost_q8 < 256 {
            256
        } else {
            self.max_disp_boost_q8
        };
        (min_exp, max_exp, max_gain, max_disp)
    }

    /// Minimum effective EV units (`min_exposure_us` at `1.0×` gain and `1.0×` display boost).
    pub const fn min_ev_units(&self) -> u32 {
        self.normalized_bounds().0
    }

    /// Maximum effective EV units (`max_exposure_us * max_gain_q8/256 * max_disp_boost_q8/256`).
    pub const fn max_ev_units(&self) -> u32 {
        let (_, max_exp, max_gain, max_disp) = self.normalized_bounds();
        let max_sensor_ev = mul_q8_round_u32(max_exp, max_gain);
        mul_q8_round_u32(max_sensor_ev, max_disp)
    }

    /// Splits a unified `ev_units` target into `(exposure_us, gain_q8, disp_boost_q8)` according
    /// to `self.priority` while strictly honoring `min_exposure_us..=max_exposure_us`,
    /// `256..=max_gain_q8`, and `256..=max_disp_boost_q8`.
    ///
    /// Monotonic across every transition boundary; pure `#![no_std]`, zero floats, zero 64-bit
    /// division, zero allocation, zero `unsafe`.
    pub const fn split_ev(&self, ev_units: u32) -> AeDecision {
        let (min_exp, max_exp, max_gain, max_disp) = self.normalized_bounds();
        let max_sensor_ev = mul_q8_round_u32(max_exp, max_gain);
        let max_ev = mul_q8_round_u32(max_sensor_ev, max_disp);
        let ev = clamp_u32(ev_units, min_exp, max_ev);

        let (exposure_us, gain_q8, disp_boost_q8) = match self.priority {
            AePriority::LowNoiseFirst => {
                if ev <= max_exp {
                    (ev, 256, 256)
                } else if ev <= max_sensor_ev {
                    let g =
                        clamp_u32(mul_div_round_u32(ev, 256, max_exp), 256, max_gain as u32) as u16;
                    (max_exp, g, 256)
                } else {
                    let d = clamp_u32(
                        mul_div_round_u32(ev, 256, max_sensor_ev),
                        256,
                        max_disp as u32,
                    ) as u16;
                    (max_exp, max_gain, d)
                }
            }
            AePriority::FpsFirst => {
                let knee_exp = clamp_u32(max_exp >> 1, min_exp, max_exp);
                let early_gain = clamp_u16(512, 256, max_gain);
                let ev_knee_gain = mul_q8_round_u32(knee_exp, early_gain);
                let ev_max_exp_early_gain = mul_q8_round_u32(max_exp, early_gain);

                if ev <= knee_exp {
                    (ev, 256, 256)
                } else if ev <= ev_knee_gain {
                    let g = clamp_u32(mul_div_round_u32(ev, 256, knee_exp), 256, early_gain as u32)
                        as u16;
                    (knee_exp, g, 256)
                } else if ev <= ev_max_exp_early_gain {
                    let exp = clamp_u32(
                        mul_div_round_u32(ev, 256, early_gain as u32),
                        knee_exp,
                        max_exp,
                    );
                    (exp, early_gain, 256)
                } else if ev <= max_sensor_ev {
                    let g = clamp_u32(
                        mul_div_round_u32(ev, 256, max_exp),
                        early_gain as u32,
                        max_gain as u32,
                    ) as u16;
                    (max_exp, g, 256)
                } else {
                    let d = clamp_u32(
                        mul_div_round_u32(ev, 256, max_sensor_ev),
                        256,
                        max_disp as u32,
                    ) as u16;
                    (max_exp, max_gain, d)
                }
            }
        };

        AeDecision {
            ev_units: ev,
            exposure_us,
            gain_q8,
            disp_boost_q8,
        }
    }

    /// Runs one damped proportional AE control step from `current_ev_units` and observed
    /// `mean_luma`, returning the next [`AeDecision`].
    pub const fn step(&self, current_ev_units: u32, mean_luma: u8) -> AeDecision {
        let min_ev = self.min_ev_units();
        let max_ev = self.max_ev_units();
        let next_ev = compute_ae_exposure_step(
            current_ev_units,
            mean_luma,
            self.target_luma,
            self.deadband,
            min_ev,
            max_ev,
            self.step_shift,
        );
        self.split_ev(next_ev)
    }

    /// Convenience wrapper stepping directly from the previous [`AeDecision`].
    #[inline(always)]
    pub const fn step_from_decision(&self, current: AeDecision, mean_luma: u8) -> AeDecision {
        self.step(current.ev_units, mean_luma)
    }

    /// Convenience wrapper stepping directly from [`BayerStats`].
    #[inline(always)]
    pub const fn step_from_stats(&self, current_ev_units: u32, stats: &BayerStats) -> AeDecision {
        self.step(current_ev_units, stats.mean_luma())
    }

    /// Convenience wrapper stepping directly from [`LumaStats`].
    #[inline(always)]
    pub const fn step_from_luma_stats(
        &self,
        current_ev_units: u32,
        stats: &LumaStats,
    ) -> AeDecision {
        self.step(current_ev_units, stats.mean())
    }
}

/// Free-function equivalent of [`AeConfig::step`]: advances auto-exposure by one damped
/// proportional step under `config` and returns [`AeDecision`].
#[inline(always)]
pub const fn compute_ae_decision(
    current_ev_units: u32,
    mean_luma: u8,
    config: &AeConfig,
) -> AeDecision {
    config.step(current_ev_units, mean_luma)
}

/// Computes pure-integer gray-world white-balance gains `[r_gain_q8, g_gain_q8, b_gain_q8]` in Q8
/// fixed point (`256 == 1.0×`), zero floating point.
///
/// Equalizes all three channels toward the brightness-preserving gray mean
/// `(mean_r + mean_g + mean_b) / 3` using exact 64-bit sums from [`BayerStats`] (accounting for
/// `count_g == 2 * count_r`), then clamps each gain to `[min_gain_q8, max_gain_q8]`.
///
/// Returns `[unity, unity, unity]` (where `unity = clamp(256, min_gain_q8, max_gain_q8)`) when
/// `stats` is empty or completely dark (`sum_r == 0 && sum_g == 0 && sum_b == 0`).
pub const fn compute_gray_world_gains_q8(
    stats: &BayerStats,
    min_gain_q8: u16,
    max_gain_q8: u16,
) -> [u16; 3] {
    let hi = if max_gain_q8 < min_gain_q8 {
        min_gain_q8
    } else {
        max_gain_q8
    };
    let unity = clamp_u16(256, min_gain_q8, hi);
    if stats.count_r == 0 || stats.count_g == 0 || stats.count_b == 0 {
        return [unity, unity, unity];
    }

    // Channel means in Q8 (range 0..=65280), computed with pure 32-bit `divu` (zero `__udivdi3`).
    let mean_r_q8 = div_u64_32bit(stats.sum_r << 8, stats.count_r as u64);
    let mean_g_q8 = div_u64_32bit(stats.sum_g << 8, stats.count_g as u64);
    let mean_b_q8 = div_u64_32bit(stats.sum_b << 8, stats.count_b as u64);
    let gray_q8 = (mean_r_q8 + mean_g_q8 + mean_b_q8 + 1) / 3;
    if gray_q8 == 0 {
        return [unity, unity, unity];
    }

    const fn channel_gain(gray_q8: u32, mean_q8: u32, lo: u16, hi: u16) -> u16 {
        if mean_q8 == 0 {
            return hi;
        }
        let raw = ((gray_q8 << 8) + (mean_q8 >> 1)) / mean_q8;
        clamp_u32(raw, lo as u32, hi as u32) as u16
    }

    [
        channel_gain(gray_q8, mean_r_q8, min_gain_q8, hi),
        channel_gain(gray_q8, mean_g_q8, min_gain_q8, hi),
        channel_gain(gray_q8, mean_b_q8, min_gain_q8, hi),
    ]
}

/// Builds a 256-entry 8-bit gain lookup table from a Q8 fixed-point gain (`256 == 1.0×`), pure
/// integer with rounding and saturation (`0..=255`).
pub const fn build_gain_lut_q8(gain_q8: u16) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        lut[i] = gain_q8_u8(i as u8, gain_q8);
        i += 1;
    }
    lut
}

/// Applies a 256-entry 8-bit LUT to one `R8` luma row (`dst[x] = lut[src[x]]`), 4 pixels per
/// 32-bit store, zero `unsafe`. `src` and `dst` must hold at least `width` bytes.
pub fn apply_luma_lut_r8_row(src: &[u8], dst: &mut [u8], width: usize, lut: &[u8; 256]) {
    let src = &src[..width];
    let dst = &mut dst[..width];

    let (src_quads, src_tail) = src.as_chunks::<4>();
    let (dst_quads, dst_tail) = dst.as_chunks_mut::<4>();

    for (d, s) in dst_quads.iter_mut().zip(src_quads) {
        *d = [
            lut[s[0] as usize],
            lut[s[1] as usize],
            lut[s[2] as usize],
            lut[s[3] as usize],
        ];
    }
    for (d, &s) in dst_tail.iter_mut().zip(src_tail) {
        *d = lut[s as usize];
    }
}

/// Applies a 256-entry 8-bit LUT in place to one `R8` luma row (`row[x] = lut[row[x]]`), 4 pixels
/// per step, zero `unsafe`. `row` must hold at least `width` bytes.
pub fn apply_luma_lut_r8_in_place_row(row: &mut [u8], width: usize, lut: &[u8; 256]) {
    let row = &mut row[..width];
    let (quads, tail) = row.as_chunks_mut::<4>();
    for q in quads {
        *q = [
            lut[q[0] as usize],
            lut[q[1] as usize],
            lut[q[2] as usize],
            lut[q[3] as usize],
        ];
    }
    for px in tail {
        *px = lut[*px as usize];
    }
}

/// Row-band helper: applies a 256-entry 8-bit LUT to `R8` rows `y_range` (`src` → `dst_band`).
/// `dst_band` covers only rows `y_range` (row `y` written at `(y - y_range.start) * dst_stride`).
pub fn apply_luma_lut_r8_band(
    src: &[u8],
    src_stride: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    width: usize,
    lut: &[u8; 256],
    y_range: Range<usize>,
) {
    let start = y_range.start;
    for y in y_range {
        let s = &src[y * src_stride..];
        let d = &mut dst_band[(y - start) * dst_stride..];
        apply_luma_lut_r8_row(s, d, width, lut);
    }
}

/// Row-band helper: applies a 256-entry 8-bit LUT in place to `R8` band `band` covering `rows`
/// rows with stride `stride`.
pub fn apply_luma_lut_r8_in_place_band(
    band: &mut [u8],
    stride: usize,
    width: usize,
    lut: &[u8; 256],
    rows: usize,
) {
    for y in 0..rows {
        let row = &mut band[y * stride..];
        apply_luma_lut_r8_in_place_row(row, width, lut);
    }
}

/// Integer AE metering statistics accumulated from an 8-bit `R8` luma/grayscale image.
///
/// Band workers accumulate independent [`LumaStats`] values and combine them with
/// [`LumaStats::merge`] (exact associative/commutative reduction, zero allocation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LumaStats {
    pub sum: u64,
    pub count: u32,
    /// Number of sampled pixels `>= clip_threshold`.
    pub clipped_high: u32,
    /// Minimum pixel value observed (`u8::MAX` when empty).
    pub min: u8,
    /// Maximum pixel value observed (`0` when empty).
    pub max: u8,
}

impl Default for LumaStats {
    fn default() -> Self {
        Self::empty()
    }
}

impl LumaStats {
    /// Identity element for [`Self::merge`].
    pub const fn empty() -> Self {
        Self {
            sum: 0,
            count: 0,
            clipped_high: 0,
            min: u8::MAX,
            max: 0,
        }
    }

    /// Returns `true` if no samples were accumulated.
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Merges `other` into `self` in place (for N-core band reduction).
    pub fn merge(&mut self, other: &Self) {
        *self = self.merged(*other);
    }

    /// Returns the combined statistics of `self` and `other`.
    pub const fn merged(self, other: Self) -> Self {
        Self {
            sum: self.sum + other.sum,
            count: self.count + other.count,
            clipped_high: self.clipped_high + other.clipped_high,
            min: if other.min < self.min {
                other.min
            } else {
                self.min
            },
            max: if other.max > self.max {
                other.max
            } else {
                self.max
            },
        }
    }

    /// Rounded integer mean luma (`0` when empty), ready to feed [`compute_ae_exposure_step`].
    pub const fn mean(&self) -> u8 {
        mean_u8_32bit(self.sum, self.count as u64)
    }
}

/// Accumulates four `R8` samples packed in `w = [p0, p1, p2, p3]` into 16-bit-lane SWAR
/// accumulators (safe for up to 128 calls before folding).
#[inline(always)]
fn accum_four_luma_swar(
    bytes: [u8; 4],
    clip_bias: u32,
    acc_lo: &mut u32,
    acc_hi: &mut u32,
    acc_clip: &mut u32,
    min_v: &mut u8,
    max_v: &mut u8,
) {
    const MASK: u32 = 0x00FF_00FF;
    const CLIP_BIT: u32 = 0x0100_0100;

    let w = u32::from_le_bytes(bytes);
    let lo = w & MASK;
    let hi = (w >> 8) & MASK;
    *acc_lo = acc_lo.wrapping_add(lo);
    *acc_hi = acc_hi.wrapping_add(hi);

    let c2 =
        (lo.wrapping_add(clip_bias) & CLIP_BIT).wrapping_add(hi.wrapping_add(clip_bias) & CLIP_BIT);
    *acc_clip = acc_clip.wrapping_add(c2 >> 8);

    let mn01 = bytes[0].min(bytes[1]);
    let mn23 = bytes[2].min(bytes[3]);
    let mx01 = bytes[0].max(bytes[1]);
    let mx23 = bytes[2].max(bytes[3]);
    *min_v = (*min_v).min(mn01.min(mn23));
    *max_v = (*max_v).max(mx01.max(mx23));
}

/// Single-pass `#![no_std]` 32-bit SWAR AE statistics over `R8` luma rows `y_range`.
///
/// Samples rows `y` in `y_range` with `y % step_y == 0` (`step_y = row_step.max(1)`) and columns
/// `x = 0, step_x, 2 * step_x, ... < width` (`step_x = col_step.max(1)`).
///
/// Because row selection aligns to `y % step_y == 0`, partitioning `0..height` at **any** split
/// points (even odd ones) and reducing with [`LumaStats::merge`] produces bit-exact identical
/// results to running over `0..height`. Uses 32-bit SWAR 4-pixel-per-step accumulation for
/// `col_step <= 1`, `col_step == 2`, and `col_step == 4`. Zero floating point, zero allocation,
/// zero `unsafe`.
pub fn luma_stats_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step: usize,
    clip_threshold: u8,
) -> LumaStats {
    if width == 0 || y_range.is_empty() {
        return LumaStats::empty();
    }
    let step_y = row_step.max(1);
    let step_x = col_step.max(1);
    let first_y = y_range.start.div_ceil(step_y) * step_y;
    if first_y >= y_range.end {
        return LumaStats::empty();
    }

    let mut sum = 0u64;
    let mut clipped_high = 0u32;
    let mut count = 0u32;
    let mut min_v = u8::MAX;
    let mut max_v = 0u8;

    let bias = 256u32 - clip_threshold as u32;
    let clip_bias = bias | (bias << 16);
    let per_row = width.div_ceil(step_x) as u32;

    let mut y = first_y;
    while y < y_range.end {
        let row = &src[y * src_stride..y * src_stride + width];
        match step_x {
            1 => {
                let (words, tail) = row.as_chunks::<4>();
                for blk in words.chunks(128) {
                    let mut acc_lo = 0u32;
                    let mut acc_hi = 0u32;
                    let mut acc_clip = 0u32;
                    let mut b_min = min_v;
                    let mut b_max = max_v;
                    for &w in blk {
                        accum_four_luma_swar(
                            w,
                            clip_bias,
                            &mut acc_lo,
                            &mut acc_hi,
                            &mut acc_clip,
                            &mut b_min,
                            &mut b_max,
                        );
                    }
                    min_v = b_min;
                    max_v = b_max;
                    sum += fold_u16_lanes(acc_lo) + fold_u16_lanes(acc_hi);
                    clipped_high += fold_u16_lanes(acc_clip) as u32;
                }
                for &px in tail {
                    sum += px as u64;
                    clipped_high += u32::from(px >= clip_threshold);
                    if px < min_v {
                        min_v = px;
                    }
                    if px > max_v {
                        max_v = px;
                    }
                }
            }
            2 => {
                let (octs, tail) = row.as_chunks::<8>();
                for blk in octs.chunks(128) {
                    let mut acc_lo = 0u32;
                    let mut acc_hi = 0u32;
                    let mut acc_clip = 0u32;
                    for o in blk {
                        accum_four_luma_swar(
                            [o[0], o[2], o[4], o[6]],
                            clip_bias,
                            &mut acc_lo,
                            &mut acc_hi,
                            &mut acc_clip,
                            &mut min_v,
                            &mut max_v,
                        );
                    }
                    sum += fold_u16_lanes(acc_lo) + fold_u16_lanes(acc_hi);
                    clipped_high += fold_u16_lanes(acc_clip) as u32;
                }
                let mut tx = 0usize;
                while tx < tail.len() {
                    let px = tail[tx];
                    sum += px as u64;
                    clipped_high += u32::from(px >= clip_threshold);
                    if px < min_v {
                        min_v = px;
                    }
                    if px > max_v {
                        max_v = px;
                    }
                    tx += 2;
                }
            }
            4 => {
                let (chunks16, tail) = row.as_chunks::<16>();
                for blk in chunks16.chunks(128) {
                    let mut acc_lo = 0u32;
                    let mut acc_hi = 0u32;
                    let mut acc_clip = 0u32;
                    for c in blk {
                        accum_four_luma_swar(
                            [c[0], c[4], c[8], c[12]],
                            clip_bias,
                            &mut acc_lo,
                            &mut acc_hi,
                            &mut acc_clip,
                            &mut min_v,
                            &mut max_v,
                        );
                    }
                    sum += fold_u16_lanes(acc_lo) + fold_u16_lanes(acc_hi);
                    clipped_high += fold_u16_lanes(acc_clip) as u32;
                }
                let mut tx = 0usize;
                while tx < tail.len() {
                    let px = tail[tx];
                    sum += px as u64;
                    clipped_high += u32::from(px >= clip_threshold);
                    if px < min_v {
                        min_v = px;
                    }
                    if px > max_v {
                        max_v = px;
                    }
                    tx += 4;
                }
            }
            _ => {
                let mut x = 0usize;
                while x < width {
                    let px = row[x];
                    sum += px as u64;
                    clipped_high += u32::from(px >= clip_threshold);
                    if px < min_v {
                        min_v = px;
                    }
                    if px > max_v {
                        max_v = px;
                    }
                    x += step_x;
                }
            }
        }
        count += per_row;
        y += step_y;
    }

    LumaStats {
        sum,
        count,
        clipped_high,
        min: min_v,
        max: max_v,
    }
}

/// 256-bin integer `R8` luma histogram (`1 KiB` stack footprint, zero heap, zero `unsafe`).
///
/// Band workers accumulate independent [`Histogram256`] instances with [`histogram_r8_band`] and
/// combine them with [`Histogram256::merge`] (exact associative/commutative N-core reduction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Histogram256 {
    pub bins: [u32; 256],
    pub total: u32,
}

impl Default for Histogram256 {
    fn default() -> Self {
        Self::empty()
    }
}

impl Histogram256 {
    /// Identity element for [`Self::merge`].
    pub const fn empty() -> Self {
        Self {
            bins: [0u32; 256],
            total: 0,
        }
    }

    /// Returns `true` if no pixels were accumulated.
    pub const fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// Merges `other` into `self` in place (for N-core band reduction).
    pub fn merge(&mut self, other: &Self) {
        for (d, &s) in self.bins.iter_mut().zip(&other.bins) {
            *d = d.saturating_add(s);
        }
        self.total = self.total.saturating_add(other.total);
    }

    /// Returns the combined histogram of `self` and `other`.
    pub const fn merged(mut self, other: &Self) -> Self {
        let mut i = 0usize;
        while i < 256 {
            self.bins[i] = self.bins[i].saturating_add(other.bins[i]);
            i += 1;
        }
        self.total = self.total.saturating_add(other.total);
        self
    }

    /// Lowest luma value with non-zero count (`u8::MAX` when empty).
    pub const fn min_luma(&self) -> u8 {
        if self.total == 0 {
            return u8::MAX;
        }
        let mut i = 0usize;
        while i < 256 {
            if self.bins[i] > 0 {
                return i as u8;
            }
            i += 1;
        }
        u8::MAX
    }

    /// Highest luma value with non-zero count (`0` when empty).
    pub const fn max_luma(&self) -> u8 {
        if self.total == 0 {
            return 0;
        }
        let mut i = 255usize;
        loop {
            if self.bins[i] > 0 {
                return i as u8;
            }
            if i == 0 {
                break;
            }
            i -= 1;
        }
        0
    }

    /// Exact rounded integer mean luma (`0` when empty), zero 64-bit division.
    pub const fn mean_luma(&self) -> u8 {
        if self.total == 0 {
            return 0;
        }
        let mut sum = 0u64;
        let mut i = 0usize;
        while i < 256 {
            sum += (i as u64) * (self.bins[i] as u64);
            i += 1;
        }
        mean_u8_32bit(sum, self.total as u64)
    }

    /// Pure-integer `pct`-th percentile luma (`pct` clamped to `0..=100`, `0` when empty).
    ///
    /// - `pct == 0` returns [`Self::min_luma`].
    /// - `pct >= 100` returns [`Self::max_luma`].
    /// - `1 <= pct <= 99` returns the smallest luma `v` whose cumulative count `>= ceil(total *
    ///   pct / 100)`, computed with pure 32-bit arithmetic (overflow-safe for all `u32` `total`,
    ///   zero `__udivdi3`, zero floats).
    pub const fn percentile_luma(&self, pct: u8) -> u8 {
        if self.total == 0 {
            return 0;
        }
        if pct == 0 {
            return self.min_luma();
        }
        if pct >= 100 {
            return self.max_luma();
        }
        let p = pct as u32;
        // Exact ceil(total * p / 100) using pure 32-bit arithmetic (zero overflow for all u32).
        let q = self.total / 100;
        let r = self.total % 100;
        let target = q * p + (r * p).div_ceil(100);
        let target = if target == 0 { 1 } else { target };

        let mut cum = 0u32;
        let mut i = 0usize;
        while i < 256 {
            cum = cum.saturating_add(self.bins[i]);
            if cum >= target {
                return i as u8;
            }
            i += 1;
        }
        255
    }

    /// Builds a 256-entry contrast-stretch `R8` LUT mapping `[p(lo_pct), p(hi_pct)]` linearly to
    /// `[0, 255]` (with saturation outside the percentile window and pure 32-bit rounded integer
    /// division), ready to feed [`apply_luma_lut_r8_band`] / [`apply_luma_lut_r8_in_place_band`].
    ///
    /// Returns the identity LUT `[0, 1, ..., 255]` when the histogram is empty or `p(hi_pct) <=
    /// p(lo_pct)` (flat scene or invalid percentile window).
    pub const fn build_contrast_stretch_lut_r8(&self, lo_pct: u8, hi_pct: u8) -> [u8; 256] {
        let mut lut = [0u8; 256];
        if self.total == 0 || lo_pct >= hi_pct {
            let mut i = 0usize;
            while i < 256 {
                lut[i] = i as u8;
                i += 1;
            }
            return lut;
        }
        let lo = self.percentile_luma(lo_pct);
        let hi = self.percentile_luma(hi_pct);
        if hi <= lo {
            let mut i = 0usize;
            while i < 256 {
                lut[i] = i as u8;
                i += 1;
            }
            return lut;
        }
        let span = (hi - lo) as u32;
        let half = span >> 1;
        let mut i = 0usize;
        while i < 256 {
            let v = i as u8;
            lut[i] = if v <= lo {
                0
            } else if v >= hi {
                255
            } else {
                (((v - lo) as u32 * 255 + half) / span) as u8
            };
            i += 1;
        }
        lut
    }

    /// Downsamples the 256 histogram bins into `N` contiguous summed buckets (e.g. `N = 16` or
    /// `N = 32` for [`crate::mcu::draw_bar_chart_rgb565`]), pure `const fn`, zero allocation.
    pub const fn downsample_bins<const N: usize>(&self) -> [u32; N] {
        let mut out = [0u32; N];
        if N == 0 {
            return out;
        }
        let mut i = 0usize;
        while i < 256 {
            let bucket = (i * N) >> 8;
            out[bucket] = out[bucket].saturating_add(self.bins[i]);
            i += 1;
        }
        out
    }

    /// Computes Otsu's optimal global binarization threshold (`0..=254`, `0` when empty or flat)
    /// maximizing between-class variance, using pure integer Q8 means and 32×32→64 widening
    /// products (zero floats, zero `__udivdi3`, zero `__muldi3`, zero allocation).
    #[inline(always)]
    pub const fn otsu_threshold(&self) -> u8 {
        r8_otsu_threshold(&self.bins)
    }
}

/// Pure 32-bit rounded Q8 mean `round((sum << 8) / count)` (`0..=65280`), zero `__udivdi3`.
#[inline(always)]
const fn mean_q8_32bit(sum: u64, count: u32) -> u32 {
    if count == 0 {
        return 0;
    }
    let mut n = sum << 8;
    let mut d = count;
    while n + ((d as u64) >> 1) > u32::MAX as u64 && d > 1 {
        n >>= 1;
        d >>= 1;
    }
    if n + ((d as u64) >> 1) > u32::MAX as u64 {
        return 255 << 8;
    }
    ((n as u32) + (d >> 1)) / d
}

/// Pure-integer Otsu binarization threshold over a 256-bin `R8` luma histogram (`0..=254`, `0`
/// when empty or single-valued).
///
/// Maximizes `w0 * w1 * (mu1 - mu0)^2` using rounded Q8 class means (pure 32-bit shift-and-divide,
/// zero `__udivdi3`) and 32×32→64 widening products (zero `__muldi3`, zero floats, zero
/// allocation). Matches floating-point Otsu within `< 0.02%` relative between-class variance across
/// arbitrary image sizes up to `u32::MAX` pixels.
pub const fn r8_otsu_threshold(bins: &[u32; 256]) -> u8 {
    let mut total = 0u32;
    let mut sum_total = 0u64;
    let mut i = 0usize;
    while i < 256 {
        let c = bins[i];
        total = total.saturating_add(c);
        sum_total += (i as u32 as u64) * (c as u64);
        i += 1;
    }
    if total == 0 {
        return 0;
    }

    let mut w_shift = 0u32;
    let mut tmp = total;
    while tmp > 32767 {
        tmp >>= 1;
        w_shift += 1;
    }
    let half_w = if w_shift > 0 {
        1u32 << (w_shift - 1)
    } else {
        0
    };

    let mut w0 = 0u32;
    let mut s0 = 0u64;
    let mut best_t = 0u8;
    let mut best_score = 0u64;

    let mut t = 0usize;
    while t < 255 {
        let c = bins[t];
        w0 = w0.saturating_add(c);
        if w0 == 0 {
            t += 1;
            continue;
        }
        let w1 = total - w0;
        if w1 == 0 {
            break;
        }
        s0 += (t as u32 as u64) * (c as u64);
        let m0 = mean_q8_32bit(s0, w0);
        let m1 = mean_q8_32bit(sum_total - s0, w1);
        let dmu = m1.saturating_sub(m0);
        let dmu2 = dmu * dmu;
        let w0_s = w0.saturating_add(half_w) >> w_shift;
        let w1_s = w1.saturating_add(half_w) >> w_shift;
        let w_prod = w0_s * w1_s;
        let score = (w_prod as u64) * (dmu2 as u64);
        if score > best_score {
            best_score = score;
            best_t = t as u8;
        }
        t += 1;
    }

    best_t
}

/// Full-frame 4-pixel-aligned 32-bit SWAR 256-bin `R8` histogram helper (convenience wrapper over
/// [`histogram_r8_band`] with `row_step = 1`, `col_step = 1`, `y_range = 0..height`).
#[inline(always)]
pub fn r8_histogram_256(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
) -> Histogram256 {
    histogram_r8_band(src, src_stride, width, 0..height, 1, 1)
}

/// Pure-integer Otsu automatic global thresholding directly on an `R8` image (or strided ROI)
/// using a 1 KiB `[u32; 256]` stack histogram and [`r8_otsu_threshold`] (`0..=254`, `0` when
/// empty or uniform).
///
/// Accumulates the 256-bin histogram in 4-pixel unrolled steps with zero byte stores (`sb = 0` on
/// RV32), zero floats, zero 64-bit division, zero heap allocation, and zero `unsafe`.
pub fn r8_otsu_threshold_image(src: &[u8], src_stride: usize, width: usize, height: usize) -> u8 {
    if width == 0 || height == 0 {
        return 0;
    }
    assert!(
        src_stride >= width && src.len() >= (height - 1) * src_stride + width,
        "src len {} / stride {src_stride} too small for {width}x{height}",
        src.len()
    );

    let mut bins = [0u32; 256];
    for y in 0..height {
        let row = &src[y * src_stride..y * src_stride + width];
        let (quads, tail) = row.as_chunks::<4>();
        for q in quads {
            bins[q[0] as usize] += 1;
            bins[q[1] as usize] += 1;
            bins[q[2] as usize] += 1;
            bins[q[3] as usize] += 1;
        }
        for &b in tail {
            bins[b as usize] += 1;
        }
    }
    r8_otsu_threshold(&bins)
}

/// Convenience wrapper for [`Histogram256::build_contrast_stretch_lut_r8`]: builds a 256-entry
/// pure-integer contrast-stretch `R8` LUT from `hist` percentiles `(lo_pct, hi_pct)`.
pub const fn build_contrast_stretch_lut_r8(
    hist: &Histogram256,
    lo_pct: u8,
    hi_pct: u8,
) -> [u8; 256] {
    hist.build_contrast_stretch_lut_r8(lo_pct, hi_pct)
}

/// Single-pass `#![no_std]` 4-pixel-aligned 32-bit SWAR 256-bin `R8` histogram over rows `y_range`.
///
/// Samples rows `y` in `y_range` with `y % step_y == 0` (`step_y = row_step.max(1)`) and columns
/// `x = 0, step_x, 2 * step_x, ... < width` (`step_x = col_step.max(1)`).
///
/// Partitioning `0..height` at **any** split points (including odd ones) and reducing with
/// [`Histogram256::merge`] produces bit-exact identical bins and totals to running over
/// `0..height`. Uses 4-pixel 32-bit word loads with masked bin indices (zero bounds checks in the
/// inner loop) for `col_step <= 1`, `col_step == 2`, and `col_step == 4`. Zero floats, zero
/// allocation, zero `unsafe`.
pub fn histogram_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step: usize,
) -> Histogram256 {
    if width == 0 || y_range.is_empty() {
        return Histogram256::empty();
    }
    let step_y = row_step.max(1);
    let step_x = col_step.max(1);
    let first_y = y_range.start.div_ceil(step_y) * step_y;
    if first_y >= y_range.end {
        return Histogram256::empty();
    }

    let mut bins = [0u32; 256];
    let mut total = 0u32;
    let per_row = width.div_ceil(step_x) as u32;

    let mut y = first_y;
    while y < y_range.end {
        let row = &src[y * src_stride..y * src_stride + width];
        match step_x {
            1 => {
                let (words, tail) = row.as_chunks::<4>();
                for chunk in words {
                    let w = u32::from_le_bytes(*chunk);
                    bins[(w & 0xFF) as usize] += 1;
                    bins[((w >> 8) & 0xFF) as usize] += 1;
                    bins[((w >> 16) & 0xFF) as usize] += 1;
                    bins[(w >> 24) as usize] += 1;
                }
                for &px in tail {
                    bins[px as usize] += 1;
                }
            }
            2 => {
                let (words, tail) = row.as_chunks::<4>();
                for chunk in words {
                    let w = u32::from_le_bytes(*chunk);
                    bins[(w & 0xFF) as usize] += 1;
                    bins[((w >> 16) & 0xFF) as usize] += 1;
                }
                let mut tx = 0usize;
                while tx < tail.len() {
                    bins[tail[tx] as usize] += 1;
                    tx += 2;
                }
            }
            4 => {
                let (words, tail) = row.as_chunks::<4>();
                for chunk in words {
                    bins[chunk[0] as usize] += 1;
                }
                if let Some(&px) = tail.first() {
                    bins[px as usize] += 1;
                }
            }
            _ => {
                let mut x = 0usize;
                while x < width {
                    bins[row[x] as usize] += 1;
                    x += step_x;
                }
            }
        }
        total = total.saturating_add(per_row);
        y += step_y;
    }

    Histogram256 { bins, total }
}

/// Frame-difference motion detection summary accumulated by [`motion_diff_r8_band`].
///
/// Band workers accumulate independent [`MotionDiff`] values and combine them bit-exactly with
/// [`MotionDiff::merge`] (exact associative/commutative N-core reduction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionDiff {
    /// Count of pixels where `|curr - prev| > threshold`.
    pub changed_pixels: u32,
    /// Sum of `|curr - prev|` over all changed pixels (`|curr - prev| > threshold`).
    /// When `threshold == 0`, equals the exact full-frame sum of absolute differences (SAD).
    pub sum_abs_diff: u32,
    /// Tight full-frame bounding box of all changed pixels (`None` when `changed_pixels == 0`).
    pub bbox: Option<CanvasRect>,
}

impl Default for MotionDiff {
    fn default() -> Self {
        Self::empty()
    }
}

impl MotionDiff {
    /// Identity element for [`Self::merge`].
    pub const fn empty() -> Self {
        Self {
            changed_pixels: 0,
            sum_abs_diff: 0,
            bbox: None,
        }
    }

    /// Returns `true` if no pixels exceeded the motion threshold.
    pub const fn is_empty(&self) -> bool {
        self.changed_pixels == 0
    }

    /// Merges `other` into `self` in place (for N-core band reduction).
    pub fn merge(&mut self, other: &Self) {
        *self = self.merged(*other);
    }

    /// Returns the combined motion summary of `self` and `other`.
    pub const fn merged(self, other: Self) -> Self {
        Self {
            changed_pixels: self.changed_pixels.saturating_add(other.changed_pixels),
            sum_abs_diff: self.sum_abs_diff.saturating_add(other.sum_abs_diff),
            bbox: CanvasRect::union_opt(self.bbox, other.bbox),
        }
    }
}

/// Single-pass `#![no_std]` 32-bit SWAR frame-difference motion detector over `R8` luma rows
/// `y_range`.
///
/// Loads 4 pixels per aligned `u32` word, skips identical 4-pixel words in 1 compare, rejects
/// sub-threshold noise across all 4 lanes simultaneously via branchless 16-bit-lane SWAR
/// (`|a - b| <= threshold`), and accumulates `changed_pixels`, `sum_abs_diff` (over changed
/// pixels), and the tight full-frame `bbox: Option<CanvasRect>`.
///
/// Partitioning `0..height` at any split points and combining with [`MotionDiff::merge`] produces
/// bit-exact identical results to running over `0..height`. Zero floats, zero allocation, zero
/// `unsafe`.
#[allow(clippy::too_many_arguments)]
pub fn motion_diff_r8_band(
    prev: &[u8],
    prev_stride: usize,
    curr: &[u8],
    curr_stride: usize,
    width: usize,
    y_range: Range<usize>,
    threshold: u8,
) -> MotionDiff {
    if width == 0 || y_range.is_empty() {
        return MotionDiff::empty();
    }

    // For lanes a, b in 0..=255 and t in 0..=255:
    //   v = a + (512 + t) - b  is in [257, 1022] (fits in 10 bits, zero cross-lane borrow/carry).
    //   bit 9 (0x0200) is 1 iff v >= 512 iff b - a <= t.
    // Checking both (a + bias - b) & (b + bias - a) against 0x0200_0200 tests |a - b| <= t for
    // two 16-bit lanes in parallel with zero branches.
    const MASK_EVEN: u32 = 0x00FF_00FF;
    const BIT9_PAIR: u32 = 0x0200_0200;
    let bias_lane = 512u32 + threshold as u32;
    let bias = bias_lane | (bias_lane << 16);

    let mut changed_pixels = 0u32;
    let mut sum_abs_diff = 0u32;
    let mut has_any = false;
    let mut min_x = width;
    let mut max_x = 0usize;
    let mut min_y = 0usize;
    let mut max_y = 0usize;

    for y in y_range {
        let p_row = &prev[y * prev_stride..y * prev_stride + width];
        let c_row = &curr[y * curr_stride..y * curr_stride + width];
        let (p_words, p_tail) = p_row.as_chunks::<4>();
        let (c_words, c_tail) = c_row.as_chunks::<4>();

        let mut row_any = false;
        let mut row_min_x = width;
        let mut row_max_x = 0usize;

        for (wi, (pw_b, cw_b)) in p_words.iter().zip(c_words).enumerate() {
            let pw = u32::from_le_bytes(*pw_b);
            let cw = u32::from_le_bytes(*cw_b);
            if pw == cw {
                continue;
            }
            let ea = pw & MASK_EVEN;
            let eb = cw & MASK_EVEN;
            let oa = (pw >> 8) & MASK_EVEN;
            let ob = (cw >> 8) & MASK_EVEN;
            let ok_e =
                (ea.wrapping_add(bias).wrapping_sub(eb)) & (eb.wrapping_add(bias).wrapping_sub(ea));
            let ok_o =
                (oa.wrapping_add(bias).wrapping_sub(ob)) & (ob.wrapping_add(bias).wrapping_sub(oa));
            if ((ok_e & ok_o) & BIT9_PAIR) == BIT9_PAIR {
                continue;
            }

            let base_x = wi * 4;
            for k in 0..4 {
                let d = pw_b[k].abs_diff(cw_b[k]);
                if d > threshold {
                    changed_pixels = changed_pixels.saturating_add(1);
                    sum_abs_diff = sum_abs_diff.saturating_add(d as u32);
                    let px = base_x + k;
                    if !row_any {
                        row_any = true;
                        row_min_x = px;
                    }
                    row_max_x = px;
                }
            }
        }

        let tail_base = p_words.len() * 4;
        for (k, (&p, &c)) in p_tail.iter().zip(c_tail).enumerate() {
            let d = p.abs_diff(c);
            if d > threshold {
                changed_pixels = changed_pixels.saturating_add(1);
                sum_abs_diff = sum_abs_diff.saturating_add(d as u32);
                let px = tail_base + k;
                if !row_any {
                    row_any = true;
                    row_min_x = px;
                }
                row_max_x = px;
            }
        }

        if row_any {
            if !has_any {
                has_any = true;
                min_y = y;
                max_y = y;
                min_x = row_min_x;
                max_x = row_max_x;
            } else {
                max_y = y;
                if row_min_x < min_x {
                    min_x = row_min_x;
                }
                if row_max_x > max_x {
                    max_x = row_max_x;
                }
            }
        }
    }

    MotionDiff {
        changed_pixels,
        sum_abs_diff,
        bbox: if has_any {
            Some(CanvasRect::new(
                min_x,
                min_y,
                max_x - min_x + 1,
                max_y - min_y + 1,
            ))
        } else {
            None
        },
    }
}

/// Exact bit-by-bit restoring integer square root (zero divisions, zero `__udivdi3`).
#[inline(always)]
const fn isqrt_u64_nodiv(n: u64) -> u32 {
    if n == 0 {
        return 0;
    }
    let shift = (63 - n.leading_zeros()) & !1;
    let mut bit = 1u64 << shift;
    let mut rem = n;
    let mut res = 0u64;
    while bit != 0 {
        if rem >= res + bit {
            rem -= res + bit;
            res = (res >> 1) + bit;
        } else {
            res >>= 1;
        }
        bit >>= 2;
    }
    res as u32
}

/// Exact precomputed IEC 61966-2-1 sRGB OETF table (`round(255 * srgb_oetf(i / 255))`).
const SRGB_ENCODE_LUT: [u8; 256] = [
    0, 13, 22, 28, 34, 38, 42, 46, 50, 53, 56, 59, 61, 64, 66, 69, 71, 73, 75, 77, 79, 81, 83, 85,
    86, 88, 90, 92, 93, 95, 96, 98, 99, 101, 102, 104, 105, 106, 108, 109, 110, 112, 113, 114, 115,
    117, 118, 119, 120, 121, 122, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136,
    137, 138, 139, 140, 141, 142, 143, 144, 145, 146, 147, 148, 148, 149, 150, 151, 152, 153, 154,
    155, 155, 156, 157, 158, 159, 159, 160, 161, 162, 163, 163, 164, 165, 166, 167, 167, 168, 169,
    170, 170, 171, 172, 173, 173, 174, 175, 175, 176, 177, 178, 178, 179, 180, 180, 181, 182, 182,
    183, 184, 185, 185, 186, 187, 187, 188, 189, 189, 190, 190, 191, 192, 192, 193, 194, 194, 195,
    196, 196, 197, 197, 198, 199, 199, 200, 200, 201, 202, 202, 203, 203, 204, 205, 205, 206, 206,
    207, 208, 208, 209, 209, 210, 210, 211, 212, 212, 213, 213, 214, 214, 215, 215, 216, 216, 217,
    218, 218, 219, 219, 220, 220, 221, 221, 222, 222, 223, 223, 224, 224, 225, 226, 226, 227, 227,
    228, 228, 229, 229, 230, 230, 231, 231, 232, 232, 233, 233, 234, 234, 235, 235, 236, 236, 237,
    237, 238, 238, 238, 239, 239, 240, 240, 241, 241, 242, 242, 243, 243, 244, 244, 245, 245, 246,
    246, 246, 247, 247, 248, 248, 249, 249, 250, 250, 251, 251, 251, 252, 252, 253, 253, 254, 254,
    255, 255,
];

/// Exact precomputed display gamma `γ = 2.2` encoding table (`round(255 * (i / 255)^(1 / 2.2))`).
const GAMMA_22_LUT: [u8; 256] = [
    0, 21, 28, 34, 39, 43, 46, 50, 53, 56, 59, 61, 64, 66, 68, 70, 72, 74, 76, 78, 80, 82, 84, 85,
    87, 89, 90, 92, 93, 95, 96, 98, 99, 101, 102, 103, 105, 106, 107, 109, 110, 111, 112, 114, 115,
    116, 117, 118, 119, 120, 122, 123, 124, 125, 126, 127, 128, 129, 130, 131, 132, 133, 134, 135,
    136, 137, 138, 139, 140, 141, 142, 143, 144, 144, 145, 146, 147, 148, 149, 150, 151, 151, 152,
    153, 154, 155, 156, 156, 157, 158, 159, 160, 160, 161, 162, 163, 164, 164, 165, 166, 167, 167,
    168, 169, 170, 170, 171, 172, 173, 173, 174, 175, 175, 176, 177, 178, 178, 179, 180, 180, 181,
    182, 182, 183, 184, 184, 185, 186, 186, 187, 188, 188, 189, 190, 190, 191, 192, 192, 193, 194,
    194, 195, 195, 196, 197, 197, 198, 199, 199, 200, 200, 201, 202, 202, 203, 203, 204, 205, 205,
    206, 206, 207, 207, 208, 209, 209, 210, 210, 211, 212, 212, 213, 213, 214, 214, 215, 215, 216,
    217, 217, 218, 218, 219, 219, 220, 220, 221, 221, 222, 223, 223, 224, 224, 225, 225, 226, 226,
    227, 227, 228, 228, 229, 229, 230, 230, 231, 231, 232, 232, 233, 233, 234, 234, 235, 235, 236,
    236, 237, 237, 238, 238, 239, 239, 240, 240, 241, 241, 242, 242, 243, 243, 244, 244, 245, 245,
    246, 246, 247, 247, 248, 248, 249, 249, 249, 250, 250, 251, 251, 252, 252, 253, 253, 254, 254,
    255, 255,
];

/// Exact `γ = 2.0` display encoding table (`round(255 * sqrt(i / 255)) == round(sqrt(255 * i))`),
/// computed at compile time with zero floats (`(isqrt(4 * 255 * i) + 1) >> 1` is 0-LSB exact).
const fn gamma_20_lut_u8() -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        lut[i] = ((isqrt_u64_nodiv((4 * 255 * i) as u64) + 1) >> 1) as u8;
        i += 1;
    }
    lut
}

const GAMMA_20_LUT: [u8; 256] = gamma_20_lut_u8();

/// Identity 256-entry table (`[0, 1, ..., 255]`).
const fn identity_lut_u8() -> [u8; 256] {
    let mut lut = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        lut[i] = i as u8;
        i += 1;
    }
    lut
}

/// Pure-integer display tone-mapping curve selection for [`GammaLut`] and fused 1-pass
/// [`crate::isp::Rgb565WbLut`] construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GammaCurve {
    /// Identity linear mapping (`out = in`).
    Linear,
    /// Exact IEC 61966-2-1 sRGB OETF (linear sensor → sRGB LCD display).
    Srgb,
    /// Exact `γ = 2.0` square-root encoding (`out = round(255 * sqrt(in / 255))`).
    Gamma20,
    /// Exact `γ = 2.2` display encoding (`out = round(255 * (in / 255)^(1 / 2.2))`).
    Gamma22,
    /// Custom pure-integer display gamma in Q8 (`256 == 1.0`, `512 == 2.0`, `563 == 2.2`; applies
    /// `out = round(255 * (in / 255)^(256 / gamma_q8))`, accurate within `<= 1 LSB` with zero
    /// floating point and zero 64-bit division).
    CustomQ8(u16),
}

/// Returns the exact precomputed 256-entry IEC 61966-2-1 sRGB encoding LUT (`linear → sRGB`).
pub const fn build_srgb_lut_u8() -> [u8; 256] {
    SRGB_ENCODE_LUT
}

/// Builds a 256-entry pure-integer display gamma LUT (`out = round(255 * (in / 255)^(256 /
/// gamma_q8))`, where `gamma_q8 == 256` is linear `1.0`, `512` is `2.0`, `563` is `2.2`).
///
/// Uses Q24 fixed-point binary exponentiation + bit-by-bit restoring `isqrt` (`<= 1 LSB` error
/// across all positive Q8 gammas, 0 LSB on `128`, `256`, `512`), pure `const fn`, zero floats,
/// zero 64-bit division, zero allocation.
pub const fn build_gamma_lut_u8(gamma_q8: u16) -> [u8; 256] {
    if gamma_q8 == 256 {
        return identity_lut_u8();
    }
    if gamma_q8 == 512 {
        return GAMMA_20_LUT;
    }
    if gamma_q8 == 0 {
        let mut lut = [255u8; 256];
        lut[0] = 0;
        return lut;
    }

    // Exponent e = 256 / gamma_q8 represented in Q12 (4096 == 1.0), pure 32-bit `divu`.
    let g32 = gamma_q8 as u32;
    let exp_q12 = ((4096u32 * 256u32) + (g32 >> 1)) / g32;
    let int_p = exp_q12 >> 12;
    let frac = exp_q12 & 0x0FFF;

    let mut lut = [0u8; 256];
    lut[255] = 255;

    const ONE_Q24: u64 = 1u64 << 24;
    const HALF_Q24: u64 = 1u64 << 23;

    let mut i = 1usize;
    while i < 255 {
        // 255 * (1 << 24) + 127 = 4_278_190_207 <= u32::MAX (pure 32-bit `divu`).
        let x_q24 = ((((i as u32) << 24) + 127) / 255) as u64;
        let mut acc = ONE_Q24;

        // Integer part via O(log int_p) binary exponentiation in Q24.
        let mut p = int_p;
        let mut base = x_q24;
        while p > 0 {
            if (p & 1) != 0 {
                acc = (acc * base + HALF_Q24) >> 24;
            }
            p >>= 1;
            if p > 0 {
                base = (base * base + HALF_Q24) >> 24;
            }
        }

        // 12 fractional exponent bits (1/2, 1/4, ..., 1/4096) via exact division-free isqrt.
        let mut root = x_q24;
        let mut bit = 1u32 << 11;
        while bit != 0 {
            root = isqrt_u64_nodiv(root << 24) as u64;
            if (frac & bit) != 0 {
                acc = (acc * root + HALF_Q24) >> 24;
            }
            bit >>= 1;
        }

        let v = (acc * 255 + HALF_Q24) >> 24;
        lut[i] = if v > 255 { 255 } else { v as u8 };
        i += 1;
    }
    lut
}

/// 256-byte pure-integer tone-mapping / gamma LUT for `R8` frames and fused 1-pass
/// [`crate::isp::Rgb565WbLut`] Bayer demosaic (zero heap, zero float, zero `unsafe`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GammaLut {
    pub table: [u8; 256],
}

impl GammaLut {
    /// Identity linear LUT (`out = in`).
    pub const LINEAR: Self = Self {
        table: identity_lut_u8(),
    };
    /// Exact IEC 61966-2-1 sRGB OETF LUT (`linear → sRGB`).
    pub const SRGB: Self = Self {
        table: SRGB_ENCODE_LUT,
    };
    /// Exact `γ = 2.0` (`sqrt`) LUT.
    pub const GAMMA_20: Self = Self {
        table: GAMMA_20_LUT,
    };
    /// Exact `γ = 2.2` display gamma LUT.
    pub const GAMMA_22: Self = Self {
        table: GAMMA_22_LUT,
    };

    /// Builds a [`GammaLut`] from a [`GammaCurve`] preset or custom Q8 gamma (`const fn`).
    pub const fn from_curve(curve: GammaCurve) -> Self {
        match curve {
            GammaCurve::Linear => Self::LINEAR,
            GammaCurve::Srgb => Self::SRGB,
            GammaCurve::Gamma20 => Self::GAMMA_20,
            GammaCurve::Gamma22 => Self::GAMMA_22,
            GammaCurve::CustomQ8(g) => Self {
                table: build_gamma_lut_u8(g),
            },
        }
    }

    /// Builds a [`GammaLut`] from a Q8 display gamma (`256 == 1.0`, `563 == 2.2`).
    pub const fn from_gamma_q8(gamma_q8: u16) -> Self {
        Self {
            table: build_gamma_lut_u8(gamma_q8),
        }
    }

    /// Wraps an arbitrary 256-entry 8-bit tone/contrast LUT (e.g. from
    /// [`Histogram256::build_contrast_stretch_lut_r8`]).
    pub const fn from_table(table: [u8; 256]) -> Self {
        Self { table }
    }

    /// Maps one 8-bit sample through this LUT.
    #[inline(always)]
    pub const fn apply(&self, v: u8) -> u8 {
        self.table[v as usize]
    }

    /// Composes `self` followed by `second` (`out[i] = second[self[i]]`) into a single 256-byte
    /// LUT (e.g. contrast stretch + sRGB gamma with zero extra memory pass).
    pub const fn compose(&self, second: &Self) -> Self {
        let mut out = [0u8; 256];
        let mut i = 0usize;
        while i < 256 {
            out[i] = second.table[self.table[i] as usize];
            i += 1;
        }
        Self { table: out }
    }

    /// Applies this LUT to one `R8` row (`src` → `dst`, 4 px/step).
    #[inline(always)]
    pub fn apply_r8_row(&self, src: &[u8], dst: &mut [u8], width: usize) {
        apply_luma_lut_r8_row(src, dst, width, &self.table);
    }

    /// Applies this LUT in place to one `R8` row (4 px/step).
    #[inline(always)]
    pub fn apply_r8_in_place_row(&self, row: &mut [u8], width: usize) {
        apply_luma_lut_r8_in_place_row(row, width, &self.table);
    }

    /// Applies this LUT over `R8` rows `y_range` (`src` → `dst_band`, N-core band friendly).
    #[inline(always)]
    pub fn apply_r8_band(
        &self,
        src: &[u8],
        src_stride: usize,
        dst_band: &mut [u8],
        dst_stride: usize,
        width: usize,
        y_range: Range<usize>,
    ) {
        apply_luma_lut_r8_band(
            src,
            src_stride,
            dst_band,
            dst_stride,
            width,
            &self.table,
            y_range,
        );
    }

    /// Applies this LUT in place over `rows` rows of an `R8` band.
    #[inline(always)]
    pub fn apply_r8_in_place_band(
        &self,
        band: &mut [u8],
        stride: usize,
        width: usize,
        rows: usize,
    ) {
        apply_luma_lut_r8_in_place_band(band, stride, width, &self.table, rows);
    }
}

/// Exact rounded division `(s + 4) / 9` for any 3×3 8-bit sum `s in 0..=2295` using 1 multiply +
/// shift (zero `divu` instruction): `7282 * 9 = 65538`, error term `<= 58766 < 65536`.
#[inline(always)]
const fn div9_round_u8(sum9: u32) -> u8 {
    (((sum9 + 4) * 7282) >> 16) as u8
}

/// Sign-symmetric pure-integer unsharp mask: `clamp(orig + round((orig - blur) * strength_q8 /
/// 256), 0, 255)`. `strength_q8 == 256` gives classic `2 * orig - blur`; `0` is identity.
#[inline(always)]
const fn sharpen_pixel_q8(orig: u8, blur: u8, strength_q8: u16) -> u8 {
    let diff = orig as i32 - blur as i32;
    let prod = diff * strength_q8 as i32;
    let delta = if prod >= 0 {
        (prod + 128) >> 8
    } else {
        -((-prod + 128) >> 8)
    };
    let v = orig as i32 + delta;
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u8
    }
}

/// Separable single-pass 3×3 R8 filter row kernel (`SHARPEN == false` → rounded 3×3 box blur;
/// `SHARPEN == true` → fused 3×3 unsharp mask with Q8 `strength_q8`).
///
/// Uses 16-bit-lane 32-bit SWAR vertical column sums (4 columns per 3 `u32` loads), sliding
/// horizontal 3-tap accumulation in registers (zero line buffer, zero heap, zero division, zero
/// `unsafe`), and clamped-edge border replication.
#[inline(always)]
fn filter_3x3_r8_row_impl<const SHARPEN: bool>(
    top: &[u8],
    mid: &[u8],
    bot: &[u8],
    dst: &mut [u8],
    width: usize,
    strength_q8: u16,
) {
    if width == 0 {
        return;
    }
    let top = &top[..width];
    let mid = &mid[..width];
    let bot = &bot[..width];
    let dst = &mut dst[..width];

    #[inline(always)]
    const fn col_sum(t: u8, m: u8, b: u8) -> u32 {
        t as u32 + m as u32 + b as u32
    }

    #[inline(always)]
    const fn emit<const SHARPEN: bool>(sum9: u32, orig: u8, strength_q8: u16) -> u8 {
        let blur = div9_round_u8(sum9);
        if SHARPEN {
            sharpen_pixel_q8(orig, blur, strength_q8)
        } else {
            blur
        }
    }

    if width == 1 {
        let c0 = col_sum(top[0], mid[0], bot[0]);
        dst[0] = emit::<SHARPEN>(c0 * 3, mid[0], strength_q8);
        return;
    }

    let mut p0 = col_sum(top[0], mid[0], bot[0]);
    let mut p1 = col_sum(top[1], mid[1], bot[1]);
    dst[0] = emit::<SHARPEN>(p0 + p0 + p1, mid[0], strength_q8);

    const MASK: u32 = 0x00FF_00FF;
    let rem_in = width - 2;
    let bulk_quads = rem_in / 4;
    let bulk_in_end = 2 + bulk_quads * 4;

    let (t_quads, _) = top[2..bulk_in_end].as_chunks::<4>();
    let (m_quads, _) = mid[2..bulk_in_end].as_chunks::<4>();
    let (b_quads, _) = bot[2..bulk_in_end].as_chunks::<4>();
    let (d_quads, _) = dst[1..1 + bulk_quads * 4].as_chunks_mut::<4>();

    for (qi, (((d, t), m), b)) in d_quads
        .iter_mut()
        .zip(t_quads)
        .zip(m_quads)
        .zip(b_quads)
        .enumerate()
    {
        let tw = u32::from_le_bytes(*t);
        let mw = u32::from_le_bytes(*m);
        let bw = u32::from_le_bytes(*b);

        let v_even = (tw & MASK).wrapping_add(mw & MASK).wrapping_add(bw & MASK);
        let v_odd = ((tw >> 8) & MASK)
            .wrapping_add((mw >> 8) & MASK)
            .wrapping_add((bw >> 8) & MASK);

        let c2 = v_even & 0xFFFF;
        let c3 = v_odd & 0xFFFF;
        let c4 = v_even >> 16;
        let c5 = v_odd >> 16;

        let out_x = 1 + qi * 4;
        let o0 = emit::<SHARPEN>(p0 + p1 + c2, mid[out_x], strength_q8);
        let o1 = emit::<SHARPEN>(p1 + c2 + c3, mid[out_x + 1], strength_q8);
        let o2 = emit::<SHARPEN>(c2 + c3 + c4, mid[out_x + 2], strength_q8);
        let o3 = emit::<SHARPEN>(c3 + c4 + c5, mid[out_x + 3], strength_q8);
        *d = [o0, o1, o2, o3];

        p0 = c4;
        p1 = c5;
    }

    for x in bulk_in_end..width {
        let c2 = col_sum(top[x], mid[x], bot[x]);
        dst[x - 1] = emit::<SHARPEN>(p0 + p1 + c2, mid[x - 1], strength_q8);
        p0 = p1;
        p1 = c2;
    }

    dst[width - 1] = emit::<SHARPEN>(p0 + p1 + p1, mid[width - 1], strength_q8);
}

/// Separable 3×3 rounded integer box-blur row kernel on `R8` luma (`(sum_9 + 4) / 9`), using
/// 32-bit SWAR column sums and division-free reciprocal multiply, zero heap, zero `unsafe`.
pub fn box_blur_3x3_r8_row(top: &[u8], mid: &[u8], bot: &[u8], dst: &mut [u8], width: usize) {
    filter_3x3_r8_row_impl::<false>(top, mid, bot, dst, width, 0);
}

/// Row-band helper: separable 3×3 integer box-blur on an `R8` luma frame (`width × height`) over
/// output rows `y_range`, with clamped-edge border replication and exact N-core `y_range` split
/// parity. `dst_band` covers only rows `y_range` (row `y` at `(y - y_range.start) * dst_stride`).
#[allow(clippy::too_many_arguments)]
pub fn box_blur_3x3_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let last_y = height - 1;
    for y in y_range {
        let y_top = y.saturating_sub(1);
        let y_bot = if y < last_y { y + 1 } else { last_y };
        box_blur_3x3_r8_row(
            &src[y_top * src_stride..],
            &src[y * src_stride..],
            &src[y_bot * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
        );
    }
}

/// Fused 1-pass separable 3×3 unsharp-mask / sharpen row kernel on `R8` luma:
/// `clamp(orig + round((orig - box3x3(orig)) * strength_q8 / 256), 0, 255)` (`strength_q8 == 256`
/// is `1.0×` classic sharpen, `128` is `0.5×`, `512` is `2.0×`, `0` is identity).
///
/// Zero intermediate blur buffer, zero division, zero floats, zero `unsafe`.
pub fn sharpen_3x3_r8_row(
    top: &[u8],
    mid: &[u8],
    bot: &[u8],
    dst: &mut [u8],
    width: usize,
    strength_q8: u16,
) {
    filter_3x3_r8_row_impl::<true>(top, mid, bot, dst, width, strength_q8);
}

/// Row-band helper: fused 1-pass 3×3 unsharp-mask / sharpen on an `R8` luma frame (`width ×
/// height`) over output rows `y_range`, with clamped-edge border replication and exact N-core
/// `y_range` split parity. `dst_band` covers only rows `y_range` (row `y` at
/// `(y - y_range.start) * dst_stride`).
#[allow(clippy::too_many_arguments)]
pub fn sharpen_3x3_r8_band(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst_band: &mut [u8],
    dst_stride: usize,
    strength_q8: u16,
    y_range: Range<usize>,
) {
    assert!(
        y_range.end <= height,
        "y_range end {} exceeds height {}",
        y_range.end,
        height
    );
    if width == 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let start = y_range.start;
    let last_y = height - 1;
    for y in y_range {
        let y_top = y.saturating_sub(1);
        let y_bot = if y < last_y { y + 1 } else { last_y };
        sharpen_3x3_r8_row(
            &src[y_top * src_stride..],
            &src[y * src_stride..],
            &src[y_bot * src_stride..],
            &mut dst_band[(y - start) * dst_stride..],
            width,
            strength_q8,
        );
    }
}

/// Pure-integer AE/AWB metering statistics accumulated over strided bands of packed `UYVY` or
/// `RAW8` Bayer frames.
///
/// Band workers accumulate independent [`AeAwbStats`] values and combine them with
/// [`AeAwbStats::merge`] or [`AeAwbStats::merged`] (exact associative/commutative reduction,
/// zero allocation, zero floating-point, zero 64-bit division).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AeAwbStats {
    /// Sum of sampled luma values (`0..=255` per sample).
    pub sum_luma: u64,
    /// Sum of red channel values (`0..=255` per sample).
    pub sum_r: u64,
    /// Sum of green channel values (`0..=255` per sample).
    pub sum_g: u64,
    /// Sum of blue channel values (`0..=255` per sample).
    pub sum_b: u64,
    /// Number of accumulated pixel/quad samples.
    pub sample_count: u32,
    /// Number of samples with `luma >= highlight_thresh`.
    pub clipped_high: u32,
    /// Number of samples with `luma <= shadow_thresh`.
    pub clipped_low: u32,
    /// Minimum luma observed (`255` when empty; stored as `u32` so RV32 codegen stays `sb = 0`).
    pub min_luma: u32,
    /// Maximum luma observed (`0` when empty; stored as `u32` so RV32 codegen stays `sb = 0`).
    pub max_luma: u32,
}

impl Default for AeAwbStats {
    fn default() -> Self {
        Self::empty()
    }
}

/// Rounded permille `((num * 1000 + den / 2) / den).min(1000)` in pure 32-bit arithmetic.
#[inline(always)]
const fn ratio_permille_32bit(mut num: u32, mut den: u32) -> u16 {
    if den == 0 {
        return 0;
    }
    while num > 4_000_000 {
        num >>= 1;
        den >>= 1;
    }
    if den == 0 {
        return 1000;
    }
    let v = (num * 1000 + (den >> 1)) / den;
    if v > 1000 { 1000 } else { v as u16 }
}

impl AeAwbStats {
    /// Identity element for [`Self::merge`].
    pub const fn empty() -> Self {
        Self {
            sum_luma: 0,
            sum_r: 0,
            sum_g: 0,
            sum_b: 0,
            sample_count: 0,
            clipped_high: 0,
            clipped_low: 0,
            min_luma: 255,
            max_luma: 0,
        }
    }

    /// Returns `true` if no samples were accumulated.
    pub const fn is_empty(&self) -> bool {
        self.sample_count == 0
    }

    /// Merges `other` into `self` in place (associative/commutative band reduction).
    pub fn merge(&mut self, other: &Self) {
        *self = self.merged(*other);
    }

    /// Returns the combined statistics of `self` and `other`.
    pub const fn merged(self, other: Self) -> Self {
        Self {
            sum_luma: self.sum_luma + other.sum_luma,
            sum_r: self.sum_r + other.sum_r,
            sum_g: self.sum_g + other.sum_g,
            sum_b: self.sum_b + other.sum_b,
            sample_count: self.sample_count + other.sample_count,
            clipped_high: self.clipped_high + other.clipped_high,
            clipped_low: self.clipped_low + other.clipped_low,
            min_luma: if other.min_luma < self.min_luma {
                other.min_luma
            } else {
                self.min_luma
            },
            max_luma: if other.max_luma > self.max_luma {
                other.max_luma
            } else {
                self.max_luma
            },
        }
    }

    /// Rounded integer mean luma (`0..=255`; `0` when empty).
    pub const fn mean_luma(&self) -> u8 {
        mean_u8_32bit(self.sum_luma, self.sample_count as u64)
    }

    /// Rounded integer mean red channel (`0..=255`; `0` when empty).
    pub const fn mean_r(&self) -> u8 {
        mean_u8_32bit(self.sum_r, self.sample_count as u64)
    }

    /// Rounded integer mean green channel (`0..=255`; `0` when empty).
    pub const fn mean_g(&self) -> u8 {
        mean_u8_32bit(self.sum_g, self.sample_count as u64)
    }

    /// Rounded integer mean blue channel (`0..=255`; `0` when empty).
    pub const fn mean_b(&self) -> u8 {
        mean_u8_32bit(self.sum_b, self.sample_count as u64)
    }

    /// Highlight-clipped sample fraction in permille (`0..=1000`).
    pub const fn highlight_permille(&self) -> u16 {
        ratio_permille_32bit(self.clipped_high, self.sample_count)
    }

    /// Shadow-clipped sample fraction in permille (`0..=1000`).
    pub const fn shadow_permille(&self) -> u16 {
        ratio_permille_32bit(self.clipped_low, self.sample_count)
    }

    /// Pure-integer gray-world AWB gains `[r_gain_q8, 256, b_gain_q8]` (`256 == 1.0x`), clamped
    /// to `[min_gain_q8, max_gain_q8]`. Returns `[256, 256, 256]` when any channel sum is zero.
    pub const fn gray_world_gains_q8(&self, min_gain_q8: u16, max_gain_q8: u16) -> [u16; 3] {
        let mut r = self.sum_r;
        let mut g = self.sum_g;
        let mut b = self.sum_b;
        if r == 0 || g == 0 || b == 0 {
            return [256, 256, 256];
        }
        let lo = if min_gain_q8 == 0 { 1 } else { min_gain_q8 } as u32;
        let hi = if max_gain_q8 < lo as u16 {
            lo
        } else {
            max_gain_q8 as u32
        };
        while r > 0x00FF_FFFF || g > 0x00FF_FFFF || b > 0x00FF_FFFF {
            r >>= 1;
            g >>= 1;
            b >>= 1;
        }
        if r == 0 || b == 0 {
            return [256, 256, 256];
        }
        let r32 = r as u32;
        let g32 = g as u32;
        let b32 = b as u32;
        let rg = ((g32 << 8) + (r32 >> 1)) / r32;
        let bg = ((g32 << 8) + (b32 >> 1)) / b32;
        let rg_c = if rg < lo {
            lo
        } else if rg > hi {
            hi
        } else {
            rg
        };
        let bg_c = if bg < lo {
            lo
        } else if bg > hi {
            hi
        } else {
            bg
        };
        [rg_c as u16, 256, bg_c as u16]
    }
}

/// Single-pass `#![no_std]` aligned-`u32` AE/AWB statistics over rows `y_range` of a packed
/// `YUV422` `UYVY` frame (`[U0, Y0, V0, Y1]` per little-endian `u32` word).
///
/// Visits rows `y` in `y_range` with `y < height` and `y % row_step.max(1) == 0`, and macropixel
/// columns `0, col_step, 2 * col_step, ...` (`col_step = col_step_pairs.max(1)`) within
/// `0..(width_px / 2)`. Partitioning `0..height` at any boundary and combining with
/// [`AeAwbStats::merge`] produces bit-exact identical results to running `0..height`.
///
/// Uses aligned `u32` loads (`sb = 0` on RV32), pure 32-bit BT.601 integer RGB accumulation,
/// zero floating-point, zero 64-bit division, zero allocation, and zero formatting/panics.
#[allow(clippy::too_many_arguments)]
pub fn uyvy_ae_stats_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_pairs: usize,
    shadow_thresh: u8,
    highlight_thresh: u8,
) -> AeAwbStats {
    let pairs = width_px / 2;
    if pairs == 0 || height == 0 || y_range.is_empty() || src_stride_u32 < pairs {
        return AeAwbStats::empty();
    }
    let y_end = y_range.end.min(height);
    if y_range.start >= y_end {
        return AeAwbStats::empty();
    }
    let Some(req_words) = (y_end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(pairs))
    else {
        return AeAwbStats::empty();
    };
    if src_u32.len() < req_words {
        return AeAwbStats::empty();
    }

    let rstep = row_step.max(1);
    let cstep = col_step_pairs.max(1);
    let first_y = y_range.start.div_ceil(rstep) * rstep;
    if first_y >= y_end {
        return AeAwbStats::empty();
    }

    let shadow_t = u32::from(shadow_thresh);
    let high_t = u32::from(highlight_thresh);

    let mut sum_luma = 0u64;
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut sample_count = 0u32;
    let mut clipped_high = 0u32;
    let mut clipped_low = 0u32;
    let mut min_luma = 255u32;
    let mut max_luma = 0u32;

    let mut y = first_y;
    while y < y_end {
        let row = &src_u32[y * src_stride_u32..y * src_stride_u32 + pairs];
        let mut row_luma = 0u32;
        let mut row_r = 0u32;
        let mut row_g = 0u32;
        let mut row_b = 0u32;
        let mut row_pairs = 0u32;

        let mut x = 0usize;
        while x < pairs {
            let w = row[x];
            let u = w & 0xFF;
            let y0 = (w >> 8) & 0xFF;
            let v = (w >> 16) & 0xFF;
            let y1 = w >> 24;

            row_luma += y0 + y1;
            clipped_high += u32::from(y0 >= high_t) + u32::from(y1 >= high_t);
            clipped_low += u32::from(y0 <= shadow_t) + u32::from(y1 <= shadow_t);

            let lo = if y0 < y1 { y0 } else { y1 };
            let hi = if y0 > y1 { y0 } else { y1 };
            if lo < min_luma {
                min_luma = lo;
            }
            if hi > max_luma {
                max_luma = hi;
            }

            // Full-range BT.601 pair RGB (scaled by 2 for the 2 pixels sharing U/V).
            let y_avg = ((y0 + y1 + 1) >> 1) as i32;
            let du = u as i32 - 128;
            let dv = v as i32 - 128;
            let r = (y_avg + ((359 * dv + 128) >> 8)).clamp(0, 255) as u32;
            let g = (y_avg - ((88 * du + 183 * dv + 128) >> 8)).clamp(0, 255) as u32;
            let b = (y_avg + ((454 * du + 128) >> 8)).clamp(0, 255) as u32;
            row_r += r << 1;
            row_g += g << 1;
            row_b += b << 1;
            row_pairs += 1;

            x += cstep;
        }

        sum_luma += u64::from(row_luma);
        sum_r += u64::from(row_r);
        sum_g += u64::from(row_g);
        sum_b += u64::from(row_b);
        sample_count += row_pairs << 1;
        y += rstep;
    }

    AeAwbStats {
        sum_luma,
        sum_r,
        sum_g,
        sum_b,
        sample_count,
        clipped_high,
        clipped_low,
        min_luma,
        max_luma,
    }
}

/// Internal SWAR implementation of [`bayer8_ae_awb_stats_band`].
/// `G_ANTI_DIAG`: `true` for `Rggb`/`Bggr` (green at `to`/`be`), `false` for `Grbg`/`Gbrg`
/// (green at `te`/`bo`). `swap_rb` swaps red and blue after accumulation.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn bayer8_ae_awb_stats_band_impl<const G_ANTI_DIAG: bool>(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    swap_rb: bool,
    y_range: Range<usize>,
    quad_step: usize,
    shadow_thresh: u8,
    highlight_thresh: u8,
) -> AeAwbStats {
    let quads_x = width_px / 2;
    let row_words = width_px.div_ceil(4);
    if quads_x == 0 || height < 2 || y_range.is_empty() || src_stride_u32 < row_words {
        return AeAwbStats::empty();
    }
    let last_y_excl = y_range.end.min(height - 1);
    let step = quad_step.max(1);
    let row_stride_y = 2 * step;
    let first_y = y_range.start.div_ceil(row_stride_y) * row_stride_y;
    if first_y >= last_y_excl {
        return AeAwbStats::empty();
    }
    let last_visited_top = first_y + ((last_y_excl - 1 - first_y) / row_stride_y) * row_stride_y;
    let Some(req_words) = (last_visited_top + 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return AeAwbStats::empty();
    };
    if src_u32.len() < req_words {
        return AeAwbStats::empty();
    }

    let mut sum_luma = 0u64;
    let mut sum_c0 = 0u64;
    let mut sum_g = 0u64;
    let mut sum_c1 = 0u64;
    let mut sample_count = 0u32;
    let mut clipped_high = 0u32;
    let mut clipped_low = 0u32;
    let mut min_luma = 255u32;
    let mut max_luma = 0u32;

    const MASK: u32 = 0x00FF_00FF;
    const ROUND_G: u32 = 0x0001_0001;
    const ROUND_LUMA: u32 = 0x0002_0002;
    const FLAG_BIT: u32 = 0x0100_0100;

    let hi_b = 256u32 - u32::from(highlight_thresh);
    let hi_bias = hi_b | (hi_b << 16);
    let lo_b = 256u32 + u32::from(shadow_thresh);
    let lo_bias = lo_b | (lo_b << 16);
    let shadow_t = u32::from(shadow_thresh);
    let high_t = u32::from(highlight_thresh);

    if step == 1 {
        let full_words = quads_x / 2;
        let has_tail_quad = (quads_x & 1) != 0;
        let mut y = first_y;
        while y < last_y_excl {
            let top = &src_u32[y * src_stride_u32..y * src_stride_u32 + row_words];
            let bot = &src_u32[(y + 1) * src_stride_u32..(y + 1) * src_stride_u32 + row_words];

            let mut w_idx = 0usize;
            while w_idx < full_words {
                let blk_end = (w_idx + 128).min(full_words);
                let mut acc_luma = 0u32;
                let mut acc_c0 = 0u32;
                let mut acc_g = 0u32;
                let mut acc_c1 = 0u32;
                let mut acc_hi = 0u32;
                let mut acc_lo = 0u32;

                while w_idx < blk_end {
                    let tw = top[w_idx];
                    let bw = bot[w_idx];
                    let te = tw & MASK;
                    let to = (tw >> 8) & MASK;
                    let be = bw & MASK;
                    let bo = (bw >> 8) & MASK;

                    let (c0_2, g2, c1_2) = if G_ANTI_DIAG {
                        (
                            te,
                            (to.wrapping_add(be).wrapping_add(ROUND_G) >> 1) & MASK,
                            bo,
                        )
                    } else {
                        (
                            to,
                            (te.wrapping_add(bo).wrapping_add(ROUND_G) >> 1) & MASK,
                            be,
                        )
                    };
                    let luma2 = (te
                        .wrapping_add(to)
                        .wrapping_add(be)
                        .wrapping_add(bo)
                        .wrapping_add(ROUND_LUMA)
                        >> 2)
                        & MASK;

                    acc_c0 = acc_c0.wrapping_add(c0_2);
                    acc_g = acc_g.wrapping_add(g2);
                    acc_c1 = acc_c1.wrapping_add(c1_2);
                    acc_luma = acc_luma.wrapping_add(luma2);
                    acc_hi = acc_hi.wrapping_add((luma2.wrapping_add(hi_bias) & FLAG_BIT) >> 8);
                    acc_lo = acc_lo.wrapping_add((lo_bias.wrapping_sub(luma2) & FLAG_BIT) >> 8);

                    let l0 = luma2 & 0xFF;
                    let l1 = luma2 >> 16;
                    let mn = if l0 < l1 { l0 } else { l1 };
                    let mx = if l0 > l1 { l0 } else { l1 };
                    if mn < min_luma {
                        min_luma = mn;
                    }
                    if mx > max_luma {
                        max_luma = mx;
                    }
                    w_idx += 1;
                }

                sum_luma += fold_u16_lanes(acc_luma);
                sum_c0 += fold_u16_lanes(acc_c0);
                sum_g += fold_u16_lanes(acc_g);
                sum_c1 += fold_u16_lanes(acc_c1);
                clipped_high += fold_u16_lanes(acc_hi) as u32;
                clipped_low += fold_u16_lanes(acc_lo) as u32;
            }

            if has_tail_quad {
                let tw = top[full_words];
                let bw = bot[full_words];
                let te = tw & 0xFF;
                let to = (tw >> 8) & 0xFF;
                let be = bw & 0xFF;
                let bo = (bw >> 8) & 0xFF;
                let (c0, g, c1) = if G_ANTI_DIAG {
                    (te, (to + be + 1) >> 1, bo)
                } else {
                    (to, (te + bo + 1) >> 1, be)
                };
                let luma = (te + to + be + bo + 2) >> 2;
                sum_luma += u64::from(luma);
                sum_c0 += u64::from(c0);
                sum_g += u64::from(g);
                sum_c1 += u64::from(c1);
                clipped_high += u32::from(luma >= high_t);
                clipped_low += u32::from(luma <= shadow_t);
                if luma < min_luma {
                    min_luma = luma;
                }
                if luma > max_luma {
                    max_luma = luma;
                }
            }

            sample_count += quads_x as u32;
            y += 2;
        }
    } else {
        let mut y = first_y;
        while y < last_y_excl {
            let top = &src_u32[y * src_stride_u32..y * src_stride_u32 + row_words];
            let bot = &src_u32[(y + 1) * src_stride_u32..(y + 1) * src_stride_u32 + row_words];
            let mut row_luma = 0u32;
            let mut row_c0 = 0u32;
            let mut row_g = 0u32;
            let mut row_c1 = 0u32;
            let mut row_cnt = 0u32;

            let mut qx = 0usize;
            while qx < quads_x {
                let shift = (qx & 1) << 4;
                let tw = top[qx >> 1] >> shift;
                let bw = bot[qx >> 1] >> shift;
                let te = tw & 0xFF;
                let to = (tw >> 8) & 0xFF;
                let be = bw & 0xFF;
                let bo = (bw >> 8) & 0xFF;

                let (c0, g, c1) = if G_ANTI_DIAG {
                    (te, (to + be + 1) >> 1, bo)
                } else {
                    (to, (te + bo + 1) >> 1, be)
                };
                let luma = (te + to + be + bo + 2) >> 2;
                row_luma += luma;
                row_c0 += c0;
                row_g += g;
                row_c1 += c1;
                clipped_high += u32::from(luma >= high_t);
                clipped_low += u32::from(luma <= shadow_t);
                if luma < min_luma {
                    min_luma = luma;
                }
                if luma > max_luma {
                    max_luma = luma;
                }
                row_cnt += 1;
                qx += step;
            }

            sum_luma += u64::from(row_luma);
            sum_c0 += u64::from(row_c0);
            sum_g += u64::from(row_g);
            sum_c1 += u64::from(row_c1);
            sample_count += row_cnt;
            y += row_stride_y;
        }
    }

    let (sum_r, sum_b) = if swap_rb {
        (sum_c1, sum_c0)
    } else {
        (sum_c0, sum_c1)
    };
    AeAwbStats {
        sum_luma,
        sum_r,
        sum_g,
        sum_b,
        sample_count,
        clipped_high,
        clipped_low,
        min_luma,
        max_luma,
    }
}

/// Single-pass `#![no_std]` aligned-`u32` SWAR AE/AWB statistics over full-resolution rows
/// `y_range` of a `width_px × height` `RAW8` Bayer frame.
///
/// Visits every complete 2×2 Bayer quad whose even top row `y` is in `y_range`, has a bottom
/// partner `y + 1 < height`, and satisfies `(y / 2) % step == 0` (`step = quad_step.max(1)`),
/// at quad columns `qx = 0, step, 2 * step, ...` with `2 * qx + 1 < width_px`.
///
/// Splitting `0..height` at any boundary and merging with [`AeAwbStats::merge`] yields bit-exact
/// identical results to running `0..height`. Uses aligned `u32` loads (`sb = 0` on RV32),
/// branchless 16-bit-lane SWAR accumulation for `step == 1`, zero floating-point, zero 64-bit
/// division, zero allocation, and zero formatting/panics.
#[allow(clippy::too_many_arguments)]
pub fn bayer8_ae_awb_stats_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    pattern: CfaOrder,
    y_range: Range<usize>,
    quad_step: usize,
    shadow_thresh: u8,
    highlight_thresh: u8,
) -> AeAwbStats {
    match pattern {
        CfaOrder::Rggb => bayer8_ae_awb_stats_band_impl::<true>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            false,
            y_range,
            quad_step,
            shadow_thresh,
            highlight_thresh,
        ),
        CfaOrder::Bggr => bayer8_ae_awb_stats_band_impl::<true>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            true,
            y_range,
            quad_step,
            shadow_thresh,
            highlight_thresh,
        ),
        CfaOrder::Grbg => bayer8_ae_awb_stats_band_impl::<false>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            false,
            y_range,
            quad_step,
            shadow_thresh,
            highlight_thresh,
        ),
        CfaOrder::Gbrg => bayer8_ae_awb_stats_band_impl::<false>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            true,
            y_range,
            quad_step,
            shadow_thresh,
            highlight_thresh,
        ),
    }
}

/// Convergence state reported by [`AutoExposureController`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum AeState {
    /// Scene luma is settled within the target deadband / hysteresis hold band.
    Converged = 0,
    /// Controller is actively stepping exposure and/or gain toward `target_luma`.
    Searching = 1,
    /// Exposure and gain are at the lower rail while the scene remains too bright.
    ClampedMin = 2,
    /// Exposure and gain are at the upper rail while the scene remains too dark.
    ClampedMax = 3,
}

/// Configuration for [`AutoExposureController`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoExposureConfig {
    /// Target mean scene luma (`1..=254`, e.g. `112`).
    pub target_luma: u8,
    /// Inner deadband (`±deadband`) to enter [`AeState::Converged`].
    pub deadband: u8,
    /// Additional hysteresis margin (`±(deadband + hysteresis)`) required to leave
    /// [`AeState::Converged`] once settled, preventing frame-to-frame hunting.
    pub hysteresis: u8,
    /// Right-shift damping (`0` = full step, `2` = 1/4 step per frame).
    pub step_shift: u32,
    /// Consecutive frames outside the hysteresis exit band required before unlocking from
    /// [`AeState::Converged`] (`>= 1`).
    pub unlock_frames: u8,
    /// Highlight-clipping pull-down threshold in permille (`0..=1000`, e.g. `50` = 5%; `0` disables).
    pub highlight_limit_permille: u16,
    /// Minimum sensor exposure time in microseconds (`>= 1`).
    pub min_exposure_us: u32,
    /// Maximum sensor exposure time in microseconds (`>= min_exposure_us`).
    pub max_exposure_us: u32,
    /// Minimum analog gain in Q8 fixed point (`>= 256`, `256 == 1.0x`).
    pub min_gain_q8: u16,
    /// Maximum analog gain in Q8 fixed point (`>= min_gain_q8`, e.g. `2048 == 8.0x`).
    pub max_gain_q8: u16,
    /// Shutter vs analog gain split strategy.
    pub priority: AePriority,
}

impl Default for AutoExposureConfig {
    fn default() -> Self {
        Self::fps_30()
    }
}

impl AutoExposureConfig {
    /// Default 30 FPS streaming configuration (`max_exposure_us = 32_000`, `1x..=8x` gain).
    pub const fn fps_30() -> Self {
        Self {
            target_luma: 112,
            deadband: 6,
            hysteresis: 6,
            step_shift: 2,
            unlock_frames: 2,
            highlight_limit_permille: 50,
            min_exposure_us: 100,
            max_exposure_us: 32_000,
            min_gain_q8: 256,
            max_gain_q8: 2048,
            priority: AePriority::FpsFirst,
        }
    }

    /// Default 60 FPS streaming configuration (`max_exposure_us = 15_500`, `1x..=8x` gain).
    pub const fn fps_60() -> Self {
        Self {
            target_luma: 112,
            deadband: 6,
            hysteresis: 6,
            step_shift: 2,
            unlock_frames: 2,
            highlight_limit_permille: 50,
            min_exposure_us: 100,
            max_exposure_us: 15_500,
            min_gain_q8: 256,
            max_gain_q8: 2048,
            priority: AePriority::FpsFirst,
        }
    }

    #[inline(always)]
    const fn bounds(&self) -> (u32, u32, u16, u16) {
        let min_exp = if self.min_exposure_us == 0 {
            1
        } else {
            self.min_exposure_us
        };
        let max_exp = if self.max_exposure_us < min_exp {
            min_exp
        } else {
            self.max_exposure_us
        };
        let min_gain = if self.min_gain_q8 < 256 {
            256
        } else {
            self.min_gain_q8
        };
        let max_gain = if self.max_gain_q8 < min_gain {
            min_gain
        } else {
            self.max_gain_q8
        };
        (min_exp, max_exp, min_gain, max_gain)
    }
}

/// Panic-free `u32` clamp (avoids `Ord::clamp`'s `core::panicking::panic_fmt` on RV32).
#[inline(always)]
const fn clamp_u32_nofmt(v: u32, lo: u32, hi: u32) -> u32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Pure-32-bit saturating Q8 multiply `((val * q8 + 128) >> 8)` with zero `u64` helpers.
#[inline(always)]
const fn mul_q8_32bit(val: u32, q8: u16) -> u32 {
    let q = q8 as u32;
    let hi = (val >> 8).saturating_mul(q);
    let lo = ((val & 0xFF) * q + 128) >> 8;
    hi.saturating_add(lo)
}

/// Pure-32-bit rounded `(ev * 256) / exp` clamped to `u16::MAX` (zero `u64` helpers).
#[inline(always)]
const fn div_ev_by_exp_q8_32bit(mut ev: u32, mut exp: u32) -> u16 {
    if exp == 0 {
        return u16::MAX;
    }
    while ev > (u32::MAX / 256) - 1 {
        ev >>= 1;
        exp >>= 1;
        if exp == 0 {
            return u16::MAX;
        }
    }
    let v = (ev * 256 + (exp >> 1)) / exp;
    if v > u16::MAX as u32 {
        u16::MAX
    } else {
        v as u16
    }
}

/// Pure-32-bit rounded `(ev * 256) / gain_q8` (zero `u64` helpers).
#[inline(always)]
const fn div_ev_by_gain_32bit(mut ev: u32, gain_q8: u16) -> u32 {
    let mut g = gain_q8 as u32;
    if g == 0 {
        return u32::MAX;
    }
    while ev > (u32::MAX / 256) - 1 {
        ev >>= 1;
        g >>= 1;
        if g == 0 {
            return u32::MAX;
        }
    }
    (ev * 256 + (g >> 1)) / g
}

/// Splits unified `ev_units` into `(exposure_us, gain_q8)` using pure 32-bit integer arithmetic.
const fn split_ev_32bit(
    ev_units: u32,
    min_exp: u32,
    max_exp: u32,
    min_gain: u16,
    max_gain: u16,
    priority: AePriority,
) -> (u32, u16) {
    let (exp, gain) = match priority {
        AePriority::LowNoiseFirst => {
            let max_shutter_ev = mul_q8_32bit(max_exp, min_gain);
            if ev_units <= max_shutter_ev {
                let e = div_ev_by_gain_32bit(ev_units, min_gain);
                (e, min_gain)
            } else {
                let g = div_ev_by_exp_q8_32bit(ev_units, max_exp);
                (max_exp, g)
            }
        }
        AePriority::FpsFirst => {
            let half_exp = max_exp >> 1;
            let mid_exp = if half_exp < min_exp {
                min_exp
            } else {
                half_exp
            };
            let soft_gain = {
                let g2 = min_gain.saturating_mul(2);
                if g2 > max_gain { max_gain } else { g2 }
            };
            let ev_mid_min = mul_q8_32bit(mid_exp, min_gain);
            let ev_mid_soft = mul_q8_32bit(mid_exp, soft_gain);
            let ev_max_soft = mul_q8_32bit(max_exp, soft_gain);
            if ev_units <= ev_mid_min {
                (div_ev_by_gain_32bit(ev_units, min_gain), min_gain)
            } else if ev_units <= ev_mid_soft {
                (mid_exp, div_ev_by_exp_q8_32bit(ev_units, mid_exp))
            } else if ev_units <= ev_max_soft {
                (div_ev_by_gain_32bit(ev_units, soft_gain), soft_gain)
            } else {
                (max_exp, div_ev_by_exp_q8_32bit(ev_units, max_exp))
            }
        }
    };
    let exp_c = if exp < min_exp {
        min_exp
    } else if exp > max_exp {
        max_exp
    } else {
        exp
    };
    let gain_c = if gain < min_gain {
        min_gain
    } else if gain > max_gain {
        max_gain
    } else {
        gain
    };
    (exp_c, gain_c)
}

/// Output of one [`AutoExposureController`] update step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoExposureOutput {
    /// Commanded sensor exposure time in microseconds.
    pub exposure_us: u32,
    /// Commanded sensor analog gain in Q8 fixed point (`256 == 1.0x`).
    pub gain_q8: u16,
    /// Unified effective exposure value (`exposure_us * gain_q8 / 256`).
    pub ev_units: u32,
    /// Measured mean scene luma (`0..=255`).
    pub mean_luma: u8,
    /// Current controller convergence state.
    pub ae_state: AeState,
    /// `true` when `exposure_us` or `gain_q8` changed relative to the previous frame.
    pub changed: bool,
}

/// Stateful `#![no_std]` pure-integer auto-exposure controller with deadband, smooth hysteresis,
/// highlight protection, and bounded `(exposure_us, gain_q8)` output.
///
/// Uses strictly 32-bit integer arithmetic (zero float, zero 64-bit helpers, zero allocation,
/// zero `core::fmt`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutoExposureController {
    config: AutoExposureConfig,
    ev_units: u32,
    exposure_us: u32,
    gain_q8: u16,
    ae_state: AeState,
    out_of_band_streak: u32,
}

impl AutoExposureController {
    /// Creates a new controller initialized at `(initial_exposure_us, initial_gain_q8)` (clamped
    /// to `config`'s bounds).
    pub const fn new(
        config: AutoExposureConfig,
        initial_exposure_us: u32,
        initial_gain_q8: u16,
    ) -> Self {
        let (min_exp, max_exp, min_gain, max_gain) = config.bounds();
        let exp = if initial_exposure_us < min_exp {
            min_exp
        } else if initial_exposure_us > max_exp {
            max_exp
        } else {
            initial_exposure_us
        };
        let gain = if initial_gain_q8 < min_gain {
            min_gain
        } else if initial_gain_q8 > max_gain {
            max_gain
        } else {
            initial_gain_q8
        };
        let ev_units = mul_q8_32bit(exp, gain);
        Self {
            config,
            ev_units,
            exposure_us: exp,
            gain_q8: gain,
            ae_state: AeState::Searching,
            out_of_band_streak: 0,
        }
    }

    pub const fn config(&self) -> &AutoExposureConfig {
        &self.config
    }

    /// Updates controller configuration and re-clamps current exposure/gain to the new bounds.
    pub fn set_config(&mut self, config: AutoExposureConfig) {
        self.config = config;
        let (min_exp, max_exp, min_gain, max_gain) = self.config.bounds();
        let min_ev = mul_q8_32bit(min_exp, min_gain);
        let max_ev = mul_q8_32bit(max_exp, max_gain);
        self.ev_units = clamp_u32_nofmt(self.ev_units, min_ev, max_ev);
        let (exp, gain) = split_ev_32bit(
            self.ev_units,
            min_exp,
            max_exp,
            min_gain,
            max_gain,
            self.config.priority,
        );
        self.exposure_us = exp;
        self.gain_q8 = gain;
    }

    /// Resets the controller to explicit `(exposure_us, gain_q8)` and enters [`AeState::Searching`].
    pub fn reset(&mut self, exposure_us: u32, gain_q8: u16) {
        *self = Self::new(self.config, exposure_us, gain_q8);
    }

    pub const fn exposure_us(&self) -> u32 {
        self.exposure_us
    }

    pub const fn gain_q8(&self) -> u16 {
        self.gain_q8
    }

    pub const fn ev_units(&self) -> u32 {
        self.ev_units
    }

    pub const fn ae_state(&self) -> AeState {
        self.ae_state
    }

    /// Steps the controller from accumulated [`AeAwbStats`]. Empty stats leave state unchanged.
    pub fn update(&mut self, stats: &AeAwbStats) -> AutoExposureOutput {
        if stats.is_empty() {
            return AutoExposureOutput {
                exposure_us: self.exposure_us,
                gain_q8: self.gain_q8,
                ev_units: self.ev_units,
                mean_luma: 0,
                ae_state: self.ae_state,
                changed: false,
            };
        }
        self.update_luma(stats.mean_luma(), stats.highlight_permille())
    }

    /// Steps the controller from scalar `(mean_luma, highlight_permille)` metering inputs.
    pub fn update_luma(&mut self, mean_luma: u8, highlight_permille: u16) -> AutoExposureOutput {
        let (min_exp, max_exp, min_gain, max_gain) = self.config.bounds();
        let min_ev = mul_q8_32bit(min_exp, min_gain);
        let max_ev = mul_q8_32bit(max_exp, max_gain);
        let target = u32::from(self.config.target_luma.clamp(1, 254));
        let deadband = u32::from(self.config.deadband);
        let exit_band = deadband.saturating_add(u32::from(self.config.hysteresis));
        let unlock_need = u32::from(self.config.unlock_frames.max(1));
        let shift = self.config.step_shift.min(15);

        let luma = u32::from(mean_luma);
        let err = luma.abs_diff(target);
        let highlight_over = self.config.highlight_limit_permille > 0
            && highlight_permille > self.config.highlight_limit_permille;

        // Hysteresis hold: once converged, ignore minor flicker inside `deadband + hysteresis`
        // and require `unlock_frames` consecutive out-of-band frames before resuming search.
        if matches!(self.ae_state, AeState::Converged) {
            if err <= exit_band && !highlight_over {
                self.out_of_band_streak = 0;
                return AutoExposureOutput {
                    exposure_us: self.exposure_us,
                    gain_q8: self.gain_q8,
                    ev_units: self.ev_units,
                    mean_luma,
                    ae_state: AeState::Converged,
                    changed: false,
                };
            }
            self.out_of_band_streak = self.out_of_band_streak.saturating_add(1);
            if self.out_of_band_streak < unlock_need {
                return AutoExposureOutput {
                    exposure_us: self.exposure_us,
                    gain_q8: self.gain_q8,
                    ev_units: self.ev_units,
                    mean_luma,
                    ae_state: AeState::Converged,
                    changed: false,
                };
            }
            self.out_of_band_streak = 0;
        }

        // Settled inside inner deadband with no highlight clipping.
        if err <= deadband && !highlight_over {
            self.ae_state = AeState::Converged;
            self.out_of_band_streak = 0;
            return AutoExposureOutput {
                exposure_us: self.exposure_us,
                gain_q8: self.gain_q8,
                ev_units: self.ev_units,
                mean_luma,
                ae_state: AeState::Converged,
                changed: false,
            };
        }

        // Compute bounded proportional EV target in Q8 (`0.25x..=4.0x` per frame).
        let cur_ev = clamp_u32_nofmt(self.ev_units, min_ev, max_ev);
        let scale_q8 = (target << 8)
            .checked_div(luma)
            .map_or(1024, |s| clamp_u32_nofmt(s, 64, 1024)) as u16;
        let mut desired_ev = mul_q8_32bit(cur_ev, scale_q8);
        if highlight_over {
            // Pull EV downward at least 12.5% when highlights exceed the configured permille limit.
            let pull_down = mul_q8_32bit(cur_ev, 224);
            if pull_down < desired_ev {
                desired_ev = pull_down;
            }
        }
        desired_ev = clamp_u32_nofmt(desired_ev, min_ev, max_ev);

        // Smooth damped step toward `desired_ev`, guaranteeing progress of at least 1 EV unit.
        let next_ev = if desired_ev > cur_ev {
            let diff = desired_ev - cur_ev;
            let step = (diff >> shift).max(1);
            cur_ev.saturating_add(step).min(desired_ev)
        } else if desired_ev < cur_ev {
            let diff = cur_ev - desired_ev;
            let step = (diff >> shift).max(1);
            cur_ev.saturating_sub(step).max(desired_ev)
        } else {
            cur_ev
        };

        let (next_exp, next_gain) = split_ev_32bit(
            next_ev,
            min_exp,
            max_exp,
            min_gain,
            max_gain,
            self.config.priority,
        );
        let changed = next_exp != self.exposure_us || next_gain != self.gain_q8;
        self.ev_units = next_ev;
        self.exposure_us = next_exp;
        self.gain_q8 = next_gain;
        self.ae_state = if next_ev <= min_ev && (luma > target + deadband || highlight_over) {
            AeState::ClampedMin
        } else if next_ev >= max_ev && luma + deadband < target {
            AeState::ClampedMax
        } else {
            AeState::Searching
        };

        AutoExposureOutput {
            exposure_us: self.exposure_us,
            gain_q8: self.gain_q8,
            ev_units: self.ev_units,
            mean_luma,
            ae_state: self.ae_state,
            changed,
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` box decimation from packed `YUV422` `UYVY`
/// (`[U0, Y0, V0, Y1]` per `u32`) directly to `R8` grayscale (`4` pixels per `u32`) at `2x` or
/// `4x` scale.
///
/// Processes output rows in `dst_y_range` and writes them into `dst_band_u32` starting at row `0`
/// (compatible with 2-core / N-core band splitting). Requires `decimation` in `{2, 4}` and
/// `dst_width_px` to be a multiple of `4`; returns without writing on invalid dimensions or
/// insufficient buffer lengths (zero panics, zero `core::fmt`, zero `sb`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_decimated_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    decimation: usize,
    dst_y_range: Range<usize>,
) {
    if !matches!(decimation, 2 | 4)
        || dst_width_px == 0
        || (dst_width_px & 3) != 0
        || dst_y_range.is_empty()
    {
        return;
    }
    let dst_words = dst_width_px / 4;
    let src_words = if decimation == 2 {
        dst_width_px
    } else {
        dst_width_px * 2
    };
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(last_src_row) = dst_y_range
        .end
        .checked_mul(decimation)
        .and_then(|n| n.checked_sub(1))
    else {
        return;
    };
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    const Y_MASK: u32 = 0x00FF_00FF;
    let y_start = dst_y_range.start;

    if decimation == 2 {
        for oy in dst_y_range {
            let sr0 = (oy * 2) * src_stride_u32;
            let sr1 = sr0 + src_stride_u32;
            let r0 = &src_u32[sr0..sr0 + src_words];
            let r1 = &src_u32[sr1..sr1 + src_words];
            let drow = &mut dst_band_u32
                [(oy - y_start) * dst_stride_u32..(oy - y_start) * dst_stride_u32 + dst_words];
            for (dw, d) in drow.iter_mut().enumerate() {
                let s = dw * 4;
                let p0 = ((r0[s] >> 8) & Y_MASK) + ((r1[s] >> 8) & Y_MASK);
                let p1 = ((r0[s + 1] >> 8) & Y_MASK) + ((r1[s + 1] >> 8) & Y_MASK);
                let p2 = ((r0[s + 2] >> 8) & Y_MASK) + ((r1[s + 2] >> 8) & Y_MASK);
                let p3 = ((r0[s + 3] >> 8) & Y_MASK) + ((r1[s + 3] >> 8) & Y_MASK);
                let o0 = ((p0 & 0xFFFF) + (p0 >> 16) + 2) >> 2;
                let o1 = ((p1 & 0xFFFF) + (p1 >> 16) + 2) >> 2;
                let o2 = ((p2 & 0xFFFF) + (p2 >> 16) + 2) >> 2;
                let o3 = ((p3 & 0xFFFF) + (p3 >> 16) + 2) >> 2;
                *d = o0 | (o1 << 8) | (o2 << 16) | (o3 << 24);
            }
        }
    } else {
        for oy in dst_y_range {
            let sr0 = (oy * 4) * src_stride_u32;
            let r0 = &src_u32[sr0..sr0 + src_words];
            let r1 = &src_u32[sr0 + src_stride_u32..sr0 + src_stride_u32 + src_words];
            let r2 = &src_u32[sr0 + 2 * src_stride_u32..sr0 + 2 * src_stride_u32 + src_words];
            let r3 = &src_u32[sr0 + 3 * src_stride_u32..sr0 + 3 * src_stride_u32 + src_words];
            let drow = &mut dst_band_u32
                [(oy - y_start) * dst_stride_u32..(oy - y_start) * dst_stride_u32 + dst_words];
            for (dw, d) in drow.iter_mut().enumerate() {
                let s = dw * 8;
                let mut packed = 0u32;
                let mut k = 0usize;
                while k < 4 {
                    let i = s + k * 2;
                    let acc = ((r0[i] >> 8) & Y_MASK)
                        + ((r0[i + 1] >> 8) & Y_MASK)
                        + ((r1[i] >> 8) & Y_MASK)
                        + ((r1[i + 1] >> 8) & Y_MASK)
                        + ((r2[i] >> 8) & Y_MASK)
                        + ((r2[i + 1] >> 8) & Y_MASK)
                        + ((r3[i] >> 8) & Y_MASK)
                        + ((r3[i + 1] >> 8) & Y_MASK);
                    let o = ((acc & 0xFFFF) + (acc >> 16) + 8) >> 4;
                    packed |= o << (k * 8);
                    k += 1;
                }
                *d = packed;
            }
        }
    }
}

/// Panic-free clamp of `i32` into `0..=255` as `u32` (zero `Ord::clamp`, zero `core::fmt`).
#[inline(always)]
const fn clamp_i32_u8(v: i32) -> u32 {
    if v < 0 {
        0
    } else if v > 255 {
        255
    } else {
        v as u32
    }
}

/// Full-range BT.601 `(Y, U, V)` to little-endian `RGB565` in the low 16 bits of `u32` (pure
/// 32-bit integer arithmetic, zero float, zero `sb`).
#[inline(always)]
const fn bt601_yuv_to_rgb565_le(y: u32, u: u32, v: u32) -> u32 {
    let yi = y as i32;
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    let r = clamp_i32_u8(yi + ((359 * e + 128) >> 8));
    let g = clamp_i32_u8(yi + ((128 - 88 * d - 183 * e) >> 8));
    let b = clamp_i32_u8(yi + ((454 * d + 128) >> 8));
    ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3)
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` box decimation + full-range BT.601 conversion from
/// packed `YUV422` `UYVY` (`[U0, Y0, V0, Y1]` per `u32`) directly to little-endian `RGB565`
/// (`2` pixels per `u32`: `lo16 | (hi16 << 16)`) at `2x` or `4x` scale.
///
/// Processes output rows in `dst_y_range` and writes them into `dst_band_u32` starting at row `0`
/// (compatible with 2-core / N-core band splitting). Requires `decimation` in `{2, 4}` and
/// `dst_width_px` to be a multiple of `2`; returns without writing on invalid dimensions or
/// insufficient buffer lengths (zero float, zero 64-bit div, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_rgb565_le_decimated_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    decimation: usize,
    dst_y_range: Range<usize>,
) {
    if !matches!(decimation, 2 | 4)
        || dst_width_px == 0
        || (dst_width_px & 1) != 0
        || dst_y_range.is_empty()
    {
        return;
    }
    let dst_words = dst_width_px / 2;
    let src_words = if decimation == 2 {
        dst_width_px
    } else {
        dst_width_px * 2
    };
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(last_src_row) = dst_y_range
        .end
        .checked_mul(decimation)
        .and_then(|n| n.checked_sub(1))
    else {
        return;
    };
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    const MASK: u32 = 0x00FF_00FF;
    let y_start = dst_y_range.start;

    if decimation == 2 {
        for oy in dst_y_range {
            let sr0 = (oy * 2) * src_stride_u32;
            let sr1 = sr0 + src_stride_u32;
            let r0 = &src_u32[sr0..sr0 + src_words];
            let r1 = &src_u32[sr1..sr1 + src_words];
            let drow = &mut dst_band_u32
                [(oy - y_start) * dst_stride_u32..(oy - y_start) * dst_stride_u32 + dst_words];
            for (dw, d) in drow.iter_mut().enumerate() {
                let s = dw * 2;
                let a0 = r0[s];
                let b0 = r1[s];
                let y0_acc = ((a0 >> 8) & MASK) + ((b0 >> 8) & MASK);
                let uv0_acc = (a0 & MASK) + (b0 & MASK);
                let p0 = bt601_yuv_to_rgb565_le(
                    ((y0_acc & 0xFFFF) + (y0_acc >> 16) + 2) >> 2,
                    ((uv0_acc & 0xFFFF) + 1) >> 1,
                    ((uv0_acc >> 16) + 1) >> 1,
                );

                let a1 = r0[s + 1];
                let b1 = r1[s + 1];
                let y1_acc = ((a1 >> 8) & MASK) + ((b1 >> 8) & MASK);
                let uv1_acc = (a1 & MASK) + (b1 & MASK);
                let p1 = bt601_yuv_to_rgb565_le(
                    ((y1_acc & 0xFFFF) + (y1_acc >> 16) + 2) >> 2,
                    ((uv1_acc & 0xFFFF) + 1) >> 1,
                    ((uv1_acc >> 16) + 1) >> 1,
                );
                *d = p0 | (p1 << 16);
            }
        }
    } else {
        for oy in dst_y_range {
            let sr0 = (oy * 4) * src_stride_u32;
            let r0 = &src_u32[sr0..sr0 + src_words];
            let r1 = &src_u32[sr0 + src_stride_u32..sr0 + src_stride_u32 + src_words];
            let r2 = &src_u32[sr0 + 2 * src_stride_u32..sr0 + 2 * src_stride_u32 + src_words];
            let r3 = &src_u32[sr0 + 3 * src_stride_u32..sr0 + 3 * src_stride_u32 + src_words];
            let drow = &mut dst_band_u32
                [(oy - y_start) * dst_stride_u32..(oy - y_start) * dst_stride_u32 + dst_words];
            for (dw, d) in drow.iter_mut().enumerate() {
                let s = dw * 4;
                let mut y0_acc = 0u32;
                let mut uv0_acc = 0u32;
                let mut y1_acc = 0u32;
                let mut uv1_acc = 0u32;
                for row in [r0, r1, r2, r3] {
                    let w0 = row[s];
                    let w1 = row[s + 1];
                    y0_acc += ((w0 >> 8) & MASK) + ((w1 >> 8) & MASK);
                    uv0_acc += (w0 & MASK) + (w1 & MASK);
                    let w2 = row[s + 2];
                    let w3 = row[s + 3];
                    y1_acc += ((w2 >> 8) & MASK) + ((w3 >> 8) & MASK);
                    uv1_acc += (w2 & MASK) + (w3 & MASK);
                }
                let p0 = bt601_yuv_to_rgb565_le(
                    ((y0_acc & 0xFFFF) + (y0_acc >> 16) + 8) >> 4,
                    ((uv0_acc & 0xFFFF) + 4) >> 3,
                    ((uv0_acc >> 16) + 4) >> 3,
                );
                let p1 = bt601_yuv_to_rgb565_le(
                    ((y1_acc & 0xFFFF) + (y1_acc >> 16) + 8) >> 4,
                    ((uv1_acc & 0xFFFF) + 4) >> 3,
                    ((uv1_acc >> 16) + 4) >> 3,
                );
                *d = p0 | (p1 << 16);
            }
        }
    }
}

/// Fault/sanity classification verdict returned by [`FrameHealthStats::classify`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum FrameHealthVerdict {
    /// Normal image with healthy dynamic range, valid chroma, and vertical structure.
    Healthy = 0,
    /// Empty or predominantly zero (`0x0000_0000`) frame buffer.
    BlankZero = 1,
    /// Near-zero `U`/`V` chroma (`U < 16 && V < 16`) across the frame (renders bright green in
    /// `YUV422`).
    GreenStall = 2,
    /// Constant or near-constant luma (`luma_max - luma_min <= 2`, e.g. uninitialized sentinel
    /// fill or uniform flat scene).
    FlatConstant = 3,
    /// High dynamic range with near-zero row-to-row vertical variation (frozen vertical color bars
    /// or static stripe pattern).
    VerticalBarsStatic = 4,
}

/// Pure-integer `#![no_std]` frame-sanity and fault-detection statistics.
///
/// Band workers accumulate independent [`FrameHealthStats`] values and combine them via
/// [`FrameHealthStats::merge`] or [`FrameHealthStats::merged`] (exact associative/commutative
/// reduction, zero allocation, zero floating-point, zero 64-bit division, `sb = 0` on RV32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHealthStats {
    /// Minimum luma sample observed (`255` when empty).
    pub luma_min: u32,
    /// Maximum luma sample observed (`0` when empty).
    pub luma_max: u32,
    /// Sum of sampled luma values (`0..=255` per pixel).
    pub luma_sum: u64,
    /// Number of sampled luma pixels.
    pub sample_count: u32,
    /// Number of visited 32-bit words (`2` pixels/word for `UYVY`, `4` pixels/word for `R8`).
    pub word_count: u32,
    /// Number of visited 32-bit words equal to exact `0x0000_0000`.
    pub zero_word_count: u32,
    /// Number of visited `UYVY` words with near-zero chroma (`U < 16 && V < 16`; `0` for `R8`).
    pub green_uv_count: u32,
    /// Sum of `|Y(x, y) - Y(x, y + row_step)|` across adjacent sampled row pairs.
    pub vertical_diff_sum: u64,
    /// Number of luma sample pairs accumulated into `vertical_diff_sum`.
    pub vertical_diff_count: u32,
}

impl Default for FrameHealthStats {
    fn default() -> Self {
        Self::empty()
    }
}

impl FrameHealthStats {
    /// Identity element for [`Self::merge`].
    pub const fn empty() -> Self {
        Self {
            luma_min: 255,
            luma_max: 0,
            luma_sum: 0,
            sample_count: 0,
            word_count: 0,
            zero_word_count: 0,
            green_uv_count: 0,
            vertical_diff_sum: 0,
            vertical_diff_count: 0,
        }
    }

    /// Returns `true` if no samples were accumulated.
    pub const fn is_empty(&self) -> bool {
        self.sample_count == 0
    }

    /// Merges `other` into `self` in place (associative/commutative band reduction).
    pub fn merge(&mut self, other: &Self) {
        *self = self.merged(*other);
    }

    /// Returns the combined statistics of `self` and `other`.
    pub const fn merged(self, other: Self) -> Self {
        Self {
            luma_min: if other.luma_min < self.luma_min {
                other.luma_min
            } else {
                self.luma_min
            },
            luma_max: if other.luma_max > self.luma_max {
                other.luma_max
            } else {
                self.luma_max
            },
            luma_sum: self.luma_sum + other.luma_sum,
            sample_count: self.sample_count + other.sample_count,
            word_count: self.word_count + other.word_count,
            zero_word_count: self.zero_word_count + other.zero_word_count,
            green_uv_count: self.green_uv_count + other.green_uv_count,
            vertical_diff_sum: self.vertical_diff_sum + other.vertical_diff_sum,
            vertical_diff_count: self.vertical_diff_count + other.vertical_diff_count,
        }
    }

    /// Rounded integer mean luma (`0..=255`; `0` when empty).
    pub const fn mean_luma(&self) -> u8 {
        mean_u8_32bit(self.luma_sum, self.sample_count as u64)
    }

    /// Dynamic range `luma_max - luma_min` (`0` when empty).
    pub const fn luma_span(&self) -> u8 {
        if self.sample_count == 0 || self.luma_max < self.luma_min {
            0
        } else {
            (self.luma_max - self.luma_min) as u8
        }
    }

    /// Fraction of visited words equal to `0x0000_0000` in permille (`0..=1000`).
    pub const fn zero_word_permille(&self) -> u16 {
        ratio_permille_32bit(self.zero_word_count, self.word_count)
    }

    /// Fraction of visited words with near-zero `U < 16 && V < 16` chroma in permille (`0..=1000`).
    pub const fn green_uv_permille(&self) -> u16 {
        ratio_permille_32bit(self.green_uv_count, self.word_count)
    }

    /// Classifies frame health into a [`FrameHealthVerdict`] using pure 32-bit integer rules:
    /// 1. Empty or `>= 95%` exact-zero words -> [`FrameHealthVerdict::BlankZero`].
    /// 2. `>= 90%` near-zero `U/V` chroma words -> [`FrameHealthVerdict::GreenStall`].
    /// 3. Luma span `<= 2` -> [`FrameHealthVerdict::FlatConstant`].
    /// 4. Luma span `>= 16` with mean row-to-row vertical delta `<= 0.125` ->
    ///    [`FrameHealthVerdict::VerticalBarsStatic`].
    /// 5. Otherwise -> [`FrameHealthVerdict::Healthy`].
    pub const fn classify(&self) -> FrameHealthVerdict {
        if self.sample_count == 0 || self.word_count == 0 {
            return FrameHealthVerdict::BlankZero;
        }
        if self.zero_word_permille() >= 950 {
            return FrameHealthVerdict::BlankZero;
        }
        if self.green_uv_permille() >= 900 {
            return FrameHealthVerdict::GreenStall;
        }
        let span = self.luma_span();
        if span <= 2 {
            return FrameHealthVerdict::FlatConstant;
        }
        if self.vertical_diff_count > 0
            && span >= 16
            && self.vertical_diff_sum <= (self.vertical_diff_count >> 3) as u64
        {
            return FrameHealthVerdict::VerticalBarsStatic;
        }
        FrameHealthVerdict::Healthy
    }
}

/// Single-pass `#![no_std]` aligned-`u32` `sb = 0` frame-health statistics over rows `y_range` of
/// a packed `YUV422` `UYVY` frame (`[U0, Y0, V0, Y1]` per `u32`).
///
/// Visits rows `y` in `y_range` with `y < height` and `y % row_step.max(1) == 0`, and macropixel
/// columns `0, cstep, 2 * cstep, ...` (`cstep = col_step_pairs.max(1)`) within `0..(width_px / 2)`.
/// Adjacent sampled row pairs `(y, y + rstep)` (when `y + rstep < height`) are owned by the band
/// containing `y`, so partitioning `0..height` at any split points and reducing with
/// [`FrameHealthStats::merge`] yields bit-exact identical results to running `0..height`.
#[allow(clippy::too_many_arguments)]
pub fn uyvy_frame_health_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_pairs: usize,
) -> FrameHealthStats {
    let pairs = width_px / 2;
    if pairs == 0 || height == 0 || y_range.is_empty() || src_stride_u32 < pairs {
        return FrameHealthStats::empty();
    }
    let y_end = y_range.end.min(height);
    if y_range.start >= y_end {
        return FrameHealthStats::empty();
    }
    let rstep = row_step.max(1);
    let cstep = col_step_pairs.max(1);
    let first_y = y_range.start.div_ceil(rstep) * rstep;
    if first_y >= y_end {
        return FrameHealthStats::empty();
    }
    let last_y = first_y + ((y_end - 1 - first_y) / rstep) * rstep;
    let max_accessed_row = if last_y + rstep < height {
        last_y + rstep
    } else {
        last_y
    };
    let Some(req_words) = max_accessed_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(pairs))
    else {
        return FrameHealthStats::empty();
    };
    if src_u32.len() < req_words {
        return FrameHealthStats::empty();
    }

    let mut luma_min = 255u32;
    let mut luma_max = 0u32;
    let mut luma_sum = 0u64;
    let mut word_count = 0u32;
    let mut zero_word_count = 0u32;
    let mut green_uv_count = 0u32;
    let mut vertical_diff_sum = 0u64;
    let mut vertical_diff_count = 0u32;

    let mut y = first_y;
    while y < y_end {
        let row = &src_u32[y * src_stride_u32..y * src_stride_u32 + pairs];
        let mut row_luma = 0u32;
        let mut row_words = 0u32;

        if y + rstep < height {
            let next_row =
                &src_u32[(y + rstep) * src_stride_u32..(y + rstep) * src_stride_u32 + pairs];
            let mut row_vdiff = 0u32;
            let mut x = 0usize;
            while x < pairs {
                let w = row[x];
                let wn = next_row[x];
                let y0 = (w >> 8) & 0xFF;
                let y1 = w >> 24;
                let y0n = (wn >> 8) & 0xFF;
                let y1n = wn >> 24;

                zero_word_count += u32::from(w == 0);
                green_uv_count += u32::from((w & 0x00F0_00F0) == 0);
                row_luma += y0 + y1;
                row_vdiff += y0.abs_diff(y0n) + y1.abs_diff(y1n);

                let lo = if y0 < y1 { y0 } else { y1 };
                let hi = if y0 > y1 { y0 } else { y1 };
                if lo < luma_min {
                    luma_min = lo;
                }
                if hi > luma_max {
                    luma_max = hi;
                }
                row_words += 1;
                x += cstep;
            }
            vertical_diff_sum += u64::from(row_vdiff);
            vertical_diff_count += row_words << 1;
        } else {
            let mut x = 0usize;
            while x < pairs {
                let w = row[x];
                let y0 = (w >> 8) & 0xFF;
                let y1 = w >> 24;

                zero_word_count += u32::from(w == 0);
                green_uv_count += u32::from((w & 0x00F0_00F0) == 0);
                row_luma += y0 + y1;

                let lo = if y0 < y1 { y0 } else { y1 };
                let hi = if y0 > y1 { y0 } else { y1 };
                if lo < luma_min {
                    luma_min = lo;
                }
                if hi > luma_max {
                    luma_max = hi;
                }
                row_words += 1;
                x += cstep;
            }
        }

        luma_sum += u64::from(row_luma);
        word_count += row_words;
        y += rstep;
    }

    FrameHealthStats {
        luma_min,
        luma_max,
        luma_sum,
        sample_count: word_count << 1,
        word_count,
        zero_word_count,
        green_uv_count,
        vertical_diff_sum,
        vertical_diff_count,
    }
}

/// Single-pass `#![no_std]` aligned-`u32` `sb = 0` frame-health statistics over rows `y_range` of
/// an 8-bit grayscale (`R8`) frame (`4` pixels per little-endian `u32`).
///
/// Visits rows `y` in `y_range` with `y < height` and `y % row_step.max(1) == 0`, and 4-pixel
/// word columns `0, cstep, 2 * cstep, ...` (`cstep = col_step_words.max(1)`) within
/// `0..(width_px / 4)`. Partitioning `0..height` at any split points and reducing with
/// [`FrameHealthStats::merge`] yields bit-exact identical results to running `0..height`.
#[allow(clippy::too_many_arguments)]
pub fn r8_frame_health_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_words: usize,
) -> FrameHealthStats {
    let words = width_px / 4;
    if words == 0 || height == 0 || y_range.is_empty() || src_stride_u32 < words {
        return FrameHealthStats::empty();
    }
    let y_end = y_range.end.min(height);
    if y_range.start >= y_end {
        return FrameHealthStats::empty();
    }
    let rstep = row_step.max(1);
    let cstep = col_step_words.max(1);
    let first_y = y_range.start.div_ceil(rstep) * rstep;
    if first_y >= y_end {
        return FrameHealthStats::empty();
    }
    let last_y = first_y + ((y_end - 1 - first_y) / rstep) * rstep;
    let max_accessed_row = if last_y + rstep < height {
        last_y + rstep
    } else {
        last_y
    };
    let Some(req_words) = max_accessed_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return FrameHealthStats::empty();
    };
    if src_u32.len() < req_words {
        return FrameHealthStats::empty();
    }

    let mut luma_min = 255u32;
    let mut luma_max = 0u32;
    let mut luma_sum = 0u64;
    let mut word_count = 0u32;
    let mut zero_word_count = 0u32;
    let mut vertical_diff_sum = 0u64;
    let mut vertical_diff_count = 0u32;

    let mut y = first_y;
    while y < y_end {
        let row = &src_u32[y * src_stride_u32..y * src_stride_u32 + words];
        let mut row_luma = 0u32;
        let mut row_words = 0u32;

        if y + rstep < height {
            let next_row =
                &src_u32[(y + rstep) * src_stride_u32..(y + rstep) * src_stride_u32 + words];
            let mut row_vdiff = 0u32;
            let mut x = 0usize;
            while x < words {
                let w = row[x];
                let wn = next_row[x];
                let p0 = w & 0xFF;
                let p1 = (w >> 8) & 0xFF;
                let p2 = (w >> 16) & 0xFF;
                let p3 = w >> 24;
                let q0 = wn & 0xFF;
                let q1 = (wn >> 8) & 0xFF;
                let q2 = (wn >> 16) & 0xFF;
                let q3 = wn >> 24;

                zero_word_count += u32::from(w == 0);
                row_luma += p0 + p1 + p2 + p3;
                row_vdiff += p0.abs_diff(q0) + p1.abs_diff(q1) + p2.abs_diff(q2) + p3.abs_diff(q3);

                let lo0 = if p0 < p1 { p0 } else { p1 };
                let hi0 = if p0 > p1 { p0 } else { p1 };
                let lo1 = if p2 < p3 { p2 } else { p3 };
                let hi1 = if p2 > p3 { p2 } else { p3 };
                let lo = if lo0 < lo1 { lo0 } else { lo1 };
                let hi = if hi0 > hi1 { hi0 } else { hi1 };
                if lo < luma_min {
                    luma_min = lo;
                }
                if hi > luma_max {
                    luma_max = hi;
                }
                row_words += 1;
                x += cstep;
            }
            vertical_diff_sum += u64::from(row_vdiff);
            vertical_diff_count += row_words << 2;
        } else {
            let mut x = 0usize;
            while x < words {
                let w = row[x];
                let p0 = w & 0xFF;
                let p1 = (w >> 8) & 0xFF;
                let p2 = (w >> 16) & 0xFF;
                let p3 = w >> 24;

                zero_word_count += u32::from(w == 0);
                row_luma += p0 + p1 + p2 + p3;

                let lo0 = if p0 < p1 { p0 } else { p1 };
                let hi0 = if p0 > p1 { p0 } else { p1 };
                let lo1 = if p2 < p3 { p2 } else { p3 };
                let hi1 = if p2 > p3 { p2 } else { p3 };
                let lo = if lo0 < lo1 { lo0 } else { lo1 };
                let hi = if hi0 > hi1 { hi0 } else { hi1 };
                if lo < luma_min {
                    luma_min = lo;
                }
                if hi > luma_max {
                    luma_max = hi;
                }
                row_words += 1;
                x += cstep;
            }
        }

        luma_sum += u64::from(row_luma);
        word_count += row_words;
        y += rstep;
    }

    FrameHealthStats {
        luma_min,
        luma_max,
        luma_sum,
        sample_count: word_count << 2,
        word_count,
        zero_word_count,
        green_uv_count: 0,
        vertical_diff_sum,
        vertical_diff_count,
    }
}

/// Fast full-range BT.601 luma (`0..=255`) from one little-endian `RGB565` pixel in the low 16
/// bits of `u32` (pure 32-bit integer arithmetic, zero float, `sb = 0`).
#[inline(always)]
const fn rgb565_le_luma_u32(px: u32) -> u32 {
    let r5 = (px >> 11) & 0x1F;
    let g6 = (px >> 5) & 0x3F;
    let b5 = px & 0x1F;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    (77 * r + 150 * g + 29 * b + 128) >> 8
}

/// Single-pass `#![no_std]` aligned-`u32` `sb = 0` frame-health statistics over rows `y_range` of
/// a little-endian `RGB565` frame (`2` pixels per `u32`).
///
/// Tracks `BlankZero` (`w == 0`), `GreenStall` (pure-green pixels `R == 0 && B == 0 && G > 0`
/// across both halves of a word, stored in `green_uv_count`), `FlatConstant`, and
/// `VerticalBarsStatic` via [`FrameHealthStats::classify`]. Partitioning `0..height` at any split
/// points and reducing with [`FrameHealthStats::merge`] yields bit-exact identical results to
/// running `0..height`.
#[allow(clippy::too_many_arguments)]
pub fn rgb565_le_frame_health_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_pairs: usize,
) -> FrameHealthStats {
    let pairs = width_px / 2;
    if pairs == 0 || height == 0 || y_range.is_empty() || src_stride_u32 < pairs {
        return FrameHealthStats::empty();
    }
    let y_end = y_range.end.min(height);
    if y_range.start >= y_end {
        return FrameHealthStats::empty();
    }
    let rstep = row_step.max(1);
    let cstep = col_step_pairs.max(1);
    let first_y = y_range.start.div_ceil(rstep) * rstep;
    if first_y >= y_end {
        return FrameHealthStats::empty();
    }
    let last_y = first_y + ((y_end - 1 - first_y) / rstep) * rstep;
    let max_accessed_row = if last_y + rstep < height {
        last_y + rstep
    } else {
        last_y
    };
    let Some(req_words) = max_accessed_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(pairs))
    else {
        return FrameHealthStats::empty();
    };
    if src_u32.len() < req_words {
        return FrameHealthStats::empty();
    }

    let mut luma_min = 255u32;
    let mut luma_max = 0u32;
    let mut luma_sum = 0u64;
    let mut word_count = 0u32;
    let mut zero_word_count = 0u32;
    let mut green_uv_count = 0u32;
    let mut vertical_diff_sum = 0u64;
    let mut vertical_diff_count = 0u32;

    let mut y = first_y;
    while y < y_end {
        let row = &src_u32[y * src_stride_u32..y * src_stride_u32 + pairs];
        let mut row_luma = 0u32;
        let mut row_words = 0u32;

        if y + rstep < height {
            let next_row =
                &src_u32[(y + rstep) * src_stride_u32..(y + rstep) * src_stride_u32 + pairs];
            let mut row_vdiff = 0u32;
            let mut x = 0usize;
            while x < pairs {
                let w = row[x];
                let wn = next_row[x];
                let y0 = rgb565_le_luma_u32(w & 0xFFFF);
                let y1 = rgb565_le_luma_u32(w >> 16);
                let y0n = rgb565_le_luma_u32(wn & 0xFFFF);
                let y1n = rgb565_le_luma_u32(wn >> 16);

                zero_word_count += u32::from(w == 0);
                // Pure green in RGB565 LE: R == 0 && B == 0 (`px & 0xF81F == 0`) and G > 0.
                let pure_green =
                    (w & 0xF81F_F81F) == 0 && (w & 0x07E0) != 0 && (w & 0x07E0_0000) != 0;
                green_uv_count += u32::from(pure_green);
                row_luma += y0 + y1;
                row_vdiff += y0.abs_diff(y0n) + y1.abs_diff(y1n);

                let lo = if y0 < y1 { y0 } else { y1 };
                let hi = if y0 > y1 { y0 } else { y1 };
                if lo < luma_min {
                    luma_min = lo;
                }
                if hi > luma_max {
                    luma_max = hi;
                }
                row_words += 1;
                x += cstep;
            }
            vertical_diff_sum += u64::from(row_vdiff);
            vertical_diff_count += row_words << 1;
        } else {
            let mut x = 0usize;
            while x < pairs {
                let w = row[x];
                let y0 = rgb565_le_luma_u32(w & 0xFFFF);
                let y1 = rgb565_le_luma_u32(w >> 16);

                zero_word_count += u32::from(w == 0);
                let pure_green =
                    (w & 0xF81F_F81F) == 0 && (w & 0x07E0) != 0 && (w & 0x07E0_0000) != 0;
                green_uv_count += u32::from(pure_green);
                row_luma += y0 + y1;

                let lo = if y0 < y1 { y0 } else { y1 };
                let hi = if y0 > y1 { y0 } else { y1 };
                if lo < luma_min {
                    luma_min = lo;
                }
                if hi > luma_max {
                    luma_max = hi;
                }
                row_words += 1;
                x += cstep;
            }
        }

        luma_sum += u64::from(row_luma);
        word_count += row_words;
        y += rstep;
    }

    FrameHealthStats {
        luma_min,
        luma_max,
        luma_sum,
        sample_count: word_count << 1,
        word_count,
        zero_word_count,
        green_uv_count,
        vertical_diff_sum,
        vertical_diff_count,
    }
}

/// Interpolation mode for [`uyvy_to_rgb565_le_roi_scale_band`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum RoiScaleMode {
    /// Nearest-neighbor Q16 ROI sampling (fastest).
    Nearest = 0,
    /// Pure-integer Q16 bilinear interpolation in YUV space before BT.601 conversion.
    Bilinear = 1,
}

/// Samples one `(Y, U, V)` pixel at column `sx` from an aligned `UYVY` row slice (`&[u32]`).
#[inline(always)]
fn sample_uyvy_u32_px(row: &[u32], sx: usize) -> (u32, u32, u32) {
    let w = row[sx >> 1];
    let u = w & 0xFF;
    let v = (w >> 16) & 0xFF;
    let y = (w >> (8 + ((sx & 1) << 4))) & 0xFF;
    (y, u, v)
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` Q16 fixed-point ROI crop + scale + full-range BT.601
/// conversion from packed `YUV422` `UYVY` (`2` pixels per `u32`) to arbitrary `dst_width_px ×
/// dst_height` little-endian `RGB565` (`2` pixels per `u32`).
///
/// Supports both [`RoiScaleMode::Nearest`] and [`RoiScaleMode::Bilinear`] for arbitrary zoom-in
/// or downscale ratios (e.g. digital zoom or fiducial ROI picture-in-picture). Processes output
/// rows `dst_y_range` into `dst_band_u32` starting at row `0` with bit-exact band-split parity.
///
/// Requires `src_width_px` and `dst_width_px` to be non-zero even numbers (`<= 32767`), a valid
/// in-bounds ROI (`roi_x + roi_w <= src_width_px`, `roi_y + roi_h <= src_height`), and sufficient
/// slice lengths; returns without writing on invalid inputs (zero float, zero 64-bit div, zero
/// `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_rgb565_le_roi_scale_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    roi_x: usize,
    roi_y: usize,
    roi_w: usize,
    roi_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    dst_height: usize,
    dst_y_range: Range<usize>,
    mode: RoiScaleMode,
) {
    if src_width_px < 2
        || (src_width_px & 1) != 0
        || src_height == 0
        || src_width_px > 32767
        || src_height > 32767
        || roi_w == 0
        || roi_h == 0
        || dst_width_px == 0
        || (dst_width_px & 1) != 0
        || dst_height == 0
        || dst_width_px > 32767
        || dst_height > 32767
        || dst_y_range.is_empty()
        || dst_y_range.end > dst_height
    {
        return;
    }
    let Some(roi_x_end) = roi_x.checked_add(roi_w) else {
        return;
    };
    let Some(roi_y_end) = roi_y.checked_add(roi_h) else {
        return;
    };
    if roi_x_end > src_width_px || roi_y_end > src_height {
        return;
    }
    let src_words = src_width_px / 2;
    let dst_words = dst_width_px / 2;
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let Some(req_src) = (roi_y_end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let max_x = (roi_x_end - 1) as u32;
    let max_y = (roi_y_end - 1) as u32;
    let y_start = dst_y_range.start;

    match mode {
        RoiScaleMode::Nearest => {
            let step_x_q16 = ((roi_w as u32) << 16) / (dst_width_px as u32);
            let step_y_q16 = ((roi_h as u32) << 16) / (dst_height as u32);
            let x_init_q16 = ((roi_x as u32) << 16) + (step_x_q16 >> 1);
            let mut y_q16 = ((roi_y as u32) << 16)
                + (step_y_q16 >> 1)
                + (y_start as u32).wrapping_mul(step_y_q16);

            for oy in dst_y_range {
                let sy = (y_q16 >> 16).min(max_y) as usize;
                let srow = &src_u32[sy * src_stride_u32..sy * src_stride_u32 + src_words];
                let drow = &mut dst_band_u32
                    [(oy - y_start) * dst_stride_u32..(oy - y_start) * dst_stride_u32 + dst_words];
                let mut x_q16 = x_init_q16;
                for d in drow.iter_mut() {
                    let sx0 = (x_q16 >> 16).min(max_x) as usize;
                    x_q16 = x_q16.wrapping_add(step_x_q16);
                    let sx1 = (x_q16 >> 16).min(max_x) as usize;
                    x_q16 = x_q16.wrapping_add(step_x_q16);

                    let (y0, u0, v0) = sample_uyvy_u32_px(srow, sx0);
                    let (y1, u1, v1) = sample_uyvy_u32_px(srow, sx1);
                    let p0 = bt601_yuv_to_rgb565_le(y0, u0, v0);
                    let p1 = bt601_yuv_to_rgb565_le(y1, u1, v1);
                    *d = p0 | (p1 << 16);
                }
                y_q16 = y_q16.wrapping_add(step_y_q16);
            }
        }
        RoiScaleMode::Bilinear => {
            let step_x_q16 = if roi_w > 1 && dst_width_px > 1 {
                (((roi_w - 1) as u32) << 16) / ((dst_width_px - 1) as u32)
            } else {
                0
            };
            let step_y_q16 = if roi_h > 1 && dst_height > 1 {
                (((roi_h - 1) as u32) << 16) / ((dst_height - 1) as u32)
            } else {
                0
            };
            let x_init_q16 = (roi_x as u32) << 16;
            let mut y_q16 = ((roi_y as u32) << 16) + (y_start as u32).wrapping_mul(step_y_q16);

            for oy in dst_y_range {
                let y0 = (y_q16 >> 16).min(max_y);
                let y1 = (y0 + 1).min(max_y);
                let fy = (y_q16 >> 8) & 0xFF;
                let iy = 256 - fy;
                let row0 = &src_u32
                    [y0 as usize * src_stride_u32..y0 as usize * src_stride_u32 + src_words];
                let row1 = &src_u32
                    [y1 as usize * src_stride_u32..y1 as usize * src_stride_u32 + src_words];
                let drow = &mut dst_band_u32
                    [(oy - y_start) * dst_stride_u32..(oy - y_start) * dst_stride_u32 + dst_words];
                let mut x_q16 = x_init_q16;

                for d in drow.iter_mut() {
                    let mut p = [0u32; 2];
                    for slot in &mut p {
                        let x0 = (x_q16 >> 16).min(max_x);
                        let x1 = (x0 + 1).min(max_x);
                        let fx = (x_q16 >> 8) & 0xFF;
                        let ix = 256 - fx;
                        x_q16 = x_q16.wrapping_add(step_x_q16);

                        let w00 = ix * iy;
                        let w01 = fx * iy;
                        let w10 = ix * fy;
                        let w11 = fx * fy;

                        let (y00, u00, v00) = sample_uyvy_u32_px(row0, x0 as usize);
                        let (y01, u01, v01) = sample_uyvy_u32_px(row0, x1 as usize);
                        let (y10, u10, v10) = sample_uyvy_u32_px(row1, x0 as usize);
                        let (y11, u11, v11) = sample_uyvy_u32_px(row1, x1 as usize);

                        let yv = (w00 * y00 + w01 * y01 + w10 * y10 + w11 * y11 + 32768) >> 16;
                        let uv = (w00 * u00 + w01 * u01 + w10 * u10 + w11 * u11 + 32768) >> 16;
                        let vv = (w00 * v00 + w01 * v01 + w10 * v10 + w11 * v11 + 32768) >> 16;
                        *slot = bt601_yuv_to_rgb565_le(yv, uv, vv);
                    }
                    *d = p[0] | (p[1] << 16);
                }
                y_q16 = y_q16.wrapping_add(step_y_q16);
            }
        }
    }
}

/// Q18 reciprocal table (`round(2^18 / n)` for `n = 1..=16`) matching [`crate::mcu::Btc4x4`] so
/// 4×4 BTC cluster means compile to a single 32-bit multiply + shift with zero division.
const BTC4_RECIP_Q18: [u32; 17] = [
    0, 262_144, 131_072, 87_381, 65_536, 52_429, 43_691, 37_449, 32_768, 29_127, 26_214, 23_831,
    21_845, 20_165, 18_725, 17_476, 16_384,
];

/// Expands a 4-bit row bitmask (`0..16`) into 4 little-endian byte masks (`0x00` or `0xFF`) for
/// branchless 32-bit SWAR `BTC4 -> R8` decoding (64 B `.rodata`).
const BTC4_NIBBLE_MASK: [u32; 16] = [
    0x0000_0000,
    0x0000_00FF,
    0x0000_FF00,
    0x0000_FFFF,
    0x00FF_0000,
    0x00FF_00FF,
    0x00FF_FF00,
    0x00FF_FFFF,
    0xFF00_0000,
    0xFF00_00FF,
    0xFF00_FF00,
    0xFF00_FFFF,
    0xFFFF_0000,
    0xFFFF_00FF,
    0xFFFF_FF00,
    0xFFFF_FFFF,
];

/// Expands a 2-bit selector (`0..4`) into two 16-bit lane masks (`0x0000` or `0xFFFF`) for
/// branchless 32-bit SWAR `BTC4 -> RGB565` LE decoding (16 B `.rodata`).
const BTC4_PAIR_MASK_U32: [u32; 4] = [0x0000_0000, 0x0000_FFFF, 0xFFFF_0000, 0xFFFF_FFFF];

#[inline(always)]
const fn btc4_accum_row_u32(
    w: u32,
    mean: u32,
    base: u32,
    mask: &mut u32,
    sum_hi: &mut u32,
    cnt_hi: &mut u32,
) {
    let p0 = w & 0xFF;
    let p1 = (w >> 8) & 0xFF;
    let p2 = (w >> 16) & 0xFF;
    let p3 = w >> 24;

    let g0 = (p0 >= mean) as u32;
    let g1 = (p1 >= mean) as u32;
    let g2 = (p2 >= mean) as u32;
    let g3 = (p3 >= mean) as u32;

    *mask |= (g0 | (g1 << 1) | (g2 << 2) | (g3 << 3)) << base;
    *cnt_hi += g0 + g1 + g2 + g3;
    *sum_hi += (p0 & 0u32.wrapping_sub(g0))
        + (p1 & 0u32.wrapping_sub(g1))
        + (p2 & 0u32.wrapping_sub(g2))
        + (p3 & 0u32.wrapping_sub(g3));
}

/// Encodes four packed `R8` rows (`w0..w3`, each `[p0, p1, p2, p3]` little-endian) into one
/// little-endian `u32` BTC4 block `[lo: u8, hi: u8, mask_lo: u8, mask_hi: u8]` bit-exact with
/// [`crate::mcu::Btc4x4`], using pure 32-bit branchless arithmetic (`sb = 0`, zero division).
#[inline(never)]
const fn encode_btc4_words_u32(w0: u32, w1: u32, w2: u32, w3: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    let se = (w0 & MASK) + (w1 & MASK) + (w2 & MASK) + (w3 & MASK);
    let so = ((w0 >> 8) & MASK) + ((w1 >> 8) & MASK) + ((w2 >> 8) & MASK) + ((w3 >> 8) & MASK);
    let sum16 = (se & 0xFFFF) + (se >> 16) + (so & 0xFFFF) + (so >> 16);
    let mean = (sum16 + 8) >> 4;

    let mut mask = 0u32;
    let mut sum_hi = 0u32;
    let mut cnt_hi = 0u32;
    btc4_accum_row_u32(w0, mean, 0, &mut mask, &mut sum_hi, &mut cnt_hi);
    btc4_accum_row_u32(w1, mean, 4, &mut mask, &mut sum_hi, &mut cnt_hi);
    btc4_accum_row_u32(w2, mean, 8, &mut mask, &mut sum_hi, &mut cnt_hi);
    btc4_accum_row_u32(w3, mean, 12, &mut mask, &mut sum_hi, &mut cnt_hi);

    if cnt_hi == 0 || cnt_hi >= 16 {
        mean | (mean << 8)
    } else {
        let cnt_lo = 16 - cnt_hi;
        let sum_lo = sum16 - sum_hi;
        let lo = (sum_lo * BTC4_RECIP_Q18[cnt_lo as usize] + (1 << 17)) >> 18;
        let hi = (sum_hi * BTC4_RECIP_Q18[cnt_hi as usize] + (1 << 17)) >> 18;
        lo | (hi << 8) | (mask << 16)
    }
}

/// Extracts four luma bytes `[Y0, Y1, Y2, Y3]` from two packed `UYVY` words
/// (`[U0, Y0, V0, Y1]` and `[U2, Y2, V2, Y3]`).
#[inline(always)]
const fn uyvy_pair_to_y4(a: u32, b: u32) -> u32 {
    ((a >> 8) & 0xFF) | ((a >> 16) & 0xFF00) | ((b << 8) & 0x00FF_0000) | (b & 0xFF00_0000)
}

/// Averages 4 adjacent `2×2` `UYVY` luma cells (2 source rows × 4 `u32` words) into one packed
/// `[Y0, Y1, Y2, Y3]` word, bit-exact with [`uyvy_to_r8_decimated_band`] at `decimation = 2`.
#[inline(never)]
fn uyvy_box2x2_y4(src_u32: &[u32], src_stride_u32: usize, sy: usize, sx_w: usize) -> u32 {
    const Y_MASK: u32 = 0x00FF_00FF;
    let off0 = sy * src_stride_u32 + sx_w;
    let off1 = off0 + src_stride_u32;
    let r0 = &src_u32[off0..off0 + 4];
    let r1 = &src_u32[off1..off1 + 4];
    let p0 = ((r0[0] >> 8) & Y_MASK) + ((r1[0] >> 8) & Y_MASK);
    let p1 = ((r0[1] >> 8) & Y_MASK) + ((r1[1] >> 8) & Y_MASK);
    let p2 = ((r0[2] >> 8) & Y_MASK) + ((r1[2] >> 8) & Y_MASK);
    let p3 = ((r0[3] >> 8) & Y_MASK) + ((r1[3] >> 8) & Y_MASK);
    let y0 = ((p0 & 0xFFFF) + (p0 >> 16) + 2) >> 2;
    let y1 = ((p1 & 0xFFFF) + (p1 >> 16) + 2) >> 2;
    let y2 = ((p2 & 0xFFFF) + (p2 >> 16) + 2) >> 2;
    let y3 = ((p3 & 0xFFFF) + (p3 >> 16) + 2) >> 2;
    y0 | (y1 << 8) | (y2 << 16) | (y3 << 24)
}

/// Averages 4 adjacent `4×4` `UYVY` luma cells (4 source rows × 8 `u32` words) into one packed
/// `[Y0, Y1, Y2, Y3]` word, bit-exact with [`uyvy_to_r8_decimated_band`] at `decimation = 4`.
#[inline(never)]
fn uyvy_box4x4_y4(src_u32: &[u32], src_stride_u32: usize, sy: usize, sx_w: usize) -> u32 {
    const Y_MASK: u32 = 0x00FF_00FF;
    let off0 = sy * src_stride_u32 + sx_w;
    let off1 = off0 + src_stride_u32;
    let off2 = off1 + src_stride_u32;
    let off3 = off2 + src_stride_u32;
    let r0 = &src_u32[off0..off0 + 8];
    let r1 = &src_u32[off1..off1 + 8];
    let r2 = &src_u32[off2..off2 + 8];
    let r3 = &src_u32[off3..off3 + 8];

    let mut packed = 0u32;
    let mut k = 0usize;
    while k < 4 {
        let u = k * 2;
        let acc = ((r0[u] >> 8) & Y_MASK)
            + ((r0[u + 1] >> 8) & Y_MASK)
            + ((r1[u] >> 8) & Y_MASK)
            + ((r1[u + 1] >> 8) & Y_MASK)
            + ((r2[u] >> 8) & Y_MASK)
            + ((r2[u + 1] >> 8) & Y_MASK)
            + ((r3[u] >> 8) & Y_MASK)
            + ((r3[u + 1] >> 8) & Y_MASK);
        let y = ((acc & 0xFFFF) + (acc >> 16) + 8) >> 4;
        packed |= y << (k * 8);
        k += 1;
    }
    packed
}

/// Averages 2 adjacent `5×5` `UYVY` luma cells (5 source rows × 5 `u32` words = 10 source pixels)
/// using exact Q18 reciprocal rounding (`(sum * 10486 + 131072) >> 18 == (sum + 12) / 25` for all
/// `sum` in `0..=6375`).
#[inline(never)]
fn uyvy_box5x5_pair(src_u32: &[u32], src_stride_u32: usize, sy: usize, sx_w: usize) -> (u32, u32) {
    const Y_MASK: u32 = 0x00FF_00FF;
    let mut left = 0u32;
    let mut mid = 0u32;
    let mut right = 0u32;
    let mut row = sy * src_stride_u32 + sx_w;
    let mut dy = 0usize;
    while dy < 5 {
        let s = &src_u32[row..row + 5];
        left += ((s[0] >> 8) & Y_MASK) + ((s[1] >> 8) & Y_MASK);
        mid += (s[2] >> 8) & Y_MASK;
        right += ((s[3] >> 8) & Y_MASK) + ((s[4] >> 8) & Y_MASK);
        row += src_stride_u32;
        dy += 1;
    }
    let sum0 = (left & 0xFFFF) + (left >> 16) + (mid & 0xFFFF);
    let sum1 = (mid >> 16) + (right & 0xFFFF) + (right >> 16);
    let y0 = (sum0 * 10_486 + 131_072) >> 18;
    let y1 = (sum1 * 10_486 + 131_072) >> 18;
    (y0, y1)
}

/// Averages 4 adjacent `5×5` `UYVY` luma cells (5 source rows × 10 `u32` words) into one packed
/// `[Y0, Y1, Y2, Y3]` word.
#[inline(never)]
fn uyvy_box5x5_y4(src_u32: &[u32], src_stride_u32: usize, sy: usize, sx_w: usize) -> u32 {
    let (y0, y1) = uyvy_box5x5_pair(src_u32, src_stride_u32, sy, sx_w);
    let (y2, y3) = uyvy_box5x5_pair(src_u32, src_stride_u32, sy, sx_w + 5);
    y0 | (y1 << 8) | (y2 << 16) | (y3 << 24)
}

#[inline(always)]
fn sample_uyvy_y_u32(row: &[u32], sx: usize) -> u32 {
    let w = row[sx >> 1];
    (w >> (8 + ((sx & 1) << 4))) & 0xFF
}

#[inline(always)]
const fn gray8_to_rgb565_wire_u32<const BIG_ENDIAN: bool>(g: u32) -> u32 {
    let px = ((g & 0xF8) << 8) | ((g & 0xFC) << 3) | (g >> 3);
    if BIG_ENDIAN {
        ((px & 0xFF) << 8) | (px >> 8)
    } else {
        px
    }
}

#[inline(always)]
fn apply_lut_y4(w: u32, lut: &[u8; 256]) -> u32 {
    (lut[(w & 0xFF) as usize] as u32)
        | ((lut[((w >> 8) & 0xFF) as usize] as u32) << 8)
        | ((lut[((w >> 16) & 0xFF) as usize] as u32) << 16)
        | ((lut[(w >> 24) as usize] as u32) << 24)
}

#[inline(always)]
fn encode_btc4_words_opt_lut_u32(
    w0: u32,
    w1: u32,
    w2: u32,
    w3: u32,
    lut: Option<&[u8; 256]>,
) -> u32 {
    if let Some(t) = lut {
        encode_btc4_words_u32(
            apply_lut_y4(w0, t),
            apply_lut_y4(w1, t),
            apply_lut_y4(w2, t),
            apply_lut_y4(w3, t),
        )
    } else {
        encode_btc4_words_u32(w0, w1, w2, w3)
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn uyvy_to_btc4_decimated_core(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    dst_width_px: usize,
    dst_height: usize,
    dst_block_y_range: Range<usize>,
    lut: Option<&[u8; 256]>,
    out_u32: &mut [u32],
) {
    if src_width_px < 2
        || (src_width_px & 1) != 0
        || src_height == 0
        || src_width_px > 32767
        || src_height > 32767
        || dst_width_px == 0
        || dst_height == 0
        || dst_width_px > 32767
        || dst_height > 32767
        || dst_block_y_range.is_empty()
    {
        return;
    }
    let blocks_x = dst_width_px.div_ceil(4);
    let blocks_y = dst_height.div_ceil(4);
    if dst_block_y_range.end > blocks_y {
        return;
    }
    let src_words = src_width_px / 2;
    if src_stride_u32 < src_words {
        return;
    }
    let Some(req_src) = (src_height - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let out_rows = dst_block_y_range.end - dst_block_y_range.start;
    let Some(req_dst) = out_rows.checked_mul(blocks_x) else {
        return;
    };
    if src_u32.len() < req_src || out_u32.len() < req_dst {
        return;
    }

    let start_by = dst_block_y_range.start;
    let dst_aligned4 = (dst_width_px & 3) == 0 && (dst_height & 3) == 0;

    if dst_aligned4 && src_width_px == dst_width_px && src_height == dst_height {
        for by in dst_block_y_range {
            let sy = by * 4;
            let r0 = &src_u32[sy * src_stride_u32..sy * src_stride_u32 + src_words];
            let r1 = &src_u32[(sy + 1) * src_stride_u32..(sy + 1) * src_stride_u32 + src_words];
            let r2 = &src_u32[(sy + 2) * src_stride_u32..(sy + 2) * src_stride_u32 + src_words];
            let r3 = &src_u32[(sy + 3) * src_stride_u32..(sy + 3) * src_stride_u32 + src_words];
            let (c0, _) = r0.as_chunks::<2>();
            let (c1, _) = r1.as_chunks::<2>();
            let (c2, _) = r2.as_chunks::<2>();
            let (c3, _) = r3.as_chunks::<2>();
            let out_off = (by - start_by) * blocks_x;
            let out_row = &mut out_u32[out_off..out_off + blocks_x];
            for ((((d, a0), a1), a2), a3) in out_row.iter_mut().zip(c0).zip(c1).zip(c2).zip(c3) {
                *d = encode_btc4_words_opt_lut_u32(
                    uyvy_pair_to_y4(a0[0], a0[1]),
                    uyvy_pair_to_y4(a1[0], a1[1]),
                    uyvy_pair_to_y4(a2[0], a2[1]),
                    uyvy_pair_to_y4(a3[0], a3[1]),
                    lut,
                );
            }
        }
    } else if dst_aligned4 && src_width_px == dst_width_px * 2 && src_height == dst_height * 2 {
        for by in dst_block_y_range {
            let sy_base = by * 8;
            let out_off = (by - start_by) * blocks_x;
            let out_row = &mut out_u32[out_off..out_off + blocks_x];
            for (bx, d) in out_row.iter_mut().enumerate() {
                let sx_w = bx * 4;
                let w0 = uyvy_box2x2_y4(src_u32, src_stride_u32, sy_base, sx_w);
                let w1 = uyvy_box2x2_y4(src_u32, src_stride_u32, sy_base + 2, sx_w);
                let w2 = uyvy_box2x2_y4(src_u32, src_stride_u32, sy_base + 4, sx_w);
                let w3 = uyvy_box2x2_y4(src_u32, src_stride_u32, sy_base + 6, sx_w);
                *d = encode_btc4_words_opt_lut_u32(w0, w1, w2, w3, lut);
            }
        }
    } else if dst_aligned4 && src_width_px == dst_width_px * 4 && src_height == dst_height * 4 {
        for by in dst_block_y_range {
            let sy_base = by * 16;
            let out_off = (by - start_by) * blocks_x;
            let out_row = &mut out_u32[out_off..out_off + blocks_x];
            for (bx, d) in out_row.iter_mut().enumerate() {
                let sx_w = bx * 8;
                let w0 = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_base, sx_w);
                let w1 = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_base + 4, sx_w);
                let w2 = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_base + 8, sx_w);
                let w3 = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_base + 12, sx_w);
                *d = encode_btc4_words_opt_lut_u32(w0, w1, w2, w3, lut);
            }
        }
    } else if dst_aligned4 && src_width_px == dst_width_px * 5 && src_height == dst_height * 5 {
        for by in dst_block_y_range {
            let sy_base = by * 20;
            let out_off = (by - start_by) * blocks_x;
            let out_row = &mut out_u32[out_off..out_off + blocks_x];
            for (bx, d) in out_row.iter_mut().enumerate() {
                let sx_w = bx * 10;
                let w0 = uyvy_box5x5_y4(src_u32, src_stride_u32, sy_base, sx_w);
                let w1 = uyvy_box5x5_y4(src_u32, src_stride_u32, sy_base + 5, sx_w);
                let w2 = uyvy_box5x5_y4(src_u32, src_stride_u32, sy_base + 10, sx_w);
                let w3 = uyvy_box5x5_y4(src_u32, src_stride_u32, sy_base + 15, sx_w);
                *d = encode_btc4_words_opt_lut_u32(w0, w1, w2, w3, lut);
            }
        }
    } else {
        let step_x_q16 = ((src_width_px as u32) << 16) / (dst_width_px as u32);
        let step_y_q16 = ((src_height as u32) << 16) / (dst_height as u32);
        let half_x = step_x_q16 >> 1;
        let half_y = step_y_q16 >> 1;
        let max_sx = (src_width_px - 1) as u32;
        let max_sy = (src_height - 1) as u32;
        let max_dx = dst_width_px - 1;
        let max_dy = dst_height - 1;

        for by in dst_block_y_range {
            let oy0 = (by * 4).min(max_dy) as u32;
            let oy1 = (by * 4 + 1).min(max_dy) as u32;
            let oy2 = (by * 4 + 2).min(max_dy) as u32;
            let oy3 = (by * 4 + 3).min(max_dy) as u32;

            let sy0 =
                ((oy0.wrapping_mul(step_y_q16).wrapping_add(half_y)) >> 16).min(max_sy) as usize;
            let sy1 =
                ((oy1.wrapping_mul(step_y_q16).wrapping_add(half_y)) >> 16).min(max_sy) as usize;
            let sy2 =
                ((oy2.wrapping_mul(step_y_q16).wrapping_add(half_y)) >> 16).min(max_sy) as usize;
            let sy3 =
                ((oy3.wrapping_mul(step_y_q16).wrapping_add(half_y)) >> 16).min(max_sy) as usize;

            let r0 = &src_u32[sy0 * src_stride_u32..sy0 * src_stride_u32 + src_words];
            let r1 = &src_u32[sy1 * src_stride_u32..sy1 * src_stride_u32 + src_words];
            let r2 = &src_u32[sy2 * src_stride_u32..sy2 * src_stride_u32 + src_words];
            let r3 = &src_u32[sy3 * src_stride_u32..sy3 * src_stride_u32 + src_words];

            let out_off = (by - start_by) * blocks_x;
            let out_row = &mut out_u32[out_off..out_off + blocks_x];
            for (bx, d) in out_row.iter_mut().enumerate() {
                let ox0 = (bx * 4).min(max_dx) as u32;
                let ox1 = (bx * 4 + 1).min(max_dx) as u32;
                let ox2 = (bx * 4 + 2).min(max_dx) as u32;
                let ox3 = (bx * 4 + 3).min(max_dx) as u32;

                let sx0 = ((ox0.wrapping_mul(step_x_q16).wrapping_add(half_x)) >> 16).min(max_sx)
                    as usize;
                let sx1 = ((ox1.wrapping_mul(step_x_q16).wrapping_add(half_x)) >> 16).min(max_sx)
                    as usize;
                let sx2 = ((ox2.wrapping_mul(step_x_q16).wrapping_add(half_x)) >> 16).min(max_sx)
                    as usize;
                let sx3 = ((ox3.wrapping_mul(step_x_q16).wrapping_add(half_x)) >> 16).min(max_sx)
                    as usize;

                let w0 = sample_uyvy_y_u32(r0, sx0)
                    | (sample_uyvy_y_u32(r0, sx1) << 8)
                    | (sample_uyvy_y_u32(r0, sx2) << 16)
                    | (sample_uyvy_y_u32(r0, sx3) << 24);
                let w1 = sample_uyvy_y_u32(r1, sx0)
                    | (sample_uyvy_y_u32(r1, sx1) << 8)
                    | (sample_uyvy_y_u32(r1, sx2) << 16)
                    | (sample_uyvy_y_u32(r1, sx3) << 24);
                let w2 = sample_uyvy_y_u32(r2, sx0)
                    | (sample_uyvy_y_u32(r2, sx1) << 8)
                    | (sample_uyvy_y_u32(r2, sx2) << 16)
                    | (sample_uyvy_y_u32(r2, sx3) << 24);
                let w3 = sample_uyvy_y_u32(r3, sx0)
                    | (sample_uyvy_y_u32(r3, sx1) << 8)
                    | (sample_uyvy_y_u32(r3, sx2) << 16)
                    | (sample_uyvy_y_u32(r3, sx3) << 24);
                *d = encode_btc4_words_opt_lut_u32(w0, w1, w2, w3, lut);
            }
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` single-pass `UYVY -> BTC4` decimated block encoder.
///
/// Directly encodes packed `YUV422` `UYVY` (`[U0, Y0, V0, Y1]` per `u32`) into 4-byte-per-4×4-block
/// BTC4 words (`[lo: u8, hi: u8, mask_lo: u8, mask_hi: u8]` packed little-endian, 100% wire-
/// compatible with [`crate::mcu::Btc4x4`]) over destination block rows `dst_block_y_range` with
/// **zero intermediate `R8` buffer**.
///
/// Specialized exact anti-aliased SWAR box-decimation fast paths handle `1×`, `2×`, `4×` (e.g.
/// `1280×960 -> 320×240`), and `5×` (e.g. `1280×960 -> 256×192`) integer scales when
/// `dst_width_px` and `dst_height` are multiples of `4`; any other scale or non-multiple-of-4
/// destination falls back to pure 32-bit Q16 center-sampled luma extraction with edge clamping.
///
/// Output block rows are written tightly (`dst_width_px.div_ceil(4)` `u32` words per block row)
/// into `out_u32` starting at band-local block row `0`, with bit-exact N-core band split parity.
/// Returns without writing on invalid dimensions or insufficient slice lengths (zero floats, zero
/// 64-bit helpers, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_btc4_decimated_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    dst_width_px: usize,
    dst_height: usize,
    dst_block_y_range: Range<usize>,
    out_u32: &mut [u32],
) {
    uyvy_to_btc4_decimated_core(
        src_u32,
        src_stride_u32,
        src_width_px,
        src_height,
        dst_width_px,
        dst_height,
        dst_block_y_range,
        None,
        out_u32,
    );
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` single-pass `UYVY -> LUT -> BTC4` decimated block
/// encoder.
///
/// Like [`uyvy_to_btc4_decimated_band`], and remaps every decimated luma byte through the 256-byte
/// `lut` (e.g. from [`build_percentile_stretch_lut`]) before 4×4 BTC encoding in **one pass** with
/// **zero intermediate `R8` buffer** (`sb = 0`, zero floats, zero 64-bit helpers, zero `core::fmt`,
/// bit-exact N-core band split parity).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_btc4_lut_decimated_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    dst_width_px: usize,
    dst_height: usize,
    dst_block_y_range: Range<usize>,
    lut: &[u8; 256],
    out_u32: &mut [u32],
) {
    uyvy_to_btc4_decimated_core(
        src_u32,
        src_stride_u32,
        src_width_px,
        src_height,
        dst_width_px,
        dst_height,
        dst_block_y_range,
        Some(lut),
        out_u32,
    );
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` `BTC4 -> R8` luma decoder over block rows
/// `block_y_range`.
///
/// Decodes 4-byte-per-4×4-block BTC4 words (`[lo, hi, mask_lo, mask_hi]` packed little-endian,
/// bit-exact with [`crate::mcu::decode_r8_btc4x4_band`]) directly into packed `R8` grayscale words
/// (`4` pixels per `u32`, little-endian `[p0, p1, p2, p3]`) in `dst_band_u32` starting at band-
/// local pixel row `0`.
///
/// Requires `width_px` to be a non-zero multiple of `4`, `height >= 1`, and sufficient slice
/// lengths; partial bottom block rows (`height % 4 != 0`) write only the remaining rows with
/// aligned `u32` stores. Returns without writing on invalid inputs (zero floats, zero 64-bit
/// helpers, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn btc4_to_r8_band(
    src_blocks_u32: &[u32],
    src_block_stride_u32: usize,
    width_px: usize,
    height: usize,
    block_y_range: Range<usize>,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
) {
    if width_px == 0 || (width_px & 3) != 0 || height == 0 || block_y_range.is_empty() {
        return;
    }
    let blocks_x = width_px / 4;
    let blocks_y = height.div_ceil(4);
    if block_y_range.end > blocks_y || src_block_stride_u32 < blocks_x || dst_stride_u32 < blocks_x
    {
        return;
    }
    let Some(req_src) = (block_y_range.end - 1)
        .checked_mul(src_block_stride_u32)
        .and_then(|n| n.checked_add(blocks_x))
    else {
        return;
    };
    let start_y = block_y_range.start * 4;
    let end_y = (block_y_range.end * 4).min(height);
    let out_rows = end_y - start_y;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(blocks_x))
    else {
        return;
    };
    if src_blocks_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    for by in block_y_range {
        let y0 = by * 4;
        let local_y0 = y0 - start_y;
        let rem_h = (height - y0).min(4);
        let blk_row =
            &src_blocks_u32[by * src_block_stride_u32..by * src_block_stride_u32 + blocks_x];

        if rem_h == 4 {
            let Some((d0_all, rest)) =
                dst_band_u32[local_y0 * dst_stride_u32..].split_at_mut_checked(dst_stride_u32)
            else {
                break;
            };
            let Some((d1_all, rest)) = rest.split_at_mut_checked(dst_stride_u32) else {
                break;
            };
            let Some((d2_all, d3_all)) = rest.split_at_mut_checked(dst_stride_u32) else {
                break;
            };
            let d0 = &mut d0_all[..blocks_x];
            let d1 = &mut d1_all[..blocks_x];
            let d2 = &mut d2_all[..blocks_x];
            let d3 = &mut d3_all[..blocks_x];

            for ((((&blk, o0), o1), o2), o3) in blk_row.iter().zip(d0).zip(d1).zip(d2).zip(d3) {
                let lo = blk & 0xFF;
                let hi = (blk >> 8) & 0xFF;
                let mask = (blk >> 16) as usize;
                let lo4 = lo.wrapping_mul(0x0101_0101);
                let xor4 = (lo ^ hi).wrapping_mul(0x0101_0101);
                *o0 = lo4 ^ (xor4 & BTC4_NIBBLE_MASK[mask & 0xF]);
                *o1 = lo4 ^ (xor4 & BTC4_NIBBLE_MASK[(mask >> 4) & 0xF]);
                *o2 = lo4 ^ (xor4 & BTC4_NIBBLE_MASK[(mask >> 8) & 0xF]);
                *o3 = lo4 ^ (xor4 & BTC4_NIBBLE_MASK[(mask >> 12) & 0xF]);
            }
        } else {
            for r in 0..rem_h {
                let shift = 16 + r * 4;
                let dst_row = &mut dst_band_u32
                    [(local_y0 + r) * dst_stride_u32..(local_y0 + r) * dst_stride_u32 + blocks_x];
                for (&blk, o) in blk_row.iter().zip(dst_row.iter_mut()) {
                    let lo = blk & 0xFF;
                    let hi = (blk >> 8) & 0xFF;
                    let nib = ((blk >> shift) & 0xF) as usize;
                    let lo4 = lo.wrapping_mul(0x0101_0101);
                    let xor4 = (lo ^ hi).wrapping_mul(0x0101_0101);
                    *o = lo4 ^ (xor4 & BTC4_NIBBLE_MASK[nib]);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn btc4_to_rgb565_band_impl<const BIG_ENDIAN: bool>(
    src_blocks_u32: &[u32],
    src_block_stride_u32: usize,
    width_px: usize,
    height: usize,
    block_y_range: Range<usize>,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
) {
    if width_px == 0 || (width_px & 3) != 0 || height == 0 || block_y_range.is_empty() {
        return;
    }
    let blocks_x = width_px / 4;
    let dst_words = width_px / 2;
    let blocks_y = height.div_ceil(4);
    if block_y_range.end > blocks_y || src_block_stride_u32 < blocks_x || dst_stride_u32 < dst_words
    {
        return;
    }
    let Some(req_src) = (block_y_range.end - 1)
        .checked_mul(src_block_stride_u32)
        .and_then(|n| n.checked_add(blocks_x))
    else {
        return;
    };
    let start_y = block_y_range.start * 4;
    let end_y = (block_y_range.end * 4).min(height);
    let out_rows = end_y - start_y;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_blocks_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    for by in block_y_range {
        let y0 = by * 4;
        let local_y0 = y0 - start_y;
        let rem_h = (height - y0).min(4);
        let blk_row =
            &src_blocks_u32[by * src_block_stride_u32..by * src_block_stride_u32 + blocks_x];

        if rem_h == 4 {
            let Some((d0_all, rest)) =
                dst_band_u32[local_y0 * dst_stride_u32..].split_at_mut_checked(dst_stride_u32)
            else {
                break;
            };
            let Some((d1_all, rest)) = rest.split_at_mut_checked(dst_stride_u32) else {
                break;
            };
            let Some((d2_all, d3_all)) = rest.split_at_mut_checked(dst_stride_u32) else {
                break;
            };
            let (q0, _) = d0_all[..dst_words].as_chunks_mut::<2>();
            let (q1, _) = d1_all[..dst_words].as_chunks_mut::<2>();
            let (q2, _) = d2_all[..dst_words].as_chunks_mut::<2>();
            let (q3, _) = d3_all[..dst_words].as_chunks_mut::<2>();

            for ((((&blk, o0), o1), o2), o3) in blk_row.iter().zip(q0).zip(q1).zip(q2).zip(q3) {
                let lo_px = gray8_to_rgb565_wire_u32::<BIG_ENDIAN>(blk & 0xFF);
                let hi_px = gray8_to_rgb565_wire_u32::<BIG_ENDIAN>((blk >> 8) & 0xFF);
                let mask = (blk >> 16) as usize;
                let lo2 = lo_px | (lo_px << 16);
                let diff = lo_px ^ hi_px;
                let xor2 = diff | (diff << 16);

                let n0 = mask & 0xF;
                o0[0] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n0 & 3]);
                o0[1] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n0 >> 2]);

                let n1 = (mask >> 4) & 0xF;
                o1[0] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n1 & 3]);
                o1[1] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n1 >> 2]);

                let n2 = (mask >> 8) & 0xF;
                o2[0] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n2 & 3]);
                o2[1] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n2 >> 2]);

                let n3 = (mask >> 12) & 0xF;
                o3[0] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n3 & 3]);
                o3[1] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[n3 >> 2]);
            }
        } else {
            for r in 0..rem_h {
                let shift = 16 + r * 4;
                let dst_row = &mut dst_band_u32
                    [(local_y0 + r) * dst_stride_u32..(local_y0 + r) * dst_stride_u32 + dst_words];
                let (q, _) = dst_row.as_chunks_mut::<2>();
                for (&blk, o) in blk_row.iter().zip(q) {
                    let lo_px = gray8_to_rgb565_wire_u32::<BIG_ENDIAN>(blk & 0xFF);
                    let hi_px = gray8_to_rgb565_wire_u32::<BIG_ENDIAN>((blk >> 8) & 0xFF);
                    let nib = ((blk >> shift) & 0xF) as usize;
                    let lo2 = lo_px | (lo_px << 16);
                    let diff = lo_px ^ hi_px;
                    let xor2 = diff | (diff << 16);
                    o[0] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[nib & 3]);
                    o[1] = lo2 ^ (xor2 & BTC4_PAIR_MASK_U32[nib >> 2]);
                }
            }
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` `BTC4 -> RGB565` LE grayscale display decoder over
/// block rows `block_y_range`.
///
/// Decodes 4-byte-per-4×4-block BTC4 words (`[lo, hi, mask_lo, mask_hi]` packed little-endian,
/// bit-exact with [`crate::mcu::decode_btc4x4_to_rgb565_le_band`]) directly into packed little-
/// endian `RGB565` pixel pairs (`2` pixels per `u32`, `p0 | (p1 << 16)`) in `dst_band_u32`
/// starting at band-local pixel row `0` with **zero intermediate `R8` buffer**.
///
/// Requires `width_px` to be a non-zero multiple of `4`, `height >= 1`, `dst_stride_u32 >=
/// width_px / 2`, and sufficient slice lengths; partial bottom block rows (`height % 4 != 0`)
/// write only the remaining rows with aligned `u32` stores. Returns without writing on invalid
/// inputs (zero floats, zero 64-bit helpers, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn btc4_to_rgb565_le_band(
    src_blocks_u32: &[u32],
    src_block_stride_u32: usize,
    width_px: usize,
    height: usize,
    block_y_range: Range<usize>,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
) {
    btc4_to_rgb565_band_impl::<false>(
        src_blocks_u32,
        src_block_stride_u32,
        width_px,
        height,
        block_y_range,
        dst_band_u32,
        dst_stride_u32,
    );
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` `BTC4 -> RGB565` BE grayscale display decoder over
/// block rows `block_y_range`.
///
/// Big-endian wire-order twin of [`btc4_to_rgb565_le_band`] (bit-exact with
/// [`crate::mcu::decode_btc4x4_to_rgb565_be_band`]) for SPI `RGB565-BE` displays, writing packed
/// big-endian `RGB565` pixel pairs (`2` pixels per `u32`) in `dst_band_u32` starting at band-local
/// pixel row `0` with **zero intermediate `R8` buffer**.
///
/// Requires `width_px` to be a non-zero multiple of `4`, `height >= 1`, `dst_stride_u32 >=
/// width_px / 2`, and sufficient slice lengths; partial bottom block rows (`height % 4 != 0`)
/// write only the remaining rows with aligned `u32` stores. Returns without writing on invalid
/// inputs (zero floats, zero 64-bit helpers, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn btc4_to_rgb565_be_band(
    src_blocks_u32: &[u32],
    src_block_stride_u32: usize,
    width_px: usize,
    height: usize,
    block_y_range: Range<usize>,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
) {
    btc4_to_rgb565_band_impl::<true>(
        src_blocks_u32,
        src_block_stride_u32,
        width_px,
        height,
        block_y_range,
        dst_band_u32,
        dst_stride_u32,
    );
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` sub-window luma extractor from packed `YUV422` `UYVY`
/// (`[U0, Y0, V0, Y1]` per `u32`) directly into `R8` grayscale (`4` pixels per `u32` store:
/// `[Y0, Y1, Y2, Y3]`).
///
/// Extracts only the ROI `(roi_x, roi_y, roi_w, roi_h)` over ROI-local rows `roi_y_range`
/// (`0..roi_h`), writing into `dst_band_u32` starting at band-local row `0` without touching the
/// rest of the source frame. Both even and odd `roi_x` are supported using pure aligned `u32`
/// loads (`2` words -> `4` luma pixels per store) with bit-exact N-core band split parity.
///
/// Requires `src_width_px` non-zero even, `roi_w` a non-zero multiple of `4`, an in-bounds ROI
/// (`roi_x + roi_w <= src_width_px`, `roi_y + roi_h <= src_height`), and sufficient slice lengths;
/// returns without writing on invalid inputs (zero floats, zero 64-bit helpers, zero `core::fmt`,
/// `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_roi_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    roi_x: usize,
    roi_y: usize,
    roi_w: usize,
    roi_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    roi_y_range: Range<usize>,
) {
    if src_width_px < 2
        || (src_width_px & 1) != 0
        || src_height == 0
        || roi_w == 0
        || (roi_w & 3) != 0
        || roi_h == 0
        || roi_y_range.is_empty()
        || roi_y_range.end > roi_h
    {
        return;
    }
    let Some(roi_x_end) = roi_x.checked_add(roi_w) else {
        return;
    };
    let Some(roi_y_end) = roi_y.checked_add(roi_h) else {
        return;
    };
    if roi_x_end > src_width_px || roi_y_end > src_height {
        return;
    }
    let src_words = src_width_px / 2;
    let dst_words = roi_w / 4;
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let last_src_row = roi_y + roi_y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let out_rows = roi_y_range.end - roi_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let src_x_word = roi_x / 2;
    let y_start = roi_y_range.start;

    if (roi_x & 1) == 0 {
        let src_span = dst_words * 2;
        for ry in roi_y_range {
            let s_off = (roi_y + ry) * src_stride_u32 + src_x_word;
            let (pairs, _) = src_u32[s_off..s_off + src_span].as_chunks::<2>();
            let d_off = (ry - y_start) * dst_stride_u32;
            let drow = &mut dst_band_u32[d_off..d_off + dst_words];
            for (d, &[a, b]) in drow.iter_mut().zip(pairs) {
                *d = uyvy_pair_to_y4(a, b);
            }
        }
    } else {
        let src_span = dst_words * 2;
        for ry in roi_y_range {
            let s_off = (roi_y + ry) * src_stride_u32 + src_x_word;
            let mut prev = src_u32[s_off];
            let (pairs, _) = src_u32[s_off + 1..s_off + 1 + src_span].as_chunks::<2>();
            let d_off = (ry - y_start) * dst_stride_u32;
            let drow = &mut dst_band_u32[d_off..d_off + dst_words];
            for (d, &[mid, next]) in drow.iter_mut().zip(pairs) {
                *d = (prev >> 24)
                    | (mid & 0x0000_FF00)
                    | ((mid >> 8) & 0x00FF_0000)
                    | ((next << 16) & 0xFF00_0000);
                prev = next;
            }
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` subsampled luma histogram over packed `YUV422` `UYVY`
/// (`[U0, Y0, V0, Y1]` per `u32`) for rows in `y_range`.
///
/// Accumulates (`+= 1`) luma counts into `bins` on a globally aligned sampling grid (`y % step_y == 0`
/// with `step_y = row_step.max(1)`, pair column `wx = 0, step_x, 2 * step_x, ... < width_px / 2`
/// with `step_x = col_step_pairs.max(1)`). Zero `bins` before a fresh frame pass; summing per-band
/// `[u32; 256]` arrays across arbitrary splits of `0..height` produces bit-exact identical counts
/// to a single pass.
///
/// Requires `width_px` non-zero even, `height >= 1`, and sufficient `src_u32` length; returns
/// without modifying `bins` on invalid inputs (zero floats, zero 64-bit helpers, zero `core::fmt`,
/// `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_luma_histogram_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_pairs: usize,
    bins: &mut [u32; 256],
) {
    if width_px < 2 || (width_px & 1) != 0 || height == 0 || y_range.is_empty() {
        return;
    }
    let y_end = y_range.end.min(height);
    if y_range.start >= y_end {
        return;
    }
    let step_y = row_step.max(1);
    let step_x = col_step_pairs.max(1);
    let Some(first_y) = y_range.start.div_ceil(step_y).checked_mul(step_y) else {
        return;
    };
    if first_y >= y_end {
        return;
    }
    let src_words = width_px / 2;
    if src_stride_u32 < src_words {
        return;
    }
    let last_y = first_y + ((y_end - 1 - first_y) / step_y) * step_y;
    let Some(req_src) = last_y
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    if src_u32.len() < req_src {
        return;
    }

    let mut y = first_y;
    if step_x == 1 {
        while y < y_end {
            let row = &src_u32[y * src_stride_u32..y * src_stride_u32 + src_words];
            for &w in row {
                bins[((w >> 8) & 0xFF) as usize] += 1;
                bins[(w >> 24) as usize] += 1;
            }
            y += step_y;
        }
    } else {
        while y < y_end {
            let row = &src_u32[y * src_stride_u32..y * src_stride_u32 + src_words];
            let mut x = 0usize;
            while x < src_words {
                let w = row[x];
                bins[((w >> 8) & 0xFF) as usize] += 1;
                bins[(w >> 24) as usize] += 1;
                x += step_x;
            }
            y += step_y;
        }
    }
}

#[inline(always)]
const fn mul_div_1000_u32(n: u32, permille: u32) -> u32 {
    (n / 1000) * permille + ((n % 1000) * permille) / 1000
}

#[inline(always)]
fn fill_identity_lut_256(lut: &mut [u8; 256]) {
    let mut i = 0usize;
    while i < 256 {
        lut[i] = i as u8;
        i += 1;
    }
}

/// Pure `#![no_std]` 32-bit fixed-point percentile contrast-stretch LUT builder.
///
/// Computes the `low_permille`..`high_permille` (`0..=1000`, e.g. `20` and `980` for P2..P98)
/// luma bounds `(lo, hi)` from a 256-bin histogram `bins` and writes a monotonic 256-byte remap
/// table into `lut` mapping `<= lo` to `0`, `>= hi` to `255`, and `(lo..hi)` linearly to `0..255`
/// using one 32-bit reciprocal division (zero floats, zero 64-bit math, zero `core::fmt`).
///
/// Writes the identity LUT (`lut[i] = i`) when `bins` is empty, `low_permille >= high_permille`,
/// or `hi.saturating_sub(lo) < min_span` so sensor noise in pitch-dark or flat scenes is not
/// amplified. Returns the measured `(lo, hi)` percentile bounds (or `(0, 0)` on empty/invalid
/// inputs).
pub fn build_percentile_stretch_lut(
    bins: &[u32; 256],
    low_permille: u16,
    high_permille: u16,
    min_span: u8,
    lut: &mut [u8; 256],
) -> (u8, u8) {
    let mut total = 0u32;
    let mut i = 0usize;
    while i < 256 {
        total = total.saturating_add(bins[i]);
        i += 1;
    }
    let lo_p = (low_permille as u32).min(1000);
    let hi_p = (high_permille as u32).min(1000);
    if total == 0 || lo_p >= hi_p {
        fill_identity_lut_256(lut);
        return (0, 0);
    }

    let last_idx = total - 1;
    let lo_rank = mul_div_1000_u32(last_idx, lo_p);
    let hi_rank = mul_div_1000_u32(last_idx, hi_p);

    let mut lo = 0u8;
    let mut hi = 255u8;
    let mut found_lo = false;
    let mut acc = 0u32;
    let mut b = 0usize;
    while b < 256 {
        acc = acc.saturating_add(bins[b]);
        if !found_lo && acc > lo_rank {
            lo = b as u8;
            found_lo = true;
        }
        if acc > hi_rank {
            hi = b as u8;
            break;
        }
        b += 1;
    }

    let span = hi.saturating_sub(lo);
    if span == 0 || span < min_span {
        fill_identity_lut_256(lut);
        return (lo, hi);
    }

    let span_u32 = span as u32;
    let scale_q16 = ((255u32 << 16) + (span_u32 >> 1)) / span_u32;
    let lo_u32 = lo as u32;
    let hi_u32 = hi as u32;
    let mut v = 0usize;
    while v < 256 {
        let vu = v as u32;
        lut[v] = if vu <= lo_u32 {
            0
        } else if vu >= hi_u32 {
            255
        } else {
            (((vu - lo_u32) * scale_q16 + 32_768) >> 16).min(255) as u8
        };
        v += 1;
    }
    (lo, hi)
}

/// Pure `#![no_std]` aligned-`u32` `sb = 0` single-pass box decimation + 256-byte LUT contrast
/// remap from packed `YUV422` `UYVY` (`[U0, Y0, V0, Y1]` per `u32`) directly to `R8` grayscale
/// (`4` pixels per `u32`) at `1×`, `2×`, or `4×` scale.
///
/// Processes output rows in `dst_y_range` and writes them into `dst_band_u32` starting at row `0`
/// with bit-exact N-core band split parity and bit-exact equivalence to [`uyvy_to_r8_decimated_band`]
/// followed by [`apply_luma_lut_r8_band`]. Requires `decimation` in `{1, 2, 4}` and `dst_width_px`
/// a non-zero multiple of `4`; returns without writing on invalid inputs (zero floats, zero 64-bit
/// helpers, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_lut_decimated_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    decimation: usize,
    dst_y_range: Range<usize>,
    lut: &[u8; 256],
) {
    if !matches!(decimation, 1 | 2 | 4)
        || dst_width_px == 0
        || (dst_width_px & 3) != 0
        || dst_y_range.is_empty()
    {
        return;
    }
    let dst_words = dst_width_px / 4;
    let src_words = match decimation {
        1 => dst_width_px / 2,
        2 => dst_width_px,
        _ => dst_width_px * 2,
    };
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(last_src_row) = dst_y_range
        .end
        .checked_mul(decimation)
        .and_then(|n| n.checked_sub(1))
    else {
        return;
    };
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    match decimation {
        1 => {
            for oy in dst_y_range {
                let s_off = oy * src_stride_u32;
                let (pairs, _) = src_u32[s_off..s_off + src_words].as_chunks::<2>();
                let d_off = (oy - y_start) * dst_stride_u32;
                let drow = &mut dst_band_u32[d_off..d_off + dst_words];
                for (d, &[a, b]) in drow.iter_mut().zip(pairs) {
                    *d = apply_lut_y4(uyvy_pair_to_y4(a, b), lut);
                }
            }
        }
        2 => {
            for oy in dst_y_range {
                let sy = oy * 2;
                let d_off = (oy - y_start) * dst_stride_u32;
                let drow = &mut dst_band_u32[d_off..d_off + dst_words];
                for (dw, d) in drow.iter_mut().enumerate() {
                    *d = apply_lut_y4(uyvy_box2x2_y4(src_u32, src_stride_u32, sy, dw * 4), lut);
                }
            }
        }
        _ => {
            for oy in dst_y_range {
                let sy = oy * 4;
                let d_off = (oy - y_start) * dst_stride_u32;
                let drow = &mut dst_band_u32[d_off..d_off + dst_words];
                for (dw, d) in drow.iter_mut().enumerate() {
                    *d = apply_lut_y4(uyvy_box4x4_y4(src_u32, src_stride_u32, sy, dw * 8), lut);
                }
            }
        }
    }
}

/// Borrowed coarse-grid `(src_x_q4, src_y_q4)` remap descriptor for zero-allocation fixed-point
/// lens undistortion (`4` bytes per control point, e.g. `17 × 13 = 221` points = `884 B` in SRAM
/// for `256 × 192` at `16 px` cell spacing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoarseRemapGridQ4<'a> {
    /// Row-major `grid_w × grid_h` control points `(src_x_q4, src_y_q4)` in Q4 (`16 == 1.0 px`).
    /// Point `(gx, gy)` corresponds to destination coordinate `(gx * cell_step_px, gy * cell_step_px)`.
    pub points: &'a [(i16, i16)],
    /// Number of horizontal control points (`>= 2`).
    pub grid_w: usize,
    /// Number of vertical control points (`>= 2`).
    pub grid_h: usize,
    /// Power-of-two pixel spacing between adjacent grid control points (`16`, `32`, or `64`).
    pub cell_step_px: usize,
}

impl<'a> CoarseRemapGridQ4<'a> {
    /// Returns the required `(grid_w, grid_h)` to cover a `width × height` destination frame at
    /// `cell_step_px` spacing (returns `(0, 0)` if `cell_step_px` is not in `{16, 32, 64}` or a
    /// dimension is zero).
    #[inline(always)]
    pub const fn grid_dims(width: usize, height: usize, cell_step_px: usize) -> (usize, usize) {
        if width == 0 || height == 0 || !matches!(cell_step_px, 16 | 32 | 64) {
            return (0, 0);
        }
        (
            width.div_ceil(cell_step_px) + 1,
            height.div_ceil(cell_step_px) + 1,
        )
    }

    /// Returns the minimum slice length (`grid_w * grid_h`) needed for a `width × height`
    /// destination frame at `cell_step_px` spacing.
    #[inline(always)]
    pub const fn required_len(width: usize, height: usize, cell_step_px: usize) -> usize {
        let (gw, gh) = Self::grid_dims(width, height, cell_step_px);
        gw * gh
    }

    /// Constructs a validated [`CoarseRemapGridQ4`], returning `None` if `cell_step_px` is not in
    /// `{16, 32, 64}`, `grid_w < 2`, `grid_h < 2`, or `points.len() < grid_w * grid_h`.
    #[inline(always)]
    pub const fn new(
        points: &'a [(i16, i16)],
        grid_w: usize,
        grid_h: usize,
        cell_step_px: usize,
    ) -> Option<Self> {
        if grid_w < 2 || grid_h < 2 || !matches!(cell_step_px, 16 | 32 | 64) {
            return None;
        }
        let Some(req) = grid_w.checked_mul(grid_h) else {
            return None;
        };
        if points.len() < req {
            return None;
        }
        Some(Self {
            points,
            grid_w,
            grid_h,
            cell_step_px,
        })
    }

    #[inline(always)]
    const fn cell_shift(&self) -> Option<usize> {
        match self.cell_step_px {
            16 => Some(4),
            32 => Some(5),
            64 => Some(6),
            _ => None,
        }
    }
}

#[inline(always)]
const fn mul_u32_wide(a: u32, b: u32) -> (u32, u32) {
    let a_lo = a & 0xFFFF;
    let a_hi = a >> 16;
    let b_lo = b & 0xFFFF;
    let b_hi = b >> 16;
    let p0 = a_lo * b_lo;
    let p1 = a_lo * b_hi;
    let p2 = a_hi * b_lo;
    let p3 = a_hi * b_hi;
    let mid = (p0 >> 16) + (p1 & 0xFFFF) + (p2 & 0xFFFF);
    let lo = (p0 & 0xFFFF) | (mid << 16);
    let hi = p3 + (p1 >> 16) + (p2 >> 16) + (mid >> 16);
    (hi, lo)
}

/// Pure 32-bit exact `round((a * b) / 2^shift)` (`1 <= shift <= 31`) with zero `u64` operations.
#[inline(never)]
const fn mul_shr_u32_round(a: u32, b: u32, shift: u32) -> u32 {
    let (mut hi, lo_raw) = mul_u32_wide(a, b);
    let half = 1u32 << (shift - 1);
    let (lo, carry) = lo_raw.overflowing_add(half);
    if carry {
        hi = hi.wrapping_add(1);
    }
    if hi >= (1u32 << shift) {
        return u32::MAX;
    }
    (hi << (32 - shift)) | (lo >> shift)
}

/// Pure 32-bit exact signed `round((a * b) / 2^shift)` (`1 <= shift <= 31`) with zero `i64` ops.
#[inline(never)]
const fn mul_shr_i32_round(a: i32, b: i32, shift: u32) -> i32 {
    let neg = (a < 0) ^ (b < 0);
    let mag = mul_shr_u32_round(a.unsigned_abs(), b.unsigned_abs(), shift);
    if neg {
        if mag >= 0x8000_0000 {
            i32::MIN
        } else {
            -(mag as i32)
        }
    } else if mag >= 0x7FFF_FFFF {
        i32::MAX
    } else {
        mag as i32
    }
}

/// Pure 32-bit exact `round((a * b) / d)` (`d > 0`) with zero `u64` operations.
#[inline(never)]
const fn mul_div_u32_round(a: u32, b: u32, d: u32) -> u32 {
    if d == 0 || a == 0 || b == 0 {
        return 0;
    }
    let (mut hi, lo_raw) = mul_u32_wide(a, b);
    let (lo, carry) = lo_raw.overflowing_add(d >> 1);
    if carry {
        hi = hi.wrapping_add(1);
    }
    if hi == 0 {
        return lo / d;
    }
    if hi >= d {
        return u32::MAX;
    }
    let mut rem = hi;
    let mut quot = 0u32;
    let mut cur_lo = lo;
    let mut bit = 0u32;
    while bit < 32 {
        let carry_bit = rem >> 31;
        rem = (rem << 1) | (cur_lo >> 31);
        cur_lo <<= 1;
        quot <<= 1;
        if carry_bit != 0 || rem >= d {
            rem = rem.wrapping_sub(d);
            quot |= 1;
        }
        bit += 1;
    }
    quot
}

#[inline(always)]
const fn clamp_i32_to_i16(v: i32) -> i16 {
    if v < i16::MIN as i32 {
        i16::MIN
    } else if v > i16::MAX as i32 {
        i16::MAX
    } else {
        v as i16
    }
}

/// Pure `#![no_std]` fixed-point Brown-Conrady radial undistortion coarse-grid builder (`sb = 0`,
/// zero floats, zero 64-bit helpers, zero `core::fmt`).
///
/// Populates `out_points[0..grid_w * grid_h]` with Q4 (`16 == 1.0 px`) source coordinates
/// `(src_x_q4, src_y_q4)` mapping each grid node `(u = gx * cell_step_px, v = gy * cell_step_px)`
/// via the calibrated pinhole radial model:
/// - `x_n = (u - cx) / fx`, `y_n = (v - cy) / fy`, `r² = x_n² + y_n²`
/// - `scale = 1 + k1 * r² + k2 * r⁴`
/// - `src_x = cx + (u - cx) * scale`, `src_y = cy + (v - cy) * scale`
///
/// Focal lengths `fx_q8, fy_q8` and principal point `cx_q8, cy_q8` are in Q8 (`256 == 1.0 px`),
/// and `k1_q16, k2_q16` are in Q16 (`65536 == 1.0`, negative `k1` corrects barrel distortion;
/// `k1_q16 == 0 && k2_q16 == 0` yields an exact bit-for-bit identity remap).
///
/// Returns `Some(CoarseRemapGridQ4)` borrowing `out_points` on success, or `None` on invalid
/// parameters (`fx_q8 == 0`, `fy_q8 == 0`, `cell_step_px` not in `{16, 32, 64}`, `width`/`height`
/// zero or `> 2047`, or undersized `out_points`).
#[allow(clippy::too_many_arguments)]
pub fn build_radial_undistort_grid_q4<'a>(
    width: usize,
    height: usize,
    fx_q8: u32,
    fy_q8: u32,
    cx_q8: i32,
    cy_q8: i32,
    k1_q16: i32,
    k2_q16: i32,
    cell_step_px: usize,
    out_points: &'a mut [(i16, i16)],
) -> Option<CoarseRemapGridQ4<'a>> {
    if width == 0
        || height == 0
        || width > 2047
        || height > 2047
        || fx_q8 == 0
        || fy_q8 == 0
        || !matches!(cell_step_px, 16 | 32 | 64)
    {
        return None;
    }
    let (grid_w, grid_h) = CoarseRemapGridQ4::grid_dims(width, height, cell_step_px);
    let req = grid_w.checked_mul(grid_h)?;
    if out_points.len() < req {
        return None;
    }

    let step_i32 = cell_step_px as i32;
    let is_identity = k1_q16 == 0 && k2_q16 == 0;

    for gy in 0..grid_h {
        let v_px = (gy as i32) * step_i32;
        let row_off = gy * grid_w;
        if is_identity {
            let sy_q4 = clamp_i32_to_i16(v_px * 16);
            for gx in 0..grid_w {
                let u_px = (gx as i32) * step_i32;
                out_points[row_off + gx] = (clamp_i32_to_i16(u_px * 16), sy_q4);
            }
            continue;
        }

        let dv_q8 = v_px * 256 - cy_q8;
        let yn_abs_q12 = mul_div_u32_round(dv_q8.unsigned_abs(), 4096, fy_q8);
        let yn2_q12 = mul_shr_u32_round(yn_abs_q12, yn_abs_q12, 12);

        for gx in 0..grid_w {
            let u_px = (gx as i32) * step_i32;
            let du_q8 = u_px * 256 - cx_q8;
            let xn_abs_q12 = mul_div_u32_round(du_q8.unsigned_abs(), 4096, fx_q8);
            let xn2_q12 = mul_shr_u32_round(xn_abs_q12, xn_abs_q12, 12);

            let r2_q12 = xn2_q12.saturating_add(yn2_q12).min(i32::MAX as u32);
            let r4_q12 = mul_shr_u32_round(r2_q12, r2_q12, 12).min(i32::MAX as u32);

            let term1_q16 = mul_shr_i32_round(k1_q16, r2_q12 as i32, 12);
            let term2_q16 = mul_shr_i32_round(k2_q16, r4_q12 as i32, 12);
            let scale_q16 = 65_536i32
                .saturating_add(term1_q16)
                .saturating_add(term2_q16);

            let dx_q8 = mul_shr_i32_round(du_q8, scale_q16, 16);
            let dy_q8 = mul_shr_i32_round(dv_q8, scale_q16, 16);

            let sx_q4 = (cx_q8.saturating_add(dx_q8).saturating_add(8)) >> 4;
            let sy_q4 = (cy_q8.saturating_add(dy_q8).saturating_add(8)) >> 4;
            out_points[row_off + gx] = (clamp_i32_to_i16(sx_q4), clamp_i32_to_i16(sy_q4));
        }
    }

    Some(CoarseRemapGridQ4 {
        points: &out_points[..req],
        grid_w,
        grid_h,
        cell_step_px,
    })
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn sample_r8_q4_bilinear(
    src_r8: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    max_x_q4: i32,
    max_y_q4: i32,
    sx_q4: i32,
    sy_q4: i32,
    border: u32,
) -> u32 {
    if sx_q4 < 0 || sy_q4 < 0 || sx_q4 > max_x_q4 || sy_q4 > max_y_q4 {
        return border;
    }
    let ix = (sx_q4 >> 4) as usize;
    let iy = (sy_q4 >> 4) as usize;
    let fx = (sx_q4 & 15) as u32;
    let fy = (sy_q4 & 15) as u32;
    let ix1 = if ix + 1 < src_width { ix + 1 } else { ix };
    let iy1 = if iy + 1 < src_height { iy + 1 } else { iy };

    let wx0 = 16 - fx;
    let wy0 = 16 - fy;
    let r0 = iy * src_stride;
    let r1 = iy1 * src_stride;
    let p00 = src_r8[r0 + ix] as u32;
    let p10 = src_r8[r0 + ix1] as u32;
    let p01 = src_r8[r1 + ix] as u32;
    let p11 = src_r8[r1 + ix1] as u32;

    let top = p00 * wx0 + p10 * fx;
    let bot = p01 * wx0 + p11 * fx;
    (top * wy0 + bot * fy + 128) >> 8
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn sample_uyvy_y_q4_bilinear(
    src_uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    max_x_q4: i32,
    max_y_q4: i32,
    sx_q4: i32,
    sy_q4: i32,
    border: u32,
) -> u32 {
    if sx_q4 < 0 || sy_q4 < 0 || sx_q4 > max_x_q4 || sy_q4 > max_y_q4 {
        return border;
    }
    let ix = (sx_q4 >> 4) as usize;
    let iy = (sy_q4 >> 4) as usize;
    let fx = (sx_q4 & 15) as u32;
    let fy = (sy_q4 & 15) as u32;
    let ix1 = if ix + 1 < src_width_px { ix + 1 } else { ix };
    let iy1 = if iy + 1 < src_height { iy + 1 } else { iy };

    let wx0 = 16 - fx;
    let wy0 = 16 - fy;
    let r0 = iy * src_stride_u32;
    let r1 = iy1 * src_stride_u32;

    let (p00, p10, p01, p11) = if (ix & 1) == 0 && ix1 == ix + 1 {
        let w0 = src_uyvy_u32[r0 + (ix >> 1)];
        let w1 = src_uyvy_u32[r1 + (ix >> 1)];
        ((w0 >> 8) & 0xFF, w0 >> 24, (w1 >> 8) & 0xFF, w1 >> 24)
    } else {
        let w00 = src_uyvy_u32[r0 + (ix >> 1)];
        let w10 = src_uyvy_u32[r0 + (ix1 >> 1)];
        let w01 = src_uyvy_u32[r1 + (ix >> 1)];
        let w11 = src_uyvy_u32[r1 + (ix1 >> 1)];
        (
            (w00 >> (8 + ((ix & 1) << 4))) & 0xFF,
            (w10 >> (8 + ((ix1 & 1) << 4))) & 0xFF,
            (w01 >> (8 + ((ix & 1) << 4))) & 0xFF,
            (w11 >> (8 + ((ix1 & 1) << 4))) & 0xFF,
        )
    };

    let top = p00 * wx0 + p10 * fx;
    let bot = p01 * wx0 + p11 * fx;
    (top * wy0 + bot * fy + 128) >> 8
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`) coarse-grid Q4 bilinear lens undistortion remapper
/// from `R8` luma into packed `R8` (`4` pixels per `u32` store) over destination rows `dst_y_range`.
///
/// Bilinearly interpolates source coordinates from `grid` across each coarse cell via a zero-
/// division Q10 DDA and samples `src_r8` with exact Q4 (`>> 8` rounded) bilinear interpolation,
/// filling out-of-bounds pixels with `border_value`. Writes rows `dst_y_range` into `dst_band_u32`
/// starting at band-local row `0` with bit-exact N-core band split parity and bit-exact identity
/// when `k1 = k2 = 0`.
///
/// Requires `dst_width_px` a non-zero multiple of `4`, valid `grid` covering `dst_width_px ×
/// dst_height`, and sufficient slice lengths; returns without writing on invalid inputs (zero
/// floats, zero 64-bit helpers, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn remap_r8_bilinear_band(
    src_r8: &[u8],
    src_stride: usize,
    src_width: usize,
    src_height: usize,
    grid: CoarseRemapGridQ4<'_>,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    dst_height: usize,
    dst_y_range: Range<usize>,
    border_value: u8,
) {
    if src_width == 0
        || src_height == 0
        || src_width > 2047
        || src_height > 2047
        || dst_width_px == 0
        || (dst_width_px & 3) != 0
        || dst_height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > dst_height
    {
        return;
    }
    let Some(shift) = grid.cell_shift() else {
        return;
    };
    let (req_gw, req_gh) =
        CoarseRemapGridQ4::grid_dims(dst_width_px, dst_height, grid.cell_step_px);
    if grid.grid_w < req_gw || grid.grid_h < req_gh {
        return;
    }
    let Some(req_grid) = grid.grid_w.checked_mul(grid.grid_h) else {
        return;
    };
    if grid.points.len() < req_grid {
        return;
    }
    let dst_words = dst_width_px / 4;
    if src_stride < src_width || dst_stride_u32 < dst_words {
        return;
    }
    let Some(req_src) = (src_height - 1)
        .checked_mul(src_stride)
        .and_then(|n| n.checked_add(src_width))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_r8.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let mask = grid.cell_step_px - 1;
    let cell_words = grid.cell_step_px / 4;
    let cells_x = dst_width_px.div_ceil(grid.cell_step_px);
    let max_x_q4 = ((src_width - 1) as i32) * 16;
    let max_y_q4 = ((src_height - 1) as i32) * 16;
    let border = border_value as u32;
    let y_start = dst_y_range.start;

    for dy in dst_y_range {
        let gy = dy >> shift;
        let fy = (dy & mask) as i32;
        let g_top = &grid.points[gy * grid.grid_w..(gy + 1) * grid.grid_w];
        let g_bot = &grid.points[(gy + 1) * grid.grid_w..(gy + 2) * grid.grid_w];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + dst_words];

        for gx in 0..cells_x {
            let (x00, y00) = g_top[gx];
            let (x10, y10) = g_top[gx + 1];
            let (x01, y01) = g_bot[gx];
            let (x11, y11) = g_bot[gx + 1];

            let lx = ((x00 as i32) << 6) + ((((x01 as i32 - x00 as i32) * fy) << 6) >> shift);
            let ly = ((y00 as i32) << 6) + ((((y01 as i32 - y00 as i32) * fy) << 6) >> shift);
            let rx = ((x10 as i32) << 6) + ((((x11 as i32 - x10 as i32) * fy) << 6) >> shift);
            let ry = ((y10 as i32) << 6) + ((((y11 as i32 - y10 as i32) * fy) << 6) >> shift);

            let step_x = (rx - lx) >> shift;
            let step_y = (ry - ly) >> shift;
            let mut cx = lx;
            let mut cy = ly;

            let w0 = gx * cell_words;
            let w1 = (w0 + cell_words).min(dst_words);
            for slot in &mut drow[w0..w1] {
                let p0 = sample_r8_q4_bilinear(
                    src_r8,
                    src_stride,
                    src_width,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                let p1 = sample_r8_q4_bilinear(
                    src_r8,
                    src_stride,
                    src_width,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                let p2 = sample_r8_q4_bilinear(
                    src_r8,
                    src_stride,
                    src_width,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                let p3 = sample_r8_q4_bilinear(
                    src_r8,
                    src_stride,
                    src_width,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                *slot = p0 | (p1 << 8) | (p2 << 16) | (p3 << 24);
            }
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`) single-pass coarse-grid Q4 bilinear lens undistortion
/// remapper directly from packed `YUV422` `UYVY` (`[U0, Y0, V0, Y1]` per `u32`) luma into packed
/// `R8` (`4` pixels per `u32` store) over destination rows `dst_y_range` with **zero intermediate
/// `R8` buffer**.
///
/// Bit-exact with extracting the `Y` plane from `src_uyvy_u32` followed by
/// [`remap_r8_bilinear_band`]. Requires `src_width_px` non-zero even (`<= 2046`), `dst_width_px`
/// a non-zero multiple of `4`, valid `grid` covering `dst_width_px × dst_height`, and sufficient
/// slice lengths; returns without writing on invalid inputs (zero floats, zero 64-bit helpers,
/// zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn remap_uyvy_luma_to_r8_band(
    src_uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    grid: CoarseRemapGridQ4<'_>,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    dst_height: usize,
    dst_y_range: Range<usize>,
    border_value: u8,
) {
    if src_width_px < 2
        || (src_width_px & 1) != 0
        || src_height == 0
        || src_width_px > 2046
        || src_height > 2047
        || dst_width_px == 0
        || (dst_width_px & 3) != 0
        || dst_height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > dst_height
    {
        return;
    }
    let Some(shift) = grid.cell_shift() else {
        return;
    };
    let (req_gw, req_gh) =
        CoarseRemapGridQ4::grid_dims(dst_width_px, dst_height, grid.cell_step_px);
    if grid.grid_w < req_gw || grid.grid_h < req_gh {
        return;
    }
    let Some(req_grid) = grid.grid_w.checked_mul(grid.grid_h) else {
        return;
    };
    if grid.points.len() < req_grid {
        return;
    }
    let src_words = src_width_px / 2;
    let dst_words = dst_width_px / 4;
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let Some(req_src) = (src_height - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_uyvy_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let mask = grid.cell_step_px - 1;
    let cell_words = grid.cell_step_px / 4;
    let cells_x = dst_width_px.div_ceil(grid.cell_step_px);
    let max_x_q4 = ((src_width_px - 1) as i32) * 16;
    let max_y_q4 = ((src_height - 1) as i32) * 16;
    let border = border_value as u32;
    let y_start = dst_y_range.start;

    for dy in dst_y_range {
        let gy = dy >> shift;
        let fy = (dy & mask) as i32;
        let g_top = &grid.points[gy * grid.grid_w..(gy + 1) * grid.grid_w];
        let g_bot = &grid.points[(gy + 1) * grid.grid_w..(gy + 2) * grid.grid_w];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + dst_words];

        for gx in 0..cells_x {
            let (x00, y00) = g_top[gx];
            let (x10, y10) = g_top[gx + 1];
            let (x01, y01) = g_bot[gx];
            let (x11, y11) = g_bot[gx + 1];

            let lx = ((x00 as i32) << 6) + ((((x01 as i32 - x00 as i32) * fy) << 6) >> shift);
            let ly = ((y00 as i32) << 6) + ((((y01 as i32 - y00 as i32) * fy) << 6) >> shift);
            let rx = ((x10 as i32) << 6) + ((((x11 as i32 - x10 as i32) * fy) << 6) >> shift);
            let ry = ((y10 as i32) << 6) + ((((y11 as i32 - y10 as i32) * fy) << 6) >> shift);

            let step_x = (rx - lx) >> shift;
            let step_y = (ry - ly) >> shift;
            let mut cx = lx;
            let mut cy = ly;

            let w0 = gx * cell_words;
            let w1 = (w0 + cell_words).min(dst_words);
            for slot in &mut drow[w0..w1] {
                let p0 = sample_uyvy_y_q4_bilinear(
                    src_uyvy_u32,
                    src_stride_u32,
                    src_width_px,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                let p1 = sample_uyvy_y_q4_bilinear(
                    src_uyvy_u32,
                    src_stride_u32,
                    src_width_px,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                let p2 = sample_uyvy_y_q4_bilinear(
                    src_uyvy_u32,
                    src_stride_u32,
                    src_width_px,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                let p3 = sample_uyvy_y_q4_bilinear(
                    src_uyvy_u32,
                    src_stride_u32,
                    src_width_px,
                    src_height,
                    max_x_q4,
                    max_y_q4,
                    (cx + 32) >> 6,
                    (cy + 32) >> 6,
                    border,
                );
                cx += step_x;
                cy += step_y;
                *slot = p0 | (p1 << 8) | (p2 << 16) | (p3 << 24);
            }
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`) 8×8 box-average decimator from packed `YUV422`
/// `UYVY` (`[U0, Y0, V0, Y1]` per `u32`) directly to `R8` grayscale (`4` pixels per `u32`, exact
/// `(sum + 32) >> 6`, e.g. `1280×960 -> 160×120`).
///
/// Accumulates 4 adjacent `8×8` cells (`16` contiguous `u32` words = `64 B` cache line per source
/// row) in 4 SWAR 16-bit lane accumulators (max `32 * 255 = 8160` per lane, zero overflow).
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0` with bit-exact
/// N-core band split parity. Requires `dst_width_px` a non-zero multiple of `4` and sufficient
/// slice lengths; returns without writing on invalid inputs (zero floats, zero division, zero
/// `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_box8_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    dst_y_range: Range<usize>,
) {
    if dst_width_px == 0 || (dst_width_px & 3) != 0 || dst_y_range.is_empty() {
        return;
    }
    let dst_words = dst_width_px / 4;
    let Some(src_words) = dst_width_px.checked_mul(4) else {
        return;
    };
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(last_src_row) = dst_y_range
        .end
        .checked_mul(8)
        .and_then(|n| n.checked_sub(1))
    else {
        return;
    };
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    const Y_MASK: u32 = 0x00FF_00FF;
    let y_start = dst_y_range.start;

    for oy in dst_y_range {
        let sy = oy * 8;
        let d_off = (oy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + dst_words];
        for (dw, d) in drow.iter_mut().enumerate() {
            let mut a0 = 0u32;
            let mut a1 = 0u32;
            let mut a2 = 0u32;
            let mut a3 = 0u32;
            let mut row = sy * src_stride_u32 + dw * 16;
            let mut dy = 0usize;
            while dy < 8 {
                let s = &src_u32[row..row + 16];
                a0 += ((s[0] >> 8) & Y_MASK)
                    + ((s[1] >> 8) & Y_MASK)
                    + ((s[2] >> 8) & Y_MASK)
                    + ((s[3] >> 8) & Y_MASK);
                a1 += ((s[4] >> 8) & Y_MASK)
                    + ((s[5] >> 8) & Y_MASK)
                    + ((s[6] >> 8) & Y_MASK)
                    + ((s[7] >> 8) & Y_MASK);
                a2 += ((s[8] >> 8) & Y_MASK)
                    + ((s[9] >> 8) & Y_MASK)
                    + ((s[10] >> 8) & Y_MASK)
                    + ((s[11] >> 8) & Y_MASK);
                a3 += ((s[12] >> 8) & Y_MASK)
                    + ((s[13] >> 8) & Y_MASK)
                    + ((s[14] >> 8) & Y_MASK)
                    + ((s[15] >> 8) & Y_MASK);
                row += src_stride_u32;
                dy += 1;
            }
            let y0 = ((a0 & 0xFFFF) + (a0 >> 16) + 32) >> 6;
            let y1 = ((a1 & 0xFFFF) + (a1 >> 16) + 32) >> 6;
            let y2 = ((a2 & 0xFFFF) + (a2 >> 16) + 32) >> 6;
            let y3 = ((a3 & 0xFFFF) + (a3 >> 16) + 32) >> 6;
            *d = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`) multi-scale `2× / 4× / 8×` `UYVY -> R8` box
/// pyramid decimator over destination rows `dst_y_range`.
///
/// Dispatches `decimation` in `{2, 4}` to [`uyvy_to_r8_decimated_band`] and `8` to
/// [`uyvy_to_r8_box8_band`] with bit-exact N-core band split parity; returns without writing on
/// unsupported scales or invalid dimensions (`sb = 0`, zero floats, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_pyramid_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_width_px: usize,
    decimation: usize,
    dst_y_range: Range<usize>,
) {
    match decimation {
        2 | 4 => uyvy_to_r8_decimated_band(
            src_u32,
            src_stride_u32,
            dst_band_u32,
            dst_stride_u32,
            dst_width_px,
            decimation,
            dst_y_range,
        ),
        8 => uyvy_to_r8_box8_band(
            src_u32,
            src_stride_u32,
            dst_band_u32,
            dst_stride_u32,
            dst_width_px,
            dst_y_range,
        ),
        _ => {}
    }
}

#[inline(always)]
const fn avg_2x2_r8_pair_u32(top_lo: u32, top_hi: u32, bot_lo: u32, bot_hi: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    let s_lo = (top_lo & MASK) + (bot_lo & MASK) + ((top_lo >> 8) & MASK) + ((bot_lo >> 8) & MASK);
    let s_hi = (top_hi & MASK) + (bot_hi & MASK) + ((top_hi >> 8) & MASK) + ((bot_hi >> 8) & MASK);
    let o0 = ((s_lo & 0xFFFF) + 2) >> 2;
    let o1 = ((s_lo >> 16) + 2) >> 2;
    let o2 = ((s_hi & 0xFFFF) + 2) >> 2;
    let o3 = ((s_hi >> 16) + 2) >> 2;
    o0 | (o1 << 8) | (o2 << 16) | (o3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`) single-pass simultaneous `4× + 8×` `UYVY -> R8`
/// pyramid builder (e.g. `1280×960 UYVY -> 320×240 + 160×120 R8` in **one** sequential read pass
/// over the source buffer).
///
/// For each coarse output row `oy8` in `dst8_y_range` (`0..dst8_height`), reads source rows
/// `oy8 * 8 .. oy8 * 8 + 8` **once** (4 rows at a time), writes two `4×` rows into `dst4_band_u32`
/// (bit-exact with [`uyvy_to_r8_decimated_band`] at `decimation = 4`), and computes the
/// corresponding `8×` row into `dst8_band_u32` purely in registers as the exact 2×2 box average
/// of the `4×` output (`(t0 + t1 + b0 + b1 + 2) >> 2`, zero extra source reads).
///
/// Requires `dst8_width_px` a non-zero multiple of `4` (`dst4_width_px = dst8_width_px * 2`,
/// `src_width_px = dst8_width_px * 8`) and sufficient slice lengths; returns without writing on
/// invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_pyramid_4x_8x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    dst4_band_u32: &mut [u32],
    dst4_stride_u32: usize,
    dst8_band_u32: &mut [u32],
    dst8_stride_u32: usize,
    dst8_width_px: usize,
    dst8_y_range: Range<usize>,
) {
    if dst8_width_px == 0 || (dst8_width_px & 3) != 0 || dst8_y_range.is_empty() {
        return;
    }
    let dst8_words = dst8_width_px / 4;
    let Some(dst4_words) = dst8_words.checked_mul(2) else {
        return;
    };
    let Some(src_words) = dst8_width_px.checked_mul(4) else {
        return;
    };
    if src_stride_u32 < src_words || dst4_stride_u32 < dst4_words || dst8_stride_u32 < dst8_words {
        return;
    }
    let out_rows8 = dst8_y_range.end - dst8_y_range.start;
    let Some(out_rows4) = out_rows8.checked_mul(2) else {
        return;
    };
    let Some(last_src_row) = dst8_y_range
        .end
        .checked_mul(8)
        .and_then(|n| n.checked_sub(1))
    else {
        return;
    };
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let Some(req_dst4) = (out_rows4 - 1)
        .checked_mul(dst4_stride_u32)
        .and_then(|n| n.checked_add(dst4_words))
    else {
        return;
    };
    let Some(req_dst8) = (out_rows8 - 1)
        .checked_mul(dst8_stride_u32)
        .and_then(|n| n.checked_add(dst8_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst4_band_u32.len() < req_dst4 || dst8_band_u32.len() < req_dst8 {
        return;
    }

    let y8_start = dst8_y_range.start;
    for oy8 in dst8_y_range {
        let local_y8 = oy8 - y8_start;
        let local_y4 = local_y8 * 2;
        let sy_top = oy8 * 8;
        let sy_bot = sy_top + 4;

        let Some((d4_top_all, d4_bot_all)) =
            dst4_band_u32[local_y4 * dst4_stride_u32..].split_at_mut_checked(dst4_stride_u32)
        else {
            break;
        };
        let (d4_top, _) = d4_top_all[..dst4_words].as_chunks_mut::<2>();
        let (d4_bot, _) = d4_bot_all[..dst4_words].as_chunks_mut::<2>();
        let d8_off = local_y8 * dst8_stride_u32;
        let d8_row = &mut dst8_band_u32[d8_off..d8_off + dst8_words];

        for (dw8, ((t4, b4), d8)) in d4_top.iter_mut().zip(d4_bot).zip(d8_row).enumerate() {
            let sx_w = dw8 * 16;
            let top_lo = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_top, sx_w);
            let top_hi = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_top, sx_w + 8);
            let bot_lo = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_bot, sx_w);
            let bot_hi = uyvy_box4x4_y4(src_u32, src_stride_u32, sy_bot, sx_w + 8);
            t4[0] = top_lo;
            t4[1] = top_hi;
            b4[0] = bot_lo;
            b4[1] = bot_hi;
            *d8 = avg_2x2_r8_pair_u32(top_lo, top_hi, bot_lo, bot_hi);
        }
    }
}

/// Computes the exact rounded 2×2 box-averaged BT.601 luma byte from two vertically adjacent
/// packed little-endian `RGB565` words (`w0` = top pair, `w1` = bottom pair; `4` pixels total):
/// `Y = (633 * sum(R5) + 608 * sum(G6) + 238 * sum(B5) + 512) >> 10`.
///
/// Maps uniform `[Black, Red, Green, Blue, White]` to exact BT.601 `[0, 77, 150, 29, 255]` with
/// only 3 integer multiplies per 4 source pixels (zero floats, zero division).
#[inline(always)]
const fn rgb565_le_cell2x2_to_luma(w0: u32, w1: u32) -> u32 {
    let r2 = ((w0 >> 11) & 0x001F_001F) + ((w1 >> 11) & 0x001F_001F);
    let g2 = ((w0 >> 5) & 0x003F_003F) + ((w1 >> 5) & 0x003F_003F);
    let b2 = (w0 & 0x001F_001F) + (w1 & 0x001F_001F);
    let r = (r2 & 0xFFFF) + (r2 >> 16);
    let g = (g2 & 0xFFFF) + (g2 >> 16);
    let b = (b2 & 0xFFFF) + (b2 >> 16);
    (r * 633 + g * 608 + b * 238 + 512) >> 10
}

/// Converts two packed LE `RGB565` pixels in `w` (`[px0, px1]`) into `[y0, y1]` packed in bits
/// `0..16`, bit-exact with [`crate::mcu::rgb565_le_to_r8_row`].
#[inline(always)]
const fn rgb565_le_pair_to_y2_u32(w: u32) -> u32 {
    let r = (w >> 11) & 0x001F_001F;
    let g = (w >> 5) & 0x003F_003F;
    let b = w & 0x001F_001F;
    let sum = r
        .wrapping_mul(633)
        .wrapping_add(g.wrapping_mul(608))
        .wrapping_add(b.wrapping_mul(238))
        .wrapping_add(0x0080_0080);
    ((sum >> 8) & 0xFF) | ((sum >> 16) & 0xFF00)
}

#[inline(always)]
fn rgb565_le_box2x2_y4(r0: &[u32], r1: &[u32], sx_w: usize) -> u32 {
    let y0 = rgb565_le_cell2x2_to_luma(r0[sx_w], r1[sx_w]);
    let y1 = rgb565_le_cell2x2_to_luma(r0[sx_w + 1], r1[sx_w + 1]);
    let y2 = rgb565_le_cell2x2_to_luma(r0[sx_w + 2], r1[sx_w + 2]);
    let y3 = rgb565_le_cell2x2_to_luma(r0[sx_w + 3], r1[sx_w + 3]);
    y0 | (y1 << 8) | (y2 << 16) | (y3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass simultaneous `2× + 4×`
/// `RGB565 LE -> R8` multi-scale pyramid builder (e.g. `640×480 RGB565 LE -> 320×240 + 160×120 R8`
/// in **one** sequential read pass over the source buffer).
///
/// For each coarse output row `oy4` in `dst4_y_range` (`0..dst4_height`), reads source rows
/// `oy4 * 4 .. oy4 * 4 + 4` **once**, computes two `2×` BT.601 luma rows into `dst2_band_u32`
/// (`(633 * sum(R5) + 608 * sum(G6) + 238 * sum(B5) + 512) >> 10` per `2×2` cell), and computes
/// the corresponding `4×` row into `dst4_band_u32` purely in registers as the exact `2×2` box
/// average of the `2×` output (`(t0 + t1 + b0 + b1 + 2) >> 2`, zero extra source reads).
///
/// Requires `dst4_width_px` a non-zero multiple of `4` (`dst2_width_px = dst4_width_px * 2`,
/// `src_width_px = dst4_width_px * 4`) and sufficient slice lengths; returns without writing on
/// invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_le_to_r8_pyramid_2x_4x_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    dst2_band_u32: &mut [u32],
    dst2_stride_u32: usize,
    dst4_band_u32: &mut [u32],
    dst4_stride_u32: usize,
    dst4_width_px: usize,
    dst4_y_range: Range<usize>,
) {
    if dst4_width_px == 0 || (dst4_width_px & 3) != 0 || dst4_y_range.is_empty() {
        return;
    }
    let dst4_words = dst4_width_px / 4;
    let Some(dst2_words) = dst4_words.checked_mul(2) else {
        return;
    };
    let Some(src_words) = dst4_width_px.checked_mul(2) else {
        return;
    };
    if src_stride_u32 < src_words || dst2_stride_u32 < dst2_words || dst4_stride_u32 < dst4_words {
        return;
    }
    let out_rows4 = dst4_y_range.end - dst4_y_range.start;
    let Some(out_rows2) = out_rows4.checked_mul(2) else {
        return;
    };
    let Some(last_src_row) = dst4_y_range
        .end
        .checked_mul(4)
        .and_then(|n| n.checked_sub(1))
    else {
        return;
    };
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let Some(req_dst2) = (out_rows2 - 1)
        .checked_mul(dst2_stride_u32)
        .and_then(|n| n.checked_add(dst2_words))
    else {
        return;
    };
    let Some(req_dst4) = (out_rows4 - 1)
        .checked_mul(dst4_stride_u32)
        .and_then(|n| n.checked_add(dst4_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst2_band_u32.len() < req_dst2 || dst4_band_u32.len() < req_dst4 {
        return;
    }

    let y4_start = dst4_y_range.start;
    for oy4 in dst4_y_range {
        let local_y4 = oy4 - y4_start;
        let local_y2 = local_y4 * 2;
        let sy = oy4 * 4;

        let r0 = &src_u32[sy * src_stride_u32..sy * src_stride_u32 + src_words];
        let r1 = &src_u32[(sy + 1) * src_stride_u32..(sy + 1) * src_stride_u32 + src_words];
        let r2 = &src_u32[(sy + 2) * src_stride_u32..(sy + 2) * src_stride_u32 + src_words];
        let r3 = &src_u32[(sy + 3) * src_stride_u32..(sy + 3) * src_stride_u32 + src_words];

        let Some((d2_top_all, d2_bot_all)) =
            dst2_band_u32[local_y2 * dst2_stride_u32..].split_at_mut_checked(dst2_stride_u32)
        else {
            break;
        };
        let (d2_top, _) = d2_top_all[..dst2_words].as_chunks_mut::<2>();
        let (d2_bot, _) = d2_bot_all[..dst2_words].as_chunks_mut::<2>();
        let d4_off = local_y4 * dst4_stride_u32;
        let d4_row = &mut dst4_band_u32[d4_off..d4_off + dst4_words];

        for (dw4, ((t2, b2), d4)) in d2_top.iter_mut().zip(d2_bot).zip(d4_row).enumerate() {
            let sx_w = dw4 * 8;
            let top_lo = rgb565_le_box2x2_y4(r0, r1, sx_w);
            let top_hi = rgb565_le_box2x2_y4(r0, r1, sx_w + 4);
            let bot_lo = rgb565_le_box2x2_y4(r2, r3, sx_w);
            let bot_hi = rgb565_le_box2x2_y4(r2, r3, sx_w + 4);
            t2[0] = top_lo;
            t2[1] = top_hi;
            b2[0] = bot_lo;
            b2[1] = bot_hi;
            *d4 = avg_2x2_r8_pair_u32(top_lo, top_hi, bot_lo, bot_hi);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) sub-window BT.601 luma extractor from
/// packed little-endian `RGB565` (`2` pixels per `u32`) directly into packed `R8` grayscale (`4`
/// pixels per `u32` store: `[Y0, Y1, Y2, Y3]`).
///
/// Extracts only the ROI `(roi_x, roi_y, roi_w, roi_h)` over ROI-local rows `roi_y_range`
/// (`0..roi_h`), writing into `dst_band_u32` starting at band-local row `0` without touching the
/// rest of the source frame. Bit-exact with [`crate::mcu::rgb565_le_to_r8_band`] for both even and
/// odd `roi_x` (`2` aligned `u32` loads -> `1` aligned `u32` store per 4 pixels) with exact N-core
/// band split parity.
///
/// Requires `src_width_px` non-zero even, `roi_w` a non-zero multiple of `4`, an in-bounds ROI
/// (`roi_x + roi_w <= src_width_px`, `roi_y + roi_h <= src_height`), and sufficient slice lengths;
/// returns without writing on invalid inputs (zero floats, zero division, zero `core::fmt`,
/// `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_le_to_r8_roi_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_width_px: usize,
    src_height: usize,
    roi_x: usize,
    roi_y: usize,
    roi_w: usize,
    roi_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    roi_y_range: Range<usize>,
) {
    if src_width_px < 2
        || (src_width_px & 1) != 0
        || src_height == 0
        || roi_w == 0
        || (roi_w & 3) != 0
        || roi_h == 0
        || roi_y_range.is_empty()
        || roi_y_range.end > roi_h
    {
        return;
    }
    let Some(roi_x_end) = roi_x.checked_add(roi_w) else {
        return;
    };
    let Some(roi_y_end) = roi_y.checked_add(roi_h) else {
        return;
    };
    if roi_x_end > src_width_px || roi_y_end > src_height {
        return;
    }
    let src_words = src_width_px / 2;
    let dst_words = roi_w / 4;
    if src_stride_u32 < src_words || dst_stride_u32 < dst_words {
        return;
    }
    let last_src_row = roi_y + roi_y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return;
    };
    let out_rows = roi_y_range.end - roi_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let src_x_word = roi_x / 2;
    let y_start = roi_y_range.start;
    let src_span = dst_words * 2;

    if (roi_x & 1) == 0 {
        for ry in roi_y_range {
            let s_off = (roi_y + ry) * src_stride_u32 + src_x_word;
            let (pairs, _) = src_u32[s_off..s_off + src_span].as_chunks::<2>();
            let d_off = (ry - y_start) * dst_stride_u32;
            let drow = &mut dst_band_u32[d_off..d_off + dst_words];
            for (d, &[a, b]) in drow.iter_mut().zip(pairs) {
                *d = rgb565_le_pair_to_y2_u32(a) | (rgb565_le_pair_to_y2_u32(b) << 16);
            }
        }
    } else {
        for ry in roi_y_range {
            let s_off = (roi_y + ry) * src_stride_u32 + src_x_word;
            let mut prev_y = rgb565_le_pair_to_y2_u32(src_u32[s_off]) >> 8;
            let (pairs, _) = src_u32[s_off + 1..s_off + 1 + src_span].as_chunks::<2>();
            let d_off = (ry - y_start) * dst_stride_u32;
            let drow = &mut dst_band_u32[d_off..d_off + dst_words];
            for (d, &[mid, next]) in drow.iter_mut().zip(pairs) {
                let mid_y = rgb565_le_pair_to_y2_u32(mid);
                let next_y = rgb565_le_pair_to_y2_u32(next);
                *d = prev_y | (mid_y << 8) | ((next_y & 0xFF) << 24);
                prev_y = next_y >> 8;
            }
        }
    }
}

/// Associative focus-sharpness statistics accumulated over a region of interest using the discrete
/// 4-neighbor Laplacian magnitude `|4*c - l - r - u - d|` (`0..=1020`).
///
/// Designed for real-time manual-lens focus metering with exact N-core band reduction via
/// [`Self::merge`] and pure-32-bit [`Self::mean_sharpness_x100`] (zero floats, zero `__udivdi3`,
/// zero `core::fmt`, `sb = 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FocusSharpnessStats {
    /// Sum of discrete Laplacian magnitudes `|4*c - l - r - u - d|` over all sampled ROI pixels.
    pub grad_energy: u64,
    /// Number of interior ROI pixels sampled.
    pub sample_count: u32,
    /// Maximum single-pixel Laplacian magnitude observed (`0..=1020`).
    pub max_grad: u16,
}

impl FocusSharpnessStats {
    /// Identity element for associative band reduction.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            grad_energy: 0,
            sample_count: 0,
            max_grad: 0,
        }
    }

    /// Merges `other` into `self` associatively (bit-exact across arbitrary band splits).
    #[inline(always)]
    pub fn merge(&mut self, other: Self) {
        self.grad_energy = self.grad_energy.saturating_add(other.grad_energy);
        self.sample_count = self.sample_count.saturating_add(other.sample_count);
        if other.max_grad > self.max_grad {
            self.max_grad = other.max_grad;
        }
    }

    /// Pure-functional associative merge of two band summaries.
    #[inline(always)]
    pub const fn merged(self, other: Self) -> Self {
        Self {
            grad_energy: self.grad_energy.saturating_add(other.grad_energy),
            sample_count: self.sample_count.saturating_add(other.sample_count),
            max_grad: if other.max_grad > self.max_grad {
                other.max_grad
            } else {
                self.max_grad
            },
        }
    }

    /// Returns `round(grad_energy * 100 / sample_count)` (`0` when `sample_count == 0`, saturating
    /// to `u32::MAX`) using pure 32-bit arithmetic with **zero `__udivdi3` / `__muldi3` helpers**
    /// on RV32.
    pub const fn mean_sharpness_x100(&self) -> u32 {
        let d = self.sample_count;
        if d == 0 || self.grad_energy == 0 {
            return 0;
        }
        let lo_in = self.grad_energy as u32;
        let hi_in = (self.grad_energy >> 32) as u32;
        let (c_hi, lo_mul) = mul_u32_wide(lo_in, 100);
        let mut hi = hi_in.saturating_mul(100).saturating_add(c_hi);
        let (lo, carry) = lo_mul.overflowing_add(d >> 1);
        if carry {
            hi = hi.saturating_add(1);
        }
        if hi == 0 {
            return lo / d;
        }
        if hi >= d {
            return u32::MAX;
        }
        let mut rem = hi;
        let mut quot = 0u32;
        let mut cur_lo = lo;
        let mut bit = 0u32;
        while bit < 32 {
            let carry_bit = rem >> 31;
            rem = (rem << 1) | (cur_lo >> 31);
            cur_lo <<= 1;
            quot <<= 1;
            if carry_bit != 0 || rem >= d {
                rem = rem.wrapping_sub(d);
                quot |= 1;
            }
            bit += 1;
        }
        quot
    }
}

#[inline(always)]
const fn laplacian_mag_u32(c: u32, l: u32, r: u32, u: u32, d: u32) -> u32 {
    (c << 2).abs_diff(l + r + u + d)
}

#[inline(always)]
fn sample_r8_u32_px(row: &[u32], x: usize) -> u32 {
    (row[x >> 2] >> ((x & 3) << 3)) & 0xFF
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`) manual-lens focus sharpness meter over packed
/// `YUV422` `UYVY` (`[U0, Y0, V0, Y1]` per `u32`).
///
/// Samples interior pixels inside the intersection of `(roi_x, roi_y, roi_w, roi_h)`, `[1..width-1,
/// 1..height-1]`, and `y_range` on a globally aligned row grid (`y % row_step.max(1) == 0`),
/// accumulating discrete 4-neighbor Laplacian magnitude `|4*c - l - r - u - d|` into
/// [`FocusSharpnessStats`]. Partitioning `0..height` at any split points and reducing with
/// [`FocusSharpnessStats::merge`] produces bit-exact identical results to a single pass.
///
/// Returns [`FocusSharpnessStats::empty`] on invalid dimensions or insufficient slice length (zero
/// floats, zero 64-bit helpers, zero `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_focus_sharpness_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    roi_x: usize,
    roi_y: usize,
    roi_w: usize,
    roi_h: usize,
    y_range: Range<usize>,
    row_step: usize,
) -> FocusSharpnessStats {
    if width_px < 4 || (width_px & 1) != 0 || height < 3 || y_range.is_empty() {
        return FocusSharpnessStats::empty();
    }
    let rx0 = roi_x.max(1);
    let rx1 = roi_x.saturating_add(roi_w).min(width_px - 1);
    let ry0 = roi_y.max(1).max(y_range.start);
    let ry1 = roi_y.saturating_add(roi_h).min(height - 1).min(y_range.end);
    if rx0 >= rx1 || ry0 >= ry1 {
        return FocusSharpnessStats::empty();
    }
    let step_y = row_step.max(1);
    let Some(first_y) = ry0.div_ceil(step_y).checked_mul(step_y) else {
        return FocusSharpnessStats::empty();
    };
    if first_y >= ry1 {
        return FocusSharpnessStats::empty();
    }
    let src_words = width_px / 2;
    if src_stride_u32 < src_words {
        return FocusSharpnessStats::empty();
    }
    let last_y = first_y + ((ry1 - 1 - first_y) / step_y) * step_y;
    let Some(req_src) = (last_y + 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return FocusSharpnessStats::empty();
    };
    if src_u32.len() < req_src {
        return FocusSharpnessStats::empty();
    }

    let mut grad_energy = 0u64;
    let mut sample_count = 0u32;
    let mut max_grad = 0u32;
    let row_samples = (rx1 - rx0) as u32;

    let mut y = first_y;
    while y < ry1 {
        let up = &src_u32[(y - 1) * src_stride_u32..(y - 1) * src_stride_u32 + src_words];
        let mid = &src_u32[y * src_stride_u32..y * src_stride_u32 + src_words];
        let dn = &src_u32[(y + 1) * src_stride_u32..(y + 1) * src_stride_u32 + src_words];

        let mut row_sum = 0u32;
        let mut x = rx0;

        // Leading odd x pixel so the bulk loop steps by aligned UYVY pixel pairs (2 px / word).
        if (x & 1) != 0 {
            let c = sample_uyvy_y_u32(mid, x);
            let l = sample_uyvy_y_u32(mid, x - 1);
            let r = sample_uyvy_y_u32(mid, x + 1);
            let u = sample_uyvy_y_u32(up, x);
            let d = sample_uyvy_y_u32(dn, x);
            let g = laplacian_mag_u32(c, l, r, u, d);
            row_sum += g;
            if g > max_grad {
                max_grad = g;
            }
            x += 1;
        }

        // Bulk aligned pair loop: 1 word load per row yields both even (c0) and odd (c1) pixels.
        let mut prev_r = sample_uyvy_y_u32(mid, x - 1);
        let pair_end = rx1 & !1;
        while x < pair_end {
            let wx = x >> 1;
            let wm = mid[wx];
            let wu = up[wx];
            let wd = dn[wx];
            let wnext = mid[wx + 1];

            let c0 = (wm >> 8) & 0xFF;
            let c1 = wm >> 24;
            let u0 = (wu >> 8) & 0xFF;
            let u1 = wu >> 24;
            let d0 = (wd >> 8) & 0xFF;
            let d1 = wd >> 24;
            let next_l = (wnext >> 8) & 0xFF;

            let g0 = laplacian_mag_u32(c0, prev_r, c1, u0, d0);
            let g1 = laplacian_mag_u32(c1, c0, next_l, u1, d1);
            row_sum += g0 + g1;
            if g0 > max_grad {
                max_grad = g0;
            }
            if g1 > max_grad {
                max_grad = g1;
            }
            prev_r = c1;
            x += 2;
        }

        // Trailing even pixel when rx1 is odd.
        if x < rx1 {
            let c = sample_uyvy_y_u32(mid, x);
            let l = prev_r;
            let r = sample_uyvy_y_u32(mid, x + 1);
            let u = sample_uyvy_y_u32(up, x);
            let d = sample_uyvy_y_u32(dn, x);
            let g = laplacian_mag_u32(c, l, r, u, d);
            row_sum += g;
            if g > max_grad {
                max_grad = g;
            }
        }

        grad_energy = grad_energy.saturating_add(row_sum as u64);
        sample_count = sample_count.saturating_add(row_samples);
        y += step_y;
    }

    FocusSharpnessStats {
        grad_energy,
        sample_count,
        max_grad: max_grad as u16,
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`) manual-lens focus sharpness meter over packed `R8`
/// grayscale (`4` pixels per `u32`).
///
/// Exact `R8` counterpart of [`uyvy_focus_sharpness_band`]: samples interior pixels inside the
/// intersection of `(roi_x, roi_y, roi_w, roi_h)`, `[1..width-1, 1..height-1]`, and `y_range` on a
/// globally aligned row grid (`y % row_step.max(1) == 0`), accumulating discrete 4-neighbor
/// Laplacian magnitude `|4*c - l - r - u - d|` into [`FocusSharpnessStats`] with exact N-core
/// associative merge parity.
///
/// Requires `width_px` a multiple of `4` (`>= 4`) and `height >= 3`; returns
/// [`FocusSharpnessStats::empty`] on invalid inputs (zero floats, zero 64-bit helpers, zero
/// `core::fmt`, `sb = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_focus_sharpness_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    roi_x: usize,
    roi_y: usize,
    roi_w: usize,
    roi_h: usize,
    y_range: Range<usize>,
    row_step: usize,
) -> FocusSharpnessStats {
    if width_px < 4 || (width_px & 3) != 0 || height < 3 || y_range.is_empty() {
        return FocusSharpnessStats::empty();
    }
    let rx0 = roi_x.max(1);
    let rx1 = roi_x.saturating_add(roi_w).min(width_px - 1);
    let ry0 = roi_y.max(1).max(y_range.start);
    let ry1 = roi_y.saturating_add(roi_h).min(height - 1).min(y_range.end);
    if rx0 >= rx1 || ry0 >= ry1 {
        return FocusSharpnessStats::empty();
    }
    let step_y = row_step.max(1);
    let Some(first_y) = ry0.div_ceil(step_y).checked_mul(step_y) else {
        return FocusSharpnessStats::empty();
    };
    if first_y >= ry1 {
        return FocusSharpnessStats::empty();
    }
    let src_words = width_px / 4;
    if src_stride_u32 < src_words {
        return FocusSharpnessStats::empty();
    }
    let last_y = first_y + ((ry1 - 1 - first_y) / step_y) * step_y;
    let Some(req_src) = (last_y + 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return FocusSharpnessStats::empty();
    };
    if src_u32.len() < req_src {
        return FocusSharpnessStats::empty();
    }

    let mut grad_energy = 0u64;
    let mut sample_count = 0u32;
    let mut max_grad = 0u32;
    let row_samples = (rx1 - rx0) as u32;

    let mut y = first_y;
    while y < ry1 {
        let up = &src_u32[(y - 1) * src_stride_u32..(y - 1) * src_stride_u32 + src_words];
        let mid = &src_u32[y * src_stride_u32..y * src_stride_u32 + src_words];
        let dn = &src_u32[(y + 1) * src_stride_u32..(y + 1) * src_stride_u32 + src_words];

        let mut row_sum = 0u32;
        let mut x = rx0;

        // Leading unaligned pixels until x is a multiple of 4.
        let head_end = rx0.div_ceil(4).saturating_mul(4).min(rx1);
        while x < head_end {
            let c = sample_r8_u32_px(mid, x);
            let l = sample_r8_u32_px(mid, x - 1);
            let r = sample_r8_u32_px(mid, x + 1);
            let u = sample_r8_u32_px(up, x);
            let d = sample_r8_u32_px(dn, x);
            let g = laplacian_mag_u32(c, l, r, u, d);
            row_sum += g;
            if g > max_grad {
                max_grad = g;
            }
            x += 1;
        }

        // Bulk aligned 4-pixel word loop (1 word load per row -> 4 pixels).
        let bulk_end = rx1 & !3;
        if x < bulk_end {
            let mut prev_r = sample_r8_u32_px(mid, x - 1);
            while x < bulk_end {
                let wx = x >> 2;
                let wm = mid[wx];
                let wu = up[wx];
                let wd = dn[wx];
                let next_l = mid[wx + 1] & 0xFF;

                let c0 = wm & 0xFF;
                let c1 = (wm >> 8) & 0xFF;
                let c2 = (wm >> 16) & 0xFF;
                let c3 = wm >> 24;

                let g0 = laplacian_mag_u32(c0, prev_r, c1, wu & 0xFF, wd & 0xFF);
                let g1 = laplacian_mag_u32(c1, c0, c2, (wu >> 8) & 0xFF, (wd >> 8) & 0xFF);
                let g2 = laplacian_mag_u32(c2, c1, c3, (wu >> 16) & 0xFF, (wd >> 16) & 0xFF);
                let g3 = laplacian_mag_u32(c3, c2, next_l, wu >> 24, wd >> 24);

                row_sum += g0 + g1 + g2 + g3;
                let m01 = if g0 > g1 { g0 } else { g1 };
                let m23 = if g2 > g3 { g2 } else { g3 };
                let m = if m01 > m23 { m01 } else { m23 };
                if m > max_grad {
                    max_grad = m;
                }
                prev_r = c3;
                x += 4;
            }
        }

        // Trailing pixels when rx1 is not a multiple of 4.
        while x < rx1 {
            let c = sample_r8_u32_px(mid, x);
            let l = sample_r8_u32_px(mid, x - 1);
            let r = sample_r8_u32_px(mid, x + 1);
            let u = sample_r8_u32_px(up, x);
            let d = sample_r8_u32_px(dn, x);
            let g = laplacian_mag_u32(c, l, r, u, d);
            row_sum += g;
            if g > max_grad {
                max_grad = g;
            }
            x += 1;
        }

        grad_energy = grad_energy.saturating_add(row_sum as u64);
        sample_count = sample_count.saturating_add(row_samples);
        y += step_y;
    }

    FocusSharpnessStats {
        grad_energy,
        sample_count,
        max_grad: max_grad as u16,
    }
}

#[inline(always)]
const fn vcol4_sum_u32(t: u32, m: u32, b: u32) -> (u32, u32, u32, u32) {
    const MASK: u32 = 0x00FF_00FF;
    let ve = (t & MASK) + (m & MASK) + (b & MASK);
    let vo = ((t >> 8) & MASK) + ((m >> 8) & MASK) + ((b >> 8) & MASK);
    (ve & 0xFFFF, vo & 0xFFFF, ve >> 16, vo >> 16)
}

#[inline(always)]
const fn pack_box3x3_word(prev: u32, v0: u32, v1: u32, v2: u32, v3: u32, next: u32) -> u32 {
    // Exact (sum + 4) / 9 == ((sum + 4) * 3641) >> 15 for all sum in 0..=2295.
    let y0 = ((prev + v0 + v1 + 4) * 3641) >> 15;
    let y1 = ((v0 + v1 + v2 + 4) * 3641) >> 15;
    let y2 = ((v1 + v2 + v3 + 4) * 3641) >> 15;
    let y3 = ((v2 + v3 + next + 4) * 3641) >> 15;
    y0 | (y1 << 8) | (y2 << 16) | (y3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 3×3 box blur filter over packed `R8`
/// grayscale (`4` pixels per `u32` load & store) with clamped borders and exact N-core band split
/// parity.
///
/// Uses a sliding 4-column SWAR vertical-sum accumulator (`3` aligned `u32` loads -> `1` aligned
/// `u32` store per 4 pixels, zero redundant source loads) and exact division-free reciprocal
/// multiply `((sum + 4) * 3641) >> 15 == (sum + 4) / 9` for all `sum` in `0..=2295`.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns
/// without writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`,
/// `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_box_blur_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let last_src_row = (dst_y_range.end).min(height - 1);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let max_y = height - 1;
    let y_start = dst_y_range.start;

    for dy in dst_y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + row_words];

        let (mut v0, mut v1, mut v2, mut v3) = vcol4_sum_u32(rt[0], rm[0], rb[0]);
        let mut prev_col = v0;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let (n0, n1, n2, n3) = vcol4_sum_u32(rt[wx + 1], rm[wx + 1], rb[wx + 1]);
            drow[wx] = pack_box3x3_word(prev_col, v0, v1, v2, v3, n0);
            prev_col = v3;
            v0 = n0;
            v1 = n1;
            v2 = n2;
            v3 = n3;
            wx += 1;
        }
        drow[row_words - 1] = pack_box3x3_word(prev_col, v0, v1, v2, v3, v3);
    }
}

#[inline(always)]
fn sharpen3x3_lane(c: u32, sum: u32, amt: i32) -> u32 {
    // Exact (sum + 4) / 9 == ((sum + 4) * 3641) >> 15 for all sum in 0..=2295.
    let blur = ((sum + 4) * 3641) >> 15;
    let v = c as i32 + (((c as i32 - blur as i32) * amt) >> 4);
    v.clamp(0, 255) as u32
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn pack_sharpen3x3_word(
    center_word: u32,
    prev: u32,
    v0: u32,
    v1: u32,
    v2: u32,
    v3: u32,
    next: u32,
    amt: i32,
) -> u32 {
    let y0 = sharpen3x3_lane(center_word & 0xFF, prev + v0 + v1, amt);
    let y1 = sharpen3x3_lane((center_word >> 8) & 0xFF, v0 + v1 + v2, amt);
    let y2 = sharpen3x3_lane((center_word >> 16) & 0xFF, v1 + v2 + v3, amt);
    let y3 = sharpen3x3_lane(center_word >> 24, v2 + v3 + next, amt);
    y0 | (y1 << 8) | (y2 << 16) | (y3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 3×3 unsharp-mask sharpen filter over
/// packed `R8` grayscale (`4` pixels per `u32` load & store) with clamped borders and exact N-core
/// band split parity.
///
/// Reuses the sliding 4-column SWAR 3×3 vertical-sum accumulator (`3` aligned `u32` loads -> `1`
/// aligned `u32` store per 4 pixels, zero redundant source loads) and computes for each pixel:
/// `clamp(c + (((c - blur3x3) * amount_q4) >> 4), 0, 255)`, where `blur3x3 = ((sum + 4) * 3641) >> 15`
/// equals `(sum + 4) / 9` bit-for-bit across `0..=2295` and `amount_q4` is a Q4 sharpening gain
/// (`16` = `1.0x`). Fast-paths `amount_q4 == 0` into a direct aligned-`u32` row copy.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns
/// without writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`,
/// `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_sharpen_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    amount_q4: u8,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let last_src_row = dst_y_range.end.min(height - 1);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    if amount_q4 == 0 {
        for dy in dst_y_range {
            let s_off = dy * src_stride_u32;
            let d_off = (dy - y_start) * dst_stride_u32;
            let srow = &src_u32[s_off..s_off + row_words];
            let drow = &mut dst_band_u32[d_off..d_off + row_words];
            for (d, &s) in drow.iter_mut().zip(srow.iter()) {
                *d = s;
            }
        }
        return;
    }

    let max_y = height - 1;
    let amt = amount_q4 as i32;

    for dy in dst_y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + row_words];

        let mut m_cur = rm[0];
        let (mut v0, mut v1, mut v2, mut v3) = vcol4_sum_u32(rt[0], m_cur, rb[0]);
        let mut prev_col = v0;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let m_next = rm[wx + 1];
            let (n0, n1, n2, n3) = vcol4_sum_u32(rt[wx + 1], m_next, rb[wx + 1]);
            drow[wx] = pack_sharpen3x3_word(m_cur, prev_col, v0, v1, v2, v3, n0, amt);
            m_cur = m_next;
            prev_col = v3;
            v0 = n0;
            v1 = n1;
            v2 = n2;
            v3 = n3;
            wx += 1;
        }
        drow[row_words - 1] = pack_sharpen3x3_word(m_cur, prev_col, v0, v1, v2, v3, v3, amt);
    }
}

#[inline(always)]
const fn vcol5_sum_u32(r0: u32, r1: u32, r2: u32, r3: u32, r4: u32) -> (u32, u32, u32, u32) {
    const MASK: u32 = 0x00FF_00FF;
    let ve = (r0 & MASK) + (r1 & MASK) + (r2 & MASK) + (r3 & MASK) + (r4 & MASK);
    let vo = ((r0 >> 8) & MASK)
        + ((r1 >> 8) & MASK)
        + ((r2 >> 8) & MASK)
        + ((r3 >> 8) & MASK)
        + ((r4 >> 8) & MASK);
    (ve & 0xFFFF, vo & 0xFFFF, ve >> 16, vo >> 16)
}

#[inline(always)]
const fn thresh5x5_lane(c: u32, sum: u32, offset_i32: i32) -> u32 {
    // Exact (sum + 12) / 25 == ((sum + 12) * 5243) >> 17 for all sum in 0..=6375.
    // (Note: 16-bit reciprocal * 2622 >> 16 drifts by +1 starting at sum = 4699.)
    let mean = ((sum + 12) * 5243) >> 17;
    if (c as i32) + offset_i32 > (mean as i32) {
        0xFF
    } else {
        0x00
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
const fn pack_thresh5x5_word(
    center_word: u32,
    p2: u32,
    p1: u32,
    v0: u32,
    v1: u32,
    v2: u32,
    v3: u32,
    n0: u32,
    n1: u32,
    offset_i32: i32,
    inv_mask: u32,
) -> u32 {
    let mid012 = v0 + v1 + v2;
    let mid123 = v1 + v2 + v3;
    let b0 = thresh5x5_lane(center_word & 0xFF, p2 + p1 + mid012, offset_i32);
    let b1 = thresh5x5_lane((center_word >> 8) & 0xFF, p1 + mid012 + v3, offset_i32);
    let b2 = thresh5x5_lane((center_word >> 16) & 0xFF, mid012 + v3 + n0, offset_i32);
    let b3 = thresh5x5_lane(center_word >> 24, mid123 + n0 + n1, offset_i32);
    (b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)) ^ inv_mask
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 5×5 local-mean adaptive binarizer
/// over packed `R8` grayscale (`4` pixels per `u32` load & store) with clamped borders and exact
/// N-core band split parity.
///
/// Uses a sliding 4-column SWAR 5-row vertical-sum accumulator (`5` aligned `u32` loads -> `1`
/// aligned `u32` store per 4 pixels, zero scratch buffers) and exact division-free reciprocal
/// multiply `((sum + 12) * 5243) >> 17 == (sum + 12) / 25` over the entire `0..=6375` range.
///
/// Output pixel is:
/// - `invert == false`: `0xFF` iff `src(x, y) > local_mean(x, y) - offset`, else `0x00`.
/// - `invert == true`:  `0xFF` iff `src(x, y) <= local_mean(x, y) - offset`, else `0x00`.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns
/// without writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`,
/// `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_adaptive_thresh_5x5_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    offset: i16,
    invert: bool,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = (dst_y_range.end + 1).min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    let offset_i32 = offset as i32;
    let inv_mask = if invert { 0xFFFF_FFFFu32 } else { 0u32 };

    for dy in dst_y_range {
        let y0 = dy.saturating_sub(2);
        let y1 = dy.saturating_sub(1);
        let y3 = (dy + 1).min(max_y);
        let y4 = (dy + 2).min(max_y);
        let r0 = &src_u32[y0 * src_stride_u32..y0 * src_stride_u32 + row_words];
        let r1 = &src_u32[y1 * src_stride_u32..y1 * src_stride_u32 + row_words];
        let r2 = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let r3 = &src_u32[y3 * src_stride_u32..y3 * src_stride_u32 + row_words];
        let r4 = &src_u32[y4 * src_stride_u32..y4 * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + row_words];

        let mut m_cur = r2[0];
        let (mut v0, mut v1, mut v2, mut v3) = vcol5_sum_u32(r0[0], r1[0], m_cur, r3[0], r4[0]);
        let mut p2 = v0;
        let mut p1 = v0;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let m_next = r2[wx + 1];
            let (n0, n1, n2, n3) =
                vcol5_sum_u32(r0[wx + 1], r1[wx + 1], m_next, r3[wx + 1], r4[wx + 1]);
            drow[wx] =
                pack_thresh5x5_word(m_cur, p2, p1, v0, v1, v2, v3, n0, n1, offset_i32, inv_mask);
            m_cur = m_next;
            p2 = v2;
            p1 = v3;
            v0 = n0;
            v1 = n1;
            v2 = n2;
            v3 = n3;
            wx += 1;
        }
        drow[row_words - 1] =
            pack_thresh5x5_word(m_cur, p2, p1, v0, v1, v2, v3, v3, v3, offset_i32, inv_mask);
    }
}

#[inline(always)]
const fn u8x4_ge_mask(a: u32, b: u32) -> u32 {
    const LO7: u32 = 0x7F7F_7F7F;
    const HI1: u32 = 0x8080_8080;
    // In each byte lane: ((a_i & 0x7F) + 0x80) - (b_i & 0x7F) is in 1..=255 (zero cross-lane
    // borrow/carry), with bit 7 set iff (a_i & 0x7F) >= (b_i & 0x7F).
    let lo_ge = ((a & LO7) | HI1).wrapping_sub(b & LO7);
    let ge7 = ((a & !b) | (!(a ^ b) & lo_ge)) & HI1;
    // Expand each 0x80/0x00 lane bit to 0xFF/0x00 with zero cross-lane borrow.
    (ge7 - (ge7 >> 7)) | ge7
}

#[inline(always)]
const fn u8x4_min(a: u32, b: u32) -> u32 {
    let mask = u8x4_ge_mask(a, b);
    a ^ ((a ^ b) & mask)
}

#[inline(always)]
const fn u8x4_max(a: u32, b: u32) -> u32 {
    let mask = u8x4_ge_mask(a, b);
    b ^ ((a ^ b) & mask)
}

#[inline(always)]
const fn u8x4_morph<const DILATE: bool>(a: u32, b: u32) -> u32 {
    if DILATE {
        u8x4_max(a, b)
    } else {
        u8x4_min(a, b)
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn r8_gray_morph_3x3_band_impl<const DILATE: bool>(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = dst_y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + row_words];

        let mut v_cur = u8x4_morph::<DILATE>(u8x4_morph::<DILATE>(rt[0], rm[0]), rb[0]);
        // Clamped left border: column -1 equals column 0.
        let mut v_prev = (v_cur & 0xFF) << 24;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let v_next =
                u8x4_morph::<DILATE>(u8x4_morph::<DILATE>(rt[wx + 1], rm[wx + 1]), rb[wx + 1]);
            let left = (v_cur << 8) | (v_prev >> 24);
            let right = (v_cur >> 8) | (v_next << 24);
            drow[wx] = u8x4_morph::<DILATE>(u8x4_morph::<DILATE>(left, v_cur), right);
            v_prev = v_cur;
            v_cur = v_next;
            wx += 1;
        }
        // Clamped right border: column width_px equals column width_px - 1.
        let left = (v_cur << 8) | (v_prev >> 24);
        let right = (v_cur >> 8) | (v_cur & 0xFF00_0000);
        drow[row_words - 1] = u8x4_morph::<DILATE>(u8x4_morph::<DILATE>(left, v_cur), right);
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) branchless 4-lane SWAR 3×3 grayscale and
/// binary morphological **erosion** (`min`) over packed `R8` (`4` pixels per `u32` load & store)
/// with clamped borders and exact N-core band split parity.
///
/// Separates 3×3 minimum into vertical 4-lane SWAR `min` followed by horizontal 4-lane SWAR `min`
/// across the sliding 3-row window (`3` aligned `u32` loads -> `1` aligned `u32` store per 4 px,
/// zero branches, zero multiplies). Matches binary `0x00`/`0xFF` erosion as well as arbitrary
/// `0..=255` grayscale erosion bit-for-bit.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns
/// without writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`,
/// `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_gray_erode_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    r8_gray_morph_3x3_band_impl::<false>(
        src_u32,
        src_stride_u32,
        width_px,
        height,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) branchless 4-lane SWAR 3×3 grayscale and
/// binary morphological **dilation** (`max`) over packed `R8` (`4` pixels per `u32` load & store)
/// with clamped borders and exact N-core band split parity.
///
/// Separates 3×3 maximum into vertical 4-lane SWAR `max` followed by horizontal 4-lane SWAR `max`
/// across the sliding 3-row window (`3` aligned `u32` loads -> `1` aligned `u32` store per 4 px,
/// zero branches, zero multiplies). Matches binary `0x00`/`0xFF` dilation as well as arbitrary
/// `0..=255` grayscale dilation bit-for-bit.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns
/// without writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`,
/// `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_gray_dilate_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    r8_gray_morph_3x3_band_impl::<true>(
        src_u32,
        src_stride_u32,
        width_px,
        height,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

#[inline(always)]
const fn u8x4_nz_nibble(w: u32) -> u32 {
    const LO7: u32 = 0x7F7F_7F7F;
    const HI1: u32 = 0x8080_8080;
    // Bit 7 of each byte lane is 1 iff that byte is non-zero (1..=255), zero cross-lane carry.
    let nz7 = (((w & LO7) + LO7) | w) & HI1;
    // Gather bits (7, 15, 23, 31) into bits (28, 29, 30, 31) via disjoint-bit magic multiply.
    nz7.wrapping_mul(0x0020_4081) >> 28
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 1-bpp bitplane packer over packed
/// `R8` mask buffers (`8×` memory compression: `32` pixels = `8` aligned `u32` loads -> `1`
/// aligned `u32` store) with exact N-core band split parity.
///
/// Each source byte is tested for non-zero (`!= 0 -> 1`, `== 0 -> 0`) and packed LSB-first into
/// `dst_band_u32` so pixel `x` maps to bit `(x & 31)` of word `x / 32`. When `width_px` is a
/// multiple of `4` that is not a multiple of `32`, the unused high bits of the final word per row
/// are zero-filled.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, `src_stride_u32 >= width_px / 4`,
/// `dst_stride_u32 >= width_px.div_ceil(32)`, and sufficient slice lengths; returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_mask_to_bitplane_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let src_row_words = width_px / 4;
    let dst_row_words = width_px.div_ceil(32);
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = dst_y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let s_off = dy * src_stride_u32;
        let d_off = (dy - y_start) * dst_stride_u32;
        let srow = &src_u32[s_off..s_off + src_row_words];
        let drow = &mut dst_band_u32[d_off..d_off + dst_row_words];

        let full = src_row_words / 8;
        for (cx, dst_slot) in drow[..full].iter_mut().enumerate() {
            let base = cx * 8;
            *dst_slot = u8x4_nz_nibble(srow[base])
                | (u8x4_nz_nibble(srow[base + 1]) << 4)
                | (u8x4_nz_nibble(srow[base + 2]) << 8)
                | (u8x4_nz_nibble(srow[base + 3]) << 12)
                | (u8x4_nz_nibble(srow[base + 4]) << 16)
                | (u8x4_nz_nibble(srow[base + 5]) << 20)
                | (u8x4_nz_nibble(srow[base + 6]) << 24)
                | (u8x4_nz_nibble(srow[base + 7]) << 28);
        }
        let rem_base = full * 8;
        if rem_base < src_row_words {
            let mut bits = 0u32;
            for (k, &w) in srow[rem_base..].iter().enumerate() {
                bits |= u8x4_nz_nibble(w) << (k * 4);
            }
            drow[full] = bits;
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bitplane_morph_3x3_band_impl<const DILATE: bool>(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || dst_y_range.is_empty() || dst_y_range.end > height {
        return;
    }
    let row_words = width_px.div_ceil(32);
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = dst_y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);
    let last_bit_mask = 1u32 << last_bit;

    for dy in dst_y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + row_words];

        let mut v_cur = if DILATE {
            rt[0] | rm[0] | rb[0]
        } else {
            rt[0] & rm[0] & rb[0]
        };
        // Clamped left border: bit -1 equals bit 0 of word 0.
        let mut v_prev = (v_cur & 1) << 31;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let v_next = if DILATE {
                rt[wx + 1] | rm[wx + 1] | rb[wx + 1]
            } else {
                rt[wx + 1] & rm[wx + 1] & rb[wx + 1]
            };
            let left = (v_cur << 1) | (v_prev >> 31);
            let right = (v_cur >> 1) | (v_next << 31);
            drow[wx] = if DILATE {
                left | v_cur | right
            } else {
                left & v_cur & right
            };
            v_prev = v_cur;
            v_cur = v_next;
            wx += 1;
        }

        // Clamped right border on final word: mask out unused upper tail bits, replicate
        // rightmost valid bit (last_bit) into its own right-neighbor slot, and zero upper tail.
        let v_valid = v_cur & tail_mask;
        let left = (v_valid << 1) | (v_prev >> 31);
        let right = (v_valid >> 1) | (v_valid & last_bit_mask);
        let res = if DILATE {
            left | v_valid | right
        } else {
            left & v_valid & right
        };
        drow[row_words - 1] = res & tail_mask;
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) 32-pixels-per-word 1-bpp LSB-first
/// bitplane 3×3 morphological **erosion** (`&`) with clamped borders and exact N-core band split
/// parity.
///
/// Computes 3-row vertical `&` followed by horizontal `(w << 1) | (prev >> 31)` and
/// `(w >> 1) | (next << 31)` across 32 pixels per `u32`. Supports arbitrary non-zero `width_px`
/// (including non-multiples of 32), clamping bit `width_px - 1` cleanly regardless of unused high
/// bits in `src_u32` and zero-masking unused high bits in `dst_band_u32`. Matches
/// `r8_mask_to_bitplane_band(r8_gray_erode_3x3_band(mask))` bit-for-bit.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px >= 1`, `height >= 1`, `src_stride_u32 >= width_px.div_ceil(32)`,
/// `dst_stride_u32 >= width_px.div_ceil(32)`, and sufficient slice lengths; returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn bitplane_erode_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    bitplane_morph_3x3_band_impl::<false>(
        src_u32,
        src_stride_u32,
        width_px,
        height,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) 32-pixels-per-word 1-bpp LSB-first
/// bitplane 3×3 morphological **dilation** (`|`) with clamped borders and exact N-core band split
/// parity.
///
/// Computes 3-row vertical `|` followed by horizontal `(w << 1) | (prev >> 31)` and
/// `(w >> 1) | (next << 31)` across 32 pixels per `u32`. Supports arbitrary non-zero `width_px`
/// (including non-multiples of 32), clamping bit `width_px - 1` cleanly regardless of unused high
/// bits in `src_u32` and zero-masking unused high bits in `dst_band_u32`. Matches
/// `r8_mask_to_bitplane_band(r8_gray_dilate_3x3_band(mask))` bit-for-bit.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px >= 1`, `height >= 1`, `src_stride_u32 >= width_px.div_ceil(32)`,
/// `dst_stride_u32 >= width_px.div_ceil(32)`, and sufficient slice lengths; returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn bitplane_dilate_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    bitplane_morph_3x3_band_impl::<true>(
        src_u32,
        src_stride_u32,
        width_px,
        height,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

#[inline(always)]
const fn nibble_to_u8x4(nibble: u32) -> u32 {
    // Disjoint-bit magic multiply spreads bits (0, 1, 2, 3) -> (0, 8, 16, 24) with zero carry,
    // then * 0xFF expands each 0x01 lane to 0xFF and each 0x00 lane to 0x00.
    ((nibble & 0xF).wrapping_mul(0x0020_4081) & 0x0101_0101).wrapping_mul(0xFF)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 1-bpp LSB-first bitplane unpacker
/// back to packed `0x00`/`0xFF` `R8` mask buffers (`1` aligned `u32` load -> `8` aligned `u32`
/// stores per 32 pixels) with exact N-core band split parity.
///
/// Inverse of [`r8_mask_to_bitplane_band`] for binary `0x00`/`0xFF` masks: bit `(x & 31)` of
/// source word `x / 32` expands branchlessly to `0xFF` (if `1`) or `0x00` (if `0`) at byte
/// `(x & 3)` of destination word `x / 4`. Supports any non-zero multiple-of-4 `width_px`,
/// including non-multiples of 32.
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, `src_stride_u32 >= width_px.div_ceil(32)`,
/// `dst_stride_u32 >= width_px / 4`, and sufficient slice lengths; returns without writing on
/// invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn bitplane_to_r8_mask_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let src_row_words = width_px.div_ceil(32);
    let dst_row_words = width_px / 4;
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = dst_y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    let full = dst_row_words / 8;
    let rem_base = full * 8;

    for dy in dst_y_range {
        let s_off = dy * src_stride_u32;
        let d_off = (dy - y_start) * dst_stride_u32;
        let srow = &src_u32[s_off..s_off + src_row_words];
        let drow = &mut dst_band_u32[d_off..d_off + dst_row_words];

        for (cx, &word) in srow[..full].iter().enumerate() {
            let base = cx * 8;
            let out = &mut drow[base..base + 8];
            out[0] = nibble_to_u8x4(word);
            out[1] = nibble_to_u8x4(word >> 4);
            out[2] = nibble_to_u8x4(word >> 8);
            out[3] = nibble_to_u8x4(word >> 12);
            out[4] = nibble_to_u8x4(word >> 16);
            out[5] = nibble_to_u8x4(word >> 20);
            out[6] = nibble_to_u8x4(word >> 24);
            out[7] = nibble_to_u8x4(word >> 28);
        }
        if rem_base < dst_row_words {
            let word = srow[full];
            for (k, dst_slot) in drow[rem_base..].iter_mut().enumerate() {
                *dst_slot = nibble_to_u8x4(word >> (k * 4));
            }
        }
    }
}

#[inline(always)]
const fn thresh5x5_bit(c: u32, sum: u32, offset_i32: i32) -> u32 {
    // Exact (sum + 12) / 25 == ((sum + 12) * 5243) >> 17 for all sum in 0..=6375.
    let mean = ((sum + 12) * 5243) >> 17;
    ((c as i32) + offset_i32 > (mean as i32)) as u32
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
const fn pack_thresh5x5_nibble(
    center_word: u32,
    p2: u32,
    p1: u32,
    v0: u32,
    v1: u32,
    v2: u32,
    v3: u32,
    n0: u32,
    n1: u32,
    offset_i32: i32,
) -> u32 {
    let mid012 = v0 + v1 + v2;
    let mid123 = v1 + v2 + v3;
    let b0 = thresh5x5_bit(center_word & 0xFF, p2 + p1 + mid012, offset_i32);
    let b1 = thresh5x5_bit((center_word >> 8) & 0xFF, p1 + mid012 + v3, offset_i32);
    let b2 = thresh5x5_bit((center_word >> 16) & 0xFF, mid012 + v3 + n0, offset_i32);
    let b3 = thresh5x5_bit(center_word >> 24, mid123 + n0 + n1, offset_i32);
    b0 | (b1 << 1) | (b2 << 2) | (b3 << 3)
}

/// Pure `#![no_std]` single-pass fused aligned-`u32` (`sb = 0`, `sh = 0`) 5×5 local-mean adaptive
/// threshold directly into a 1-bpp LSB-first bitplane (`32` pixels -> `1` aligned `u32` store,
/// eliminating any intermediate `R8` mask buffer) with clamped borders and exact N-core band split
/// parity.
///
/// Uses the exact division-free 17-bit reciprocal `((sum + 12) * 5243) >> 17 == (sum + 12) / 25`
/// over all `0..=6375`. Output bit `(x & 31)` of word `x / 32` is:
/// - `invert == false`: `1` iff `src(x, y) > local_mean(x, y) - offset`, else `0`.
/// - `invert == true`:  `1` iff `src(x, y) <= local_mean(x, y) - offset`, else `0`.
///
/// Matches `r8_mask_to_bitplane_band(r8_adaptive_thresh_5x5_band(...))` bit-for-bit across all
/// multiple-of-4 widths (zero-filling unused upper tail bits on non-multiples of 32).
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Requires
/// `width_px` a non-zero multiple of `4`, `height >= 1`, `src_stride_u32 >= width_px / 4`,
/// `dst_stride_u32 >= width_px.div_ceil(32)`, and sufficient slice lengths; returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_adaptive_thresh_5x5_to_bitplane_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    offset: i16,
    invert: bool,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let src_row_words = width_px / 4;
    let dst_row_words = width_px.div_ceil(32);
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = (dst_y_range.end + 1).min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    let offset_i32 = offset as i32;
    let inv_mask = if invert { 0xFFFF_FFFFu32 } else { 0u32 };
    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);

    for dy in dst_y_range {
        let y0 = dy.saturating_sub(2);
        let y1 = dy.saturating_sub(1);
        let y3 = (dy + 1).min(max_y);
        let y4 = (dy + 2).min(max_y);
        let r0 = &src_u32[y0 * src_stride_u32..y0 * src_stride_u32 + src_row_words];
        let r1 = &src_u32[y1 * src_stride_u32..y1 * src_stride_u32 + src_row_words];
        let r2 = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + src_row_words];
        let r3 = &src_u32[y3 * src_stride_u32..y3 * src_stride_u32 + src_row_words];
        let r4 = &src_u32[y4 * src_stride_u32..y4 * src_stride_u32 + src_row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + dst_row_words];

        let mut m_cur = r2[0];
        let (mut v0, mut v1, mut v2, mut v3) = vcol5_sum_u32(r0[0], r1[0], m_cur, r3[0], r4[0]);
        let mut p2 = v0;
        let mut p1 = v0;
        let mut acc_bits = 0u32;

        let mut wx = 0usize;
        while wx + 1 < src_row_words {
            let m_next = r2[wx + 1];
            let (n0, n1, n2, n3) =
                vcol5_sum_u32(r0[wx + 1], r1[wx + 1], m_next, r3[wx + 1], r4[wx + 1]);
            let nib = pack_thresh5x5_nibble(m_cur, p2, p1, v0, v1, v2, v3, n0, n1, offset_i32);
            let shift = (wx & 7) * 4;
            acc_bits |= nib << shift;
            if shift == 28 {
                drow[wx >> 3] = acc_bits ^ inv_mask;
                acc_bits = 0;
            }
            m_cur = m_next;
            p2 = v2;
            p1 = v3;
            v0 = n0;
            v1 = n1;
            v2 = n2;
            v3 = n3;
            wx += 1;
        }
        let last_nib = pack_thresh5x5_nibble(m_cur, p2, p1, v0, v1, v2, v3, v3, v3, offset_i32);
        acc_bits |= last_nib << ((wx & 7) * 4);
        drow[wx >> 3] = (acc_bits ^ inv_mask) & tail_mask;
    }
}

#[inline(always)]
const fn popcount_bytes_u32(w: u32) -> u32 {
    let x = w - ((w >> 1) & 0x5555_5555);
    let x = (x & 0x3333_3333) + ((x >> 2) & 0x3333_3333);
    (x + (x >> 4)) & 0x0F0F_0F0F
}

#[inline(always)]
const fn sum_u8x4_lanes(acc: u32) -> u32 {
    let pairs = (acc & 0x00FF_00FF) + ((acc >> 8) & 0x00FF_00FF);
    (pairs & 0xFFFF) + (pairs >> 16)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR foreground bit counter over a 1-bpp
/// LSB-first bitplane across rows `y_range`, with exact associative N-core band split parity.
///
/// Accumulates parallel byte-lane popcounts across up to 31 words (`992` pixels) before each
/// branchless horizontal fold (zero `__popcountsi2` helper calls on RV32IMC, zero multiplies,
/// zero floats, zero `core::fmt`). Masks unused upper tail bits on partial trailing words so
/// non-multiple-of-32 widths never count dirty padding bits.
///
/// Returns `0` on invalid inputs (`width_px == 0`, `height == 0`, empty/out-of-bounds `y_range`,
/// insufficient stride or slice length).
pub fn bitplane_popcount_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) -> u32 {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return 0;
    }
    let row_words = width_px.div_ceil(32);
    if src_stride_u32 < row_words {
        return 0;
    }
    let last_src_row = y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return 0;
    };
    if src_u32.len() < req_src {
        return 0;
    }

    let full_words = row_words - 1;
    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);
    let mut total = 0u32;

    for dy in y_range {
        let s_off = dy * src_stride_u32;
        let srow = &src_u32[s_off..s_off + row_words];
        let mut i = 0usize;
        while i + 31 <= full_words {
            let mut chunk_acc = 0u32;
            for &w in &srow[i..i + 31] {
                chunk_acc += popcount_bytes_u32(w);
            }
            total += sum_u8x4_lanes(chunk_acc);
            i += 31;
        }
        let mut acc = 0u32;
        for &w in &srow[i..full_words] {
            acc += popcount_bytes_u32(w);
        }
        acc += popcount_bytes_u32(srow[full_words] & tail_mask);
        total += sum_u8x4_lanes(acc);
    }

    total
}

#[inline(always)]
const fn ctz_u32_swar(x: u32) -> u32 {
    // For non-zero x: !x & (x - 1) has exactly ctz(x) trailing 1-bits.
    let trailing_ones = !x & x.wrapping_sub(1);
    sum_u8x4_lanes(popcount_bytes_u32(trailing_ones))
}

#[inline(always)]
const fn msb_u32_swar(x: u32) -> u32 {
    // For non-zero x: smear highest set bit downward, then shift right by 1 -> exactly msb(x) 1-bits.
    let mut y = x;
    y |= y >> 1;
    y |= y >> 2;
    y |= y >> 4;
    y |= y >> 8;
    y |= y >> 16;
    sum_u8x4_lanes(popcount_bytes_u32(y >> 1))
}

/// Tight inclusive bounding box (`[x0..=x1, y0..=y1]`) and foreground pixel count produced by
/// 1-bpp bitplane scanners ([`bitplane_bbox_band`], [`bitplane_xor_diff_stats_band`]).
///
/// Empty instances have `active_pixels == 0` (`x0 == u16::MAX`, `y0 == u16::MAX`, `x1 == 0`,
/// `y1 == 0`). Associative under [`Self::merge`] and [`Self::merged`] across N-core band splits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitplaneBbox {
    pub x0: u16,
    pub y0: u16,
    pub x1: u16,
    pub y1: u16,
    pub active_pixels: u32,
}

impl BitplaneBbox {
    /// Empty bounding box with zero active pixels.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            x0: u16::MAX,
            y0: u16::MAX,
            x1: 0,
            y1: 0,
            active_pixels: 0,
        }
    }

    /// Returns `true` when no foreground pixels were found (`active_pixels == 0`).
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.active_pixels == 0
    }

    /// Associatively merges `other` into `self` in place.
    #[inline(always)]
    pub fn merge(&mut self, other: Self) {
        if other.active_pixels == 0 {
            return;
        }
        if self.active_pixels == 0 {
            *self = other;
            return;
        }
        if other.x0 < self.x0 {
            self.x0 = other.x0;
        }
        if other.y0 < self.y0 {
            self.y0 = other.y0;
        }
        if other.x1 > self.x1 {
            self.x1 = other.x1;
        }
        if other.y1 > self.y1 {
            self.y1 = other.y1;
        }
        self.active_pixels = self.active_pixels.saturating_add(other.active_pixels);
    }

    /// Returns the associative merge of `self` and `other`.
    #[inline(always)]
    pub const fn merged(self, other: Self) -> Self {
        if other.active_pixels == 0 {
            return self;
        }
        if self.active_pixels == 0 {
            return other;
        }
        Self {
            x0: if other.x0 < self.x0 {
                other.x0
            } else {
                self.x0
            },
            y0: if other.y0 < self.y0 {
                other.y0
            } else {
                self.y0
            },
            x1: if other.x1 > self.x1 {
                other.x1
            } else {
                self.x1
            },
            y1: if other.y1 > self.y1 {
                other.y1
            } else {
                self.y1
            },
            active_pixels: self.active_pixels.saturating_add(other.active_pixels),
        }
    }
}

#[inline(always)]
fn update_bbox_word(
    wx: usize,
    w: u32,
    left_wx: &mut usize,
    left_or: &mut u32,
    right_wx: &mut usize,
    right_or: &mut u32,
) {
    if wx <= *left_wx {
        if wx < *left_wx {
            *left_wx = wx;
            *left_or = w;
        } else {
            *left_or |= w;
        }
    }
    if wx >= *right_wx {
        if wx > *right_wx {
            *right_wx = wx;
            *right_or = w;
        } else {
            *right_or |= w;
        }
    }
}

#[inline(always)]
fn finalize_bitplane_bbox(
    active_pixels: u32,
    left_wx: usize,
    left_or: u32,
    right_wx: usize,
    right_or: u32,
    top_y: usize,
    bot_y: usize,
) -> BitplaneBbox {
    if active_pixels == 0 {
        return BitplaneBbox::empty();
    }
    let x0 = left_wx * 32 + ctz_u32_swar(left_or) as usize;
    let x1 = right_wx * 32 + msb_u32_swar(right_or) as usize;
    let max_u16 = u16::MAX as usize;
    BitplaneBbox {
        x0: if x0 > max_u16 { u16::MAX } else { x0 as u16 },
        y0: if top_y > max_u16 {
            u16::MAX
        } else {
            top_y as u16
        },
        x1: if x1 > max_u16 { u16::MAX } else { x1 as u16 },
        y1: if bot_y > max_u16 {
            u16::MAX
        } else {
            bot_y as u16
        },
        active_pixels,
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) 32-pixels-per-word 1-bpp LSB-first
/// bitplane tight active bounding box and foreground pixel counter over rows `y_range`, with exact
/// associative N-core band split parity.
///
/// Tracks extreme active word columns (`left_wx`, `right_wx`) and bitwise-ORs their words across
/// the band so bit-position extraction (`ctz`/`msb`) executes only once at band completion using
/// helper-free SWAR (zero `__ctzsi2`, `__clzsi2`, or `__popcountsi2` calls on RV32IMC). Masks
/// unused upper tail bits on partial trailing words cleanly.
///
/// Returns [`BitplaneBbox::empty`] when no bits are set or on invalid inputs.
pub fn bitplane_bbox_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) -> BitplaneBbox {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return BitplaneBbox::empty();
    }
    let row_words = width_px.div_ceil(32);
    if src_stride_u32 < row_words {
        return BitplaneBbox::empty();
    }
    let last_src_row = y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return BitplaneBbox::empty();
    };
    if src_u32.len() < req_src {
        return BitplaneBbox::empty();
    }

    let full_words = row_words - 1;
    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);

    let mut active_pixels = 0u32;
    let mut left_wx = usize::MAX;
    let mut left_or = 0u32;
    let mut right_wx = 0usize;
    let mut right_or = 0u32;
    let mut top_y = usize::MAX;
    let mut bot_y = 0usize;

    for dy in y_range {
        let s_off = dy * src_stride_u32;
        let srow = &src_u32[s_off..s_off + row_words];
        let mut row_active = false;
        let mut i = 0usize;

        while i + 31 <= full_words {
            let mut chunk_acc = 0u32;
            for (k, &w) in srow[i..i + 31].iter().enumerate() {
                if w != 0 {
                    row_active = true;
                    update_bbox_word(
                        i + k,
                        w,
                        &mut left_wx,
                        &mut left_or,
                        &mut right_wx,
                        &mut right_or,
                    );
                    chunk_acc += popcount_bytes_u32(w);
                }
            }
            active_pixels += sum_u8x4_lanes(chunk_acc);
            i += 31;
        }

        let mut acc = 0u32;
        for (k, &w) in srow[i..full_words].iter().enumerate() {
            if w != 0 {
                row_active = true;
                update_bbox_word(
                    i + k,
                    w,
                    &mut left_wx,
                    &mut left_or,
                    &mut right_wx,
                    &mut right_or,
                );
                acc += popcount_bytes_u32(w);
            }
        }
        let tail = srow[full_words] & tail_mask;
        if tail != 0 {
            row_active = true;
            update_bbox_word(
                full_words,
                tail,
                &mut left_wx,
                &mut left_or,
                &mut right_wx,
                &mut right_or,
            );
            acc += popcount_bytes_u32(tail);
        }
        active_pixels += sum_u8x4_lanes(acc);

        if row_active {
            if top_y == usize::MAX {
                top_y = dy;
            }
            bot_y = dy;
        }
    }

    finalize_bitplane_bbox(
        active_pixels,
        left_wx,
        left_or,
        right_wx,
        right_or,
        top_y,
        bot_y,
    )
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass 32-pixels-per-word 1-bpp
/// bitplane XOR motion diff (`prev ^ curr`) returning exact changed pixel count and tight motion
/// bounding box `[x0..=x1, y0..=y1]` over rows `y_range`, with exact associative N-core split
/// parity.
///
/// Computes `prev_u32 ^ curr_u32` on the fly with zero intermediate diff buffer, helper-free SWAR
/// popcount and bit-position extraction (zero `__ctzsi2`, `__clzsi2`, or `__popcountsi2` calls on
/// RV32IMC), and clean masking of unused upper tail bits on non-multiple-of-32 widths.
///
/// Returns [`BitplaneBbox::empty`] when both frames match across `y_range` or on invalid inputs.
pub fn bitplane_xor_diff_stats_band(
    prev_u32: &[u32],
    curr_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) -> BitplaneBbox {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return BitplaneBbox::empty();
    }
    let row_words = width_px.div_ceil(32);
    if stride_u32 < row_words {
        return BitplaneBbox::empty();
    }
    let last_src_row = y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return BitplaneBbox::empty();
    };
    if prev_u32.len() < req_src || curr_u32.len() < req_src {
        return BitplaneBbox::empty();
    }

    let full_words = row_words - 1;
    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);

    let mut active_pixels = 0u32;
    let mut left_wx = usize::MAX;
    let mut left_or = 0u32;
    let mut right_wx = 0usize;
    let mut right_or = 0u32;
    let mut top_y = usize::MAX;
    let mut bot_y = 0usize;

    for dy in y_range {
        let s_off = dy * stride_u32;
        let prow = &prev_u32[s_off..s_off + row_words];
        let crow = &curr_u32[s_off..s_off + row_words];
        let mut row_active = false;
        let mut i = 0usize;

        while i + 31 <= full_words {
            let mut chunk_acc = 0u32;
            for (k, (&pw, &cw)) in prow[i..i + 31]
                .iter()
                .zip(crow[i..i + 31].iter())
                .enumerate()
            {
                let w = pw ^ cw;
                if w != 0 {
                    row_active = true;
                    update_bbox_word(
                        i + k,
                        w,
                        &mut left_wx,
                        &mut left_or,
                        &mut right_wx,
                        &mut right_or,
                    );
                    chunk_acc += popcount_bytes_u32(w);
                }
            }
            active_pixels += sum_u8x4_lanes(chunk_acc);
            i += 31;
        }

        let mut acc = 0u32;
        for (k, (&pw, &cw)) in prow[i..full_words]
            .iter()
            .zip(crow[i..full_words].iter())
            .enumerate()
        {
            let w = pw ^ cw;
            if w != 0 {
                row_active = true;
                update_bbox_word(
                    i + k,
                    w,
                    &mut left_wx,
                    &mut left_or,
                    &mut right_wx,
                    &mut right_or,
                );
                acc += popcount_bytes_u32(w);
            }
        }
        let tail = (prow[full_words] ^ crow[full_words]) & tail_mask;
        if tail != 0 {
            row_active = true;
            update_bbox_word(
                full_words,
                tail,
                &mut left_wx,
                &mut left_or,
                &mut right_wx,
                &mut right_or,
            );
            acc += popcount_bytes_u32(tail);
        }
        active_pixels += sum_u8x4_lanes(acc);

        if row_active {
            if top_y == usize::MAX {
                top_y = dy;
            }
            bot_y = dy;
        }
    }

    finalize_bitplane_bbox(
        active_pixels,
        left_wx,
        left_or,
        right_wx,
        right_or,
        top_y,
        bot_y,
    )
}

/// Computes exact `round(num * scale / den)` (`0` when `den == 0`, `num == 0`, or `scale == 0`,
/// saturating to `u32::MAX`) using pure 32-bit arithmetic with zero `__udivdi3` / `__muldi3`
/// helpers on RV32.
const fn mul_div_round_u32_pure32(num: u32, scale: u32, den: u32) -> u32 {
    if den == 0 || num == 0 || scale == 0 {
        return 0;
    }
    let (mut hi, lo_mul) = mul_u32_wide(num, scale);
    let (lo, carry) = lo_mul.overflowing_add(den >> 1);
    if carry {
        hi = hi.saturating_add(1);
    }
    if hi == 0 {
        return lo / den;
    }
    if hi >= den {
        return u32::MAX;
    }
    let mut rem = hi;
    let mut quot = 0u32;
    let mut cur_lo = lo;
    let mut bit = 0u32;
    while bit < 32 {
        let carry_bit = rem >> 31;
        rem = (rem << 1) | (cur_lo >> 31);
        cur_lo <<= 1;
        quot <<= 1;
        if carry_bit != 0 || rem >= den {
            rem = rem.wrapping_sub(den);
            quot |= 1;
        }
        bit += 1;
    }
    quot
}

#[inline(always)]
const fn u8x4_abs_diff(a: u32, b: u32) -> u32 {
    let mask = u8x4_ge_mask(a, b);
    let diff = a ^ b;
    let hi = b ^ (diff & mask);
    let lo = a ^ (diff & mask);
    hi - lo
}

/// Sum-of-absolute-differences (SAD) frame-to-frame motion cue produced by
/// [`r8_sad_motion_band`] and [`uyvy_sad_motion_band`].
///
/// Associative under [`Self::merge`] and [`Self::merged`] across N-core band splits. All ratio
/// getters use pure 32-bit arithmetic with zero `__udivdi3` / `__muldi3` helpers and zero floats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionSadStats {
    pub sad_sum: u32,
    pub sample_count: u32,
    pub changed_samples: u32,
    pub peak_diff: u8,
}

impl MotionSadStats {
    /// Empty motion statistics with zero samples.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            sad_sum: 0,
            sample_count: 0,
            changed_samples: 0,
            peak_diff: 0,
        }
    }

    /// Associatively merges `other` into `self` in place.
    #[inline(always)]
    pub fn merge(&mut self, other: Self) {
        self.sad_sum = self.sad_sum.saturating_add(other.sad_sum);
        self.sample_count = self.sample_count.saturating_add(other.sample_count);
        self.changed_samples = self.changed_samples.saturating_add(other.changed_samples);
        if other.peak_diff > self.peak_diff {
            self.peak_diff = other.peak_diff;
        }
    }

    /// Returns the associative merge of `self` and `other`.
    #[inline(always)]
    pub const fn merged(self, other: Self) -> Self {
        Self {
            sad_sum: self.sad_sum.saturating_add(other.sad_sum),
            sample_count: self.sample_count.saturating_add(other.sample_count),
            changed_samples: self.changed_samples.saturating_add(other.changed_samples),
            peak_diff: if other.peak_diff > self.peak_diff {
                other.peak_diff
            } else {
                self.peak_diff
            },
        }
    }

    /// Returns `round(sad_sum * 100 / sample_count)` (`0..=25500`, `0` when `sample_count == 0`)
    /// using pure 32-bit math (zero `__udivdi3`, zero floats).
    pub const fn mean_sad_x100(&self) -> u32 {
        mul_div_round_u32_pure32(self.sad_sum, 100, self.sample_count)
    }

    /// Returns `round(changed_samples * 1000 / sample_count)` clamped to `0..=1000` (`0` when
    /// `sample_count == 0`) using pure 32-bit math (zero `__udivdi3`, zero floats).
    pub const fn changed_permille(&self) -> u16 {
        let pm = mul_div_round_u32_pure32(self.changed_samples, 1000, self.sample_count);
        if pm > 1000 { 1000 } else { pm as u16 }
    }
}

/// Pure `#![no_std]` aligned-`u32` SWAR sum-of-absolute-differences (SAD) motion cue over packed
/// `R8` grayscale frames (`4` pixels per aligned `u32` load) across rows `y_range`, with exact
/// associative N-core band split parity.
///
/// Samples rows where `y % row_step.max(1) == 0` (global row index so arbitrary N-core band splits
/// merge bit-for-bit) and every `col_step_words.max(1)`-th aligned `u32` word (4 pixels per word).
/// Uses branchless 4-lane SWAR `|a - b| = u8x4_max(a, b) - u8x4_min(a, b)`, counts samples with
/// `|a - b| >= diff_thresh`, and tracks `peak_diff` across lanes with zero byte/halfword loop
/// stores, zero floats, zero `__udivdi3`, and zero `core::fmt`.
///
/// Returns [`MotionSadStats::empty`] on invalid inputs (`width_px == 0`, `width_px % 4 != 0`,
/// `height == 0`, empty/out-of-bounds `y_range`, insufficient stride or slice length).
#[allow(clippy::too_many_arguments)]
pub fn r8_sad_motion_band(
    prev_u32: &[u32],
    curr_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_words: usize,
    diff_thresh: u8,
) -> MotionSadStats {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return MotionSadStats::empty();
    }
    let row_words = width_px / 4;
    if stride_u32 < row_words {
        return MotionSadStats::empty();
    }
    let last_src_row = y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return MotionSadStats::empty();
    };
    if prev_u32.len() < req_src || curr_u32.len() < req_src {
        return MotionSadStats::empty();
    }

    let rstep = row_step.max(1);
    let cstep = col_step_words.max(1);
    let rem_y = y_range.start % rstep;
    let first_y = if rem_y == 0 {
        y_range.start
    } else {
        match y_range.start.checked_add(rstep - rem_y) {
            Some(y) => y,
            None => return MotionSadStats::empty(),
        }
    };
    if first_y >= y_range.end {
        return MotionSadStats::empty();
    }

    let thresh_splat = (diff_thresh as u32).wrapping_mul(0x0101_0101);
    let words_per_row = row_words.div_ceil(cstep) as u32;
    let samples_per_row = words_per_row.saturating_mul(4);

    let mut sad_sum = 0u32;
    let mut sample_count = 0u32;
    let mut changed_samples = 0u32;
    let mut peak_u8x4 = 0u32;

    let mut dy = first_y;
    while dy < y_range.end {
        let s_off = dy * stride_u32;
        let prow = &prev_u32[s_off..s_off + row_words];
        let crow = &curr_u32[s_off..s_off + row_words];
        let mut row_sad = 0u32;
        let mut row_changed = 0u32;

        let mut wx = 0usize;
        while wx < row_words {
            let pw = prow[wx];
            let cw = crow[wx];
            if pw != cw {
                let d = u8x4_abs_diff(pw, cw);
                row_sad += sum_u8x4_lanes(d);
                peak_u8x4 = u8x4_max(peak_u8x4, d);
                if diff_thresh != 0 {
                    let ge_ones = u8x4_ge_mask(d, thresh_splat) & 0x0101_0101;
                    row_changed += ge_ones.wrapping_mul(0x0101_0101) >> 24;
                }
            }
            wx += cstep;
        }

        sad_sum = sad_sum.saturating_add(row_sad);
        sample_count = sample_count.saturating_add(samples_per_row);
        changed_samples = changed_samples.saturating_add(row_changed);
        dy += rstep;
    }

    if diff_thresh == 0 {
        changed_samples = sample_count;
    }

    let p0 = peak_u8x4 & 0xFF;
    let p1 = (peak_u8x4 >> 8) & 0xFF;
    let p2 = (peak_u8x4 >> 16) & 0xFF;
    let p3 = peak_u8x4 >> 24;
    let peak_lo = if p1 > p0 { p1 } else { p0 };
    let peak_hi = if p3 > p2 { p3 } else { p2 };
    let peak_diff = if peak_hi > peak_lo { peak_hi } else { peak_lo } as u8;

    MotionSadStats {
        sad_sum,
        sample_count,
        changed_samples,
        peak_diff,
    }
}

/// Pure `#![no_std]` aligned-`u32` luma-only sum-of-absolute-differences (SAD) motion cue directly
/// over packed `UYVY` frames (`[U, Y0, V, Y1]` = `2` pixels per aligned `u32` load, no conversion)
/// across rows `y_range`, with exact associative N-core band split parity.
///
/// Samples rows where `y % row_step.max(1) == 0` (global row index so arbitrary N-core band splits
/// merge bit-for-bit) and every `col_step_pairs.max(1)`-th aligned `u32` pair (`2` luma pixels per
/// word). Counts luma samples with `|Y_prev - Y_curr| >= diff_thresh` and skips pairs whose luma
/// bytes (`0xFF00_FF00`) are equal (immune to chroma noise). Matches [`r8_sad_motion_band`]
/// bit-for-bit on extracted luma when `col_step_pairs == 1` and `col_step_words == 1`.
///
/// Returns [`MotionSadStats::empty`] on invalid inputs (`width_px == 0`, odd `width_px`,
/// `height == 0`, empty/out-of-bounds `y_range`, insufficient stride or slice length).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_sad_motion_band(
    prev_u32: &[u32],
    curr_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_pairs: usize,
    diff_thresh: u8,
) -> MotionSadStats {
    if width_px == 0
        || (width_px & 1) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return MotionSadStats::empty();
    }
    let row_pairs = width_px / 2;
    if stride_u32 < row_pairs {
        return MotionSadStats::empty();
    }
    let last_src_row = y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_pairs))
    else {
        return MotionSadStats::empty();
    };
    if prev_u32.len() < req_src || curr_u32.len() < req_src {
        return MotionSadStats::empty();
    }

    let rstep = row_step.max(1);
    let cstep = col_step_pairs.max(1);
    let rem_y = y_range.start % rstep;
    let first_y = if rem_y == 0 {
        y_range.start
    } else {
        match y_range.start.checked_add(rstep - rem_y) {
            Some(y) => y,
            None => return MotionSadStats::empty(),
        }
    };
    if first_y >= y_range.end {
        return MotionSadStats::empty();
    }

    let thresh_u32 = diff_thresh as u32;
    let pairs_per_row = row_pairs.div_ceil(cstep) as u32;
    let samples_per_row = pairs_per_row.saturating_mul(2);

    let mut sad_sum = 0u32;
    let mut sample_count = 0u32;
    let mut changed_samples = 0u32;
    let mut peak_u32 = 0u32;

    let mut dy = first_y;
    while dy < y_range.end {
        let s_off = dy * stride_u32;
        let prow = &prev_u32[s_off..s_off + row_pairs];
        let crow = &curr_u32[s_off..s_off + row_pairs];
        let mut row_sad = 0u32;
        let mut row_changed = 0u32;

        let mut px = 0usize;
        while px < row_pairs {
            let pw = prow[px];
            let cw = crow[px];
            if ((pw ^ cw) & 0xFF00_FF00) != 0 {
                let d0 = ((pw >> 8) & 0xFF).abs_diff((cw >> 8) & 0xFF);
                let d1 = (pw >> 24).abs_diff(cw >> 24);
                row_sad += d0 + d1;
                if d0 > peak_u32 {
                    peak_u32 = d0;
                }
                if d1 > peak_u32 {
                    peak_u32 = d1;
                }
                if diff_thresh != 0 {
                    row_changed += u32::from(d0 >= thresh_u32) + u32::from(d1 >= thresh_u32);
                }
            }
            px += cstep;
        }

        sad_sum = sad_sum.saturating_add(row_sad);
        sample_count = sample_count.saturating_add(samples_per_row);
        changed_samples = changed_samples.saturating_add(row_changed);
        dy += rstep;
    }

    if diff_thresh == 0 {
        changed_samples = sample_count;
    }

    MotionSadStats {
        sad_sum,
        sample_count,
        changed_samples,
        peak_diff: peak_u32 as u8,
    }
}

#[inline(always)]
const fn mean_u8_pure32(sum: u32, count: u32) -> u8 {
    if count == 0 {
        return 0;
    }
    let q = sum / count;
    let r = sum % count;
    let rounded = if r >= count - (count >> 1) {
        q.saturating_add(1)
    } else {
        q
    };
    if rounded > 255 { 255 } else { rounded as u8 }
}

/// Clamped RGB + luma means and dark/highlight clip statistics produced directly from packed `UYVY`
/// frames by [`uyvy_rgb_means_band`].
///
/// All fields are `u32` (zero `sb`/`sh` even on RV32 `sret`), associative under [`Self::merge`]
/// and [`Self::merged`] across N-core band splits, with pure 32-bit overflow-safe ratio getters
/// (zero `__udivdi3`, zero `__muldi3`, zero floats).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RgbLumaStats {
    pub r_sum: u32,
    pub g_sum: u32,
    pub b_sum: u32,
    pub y_sum: u32,
    pub sample_count: u32,
    pub clipped_high: u32,
    pub clipped_dark: u32,
}

impl RgbLumaStats {
    /// Empty statistics with zero samples.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            r_sum: 0,
            g_sum: 0,
            b_sum: 0,
            y_sum: 0,
            sample_count: 0,
            clipped_high: 0,
            clipped_dark: 0,
        }
    }

    /// Associatively merges `other` into `self` in place.
    #[inline(always)]
    pub fn merge(&mut self, other: Self) {
        self.r_sum = self.r_sum.saturating_add(other.r_sum);
        self.g_sum = self.g_sum.saturating_add(other.g_sum);
        self.b_sum = self.b_sum.saturating_add(other.b_sum);
        self.y_sum = self.y_sum.saturating_add(other.y_sum);
        self.sample_count = self.sample_count.saturating_add(other.sample_count);
        self.clipped_high = self.clipped_high.saturating_add(other.clipped_high);
        self.clipped_dark = self.clipped_dark.saturating_add(other.clipped_dark);
    }

    /// Returns the associative merge of `self` and `other`.
    #[inline(always)]
    pub const fn merged(self, other: Self) -> Self {
        Self {
            r_sum: self.r_sum.saturating_add(other.r_sum),
            g_sum: self.g_sum.saturating_add(other.g_sum),
            b_sum: self.b_sum.saturating_add(other.b_sum),
            y_sum: self.y_sum.saturating_add(other.y_sum),
            sample_count: self.sample_count.saturating_add(other.sample_count),
            clipped_high: self.clipped_high.saturating_add(other.clipped_high),
            clipped_dark: self.clipped_dark.saturating_add(other.clipped_dark),
        }
    }

    /// Rounded mean red channel (`0..=255`, `0` when `sample_count == 0`).
    pub const fn mean_r(&self) -> u8 {
        mean_u8_pure32(self.r_sum, self.sample_count)
    }

    /// Rounded mean green channel (`0..=255`, `0` when `sample_count == 0`).
    pub const fn mean_g(&self) -> u8 {
        mean_u8_pure32(self.g_sum, self.sample_count)
    }

    /// Rounded mean blue channel (`0..=255`, `0` when `sample_count == 0`).
    pub const fn mean_b(&self) -> u8 {
        mean_u8_pure32(self.b_sum, self.sample_count)
    }

    /// Rounded mean luma (`0..=255`, `0` when `sample_count == 0`).
    pub const fn mean_luma(&self) -> u8 {
        mean_u8_pure32(self.y_sum, self.sample_count)
    }

    /// Rounded permille (`0..=1000`) of samples with `Y >= high_thresh` (pure 32-bit, zero
    /// `__udivdi3`/`__muldi3`).
    pub const fn clipped_high_permille(&self) -> u16 {
        let pm = mul_div_round_u32_pure32(self.clipped_high, 1000, self.sample_count);
        if pm > 1000 { 1000 } else { pm as u16 }
    }

    /// Rounded permille (`0..=1000`) of samples with `Y <= dark_thresh` (pure 32-bit, zero
    /// `__udivdi3`/`__muldi3`).
    pub const fn clipped_dark_permille(&self) -> u16 {
        let pm = mul_div_round_u32_pure32(self.clipped_dark, 1000, self.sample_count);
        if pm > 1000 { 1000 } else { pm as u16 }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass BT.601 RGB + luma mean & clip
/// statistics directly over packed `UYVY` frames (`[U, Y0, V, Y1]` = `2` pixels per aligned `u32`
/// load, zero temporary RGB buffer) across rows `y_range`, with exact associative N-core band
/// split parity.
///
/// Samples rows where `y % row_step.max(1) == 0` (global row index so arbitrary N-core band splits
/// merge bit-for-bit) and every `col_step_pairs.max(1)`-th aligned `u32` pair (`2` pixels per
/// word). Converts each pixel via full-range BT.601 fixed-point math (`dr = (359*dv + 128) >> 8`,
/// `dg = (88*du + 183*dv + 128) >> 8`, `db = (454*du + 128) >> 8`, clamped to `0..=255`),
/// accumulates `R/G/B/Y` sums, and counts dark (`Y <= dark_thresh`) and highlight
/// (`Y >= high_thresh`) clips.
///
/// Returns [`RgbLumaStats::empty`] on invalid inputs (`width_px == 0`, odd `width_px`,
/// `height == 0`, empty/out-of-bounds `y_range`, insufficient stride or slice length).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_rgb_means_band(
    uyvy_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_pairs: usize,
    dark_thresh: u8,
    high_thresh: u8,
) -> RgbLumaStats {
    if width_px == 0
        || (width_px & 1) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return RgbLumaStats::empty();
    }
    let row_pairs = width_px / 2;
    if stride_u32 < row_pairs {
        return RgbLumaStats::empty();
    }
    let last_src_row = y_range.end - 1;
    let Some(req_src) = last_src_row
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_pairs))
    else {
        return RgbLumaStats::empty();
    };
    if uyvy_u32.len() < req_src {
        return RgbLumaStats::empty();
    }

    let rstep = row_step.max(1);
    let cstep = col_step_pairs.max(1);
    let rem_y = y_range.start % rstep;
    let first_y = if rem_y == 0 {
        y_range.start
    } else {
        match y_range.start.checked_add(rstep - rem_y) {
            Some(y) => y,
            None => return RgbLumaStats::empty(),
        }
    };
    if first_y >= y_range.end {
        return RgbLumaStats::empty();
    }

    let dark_t = dark_thresh as u32;
    let high_t = high_thresh as u32;
    let pairs_per_row = row_pairs.div_ceil(cstep) as u32;
    let samples_per_row = pairs_per_row.saturating_mul(2);

    let mut r_sum = 0u32;
    let mut g_sum = 0u32;
    let mut b_sum = 0u32;
    let mut y_sum = 0u32;
    let mut sample_count = 0u32;
    let mut clipped_high = 0u32;
    let mut clipped_dark = 0u32;

    let mut dy = first_y;
    while dy < y_range.end {
        let s_off = dy * stride_u32;
        let row = &uyvy_u32[s_off..s_off + row_pairs];
        let mut row_r = 0u32;
        let mut row_g = 0u32;
        let mut row_b = 0u32;
        let mut row_y = 0u32;
        let mut row_hi = 0u32;
        let mut row_dk = 0u32;

        let mut px = 0usize;
        while px < row_pairs {
            let w = row[px];
            let u = (w & 0xFF) as i32;
            let y0 = (w >> 8) & 0xFF;
            let v = ((w >> 16) & 0xFF) as i32;
            let y1 = w >> 24;

            row_y += y0 + y1;
            row_hi += u32::from(y0 >= high_t) + u32::from(y1 >= high_t);
            row_dk += u32::from(y0 <= dark_t) + u32::from(y1 <= dark_t);

            let du = u - 128;
            let dv = v - 128;
            let dr = (359 * dv + 128) >> 8;
            let dg = (88 * du + 183 * dv + 128) >> 8;
            let db = (454 * du + 128) >> 8;

            let y0i = y0 as i32;
            let y1i = y1 as i32;
            row_r += (y0i + dr).clamp(0, 255) as u32 + (y1i + dr).clamp(0, 255) as u32;
            row_g += (y0i - dg).clamp(0, 255) as u32 + (y1i - dg).clamp(0, 255) as u32;
            row_b += (y0i + db).clamp(0, 255) as u32 + (y1i + db).clamp(0, 255) as u32;

            px += cstep;
        }

        r_sum = r_sum.saturating_add(row_r);
        g_sum = g_sum.saturating_add(row_g);
        b_sum = b_sum.saturating_add(row_b);
        y_sum = y_sum.saturating_add(row_y);
        sample_count = sample_count.saturating_add(samples_per_row);
        clipped_high = clipped_high.saturating_add(row_hi);
        clipped_dark = clipped_dark.saturating_add(row_dk);
        dy += rstep;
    }

    RgbLumaStats {
        r_sum,
        g_sum,
        b_sum,
        y_sum,
        sample_count,
        clipped_high,
        clipped_dark,
    }
}

#[inline(always)]
const fn uyvy_pair_mean_y(w: u32) -> u32 {
    (((w >> 8) & 0xFF) + (w >> 24) + 1) >> 1
}

#[inline(always)]
const fn uyvy_pair_avg_uv(a: u32, b: u32) -> u32 {
    const MASK: u32 = 0x00FF_00FF;
    ((a & MASK) + (b & MASK) + 0x0001_0001) >> 1
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided quarter-scale
/// `UYVY -> I420` (planar `YCbCr 4:2:0`) decimator reading only 1-in-4 source rows
/// (`y_src = 4 * y_dst + 2`) and every second source `UYVY` pair (`8×` lower source memory traffic
/// than a full-frame pass), with exact N-core band split parity.
///
/// For an input `src_w × src_h` `UYVY` frame (`src_w` a non-zero multiple of `32`, `src_h >= 8`):
/// - Output `Y` plane has width `dst_w = src_w / 4` (`dst_w / 4` `u32` words per row) and height
///   `dst_h = src_h / 4`.
/// - Output `Cb` and `Cr` planes each have width `dst_w / 2` (`dst_w / 8` `u32` words per row) and
///   height `dst_h / 2`.
/// - `dst_y_range` must be non-empty, even-aligned (`start & 1 == 0`, `end & 1 == 0`), and
///   `end <= dst_h`, so each pair of output `Y` rows emits 1 `Cb` row and 1 `Cr` row with zero
///   cross-band write contention.
/// - Each output `Y` pixel averages the `(Y0, Y1)` pair `((Y0 + Y1 + 1) >> 1)` from source pair
///   `2 * x_dst` on row `4 * y_dst + 2`; on even `y_dst` rows each `Cb`/`Cr` sample averages the
///   two already-loaded pairs `(4 * x_c, 4 * x_c + 2)` in parallel SWAR (`0x00FF_00FF`).
///
/// Writes rows `dst_y_range` into `y_out_u32` starting at band-local row `0`, and chroma rows
/// `(dst_y_range.start / 2)..(dst_y_range.end / 2)` into `cb_out_u32` / `cr_out_u32` starting at
/// band-local chroma row `0`. Returns without writing on invalid inputs (zero floats, zero
/// division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_i420_quarter_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    y_out_u32: &mut [u32],
    cb_out_u32: &mut [u32],
    cr_out_u32: &mut [u32],
    dst_y_range: Range<usize>,
) {
    if src_w < 32
        || (src_w & 31) != 0
        || src_h < 8
        || dst_y_range.is_empty()
        || (dst_y_range.start & 1) != 0
        || (dst_y_range.end & 1) != 0
    {
        return;
    }
    let dst_h = src_h / 4;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let c_row_words = src_w / 32;
    let y_row_words = c_row_words * 2;
    if src_stride_u32 < src_row_pairs {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 4 + 2;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_y_rows = dst_y_range.end - dst_y_range.start;
    let out_c_rows = out_y_rows / 2;
    let Some(req_y) = out_y_rows.checked_mul(y_row_words) else {
        return;
    };
    let Some(req_c) = out_c_rows.checked_mul(c_row_words) else {
        return;
    };
    if uyvy_u32.len() < req_src
        || y_out_u32.len() < req_y
        || cb_out_u32.len() < req_c
        || cr_out_u32.len() < req_c
    {
        return;
    }

    let y_start = dst_y_range.start;
    for cr_y in 0..out_c_rows {
        let dy_even = y_start + cr_y * 2;
        let dy_odd = dy_even + 1;

        // Even output Y row: emit Y (2 u32 words per 16 source pairs) + Cb & Cr (1 u32 word each).
        let s_even_off = (dy_even * 4 + 2) * src_stride_u32;
        let s_even = &uyvy_u32[s_even_off..s_even_off + src_row_pairs];
        let y_even_off = (cr_y * 2) * y_row_words;
        let y_even = &mut y_out_u32[y_even_off..y_even_off + y_row_words];
        let c_off = cr_y * c_row_words;
        let cb_row = &mut cb_out_u32[c_off..c_off + c_row_words];
        let cr_row = &mut cr_out_u32[c_off..c_off + c_row_words];

        for (cx, (cb_slot, cr_slot)) in cb_row.iter_mut().zip(cr_row.iter_mut()).enumerate() {
            let sb = cx * 16;
            let w0 = s_even[sb];
            let w1 = s_even[sb + 2];
            let w2 = s_even[sb + 4];
            let w3 = s_even[sb + 6];
            let w4 = s_even[sb + 8];
            let w5 = s_even[sb + 10];
            let w6 = s_even[sb + 12];
            let w7 = s_even[sb + 14];

            let y0 = uyvy_pair_mean_y(w0);
            let y1 = uyvy_pair_mean_y(w1);
            let y2 = uyvy_pair_mean_y(w2);
            let y3 = uyvy_pair_mean_y(w3);
            let y4 = uyvy_pair_mean_y(w4);
            let y5 = uyvy_pair_mean_y(w5);
            let y6 = uyvy_pair_mean_y(w6);
            let y7 = uyvy_pair_mean_y(w7);

            y_even[cx * 2] = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
            y_even[cx * 2 + 1] = y4 | (y5 << 8) | (y6 << 16) | (y7 << 24);

            let uv0 = uyvy_pair_avg_uv(w0, w1);
            let uv1 = uyvy_pair_avg_uv(w2, w3);
            let uv2 = uyvy_pair_avg_uv(w4, w5);
            let uv3 = uyvy_pair_avg_uv(w6, w7);

            *cb_slot =
                (uv0 & 0xFF) | ((uv1 & 0xFF) << 8) | ((uv2 & 0xFF) << 16) | ((uv3 & 0xFF) << 24);
            *cr_slot = ((uv0 >> 16) & 0xFF)
                | (((uv1 >> 16) & 0xFF) << 8)
                | (((uv2 >> 16) & 0xFF) << 16)
                | (((uv3 >> 16) & 0xFF) << 24);
        }

        // Odd output Y row: emit Y only (1 u32 word per 8 source pairs).
        let s_odd_off = (dy_odd * 4 + 2) * src_stride_u32;
        let s_odd = &uyvy_u32[s_odd_off..s_odd_off + src_row_pairs];
        let y_odd_off = (cr_y * 2 + 1) * y_row_words;
        let y_odd = &mut y_out_u32[y_odd_off..y_odd_off + y_row_words];

        for (yx, dst_slot) in y_odd.iter_mut().enumerate() {
            let sb = yx * 8;
            let y0 = uyvy_pair_mean_y(s_odd[sb]);
            let y1 = uyvy_pair_mean_y(s_odd[sb + 2]);
            let y2 = uyvy_pair_mean_y(s_odd[sb + 4]);
            let y3 = uyvy_pair_mean_y(s_odd[sb + 6]);
            *dst_slot = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
        }
    }
}

#[inline(always)]
const fn interleave_u8x4_pair(cb: u32, cr: u32) -> (u32, u32) {
    let uv_lo = (cb & 0x0000_00FF)
        | ((cr & 0x0000_00FF) << 8)
        | ((cb & 0x0000_FF00) << 8)
        | ((cr & 0x0000_FF00) << 16);
    let uv_hi = ((cb >> 16) & 0x0000_00FF)
        | ((cr >> 8) & 0x0000_FF00)
        | ((cb >> 8) & 0x00FF_0000)
        | (cr & 0xFF00_0000);
    (uv_lo, uv_hi)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided quarter-scale
/// `UYVY -> NV12` (semi-planar `Y` + interleaved `UV` `4:2:0`) decimator reading only 1-in-4
/// source rows (`y_src = 4 * y_dst + 2`) and every second source `UYVY` pair (`8×` lower source
/// memory traffic than a full-frame pass), with exact N-core band split parity.
///
/// For an input `src_w × src_h` `UYVY` frame (`src_w` a non-zero multiple of `16`, `src_h >= 8`):
/// - Output `Y` plane has width `dst_w = src_w / 4` (`dst_w / 4` `u32` words/row) and height
///   `dst_h = src_h / 4`.
/// - Output interleaved `UV` plane has `dst_w / 2` `(Cb, Cr)` pairs per chroma row (`dst_w / 4`
///   `u32` words/row, each word packing `[Cb0, Cr0, Cb1, Cr1]`) and height `dst_h / 2`.
/// - `dst_y_range` must be non-empty, even-aligned (`start & 1 == 0`, `end & 1 == 0`), and
///   `end <= dst_h`, so each pair of output `Y` rows emits 1 interleaved `UV` row with zero
///   cross-band write contention.
/// - Matches [`uyvy_to_i420_quarter_band`] followed by [`i420_to_nv12_uv_pack_band`] bit-for-bit
///   for all multiple-of-32 widths.
///
/// Writes rows `dst_y_range` into `y_out_u32` starting at band-local row `0`, and interleaved
/// chroma rows `(dst_y_range.start / 2)..(dst_y_range.end / 2)` into `uv_out_u32` starting at
/// band-local chroma row `0`. Returns without writing on invalid inputs (zero floats, zero
/// division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_nv12_quarter_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    y_out_u32: &mut [u32],
    uv_out_u32: &mut [u32],
    dst_y_range: Range<usize>,
) {
    if src_w < 16
        || (src_w & 15) != 0
        || src_h < 8
        || dst_y_range.is_empty()
        || (dst_y_range.start & 1) != 0
        || (dst_y_range.end & 1) != 0
    {
        return;
    }
    let dst_h = src_h / 4;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let row_words = src_w / 16; // == dst_w / 4 == y_row_words == uv_row_words
    if src_stride_u32 < src_row_pairs {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 4 + 2;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_y_rows = dst_y_range.end - dst_y_range.start;
    let out_c_rows = out_y_rows / 2;
    let Some(req_y) = out_y_rows.checked_mul(row_words) else {
        return;
    };
    let Some(req_uv) = out_c_rows.checked_mul(row_words) else {
        return;
    };
    if uyvy_u32.len() < req_src || y_out_u32.len() < req_y || uv_out_u32.len() < req_uv {
        return;
    }

    let y_start = dst_y_range.start;
    for cr_y in 0..out_c_rows {
        let dy_even = y_start + cr_y * 2;
        let dy_odd = dy_even + 1;

        // Even output Y row: emit 1 Y u32 word + 1 interleaved [Cb0, Cr0, Cb1, Cr1] UV u32 word
        // per 8 source UYVY pairs (4 strided aligned u32 loads).
        let s_even_off = (dy_even * 4 + 2) * src_stride_u32;
        let s_even = &uyvy_u32[s_even_off..s_even_off + src_row_pairs];
        let y_even_off = (cr_y * 2) * row_words;
        let y_even = &mut y_out_u32[y_even_off..y_even_off + row_words];
        let uv_off = cr_y * row_words;
        let uv_row = &mut uv_out_u32[uv_off..uv_off + row_words];

        for (wx, (y_slot, uv_slot)) in y_even.iter_mut().zip(uv_row.iter_mut()).enumerate() {
            let sb = wx * 8;
            let w0 = s_even[sb];
            let w1 = s_even[sb + 2];
            let w2 = s_even[sb + 4];
            let w3 = s_even[sb + 6];

            let y0 = uyvy_pair_mean_y(w0);
            let y1 = uyvy_pair_mean_y(w1);
            let y2 = uyvy_pair_mean_y(w2);
            let y3 = uyvy_pair_mean_y(w3);
            *y_slot = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);

            let uv0 = uyvy_pair_avg_uv(w0, w1);
            let uv1 = uyvy_pair_avg_uv(w2, w3);
            *uv_slot = (uv0 & 0xFF)
                | ((uv0 >> 8) & 0xFF00)
                | ((uv1 & 0xFF) << 16)
                | ((uv1 & 0x00FF_0000) << 8);
        }

        // Odd output Y row: emit Y only (1 u32 word per 8 source UYVY pairs).
        let s_odd_off = (dy_odd * 4 + 2) * src_stride_u32;
        let s_odd = &uyvy_u32[s_odd_off..s_odd_off + src_row_pairs];
        let y_odd_off = (cr_y * 2 + 1) * row_words;
        let y_odd = &mut y_out_u32[y_odd_off..y_odd_off + row_words];

        for (wx, y_slot) in y_odd.iter_mut().enumerate() {
            let sb = wx * 8;
            let y0 = uyvy_pair_mean_y(s_odd[sb]);
            let y1 = uyvy_pair_mean_y(s_odd[sb + 2]);
            let y2 = uyvy_pair_mean_y(s_odd[sb + 4]);
            let y3 = uyvy_pair_mean_y(s_odd[sb + 6]);
            *y_slot = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR `I420 -> NV12` chroma interleaver
/// packing planar `Cb` (`[cb0, cb1, cb2, cb3]`) and `Cr` (`[cr0, cr1, cr2, cr3]`) `u32` words
/// into interleaved `NV12` `UV` pairs (`[cb0, cr0, cb1, cr1]`, `[cb2, cr2, cb3, cr3]`) across
/// chroma rows `uv_y_range`, with exact N-core band split parity.
///
/// Writes chroma rows `uv_y_range` into `uv_out_u32` starting at band-local row `0`. Requires
/// `uv_width_px` a non-zero multiple of `4`, `uv_height >= 1`, non-empty `uv_y_range` with
/// `uv_y_range.end <= uv_height`, and sufficient slice lengths (`cb_u32`/`cr_u32` >=
/// `uv_y_range.end * (uv_width_px / 4)`, `uv_out_u32` >= `out_rows * (uv_width_px / 2)`); returns
/// without writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`,
/// `sh = 0`).
pub fn i420_to_nv12_uv_pack_band(
    cb_u32: &[u32],
    cr_u32: &[u32],
    uv_out_u32: &mut [u32],
    uv_width_px: usize,
    uv_height: usize,
    uv_y_range: Range<usize>,
) {
    if uv_width_px == 0
        || (uv_width_px & 3) != 0
        || uv_height == 0
        || uv_y_range.is_empty()
        || uv_y_range.end > uv_height
    {
        return;
    }
    let c_row_words = uv_width_px / 4;
    let Some(start_c) = uv_y_range.start.checked_mul(c_row_words) else {
        return;
    };
    let Some(end_c) = uv_y_range.end.checked_mul(c_row_words) else {
        return;
    };
    let total_c = end_c - start_c;
    let Some(req_uv) = total_c.checked_mul(2) else {
        return;
    };
    if cb_u32.len() < end_c || cr_u32.len() < end_c || uv_out_u32.len() < req_uv {
        return;
    }

    let cb_slice = &cb_u32[start_c..end_c];
    let cr_slice = &cr_u32[start_c..end_c];
    let uv_slice = &mut uv_out_u32[..req_uv];

    for (i, (&cb, &cr)) in cb_slice.iter().zip(cr_slice.iter()).enumerate() {
        let (lo, hi) = interleave_u8x4_pair(cb, cr);
        let out = &mut uv_slice[i * 2..i * 2 + 2];
        out[0] = lo;
        out[1] = hi;
    }
}

#[inline(always)]
const fn swap_rgb565x2_u32(w: u32) -> u32 {
    ((w & 0x00FF_00FF) << 8) | ((w >> 8) & 0x00FF_00FF)
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn uyvy_to_rgb565_quarter_band_impl<const BIG_ENDIAN: bool>(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w < 8 || (src_w & 7) != 0 || src_h < 4 || dst_y_range.is_empty() {
        return;
    }
    let dst_h = src_h / 4;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let dst_row_words = src_w / 8;
    if src_stride_u32 < src_row_pairs || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 4 + 2;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if uyvy_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let s_off = (dy * 4 + 2) * src_stride_u32;
        let srow = &uyvy_u32[s_off..s_off + src_row_pairs];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + dst_row_words];

        for (wx, dst_slot) in drow.iter_mut().enumerate() {
            let sb = wx * 4;
            let w0 = srow[sb];
            let w1 = srow[sb + 2];

            let p0 = bt601_yuv_to_rgb565_le(uyvy_pair_mean_y(w0), w0 & 0xFF, (w0 >> 16) & 0xFF);
            let p1 = bt601_yuv_to_rgb565_le(uyvy_pair_mean_y(w1), w1 & 0xFF, (w1 >> 16) & 0xFF);
            let packed = p0 | (p1 << 16);
            *dst_slot = if BIG_ENDIAN {
                swap_rgb565x2_u32(packed)
            } else {
                packed
            };
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided quarter-scale
/// `UYVY -> RGB565 LE` decimator reading only 1-in-4 source rows (`y_src = 4 * y_dst + 2`) and
/// every second source `UYVY` pair (`8×` lower source memory traffic than a full-frame pass),
/// with exact N-core band split parity.
///
/// For an input `src_w × src_h` `UYVY` frame (`src_w` a non-zero multiple of `8`, `src_h >= 4`):
/// output dimensions are `(src_w / 4) × (src_h / 4)` (`src_w / 8` aligned `u32` words per row,
/// each word packing 2 little-endian `RGB565` pixels `p0 | (p1 << 16)`). Converts each strided
/// pair via full-range BT.601 fixed-point math (`(Y0 + Y1 + 1) >> 1` + `(U, V)`).
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_rgb565_le_quarter_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    uyvy_to_rgb565_quarter_band_impl::<false>(
        uyvy_u32,
        src_stride_u32,
        src_w,
        src_h,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided quarter-scale
/// `UYVY -> RGB565 BE` (wire big-endian byte order per pixel) decimator reading only 1-in-4
/// source rows (`y_src = 4 * y_dst + 2`) and every second source `UYVY` pair (`8×` lower source
/// memory traffic than a full-frame pass), with exact N-core band split parity.
///
/// Identical to [`uyvy_to_rgb565_le_quarter_band`] with each 16-bit `RGB565` lane byte-swapped in
/// SWAR before the aligned `u32` store. Writes rows `dst_y_range` into `dst_band_u32` starting at
/// band-local row `0`. Returns without writing on invalid inputs (zero floats, zero division, zero
/// `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_rgb565_be_quarter_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    uyvy_to_rgb565_quarter_band_impl::<true>(
        uyvy_u32,
        src_stride_u32,
        src_w,
        src_h,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided quarter-scale
/// `UYVY -> R8` luma decimator reading only 1-in-4 source rows (`y_src = 4 * y_dst + 2`) and every
/// second source `UYVY` pair (`8×` lower source memory traffic than a full-frame pass), with exact
/// N-core band split parity.
///
/// For an input `src_w × src_h` `UYVY` frame (`src_w` a non-zero multiple of `16`, `src_h >= 4`):
/// output dimensions are `(src_w / 4) × (src_h / 4)` (`src_w / 16` aligned `u32` words per row,
/// each word packing 4 rounded pair-averaged luma bytes `((Y0 + Y1 + 1) >> 1)`). Matches the `Y`
/// plane produced by [`uyvy_to_i420_quarter_band`] and [`uyvy_to_nv12_quarter_band`] bit-for-bit.
///
/// Writes rows `dst_y_range` into `dst_r8_u32` starting at band-local row `0`. Returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_quarter_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_r8_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w < 16 || (src_w & 15) != 0 || src_h < 4 || dst_y_range.is_empty() {
        return;
    }
    let dst_h = src_h / 4;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let dst_row_words = src_w / 16;
    if src_stride_u32 < src_row_pairs || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 4 + 2;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if uyvy_u32.len() < req_src || dst_r8_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let s_off = (dy * 4 + 2) * src_stride_u32;
        let srow = &uyvy_u32[s_off..s_off + src_row_pairs];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_r8_u32[d_off..d_off + dst_row_words];

        for (wx, dst_slot) in drow.iter_mut().enumerate() {
            let sb = wx * 8;
            let y0 = uyvy_pair_mean_y(srow[sb]);
            let y1 = uyvy_pair_mean_y(srow[sb + 2]);
            let y2 = uyvy_pair_mean_y(srow[sb + 4]);
            let y3 = uyvy_pair_mean_y(srow[sb + 6]);
            *dst_slot = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn uyvy_half_to_rgb565_band_impl<const BIG_ENDIAN: bool>(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w < 4 || (src_w & 3) != 0 || src_h < 2 || dst_y_range.is_empty() {
        return;
    }
    let dst_h = src_h / 2;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let dst_row_words = src_w / 4;
    if src_stride_u32 < src_row_pairs || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 2 + 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if uyvy_u32.len() < req_src || dst_band_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let s_off = (dy * 2 + 1) * src_stride_u32;
        let srow = &uyvy_u32[s_off..s_off + src_row_pairs];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_band_u32[d_off..d_off + dst_row_words];

        for (wx, dst_slot) in drow.iter_mut().enumerate() {
            let sb = wx * 2;
            let w0 = srow[sb];
            let w1 = srow[sb + 1];

            let p0 = bt601_yuv_to_rgb565_le(uyvy_pair_mean_y(w0), w0 & 0xFF, (w0 >> 16) & 0xFF);
            let p1 = bt601_yuv_to_rgb565_le(uyvy_pair_mean_y(w1), w1 & 0xFF, (w1 >> 16) & 0xFF);
            let packed = p0 | (p1 << 16);
            *dst_slot = if BIG_ENDIAN {
                swap_rgb565x2_u32(packed)
            } else {
                packed
            };
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided half-scale
/// `UYVY -> RGB565 LE` decimator reading only 1-in-2 source rows (`y_src = 2 * y_dst + 1`, `2×`
/// lower source memory traffic than a full-frame pass), with exact N-core band split parity.
///
/// For an input `src_w × src_h` `UYVY` frame (`src_w` a non-zero multiple of `4`, `src_h >= 2`):
/// output dimensions are `(src_w / 2) × (src_h / 2)` (`src_w / 4` aligned `u32` words per row,
/// each word packing 2 little-endian `RGB565` pixels `p0 | (p1 << 16)` converted from adjacent
/// `UYVY` pairs via full-range BT.601 fixed-point math).
///
/// Writes rows `dst_y_range` into `dst_band_u32` starting at band-local row `0`. Returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_half_to_rgb565_le_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    uyvy_half_to_rgb565_band_impl::<false>(
        uyvy_u32,
        src_stride_u32,
        src_w,
        src_h,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided half-scale
/// `UYVY -> RGB565 BE` (wire big-endian byte order per pixel) decimator reading only 1-in-2 source
/// rows (`y_src = 2 * y_dst + 1`, `2×` lower source memory traffic than a full-frame pass), with
/// exact N-core band split parity.
///
/// Identical to [`uyvy_half_to_rgb565_le_band`] with each 16-bit `RGB565` lane byte-swapped in
/// SWAR before the aligned `u32` store. Writes rows `dst_y_range` into `dst_band_u32` starting at
/// band-local row `0`. Returns without writing on invalid inputs (zero floats, zero division, zero
/// `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_half_to_rgb565_be_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_band_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    uyvy_half_to_rgb565_band_impl::<true>(
        uyvy_u32,
        src_stride_u32,
        src_w,
        src_h,
        dst_band_u32,
        dst_stride_u32,
        dst_y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass strided 1/8th-scale
/// `UYVY -> R8` luma decimator reading only 1-in-8 source rows (`y_src = 8 * y_dst + 4`) and every
/// 4th source `UYVY` pair (`32×` lower source memory traffic than a full-frame pass), with exact
/// N-core band split parity.
///
/// For an input `src_w × src_h` `UYVY` frame (`src_w` a non-zero multiple of `32`, `src_h >= 8`):
/// output dimensions are `(src_w / 8) × (src_h / 8)` (`src_w / 32` aligned `u32` words per row,
/// each word packing 4 rounded pair-averaged luma bytes `((Y0 + Y1 + 1) >> 1)`).
///
/// Writes rows `dst_y_range` into `dst_r8_u32` starting at band-local row `0`. Returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_to_r8_eighth_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_r8_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w < 32 || (src_w & 31) != 0 || src_h < 8 || dst_y_range.is_empty() {
        return;
    }
    let dst_h = src_h / 8;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let dst_row_words = src_w / 32;
    if src_stride_u32 < src_row_pairs || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 8 + 4;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if uyvy_u32.len() < req_src || dst_r8_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let s_off = (dy * 8 + 4) * src_stride_u32;
        let srow = &uyvy_u32[s_off..s_off + src_row_pairs];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_r8_u32[d_off..d_off + dst_row_words];

        for (wx, dst_slot) in drow.iter_mut().enumerate() {
            let sb = wx * 16;
            let y0 = uyvy_pair_mean_y(srow[sb]);
            let y1 = uyvy_pair_mean_y(srow[sb + 4]);
            let y2 = uyvy_pair_mean_y(srow[sb + 8]);
            let y3 = uyvy_pair_mean_y(srow[sb + 12]);
            *dst_slot = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
        }
    }
}

type Col4 = (u32, u32, u32, u32);

#[inline(always)]
const fn sobel_vcols_u32(t: u32, m: u32, b: u32) -> (Col4, Col4) {
    const MASK: u32 = 0x00FF_00FF;
    let te = t & MASK;
    let to = (t >> 8) & MASK;
    let me = m & MASK;
    let mo = (m >> 8) & MASK;
    let be = b & MASK;
    let bo = (b >> 8) & MASK;

    // Vertical Sobel weights [1, 2, 1] per column (0..=1020, fits in 16-bit lane without carry).
    let sxe = te + (me << 1) + be;
    let sxo = to + (mo << 1) + bo;
    // Biased vertical difference (255 + b - t) per column (0..=510, zero borrow/carry).
    let dye = be + MASK - te;
    let dyo = bo + MASK - to;

    (
        (sxe & 0xFFFF, sxo & 0xFFFF, sxe >> 16, sxo >> 16),
        (dye & 0xFFFF, dyo & 0xFFFF, dye >> 16, dyo >> 16),
    )
}

#[inline(always)]
const fn sobel_mag_lane(sx_l: u32, sx_r: u32, dy_l: u32, dy_c: u32, dy_r: u32) -> u32 {
    let gx = sx_r.abs_diff(sx_l);
    let gy = (dy_l + (dy_c << 1) + dy_r).abs_diff(1020);
    let mag = (gx + gy) >> 2;
    if mag > 255 { 255 } else { mag }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
const fn pack_sobel_word(
    prev_sx: u32,
    sx: Col4,
    next_sx: u32,
    prev_dy: u32,
    dy: Col4,
    next_dy: u32,
) -> u32 {
    let m0 = sobel_mag_lane(prev_sx, sx.1, prev_dy, dy.0, dy.1);
    let m1 = sobel_mag_lane(sx.0, sx.2, dy.0, dy.1, dy.2);
    let m2 = sobel_mag_lane(sx.1, sx.3, dy.1, dy.2, dy.3);
    let m3 = sobel_mag_lane(sx.2, next_sx, dy.2, dy.3, next_dy);
    m0 | (m1 << 8) | (m2 << 16) | (m3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 3×3 Sobel gradient magnitude filter
/// over packed `R8` grayscale (`4` pixels per `u32` load & store) with clamped borders and exact
/// N-core band split parity.
///
/// Computes `((|Gx| + |Gy|) >> 2).min(255)` for each pixel using a separable sliding 4-column SWAR
/// vertical accumulator (`3` aligned `u32` loads -> `1` aligned `u32` store per 4 pixels, zero
/// redundant source loads, zero multiplies, zero divisions, zero floats).
///
/// Writes rows `y_range` into `dst_u32` starting at band-local row `0`. Requires `width_px` a
/// non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns without writing
/// on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_sobel_grad_mag_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let y_start = y_range.start;
    for dy in y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        let (mut sx, mut dv) = sobel_vcols_u32(rt[0], rm[0], rb[0]);
        let mut prev_sx = sx.0;
        let mut prev_dv = dv.0;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let (nsx, ndv) = sobel_vcols_u32(rt[wx + 1], rm[wx + 1], rb[wx + 1]);
            drow[wx] = pack_sobel_word(prev_sx, sx, nsx.0, prev_dv, dv, ndv.0);
            prev_sx = sx.3;
            prev_dv = dv.3;
            sx = nsx;
            dv = ndv;
            wx += 1;
        }
        drow[row_words - 1] = pack_sobel_word(prev_sx, sx, sx.3, prev_dv, dv, dv.3);
    }
}

#[inline(always)]
fn overlay_rgb565_pair_masked(dst: &mut u32, pair_mask_lo16: u32, hl_pair: u32) {
    if pair_mask_lo16 == 0 {
        return;
    }
    if pair_mask_lo16 == 0x0000_FFFF {
        *dst = hl_pair;
    } else {
        let t = (pair_mask_lo16 & 0x0000_00FF) | ((pair_mask_lo16 & 0x0000_FF00) << 8);
        let mask32 = t | (t << 8);
        let cur = *dst;
        *dst = cur ^ ((cur ^ hl_pair) & mask32);
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn rgb565_overlay_focus_peaking_band_impl<const BIG_ENDIAN: bool>(
    dst_rgb565_u32: &mut [u32],
    dst_stride_u32: usize,
    grad_u32: &[u32],
    grad_stride_u32: usize,
    width_px: usize,
    height: usize,
    edge_thresh: u8,
    highlight_rgb565: u16,
    y_range: Range<usize>,
) {
    if width_px < 2
        || (width_px & 1) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let dst_row_words = width_px / 2;
    let grad_row_words = width_px.div_ceil(4);
    if dst_stride_u32 < dst_row_words || grad_stride_u32 < grad_row_words {
        return;
    }
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    let Some(req_grad) = (y_range.end - 1)
        .checked_mul(grad_stride_u32)
        .and_then(|n| n.checked_add(grad_row_words))
    else {
        return;
    };
    if dst_rgb565_u32.len() < req_dst || grad_u32.len() < req_grad {
        return;
    }

    let thresh_splat = (edge_thresh as u32).wrapping_mul(0x0101_0101);
    let hl_px = if BIG_ENDIAN {
        highlight_rgb565.swap_bytes() as u32
    } else {
        highlight_rgb565 as u32
    };
    let hl_pair = hl_px | (hl_px << 16);
    let full_quads = width_px / 4;
    let has_tail = (width_px & 2) != 0;
    let y_start = y_range.start;

    for y in y_range {
        let g_off = y * grad_stride_u32;
        let grow = &grad_u32[g_off..g_off + grad_row_words];
        let d_off = (y - y_start) * dst_stride_u32;
        let drow = &mut dst_rgb565_u32[d_off..d_off + dst_row_words];

        let mut wx = 0usize;
        while wx < full_quads {
            let ge = u8x4_ge_mask(grow[wx], thresh_splat);
            if ge != 0 {
                let dx = wx * 2;
                overlay_rgb565_pair_masked(&mut drow[dx], ge & 0x0000_FFFF, hl_pair);
                overlay_rgb565_pair_masked(&mut drow[dx + 1], ge >> 16, hl_pair);
            }
            wx += 1;
        }
        if has_tail {
            let ge = u8x4_ge_mask(grow[full_quads], thresh_splat);
            let lo = ge & 0x0000_FFFF;
            if lo != 0 {
                overlay_rgb565_pair_masked(&mut drow[full_quads * 2], lo, hl_pair);
            }
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place focus-peaking overlay onto a
/// little-endian `RGB565` viewport band from a packed `R8` gradient-magnitude map (such as
/// [`r8_sobel_grad_mag_band`]).
///
/// For each 4-pixel `u32` gradient word (`2` `RGB565` `u32` words), tests all 4 lanes via SWAR
/// `grad >= edge_thresh` and fast-skips all-below-threshold quads with zero destination reads or
/// writes. Pixels at or above `edge_thresh` are replaced with `highlight_rgb565` (little-endian
/// halfword layout) via aligned `u32` loads/stores only.
///
/// Operates on band-local rows `0..y_range.len()` of `dst_rgb565_u32` against global rows `y_range`
/// of `grad_u32` for lock-free N-core splits. Requires `width_px` non-zero even, `height >= 1`,
/// and sufficient slice lengths; returns without modifying `dst_rgb565_u32` on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn rgb565_overlay_focus_peaking_le_band(
    dst_rgb565_u32: &mut [u32],
    dst_stride_u32: usize,
    grad_u32: &[u32],
    grad_stride_u32: usize,
    width_px: usize,
    height: usize,
    edge_thresh: u8,
    highlight_rgb565: u16,
    y_range: Range<usize>,
) {
    rgb565_overlay_focus_peaking_band_impl::<false>(
        dst_rgb565_u32,
        dst_stride_u32,
        grad_u32,
        grad_stride_u32,
        width_px,
        height,
        edge_thresh,
        highlight_rgb565,
        y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place focus-peaking overlay onto a
/// big-endian `RGB565` viewport band from a packed `R8` gradient-magnitude map (such as
/// [`r8_sobel_grad_mag_band`]).
///
/// Identical to [`rgb565_overlay_focus_peaking_le_band`] except `highlight_rgb565` is byte-swapped
/// into big-endian `RGB565` wire order before masking into `dst_rgb565_u32`.
#[allow(clippy::too_many_arguments)]
pub fn rgb565_overlay_focus_peaking_be_band(
    dst_rgb565_u32: &mut [u32],
    dst_stride_u32: usize,
    grad_u32: &[u32],
    grad_stride_u32: usize,
    width_px: usize,
    height: usize,
    edge_thresh: u8,
    highlight_rgb565: u16,
    y_range: Range<usize>,
) {
    rgb565_overlay_focus_peaking_band_impl::<true>(
        dst_rgb565_u32,
        dst_stride_u32,
        grad_u32,
        grad_stride_u32,
        width_px,
        height,
        edge_thresh,
        highlight_rgb565,
        y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) strided 256-bin luma histogram over a
/// packed `R8` plane (`4` pixels per `u32` load) for rows in `y_range`, returning the exact number
/// of pixels sampled.
///
/// Accumulates (`+= 1`) pixel counts into `bins` on a globally aligned sampling grid
/// (`y % step_y == 0` with `step_y = row_step.max(1)`, word column
/// `wx = 0, step_x, 2 * step_x, ...` with `step_x = col_step_words.max(1)`). Partial tail words
/// when `width_px % 4 != 0` ignore unused high padding bytes. Zero `bins` before a fresh pass;
/// summing per-band `[u32; 256]` arrays and returned sample counts across arbitrary splits of
/// `0..height` is bit-exact associative.
///
/// Pairs with [`uyvy_to_r8_quarter_band`] / [`uyvy_to_r8_eighth_band`] and
/// [`build_percentile_stretch_lut`]. Returns `0` without modifying `bins` on invalid inputs or
/// when `y_range` contains no aligned rows (zero floats, zero 64-bit helpers, zero `core::fmt`,
/// `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_hist256_band(
    src_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
    row_step: usize,
    col_step_words: usize,
    bins: &mut [u32; 256],
) -> u32 {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return 0;
    }
    let full_words = width_px / 4;
    let tail = width_px & 3;
    let src_words = width_px.div_ceil(4);
    if stride_u32 < src_words {
        return 0;
    }

    let step_y = row_step.max(1);
    let step_x = col_step_words.max(1);
    let rem_y = y_range.start % step_y;
    let first_y = if rem_y == 0 {
        y_range.start
    } else {
        match y_range.start.checked_add(step_y - rem_y) {
            Some(y) => y,
            None => return 0,
        }
    };
    if first_y >= y_range.end {
        return 0;
    }
    let last_y = first_y + ((y_range.end - 1 - first_y) / step_y) * step_y;
    let Some(req_src) = last_y
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(src_words))
    else {
        return 0;
    };
    if src_u32.len() < req_src {
        return 0;
    }

    let sampled_full_words = full_words.div_ceil(step_x);
    let sample_tail = tail != 0 && sampled_full_words.wrapping_mul(step_x) == full_words;
    let samples_per_row = (sampled_full_words as u32)
        .saturating_mul(4)
        .saturating_add(if sample_tail { tail as u32 } else { 0 });

    let mut sample_count = 0u32;
    let mut y = first_y;
    if step_x == 1 {
        while y < y_range.end {
            let row = &src_u32[y * stride_u32..y * stride_u32 + src_words];
            for &w in &row[..full_words] {
                bins[(w & 0xFF) as usize] += 1;
                bins[((w >> 8) & 0xFF) as usize] += 1;
                bins[((w >> 16) & 0xFF) as usize] += 1;
                bins[(w >> 24) as usize] += 1;
            }
            let tail_word = if sample_tail {
                row.get(full_words).copied()
            } else {
                None
            };
            if let Some(w) = tail_word {
                bins[(w & 0xFF) as usize] += 1;
                if tail >= 2 {
                    bins[((w >> 8) & 0xFF) as usize] += 1;
                }
                if tail >= 3 {
                    bins[((w >> 16) & 0xFF) as usize] += 1;
                }
            }
            sample_count = sample_count.saturating_add(samples_per_row);
            y += step_y;
        }
    } else {
        while y < y_range.end {
            let row = &src_u32[y * stride_u32..y * stride_u32 + src_words];
            let mut x = 0usize;
            while x < full_words {
                let w = row[x];
                bins[(w & 0xFF) as usize] += 1;
                bins[((w >> 8) & 0xFF) as usize] += 1;
                bins[((w >> 16) & 0xFF) as usize] += 1;
                bins[(w >> 24) as usize] += 1;
                x += step_x;
            }
            let tail_word = if sample_tail {
                row.get(full_words).copied()
            } else {
                None
            };
            if let Some(w) = tail_word {
                bins[(w & 0xFF) as usize] += 1;
                if tail >= 2 {
                    bins[((w >> 8) & 0xFF) as usize] += 1;
                }
                if tail >= 3 {
                    bins[((w >> 16) & 0xFF) as usize] += 1;
                }
            }
            sample_count = sample_count.saturating_add(samples_per_row);
            y += step_y;
        }
    }
    sample_count
}

#[inline(always)]
fn lut4_u32(w: u32, lut: &[u8; 256]) -> u32 {
    let b0 = lut[(w & 0xFF) as usize] as u32;
    let b1 = lut[((w >> 8) & 0xFF) as usize] as u32;
    let b2 = lut[((w >> 16) & 0xFF) as usize] as u32;
    let b3 = lut[(w >> 24) as usize] as u32;
    b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) 4-pixel-per-word 256-entry LUT tone-curve
/// / contrast stretch from packed `R8` `src_u32` into `dst_u32` over rows `y_range`.
///
/// Supports arbitrary `width_px >= 1`: when `width_px % 4 != 0`, the unused high bytes of the
/// partial tail word in `dst_u32` are preserved untouched via a branchless `u32` bitmask (`sb = 0`,
/// `sh = 0`). Reads global rows `y_range` from `src_u32` and writes band-local rows
/// `0..y_range.len()` into `dst_u32` for lock-free N-core splits.
///
/// Pairs with [`r8_hist256_band`] and [`build_percentile_stretch_lut`]. Returns without writing on
/// invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_apply_lut_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    lut: &[u8; 256],
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let full_words = width_px / 4;
    let tail = width_px & 3;
    let row_words = width_px.div_ceil(4);
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let Some(req_src) = (y_range.end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let tail_mask = if tail != 0 {
        (1u32 << (tail * 8)) - 1
    } else {
        0
    };
    let y_start = y_range.start;
    for y in y_range {
        let s_off = y * src_stride_u32;
        let srow = &src_u32[s_off..s_off + row_words];
        let d_off = (y - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        for (d, &s) in drow[..full_words].iter_mut().zip(&srow[..full_words]) {
            *d = lut4_u32(s, lut);
        }
        if tail != 0 {
            let mapped = lut4_u32(srow[full_words], lut);
            let cur = drow[full_words];
            drow[full_words] = cur ^ ((cur ^ mapped) & tail_mask);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place 4-pixel-per-word 256-entry LUT
/// tone-curve / contrast stretch over a packed `R8` band covering rows `y_range`.
///
/// Operates on band-local rows `0..y_range.len()` of `band_u32` so N cores can pass disjoint
/// mutable row slices lock-free. Supports arbitrary `width_px >= 1` while preserving any unused
/// high tail bytes in partial final words (`sb = 0`, `sh = 0`).
///
/// Pairs with [`r8_hist256_band`] and [`build_percentile_stretch_lut`]. Returns without modifying
/// `band_u32` on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_apply_lut_in_place_band(
    band_u32: &mut [u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    lut: &[u8; 256],
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let full_words = width_px / 4;
    let tail = width_px & 3;
    let row_words = width_px.div_ceil(4);
    if stride_u32 < row_words {
        return;
    }
    let out_rows = y_range.end - y_range.start;
    let Some(req_band) = (out_rows - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if band_u32.len() < req_band {
        return;
    }

    let tail_mask = if tail != 0 {
        (1u32 << (tail * 8)) - 1
    } else {
        0
    };
    for local_y in 0..out_rows {
        let off = local_y * stride_u32;
        let row = &mut band_u32[off..off + row_words];
        for slot in &mut row[..full_words] {
            *slot = lut4_u32(*slot, lut);
        }
        if tail != 0 {
            let cur = row[full_words];
            let mapped = lut4_u32(cur, lut);
            row[full_words] = cur ^ ((cur ^ mapped) & tail_mask);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass fused quarter-scale
/// `UYVY -> LUT-stretched R8` band downscaler.
///
/// Reads 1 in 4 source rows (`y_src = 4 * y_dst + 2`) and every 2nd `UYVY` pair (`8×` lower
/// source read traffic), computes the rounded pair luma `((Y0 + Y1 + 1) >> 1)`, maps each byte
/// through `lut` in-register, and packs 4 output bytes per aligned `u32` store with zero
/// intermediate buffer. Output matches [`uyvy_to_r8_quarter_band`] followed by
/// [`r8_apply_lut_in_place_band`] bit-for-bit.
///
/// Requires `src_w >= 16` a multiple of `16`, `src_h >= 4`, and `dst_y_range.end <= src_h / 4`;
/// writes band-local rows `0..dst_y_range.len()` into `dst_r8_u32`. Returns without writing on
/// invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_luma_lut_to_r8_quarter_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    lut: &[u8; 256],
    dst_r8_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w < 16 || (src_w & 15) != 0 || src_h < 4 || dst_y_range.is_empty() {
        return;
    }
    let dst_h = src_h / 4;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let dst_row_words = src_w / 16;
    if src_stride_u32 < src_row_pairs || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 4 + 2;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if uyvy_u32.len() < req_src || dst_r8_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let s_off = (dy * 4 + 2) * src_stride_u32;
        let srow = &uyvy_u32[s_off..s_off + src_row_pairs];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_r8_u32[d_off..d_off + dst_row_words];

        for (wx, dst_slot) in drow.iter_mut().enumerate() {
            let sb = wx * 8;
            let y0 = lut[(uyvy_pair_mean_y(srow[sb]) & 0xFF) as usize] as u32;
            let y1 = lut[(uyvy_pair_mean_y(srow[sb + 2]) & 0xFF) as usize] as u32;
            let y2 = lut[(uyvy_pair_mean_y(srow[sb + 4]) & 0xFF) as usize] as u32;
            let y3 = lut[(uyvy_pair_mean_y(srow[sb + 6]) & 0xFF) as usize] as u32;
            *dst_slot = y0 | (y1 << 8) | (y2 << 16) | (y3 << 24);
        }
    }
}

#[inline(always)]
const fn swar_box2x2_pair(t: u32, b: u32) -> u32 {
    const EVEN: u32 = 0x00FF_00FF;
    let st = (t & EVEN) + ((t >> 8) & EVEN);
    let sb = (b & EVEN) + ((b >> 8) & EVEN);
    let sum = st + sb + 0x0002_0002;
    (sum >> 2) & EVEN
}

#[inline(always)]
const fn expand_u8x2_to_u8x4(pair_lo16: u32) -> u32 {
    let spread = (pair_lo16 & 0x0000_00FF) | ((pair_lo16 & 0x0000_FF00) << 8);
    spread | (spread << 8)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 2×2 box-filter `R8` pyramid
/// downscaler.
///
/// Computes rounded 2×2 box averages `(a + b + c + d + 2) >> 2` directly from pairs of adjacent
/// aligned `u32` source rows (`2 * y_dst` and `2 * y_dst + 1`) using pure SWAR lane masking
/// (`(w & 0x00FF_00FF) + ((w >> 8) & 0x00FF_00FF)`), packing 4 output bytes per aligned `u32`
/// store. Output dimensions are `(src_w / 2) × (src_h / 2)` (`src_w / 8` `u32` words per row).
///
/// Writes rows `dst_y_range` into `dst_u32` starting at band-local row `0` for lock-free N-core
/// splits. Requires `src_w >= 8` a multiple of `8`, `src_h >= 2`, `dst_y_range.end <= src_h / 2`,
/// and sufficient slice lengths; returns without writing on invalid inputs (zero floats, zero
/// division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_downsample_2x2_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w < 8 || (src_w & 7) != 0 || src_h < 2 || dst_y_range.is_empty() {
        return;
    }
    let dst_h = src_h / 2;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_words = src_w / 4;
    let dst_row_words = src_w / 8;
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 2 + 1;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_words))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    for dy in dst_y_range {
        let t_off = (dy * 2) * src_stride_u32;
        let b_off = t_off + src_stride_u32;
        let rt = &src_u32[t_off..t_off + src_row_words];
        let rb = &src_u32[b_off..b_off + src_row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + dst_row_words];

        for (wx, dst_slot) in drow.iter_mut().enumerate() {
            let sx = wx * 2;
            let p01 = swar_box2x2_pair(rt[sx], rb[sx]);
            let p23 = swar_box2x2_pair(rt[sx + 1], rb[sx + 1]);
            *dst_slot = (p01 & 0xFF) | (p01 >> 8) | (p23 << 16) | ((p23 >> 16) << 24);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 2×2 nearest-neighbor `R8` pyramid
/// upsampler.
///
/// Doubles every pixel horizontally and vertically via pure bit-ops (`[a, b, c, d] -> [a, a, b, b]`
/// and `[c, c, d, d]` stored into output rows `2 * y` and `2 * y + 1`), loading each source `u32`
/// word once for 4 aligned `u32` stores. Output dimensions are `(src_w * 2) × (src_h * 2)`
/// (`src_w / 2` `u32` words per row).
///
/// Reads global source rows `src_y_range` and writes `2 * src_y_range.len()` band-local rows into
/// `dst_u32` starting at row `0` for lock-free N-core splits. Requires `src_w >= 4` a multiple of
/// `4`, `src_h >= 1`, `src_y_range.end <= src_h`, and sufficient slice lengths; returns without
/// writing on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_upsample_2x2_nearest_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    src_y_range: Range<usize>,
) {
    if src_w < 4
        || (src_w & 3) != 0
        || src_h == 0
        || src_y_range.is_empty()
        || src_y_range.end > src_h
    {
        return;
    }
    let src_row_words = src_w / 4;
    let dst_row_words = src_w / 2;
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let Some(req_src) = (src_y_range.end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_words))
    else {
        return;
    };
    let out_rows = (src_y_range.end - src_y_range.start) * 2;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let y_start = src_y_range.start;
    for sy in src_y_range {
        let s_off = sy * src_stride_u32;
        let srow = &src_u32[s_off..s_off + src_row_words];
        let d0_off = (sy - y_start) * 2 * dst_stride_u32;
        let pair = &mut dst_u32[d0_off..d0_off + dst_stride_u32 + dst_row_words];

        for (wx, &w) in srow.iter().enumerate() {
            let lo = expand_u8x2_to_u8x4(w);
            let hi = expand_u8x2_to_u8x4(w >> 16);
            let dx = wx * 2;
            pair[dx] = lo;
            pair[dx + 1] = hi;
            pair[dst_stride_u32 + dx] = lo;
            pair[dst_stride_u32 + dx + 1] = hi;
        }
    }
}

#[inline(always)]
const fn gauss_vcols_u32(t: u32, m: u32, b: u32) -> Col4 {
    const EVEN: u32 = 0x00FF_00FF;
    let ve = (t & EVEN) + ((m & EVEN) << 1) + (b & EVEN);
    let vo = ((t >> 8) & EVEN) + (((m >> 8) & EVEN) << 1) + ((b >> 8) & EVEN);
    (ve & 0xFFFF, vo & 0xFFFF, ve >> 16, vo >> 16)
}

#[inline(always)]
const fn pack_gauss_word(prev_v: u32, v: Col4, next_v: u32) -> u32 {
    let g0 = (prev_v + (v.0 << 1) + v.1 + 8) >> 4;
    let g1 = (v.0 + (v.1 << 1) + v.2 + 8) >> 4;
    let g2 = (v.1 + (v.2 << 1) + v.3 + 8) >> 4;
    let g3 = (v.2 + (v.3 << 1) + next_v + 8) >> 4;
    g0 | (g1 << 8) | (g2 << 16) | (g3 << 24)
}

#[inline(always)]
const fn laplacian_clamp_u8(c4: u32, nbr_sum: u32) -> u32 {
    let d = c4.abs_diff(nbr_sum);
    if d > 255 { 255 } else { d }
}

#[inline(always)]
const fn pack_laplacian_word(top: u32, mid: u32, bot: u32, prev_c: u32, next_c: u32) -> u32 {
    const EVEN: u32 = 0x00FF_00FF;
    let west = (mid << 8) | prev_c;
    let east = (mid >> 8) | (next_c << 24);

    let c4_e = (mid & EVEN) << 2;
    let sum_e = (top & EVEN) + (bot & EVEN) + (west & EVEN) + (east & EVEN);

    let c4_o = ((mid >> 8) & EVEN) << 2;
    let sum_o =
        ((top >> 8) & EVEN) + ((bot >> 8) & EVEN) + ((west >> 8) & EVEN) + ((east >> 8) & EVEN);

    let d0 = laplacian_clamp_u8(c4_e & 0xFFFF, sum_e & 0xFFFF);
    let d1 = laplacian_clamp_u8(c4_o & 0xFFFF, sum_o & 0xFFFF);
    let d2 = laplacian_clamp_u8(c4_e >> 16, sum_e >> 16);
    let d3 = laplacian_clamp_u8(c4_o >> 16, sum_o >> 16);
    d0 | (d1 << 8) | (d2 << 16) | (d3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) separable SWAR 3×3 Gaussian blur
/// (`[1 2 1; 2 4 2; 1 2 1]`, rounded `(sum + 8) >> 4`) over packed `R8` grayscale (`4` pixels per
/// `u32` load & store) with clamped borders and exact N-core band split parity.
///
/// Uses a sliding 4-column SWAR vertical accumulator (`3` aligned `u32` loads -> `1` aligned
/// `u32` store per 4 pixels, zero redundant source loads, zero multiplies, zero divisions, zero
/// floats).
///
/// Writes rows `y_range` into `dst_u32` starting at band-local row `0`. Requires `width_px` a
/// non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns without writing
/// on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_gaussian_3x3_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let y_start = y_range.start;
    for dy in y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        let mut v = gauss_vcols_u32(rt[0], rm[0], rb[0]);
        let mut prev_v = v.0;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let nv = gauss_vcols_u32(rt[wx + 1], rm[wx + 1], rb[wx + 1]);
            drow[wx] = pack_gauss_word(prev_v, v, nv.0);
            prev_v = v.3;
            v = nv;
            wx += 1;
        }
        drow[row_words - 1] = pack_gauss_word(prev_v, v, v.3);
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 4-neighbor 3×3 Laplacian magnitude
/// filter `(|4 * c - (n + s + e + w)|).min(255)` over packed `R8` grayscale (`4` pixels per `u32`
/// load & store) with clamped borders and exact N-core band split parity.
///
/// Slides the center `u32` word across the row (`3` aligned `u32` loads -> `1` aligned `u32` store
/// per 4 pixels, zero redundant source loads, zero multiplies, zero divisions, zero floats) for
/// crisp focus-peaking and texture-energy maps.
///
/// Writes rows `y_range` into `dst_u32` starting at band-local row `0`. Requires `width_px` a
/// non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns without writing
/// on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_laplacian_3x3_abs_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let y_start = y_range.start;
    for dy in y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        let mut mid = rm[0];
        let mut prev_c = mid & 0xFF;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let next_mid = rm[wx + 1];
            drow[wx] = pack_laplacian_word(rt[wx], mid, rb[wx], prev_c, next_mid & 0xFF);
            prev_c = mid >> 24;
            mid = next_mid;
            wx += 1;
        }
        drow[row_words - 1] =
            pack_laplacian_word(rt[row_words - 1], mid, rb[row_words - 1], prev_c, mid >> 24);
    }
}

#[inline(always)]
const fn unsharp_lane(c: u32, g: u32, amt: i32) -> u32 {
    let diff = (c as i32) - (g as i32);
    let val = (c as i32) + ((diff * amt) >> 4);
    if val < 0 {
        0
    } else if val > 255 {
        255
    } else {
        val as u32
    }
}

#[inline(always)]
const fn pack_unsharp_word(mid: u32, prev_v: u32, v: Col4, next_v: u32, amt: i32) -> u32 {
    let g0 = (prev_v + (v.0 << 1) + v.1 + 8) >> 4;
    let g1 = (v.0 + (v.1 << 1) + v.2 + 8) >> 4;
    let g2 = (v.1 + (v.2 << 1) + v.3 + 8) >> 4;
    let g3 = (v.2 + (v.3 << 1) + next_v + 8) >> 4;

    let u0 = unsharp_lane(mid & 0xFF, g0, amt);
    let u1 = unsharp_lane((mid >> 8) & 0xFF, g1, amt);
    let u2 = unsharp_lane((mid >> 16) & 0xFF, g2, amt);
    let u3 = unsharp_lane(mid >> 24, g3, amt);
    u0 | (u1 << 8) | (u2 << 16) | (u3 << 24)
}

#[inline(always)]
const fn box3_vcols_u32(t: u32, m: u32, b: u32) -> Col4 {
    const EVEN: u32 = 0x00FF_00FF;
    let ve = (t & EVEN) + (m & EVEN) + (b & EVEN);
    let vo = ((t >> 8) & EVEN) + ((m >> 8) & EVEN) + ((b >> 8) & EVEN);
    (ve & 0xFFFF, vo & 0xFFFF, ve >> 16, vo >> 16)
}

#[inline(always)]
const fn div9_round_u32(sum: u32) -> u32 {
    // Exact for all sum in 0..=2295: ((sum * 7282 + 32768) >> 16) == (sum + 4) / 9.
    (sum.wrapping_mul(7282).wrapping_add(32768)) >> 16
}

#[inline(always)]
const fn pack_box3_word(prev_v: u32, v: Col4, next_v: u32) -> u32 {
    let b0 = div9_round_u32(prev_v + v.0 + v.1);
    let b1 = div9_round_u32(v.0 + v.1 + v.2);
    let b2 = div9_round_u32(v.1 + v.2 + v.3);
    let b3 = div9_round_u32(v.2 + v.3 + next_v);
    b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass integer 3×3 unsharp mask over
/// packed `R8` grayscale (`4` pixels per `u32` load & store) with clamped borders and exact N-core
/// band split parity.
///
/// Computes the rounded 3×3 Gaussian blur `g = (sum + 8) >> 4` in-register via a sliding 4-column
/// SWAR vertical accumulator (zero intermediate blur buffer, zero redundant source loads) and
/// writes `clamp(c + (((c as i32 - g as i32) * amount_q4 as i32) >> 4), 0, 255)` (`amount_q4 = 0`
/// is identity, `16 = 1.0×`).
///
/// Writes rows `y_range` into `dst_u32` starting at band-local row `0`. Requires `width_px` a
/// non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns without writing
/// on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_unsharp_mask_3x3_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    amount_q4: u8,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let amt = amount_q4 as i32;
    let y_start = y_range.start;
    for dy in y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        let mut mid = rm[0];
        let mut v = gauss_vcols_u32(rt[0], mid, rb[0]);
        let mut prev_v = v.0;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let next_mid = rm[wx + 1];
            let nv = gauss_vcols_u32(rt[wx + 1], next_mid, rb[wx + 1]);
            drow[wx] = pack_unsharp_word(mid, prev_v, v, nv.0, amt);
            prev_v = v.3;
            v = nv;
            mid = next_mid;
            wx += 1;
        }
        drow[row_words - 1] = pack_unsharp_word(mid, prev_v, v, v.3, amt);
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) division-free separable SWAR 3×3 box blur
/// (`(sum + 4) / 9` via exact 16-bit reciprocal `(sum * 7282 + 32768) >> 16`) over packed `R8`
/// grayscale (`4` pixels per `u32` load & store) with clamped borders and exact N-core band split
/// parity.
///
/// Uses a sliding 4-column SWAR vertical accumulator (`3` aligned `u32` loads -> `1` aligned `u32`
/// store per 4 pixels, zero redundant source loads, zero divisions, zero floats).
///
/// Writes rows `y_range` into `dst_u32` starting at band-local row `0`. Requires `width_px` a
/// non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns without writing
/// on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_box_blur_3x3_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let y_start = y_range.start;
    for dy in y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        let mut v = box3_vcols_u32(rt[0], rm[0], rb[0]);
        let mut prev_v = v.0;

        let mut wx = 0usize;
        while wx + 1 < row_words {
            let nv = box3_vcols_u32(rt[wx + 1], rm[wx + 1], rb[wx + 1]);
            drow[wx] = pack_box3_word(prev_v, v, nv.0);
            prev_v = v.3;
            v = nv;
            wx += 1;
        }
        drow[row_words - 1] = pack_box3_word(prev_v, v, v.3);
    }
}

type SortCol3 = (u32, u32, u32);

#[inline(always)]
const fn u8x4_minmax(a: u32, b: u32) -> (u32, u32) {
    let diff = (a ^ b) & u8x4_ge_mask(a, b);
    (a ^ diff, b ^ diff)
}

#[inline(always)]
const fn u8x4_sort3(a: u32, b: u32, c: u32) -> SortCol3 {
    let (a, b) = u8x4_minmax(a, b);
    let (b, c) = u8x4_minmax(b, c);
    let (a, b) = u8x4_minmax(a, b);
    (a, b, c)
}

#[inline(always)]
const fn u8x4_med3(a: u32, b: u32, c: u32) -> u32 {
    let (lo, hi) = u8x4_minmax(a, b);
    u8x4_max(lo, u8x4_min(hi, c))
}

#[inline(always)]
const fn pack_median_word(prev: SortCol3, cur: SortCol3, next: SortCol3) -> u32 {
    let lo_w = (cur.0 << 8) | prev.0;
    let lo_e = (cur.0 >> 8) | (next.0 << 24);
    let mid_w = (cur.1 << 8) | prev.1;
    let mid_e = (cur.1 >> 8) | (next.1 << 24);
    let hi_w = (cur.2 << 8) | prev.2;
    let hi_e = (cur.2 >> 8) | (next.2 << 24);

    let max_of_mins = u8x4_max(u8x4_max(lo_w, cur.0), lo_e);
    let mid_of_mids = u8x4_med3(mid_w, cur.1, mid_e);
    let min_of_maxs = u8x4_min(u8x4_min(hi_w, cur.2), hi_e);
    u8x4_med3(max_of_mins, mid_of_mids, min_of_maxs)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) branchless 4-lane SWAR 3×3 median filter
/// over packed `R8` grayscale (`4` pixels per `u32` load & store) with clamped borders and exact
/// N-core band split parity.
///
/// Sorts each vertical 3-pixel column once in 4-lane SWAR `(min, mid, max)` and slides across
/// columns using the exact 3-sorted-column median network
/// `median3(max(lo), median3(mid), min(hi))` across all 4 byte lanes simultaneously (`3` aligned
/// `u32` loads -> `1` aligned `u32` store per 4 pixels, zero redundant source loads, zero byte
/// unpack/repack, zero multiplies, zero divisions, zero floats).
///
/// Writes rows `y_range` into `dst_u32` starting at band-local row `0`. Requires `width_px` a
/// non-zero multiple of `4`, `height >= 1`, and sufficient slice lengths; returns without writing
/// on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_median_3x3_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let row_words = width_px / 4;
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let y_start = y_range.start;
    for dy in y_range {
        let yt = dy.saturating_sub(1);
        let yb = (dy + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[dy * src_stride_u32..dy * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        let mut cur = u8x4_sort3(rt[0], rm[0], rb[0]);
        let mut prev = (cur.0 & 0xFF, cur.1 & 0xFF, cur.2 & 0xFF);
        for (wx, dst_slot) in drow.iter_mut().enumerate() {
            let (next, ncur) = if wx + 1 < row_words {
                let nc = u8x4_sort3(rt[wx + 1], rm[wx + 1], rb[wx + 1]);
                ((nc.0 & 0xFF, nc.1 & 0xFF, nc.2 & 0xFF), nc)
            } else {
                ((cur.0 >> 24, cur.1 >> 24, cur.2 >> 24), cur)
            };
            *dst_slot = pack_median_word(prev, cur, next);
            prev = (cur.0 >> 24, cur.1 >> 24, cur.2 >> 24);
            cur = ncur;
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) 4-lane SWAR per-pixel absolute difference
/// `|a - b|` over packed `R8` frames (`4` pixels per `u32` load & store) with lock-free N-core
/// `y_range` splits.
///
/// Supports arbitrary `width_px >= 1`: when `width_px % 4 != 0`, unused high tail bytes in
/// `dst_u32` are preserved untouched via a branchless `u32` bitmask (`sb = 0`, `sh = 0`). Reads
/// global rows `y_range` from `a_u32` and `b_u32` (with shared `stride_u32`) and writes band-local
/// rows `0..y_range.len()` into `dst_u32`. Returns without writing on invalid inputs (zero floats,
/// zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_abs_diff_u32_band(
    a_u32: &[u32],
    b_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let full_words = width_px / 4;
    let tail = width_px & 3;
    let row_words = width_px.div_ceil(4);
    if stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let Some(req_src) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if a_u32.len() < req_src || b_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let tail_mask = if tail != 0 {
        (1u32 << (tail * 8)) - 1
    } else {
        0
    };
    let y_start = y_range.start;
    for y in y_range {
        let s_off = y * stride_u32;
        let arow = &a_u32[s_off..s_off + row_words];
        let brow = &b_u32[s_off..s_off + row_words];
        let d_off = (y - y_start) * dst_stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        for ((d, &a), &b) in drow[..full_words]
            .iter_mut()
            .zip(&arow[..full_words])
            .zip(&brow[..full_words])
        {
            *d = u8x4_abs_diff(a, b);
        }
        if tail != 0 {
            let diff = u8x4_abs_diff(arow[full_words], brow[full_words]);
            let cur = drow[full_words];
            drow[full_words] = cur ^ ((cur ^ diff) & tail_mask);
        }
    }
}

#[inline(always)]
const fn u8x4_ge_nibble(a: u32, thresh_splat: u32, inv_mask: u32) -> u32 {
    const LO7: u32 = 0x7F7F_7F7F;
    const HI1: u32 = 0x8080_8080;
    let lo_ge = ((a & LO7) | HI1).wrapping_sub(thresh_splat & LO7);
    let ge7 = (((a & !thresh_splat) | (!(a ^ thresh_splat) & lo_ge)) ^ inv_mask) & HI1;
    ge7.wrapping_mul(0x0020_4081) >> 28
}

#[inline(always)]
const fn u8x4_ema_step(bg: u32, curr: u32, s: u32, round_splat: u32, shift_mask: u32) -> u32 {
    let ge = u8x4_ge_mask(curr, bg);
    let x = (bg ^ curr) & ge;
    let hi_val = bg ^ x;
    let lo_val = curr ^ x;
    let d = hi_val.wrapping_sub(lo_val);
    let hi = (d >> s) & shift_mask;
    let carry = (((d & round_splat).wrapping_add(round_splat)) >> s) & 0x0101_0101;
    let step = hi.wrapping_add(carry);
    bg.wrapping_add(step & ge).wrapping_sub(step & !ge)
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 1-bpp threshold-to-bitplane packer
/// over packed `R8` grayscale (`32` pixels = `8` aligned `u32` loads -> `1` aligned `u32` store)
/// with lock-free N-core `y_range` splits.
///
/// Packs pixel `x` into bit `(x & 31)` of word `x / 32` as `1` when `px >= thresh` (or
/// `px < thresh` when `invert` is `true`). Supports arbitrary `width_px >= 1`; unused high bits
/// past `width_px` in the final word per row are strictly zero-filled regardless of `invert` or
/// dirty padding bytes in `src_u32`.
///
/// Connects [`r8_abs_diff_u32_band`] directly to [`bitplane_erode_3x3_band`],
/// [`bitplane_dilate_3x3_band`], [`bitplane_popcount_band`], and [`bitplane_bbox_band`]. Writes
/// band-local rows `0..y_range.len()` into `dst_bits_u32`; returns without writing on invalid
/// inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_threshold_to_bitplane_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    thresh: u8,
    invert: bool,
    dst_bits_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let src_row_words = width_px.div_ceil(4);
    let dst_row_words = width_px.div_ceil(32);
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let Some(req_src) = (y_range.end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_bits_u32.len() < req_dst {
        return;
    }

    let thresh_splat = (thresh as u32).wrapping_mul(0x0101_0101);
    let inv_mask = if invert { 0x8080_8080u32 } else { 0 };
    let full_dst_words = width_px / 32;
    let rem_px = width_px & 31;
    let rem_src_words = rem_px.div_ceil(4);
    let tail_bit_mask = if rem_px != 0 { (1u32 << rem_px) - 1 } else { 0 };

    let y_start = y_range.start;
    for y in y_range {
        let s_off = y * src_stride_u32;
        let srow = &src_u32[s_off..s_off + src_row_words];
        let d_off = (y - y_start) * dst_stride_u32;
        let drow = &mut dst_bits_u32[d_off..d_off + dst_row_words];

        for (cx, dst_slot) in drow[..full_dst_words].iter_mut().enumerate() {
            let base = cx * 8;
            *dst_slot = u8x4_ge_nibble(srow[base], thresh_splat, inv_mask)
                | (u8x4_ge_nibble(srow[base + 1], thresh_splat, inv_mask) << 4)
                | (u8x4_ge_nibble(srow[base + 2], thresh_splat, inv_mask) << 8)
                | (u8x4_ge_nibble(srow[base + 3], thresh_splat, inv_mask) << 12)
                | (u8x4_ge_nibble(srow[base + 4], thresh_splat, inv_mask) << 16)
                | (u8x4_ge_nibble(srow[base + 5], thresh_splat, inv_mask) << 20)
                | (u8x4_ge_nibble(srow[base + 6], thresh_splat, inv_mask) << 24)
                | (u8x4_ge_nibble(srow[base + 7], thresh_splat, inv_mask) << 28);
        }
        if rem_px != 0 {
            let base = full_dst_words * 8;
            let mut acc = 0u32;
            let mut k = 0usize;
            while k < rem_src_words {
                acc |= u8x4_ge_nibble(srow[base + k], thresh_splat, inv_mask) << (k * 4);
                k += 1;
            }
            drow[full_dst_words] = acc & tail_bit_mask;
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place 4-lane SWAR exponential
/// moving-average (EMA) background model update over packed `R8` frames with lock-free N-core
/// `y_range` splits.
///
/// Updates each pixel `bg` toward `curr` using the exact symmetric unbiased step
/// `ceil(|curr - bg| / 2^s)` with `s = shift.clamp(1, 4)` (`alpha` in `{1/2, 1/4, 1/8, 1/16}`):
/// static regions converge strictly to `curr` without getting stuck 1 LSB short, and already
/// converged quads (`bg == curr`) fast-skip with zero writes to `bg_u32`.
///
/// Operates on band-local rows `0..y_range.len()` of `bg_u32` against global rows `y_range` of
/// `curr_u32` (shared `stride_u32`). Supports arbitrary `width_px >= 1` while preserving unused
/// high tail bytes in partial final words (`sb = 0`, `sh = 0`). Returns without modifying `bg_u32`
/// on invalid inputs (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn r8_blend_ema_u32_band(
    bg_u32: &mut [u32],
    curr_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    shift: u8,
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let full_words = width_px / 4;
    let tail = width_px & 3;
    let row_words = width_px.div_ceil(4);
    if stride_u32 < row_words {
        return;
    }
    let out_rows = y_range.end - y_range.start;
    let Some(req_bg) = (out_rows - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let Some(req_curr) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if bg_u32.len() < req_bg || curr_u32.len() < req_curr {
        return;
    }

    let s = shift.clamp(1, 4) as u32;
    let round_splat = ((1u32 << s) - 1).wrapping_mul(0x0101_0101);
    let shift_mask = (0xFFu32 >> s).wrapping_mul(0x0101_0101);
    let tail_mask = if tail != 0 {
        (1u32 << (tail * 8)) - 1
    } else {
        0
    };

    let y_start = y_range.start;
    for y in y_range {
        let c_off = y * stride_u32;
        let crow = &curr_u32[c_off..c_off + row_words];
        let b_off = (y - y_start) * stride_u32;
        let brow = &mut bg_u32[b_off..b_off + row_words];

        for (bg_slot, &curr) in brow[..full_words].iter_mut().zip(&crow[..full_words]) {
            let bg = *bg_slot;
            if bg != curr {
                *bg_slot = u8x4_ema_step(bg, curr, s, round_splat, shift_mask);
            }
        }
        if tail != 0 {
            let bg = brow[full_words];
            let curr = crow[full_words];
            if ((bg ^ curr) & tail_mask) != 0 {
                let updated = u8x4_ema_step(bg, curr, s, round_splat, shift_mask);
                brow[full_words] = bg ^ ((bg ^ updated) & tail_mask);
            }
        }
    }
}

#[inline(always)]
fn overlay_bitplane_word_rgb565(dst_pairs: &mut [u32], word: u32, hl_pair: u32) {
    let mut m = word;
    for slot in dst_pairs {
        if m == 0 {
            break;
        }
        let pair = m & 3;
        if pair != 0 {
            if pair == 3 {
                *slot = hl_pair;
            } else {
                // pair == 1 -> 0x0000_FFFF; pair == 2 -> 0xFFFF_0000 (runtime shift -> lw+sw, sh=0)
                let mask32 = 0x0000_FFFFu32 << ((pair >> 1) << 4);
                let cur = *slot;
                *slot = cur ^ ((cur ^ hl_pair) & mask32);
            }
        }
        m >>= 2;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bitplane_overlay_rgb565_band_impl<const BIG_ENDIAN: bool>(
    dst_rgb565_u32: &mut [u32],
    dst_stride_u32: usize,
    bits_u32: &[u32],
    bits_stride_u32: usize,
    width_px: usize,
    height: usize,
    highlight_rgb565: u16,
    y_range: Range<usize>,
) {
    if width_px < 2
        || (width_px & 1) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let dst_row_words = width_px / 2;
    let bits_row_words = width_px.div_ceil(32);
    if dst_stride_u32 < dst_row_words || bits_stride_u32 < bits_row_words {
        return;
    }
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    let Some(req_bits) = (y_range.end - 1)
        .checked_mul(bits_stride_u32)
        .and_then(|n| n.checked_add(bits_row_words))
    else {
        return;
    };
    if dst_rgb565_u32.len() < req_dst || bits_u32.len() < req_bits {
        return;
    }

    let hl_px = if BIG_ENDIAN {
        highlight_rgb565.swap_bytes() as u32
    } else {
        highlight_rgb565 as u32
    };
    let hl_pair = hl_px | (hl_px << 16);
    let full_bits_words = width_px / 32;
    let rem_px = width_px & 31;
    let rem_pairs = rem_px / 2;
    let tail_bit_mask = if rem_px != 0 { (1u32 << rem_px) - 1 } else { 0 };
    let y_start = y_range.start;

    for y in y_range {
        let b_off = y * bits_stride_u32;
        let brow = &bits_u32[b_off..b_off + bits_row_words];
        let d_off = (y - y_start) * dst_stride_u32;
        let drow = &mut dst_rgb565_u32[d_off..d_off + dst_row_words];

        let mut wx = 0usize;
        while wx < full_bits_words {
            let w = brow[wx];
            if w != 0 {
                let base_dx = wx * 16;
                if w == 0xFFFF_FFFF {
                    for slot in &mut drow[base_dx..base_dx + 16] {
                        *slot = hl_pair;
                    }
                } else {
                    overlay_bitplane_word_rgb565(&mut drow[base_dx..base_dx + 16], w, hl_pair);
                }
            }
            wx += 1;
        }
        if rem_px != 0 {
            let w = brow[full_bits_words] & tail_bit_mask;
            if w != 0 {
                let base_dx = full_bits_words * 16;
                overlay_bitplane_word_rgb565(&mut drow[base_dx..base_dx + rem_pairs], w, hl_pair);
            }
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place 1-bpp bitplane overlay onto a
/// little-endian `RGB565` viewport band with lock-free N-core `y_range` splits.
///
/// Processes 32 pixels per bitplane `u32` word (fast-skipping `word == 0` with zero destination
/// reads or writes, and filling `word == 0xFFFF_FFFF` with zero destination reads). Pixels whose
/// bitplane bit is `1` are replaced with `highlight_rgb565` (little-endian halfword layout) via
/// aligned `u32` loads/stores only. Unused high bits past `width_px` in partial final bitplane
/// words are masked out.
///
/// Operates on band-local rows `0..y_range.len()` of `dst_rgb565_u32` against global rows `y_range`
/// of `bits_u32`. Requires `width_px` non-zero even, `height >= 1`, and sufficient slice lengths;
/// returns without modifying `dst_rgb565_u32` on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_overlay_rgb565_le_band(
    dst_rgb565_u32: &mut [u32],
    dst_stride_u32: usize,
    bits_u32: &[u32],
    bits_stride_u32: usize,
    width_px: usize,
    height: usize,
    highlight_rgb565: u16,
    y_range: Range<usize>,
) {
    bitplane_overlay_rgb565_band_impl::<false>(
        dst_rgb565_u32,
        dst_stride_u32,
        bits_u32,
        bits_stride_u32,
        width_px,
        height,
        highlight_rgb565,
        y_range,
    );
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place 1-bpp bitplane overlay onto a
/// big-endian `RGB565` viewport band with lock-free N-core `y_range` splits.
///
/// Identical to [`bitplane_overlay_rgb565_le_band`] except `highlight_rgb565` is byte-swapped into
/// big-endian `RGB565` wire order before writing into `dst_rgb565_u32`.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_overlay_rgb565_be_band(
    dst_rgb565_u32: &mut [u32],
    dst_stride_u32: usize,
    bits_u32: &[u32],
    bits_stride_u32: usize,
    width_px: usize,
    height: usize,
    highlight_rgb565: u16,
    y_range: Range<usize>,
) {
    bitplane_overlay_rgb565_band_impl::<true>(
        dst_rgb565_u32,
        dst_stride_u32,
        bits_u32,
        bits_stride_u32,
        width_px,
        height,
        highlight_rgb565,
        y_range,
    );
}

#[inline(always)]
const fn bitplane_word_cnt_and_pos_sum(w: u32) -> (u32, u32) {
    let c2_hi = (w >> 1) & 0x5555_5555;
    let c2 = (w & 0x5555_5555).wrapping_add(c2_hi);
    let c4_hi = (c2 >> 2) & 0x3333_3333;
    let c4 = (c2 & 0x3333_3333).wrapping_add(c4_hi);
    let s4 = (c2_hi & 0x3333_3333)
        .wrapping_add((c2_hi >> 2) & 0x3333_3333)
        .wrapping_add(c4_hi << 1);
    let c8_hi = (c4 >> 4) & 0x0F0F_0F0F;
    let c8 = (c4 & 0x0F0F_0F0F).wrapping_add(c8_hi);
    let s8 = (s4 & 0x0F0F_0F0F)
        .wrapping_add((s4 >> 4) & 0x0F0F_0F0F)
        .wrapping_add(c8_hi << 2);
    let cnt = c8.wrapping_mul(0x0101_0101) >> 24;
    let sum_s8 = s8.wrapping_mul(0x0101_0101) >> 24;
    let wc8 = c8.wrapping_mul(0x0001_0203) >> 24;
    (cnt, sum_s8.wrapping_add(wc8 << 3))
}

/// First-order spatial moments `(area, sum_x, sum_y)` accumulated over a 1-bpp bitplane by
/// [`bitplane_centroid_band`].
///
/// All fields are `u32` (strictly `sb = 0`, `sh = 0` even on RV32 `sret`), associative across
/// arbitrary N-core band splits via [`Self::merge`] / [`Self::merged`], with pure-32-bit
/// overflow-safe subpixel Q4 centroid getters [`Self::centroid_x_x16`] and
/// [`Self::centroid_y_x16`] (zero `__udivdi3`, zero `__muldi3`, zero floats).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitplaneMoments {
    /// Total number of active (`1`) pixels.
    pub area: u32,
    /// Sum of `x` pixel coordinates of all active pixels.
    pub sum_x: u32,
    /// Sum of `y` pixel coordinates of all active pixels.
    pub sum_y: u32,
}

impl BitplaneMoments {
    /// Empty zero-area moments accumulator.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            area: 0,
            sum_x: 0,
            sum_y: 0,
        }
    }

    /// Associatively merges another band's moments into `self` in place.
    #[inline(always)]
    pub const fn merge(&mut self, other: Self) {
        self.area = self.area.saturating_add(other.area);
        self.sum_x = self.sum_x.saturating_add(other.sum_x);
        self.sum_y = self.sum_y.saturating_add(other.sum_y);
    }

    /// Returns the associative merge of `self` and `other`.
    #[inline(always)]
    pub const fn merged(mut self, other: Self) -> Self {
        self.merge(other);
        self
    }

    /// Rounded Q4 (`×16`) horizontal centroid `(sum_x * 16 + area / 2) / area` in pure 32-bit
    /// integer math (`0` when `area == 0`).
    #[inline(always)]
    pub const fn centroid_x_x16(&self) -> u32 {
        mul_div_round_u32_pure32(self.sum_x, 16, self.area)
    }

    /// Rounded Q4 (`×16`) vertical centroid `(sum_y * 16 + area / 2) / area` in pure 32-bit
    /// integer math (`0` when `area == 0`).
    #[inline(always)]
    pub const fn centroid_y_x16(&self) -> u32 {
        mul_div_round_u32_pure32(self.sum_y, 16, self.area)
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 1-bpp bitplane first-order moments
/// (`area`, `sum_x`, `sum_y`) over rows `y_range` for subpixel blob centroid tracking.
///
/// Fast-skips `word == 0` bitplane words and computes each non-zero word's popcount and local
/// bit-position sum in O(1) pure 32-bit SWAR (zero `__popcountsi2`, zero `__ctzsi2`, zero
/// `__udivdi3`, zero floats). Supports arbitrary `width_px >= 1` while ignoring any dirty tail
/// bits past `width_px`. Associative across arbitrary N-core band splits via
/// [`BitplaneMoments::merge`]; returns [`BitplaneMoments::empty`] on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_centroid_band(
    bits_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) -> BitplaneMoments {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return BitplaneMoments::empty();
    }
    let full_words = width_px / 32;
    let rem_px = width_px & 31;
    let row_words = width_px.div_ceil(32);
    if stride_u32 < row_words {
        return BitplaneMoments::empty();
    }
    let Some(req_bits) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return BitplaneMoments::empty();
    };
    if bits_u32.len() < req_bits {
        return BitplaneMoments::empty();
    }

    let tail_mask = if rem_px != 0 { (1u32 << rem_px) - 1 } else { 0 };
    let mut area = 0u32;
    let mut sum_x = 0u32;
    let mut sum_y = 0u32;

    for y in y_range {
        let off = y * stride_u32;
        let brow = &bits_u32[off..off + row_words];
        let mut row_area = 0u32;
        let mut row_sum_x = 0u32;

        let mut wx = 0usize;
        while wx < full_words {
            let w = brow[wx];
            if w != 0 {
                let (cnt, pos_sum) = bitplane_word_cnt_and_pos_sum(w);
                let x_base = (wx as u32).wrapping_shl(5);
                row_area = row_area.wrapping_add(cnt);
                row_sum_x = row_sum_x.wrapping_add(cnt.wrapping_mul(x_base).wrapping_add(pos_sum));
            }
            wx += 1;
        }
        if rem_px != 0 {
            let w = brow[full_words] & tail_mask;
            if w != 0 {
                let (cnt, pos_sum) = bitplane_word_cnt_and_pos_sum(w);
                let x_base = (full_words as u32).wrapping_shl(5);
                row_area = row_area.wrapping_add(cnt);
                row_sum_x = row_sum_x.wrapping_add(cnt.wrapping_mul(x_base).wrapping_add(pos_sum));
            }
        }
        if row_area != 0 {
            area = area.saturating_add(row_area);
            sum_x = sum_x.saturating_add(row_sum_x);
            sum_y = sum_y.saturating_add(row_area.saturating_mul(y as u32));
        }
    }

    BitplaneMoments { area, sum_x, sum_y }
}

/// Inclusive 8-bit `YUV` threshold box for direct packed-`UYVY` color-blob segmentation via
/// [`uyvy_color_range_to_bitplane_band`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct YuvRange {
    pub y_lo: u8,
    pub y_hi: u8,
    pub u_lo: u8,
    pub u_hi: u8,
    pub v_lo: u8,
    pub v_hi: u8,
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) direct `UYVY -> 1-bpp bitplane` color
/// range segmenter (`32` pixels = `16` `UYVY` pair loads -> `1` aligned `u32` bitplane store)
/// with lock-free N-core `y_range` splits.
///
/// Thresholds packed `UYVY` (`[U, Y0, V, Y1]` per `u32`) directly with zero RGB conversion:
/// sets pixel bit `1` when `U in u_lo..=u_hi && V in v_lo..=v_hi && Y in y_lo..=y_hi`. Shared
/// `(U, V)` chroma bounds are checked once per pixel pair to fast-skip non-matching pairs.
/// Unused high bits past `width_px` in partial final bitplane words are strictly zero-filled.
///
/// Pairs directly with [`bitplane_erode_3x3_band`], [`bitplane_dilate_3x3_band`],
/// [`bitplane_centroid_band`], [`bitplane_bbox_band`], and [`bitplane_overlay_rgb565_le_band`].
/// Writes band-local rows `0..y_range.len()` into `dst_bits_u32`; requires `width_px` non-zero
/// even, `height >= 1`, and sufficient slice lengths. Returns without writing on invalid inputs
/// (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_color_range_to_bitplane_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    range: YuvRange,
    dst_bits_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px < 2
        || (width_px & 1) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let src_row_pairs = width_px / 2;
    let dst_row_words = width_px.div_ceil(32);
    if src_stride_u32 < src_row_pairs || dst_stride_u32 < dst_row_words {
        return;
    }
    let Some(req_src) = (y_range.end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if uyvy_u32.len() < req_src || dst_bits_u32.len() < req_dst {
        return;
    }

    let y_start = y_range.start;
    if range.y_lo > range.y_hi || range.u_lo > range.u_hi || range.v_lo > range.v_hi {
        for dy in 0..out_rows {
            let d_off = dy * dst_stride_u32;
            for slot in &mut dst_bits_u32[d_off..d_off + dst_row_words] {
                *slot = 0;
            }
        }
        return;
    }

    let y_lo = range.y_lo as u32;
    let y_span = (range.y_hi - range.y_lo) as u32;
    let u_lo = range.u_lo as u32;
    let u_span = (range.u_hi - range.u_lo) as u32;
    let v_lo = range.v_lo as u32;
    let v_span = (range.v_hi - range.v_lo) as u32;

    let full_dst_words = width_px / 32;
    let rem_pairs = (width_px & 31) / 2;

    for y in y_range {
        let s_off = y * src_stride_u32;
        let srow = &uyvy_u32[s_off..s_off + src_row_pairs];
        let d_off = (y - y_start) * dst_stride_u32;
        let drow = &mut dst_bits_u32[d_off..d_off + dst_row_words];

        for (cx, dst_slot) in drow[..full_dst_words].iter_mut().enumerate() {
            let base = cx * 16;
            let mut acc = 0u32;
            for (k, &w) in srow[base..base + 16].iter().enumerate() {
                let u = w & 0xFF;
                if u.wrapping_sub(u_lo) <= u_span {
                    let v = (w >> 16) & 0xFF;
                    if v.wrapping_sub(v_lo) <= v_span {
                        let y0 = (w >> 8) & 0xFF;
                        let y1 = w >> 24;
                        let pair_bits = ((y0.wrapping_sub(y_lo) <= y_span) as u32)
                            | (((y1.wrapping_sub(y_lo) <= y_span) as u32) << 1);
                        acc |= pair_bits << (k * 2);
                    }
                }
            }
            *dst_slot = acc;
        }
        if rem_pairs != 0 {
            let base = full_dst_words * 16;
            let mut acc = 0u32;
            for (k, &w) in srow[base..base + rem_pairs].iter().enumerate() {
                let u = w & 0xFF;
                if u.wrapping_sub(u_lo) <= u_span {
                    let v = (w >> 16) & 0xFF;
                    if v.wrapping_sub(v_lo) <= v_span {
                        let y0 = (w >> 8) & 0xFF;
                        let y1 = w >> 24;
                        let pair_bits = ((y0.wrapping_sub(y_lo) <= y_span) as u32)
                            | (((y1.wrapping_sub(y_lo) <= y_span) as u32) << 1);
                        acc |= pair_bits << (k * 2);
                    }
                }
            }
            drow[full_dst_words] = acc;
        }
    }
}

/// Bitwise mask-combining operation for [`bitplane_combine_band`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitplaneOp {
    /// `a & b` (intersection).
    And,
    /// `a | b` (union).
    Or,
    /// `a ^ b` (symmetric difference).
    Xor,
    /// `a & !b` (set difference).
    AndNot,
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bitplane_combine_rows<F>(
    a_u32: &[u32],
    b_u32: &[u32],
    stride_u32: usize,
    full_words: usize,
    row_words: usize,
    tail_mask: u32,
    dst_u32: &mut [u32],
    y_range: Range<usize>,
    combine: F,
) where
    F: Fn(u32, u32) -> u32,
{
    let y_start = y_range.start;
    for y in y_range {
        let s_off = y * stride_u32;
        let arow = &a_u32[s_off..s_off + row_words];
        let brow = &b_u32[s_off..s_off + row_words];
        let d_off = (y - y_start) * stride_u32;
        let drow = &mut dst_u32[d_off..d_off + row_words];

        for ((d, &a), &b) in drow[..full_words]
            .iter_mut()
            .zip(&arow[..full_words])
            .zip(&brow[..full_words])
        {
            *d = combine(a, b);
        }
        if tail_mask != 0 {
            drow[full_words] = combine(arow[full_words], brow[full_words]) & tail_mask;
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) 32-px/word bitwise 1-bpp bitplane combiner
/// (`And`, `Or`, `Xor`, `AndNot`) with strictly zero tail garbage past `width_px` and lock-free
/// N-core `y_range` splits.
///
/// Reads global rows `y_range` from `a_u32` and `b_u32` and writes band-local rows
/// `0..y_range.len()` into `dst_u32` (all using shared `stride_u32`). Supports arbitrary
/// `width_px >= 1`; unused high bits past `width_px` in partial final words are masked to `0`
/// even if `a_u32` or `b_u32` contain dirty tail bits. Returns without writing on invalid inputs
/// (zero floats, zero division, zero `core::fmt`, `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn bitplane_combine_band(
    a_u32: &[u32],
    b_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    op: BitplaneOp,
    dst_u32: &mut [u32],
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let full_words = width_px / 32;
    let rem_px = width_px & 31;
    let row_words = width_px.div_ceil(32);
    if stride_u32 < row_words {
        return;
    }
    let Some(req_src) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let out_rows = y_range.end - y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if a_u32.len() < req_src || b_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let tail_mask = if rem_px != 0 { (1u32 << rem_px) - 1 } else { 0 };
    match op {
        BitplaneOp::And => bitplane_combine_rows(
            a_u32,
            b_u32,
            stride_u32,
            full_words,
            row_words,
            tail_mask,
            dst_u32,
            y_range,
            |a, b| a & b,
        ),
        BitplaneOp::Or => bitplane_combine_rows(
            a_u32,
            b_u32,
            stride_u32,
            full_words,
            row_words,
            tail_mask,
            dst_u32,
            y_range,
            |a, b| a | b,
        ),
        BitplaneOp::Xor => bitplane_combine_rows(
            a_u32,
            b_u32,
            stride_u32,
            full_words,
            row_words,
            tail_mask,
            dst_u32,
            y_range,
            |a, b| a ^ b,
        ),
        BitplaneOp::AndNot => bitplane_combine_rows(
            a_u32,
            b_u32,
            stride_u32,
            full_words,
            row_words,
            tail_mask,
            dst_u32,
            y_range,
            |a, b| a & !b,
        ),
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass quarter-scale
/// `UYVY -> 1-bpp bitplane` color-range segmenter with lock-free N-core `dst_y_range` splits.
///
/// Directly segments a full-FOV `src_w × src_h` packed `UYVY` frame into a
/// `(src_w / 4) × (src_h / 4)` 1-bpp color bitplane reading only 1 in 4 source rows
/// (`y_src = 4 * y_dst + 2`) and every 2nd `UYVY` pair (`8×` lower source read traffic, zero
/// intermediate image). Each sampled pair `[U, Y0, V, Y1]` is tested against `range` using its
/// shared `(U, V)` and rounded pair luma `((Y0 + Y1 + 1) >> 1)`; unused high bits past
/// `src_w / 4` in partial final bitplane words are strictly zero-filled.
///
/// Writes band-local rows `0..dst_y_range.len()` into `dst_bits_u32`; requires `src_w >= 4` a
/// multiple of `4`, `src_h >= 4`, `dst_y_range.end <= src_h / 4`, and sufficient slice lengths.
/// Returns without writing on invalid inputs (zero floats, zero division, zero `core::fmt`,
/// `sb = 0`, `sh = 0`).
#[allow(clippy::too_many_arguments)]
pub fn uyvy_quarter_color_range_to_bitplane_band(
    uyvy_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    range: YuvRange,
    dst_bits_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w < 4 || (src_w & 3) != 0 || src_h < 4 || dst_y_range.is_empty() {
        return;
    }
    let dst_w = src_w / 4;
    let dst_h = src_h / 4;
    if dst_y_range.end > dst_h {
        return;
    }
    let src_row_pairs = src_w / 2;
    let dst_row_words = dst_w.div_ceil(32);
    if src_stride_u32 < src_row_pairs || dst_stride_u32 < dst_row_words {
        return;
    }
    let last_src_row = (dst_y_range.end - 1) * 4 + 2;
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(src_row_pairs))
    else {
        return;
    };
    let out_rows = dst_y_range.end - dst_y_range.start;
    let Some(req_dst) = (out_rows - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if uyvy_u32.len() < req_src || dst_bits_u32.len() < req_dst {
        return;
    }

    let y_start = dst_y_range.start;
    if range.y_lo > range.y_hi || range.u_lo > range.u_hi || range.v_lo > range.v_hi {
        for dy in 0..out_rows {
            let d_off = dy * dst_stride_u32;
            for slot in &mut dst_bits_u32[d_off..d_off + dst_row_words] {
                *slot = 0;
            }
        }
        return;
    }

    let y_lo = range.y_lo as u32;
    let y_span = (range.y_hi - range.y_lo) as u32;
    let u_lo = range.u_lo as u32;
    let u_span = (range.u_hi - range.u_lo) as u32;
    let v_lo = range.v_lo as u32;
    let v_span = (range.v_hi - range.v_lo) as u32;

    let full_dst_words = dst_w / 32;
    let rem_px = dst_w & 31;

    for dy in dst_y_range {
        let s_off = (dy * 4 + 2) * src_stride_u32;
        let srow = &uyvy_u32[s_off..s_off + src_row_pairs];
        let d_off = (dy - y_start) * dst_stride_u32;
        let drow = &mut dst_bits_u32[d_off..d_off + dst_row_words];

        for (cx, dst_slot) in drow[..full_dst_words].iter_mut().enumerate() {
            let base = cx * 64;
            let mut acc = 0u32;
            let mut k = 0usize;
            while k < 32 {
                let w = srow[base + k * 2];
                let u = w & 0xFF;
                if u.wrapping_sub(u_lo) <= u_span {
                    let v = (w >> 16) & 0xFF;
                    if v.wrapping_sub(v_lo) <= v_span {
                        let y = uyvy_pair_mean_y(w);
                        if y.wrapping_sub(y_lo) <= y_span {
                            acc |= 1u32 << k;
                        }
                    }
                }
                k += 1;
            }
            *dst_slot = acc;
        }
        if rem_px != 0 {
            let base = full_dst_words * 64;
            let mut acc = 0u32;
            let mut k = 0usize;
            while k < rem_px {
                let w = srow[base + k * 2];
                let u = w & 0xFF;
                if u.wrapping_sub(u_lo) <= u_span {
                    let v = (w >> 16) & 0xFF;
                    if v.wrapping_sub(v_lo) <= v_span {
                        let y = uyvy_pair_mean_y(w);
                        if y.wrapping_sub(y_lo) <= y_span {
                            acc |= 1u32 << k;
                        }
                    }
                }
                k += 1;
            }
            drow[full_dst_words] = acc;
        }
    }
}

/// Horizontal run-complexity & occupancy summary accumulated over a 1-bpp bitplane by
/// [`bitplane_run_stats_band`].
///
/// All fields are `u32` (strictly `sb = 0`, `sh = 0` even on RV32 `sret`), associative across
/// arbitrary N-core band splits via [`Self::merge`] / [`Self::merged`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitplaneRunStats {
    /// Total number of active (`1`) pixels.
    pub active_pixels: u32,
    /// Total number of contiguous horizontal `1`-runs (`0 -> 1` transitions including row starts).
    pub horizontal_runs: u32,
    /// Number of rows containing at least one active (`1`) pixel.
    pub active_rows: u32,
}

impl BitplaneRunStats {
    /// Empty zero-count run stats accumulator.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            active_pixels: 0,
            horizontal_runs: 0,
            active_rows: 0,
        }
    }

    /// Associatively merges another band's run stats into `self` in place.
    #[inline(always)]
    pub const fn merge(&mut self, other: Self) {
        self.active_pixels = self.active_pixels.saturating_add(other.active_pixels);
        self.horizontal_runs = self.horizontal_runs.saturating_add(other.horizontal_runs);
        self.active_rows = self.active_rows.saturating_add(other.active_rows);
    }

    /// Returns the associative merge of `self` and `other`.
    #[inline(always)]
    pub const fn merged(mut self, other: Self) -> Self {
        self.merge(other);
        self
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 1-bpp bitplane occupancy and
/// horizontal run-complexity counter over rows `y_range`.
///
/// Counts exact active pixels, horizontal `0 -> 1` run starts stitched seamlessly across 32-bit
/// word boundaries (`w & !((w << 1) | prev_msb)`), and active rows in a single flat pass with
/// 31-word SWAR byte-lane popcount batching (zero `__popcountsi2`, zero `__ctzsi2`, zero
/// multiplies, zero floats). Supports arbitrary `width_px >= 1` while ignoring any dirty tail bits
/// past `width_px`. Associative across arbitrary N-core band splits via
/// [`BitplaneRunStats::merge`]; returns [`BitplaneRunStats::empty`] on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_run_stats_band(
    bits_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) -> BitplaneRunStats {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return BitplaneRunStats::empty();
    }
    let full_words = width_px / 32;
    let rem_px = width_px & 31;
    let row_words = width_px.div_ceil(32);
    if stride_u32 < row_words {
        return BitplaneRunStats::empty();
    }
    let Some(req_bits) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return BitplaneRunStats::empty();
    };
    if bits_u32.len() < req_bits {
        return BitplaneRunStats::empty();
    }

    let tail_mask = if rem_px != 0 { (1u32 << rem_px) - 1 } else { 0 };
    let mut active_pixels = 0u32;
    let mut horizontal_runs = 0u32;
    let mut active_rows = 0u32;
    let mut acc_px = 0u32;
    let mut acc_runs = 0u32;
    let mut batch = 0u32;

    for y in y_range {
        let off = y * stride_u32;
        let brow = &bits_u32[off..off + row_words];
        let mut prev_msb = 0u32;
        let mut row_nz = 0u32;

        for &w in &brow[..full_words] {
            if w != 0 {
                row_nz |= w;
                let starts = w & !((w << 1) | prev_msb);
                prev_msb = w >> 31;
                acc_px = acc_px.wrapping_add(popcount_bytes_u32(w));
                acc_runs = acc_runs.wrapping_add(popcount_bytes_u32(starts));
                batch += 1;
                if batch == 31 {
                    active_pixels = active_pixels.saturating_add(sum_u8x4_lanes(acc_px));
                    horizontal_runs = horizontal_runs.saturating_add(sum_u8x4_lanes(acc_runs));
                    acc_px = 0;
                    acc_runs = 0;
                    batch = 0;
                }
            } else {
                prev_msb = 0;
            }
        }
        if rem_px != 0 {
            let w = brow[full_words] & tail_mask;
            if w != 0 {
                row_nz |= w;
                let starts = w & !((w << 1) | prev_msb);
                acc_px = acc_px.wrapping_add(popcount_bytes_u32(w));
                acc_runs = acc_runs.wrapping_add(popcount_bytes_u32(starts));
                batch += 1;
                if batch == 31 {
                    active_pixels = active_pixels.saturating_add(sum_u8x4_lanes(acc_px));
                    horizontal_runs = horizontal_runs.saturating_add(sum_u8x4_lanes(acc_runs));
                    acc_px = 0;
                    acc_runs = 0;
                    batch = 0;
                }
            }
        }
        if row_nz != 0 {
            active_rows = active_rows.saturating_add(1);
        }
    }
    if batch != 0 {
        active_pixels = active_pixels.saturating_add(sum_u8x4_lanes(acc_px));
        horizontal_runs = horizontal_runs.saturating_add(sum_u8x4_lanes(acc_runs));
    }

    BitplaneRunStats {
        active_pixels,
        horizontal_runs,
        active_rows,
    }
}

/// 8x6 (48-cell) spatial tile occupancy counts accumulated over a 1-bpp bitplane by
/// [`bitplane_tile_grid_8x6_band`].
///
/// Cells are stored in row-major order (`row * 8 + col` for `row in 0..6`, `col in 0..8`).
/// All fields are `u32` (strictly `sb = 0`, `sh = 0` on RV32 `sret`), associative across arbitrary
/// N-core band splits via [`Self::merge`] / [`Self::merged`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitplaneTileGrid8x6 {
    /// Active (`1`) pixel count in each of the 48 spatial tiles (`row * 8 + col`).
    pub counts: [u32; 48],
}

impl BitplaneTileGrid8x6 {
    /// Empty all-zero 8x6 occupancy grid.
    #[inline]
    pub const fn empty() -> Self {
        Self { counts: [0u32; 48] }
    }

    /// Associatively merges another band's tile counts into `self` in place.
    #[inline]
    pub const fn merge(&mut self, other: &Self) {
        let mut i = 0usize;
        while i < 48 {
            self.counts[i] = self.counts[i].saturating_add(other.counts[i]);
            i += 1;
        }
    }

    /// Returns the associative merge of `self` and `other`.
    #[inline]
    pub const fn merged(mut self, other: &Self) -> Self {
        self.merge(other);
        self
    }

    /// Returns a 48-bit row-major (`row * 8 + col`) trigger bitmask where bit `i` is `1` iff
    /// `self.counts[i] >= thresh` (bits `48..64` are always `0`).
    ///
    /// Built from two 32-bit half-masks so 32-bit targets emit zero 64-bit shift helpers.
    #[inline]
    pub const fn active_mask(&self, thresh: u32) -> u64 {
        let mut lo = 0u32;
        let mut i = 0usize;
        while i < 32 {
            if self.counts[i] >= thresh {
                lo |= 1u32 << i;
            }
            i += 1;
        }
        let mut hi = 0u32;
        while i < 48 {
            if self.counts[i] >= thresh {
                hi |= 1u32 << (i - 32);
            }
            i += 1;
        }
        (lo as u64) | ((hi as u64) << 32)
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 8x6 spatial tile occupancy counter
/// over a 1-bpp LSB-first bitplane for rows `y_range`.
///
/// Maps each pixel `(x, y)` to tile `col = (x * 8) / width_px`, `row = (y * 6) / height`
/// (row-major cell index `row * 8 + col`), using batched SWAR byte-lane popcounts (zero
/// `__popcountsi2`, zero floats, zero `core::fmt`), fast-skipping all-zero words, and masking
/// trailing dirty bits past `width_px`. Associative across arbitrary N-core band splits via
/// [`BitplaneTileGrid8x6::merge`]; returns [`BitplaneTileGrid8x6::empty`] on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_tile_grid_8x6_band(
    bits_u32: &[u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) -> BitplaneTileGrid8x6 {
    if width_px == 0
        || height == 0
        || width_px > (usize::MAX - 7) / 8
        || height > (usize::MAX - 5) / 6
        || y_range.is_empty()
        || y_range.end > height
    {
        return BitplaneTileGrid8x6::empty();
    }
    let row_words = width_px.div_ceil(32);
    if stride_u32 < row_words {
        return BitplaneTileGrid8x6::empty();
    }
    let Some(req_bits) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return BitplaneTileGrid8x6::empty();
    };
    if bits_u32.len() < req_bits {
        return BitplaneTileGrid8x6::empty();
    }
    let bits = &bits_u32[..req_bits];

    // Precompute exact horizontal tile spans [x0, x1) for col in 0..8:
    // floor(8*x / width_px) == c  <=>  ceil(c*width_px / 8) <= x < ceil((c+1)*width_px / 8).
    // Empty columns retain `col_first_mask[c] == 0`.
    let mut col_w0 = [0usize; 8];
    let mut col_w1 = [0usize; 8];
    let mut col_first_mask = [0u32; 8];
    let mut col_last_mask = [0u32; 8];
    for c in 0..8 {
        let x0 = (c * width_px + 7) >> 3;
        let x1 = if c == 7 {
            width_px
        } else {
            ((c + 1) * width_px + 7) >> 3
        };
        if x0 < x1 {
            let w0 = x0 >> 5;
            let w1 = (x1 - 1) >> 5;
            let lo_mask = !0u32 << (x0 & 31);
            let hi_bits = ((x1 - 1) & 31) + 1;
            let hi_mask = if hi_bits == 32 {
                !0u32
            } else {
                (1u32 << hi_bits) - 1
            };
            col_w0[c] = w0;
            col_w1[c] = w1;
            if w0 == w1 {
                col_first_mask[c] = lo_mask & hi_mask;
            } else {
                col_first_mask[c] = lo_mask;
                col_last_mask[c] = hi_mask;
            }
        }
    }

    let mut counts = [0u32; 48];
    for tile_row in 0..6 {
        let ty0 = (tile_row * height).div_ceil(6);
        let ty1 = if tile_row == 5 {
            height
        } else {
            ((tile_row + 1) * height).div_ceil(6)
        };
        let ry_start = if ty0 > y_range.start {
            ty0
        } else {
            y_range.start
        };
        let ry_end = if ty1 < y_range.end { ty1 } else { y_range.end };
        if ry_start >= ry_end {
            continue;
        }
        let row_base = tile_row * 8;

        for c in 0..8 {
            let first_mask = col_first_mask[c];
            if first_mask == 0 {
                continue;
            }
            let w0 = col_w0[c];
            let w1 = col_w1[c];
            let last_mask = col_last_mask[c];
            let mut total = 0u32;
            let mut acc = 0u32;
            let mut batch = 0u32;

            if w0 == w1 {
                let mut idx = ry_start * stride_u32 + w0;
                for _ in ry_start..ry_end {
                    let w = bits[idx] & first_mask;
                    if w != 0 {
                        acc = acc.wrapping_add(popcount_bytes_u32(w));
                        batch += 1;
                        if batch == 31 {
                            total = total.saturating_add(sum_u8x4_lanes(acc));
                            acc = 0;
                            batch = 0;
                        }
                    }
                    idx += stride_u32;
                }
            } else if w0 + 1 == w1 {
                // Common 2-word tile width fast path (e.g. 320x240 -> 40 px per column).
                let mut off = ry_start * stride_u32 + w0;
                for _ in ry_start..ry_end {
                    let wf = bits[off] & first_mask;
                    let wl = bits[off + 1] & last_mask;
                    if wf != 0 {
                        acc = acc.wrapping_add(popcount_bytes_u32(wf));
                        batch += 1;
                    }
                    if wl != 0 {
                        acc = acc.wrapping_add(popcount_bytes_u32(wl));
                        batch += 1;
                    }
                    if batch >= 30 {
                        total = total.saturating_add(sum_u8x4_lanes(acc));
                        acc = 0;
                        batch = 0;
                    }
                    off += stride_u32;
                }
            } else {
                let mut off = ry_start * stride_u32;
                for _ in ry_start..ry_end {
                    let wf = bits[off + w0] & first_mask;
                    if wf != 0 {
                        acc = acc.wrapping_add(popcount_bytes_u32(wf));
                        batch += 1;
                        if batch == 31 {
                            total = total.saturating_add(sum_u8x4_lanes(acc));
                            acc = 0;
                            batch = 0;
                        }
                    }
                    for &w in &bits[off + w0 + 1..off + w1] {
                        if w != 0 {
                            acc = acc.wrapping_add(popcount_bytes_u32(w));
                            batch += 1;
                            if batch == 31 {
                                total = total.saturating_add(sum_u8x4_lanes(acc));
                                acc = 0;
                                batch = 0;
                            }
                        }
                    }
                    let wl = bits[off + w1] & last_mask;
                    if wl != 0 {
                        acc = acc.wrapping_add(popcount_bytes_u32(wl));
                        batch += 1;
                        if batch == 31 {
                            total = total.saturating_add(sum_u8x4_lanes(acc));
                            acc = 0;
                            batch = 0;
                        }
                    }
                    off += stride_u32;
                }
            }

            if batch != 0 {
                total = total.saturating_add(sum_u8x4_lanes(acc));
            }
            counts[row_base + c] = total;
        }
    }

    BitplaneTileGrid8x6 { counts }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR horizontal mirror of an 8-bit
/// packed R8 frame over rows `y_range`.
///
/// Reverses word order across each row and byte-swaps every `u32` word via `u32::swap_bytes()`,
/// performing 1 aligned 32-bit load and 1 aligned 32-bit store per 4 pixels (`width_px` must be
/// a positive multiple of 4). Lock-free across disjoint `y_range` N-core splits; returns silently
/// without touching `dst_u32` on invalid inputs (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn r8_flip_h_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let words = width_px >> 2;
    if src_stride_u32 < words || dst_stride_u32 < words {
        return;
    }
    let Some(req_src) = (y_range.end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    let Some(req_dst) = (y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    for y in y_range {
        let soff = y * src_stride_u32;
        let doff = y * dst_stride_u32;
        let srow = &src_u32[soff..soff + words];
        let drow = &mut dst_u32[doff..doff + words];
        for (d, &s) in drow.iter_mut().zip(srow.iter().rev()) {
            *d = s.swap_bytes();
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place SWAR horizontal mirror of an
/// 8-bit packed R8 frame over rows `y_range`.
///
/// Swaps symmetric word pairs from both row ends with `u32::swap_bytes()` (and byte-swaps the
/// center word when `width_px / 4` is odd). `width_px` must be a positive multiple of 4.
/// Lock-free across disjoint `y_range` N-core splits; returns silently without touching `img_u32`
/// on invalid inputs (zero `core::fmt`, zero floats).
pub fn r8_flip_h_in_place_band(
    img_u32: &mut [u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let words = width_px >> 2;
    if stride_u32 < words {
        return;
    }
    let Some(req) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    if img_u32.len() < req {
        return;
    }

    let half = words >> 1;
    let odd = (words & 1) != 0;
    for y in y_range {
        let off = y * stride_u32;
        let row = &mut img_u32[off..off + words];
        for i in 0..half {
            let j = words - 1 - i;
            let a = row[i].swap_bytes();
            let b = row[j].swap_bytes();
            row[i] = b;
            row[j] = a;
        }
        if odd {
            row[half] = row[half].swap_bytes();
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR horizontal mirror of a packed
/// `RGB565` frame (identical for little-endian and big-endian `RGB565`) over rows `y_range`.
///
/// Reverses word order across each row and swaps each 16-bit pixel pair via `u32::rotate_right(16)`
/// (1 aligned 32-bit load and 1 aligned 32-bit store per 2 pixels; `width_px` must be a positive
/// even integer). Lock-free across disjoint `y_range` N-core splits; returns silently without
/// touching `dst_u32` on invalid inputs (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_flip_h_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 1) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let words = width_px >> 1;
    if src_stride_u32 < words || dst_stride_u32 < words {
        return;
    }
    let Some(req_src) = (y_range.end - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    let Some(req_dst) = (y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    for y in y_range {
        let soff = y * src_stride_u32;
        let doff = y * dst_stride_u32;
        let srow = &src_u32[soff..soff + words];
        let drow = &mut dst_u32[doff..doff + words];
        for (d, &s) in drow.iter_mut().zip(srow.iter().rev()) {
            *d = s.rotate_right(16);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) in-place SWAR horizontal mirror of a
/// packed `RGB565` frame (identical for little-endian and big-endian `RGB565`) over rows
/// `y_range`.
///
/// Swaps symmetric word pairs from both row ends with `u32::rotate_right(16)` (and rotates the
/// center word when `width_px / 2` is odd). `width_px` must be a positive even integer.
/// Lock-free across disjoint `y_range` N-core splits; returns silently without touching `img_u32`
/// on invalid inputs (zero `core::fmt`, zero floats).
pub fn rgb565_flip_h_in_place_band(
    img_u32: &mut [u32],
    stride_u32: usize,
    width_px: usize,
    height: usize,
    y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 1) != 0
        || height == 0
        || y_range.is_empty()
        || y_range.end > height
    {
        return;
    }
    let words = width_px >> 1;
    if stride_u32 < words {
        return;
    }
    let Some(req) = (y_range.end - 1)
        .checked_mul(stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    if img_u32.len() < req {
        return;
    }

    let half = words >> 1;
    let odd = (words & 1) != 0;
    for y in y_range {
        let off = y * stride_u32;
        let row = &mut img_u32[off..off + words];
        for i in 0..half {
            let j = words - 1 - i;
            let a = row[i].rotate_right(16);
            let b = row[j].rotate_right(16);
            row[i] = b;
            row[j] = a;
        }
        if odd {
            row[half] = row[half].rotate_right(16);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 180-degree rotation of a packed R8
/// frame over destination rows `dst_y_range`.
///
/// Reads source row `src_y = height - 1 - dst_y` and writes words in reverse order with
/// `u32::swap_bytes()` (`width_px` must be a positive multiple of 4). Lock-free across disjoint
/// `dst_y_range` N-core splits; returns silently without touching `dst_u32` on invalid inputs
/// (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn r8_rotate_180_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 3) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let words = width_px >> 2;
    if src_stride_u32 < words || dst_stride_u32 < words {
        return;
    }
    let src_y_max = height - 1 - dst_y_range.start;
    let Some(req_src) = src_y_max
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    let Some(req_dst) = (dst_y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    for dst_y in dst_y_range {
        let src_y = height - 1 - dst_y;
        let soff = src_y * src_stride_u32;
        let doff = dst_y * dst_stride_u32;
        let srow = &src_u32[soff..soff + words];
        let drow = &mut dst_u32[doff..doff + words];
        for (d, &s) in drow.iter_mut().zip(srow.iter().rev()) {
            *d = s.swap_bytes();
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) SWAR 180-degree rotation of a packed
/// `RGB565` frame (identical for little-endian and big-endian `RGB565`) over destination rows
/// `dst_y_range`.
///
/// Reads source row `src_y = height - 1 - dst_y` and writes words in reverse order with
/// `u32::rotate_right(16)` (`width_px` must be a positive even integer). Lock-free across
/// disjoint `dst_y_range` N-core splits; returns silently without touching `dst_u32` on invalid
/// inputs (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_rotate_180_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if width_px == 0
        || (width_px & 1) != 0
        || height == 0
        || dst_y_range.is_empty()
        || dst_y_range.end > height
    {
        return;
    }
    let words = width_px >> 1;
    if src_stride_u32 < words || dst_stride_u32 < words {
        return;
    }
    let src_y_max = height - 1 - dst_y_range.start;
    let Some(req_src) = src_y_max
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    let Some(req_dst) = (dst_y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    for dst_y in dst_y_range {
        let src_y = height - 1 - dst_y;
        let soff = src_y * src_stride_u32;
        let doff = dst_y * dst_stride_u32;
        let srow = &src_u32[soff..soff + words];
        let drow = &mut dst_u32[doff..doff + words];
        for (d, &s) in drow.iter_mut().zip(srow.iter().rev()) {
            *d = s.rotate_right(16);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) cache-tiled 90-degree clockwise rotation
/// of a packed R8 frame (`src_w x src_h` -> `dst_w x dst_h` with `dst_w = src_h`, `dst_h = src_w`)
/// over destination rows `dst_y_range`.
///
/// Requires `src_w`, `src_h`, `dst_y_range.start`, and `dst_y_range.end` to be multiples of 4.
/// Transposes `4x4` byte tiles directly in registers (4 aligned `u32` loads -> 2-stage SWAR byte
/// transpose -> 4 aligned `u32` stores, zero byte/halfword stores) inside `32x32` cache-friendly
/// super-tiles. Lock-free across disjoint multiple-of-4 `dst_y_range` N-core splits; returns
/// silently without touching `dst_u32` on invalid inputs (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn r8_rotate_90_cw_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w == 0
        || src_h == 0
        || (src_w & 3) != 0
        || (src_h & 3) != 0
        || dst_y_range.is_empty()
        || (dst_y_range.start & 3) != 0
        || (dst_y_range.end & 3) != 0
        || dst_y_range.end > src_w
    {
        return;
    }
    let src_row_words = src_w >> 2;
    let dst_row_words = src_h >> 2;
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let sx_words_end = dst_y_range.end >> 2;
    let Some(req_src) = (src_h - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(sx_words_end))
    else {
        return;
    };
    let Some(req_dst) = (dst_y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }
    let src = &src_u32[..req_src];
    let dst = &mut dst_u32[..req_dst];

    // 32x32-pixel cache super-tiles (8 destination u32 words x 32 destination rows).
    let mut blk_y = dst_y_range.start;
    while blk_y < dst_y_range.end {
        let blk_y_end = (blk_y + 32).min(dst_y_range.end);
        let mut blk_xw = 0usize;
        while blk_xw < dst_row_words {
            let blk_xw_end = (blk_xw + 8).min(dst_row_words);
            let mut dy0 = blk_y;
            while dy0 < blk_y_end {
                let sx_w = dy0 >> 2;
                let d0 = dy0 * dst_stride_u32;
                let d1 = d0 + dst_stride_u32;
                let d2 = d1 + dst_stride_u32;
                let d3 = d2 + dst_stride_u32;

                let mut sy0 = src_h - 4 - (blk_xw << 2);
                for dx_w in blk_xw..blk_xw_end {
                    let s0 = sy0 * src_stride_u32 + sx_w;
                    let r0 = src[s0];
                    let r1 = src[s0 + src_stride_u32];
                    let r2 = src[s0 + 2 * src_stride_u32];
                    let r3 = src[s0 + 3 * src_stride_u32];

                    let t0 = (r3 & 0x00FF_00FF) | ((r2 & 0x00FF_00FF) << 8);
                    let t1 = ((r3 >> 8) & 0x00FF_00FF) | (r2 & 0xFF00_FF00);
                    let t2 = (r1 & 0x00FF_00FF) | ((r0 & 0x00FF_00FF) << 8);
                    let t3 = ((r1 >> 8) & 0x00FF_00FF) | (r0 & 0xFF00_FF00);

                    dst[d0 + dx_w] = (t0 & 0x0000_FFFF) | (t2 << 16);
                    dst[d1 + dx_w] = (t1 & 0x0000_FFFF) | (t3 << 16);
                    dst[d2 + dx_w] = (t0 >> 16) | (t2 & 0xFFFF_0000);
                    dst[d3 + dx_w] = (t1 >> 16) | (t3 & 0xFFFF_0000);

                    sy0 = sy0.wrapping_sub(4);
                }
                dy0 += 4;
            }
            blk_xw = blk_xw_end;
        }
        blk_y = blk_y_end;
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) cache-tiled 90-degree clockwise rotation
/// of a packed `RGB565` frame (identical for little-endian and big-endian `RGB565`;
/// `src_w x src_h` -> `dst_w x dst_h` with `dst_w = src_h`, `dst_h = src_w`) over destination
/// rows `dst_y_range`.
///
/// Requires `src_w`, `src_h`, `dst_y_range.start`, and `dst_y_range.end` to be even. Transposes
/// `2x2` `RGB565` pixel tiles directly in registers (2 aligned `u32` loads -> 2 aligned `u32`
/// stores, zero byte/halfword stores) inside `32x32` cache-friendly super-tiles. Lock-free across
/// disjoint even-aligned `dst_y_range` N-core splits; returns silently without touching `dst_u32`
/// on invalid inputs (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_rotate_90_cw_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w == 0
        || src_h == 0
        || (src_w & 1) != 0
        || (src_h & 1) != 0
        || dst_y_range.is_empty()
        || (dst_y_range.start & 1) != 0
        || (dst_y_range.end & 1) != 0
        || dst_y_range.end > src_w
    {
        return;
    }
    let src_row_words = src_w >> 1;
    let dst_row_words = src_h >> 1;
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let sx_words_end = dst_y_range.end >> 1;
    let Some(req_src) = (src_h - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(sx_words_end))
    else {
        return;
    };
    let Some(req_dst) = (dst_y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }
    let src = &src_u32[..req_src];
    let dst = &mut dst_u32[..req_dst];

    // 32x32-pixel cache super-tiles (16 destination u32 words x 32 destination rows).
    let mut blk_y = dst_y_range.start;
    while blk_y < dst_y_range.end {
        let blk_y_end = (blk_y + 32).min(dst_y_range.end);
        let mut blk_xw = 0usize;
        while blk_xw < dst_row_words {
            let blk_xw_end = (blk_xw + 16).min(dst_row_words);
            let mut dy0 = blk_y;
            while dy0 < blk_y_end {
                let sx_w = dy0 >> 1;
                let d0 = dy0 * dst_stride_u32;
                let d1 = d0 + dst_stride_u32;

                let mut sy0 = src_h - 2 - (blk_xw << 1);
                for dx_w in blk_xw..blk_xw_end {
                    let s0 = sy0 * src_stride_u32 + sx_w;
                    let r0 = src[s0];
                    let r1 = src[s0 + src_stride_u32];

                    dst[d0 + dx_w] = (r1 & 0x0000_FFFF) | (r0 << 16);
                    dst[d1 + dx_w] = (r1 >> 16) | (r0 & 0xFFFF_0000);

                    sy0 = sy0.wrapping_sub(2);
                }
                dy0 += 2;
            }
            blk_xw = blk_xw_end;
        }
        blk_y = blk_y_end;
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) cache-tiled 90-degree counter-clockwise
/// rotation of a packed R8 frame (`src_w x src_h` -> `dst_w x dst_h` with `dst_w = src_h`,
/// `dst_h = src_w`) over destination rows `dst_y_range`.
///
/// Requires `src_w`, `src_h`, `dst_y_range.start`, and `dst_y_range.end` to be multiples of 4.
/// Transposes `4x4` byte tiles directly in registers (4 aligned `u32` loads -> 2-stage SWAR byte
/// transpose -> 4 aligned `u32` stores, zero byte/halfword stores) inside `32x32` cache-friendly
/// super-tiles. Lock-free across disjoint multiple-of-4 `dst_y_range` N-core splits; returns
/// silently without touching `dst_u32` on invalid inputs (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn r8_rotate_90_ccw_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w == 0
        || src_h == 0
        || (src_w & 3) != 0
        || (src_h & 3) != 0
        || dst_y_range.is_empty()
        || (dst_y_range.start & 3) != 0
        || (dst_y_range.end & 3) != 0
        || dst_y_range.end > src_w
    {
        return;
    }
    let src_row_words = src_w >> 2;
    let dst_row_words = src_h >> 2;
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let sx_words_end = (src_w - dst_y_range.start) >> 2;
    let Some(req_src) = (src_h - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(sx_words_end))
    else {
        return;
    };
    let Some(req_dst) = (dst_y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }
    let src = &src_u32[..req_src];
    let dst = &mut dst_u32[..req_dst];

    // 32x32-pixel cache super-tiles (8 destination u32 words x 32 destination rows).
    let mut blk_y = dst_y_range.start;
    while blk_y < dst_y_range.end {
        let blk_y_end = (blk_y + 32).min(dst_y_range.end);
        let mut blk_xw = 0usize;
        while blk_xw < dst_row_words {
            let blk_xw_end = (blk_xw + 8).min(dst_row_words);
            let mut dy0 = blk_y;
            while dy0 < blk_y_end {
                let sx_w = (src_w - 4 - dy0) >> 2;
                let d0 = dy0 * dst_stride_u32;
                let d1 = d0 + dst_stride_u32;
                let d2 = d1 + dst_stride_u32;
                let d3 = d2 + dst_stride_u32;

                let mut sy0 = blk_xw << 2;
                for dx_w in blk_xw..blk_xw_end {
                    let s0 = sy0 * src_stride_u32 + sx_w;
                    let r0 = src[s0];
                    let r1 = src[s0 + src_stride_u32];
                    let r2 = src[s0 + 2 * src_stride_u32];
                    let r3 = src[s0 + 3 * src_stride_u32];

                    let t0 = (r0 & 0x00FF_00FF) | ((r1 & 0x00FF_00FF) << 8);
                    let t1 = ((r0 >> 8) & 0x00FF_00FF) | (r1 & 0xFF00_FF00);
                    let t2 = (r2 & 0x00FF_00FF) | ((r3 & 0x00FF_00FF) << 8);
                    let t3 = ((r2 >> 8) & 0x00FF_00FF) | (r3 & 0xFF00_FF00);

                    dst[d0 + dx_w] = (t1 >> 16) | (t3 & 0xFFFF_0000);
                    dst[d1 + dx_w] = (t0 >> 16) | (t2 & 0xFFFF_0000);
                    dst[d2 + dx_w] = (t1 & 0x0000_FFFF) | (t3 << 16);
                    dst[d3 + dx_w] = (t0 & 0x0000_FFFF) | (t2 << 16);

                    sy0 += 4;
                }
                dy0 += 4;
            }
            blk_xw = blk_xw_end;
        }
        blk_y = blk_y_end;
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) cache-tiled 90-degree counter-clockwise
/// rotation of a packed `RGB565` frame (identical for little-endian and big-endian `RGB565`;
/// `src_w x src_h` -> `dst_w x dst_h` with `dst_w = src_h`, `dst_h = src_w`) over destination
/// rows `dst_y_range`.
///
/// Requires `src_w`, `src_h`, `dst_y_range.start`, and `dst_y_range.end` to be even. Transposes
/// `2x2` `RGB565` pixel tiles directly in registers (2 aligned `u32` loads -> 2 aligned `u32`
/// stores, zero byte/halfword stores) inside `32x32` cache-friendly super-tiles. Lock-free across
/// disjoint even-aligned `dst_y_range` N-core splits; returns silently without touching `dst_u32`
/// on invalid inputs (zero `core::fmt`, zero floats).
#[allow(clippy::too_many_arguments)]
pub fn rgb565_rotate_90_ccw_u32_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    src_w: usize,
    src_h: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    dst_y_range: Range<usize>,
) {
    if src_w == 0
        || src_h == 0
        || (src_w & 1) != 0
        || (src_h & 1) != 0
        || dst_y_range.is_empty()
        || (dst_y_range.start & 1) != 0
        || (dst_y_range.end & 1) != 0
        || dst_y_range.end > src_w
    {
        return;
    }
    let src_row_words = src_w >> 1;
    let dst_row_words = src_h >> 1;
    if src_stride_u32 < src_row_words || dst_stride_u32 < dst_row_words {
        return;
    }
    let sx_words_end = (src_w - dst_y_range.start) >> 1;
    let Some(req_src) = (src_h - 1)
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(sx_words_end))
    else {
        return;
    };
    let Some(req_dst) = (dst_y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(dst_row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }
    let src = &src_u32[..req_src];
    let dst = &mut dst_u32[..req_dst];

    // 32x32-pixel cache super-tiles (16 destination u32 words x 32 destination rows).
    let mut blk_y = dst_y_range.start;
    while blk_y < dst_y_range.end {
        let blk_y_end = (blk_y + 32).min(dst_y_range.end);
        let mut blk_xw = 0usize;
        while blk_xw < dst_row_words {
            let blk_xw_end = (blk_xw + 16).min(dst_row_words);
            let mut dy0 = blk_y;
            while dy0 < blk_y_end {
                let sx_w = (src_w - 2 - dy0) >> 1;
                let d0 = dy0 * dst_stride_u32;
                let d1 = d0 + dst_stride_u32;

                let mut sy0 = blk_xw << 1;
                for dx_w in blk_xw..blk_xw_end {
                    let s0 = sy0 * src_stride_u32 + sx_w;
                    let r0 = src[s0];
                    let r1 = src[s0 + src_stride_u32];

                    dst[d0 + dx_w] = (r0 >> 16) | (r1 & 0xFFFF_0000);
                    dst[d1 + dx_w] = (r0 & 0x0000_FFFF) | (r1 << 16);

                    sy0 += 2;
                }
                dy0 += 2;
            }
            blk_xw = blk_xw_end;
        }
        blk_y = blk_y_end;
    }
}

/// Structuring element shape for 3x3 binary bitplane morphology kernels
/// ([`bitplane_morph_3x3_band`], [`bitplane_open_3x3_band`], [`bitplane_close_3x3_band`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MorphKernel {
    /// 8-connected 3x3 square neighborhood (all 9 pixels).
    Box3x3,
    /// 4-connected 3x3 plus/cross neighborhood (center + N/S/E/W, 5 pixels).
    Cross3x3,
}

#[inline(always)]
const fn bitplane_horiz_mid<const DILATE: bool>(prev: u32, cur: u32, next: u32) -> u32 {
    let left = (cur << 1) | (prev >> 31);
    let right = (cur >> 1) | (next << 31);
    if DILATE {
        left | cur | right
    } else {
        left & cur & right
    }
}

#[inline(always)]
const fn bitplane_horiz_last<const DILATE: bool>(
    prev: u32,
    cur: u32,
    tail_mask: u32,
    last_bit_mask: u32,
) -> u32 {
    let v = cur & tail_mask;
    let left = (v << 1) | (prev >> 31);
    let right = (v >> 1) | (v & last_bit_mask);
    let res = if DILATE {
        left | v | right
    } else {
        left & v & right
    };
    res & tail_mask
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bitplane_morph_3x3_full_impl<const DILATE: bool, const CROSS: bool>(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let row_words = width_px.div_ceil(32);
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = y_range.end.min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let Some(req_dst) = (y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);
    let last_bit_mask = 1u32 << last_bit;

    for y in y_range {
        let yt = y.saturating_sub(1);
        let yb = (y + 1).min(max_y);
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[y * src_stride_u32..y * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let drow = &mut dst_u32[y * dst_stride_u32..y * dst_stride_u32 + row_words];

        if CROSS {
            let mut m_cur = rm[0];
            let mut m_prev = (m_cur & 1) << 31;
            let mut wx = 0usize;
            while wx + 1 < row_words {
                let m_next = rm[wx + 1];
                let h = bitplane_horiz_mid::<DILATE>(m_prev, m_cur, m_next);
                drow[wx] = if DILATE {
                    rt[wx] | h | rb[wx]
                } else {
                    rt[wx] & h & rb[wx]
                };
                m_prev = m_cur;
                m_cur = m_next;
                wx += 1;
            }
            let h = bitplane_horiz_last::<DILATE>(m_prev, m_cur, tail_mask, last_bit_mask);
            let out = if DILATE {
                rt[row_words - 1] | h | rb[row_words - 1]
            } else {
                rt[row_words - 1] & h & rb[row_words - 1]
            };
            drow[row_words - 1] = out & tail_mask;
        } else {
            let mut v_cur = if DILATE {
                rt[0] | rm[0] | rb[0]
            } else {
                rt[0] & rm[0] & rb[0]
            };
            let mut v_prev = (v_cur & 1) << 31;
            let mut wx = 0usize;
            while wx + 1 < row_words {
                let v_next = if DILATE {
                    rt[wx + 1] | rm[wx + 1] | rb[wx + 1]
                } else {
                    rt[wx + 1] & rm[wx + 1] & rb[wx + 1]
                };
                drow[wx] = bitplane_horiz_mid::<DILATE>(v_prev, v_cur, v_next);
                v_prev = v_cur;
                v_cur = v_next;
                wx += 1;
            }
            drow[row_words - 1] =
                bitplane_horiz_last::<DILATE>(v_prev, v_cur, tail_mask, last_bit_mask);
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) 32-pixels-per-word 1-bpp LSB-first
/// bitplane 3x3 morphological erosion or dilation with selectable [`MorphKernel::Box3x3`]
/// (8-connected) or [`MorphKernel::Cross3x3`] (4-connected) structuring element.
///
/// Writes rows `y_range` into full-frame `dst_u32` at `y * dst_stride_u32` with clamped borders,
/// dirty-tail immunity, and zero-masked unused upper tail bits. Lock-free across disjoint
/// `y_range` N-core splits; returns silently without touching `dst_u32` on invalid inputs
/// (zero floats, zero heap, zero `core::fmt`).
#[allow(clippy::too_many_arguments)]
pub fn bitplane_morph_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    kernel: MorphKernel,
    dilate: bool,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    match (kernel, dilate) {
        (MorphKernel::Box3x3, false) => bitplane_morph_3x3_full_impl::<false, false>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Box3x3, true) => bitplane_morph_3x3_full_impl::<true, false>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Cross3x3, false) => bitplane_morph_3x3_full_impl::<false, true>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Cross3x3, true) => bitplane_morph_3x3_full_impl::<true, true>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
    }
}

#[inline(always)]
const fn bp_combine3<const DILATE: bool>(a: u32, b: u32, c: u32) -> u32 {
    if DILATE { a | b | c } else { a & b & c }
}

#[inline(always)]
const fn bp_combine2<const DILATE: bool>(a: u32, b: u32) -> u32 {
    if DILATE { a | b } else { a & b }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bitplane_compound_3x3_impl<const S1_DILATE: bool, const S2_DILATE: bool, const CROSS: bool>(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return;
    }
    let row_words = width_px.div_ceil(32);
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return;
    }
    let max_y = height - 1;
    let last_src_row = (y_range.end + 1).min(max_y);
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    let Some(req_dst) = (y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return;
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return;
    }

    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);
    let last_bit_mask = 1u32 << last_bit;

    for y in y_range {
        let yt = y.saturating_sub(1);
        let yb = (y + 1).min(max_y);
        let rt0_off = yt.saturating_sub(1) * src_stride_u32;
        let rt1_off = yt * src_stride_u32;
        let rt2_off = (yt + 1).min(max_y) * src_stride_u32;
        let rm1_off = y * src_stride_u32;
        let rb0_off = yb.saturating_sub(1) * src_stride_u32;
        let rb1_off = yb * src_stride_u32;
        let rb2_off = (yb + 1).min(max_y) * src_stride_u32;
        let rt0 = &src_u32[rt0_off..rt0_off + row_words];
        let rt1 = &src_u32[rt1_off..rt1_off + row_words];
        let rt2 = &src_u32[rt2_off..rt2_off + row_words];
        let rm1 = &src_u32[rm1_off..rm1_off + row_words];
        let rb0 = &src_u32[rb0_off..rb0_off + row_words];
        let rb1 = &src_u32[rb1_off..rb1_off + row_words];
        let rb2 = &src_u32[rb2_off..rb2_off + row_words];
        let drow = &mut dst_u32[y * dst_stride_u32..y * dst_stride_u32 + row_words];

        if !CROSS {
            let v0t = bp_combine3::<S1_DILATE>(rt0[0], rt1[0], rt2[0]);
            let v0m = bp_combine3::<S1_DILATE>(rt1[0], rm1[0], rb1[0]);
            let v0b = bp_combine3::<S1_DILATE>(rb0[0], rb1[0], rb2[0]);

            if row_words == 1 {
                let et = bitplane_horiz_last::<S1_DILATE>(
                    (v0t & 1) << 31,
                    v0t,
                    tail_mask,
                    last_bit_mask,
                );
                let em = bitplane_horiz_last::<S1_DILATE>(
                    (v0m & 1) << 31,
                    v0m,
                    tail_mask,
                    last_bit_mask,
                );
                let eb = bitplane_horiz_last::<S1_DILATE>(
                    (v0b & 1) << 31,
                    v0b,
                    tail_mask,
                    last_bit_mask,
                );
                let vd0 = bp_combine3::<S2_DILATE>(et, em, eb);
                drow[0] = bitplane_horiz_last::<S2_DILATE>(
                    (vd0 & 1) << 31,
                    vd0,
                    tail_mask,
                    last_bit_mask,
                );
                continue;
            }

            let mut vp_t = v0t;
            let mut vp_m = v0m;
            let mut vp_b = v0b;
            let mut vc_t = bp_combine3::<S1_DILATE>(rt0[1], rt1[1], rt2[1]);
            let mut vc_m = bp_combine3::<S1_DILATE>(rt1[1], rm1[1], rb1[1]);
            let mut vc_b = bp_combine3::<S1_DILATE>(rb0[1], rb1[1], rb2[1]);

            let et0 = bitplane_horiz_mid::<S1_DILATE>((v0t & 1) << 31, v0t, vc_t);
            let em0 = bitplane_horiz_mid::<S1_DILATE>((v0m & 1) << 31, v0m, vc_m);
            let eb0 = bitplane_horiz_mid::<S1_DILATE>((v0b & 1) << 31, v0b, vc_b);
            let mut vd_cur = bp_combine3::<S2_DILATE>(et0, em0, eb0);
            let mut vd_prev = (vd_cur & 1) << 31;

            let mut wx = 0usize;
            while wx + 2 < row_words {
                let k = wx + 2;
                let vn_t = bp_combine3::<S1_DILATE>(rt0[k], rt1[k], rt2[k]);
                let vn_m = bp_combine3::<S1_DILATE>(rt1[k], rm1[k], rb1[k]);
                let vn_b = bp_combine3::<S1_DILATE>(rb0[k], rb1[k], rb2[k]);
                let et = bitplane_horiz_mid::<S1_DILATE>(vp_t, vc_t, vn_t);
                let em = bitplane_horiz_mid::<S1_DILATE>(vp_m, vc_m, vn_m);
                let eb = bitplane_horiz_mid::<S1_DILATE>(vp_b, vc_b, vn_b);
                let vd_next = bp_combine3::<S2_DILATE>(et, em, eb);
                drow[wx] = bitplane_horiz_mid::<S2_DILATE>(vd_prev, vd_cur, vd_next);
                vp_t = vc_t;
                vp_m = vc_m;
                vp_b = vc_b;
                vc_t = vn_t;
                vc_m = vn_m;
                vc_b = vn_b;
                vd_prev = vd_cur;
                vd_cur = vd_next;
                wx += 1;
            }

            let et_last = bitplane_horiz_last::<S1_DILATE>(vp_t, vc_t, tail_mask, last_bit_mask);
            let em_last = bitplane_horiz_last::<S1_DILATE>(vp_m, vc_m, tail_mask, last_bit_mask);
            let eb_last = bitplane_horiz_last::<S1_DILATE>(vp_b, vc_b, tail_mask, last_bit_mask);
            let vd_last = bp_combine3::<S2_DILATE>(et_last, em_last, eb_last);
            drow[row_words - 2] = bitplane_horiz_mid::<S2_DILATE>(vd_prev, vd_cur, vd_last);
            drow[row_words - 1] =
                bitplane_horiz_last::<S2_DILATE>(vd_cur, vd_last, tail_mask, last_bit_mask);
        } else {
            let m0t = rt1[0];
            let m0m = rm1[0];
            let m0b = rb1[0];

            if row_words == 1 {
                let ht = bitplane_horiz_last::<S1_DILATE>(
                    (m0t & 1) << 31,
                    m0t,
                    tail_mask,
                    last_bit_mask,
                );
                let hm = bitplane_horiz_last::<S1_DILATE>(
                    (m0m & 1) << 31,
                    m0m,
                    tail_mask,
                    last_bit_mask,
                );
                let hb = bitplane_horiz_last::<S1_DILATE>(
                    (m0b & 1) << 31,
                    m0b,
                    tail_mask,
                    last_bit_mask,
                );
                let et = bp_combine3::<S1_DILATE>(rt0[0], ht, rt2[0]) & tail_mask;
                let em = bp_combine3::<S1_DILATE>(rt1[0], hm, rb1[0]) & tail_mask;
                let eb = bp_combine3::<S1_DILATE>(rb0[0], hb, rb2[0]) & tail_mask;
                let etb = bp_combine2::<S2_DILATE>(et, eb);
                let hm2 =
                    bitplane_horiz_last::<S2_DILATE>((em & 1) << 31, em, tail_mask, last_bit_mask);
                drow[0] = bp_combine2::<S2_DILATE>(etb, hm2) & tail_mask;
                continue;
            }

            let mut mp_t = m0t;
            let mut mp_m = m0m;
            let mut mp_b = m0b;
            let mut mc_t = rt1[1];
            let mut mc_m = rm1[1];
            let mut mc_b = rb1[1];

            let ht0 = bitplane_horiz_mid::<S1_DILATE>((m0t & 1) << 31, m0t, mc_t);
            let hm0 = bitplane_horiz_mid::<S1_DILATE>((m0m & 1) << 31, m0m, mc_m);
            let hb0 = bitplane_horiz_mid::<S1_DILATE>((m0b & 1) << 31, m0b, mc_b);
            let et0 = bp_combine3::<S1_DILATE>(rt0[0], ht0, rt2[0]);
            let mut em_cur = bp_combine3::<S1_DILATE>(rt1[0], hm0, rb1[0]);
            let eb0 = bp_combine3::<S1_DILATE>(rb0[0], hb0, rb2[0]);
            let mut etb_cur = bp_combine2::<S2_DILATE>(et0, eb0);
            let mut em_prev = (em_cur & 1) << 31;

            let mut wx = 0usize;
            while wx + 2 < row_words {
                let k = wx + 1;
                let mn_t = rt1[k + 1];
                let mn_m = rm1[k + 1];
                let mn_b = rb1[k + 1];
                let ht = bitplane_horiz_mid::<S1_DILATE>(mp_t, mc_t, mn_t);
                let hm = bitplane_horiz_mid::<S1_DILATE>(mp_m, mc_m, mn_m);
                let hb = bitplane_horiz_mid::<S1_DILATE>(mp_b, mc_b, mn_b);
                let et = bp_combine3::<S1_DILATE>(rt0[k], ht, rt2[k]);
                let em_next = bp_combine3::<S1_DILATE>(rt1[k], hm, rb1[k]);
                let eb = bp_combine3::<S1_DILATE>(rb0[k], hb, rb2[k]);
                let etb_next = bp_combine2::<S2_DILATE>(et, eb);
                let hm2 = bitplane_horiz_mid::<S2_DILATE>(em_prev, em_cur, em_next);
                drow[wx] = bp_combine2::<S2_DILATE>(etb_cur, hm2);
                mp_t = mc_t;
                mp_m = mc_m;
                mp_b = mc_b;
                mc_t = mn_t;
                mc_m = mn_m;
                mc_b = mn_b;
                em_prev = em_cur;
                em_cur = em_next;
                etb_cur = etb_next;
                wx += 1;
            }

            let last = row_words - 1;
            let ht_last = bitplane_horiz_last::<S1_DILATE>(mp_t, mc_t, tail_mask, last_bit_mask);
            let hm_last = bitplane_horiz_last::<S1_DILATE>(mp_m, mc_m, tail_mask, last_bit_mask);
            let hb_last = bitplane_horiz_last::<S1_DILATE>(mp_b, mc_b, tail_mask, last_bit_mask);
            let et_last = bp_combine3::<S1_DILATE>(rt0[last], ht_last, rt2[last]) & tail_mask;
            let em_last = bp_combine3::<S1_DILATE>(rt1[last], hm_last, rb1[last]) & tail_mask;
            let eb_last = bp_combine3::<S1_DILATE>(rb0[last], hb_last, rb2[last]) & tail_mask;
            let etb_last = bp_combine2::<S2_DILATE>(et_last, eb_last);

            let hm2_prev = bitplane_horiz_mid::<S2_DILATE>(em_prev, em_cur, em_last);
            drow[last - 1] = bp_combine2::<S2_DILATE>(etb_cur, hm2_prev);
            let hm2_last =
                bitplane_horiz_last::<S2_DILATE>(em_cur, em_last, tail_mask, last_bit_mask);
            drow[last] = bp_combine2::<S2_DILATE>(etb_last, hm2_last) & tail_mask;
        }
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass zero-scratch 3x3
/// morphological **opening** (`dilate(erode(src))`) on a 1-bpp LSB-first bitplane.
///
/// Removes isolated speckles and thin noise bridges in a single fused pass with O(1) register
/// state (zero intermediate frame buffer, zero heap, zero floats, zero `core::fmt`). Bit-exact
/// with two-pass [`bitplane_morph_3x3_band`] erosion followed by dilation for both
/// [`MorphKernel::Box3x3`] and [`MorphKernel::Cross3x3`]. Lock-free across disjoint `y_range`
/// N-core splits; returns silently without touching `dst_u32` on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_open_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    kernel: MorphKernel,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    match kernel {
        MorphKernel::Box3x3 => bitplane_compound_3x3_impl::<false, true, false>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        MorphKernel::Cross3x3 => bitplane_compound_3x3_impl::<false, true, true>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass zero-scratch 3x3
/// morphological **closing** (`erode(dilate(src))`) on a 1-bpp LSB-first bitplane.
///
/// Fills small pinholes and narrow cracks in a single fused pass with O(1) register state
/// (zero intermediate frame buffer, zero heap, zero floats, zero `core::fmt`). Bit-exact with
/// two-pass [`bitplane_morph_3x3_band`] dilation followed by erosion for both
/// [`MorphKernel::Box3x3`] and [`MorphKernel::Cross3x3`]. Lock-free across disjoint `y_range`
/// N-core splits; returns silently without touching `dst_u32` on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_close_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    kernel: MorphKernel,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) {
    match kernel {
        MorphKernel::Box3x3 => bitplane_compound_3x3_impl::<true, false, false>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        MorphKernel::Cross3x3 => bitplane_compound_3x3_impl::<true, false, true>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
    }
}

/// Morphological boundary extraction mode for [`bitplane_boundary_3x3_band`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundaryMode {
    /// Internal 1-px contour (`src & !erode(src)`).
    Inner,
    /// External 1-px halo (`dilate(src) & !src`).
    Outer,
    /// Symmetric morphological gradient (`dilate(src) ^ erode(src)`, equal to `Inner | Outer`).
    Gradient,
}

/// Lightweight summary returned by [`bitplane_boundary_3x3_band`].
///
/// All fields are `u32` (strictly `sb = 0`, `sh = 0` on RV32 `sret`), associative across arbitrary
/// N-core band splits via [`Self::merge`] / [`Self::merged`]. When `boundary_pixels == 0`,
/// `first_x` and `first_y` are `u32::MAX` and `last_x` and `last_y` are `0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitplaneBoundarySummary {
    /// Number of active (`1`) pixels in the extracted boundary bitplane.
    pub boundary_pixels: u32,
    /// Number of active (`1`) pixels in the input source bitplane across `y_range`.
    pub source_pixels: u32,
    /// Leftmost active boundary X coordinate (`u32::MAX` when `boundary_pixels == 0`).
    pub first_x: u32,
    /// Rightmost active boundary X coordinate (`0` when `boundary_pixels == 0`).
    pub last_x: u32,
    /// Topmost active boundary Y coordinate (`u32::MAX` when `boundary_pixels == 0`).
    pub first_y: u32,
    /// Bottommost active boundary Y coordinate (`0` when `boundary_pixels == 0`).
    pub last_y: u32,
}

impl BitplaneBoundarySummary {
    /// Empty zero-count boundary summary.
    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            boundary_pixels: 0,
            source_pixels: 0,
            first_x: u32::MAX,
            last_x: 0,
            first_y: u32::MAX,
            last_y: 0,
        }
    }

    /// Returns `true` when no boundary pixels were extracted.
    #[inline(always)]
    pub const fn is_empty(&self) -> bool {
        self.boundary_pixels == 0
    }

    /// Associatively merges another band's boundary summary into `self` in place.
    #[inline(always)]
    pub const fn merge(&mut self, other: Self) {
        self.source_pixels = self.source_pixels.saturating_add(other.source_pixels);
        if other.boundary_pixels == 0 {
            return;
        }
        if self.boundary_pixels == 0 {
            self.boundary_pixels = other.boundary_pixels;
            self.first_x = other.first_x;
            self.last_x = other.last_x;
            self.first_y = other.first_y;
            self.last_y = other.last_y;
            return;
        }
        self.boundary_pixels = self.boundary_pixels.saturating_add(other.boundary_pixels);
        if other.first_x < self.first_x {
            self.first_x = other.first_x;
        }
        if other.last_x > self.last_x {
            self.last_x = other.last_x;
        }
        if other.first_y < self.first_y {
            self.first_y = other.first_y;
        }
        if other.last_y > self.last_y {
            self.last_y = other.last_y;
        }
    }

    /// Returns the associative merge of `self` and `other`.
    #[inline(always)]
    pub const fn merged(mut self, other: Self) -> Self {
        self.merge(other);
        self
    }
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn bitplane_boundary_3x3_impl<const CROSS: bool, const MODE: u8>(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) -> BitplaneBoundarySummary {
    // MODE: 0 = Inner (src & !erode), 1 = Outer (dilate & !src), 2 = Gradient (dilate ^ erode).
    if width_px == 0 || height == 0 || y_range.is_empty() || y_range.end > height {
        return BitplaneBoundarySummary::empty();
    }
    let row_words = width_px.div_ceil(32);
    if src_stride_u32 < row_words || dst_stride_u32 < row_words {
        return BitplaneBoundarySummary::empty();
    }
    let last_y_idx = height - 1;
    let last_src_row = if y_range.end < last_y_idx {
        y_range.end
    } else {
        last_y_idx
    };
    let Some(req_src) = last_src_row
        .checked_mul(src_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return BitplaneBoundarySummary::empty();
    };
    let Some(req_dst) = (y_range.end - 1)
        .checked_mul(dst_stride_u32)
        .and_then(|n| n.checked_add(row_words))
    else {
        return BitplaneBoundarySummary::empty();
    };
    if src_u32.len() < req_src || dst_u32.len() < req_dst {
        return BitplaneBoundarySummary::empty();
    }

    let last_bit = (width_px - 1) & 31;
    let tail_mask = u32::MAX >> (31 - last_bit);
    let last_bit_mask = 1u32 << last_bit;

    let mut boundary_pixels = 0u32;
    let mut source_pixels = 0u32;
    let mut acc_bnd = 0u32;
    let mut acc_src = 0u32;
    let mut batch = 0u32;
    let mut left_wx = usize::MAX;
    let mut left_or = 0u32;
    let mut right_wx = 0usize;
    let mut right_or = 0u32;
    let mut first_y = usize::MAX;
    let mut last_y = 0usize;

    for y in y_range {
        let yt = y.saturating_sub(1);
        let yb = if y < last_y_idx { y + 1 } else { last_y_idx };
        let rt = &src_u32[yt * src_stride_u32..yt * src_stride_u32 + row_words];
        let rm = &src_u32[y * src_stride_u32..y * src_stride_u32 + row_words];
        let rb = &src_u32[yb * src_stride_u32..yb * src_stride_u32 + row_words];
        let drow = &mut dst_u32[y * dst_stride_u32..y * dst_stride_u32 + row_words];
        let mut row_bnd_nz = 0u32;

        if CROSS {
            let mut m_cur = rm[0];
            let mut m_prev = (m_cur & 1) << 31;
            let mut wx = 0usize;
            while wx + 1 < row_words {
                let m_next = rm[wx + 1];
                let out_w = if MODE == 0 {
                    let he = bitplane_horiz_mid::<false>(m_prev, m_cur, m_next);
                    let e = rt[wx] & he & rb[wx];
                    m_cur & !e
                } else if MODE == 1 {
                    let hd = bitplane_horiz_mid::<true>(m_prev, m_cur, m_next);
                    let d = rt[wx] | hd | rb[wx];
                    d & !m_cur
                } else {
                    let he = bitplane_horiz_mid::<false>(m_prev, m_cur, m_next);
                    let hd = bitplane_horiz_mid::<true>(m_prev, m_cur, m_next);
                    let e = rt[wx] & he & rb[wx];
                    let d = rt[wx] | hd | rb[wx];
                    d ^ e
                };
                drow[wx] = out_w;
                if (m_cur | out_w) != 0 {
                    if m_cur != 0 {
                        acc_src = acc_src.wrapping_add(popcount_bytes_u32(m_cur));
                    }
                    if out_w != 0 {
                        row_bnd_nz |= out_w;
                        update_bbox_word(
                            wx,
                            out_w,
                            &mut left_wx,
                            &mut left_or,
                            &mut right_wx,
                            &mut right_or,
                        );
                        acc_bnd = acc_bnd.wrapping_add(popcount_bytes_u32(out_w));
                    }
                    batch += 1;
                    if batch == 31 {
                        source_pixels = source_pixels.saturating_add(sum_u8x4_lanes(acc_src));
                        boundary_pixels = boundary_pixels.saturating_add(sum_u8x4_lanes(acc_bnd));
                        acc_src = 0;
                        acc_bnd = 0;
                        batch = 0;
                    }
                }
                m_prev = m_cur;
                m_cur = m_next;
                wx += 1;
            }

            let last = row_words - 1;
            let src_w = m_cur & tail_mask;
            let out_w = if MODE == 0 {
                let he = bitplane_horiz_last::<false>(m_prev, m_cur, tail_mask, last_bit_mask);
                let e = (rt[last] & he & rb[last]) & tail_mask;
                src_w & !e
            } else if MODE == 1 {
                let hd = bitplane_horiz_last::<true>(m_prev, m_cur, tail_mask, last_bit_mask);
                let d = (rt[last] | hd | rb[last]) & tail_mask;
                d & !src_w
            } else {
                let he = bitplane_horiz_last::<false>(m_prev, m_cur, tail_mask, last_bit_mask);
                let hd = bitplane_horiz_last::<true>(m_prev, m_cur, tail_mask, last_bit_mask);
                let e = (rt[last] & he & rb[last]) & tail_mask;
                let d = (rt[last] | hd | rb[last]) & tail_mask;
                d ^ e
            };
            drow[last] = out_w;
            if (src_w | out_w) != 0 {
                if src_w != 0 {
                    acc_src = acc_src.wrapping_add(popcount_bytes_u32(src_w));
                }
                if out_w != 0 {
                    row_bnd_nz |= out_w;
                    update_bbox_word(
                        last,
                        out_w,
                        &mut left_wx,
                        &mut left_or,
                        &mut right_wx,
                        &mut right_or,
                    );
                    acc_bnd = acc_bnd.wrapping_add(popcount_bytes_u32(out_w));
                }
                batch += 1;
                if batch == 31 {
                    source_pixels = source_pixels.saturating_add(sum_u8x4_lanes(acc_src));
                    boundary_pixels = boundary_pixels.saturating_add(sum_u8x4_lanes(acc_bnd));
                    acc_src = 0;
                    acc_bnd = 0;
                    batch = 0;
                }
            }
        } else {
            let mut ve_cur = rt[0] & rm[0] & rb[0];
            let mut ve_prev = (ve_cur & 1) << 31;
            let mut vd_cur = rt[0] | rm[0] | rb[0];
            let mut vd_prev = (vd_cur & 1) << 31;
            let mut wx = 0usize;
            while wx + 1 < row_words {
                let ve_next = if MODE != 1 {
                    rt[wx + 1] & rm[wx + 1] & rb[wx + 1]
                } else {
                    0
                };
                let vd_next = if MODE != 0 {
                    rt[wx + 1] | rm[wx + 1] | rb[wx + 1]
                } else {
                    0
                };
                let src_w = rm[wx];
                let out_w = if MODE == 0 {
                    let e = bitplane_horiz_mid::<false>(ve_prev, ve_cur, ve_next);
                    src_w & !e
                } else if MODE == 1 {
                    let d = bitplane_horiz_mid::<true>(vd_prev, vd_cur, vd_next);
                    d & !src_w
                } else {
                    let e = bitplane_horiz_mid::<false>(ve_prev, ve_cur, ve_next);
                    let d = bitplane_horiz_mid::<true>(vd_prev, vd_cur, vd_next);
                    d ^ e
                };
                drow[wx] = out_w;
                if (src_w | out_w) != 0 {
                    if src_w != 0 {
                        acc_src = acc_src.wrapping_add(popcount_bytes_u32(src_w));
                    }
                    if out_w != 0 {
                        row_bnd_nz |= out_w;
                        update_bbox_word(
                            wx,
                            out_w,
                            &mut left_wx,
                            &mut left_or,
                            &mut right_wx,
                            &mut right_or,
                        );
                        acc_bnd = acc_bnd.wrapping_add(popcount_bytes_u32(out_w));
                    }
                    batch += 1;
                    if batch == 31 {
                        source_pixels = source_pixels.saturating_add(sum_u8x4_lanes(acc_src));
                        boundary_pixels = boundary_pixels.saturating_add(sum_u8x4_lanes(acc_bnd));
                        acc_src = 0;
                        acc_bnd = 0;
                        batch = 0;
                    }
                }
                ve_prev = ve_cur;
                ve_cur = ve_next;
                vd_prev = vd_cur;
                vd_cur = vd_next;
                wx += 1;
            }

            let last = row_words - 1;
            let src_w = rm[last] & tail_mask;
            let out_w = if MODE == 0 {
                let e = bitplane_horiz_last::<false>(ve_prev, ve_cur, tail_mask, last_bit_mask);
                src_w & !e
            } else if MODE == 1 {
                let d = bitplane_horiz_last::<true>(vd_prev, vd_cur, tail_mask, last_bit_mask);
                d & !src_w
            } else {
                let e = bitplane_horiz_last::<false>(ve_prev, ve_cur, tail_mask, last_bit_mask);
                let d = bitplane_horiz_last::<true>(vd_prev, vd_cur, tail_mask, last_bit_mask);
                d ^ e
            };
            drow[last] = out_w;
            if (src_w | out_w) != 0 {
                if src_w != 0 {
                    acc_src = acc_src.wrapping_add(popcount_bytes_u32(src_w));
                }
                if out_w != 0 {
                    row_bnd_nz |= out_w;
                    update_bbox_word(
                        last,
                        out_w,
                        &mut left_wx,
                        &mut left_or,
                        &mut right_wx,
                        &mut right_or,
                    );
                    acc_bnd = acc_bnd.wrapping_add(popcount_bytes_u32(out_w));
                }
                batch += 1;
                if batch == 31 {
                    source_pixels = source_pixels.saturating_add(sum_u8x4_lanes(acc_src));
                    boundary_pixels = boundary_pixels.saturating_add(sum_u8x4_lanes(acc_bnd));
                    acc_src = 0;
                    acc_bnd = 0;
                    batch = 0;
                }
            }
        }

        if row_bnd_nz != 0 {
            if first_y == usize::MAX {
                first_y = y;
            }
            last_y = y;
        }
    }

    if batch != 0 {
        source_pixels = source_pixels.saturating_add(sum_u8x4_lanes(acc_src));
        boundary_pixels = boundary_pixels.saturating_add(sum_u8x4_lanes(acc_bnd));
    }

    if boundary_pixels == 0 {
        return BitplaneBoundarySummary {
            boundary_pixels: 0,
            source_pixels,
            first_x: u32::MAX,
            last_x: 0,
            first_y: u32::MAX,
            last_y: 0,
        };
    }

    let fx = left_wx * 32 + ctz_u32_swar(left_or) as usize;
    let lx = right_wx * 32 + msb_u32_swar(right_or) as usize;
    BitplaneBoundarySummary {
        boundary_pixels,
        source_pixels,
        first_x: fx as u32,
        last_x: lx as u32,
        first_y: first_y as u32,
        last_y: last_y as u32,
    }
}

/// Pure `#![no_std]` aligned-`u32` (`sb = 0`, `sh = 0`) single-pass 3x3 morphological boundary
/// extractor on a 1-bpp LSB-first bitplane over rows `y_range`.
///
/// Extracts [`BoundaryMode::Inner`] (`src & !erode`), [`BoundaryMode::Outer`] (`dilate & !src`),
/// or [`BoundaryMode::Gradient`] (`dilate ^ erode`) for either [`MorphKernel::Box3x3`] or
/// [`MorphKernel::Cross3x3`] in a single O(1)-register streaming pass while simultaneously
/// returning a [`BitplaneBoundarySummary`] (boundary/source pixel counts and tight contour
/// `first_x`/`last_x`/`first_y`/`last_y` bounds via helper-free SWAR).
///
/// Writes rows `y_range` into full-frame `dst_u32` at `y * dst_stride_u32` with clamped borders,
/// dirty-tail immunity, and zero-masked unused upper tail bits. Associative and lock-free across
/// disjoint `y_range` N-core splits via [`BitplaneBoundarySummary::merge`]; returns
/// [`BitplaneBoundarySummary::empty`] without touching `dst_u32` on invalid inputs.
#[allow(clippy::too_many_arguments)]
pub fn bitplane_boundary_3x3_band(
    src_u32: &[u32],
    src_stride_u32: usize,
    width_px: usize,
    height: usize,
    kernel: MorphKernel,
    mode: BoundaryMode,
    dst_u32: &mut [u32],
    dst_stride_u32: usize,
    y_range: Range<usize>,
) -> BitplaneBoundarySummary {
    match (kernel, mode) {
        (MorphKernel::Box3x3, BoundaryMode::Inner) => bitplane_boundary_3x3_impl::<false, 0>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Box3x3, BoundaryMode::Outer) => bitplane_boundary_3x3_impl::<false, 1>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Box3x3, BoundaryMode::Gradient) => bitplane_boundary_3x3_impl::<false, 2>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Cross3x3, BoundaryMode::Inner) => bitplane_boundary_3x3_impl::<true, 0>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Cross3x3, BoundaryMode::Outer) => bitplane_boundary_3x3_impl::<true, 1>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
        (MorphKernel::Cross3x3, BoundaryMode::Gradient) => bitplane_boundary_3x3_impl::<true, 2>(
            src_u32,
            src_stride_u32,
            width_px,
            height,
            dst_u32,
            dst_stride_u32,
            y_range,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const PATTERNS: [CfaOrder; 4] = [
        CfaOrder::Rggb,
        CfaOrder::Bggr,
        CfaOrder::Grbg,
        CfaOrder::Gbrg,
    ];

    #[allow(clippy::too_many_arguments)]
    fn naive_bayer8_stats(
        src: &[u8],
        src_stride: usize,
        width: usize,
        height: usize,
        pattern: CfaOrder,
        y_range: Range<usize>,
        quad_step: usize,
        clip_threshold: u8,
    ) -> BayerStats {
        let step = quad_step.max(1);
        let quads_x = width / 2;
        let mut s = BayerStats::empty();
        for y in y_range {
            if (y & 1) != 0 || y + 1 >= height || (y / 2) % step != 0 {
                continue;
            }
            for qx in (0..quads_x).step_by(step) {
                let x = qx * 2;
                let t0 = src[y * src_stride + x];
                let t1 = src[y * src_stride + x + 1];
                let b0 = src[(y + 1) * src_stride + x];
                let b1 = src[(y + 1) * src_stride + x + 1];
                let (r, g1, g2, b) = match pattern {
                    CfaOrder::Rggb => (t0, t1, b0, b1),
                    CfaOrder::Bggr => (b1, t1, b0, t0),
                    CfaOrder::Grbg => (t1, t0, b1, b0),
                    CfaOrder::Gbrg => (b0, t0, b1, t1),
                };
                s.sum_r += r as u64;
                s.sum_g += g1 as u64 + g2 as u64;
                s.sum_b += b as u64;
                s.count_r += 1;
                s.count_g += 2;
                s.count_b += 1;
                for px in [t0, t1, b0, b1] {
                    if px >= clip_threshold {
                        s.clipped_high += 1;
                    }
                }
                let luma = ((t0 as u16 + t1 as u16 + b0 as u16 + b1 as u16 + 2) >> 2) as u8;
                s.min_luma = s.min_luma.min(luma);
                s.max_luma = s.max_luma.max(luma);
            }
        }
        s
    }

    #[test]
    fn bayer8_stats_band_matches_naive_oracle_and_merges_across_arbitrary_splits() {
        // Test widths including odd, small, > 512 (multi-block SWAR > 128 word pairs), and padded stride.
        for (w, h, stride_pad) in [
            (0, 4, 0),
            (1, 4, 0),
            (2, 2, 0),
            (6, 4, 2),
            (10, 6, 1),
            (35, 19, 7),
            (640, 24, 16),
        ] {
            let stride = w + stride_pad;
            let mut raw = vec![0xAAu8; stride * h];
            for y in 0..h {
                for x in 0..w {
                    raw[y * stride + x] = ((y * 37 + x * 19 + 5) & 0xFF) as u8;
                }
            }
            for pattern in PATTERNS {
                for step in [1usize, 2, 3, 4] {
                    for clip_thresh in [0u8, 1, 128, 250, 255] {
                        let want = naive_bayer8_stats(
                            &raw,
                            stride,
                            w,
                            h,
                            pattern,
                            0..h,
                            step,
                            clip_thresh,
                        );
                        let got =
                            bayer8_stats_band(&raw, stride, w, h, pattern, 0..h, step, clip_thresh);
                        assert_eq!(
                            got, want,
                            "stats {w}x{h} {pattern:?} step={step} clip={clip_thresh}"
                        );

                        // Split into 3 uneven bands (including odd boundaries) and merge.
                        if h >= 6 {
                            let s1 = 3usize.min(h);
                            let s2 = (h / 2 + 1).min(h);
                            let mut merged = bayer8_stats_band(
                                &raw,
                                stride,
                                w,
                                h,
                                pattern,
                                0..s1,
                                step,
                                clip_thresh,
                            );
                            let b1 = bayer8_stats_band(
                                &raw,
                                stride,
                                w,
                                h,
                                pattern,
                                s1..s2,
                                step,
                                clip_thresh,
                            );
                            let b2 = bayer8_stats_band(
                                &raw,
                                stride,
                                w,
                                h,
                                pattern,
                                s2..h,
                                step,
                                clip_thresh,
                            );
                            merged.merge(&b1);
                            merged.merge(&b2);
                            assert_eq!(
                                merged, want,
                                "merged stats {w}x{h} {pattern:?} step={step} clip={clip_thresh}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn ae_exposure_step_behavior_and_edges() {
        // Inside deadband -> unchanged (clamped).
        assert_eq!(compute_ae_exposure_step(100, 123, 120, 5, 10, 1000, 1), 100);
        assert_eq!(compute_ae_exposure_step(5, 120, 120, 5, 10, 1000, 1), 10);
        // Dark frame (half target) with damp_shift = 1 -> moves halfway from 100 toward 200 = 150.
        assert_eq!(compute_ae_exposure_step(100, 60, 120, 5, 10, 1000, 1), 150);
        // Bright frame (double target) with damp_shift = 1 -> moves halfway from 100 toward 50 = 75.
        assert_eq!(compute_ae_exposure_step(100, 240, 120, 5, 10, 1000, 1), 75);
        // Undamped (damp_shift = 0) -> direct proportional jump.
        assert_eq!(compute_ae_exposure_step(100, 60, 120, 5, 10, 1000, 0), 200);
        // Pitch black (mean_luma = 0) -> doubles toward max, damped.
        assert_eq!(compute_ae_exposure_step(100, 0, 120, 5, 10, 1000, 1), 150);
        // Zero current exposure with dark image -> steps up by at least 1.
        assert_eq!(compute_ae_exposure_step(0, 10, 120, 5, 0, 1000, 2), 1);
        // Clamping at min and max.
        assert_eq!(compute_ae_exposure_step(900, 20, 120, 5, 10, 1000, 0), 1000);
        assert_eq!(compute_ae_exposure_step(20, 250, 10, 5, 10, 1000, 0), 10);
        // Huge damp_shift does not overflow shift.
        assert_eq!(compute_ae_exposure_step(100, 60, 120, 5, 10, 1000, 64), 101);
    }

    #[test]
    fn gray_world_gains_q8_neutral_tinted_and_edges() {
        // Empty stats -> unity [256, 256, 256].
        assert_eq!(
            compute_gray_world_gains_q8(&BayerStats::empty(), 128, 1024),
            [256, 256, 256]
        );
        // Neutral gray -> [256, 256, 256].
        let neutral = BayerStats {
            sum_r: 10_000,
            sum_g: 20_000,
            sum_b: 10_000,
            count_r: 100,
            count_g: 200,
            count_b: 100,
            clipped_high: 0,
            min_luma: 100,
            max_luma: 100,
        };
        assert_eq!(neutral.mean_r(), 100);
        assert_eq!(neutral.mean_g(), 100);
        assert_eq!(neutral.mean_b(), 100);
        assert_eq!(neutral.mean_luma(), 100);
        assert_eq!(
            compute_gray_world_gains_q8(&neutral, 128, 1024),
            [256, 256, 256]
        );

        // Green-dominant raw sensor: R=64, G=128, B=64 -> gray = 85.33 -> R=341, G=171, B=341.
        let green_cast = BayerStats {
            sum_r: 6400,
            sum_g: 25600,
            sum_b: 6400,
            count_r: 100,
            count_g: 200,
            count_b: 100,
            clipped_high: 0,
            min_luma: 96,
            max_luma: 96,
        };
        let gains = compute_gray_world_gains_q8(&green_cast, 128, 1024);
        assert_eq!(gains, [341, 171, 341]);
        // Applying the gains equalizes all three channels to ~85.
        assert_eq!(gain_q8_u8(64, gains[0]), 85);
        assert_eq!(gain_q8_u8(128, gains[1]), 86);
        assert_eq!(gain_q8_u8(64, gains[2]), 85);

        // Clamping when one channel is zero.
        let zero_blue = BayerStats {
            sum_r: 12000,
            sum_g: 24000,
            sum_b: 0,
            count_r: 100,
            count_g: 200,
            count_b: 100,
            clipped_high: 0,
            min_luma: 90,
            max_luma: 90,
        };
        let clamped = compute_gray_world_gains_q8(&zero_blue, 192, 512);
        assert_eq!(clamped[2], 512);
        assert!(clamped[0] >= 192 && clamped[0] <= 256);
    }

    #[test]
    fn apply_luma_lut_r8_row_in_place_and_band_match_reference() {
        let lut = build_gain_lut_q8(384); // 1.5x gain
        assert_eq!(lut[0], 0);
        assert_eq!(lut[100], 150);
        assert_eq!(lut[200], 255);

        for width in [0, 1, 2, 3, 4, 5, 7, 8, 15, 63, 64] {
            let src: std::vec::Vec<u8> = (0..width).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
            let want: std::vec::Vec<u8> = src.iter().map(|&v| lut[v as usize]).collect();

            let mut dst = vec![0xCC; width];
            apply_luma_lut_r8_row(&src, &mut dst, width, &lut);
            assert_eq!(dst, want, "lut row w={width}");

            let mut in_place = src.clone();
            apply_luma_lut_r8_in_place_row(&mut in_place, width, &lut);
            assert_eq!(in_place, want, "lut in_place w={width}");
        }

        // Band split parity with padded strides.
        let (w, h, s_stride, d_stride) = (19usize, 11usize, 24usize, 23usize);
        let mut src = vec![0x55; s_stride * h];
        for y in 0..h {
            for x in 0..w {
                src[y * s_stride + x] = ((y * 17 + x * 13) & 0xFF) as u8;
            }
        }
        let mut full = vec![0xEE; d_stride * h];
        apply_luma_lut_r8_band(&src, s_stride, &mut full, d_stride, w, &lut, 0..h);

        let mut split = vec![0xEE; d_stride * h];
        let (b0, b1) = split.split_at_mut(5 * d_stride);
        apply_luma_lut_r8_band(&src, s_stride, b0, d_stride, w, &lut, 0..5);
        apply_luma_lut_r8_band(&src, s_stride, b1, d_stride, w, &lut, 5..h);
        assert_eq!(split, full);

        // In-place band matches out-of-place band inside active columns.
        let mut ip = src.clone();
        apply_luma_lut_r8_in_place_band(&mut ip, s_stride, w, &lut, h);
        for y in 0..h {
            assert_eq!(
                &ip[y * s_stride..y * s_stride + w],
                &full[y * d_stride..y * d_stride + w]
            );
        }
    }

    fn naive_luma_stats_r8(
        src: &[u8],
        src_stride: usize,
        width: usize,
        y_range: Range<usize>,
        row_step: usize,
        col_step: usize,
        clip_threshold: u8,
    ) -> LumaStats {
        let sy = row_step.max(1);
        let sx = col_step.max(1);
        let mut s = LumaStats::empty();
        for y in y_range {
            if y % sy != 0 {
                continue;
            }
            for x in (0..width).step_by(sx) {
                let px = src[y * src_stride + x];
                s.sum += px as u64;
                s.count += 1;
                if px >= clip_threshold {
                    s.clipped_high += 1;
                }
                s.min = s.min.min(px);
                s.max = s.max.max(px);
            }
        }
        s
    }

    #[test]
    fn luma_stats_r8_band_matches_naive_oracle_and_merges_across_arbitrary_splits() {
        assert!(LumaStats::empty().is_empty());
        assert_eq!(LumaStats::empty().mean(), 0);

        for (w, h, pad) in [
            (0, 4, 0),
            (1, 3, 0),
            (5, 5, 3),
            (17, 13, 7),
            (35, 19, 5),
            (640, 20, 16),
        ] {
            let stride = w + pad;
            let mut img = vec![0xAAu8; stride * h];
            for y in 0..h {
                for x in 0..w {
                    img[y * stride + x] = ((y * 43 + x * 23 + 9) & 0xFF) as u8;
                }
            }
            for row_step in [1usize, 2, 3] {
                for col_step in [1usize, 2, 3, 4] {
                    for clip_thresh in [0u8, 1, 128, 250, 255] {
                        let want = naive_luma_stats_r8(
                            &img,
                            stride,
                            w,
                            0..h,
                            row_step,
                            col_step,
                            clip_thresh,
                        );
                        let got = luma_stats_r8_band(
                            &img,
                            stride,
                            w,
                            0..h,
                            row_step,
                            col_step,
                            clip_thresh,
                        );
                        assert_eq!(
                            got, want,
                            "luma stats {w}x{h} rs={row_step} cs={col_step} clip={clip_thresh}"
                        );

                        if h >= 5 {
                            let s1 = 2usize;
                            let s2 = h / 2 + 1;
                            let mut merged = luma_stats_r8_band(
                                &img,
                                stride,
                                w,
                                0..s1,
                                row_step,
                                col_step,
                                clip_thresh,
                            );
                            let b1 = luma_stats_r8_band(
                                &img,
                                stride,
                                w,
                                s1..s2,
                                row_step,
                                col_step,
                                clip_thresh,
                            );
                            let b2 = luma_stats_r8_band(
                                &img,
                                stride,
                                w,
                                s2..h,
                                row_step,
                                col_step,
                                clip_thresh,
                            );
                            merged.merge(&b1);
                            merged.merge(&b2);
                            assert_eq!(
                                merged, want,
                                "merged luma stats {w}x{h} rs={row_step} cs={col_step} clip={clip_thresh}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn histogram_r8_band_matches_oracle_luma_stats_and_merges_across_splits() {
        for &(w, h) in &[
            (0usize, 4usize),
            (4, 0),
            (1, 1),
            (3, 5),
            (15, 7),
            (16, 8),
            (17, 13),
            (65, 19),
        ] {
            let stride = w + 7;
            let mut img = vec![0xEEu8; stride * h];
            for y in 0..h {
                for x in 0..w {
                    img[y * stride + x] = ((x * 29 + y * 53 + (x ^ y) * 7) & 0xFF) as u8;
                }
            }

            for row_step in [0usize, 1, 2, 3] {
                for col_step in [0usize, 1, 2, 3, 4, 5] {
                    let sy = row_step.max(1);
                    let sx = col_step.max(1);
                    let mut want = Histogram256::empty();
                    let mut y = 0usize;
                    while y < h {
                        let mut x = 0usize;
                        while x < w {
                            want.bins[img[y * stride + x] as usize] += 1;
                            want.total += 1;
                            x += sx;
                        }
                        y += sy;
                    }

                    let got = histogram_r8_band(&img, stride, w, 0..h, row_step, col_step);
                    assert_eq!(got, want, "hist {w}x{h} rs={row_step} cs={col_step}");

                    // Min/max/mean must match LumaStats exactly.
                    let stats = luma_stats_r8_band(&img, stride, w, 0..h, row_step, col_step, 240);
                    assert_eq!(got.total, stats.count);
                    assert_eq!(got.min_luma(), stats.min);
                    assert_eq!(got.max_luma(), stats.max);
                    assert_eq!(got.mean_luma(), stats.mean());

                    // 3-way split across odd boundaries must merge bit-exact.
                    if h >= 5 {
                        let s1 = 1usize;
                        let s2 = h / 2 + 1;
                        let mut merged =
                            histogram_r8_band(&img, stride, w, 0..s1, row_step, col_step);
                        let b1 = histogram_r8_band(&img, stride, w, s1..s2, row_step, col_step);
                        let b2 = histogram_r8_band(&img, stride, w, s2..h, row_step, col_step);
                        merged.merge(&b1);
                        let via_val = merged.merged(&b2);
                        assert_eq!(
                            via_val, want,
                            "merged hist {w}x{h} rs={row_step} cs={col_step}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn histogram_percentiles_and_contrast_stretch_lut_match_oracle_and_edges() {
        // Empty histogram: 0 percentile and identity contrast LUT.
        let empty = Histogram256::empty();
        assert!(empty.is_empty());
        assert_eq!(empty.percentile_luma(0), 0);
        assert_eq!(empty.percentile_luma(50), 0);
        assert_eq!(empty.percentile_luma(100), 0);
        let id = build_contrast_stretch_lut_r8(&empty, 2, 98);
        for (i, &v) in id.iter().enumerate() {
            assert_eq!(v, i as u8);
        }

        // Flat constant image -> identity LUT (no divide-by-zero).
        let flat = vec![112u8; 32 * 16];
        let flat_hist = histogram_r8_band(&flat, 32, 32, 0..16, 1, 1);
        assert_eq!(flat_hist.percentile_luma(0), 112);
        assert_eq!(flat_hist.percentile_luma(50), 112);
        assert_eq!(flat_hist.percentile_luma(100), 112);
        assert_eq!(flat_hist.build_contrast_stretch_lut_r8(2, 98), id);

        // Low-contrast indoor frame: 98% of pixels in [50..=150], 1% dark outlier at 8,
        // 1% bright outlier at 248.
        let mut h = Histogram256::empty();
        h.bins[8] = 100;
        for v in 50..=150 {
            h.bins[v] = 97;
        }
        h.bins[248] = 103;
        h.total = h.bins.iter().sum();

        // Oracle percentile check across every 0..=100%.
        let mut prev = 0u8;
        for pct in 0..=100u8 {
            let got = h.percentile_luma(pct);
            let want = if pct == 0 {
                8u8
            } else if pct == 100 {
                248u8
            } else {
                let target = ((h.total as u64) * (pct as u64)).div_ceil(100);
                let mut cum = 0u64;
                let mut found = 255u8;
                for (i, &c) in h.bins.iter().enumerate() {
                    cum += c as u64;
                    if cum >= target {
                        found = i as u8;
                        break;
                    }
                }
                found
            };
            assert_eq!(got, want, "percentile mismatch at pct={pct}");
            assert!(got >= prev, "non-monotonic percentile at pct={pct}");
            prev = got;
        }

        // (2, 98) contrast stretch ignores the 1% outliers and expands [lo..hi] to [0..255].
        let lo = h.percentile_luma(2);
        let hi = h.percentile_luma(98);
        assert!(lo >= 50 && hi <= 150 && hi > lo);
        let lut = build_contrast_stretch_lut_r8(&h, 2, 98);
        assert_eq!(lut[0], 0);
        assert_eq!(lut[lo as usize], 0);
        assert_eq!(lut[hi as usize], 255);
        assert_eq!(lut[255], 255);
        // Monotonic non-decreasing and matches exact rounded integer mapping.
        let span = (hi - lo) as u32;
        for v in 0..=255u8 {
            if v > 0 {
                assert!(lut[v as usize] >= lut[(v - 1) as usize]);
            }
            let want = if v <= lo {
                0
            } else if v >= hi {
                255
            } else {
                (((v - lo) as u32 * 255 + (span >> 1)) / span) as u8
            };
            assert_eq!(lut[v as usize], want, "LUT mismatch at v={v}");
        }

        // Inverted percentile window returns identity LUT.
        assert_eq!(h.build_contrast_stretch_lut_r8(80, 20), id);
        assert_eq!(h.build_contrast_stretch_lut_r8(50, 50), id);

        // Near-u32::MAX total overflow safety in percentile_luma.
        let mut huge = Histogram256::empty();
        huge.bins[40] = 2_000_000_000;
        huge.bins[180] = 2_000_000_000;
        huge.total = 4_000_000_000;
        assert_eq!(huge.percentile_luma(50), 40);
        assert_eq!(huge.percentile_luma(51), 180);

        // Downsample 256 bins into 16/32 buckets preserves total count exactly.
        let b16 = h.downsample_bins::<16>();
        let b32 = h.downsample_bins::<32>();
        assert_eq!(b16.iter().sum::<u32>(), h.total);
        assert_eq!(b32.iter().sum::<u32>(), h.total);
        assert_eq!(b16[0], h.bins[8]);
        assert_eq!(b16[15], h.bins[248]);
    }

    #[test]
    fn motion_diff_r8_band_matches_oracle_across_thresholds_noise_and_split_bands() {
        let oracle =
            |prev: &[u8], ps: usize, curr: &[u8], cs: usize, w: usize, h: usize, thr: u8| {
                let mut changed = 0u32;
                let mut sad = 0u32;
                let mut min_x = w;
                let mut max_x = 0usize;
                let mut min_y = h;
                let mut max_y = 0usize;
                for y in 0..h {
                    for x in 0..w {
                        let d = prev[y * ps + x].abs_diff(curr[y * cs + x]);
                        if d > thr {
                            changed += 1;
                            sad += d as u32;
                            min_x = min_x.min(x);
                            max_x = max_x.max(x);
                            min_y = min_y.min(y);
                            max_y = max_y.max(y);
                        }
                    }
                }
                MotionDiff {
                    changed_pixels: changed,
                    sum_abs_diff: sad,
                    bbox: if changed > 0 {
                        Some(CanvasRect::new(
                            min_x,
                            min_y,
                            max_x - min_x + 1,
                            max_y - min_y + 1,
                        ))
                    } else {
                        None
                    },
                }
            };

        for &(w, h) in &[
            (0usize, 4usize),
            (4, 0),
            (1, 1),
            (3, 5),
            (15, 7),
            (17, 13),
            (65, 23),
        ] {
            let ps = w + 5;
            let cs = w + 9;
            let mut prev = vec![0xEEu8; ps * h];
            let mut curr = vec![0xDDu8; cs * h];
            for y in 0..h {
                for x in 0..w {
                    let base = ((x * 19 + y * 37 + 11) & 0xFF) as u8;
                    prev[y * ps + x] = base;
                    // Inject +/- 3 noise across the frame and a moving patch in the center.
                    let noise = ((x + y) % 7) as i16 - 3;
                    let mut val = (base as i16 + noise).clamp(0, 255) as u8;
                    if x >= w / 3 && x < (w * 2) / 3 && y >= h / 3 && y < (h * 2) / 3 {
                        val = val.wrapping_add(48);
                    }
                    curr[y * cs + x] = val;
                }
            }

            // Identical frame is always empty even at threshold 0.
            let mut same = vec![0xBBu8; cs * h];
            for y in 0..h {
                same[y * cs..y * cs + w].copy_from_slice(&prev[y * ps..y * ps + w]);
            }
            assert!(motion_diff_r8_band(&prev, ps, &same, cs, w, 0..h, 0).is_empty());

            for thr in [0u8, 1, 3, 4, 16, 64, 254, 255] {
                let want = oracle(&prev, ps, &curr, cs, w, h, thr);
                let got = motion_diff_r8_band(&prev, ps, &curr, cs, w, 0..h, thr);
                assert_eq!(got, want, "motion_diff {w}x{h} thr={thr}");

                if h >= 3 {
                    let s1 = 1usize;
                    let s2 = h / 2 + 1;
                    let mut merged = motion_diff_r8_band(&prev, ps, &curr, cs, w, 0..s1, thr);
                    let b1 = motion_diff_r8_band(&prev, ps, &curr, cs, w, s1..s2, thr);
                    let b2 = motion_diff_r8_band(&prev, ps, &curr, cs, w, s2..h, thr);
                    merged.merge(&b1);
                    merged.merge(&b2);
                    assert_eq!(merged, want, "merged motion_diff {w}x{h} thr={thr}");
                }
            }
        }
    }

    #[test]
    fn gamma_lut_srgb_and_custom_q8_match_float_oracle_and_compose() {
        // 1. Exact 0-LSB match for IEC 61966-2-1 sRGB, gamma 2.2, gamma 2.0, linear.
        let srgb = build_srgb_lut_u8();
        assert_eq!(srgb, GammaLut::SRGB.table);
        assert_eq!(GammaLut::from_curve(GammaCurve::Srgb), GammaLut::SRGB);
        for (i, &srgb_v) in srgb.iter().enumerate() {
            let u = i as f64 / 255.0;
            let srgb_f = if u <= 0.003_130_8 {
                12.92 * u
            } else {
                1.055 * u.powf(1.0 / 2.4) - 0.055
            };
            assert_eq!(
                srgb_v,
                (255.0 * srgb_f).round() as u8,
                "sRGB mismatch at {i}"
            );
            assert_eq!(
                GammaLut::GAMMA_22.table[i],
                (255.0 * u.powf(1.0 / 2.2)).round() as u8,
                "gamma 2.2 mismatch at {i}"
            );
            assert_eq!(
                GammaLut::GAMMA_20.table[i],
                (255.0 * u.sqrt()).round() as u8,
                "gamma 2.0 mismatch at {i}"
            );
            assert_eq!(GammaLut::LINEAR.table[i], i as u8);
        }

        // 2. Arbitrary Q8 gamma curves match f64 powf within <= 1 LSB (0 LSB on 128/256/512).
        for gamma_q8 in [16u16, 64, 128, 256, 384, 461, 512, 563, 768, 1024] {
            let lut = build_gamma_lut_u8(gamma_q8);
            assert_eq!(lut, GammaLut::from_gamma_q8(gamma_q8).table);
            assert_eq!(lut[0], 0);
            assert_eq!(lut[255], 255);
            let e = 256.0 / gamma_q8 as f64;
            for (i, &got) in lut.iter().enumerate() {
                let want = (255.0 * (i as f64 / 255.0).powf(e)).round() as u8;
                let tol = if matches!(gamma_q8, 128 | 256 | 512) {
                    0
                } else {
                    1
                };
                assert!(
                    got.abs_diff(want) <= tol,
                    "gamma_q8={gamma_q8} at i={i}: got={got} want={want}"
                );
                if i > 0 {
                    assert!(
                        got >= lut[i - 1],
                        "non-monotonic gamma_q8={gamma_q8} at i={i}"
                    );
                }
            }
        }
        // Edge: gamma_q8 == 0 maps 0->0 and 1..=255->255 without panicking.
        let g0 = build_gamma_lut_u8(0);
        assert_eq!(g0[0], 0);
        assert_eq!(g0[1], 255);

        // 3. Compose + R8 band application match sequential application bit-for-bit.
        let gain_lut = GammaLut::from_table(build_gain_lut_q8(320));
        let composed = gain_lut.compose(&GammaLut::SRGB);
        let src: std::vec::Vec<u8> = (0..64 * 8).map(|i| ((i * 29 + 3) & 0xFF) as u8).collect();
        let mut seq = vec![0u8; src.len()];
        let mut fused = vec![0u8; src.len()];
        gain_lut.apply_r8_band(&src, 64, &mut seq, 64, 64, 0..8);
        GammaLut::SRGB.apply_r8_in_place_band(&mut seq, 64, 64, 8);
        composed.apply_r8_band(&src, 64, &mut fused, 64, 64, 0..8);
        assert_eq!(fused, seq);
    }

    #[test]
    fn box_blur_and_sharpen_3x3_r8_match_oracle_borders_and_split_bands() {
        // Exhaustive check of reciprocal division `div9_round_u8` across every possible 3x3 sum.
        for s in 0..=2295u32 {
            assert_eq!(
                div9_round_u8(s),
                ((s + 4) / 9) as u8,
                "div9 mismatch at {s}"
            );
        }

        for &(w, h) in &[
            (0usize, 4usize),
            (4, 0),
            (1, 1),
            (2, 2),
            (3, 3),
            (5, 4),
            (6, 5),
            (7, 5),
            (17, 13),
            (65, 19),
        ] {
            let src_s = w + 5;
            let dst_s = w + 7;
            let mut src = vec![0xEEu8; src_s * h];
            for y in 0..h {
                for x in 0..w {
                    src[y * src_s + x] = ((x * 41 + y * 67 + (x ^ y) * 13) & 0xFF) as u8;
                }
            }

            let mut want_blur = vec![0xAAu8; dst_s * h];
            let mut want_sharp = vec![0xBBu8; dst_s * h];
            let strength = 384u16; // 1.5x
            for y in 0..h {
                for x in 0..w {
                    let mut sum = 0u32;
                    for dy in -1isize..=1 {
                        let sy = (y as isize + dy).clamp(0, h as isize - 1) as usize;
                        for dx in -1isize..=1 {
                            let sx = (x as isize + dx).clamp(0, w as isize - 1) as usize;
                            sum += src[sy * src_s + sx] as u32;
                        }
                    }
                    let blur = ((sum + 4) / 9) as u8;
                    want_blur[y * dst_s + x] = blur;
                    want_sharp[y * dst_s + x] =
                        sharpen_pixel_q8(src[y * src_s + x], blur, strength);
                }
            }

            let mut got_blur = vec![0xAAu8; dst_s * h];
            let mut got_sharp = vec![0xBBu8; dst_s * h];
            box_blur_3x3_r8_band(&src, src_s, w, h, &mut got_blur, dst_s, 0..h);
            sharpen_3x3_r8_band(&src, src_s, w, h, &mut got_sharp, dst_s, strength, 0..h);
            assert_eq!(got_blur, want_blur, "box_blur_3x3 {w}x{h}");
            assert_eq!(got_sharp, want_sharp, "sharpen_3x3 {w}x{h}");

            // strength_q8 == 0 is bit-exact identity on the active width.
            let mut got_id = vec![0xCCu8; dst_s * h];
            sharpen_3x3_r8_band(&src, src_s, w, h, &mut got_id, dst_s, 0, 0..h);
            for y in 0..h {
                assert_eq!(
                    &got_id[y * dst_s..y * dst_s + w],
                    &src[y * src_s..y * src_s + w]
                );
            }

            // Flat constant image stays flat on both blur and sharpen (no border darkening).
            if w > 0 && h > 0 {
                let flat = vec![137u8; src_s * h];
                let mut fb = vec![0u8; dst_s * h];
                let mut fs = vec![0u8; dst_s * h];
                box_blur_3x3_r8_band(&flat, src_s, w, h, &mut fb, dst_s, 0..h);
                sharpen_3x3_r8_band(&flat, src_s, w, h, &mut fs, dst_s, 512, 0..h);
                for y in 0..h {
                    assert!(fb[y * dst_s..y * dst_s + w].iter().all(|&p| p == 137));
                    assert!(fs[y * dst_s..y * dst_s + w].iter().all(|&p| p == 137));
                }
            }

            // 3-way split band parity.
            if h >= 3 {
                let s1 = 1usize;
                let s2 = h / 2 + 1;
                let mut sp_blur = vec![0xAAu8; dst_s * h];
                let mut sp_sharp = vec![0xBBu8; dst_s * h];
                {
                    let (b0, rest) = sp_blur.split_at_mut(s1 * dst_s);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_s);
                    box_blur_3x3_r8_band(&src, src_s, w, h, b0, dst_s, 0..s1);
                    box_blur_3x3_r8_band(&src, src_s, w, h, b1, dst_s, s1..s2);
                    box_blur_3x3_r8_band(&src, src_s, w, h, b2, dst_s, s2..h);
                }
                {
                    let (b0, rest) = sp_sharp.split_at_mut(s1 * dst_s);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_s);
                    sharpen_3x3_r8_band(&src, src_s, w, h, b0, dst_s, strength, 0..s1);
                    sharpen_3x3_r8_band(&src, src_s, w, h, b1, dst_s, strength, s1..s2);
                    sharpen_3x3_r8_band(&src, src_s, w, h, b2, dst_s, strength, s2..h);
                }
                assert_eq!(sp_blur, want_blur);
                assert_eq!(sp_sharp, want_sharp);
            }
        }
    }

    #[test]
    fn r8_histogram_256_and_otsu_threshold_match_exact_variance_and_edges() {
        // 1. Empty and flat single-value histograms return 0 cleanly.
        assert_eq!(r8_otsu_threshold(&[0u32; 256]), 0);
        let mut flat = [0u32; 256];
        flat[123] = 50_000;
        assert_eq!(r8_otsu_threshold(&flat), 0);

        // 2. Clean bimodal image (dark cluster ~40, bright cluster ~200): threshold separates cleanly.
        let (w, h) = (64usize, 48usize);
        let mut img = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                img[y * w + x] = if x < 32 {
                    36 + ((x + y) & 7) as u8
                } else {
                    196 + ((x + y) & 7) as u8
                };
            }
        }
        let hist = r8_histogram_256(&img, w, w, h);
        assert_eq!(hist.total, (w * h) as u32);
        let thr = hist.otsu_threshold();
        assert_eq!(thr, r8_otsu_threshold(&hist.bins));
        assert!(
            (43..=196).contains(&thr),
            "bimodal threshold out of valley: {thr}"
        );

        // 3. Large-count 1080p-scale bimodal histogram (exercises w_shift & mean_q8_32bit shift path)
        //    matches exact f64 Otsu within < 0.05% relative between-class variance.
        let mut big = [0u32; 256];
        for (i, slot) in big.iter_mut().enumerate() {
            let d1 = i.abs_diff(60);
            let d2 = i.abs_diff(185);
            let c1 = if d1 < 25 { (25 - d1) as u32 * 2_000 } else { 0 };
            let c2 = if d2 < 30 { (30 - d2) as u32 * 2_800 } else { 0 };
            *slot = c1 + c2;
        }
        let t_int = r8_otsu_threshold(&big);
        let total: f64 = big.iter().map(|&c| c as f64).sum();
        let sum_tot: f64 = big
            .iter()
            .enumerate()
            .map(|(i, &c)| i as f64 * c as f64)
            .sum();
        let var_of = |t: u8| -> f64 {
            let mut w0 = 0.0f64;
            let mut s0 = 0.0f64;
            for (i, &c) in big.iter().enumerate().take(t as usize + 1) {
                w0 += c as f64;
                s0 += i as f64 * c as f64;
            }
            let w1 = total - w0;
            if w0 == 0.0 || w1 == 0.0 {
                return 0.0;
            }
            let d = (sum_tot - s0) / w1 - s0 / w0;
            w0 * w1 * d * d
        };
        let mut best_f64 = 0.0f64;
        for t in 0u8..255 {
            best_f64 = best_f64.max(var_of(t));
        }
        let got_var = var_of(t_int);
        assert!(
            got_var >= best_f64 * 0.9995,
            "Otsu variance drift: t_int={t_int} got={got_var} best={best_f64}"
        );
    }

    #[test]
    fn ae_config_fps_ceiling_priorities_monotonicity_and_closed_loop() {
        // 1. Presets enforce hard shutter ceilings for 60 FPS (15.5 ms), 120 FPS (8 ms), and custom FPS.
        let p60: AePolicy = AeConfig::fps_60();
        let p120 = AeConfig::fps_120();
        let p30_ln = AeConfig::low_noise_30fps();
        let p90 = AeConfig::for_fps(90);
        assert_eq!(p60.max_exposure_us, 15_500);
        assert_eq!(p60.priority, AePriority::FpsFirst);
        assert_eq!(p120.max_exposure_us, 8_000);
        assert_eq!(p30_ln.priority, AePriority::LowNoiseFirst);
        assert!(p90.max_exposure_us < 1_000_000 / 90);

        // 2. Monotonicity, hard ceiling, and smooth EV reconstruction across all breakpoints
        //    for both FpsFirst and LowNoiseFirst.
        for cfg in [p60, p120, p30_ln] {
            let min_ev = cfg.min_ev_units();
            let max_ev = cfg.max_ev_units();
            assert_eq!(min_ev, cfg.min_exposure_us);
            assert!(max_ev > cfg.max_exposure_us);

            let mut prev = cfg.split_ev(0);
            assert_eq!(prev.ev_units, min_ev);
            assert_eq!(prev.exposure_us, cfg.min_exposure_us);
            assert_eq!(prev.gain_q8, 256);
            assert_eq!(prev.disp_boost_q8, 256);

            let samples = 2000u32;
            for i in 1..=samples {
                let ev = min_ev + (((max_ev - min_ev) as u64 * i as u64) / samples as u64) as u32;
                let d = cfg.split_ev(ev);
                // Hard shutter ceiling NEVER violated.
                assert!(
                    d.exposure_us >= cfg.min_exposure_us && d.exposure_us <= cfg.max_exposure_us,
                    "exposure out of bounds: {d:?} cfg={cfg:?}"
                );
                assert!(d.gain_q8 >= 256 && d.gain_q8 <= cfg.max_gain_q8);
                assert!(d.disp_boost_q8 >= 256 && d.disp_boost_q8 <= cfg.max_disp_boost_q8);
                // Every axis is monotonically non-decreasing with ev_units.
                assert!(d.ev_units >= prev.ev_units);
                assert!(d.exposure_us >= prev.exposure_us);
                assert!(d.gain_q8 >= prev.gain_q8);
                assert!(d.disp_boost_q8 >= prev.disp_boost_q8);
                // Effective EV product matches target ev_units within <1.5% (rounding tolerance).
                let recon = AeDecision::from_parts(d.exposure_us, d.gain_q8, d.disp_boost_q8);
                let err = recon.ev_units.abs_diff(d.ev_units);
                assert!(
                    err <= (d.ev_units / 64).max(4),
                    "EV reconstruction drift: target={} recon={} d={d:?}",
                    d.ev_units,
                    recon.ev_units
                );
                prev = d;
            }
            // At max_ev, all three stages are maxed cleanly and FPS is flagged clamped.
            let top = cfg.split_ev(u32::MAX);
            assert_eq!(top.ev_units, max_ev);
            assert_eq!(top.exposure_us, cfg.max_exposure_us);
            assert_eq!(top.gain_q8, cfg.max_gain_q8);
            assert_eq!(top.disp_boost_q8, cfg.max_disp_boost_q8);
            assert!(top.is_fps_clamped(&cfg));
        }

        // 3. FpsFirst vs LowNoiseFirst midrange difference on identical bounds:
        //    at ev = 12_000 (with max_exposure_us = 15_500), LowNoiseFirst keeps 1.0x gain while
        //    FpsFirst holds a shorter shutter (7_750 us) with gentle analog gain (< 2.0x).
        let mut ln_same = p60;
        ln_same.priority = AePriority::LowNoiseFirst;
        let d_fps = p60.split_ev(12_000);
        let d_ln = ln_same.split_ev(12_000);
        assert_eq!(d_ln.exposure_us, 12_000);
        assert_eq!(d_ln.gain_q8, 256);
        assert!(d_fps.exposure_us < d_ln.exposure_us);
        assert!(d_fps.gain_q8 > 256 && d_fps.gain_q8 <= 512);
        assert_eq!(d_fps.disp_boost_q8, 256);

        // 4. Closed-loop convergence across bright, dim (analog gain), and very dark (LUT boost)
        //    scenes at 120 FPS (8_000 us hard cap): never slows FPS and settles inside deadband.
        for &(scene_flux_num, scene_flux_den, expect_gain, expect_disp) in &[
            (112u64, 2_000u64, false, false), // bright: exposure only (~2_000 us)
            (112u64, 32_000u64, true, false), // dim: 8_000 us clamped + ~4x analog gain
            (112u64, 96_000u64, true, true),  // very dark: 8_000 us + 8x gain + ~1.5x LUT boost
        ] {
            let mut dec = p120.split_ev(4_000);
            for _ in 0..40 {
                let eff_ev = AeDecision::from_parts(dec.exposure_us, dec.gain_q8, dec.disp_boost_q8)
                    .ev_units as u64;
                let luma = ((eff_ev * scene_flux_num) / scene_flux_den).min(255) as u8;
                dec = compute_ae_decision(dec.ev_units, luma, &p120);
                assert!(dec.exposure_us <= p120.max_exposure_us);
            }
            let eff_ev = AeDecision::from_parts(dec.exposure_us, dec.gain_q8, dec.disp_boost_q8)
                .ev_units as u64;
            let final_luma = ((eff_ev * scene_flux_num) / scene_flux_den).min(255) as u8;
            assert!(
                final_luma.abs_diff(p120.target_luma) <= p120.deadband,
                "did not converge: luma={final_luma} dec={dec:?}"
            );
            // Deadband stability: next step is bit-identical.
            assert_eq!(p120.step_from_decision(dec, final_luma), dec);
            if expect_gain {
                assert!(dec.is_fps_clamped(&p120));
                assert!(dec.gain_q8 > 256);
            }
            if expect_disp {
                assert_eq!(dec.gain_q8, p120.max_gain_q8);
                assert!(dec.disp_boost_q8 > 256);
            } else {
                assert_eq!(dec.disp_boost_q8, 256);
            }
        }

        // 5. Degenerate / edge configs never divide by zero or panic.
        let degen = AeConfig {
            min_exposure_us: 0,
            max_exposure_us: 0,
            max_gain_q8: 0,
            max_disp_boost_q8: 0,
            target_luma: 128,
            deadband: 0,
            step_shift: 0,
            priority: AePriority::FpsFirst,
        };
        let d0 = degen.step(0, 0);
        assert_eq!(d0.exposure_us, 1);
        assert_eq!(d0.gain_q8, 256);
        assert_eq!(d0.disp_boost_q8, 256);
        let d_fps0 = AeConfig::for_fps(0).step(0, 0);
        assert!(d_fps0.exposure_us >= 100);

        // Stats wrappers smoke check.
        let stats = BayerStats {
            sum_r: 4000,
            sum_g: 8000,
            sum_b: 4000,
            count_r: 100,
            count_g: 200,
            count_b: 100,
            clipped_high: 0,
            min_luma: 40,
            max_luma: 40,
        };
        assert_eq!(p60.step_from_stats(2000, &stats), p60.step(2000, 40));
    }

    #[test]
    fn r8_otsu_threshold_image_matches_histogram_and_bimodal_oracle() {
        // Empty and flat images -> 0.
        assert_eq!(r8_otsu_threshold_image(&[], 0, 0, 0), 0);
        let flat = vec![120u8; 20 * 15];
        assert_eq!(r8_otsu_threshold_image(&flat, 20, 20, 15), 0);

        // Bimodal synthetic barcode/tag image with padded stride & odd width (43x29).
        let (w, h) = (43usize, 29usize);
        let stride = w + 7;
        let mut img = vec![0xEEu8; h * stride];
        for y in 0..h {
            for x in 0..w {
                let dark = ((x / 5) ^ (y / 4)) & 1 == 0;
                let jitter = ((x * 13 + y * 7) & 15) as u8;
                img[y * stride + x] = if dark { 32 + jitter } else { 200 + jitter };
            }
        }
        let thr = r8_otsu_threshold_image(&img, stride, w, h);
        let hist = r8_histogram_256(&img, stride, w, h);
        assert_eq!(thr, r8_otsu_threshold(&hist.bins));
        assert!(
            (47..=200).contains(&thr),
            "expected threshold separating dark (~40) and bright (~208) modes, got {thr}"
        );
    }

    #[test]
    fn uyvy_ae_stats_band_matches_oracle_awb_and_arbitrary_splits() {
        let mut x = 0x517C_C1B7_2722_0A95u64;
        let mut next_u8 = || -> u8 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        };

        for &(w, h, rstep, cstep, shadow_t, high_t) in &[
            (18usize, 13usize, 1usize, 1usize, 16u8, 240u8),
            (32, 19, 2, 1, 0, 255),
            (64, 25, 3, 2, 24, 230),
            (130, 17, 1, 4, 8, 248),
        ] {
            let pairs = w / 2;
            let stride = pairs + 5;
            let mut src = vec![0xDEADBEEFu32; h * stride];
            for y in 0..h {
                for p in 0..pairs {
                    let u = next_u8();
                    let y0 = next_u8();
                    let v = next_u8();
                    let y1 = next_u8();
                    src[y * stride + p] = u32::from_le_bytes([u, y0, v, y1]);
                }
            }

            // Naive reference oracle.
            let mut want = AeAwbStats::empty();
            for y in (0..h).step_by(rstep) {
                for p in (0..pairs).step_by(cstep) {
                    let [u, y0, v, y1] = src[y * stride + p].to_le_bytes();
                    want.sum_luma += u64::from(y0) + u64::from(y1);
                    want.sample_count += 2;
                    want.clipped_high += u32::from(y0 >= high_t) + u32::from(y1 >= high_t);
                    want.clipped_low += u32::from(y0 <= shadow_t) + u32::from(y1 <= shadow_t);
                    want.min_luma = want.min_luma.min(u32::from(y0)).min(u32::from(y1));
                    want.max_luma = want.max_luma.max(u32::from(y0)).max(u32::from(y1));
                    let y_avg = ((u32::from(y0) + u32::from(y1) + 1) >> 1) as i32;
                    let du = i32::from(u) - 128;
                    let dv = i32::from(v) - 128;
                    let r = (y_avg + ((359 * dv + 128) >> 8)).clamp(0, 255) as u64;
                    let g = (y_avg - ((88 * du + 183 * dv + 128) >> 8)).clamp(0, 255) as u64;
                    let b = (y_avg + ((454 * du + 128) >> 8)).clamp(0, 255) as u64;
                    want.sum_r += r * 2;
                    want.sum_g += g * 2;
                    want.sum_b += b * 2;
                }
            }

            let got = uyvy_ae_stats_band(&src, stride, w, h, 0..h, rstep, cstep, shadow_t, high_t);
            assert_eq!(
                got, want,
                "uyvy oracle mismatch {w}x{h} step=({rstep},{cstep})"
            );

            // 3-way arbitrary odd band split must merge bit-for-bit identically.
            let s1 = 3.min(h);
            let s2 = 11.min(h);
            let mut merged =
                uyvy_ae_stats_band(&src, stride, w, h, 0..s1, rstep, cstep, shadow_t, high_t);
            merged.merge(&uyvy_ae_stats_band(
                &src,
                stride,
                w,
                h,
                s1..s2,
                rstep,
                cstep,
                shadow_t,
                high_t,
            ));
            merged.merge(&uyvy_ae_stats_band(
                &src,
                stride,
                w,
                h,
                s2..h,
                rstep,
                cstep,
                shadow_t,
                high_t,
            ));
            assert_eq!(merged, want, "uyvy 3-way split mismatch");
        }

        // Gray-world AWB on neutral gray vs warm-tinted UYVY.
        let gray_word = u32::from_le_bytes([128, 120, 128, 120]);
        let gray = vec![gray_word; 16 * 8];
        let gs = uyvy_ae_stats_band(&gray, 16, 32, 8, 0..8, 1, 1, 10, 245);
        assert_eq!(gs.mean_luma(), 120);
        assert_eq!(gs.gray_world_gains_q8(128, 512), [256, 256, 256]);
        assert_eq!(gs.highlight_permille(), 0);
        assert_eq!(gs.shadow_permille(), 0);

        // Invalid / short inputs return empty cleanly without panicking.
        assert!(uyvy_ae_stats_band(&[], 0, 32, 8, 0..8, 1, 1, 10, 245).is_empty());
        assert!(uyvy_ae_stats_band(&gray[..10], 16, 32, 8, 0..8, 1, 1, 10, 245).is_empty());
        assert!(uyvy_ae_stats_band(&gray, 16, 1, 8, 0..8, 1, 1, 10, 245).is_empty());
        assert!(uyvy_ae_stats_band(&gray, 16, 32, 8, 4..4, 1, 1, 10, 245).is_empty());
    }

    #[test]
    fn bayer8_ae_awb_stats_band_matches_oracle_all_cfa_and_splits() {
        let mut x = 0xD1B5_4A32_D192_ED03u64;
        let mut next_u8 = || -> u8 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        };

        for pattern in PATTERNS {
            for &(w, h, step, shadow_t, high_t) in &[
                (6usize, 6usize, 1usize, 16u8, 240u8),
                (14, 11, 1, 0, 255),
                (34, 19, 1, 20, 235),
                (520, 8, 1, 10, 245), // > 128 word-pairs per row to exercise SWAR fold boundary
                (30, 18, 2, 12, 244),
                (42, 23, 3, 25, 225),
            ] {
                let row_words = w.div_ceil(4);
                let stride = row_words + 3;
                let mut raw = vec![0x5Au8; h * stride * 4];
                for y in 0..h {
                    for col in 0..w {
                        raw[y * stride * 4 + col] = next_u8();
                    }
                }
                let src_u32: Vec<u32> = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&c| u32::from_le_bytes(c))
                    .collect();

                // Naive Bayer quad oracle.
                let mut want = AeAwbStats::empty();
                let quads_x = w / 2;
                let quads_y = h / 2;
                for qy in (0..quads_y).step_by(step) {
                    let y = qy * 2;
                    for qx in (0..quads_x).step_by(step) {
                        let cx = qx * 2;
                        let te = u32::from(raw[y * stride * 4 + cx]);
                        let to = u32::from(raw[y * stride * 4 + cx + 1]);
                        let be = u32::from(raw[(y + 1) * stride * 4 + cx]);
                        let bo = u32::from(raw[(y + 1) * stride * 4 + cx + 1]);
                        let (r, g, b) = match pattern {
                            CfaOrder::Rggb => (te, (to + be + 1) >> 1, bo),
                            CfaOrder::Bggr => (bo, (to + be + 1) >> 1, te),
                            CfaOrder::Grbg => (to, (te + bo + 1) >> 1, be),
                            CfaOrder::Gbrg => (be, (te + bo + 1) >> 1, to),
                        };
                        let luma = (te + to + be + bo + 2) >> 2;
                        want.sum_luma += u64::from(luma);
                        want.sum_r += u64::from(r);
                        want.sum_g += u64::from(g);
                        want.sum_b += u64::from(b);
                        want.sample_count += 1;
                        want.clipped_high += u32::from(luma >= u32::from(high_t));
                        want.clipped_low += u32::from(luma <= u32::from(shadow_t));
                        want.min_luma = want.min_luma.min(luma);
                        want.max_luma = want.max_luma.max(luma);
                    }
                }

                let got = bayer8_ae_awb_stats_band(
                    &src_u32,
                    stride,
                    w,
                    h,
                    pattern,
                    0..h,
                    step,
                    shadow_t,
                    high_t,
                );
                assert_eq!(got, want, "bayer8 oracle {pattern:?} {w}x{h} step={step}");

                // 3-way arbitrary odd band split must match bit-for-bit.
                let s1 = 3.min(h);
                let s2 = 9.min(h);
                let mut merged = bayer8_ae_awb_stats_band(
                    &src_u32,
                    stride,
                    w,
                    h,
                    pattern,
                    0..s1,
                    step,
                    shadow_t,
                    high_t,
                );
                merged.merge(&bayer8_ae_awb_stats_band(
                    &src_u32,
                    stride,
                    w,
                    h,
                    pattern,
                    s1..s2,
                    step,
                    shadow_t,
                    high_t,
                ));
                merged.merge(&bayer8_ae_awb_stats_band(
                    &src_u32,
                    stride,
                    w,
                    h,
                    pattern,
                    s2..h,
                    step,
                    shadow_t,
                    high_t,
                ));
                assert_eq!(merged, want, "bayer8 split {pattern:?} {w}x{h} step={step}");
            }
        }

        // Invalid / short inputs return empty cleanly without panicking.
        assert!(
            bayer8_ae_awb_stats_band(&[], 0, 16, 16, CfaOrder::Rggb, 0..16, 1, 10, 245).is_empty()
        );
        let tiny = [0u32; 4];
        assert!(
            bayer8_ae_awb_stats_band(&tiny, 4, 16, 16, CfaOrder::Bggr, 0..16, 1, 10, 245)
                .is_empty()
        );
    }

    #[test]
    fn auto_exposure_controller_converges_hysteresis_highlights_and_clamps() {
        for priority in [AePriority::FpsFirst, AePriority::LowNoiseFirst] {
            let cfg = AutoExposureConfig {
                target_luma: 112,
                deadband: 6,
                hysteresis: 8,
                step_shift: 2,
                unlock_frames: 2,
                highlight_limit_permille: 50,
                min_exposure_us: 100,
                max_exposure_us: 15_500,
                min_gain_q8: 256,
                max_gain_q8: 2048,
                priority,
            };

            // Closed-loop dark-start convergence.
            let mut ctrl = AutoExposureController::new(cfg, 500, 256);
            let scene_ev_for_target = 18_000u64;
            let mut converged = false;
            for _ in 0..40 {
                let luma =
                    ((u64::from(ctrl.ev_units()) * 112) / scene_ev_for_target).min(255) as u8;
                let out = ctrl.update_luma(luma, 0);
                assert!((cfg.min_exposure_us..=cfg.max_exposure_us).contains(&out.exposure_us));
                assert!((cfg.min_gain_q8..=cfg.max_gain_q8).contains(&out.gain_q8));
                if out.ae_state == AeState::Converged {
                    converged = true;
                    break;
                }
            }
            assert!(converged, "{priority:?}: failed to converge from dark");

            // Hysteresis hold: perturbations inside deadband + hysteresis = +-14 hold Converged.
            let locked_exp = ctrl.exposure_us();
            let locked_gain = ctrl.gain_q8();
            for luma in [100u8, 124, 98, 126, 112] {
                let out = ctrl.update_luma(luma, 0);
                assert_eq!(out.ae_state, AeState::Converged);
                assert!(!out.changed);
                assert_eq!((out.exposure_us, out.gain_q8), (locked_exp, locked_gain));
            }

            // Single-frame spike outside exit band (+-14) holds due to unlock_frames=2,
            // then resets streak when back inside band.
            let spike1 = ctrl.update_luma(145, 0);
            assert_eq!(spike1.ae_state, AeState::Converged);
            assert!(!spike1.changed);
            let recover = ctrl.update_luma(115, 0);
            assert_eq!(recover.ae_state, AeState::Converged);

            // Two consecutive out-of-band frames unlock and step downward.
            let _ = ctrl.update_luma(160, 0);
            let unlock = ctrl.update_luma(160, 0);
            assert_eq!(unlock.ae_state, AeState::Searching);
            assert!(unlock.changed);
            assert!(
                unlock.ev_units
                    < AutoExposureController::new(cfg, locked_exp, locked_gain).ev_units()
            );

            // Highlight protection pulls EV down even when mean luma equals target.
            let mut hi_ctrl = AutoExposureController::new(cfg, 8_000, 512);
            let _ = hi_ctrl.update_luma(112, 0);
            assert_eq!(hi_ctrl.ae_state(), AeState::Converged);
            let before_ev = hi_ctrl.ev_units();
            let _ = hi_ctrl.update_luma(112, 120); // 12% highlights > 5% limit (frame 1)
            let hi_out = hi_ctrl.update_luma(112, 120); // frame 2 unlocks & pulls down
            assert!(hi_out.ev_units < before_ev);

            // Lower rail clamp (blazing bright).
            let mut min_ctrl = AutoExposureController::new(cfg, 100, 256);
            let min_out = min_ctrl.update_luma(250, 200);
            assert_eq!(min_out.ae_state, AeState::ClampedMin);
            assert_eq!((min_out.exposure_us, min_out.gain_q8), (100, 256));

            // Upper rail clamp (pitch black).
            let mut max_ctrl = AutoExposureController::new(cfg, 15_500, 2048);
            let max_out = max_ctrl.update_luma(0, 0);
            assert_eq!(max_out.ae_state, AeState::ClampedMax);
            assert_eq!((max_out.exposure_us, max_out.gain_q8), (15_500, 2048));

            // Empty stats are a safe no-op.
            let noop = max_ctrl.update(&AeAwbStats::empty());
            assert!(!noop.changed);
            assert_eq!(noop.ae_state, AeState::ClampedMax);
        }
    }

    #[test]
    fn uyvy_to_r8_decimated_band_matches_box_oracle_and_band_splits() {
        let mut x = 0x94D0_49BB_1331_11EBu64;
        let mut next_u8 = || -> u8 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        };

        for &(dst_w, dst_h, decim) in &[
            (4usize, 3usize, 2usize),
            (16, 11, 2),
            (64, 19, 2),
            (4, 3, 4),
            (20, 13, 4),
            (80, 17, 4),
        ] {
            let src_w = dst_w * decim;
            let src_h = dst_h * decim;
            let src_words = src_w / 2;
            let src_stride = src_words + 5;
            let dst_words = dst_w / 4;
            let dst_stride = dst_words + 3;

            let mut src_bytes = vec![0xA5u8; src_h * src_stride * 4];
            for y in 0..src_h {
                for p in 0..src_words {
                    let o = (y * src_stride + p) * 4;
                    src_bytes[o] = next_u8();
                    src_bytes[o + 1] = next_u8();
                    src_bytes[o + 2] = next_u8();
                    src_bytes[o + 3] = next_u8();
                }
            }
            let src_u32: Vec<u32> = src_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&c| u32::from_le_bytes(c))
                .collect();

            // Naive byte-level box-average oracle.
            let mut want = vec![0x5A5A5A5Au32; dst_h * dst_stride];
            let area = (decim * decim) as u32;
            for oy in 0..dst_h {
                for dw in 0..dst_words {
                    let mut packed = 0u32;
                    for k in 0..4 {
                        let ox = dw * 4 + k;
                        let mut sum = 0u32;
                        for dy in 0..decim {
                            let sy = oy * decim + dy;
                            for dx in 0..decim {
                                let sx = ox * decim + dx;
                                let mp = (sy * src_stride + (sx >> 1)) * 4;
                                sum += u32::from(src_bytes[mp + 1 + ((sx & 1) << 1)]);
                            }
                        }
                        let avg = (sum + area / 2) / area;
                        packed |= avg << (k * 8);
                    }
                    want[oy * dst_stride + dw] = packed;
                }
            }

            let mut got = vec![0x5A5A5A5Au32; dst_h * dst_stride];
            uyvy_to_r8_decimated_band(
                &src_u32,
                src_stride,
                &mut got,
                dst_stride,
                dst_w,
                decim,
                0..dst_h,
            );
            assert_eq!(got, want, "uyvy_to_r8_decim {decim}x {dst_w}x{dst_h}");

            // 3-way band split parity.
            let s1 = 1.min(dst_h);
            let s2 = (dst_h / 2).max(s1);
            let mut split = vec![0x5A5A5A5Au32; dst_h * dst_stride];
            let (b0, rest) = split.split_at_mut(s1 * dst_stride);
            let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
            uyvy_to_r8_decimated_band(&src_u32, src_stride, b0, dst_stride, dst_w, decim, 0..s1);
            uyvy_to_r8_decimated_band(&src_u32, src_stride, b1, dst_stride, dst_w, decim, s1..s2);
            uyvy_to_r8_decimated_band(
                &src_u32,
                src_stride,
                b2,
                dst_stride,
                dst_w,
                decim,
                s2..dst_h,
            );
            assert_eq!(
                split, want,
                "uyvy_to_r8_decim split {decim}x {dst_w}x{dst_h}"
            );
        }

        // Invalid parameters are safe no-ops.
        let mut guard = [0xCAFE_BABEu32; 8];
        uyvy_to_r8_decimated_band(&[0u32; 64], 8, &mut guard, 2, 8, 3, 0..2);
        uyvy_to_r8_decimated_band(&[0u32; 64], 8, &mut guard, 2, 6, 2, 0..2);
        uyvy_to_r8_decimated_band(&[0u32; 4], 8, &mut guard, 2, 8, 2, 0..2);
        assert_eq!(guard, [0xCAFE_BABEu32; 8]);
    }

    #[test]
    fn uyvy_to_rgb565_le_decimated_band_matches_bt601_box_oracle_and_splits() {
        let mut x = 0xA24B_AED4_963E_E407u64;
        let mut next_u8 = || -> u8 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        };

        for &(dst_w, dst_h, decim) in &[
            (2usize, 3usize, 2usize),
            (18, 11, 2),
            (64, 19, 2),
            (2, 3, 4),
            (22, 13, 4),
            (80, 17, 4),
        ] {
            let src_w = dst_w * decim;
            let src_h = dst_h * decim;
            let src_words = src_w / 2;
            let src_stride = src_words + 5;
            let dst_words = dst_w / 2;
            let dst_stride = dst_words + 3;

            let mut src_bytes = vec![0xA5u8; src_h * src_stride * 4];
            for y in 0..src_h {
                for p in 0..src_words {
                    let o = (y * src_stride + p) * 4;
                    src_bytes[o] = next_u8();
                    src_bytes[o + 1] = next_u8();
                    src_bytes[o + 2] = next_u8();
                    src_bytes[o + 3] = next_u8();
                }
            }
            let src_u32: Vec<u32> = src_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&c| u32::from_le_bytes(c))
                .collect();

            // Naive byte-level BT.601 box-average oracle.
            let mut want = vec![0x5A5A5A5Au32; dst_h * dst_stride];
            let y_area = (decim * decim) as u32;
            let uv_area = (decim * (decim / 2)) as u32;
            for oy in 0..dst_h {
                for dw in 0..dst_words {
                    let mut p = [0u32; 2];
                    for (k, slot) in p.iter_mut().enumerate() {
                        let ox = dw * 2 + k;
                        let (mut y_sum, mut u_sum, mut v_sum) = (0u32, 0u32, 0u32);
                        for dy in 0..decim {
                            let sy = oy * decim + dy;
                            for mp_dx in 0..(decim / 2) {
                                let mp_x = ox * (decim / 2) + mp_dx;
                                let o = (sy * src_stride + mp_x) * 4;
                                u_sum += u32::from(src_bytes[o]);
                                y_sum += u32::from(src_bytes[o + 1]) + u32::from(src_bytes[o + 3]);
                                v_sum += u32::from(src_bytes[o + 2]);
                            }
                        }
                        let y_avg = (y_sum + y_area / 2) / y_area;
                        let u_avg = (u_sum + uv_area / 2) / uv_area;
                        let v_avg = (v_sum + uv_area / 2) / uv_area;
                        *slot = bt601_yuv_to_rgb565_le(y_avg, u_avg, v_avg);
                    }
                    want[oy * dst_stride + dw] = p[0] | (p[1] << 16);
                }
            }

            let mut got = vec![0x5A5A5A5Au32; dst_h * dst_stride];
            uyvy_to_rgb565_le_decimated_band(
                &src_u32,
                src_stride,
                &mut got,
                dst_stride,
                dst_w,
                decim,
                0..dst_h,
            );
            assert_eq!(
                got, want,
                "uyvy_to_rgb565_le_decim {decim}x {dst_w}x{dst_h}"
            );

            // 3-way band split parity.
            let s1 = 1.min(dst_h);
            let s2 = (dst_h / 2).max(s1);
            let mut split = vec![0x5A5A5A5Au32; dst_h * dst_stride];
            let (b0, rest) = split.split_at_mut(s1 * dst_stride);
            let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
            uyvy_to_rgb565_le_decimated_band(
                &src_u32,
                src_stride,
                b0,
                dst_stride,
                dst_w,
                decim,
                0..s1,
            );
            uyvy_to_rgb565_le_decimated_band(
                &src_u32,
                src_stride,
                b1,
                dst_stride,
                dst_w,
                decim,
                s1..s2,
            );
            uyvy_to_rgb565_le_decimated_band(
                &src_u32,
                src_stride,
                b2,
                dst_stride,
                dst_w,
                decim,
                s2..dst_h,
            );
            assert_eq!(
                split, want,
                "uyvy_to_rgb565_le_decim split {decim}x {dst_w}x{dst_h}"
            );
        }

        // Invalid parameters are safe no-ops.
        let mut guard = [0xCAFE_BABEu32; 8];
        uyvy_to_rgb565_le_decimated_band(&[0u32; 64], 8, &mut guard, 4, 8, 3, 0..2);
        uyvy_to_rgb565_le_decimated_band(&[0u32; 64], 8, &mut guard, 4, 7, 2, 0..2);
        uyvy_to_rgb565_le_decimated_band(&[0u32; 4], 8, &mut guard, 4, 8, 2, 0..2);
        assert_eq!(guard, [0xCAFE_BABEu32; 8]);
    }

    #[test]
    fn frame_health_uyvy_and_r8_detect_all_faults_and_merge_bit_exact() {
        let (w, h) = (64usize, 48usize);
        let uyvy_pairs = w / 2;
        let uyvy_stride = uyvy_pairs + 5;
        let r8_words = w / 4;
        let r8_stride = r8_words + 3;

        // 1. All-zero buffer -> BlankZero (both UYVY and R8).
        let zero_uyvy = vec![0u32; h * uyvy_stride];
        let s = uyvy_frame_health_band(&zero_uyvy, uyvy_stride, w, h, 0..h, 2, 2);
        assert_eq!(s.classify(), FrameHealthVerdict::BlankZero);
        assert_eq!(s.zero_word_permille(), 1000);
        let zero_r8 = vec![0u32; h * r8_stride];
        let sr = r8_frame_health_band(&zero_r8, r8_stride, w, h, 0..h, 2, 2);
        assert_eq!(sr.classify(), FrameHealthVerdict::BlankZero);
        assert_eq!(sr.zero_word_permille(), 1000);

        // 2. Near-zero U/V chroma (U < 16 && V < 16) with non-zero luma -> GreenStall.
        let mut green_uyvy = vec![0u32; h * uyvy_stride];
        for y in 0..h {
            for p in 0..uyvy_pairs {
                let y0 = ((p * 5 + y * 3) & 0x7F) as u8 + 40;
                let y1 = y0.saturating_add(10);
                green_uyvy[y * uyvy_stride + p] = u32::from_le_bytes([4, y0, 8, y1]);
            }
        }
        let sg = uyvy_frame_health_band(&green_uyvy, uyvy_stride, w, h, 0..h, 1, 1);
        assert_eq!(sg.classify(), FrameHealthVerdict::GreenStall);
        assert_eq!(sg.green_uv_permille(), 1000);
        assert_eq!(sg.zero_word_count, 0);

        // 3. 0x5A sentinel & flat gray -> FlatConstant (both UYVY and R8).
        let sentinel_uyvy = vec![0x5A5A_5A5Au32; h * uyvy_stride];
        assert_eq!(
            uyvy_frame_health_band(&sentinel_uyvy, uyvy_stride, w, h, 0..h, 2, 2).classify(),
            FrameHealthVerdict::FlatConstant
        );
        let sentinel_r8 = vec![0x5A5A_5A5Au32; h * r8_stride];
        assert_eq!(
            r8_frame_health_band(&sentinel_r8, r8_stride, w, h, 0..h, 2, 2).classify(),
            FrameHealthVerdict::FlatConstant
        );
        let flat_gray_uyvy = vec![u32::from_le_bytes([128, 120, 128, 121]); h * uyvy_stride];
        assert_eq!(
            uyvy_frame_health_band(&flat_gray_uyvy, uyvy_stride, w, h, 0..h, 1, 1).classify(),
            FrameHealthVerdict::FlatConstant
        );

        // 4. Synthetic vertical color bars (high horizontal contrast, zero vertical delta) -> VerticalBarsStatic.
        let mut bars_uyvy = vec![0u32; h * uyvy_stride];
        let mut bars_r8 = vec![0u32; h * r8_stride];
        let bar_luma = [235u8, 210, 170, 145, 106, 81, 41, 16];
        for y in 0..h {
            for p in 0..uyvy_pairs {
                let b = bar_luma[(p * 8) / uyvy_pairs];
                bars_uyvy[y * uyvy_stride + p] = u32::from_le_bytes([128, b, 128, b]);
            }
            for wi in 0..r8_words {
                let b = bar_luma[(wi * 8) / r8_words];
                bars_r8[y * r8_stride + wi] = u32::from_le_bytes([b, b, b, b]);
            }
        }
        let sb_u = uyvy_frame_health_band(&bars_uyvy, uyvy_stride, w, h, 0..h, 2, 1);
        assert_eq!(sb_u.classify(), FrameHealthVerdict::VerticalBarsStatic);
        assert_eq!(sb_u.vertical_diff_sum, 0);
        assert!(sb_u.luma_span() >= 200);
        let sb_r = r8_frame_health_band(&bars_r8, r8_stride, w, h, 0..h, 2, 1);
        assert_eq!(sb_r.classify(), FrameHealthVerdict::VerticalBarsStatic);
        assert_eq!(sb_r.vertical_diff_sum, 0);

        // 5. Realistic textured scene -> Healthy + exact 3-way odd band split parity!
        let mut real_uyvy = vec![0xDEADBEEFu32; h * uyvy_stride];
        let mut real_r8 = vec![0xDEADBEEFu32; h * r8_stride];
        for y in 0..h {
            for p in 0..uyvy_pairs {
                let x0 = p * 2;
                let y0 = ((x0 * 140 / w) + (y * 90 / h) + 12 + (((x0 ^ y) & 7) * 2)) as u8;
                let y1 =
                    (((x0 + 1) * 140 / w) + (y * 90 / h) + 12 + ((((x0 + 1) ^ y) & 7) * 2)) as u8;
                let u = (96 + (x0 * 64 / w)) as u8;
                let v = (96 + (y * 64 / h)) as u8;
                real_uyvy[y * uyvy_stride + p] = u32::from_le_bytes([u, y0, v, y1]);
            }
            for wi in 0..r8_words {
                let mut px = [0u8; 4];
                for (k, slot) in px.iter_mut().enumerate() {
                    let x = wi * 4 + k;
                    *slot = ((x * 140 / w) + (y * 90 / h) + 12 + (((x ^ y) & 7) * 2)) as u8;
                }
                real_r8[y * r8_stride + wi] = u32::from_le_bytes(px);
            }
        }
        for &(rstep, cstep) in &[(1usize, 1usize), (2, 2), (3, 2), (4, 3)] {
            let full_u = uyvy_frame_health_band(&real_uyvy, uyvy_stride, w, h, 0..h, rstep, cstep);
            assert_eq!(full_u.classify(), FrameHealthVerdict::Healthy);
            let mut split_u =
                uyvy_frame_health_band(&real_uyvy, uyvy_stride, w, h, 0..13, rstep, cstep);
            split_u.merge(&uyvy_frame_health_band(
                &real_uyvy,
                uyvy_stride,
                w,
                h,
                13..31,
                rstep,
                cstep,
            ));
            split_u.merge(&uyvy_frame_health_band(
                &real_uyvy,
                uyvy_stride,
                w,
                h,
                31..h,
                rstep,
                cstep,
            ));
            assert_eq!(
                split_u, full_u,
                "uyvy health 3-way split step=({rstep},{cstep})"
            );

            let full_r = r8_frame_health_band(&real_r8, r8_stride, w, h, 0..h, rstep, cstep);
            assert_eq!(full_r.classify(), FrameHealthVerdict::Healthy);
            let mut split_r = r8_frame_health_band(&real_r8, r8_stride, w, h, 0..13, rstep, cstep);
            split_r.merge(&r8_frame_health_band(
                &real_r8,
                r8_stride,
                w,
                h,
                13..31,
                rstep,
                cstep,
            ));
            split_r.merge(&r8_frame_health_band(
                &real_r8,
                r8_stride,
                w,
                h,
                31..h,
                rstep,
                cstep,
            ));
            assert_eq!(
                split_r, full_r,
                "r8 health 3-way split step=({rstep},{cstep})"
            );
        }

        // 6. Empty / invalid inputs return empty -> BlankZero without panicking.
        assert_eq!(
            uyvy_frame_health_band(&[], 0, 64, 48, 0..48, 2, 2).classify(),
            FrameHealthVerdict::BlankZero
        );
        assert_eq!(
            r8_frame_health_band(&[], 0, 64, 48, 0..48, 2, 2).classify(),
            FrameHealthVerdict::BlankZero
        );
    }

    #[test]
    fn rgb565_le_frame_health_band_detects_all_faults_and_merges_bit_exact() {
        let (w, h) = (64usize, 48usize);
        let pairs = w / 2;
        let stride = pairs + 4;
        let pack = |r: u8, g: u8, b: u8| -> u16 {
            ((u16::from(r) >> 3) << 11) | ((u16::from(g) >> 2) << 5) | (u16::from(b) >> 3)
        };

        // 1. All-zero -> BlankZero.
        let zeros = vec![0u32; h * stride];
        let sz = rgb565_le_frame_health_band(&zeros, stride, w, h, 0..h, 2, 2);
        assert_eq!(sz.classify(), FrameHealthVerdict::BlankZero);
        assert_eq!(sz.zero_word_permille(), 1000);

        // 2. Pure green (R==0 && B==0 && G>0) -> GreenStall.
        let mut greens = vec![0u32; h * stride];
        for y in 0..h {
            for p in 0..pairs {
                let g0 = (((p * 7 + y * 5) & 0x7F) as u8).saturating_add(40);
                let g1 = g0.saturating_add(20);
                let p0 = pack(0, g0, 0) as u32;
                let p1 = pack(0, g1, 0) as u32;
                greens[y * stride + p] = p0 | (p1 << 16);
            }
        }
        let sg = rgb565_le_frame_health_band(&greens, stride, w, h, 0..h, 1, 1);
        assert_eq!(sg.classify(), FrameHealthVerdict::GreenStall);
        assert_eq!(sg.green_uv_permille(), 1000);

        // 3. Flat constant color -> FlatConstant.
        let px = pack(120, 120, 120) as u32;
        let flat = vec![px | (px << 16); h * stride];
        assert_eq!(
            rgb565_le_frame_health_band(&flat, stride, w, h, 0..h, 2, 2).classify(),
            FrameHealthVerdict::FlatConstant
        );

        // 4. Vertical color bars -> VerticalBarsStatic.
        let mut bars = vec![0u32; h * stride];
        let cols = [
            pack(240, 240, 240),
            pack(240, 240, 0),
            pack(0, 240, 240),
            pack(240, 0, 240),
            pack(240, 0, 0),
            pack(0, 0, 240),
            pack(80, 80, 80),
            pack(16, 16, 16),
        ];
        for y in 0..h {
            for p in 0..pairs {
                let c = cols[(p * 8) / pairs] as u32;
                bars[y * stride + p] = c | (c << 16);
            }
        }
        let sb = rgb565_le_frame_health_band(&bars, stride, w, h, 0..h, 2, 1);
        assert_eq!(sb.classify(), FrameHealthVerdict::VerticalBarsStatic);
        assert_eq!(sb.vertical_diff_sum, 0);

        // 5. Textured scene -> Healthy + bit-exact 3-way odd band split parity.
        let mut scene = vec![0xDEADBEEFu32; h * stride];
        for y in 0..h {
            for p in 0..pairs {
                let x0 = p * 2;
                let p0 = pack(
                    ((x0 * 220) / w) as u8,
                    ((y * 220) / h) as u8,
                    (((x0 ^ y) & 15) * 16) as u8,
                ) as u32;
                let p1 = pack(
                    (((x0 + 1) * 220) / w) as u8,
                    ((y * 220) / h) as u8,
                    ((((x0 + 1) ^ y) & 15) * 16) as u8,
                ) as u32;
                scene[y * stride + p] = p0 | (p1 << 16);
            }
        }
        for &(rstep, cstep) in &[(1usize, 1usize), (2, 2), (3, 2)] {
            let full = rgb565_le_frame_health_band(&scene, stride, w, h, 0..h, rstep, cstep);
            assert_eq!(full.classify(), FrameHealthVerdict::Healthy);
            let mut merged = rgb565_le_frame_health_band(&scene, stride, w, h, 0..11, rstep, cstep);
            merged.merge(&rgb565_le_frame_health_band(
                &scene,
                stride,
                w,
                h,
                11..29,
                rstep,
                cstep,
            ));
            merged.merge(&rgb565_le_frame_health_band(
                &scene,
                stride,
                w,
                h,
                29..h,
                rstep,
                cstep,
            ));
            assert_eq!(merged, full, "rgb565 health 3-way split ({rstep},{cstep})");
        }
        assert_eq!(
            rgb565_le_frame_health_band(&[], 0, w, h, 0..h, 2, 2).classify(),
            FrameHealthVerdict::BlankZero
        );
    }

    #[test]
    fn uyvy_to_rgb565_le_roi_scale_band_identity_zoom_downscale_and_splits() {
        let (sw, sh) = (64usize, 48usize);
        let src_words = sw / 2;
        let src_stride = src_words + 5;
        let mut src = vec![0xDEADBEEFu32; sh * src_stride];
        for y in 0..sh {
            for p in 0..src_words {
                let x0 = p * 2;
                let y0 = ((x0 * 180 / sw) + (y * 60 / sh) + 8) as u8;
                let y1 = (((x0 + 1) * 180 / sw) + (y * 60 / sh) + 8) as u8;
                let u = (64 + (x0 * 120 / sw)) as u8;
                let v = (64 + (y * 120 / sh)) as u8;
                src[y * src_stride + p] = u32::from_le_bytes([u, y0, v, y1]);
            }
        }

        // 1. 1:1 identity crop matches direct BT.601 conversion bit-for-bit in both Nearest & Bilinear.
        let (rx, ry, rw, rh) = (12usize, 8usize, 24usize, 18usize);
        let dst_words = rw / 2;
        let dst_stride = dst_words + 3;
        let mut want_id = vec![0x5A5A_5A5Au32; rh * dst_stride];
        for oy in 0..rh {
            for dw in 0..dst_words {
                let srow = &src[(ry + oy) * src_stride..(ry + oy) * src_stride + src_words];
                let (y0, u0, v0) = sample_uyvy_u32_px(srow, rx + dw * 2);
                let (y1, u1, v1) = sample_uyvy_u32_px(srow, rx + dw * 2 + 1);
                want_id[oy * dst_stride + dw] =
                    bt601_yuv_to_rgb565_le(y0, u0, v0) | (bt601_yuv_to_rgb565_le(y1, u1, v1) << 16);
            }
        }
        for mode in [RoiScaleMode::Nearest, RoiScaleMode::Bilinear] {
            let mut got = vec![0x5A5A_5A5Au32; rh * dst_stride];
            uyvy_to_rgb565_le_roi_scale_band(
                &src,
                src_stride,
                sw,
                sh,
                rx,
                ry,
                rw,
                rh,
                &mut got,
                dst_stride,
                rw,
                rh,
                0..rh,
                mode,
            );
            assert_eq!(got, want_id, "identity ROI mismatch {mode:?}");
        }

        // 2. Constant-color preservation across arbitrary zoom-in & downscale ratios.
        let const_w = u32::from_le_bytes([100, 140, 160, 140]);
        let const_src = vec![const_w; sh * src_stride];
        let want_px = bt601_yuv_to_rgb565_le(140, 100, 160);
        let want_word = want_px | (want_px << 16);
        for mode in [RoiScaleMode::Nearest, RoiScaleMode::Bilinear] {
            for &(dw, dh) in &[(10usize, 7usize), (48, 35)] {
                let dwords = dw / 2;
                let mut out = vec![0u32; dh * dwords];
                uyvy_to_rgb565_le_roi_scale_band(
                    &const_src,
                    src_stride,
                    sw,
                    sh,
                    7,
                    5,
                    19,
                    13,
                    &mut out,
                    dwords,
                    dw,
                    dh,
                    0..dh,
                    mode,
                );
                assert!(
                    out.iter().all(|&w| w == want_word),
                    "constant color drift {mode:?} {dw}x{dh}"
                );
            }
        }

        // 3. 3-way arbitrary band-split bit-exact parity for both zoom-in and downscale.
        for mode in [RoiScaleMode::Nearest, RoiScaleMode::Bilinear] {
            for &(roi, dst) in &[
                ((10usize, 7usize, 20usize, 15usize), (40usize, 31usize)),
                ((4, 3, 52, 41), (26, 19)),
            ] {
                let (rx, ry, rw, rh) = roi;
                let (dw, dh) = dst;
                let dwords = dw / 2;
                let dstride = dwords + 2;
                let mut full = vec![0xA5A5_A5A5u32; dh * dstride];
                uyvy_to_rgb565_le_roi_scale_band(
                    &src,
                    src_stride,
                    sw,
                    sh,
                    rx,
                    ry,
                    rw,
                    rh,
                    &mut full,
                    dstride,
                    dw,
                    dh,
                    0..dh,
                    mode,
                );
                let s1 = 5;
                let s2 = 13;
                let mut split = vec![0xA5A5_A5A5u32; dh * dstride];
                let (b0, rest) = split.split_at_mut(s1 * dstride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * dstride);
                uyvy_to_rgb565_le_roi_scale_band(
                    &src,
                    src_stride,
                    sw,
                    sh,
                    rx,
                    ry,
                    rw,
                    rh,
                    b0,
                    dstride,
                    dw,
                    dh,
                    0..s1,
                    mode,
                );
                uyvy_to_rgb565_le_roi_scale_band(
                    &src,
                    src_stride,
                    sw,
                    sh,
                    rx,
                    ry,
                    rw,
                    rh,
                    b1,
                    dstride,
                    dw,
                    dh,
                    s1..s2,
                    mode,
                );
                uyvy_to_rgb565_le_roi_scale_band(
                    &src,
                    src_stride,
                    sw,
                    sh,
                    rx,
                    ry,
                    rw,
                    rh,
                    b2,
                    dstride,
                    dw,
                    dh,
                    s2..dh,
                    mode,
                );
                assert_eq!(split, full, "roi scale split {mode:?} {roi:?}->{dst:?}");
            }
        }

        // 4. Out-of-bounds ROI and invalid params are safe no-ops.
        let mut guard = [0xCAFE_BABEu32; 8];
        uyvy_to_rgb565_le_roi_scale_band(
            &src,
            src_stride,
            sw,
            sh,
            60,
            0,
            10,
            10,
            &mut guard,
            4,
            8,
            2,
            0..2,
            RoiScaleMode::Bilinear,
        );
        uyvy_to_rgb565_le_roi_scale_band(
            &src,
            src_stride,
            sw,
            sh,
            0,
            0,
            10,
            10,
            &mut guard,
            4,
            7,
            2,
            0..2,
            RoiScaleMode::Nearest,
        );
        assert_eq!(guard, [0xCAFE_BABEu32; 8]);
    }

    #[test]
    fn uyvy_to_btc4_decimated_band_matches_oracles_and_splits() {
        // 1. Exhaustive Q18 /25 rounding identity for every possible 5x5 sum in 0..=6375.
        for sum in 0u32..=6375 {
            assert_eq!(
                (sum * 10_486 + 131_072) >> 18,
                (sum + 12) / 25,
                "q18 /25 mismatch at sum={sum}"
            );
        }

        // Helper: deterministic UYVY frame with padded stride.
        let make_uyvy = |w: usize, h: usize, pad_words: usize| -> (Vec<u32>, usize) {
            let words = w / 2;
            let stride = words + pad_words;
            let mut buf = vec![0xDEAD_BEEFu32; h * stride];
            for y in 0..h {
                for wx in 0..words {
                    let x0 = wx * 2;
                    let x1 = x0 + 1;
                    let y0 = ((x0 * 7 + y * 11 + ((x0 ^ y) & 31) * 3) & 0xFF) as u32;
                    let y1 = ((x1 * 7 + y * 11 + ((x1 ^ y) & 31) * 3) & 0xFF) as u32;
                    let u = ((x0 * 3 + y * 5 + 40) & 0xFF) as u32;
                    let v = ((x0 * 5 + y * 2 + 120) & 0xFF) as u32;
                    buf[y * stride + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }
            (buf, stride)
        };

        let blocks_u32_to_bytes = |v: &[u32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.len() * 4);
            for &w in v {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        // 2. Exact 1x, 2x, 4x, 5x box-decimation parity with two-pass R8 + Btc4x4 oracle,
        //    plus arbitrary 3-way band-split parity.
        let cases: &[(usize, usize, usize, usize)] = &[
            (16, 12, 16, 12),  // 1x
            (32, 24, 16, 12),  // 2x
            (64, 48, 16, 12),  // 4x
            (120, 80, 24, 16), // 5x (same aspect/scale as 1280x960 -> 256x192)
            (48, 36, 20, 16),  // general Q16 aligned
            (40, 30, 13, 11),  // general Q16 non-multiple-of-4
        ];

        for &(sw, sh, dw, dh) in cases {
            let (src, sstride) = make_uyvy(sw, sh, 3);
            let bx = dw.div_ceil(4);
            let by = dh.div_ceil(4);

            // Build reference R8 frame matching each path's definition.
            let mut ref_r8 = vec![0u8; dw * dh];
            let aligned4 = (dw & 3) == 0 && (dh & 3) == 0;
            if aligned4 && sw == dw && sh == dh {
                for y in 0..dh {
                    for x in 0..dw {
                        let w = src[y * sstride + x / 2];
                        ref_r8[y * dw + x] = if (x & 1) == 0 {
                            ((w >> 8) & 0xFF) as u8
                        } else {
                            (w >> 24) as u8
                        };
                    }
                }
            } else if aligned4 && sw == dw * 2 && sh == dh * 2 {
                let mut r8_u32 = vec![0u32; (dw / 4) * dh];
                uyvy_to_r8_decimated_band(&src, sstride, &mut r8_u32, dw / 4, dw, 2, 0..dh);
                ref_r8 = blocks_u32_to_bytes(&r8_u32);
            } else if aligned4 && sw == dw * 4 && sh == dh * 4 {
                let mut r8_u32 = vec![0u32; (dw / 4) * dh];
                uyvy_to_r8_decimated_band(&src, sstride, &mut r8_u32, dw / 4, dw, 4, 0..dh);
                ref_r8 = blocks_u32_to_bytes(&r8_u32);
            } else if aligned4 && sw == dw * 5 && sh == dh * 5 {
                for oy in 0..dh {
                    for ox in 0..dw {
                        let mut sum = 0u32;
                        for dy in 0..5 {
                            for dx in 0..5 {
                                let sx = ox * 5 + dx;
                                let sy = oy * 5 + dy;
                                let w = src[sy * sstride + sx / 2];
                                sum += if (sx & 1) == 0 {
                                    (w >> 8) & 0xFF
                                } else {
                                    w >> 24
                                };
                            }
                        }
                        ref_r8[oy * dw + ox] = ((sum + 12) / 25) as u8;
                    }
                }
            } else {
                let step_x = ((sw as u32) << 16) / (dw as u32);
                let step_y = ((sh as u32) << 16) / (dh as u32);
                for oy in 0..dh {
                    let sy = (((oy as u32 * step_y + (step_y >> 1)) >> 16) as usize).min(sh - 1);
                    for ox in 0..dw {
                        let sx =
                            (((ox as u32 * step_x + (step_x >> 1)) >> 16) as usize).min(sw - 1);
                        let w = src[sy * sstride + sx / 2];
                        ref_r8[oy * dw + ox] = if (sx & 1) == 0 {
                            ((w >> 8) & 0xFF) as u8
                        } else {
                            (w >> 24) as u8
                        };
                    }
                }
            }

            let mut want_bytes = vec![0u8; bx * 4 * by];
            crate::mcu::encode_r8_btc4x4_band(&ref_r8, dw, dw, dh, &mut want_bytes, bx * 4, 0..by);

            let mut got_u32 = vec![0xAAAA_5555u32; bx * by];
            uyvy_to_btc4_decimated_band(&src, sstride, sw, sh, dw, dh, 0..by, &mut got_u32);
            assert_eq!(
                blocks_u32_to_bytes(&got_u32),
                want_bytes,
                "uyvy_to_btc4 {sw}x{sh}->{dw}x{dh}"
            );

            // 3-way uneven band split parity.
            if by >= 3 {
                let s1 = 1;
                let s2 = by - 1;
                let mut split_u32 = vec![0u32; bx * by];
                let (b0, rest) = split_u32.split_at_mut(s1 * bx);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * bx);
                uyvy_to_btc4_decimated_band(&src, sstride, sw, sh, dw, dh, 0..s1, b0);
                uyvy_to_btc4_decimated_band(&src, sstride, sw, sh, dw, dh, s1..s2, b1);
                uyvy_to_btc4_decimated_band(&src, sstride, sw, sh, dw, dh, s2..by, b2);
                assert_eq!(split_u32, got_u32, "band split {sw}x{sh}->{dw}x{dh}");
            }
        }

        // 3. Sharp two-tone fiducial pattern round-trips losslessly (0 error) through
        //    UYVY -> BTC4 -> R8 at 1x and 5x.
        let (dw, dh) = (16usize, 12usize);
        let (sw, sh) = (dw * 5, dh * 5);
        let sstride = sw / 2;
        let mut two_tone = vec![0u32; sh * sstride];
        for sy in 0..sh {
            let oy = sy / 5;
            for wx in 0..sstride {
                let ox0 = (wx * 2) / 5;
                let ox1 = (wx * 2 + 1) / 5;
                let y0 = if ((ox0 + oy) & 1) == 0 { 24u32 } else { 232u32 };
                let y1 = if ((ox1 + oy) & 1) == 0 { 24u32 } else { 232u32 };
                two_tone[sy * sstride + wx] = 128 | (y0 << 8) | (128 << 16) | (y1 << 24);
            }
        }
        let mut btc = vec![0u32; (dw / 4) * (dh / 4)];
        uyvy_to_btc4_decimated_band(&two_tone, sstride, sw, sh, dw, dh, 0..(dh / 4), &mut btc);
        let mut r8_dec = vec![0u32; (dw / 4) * dh];
        btc4_to_r8_band(&btc, dw / 4, dw, dh, 0..(dh / 4), &mut r8_dec, dw / 4);
        let r8_bytes = blocks_u32_to_bytes(&r8_dec);
        for oy in 0..dh {
            for ox in 0..dw {
                let expected = if ((ox + oy) & 1) == 0 { 24u8 } else { 232u8 };
                assert_eq!(
                    r8_bytes[oy * dw + ox],
                    expected,
                    "two-tone lossless mismatch at ({ox},{oy})"
                );
            }
        }

        // 4. Invalid inputs are safe no-ops.
        let mut guard = [0xFACE_B00Cu32; 8];
        let dummy = [0u32; 32];
        uyvy_to_btc4_decimated_band(&dummy, 4, 7, 4, 4, 4, 0..1, &mut guard);
        uyvy_to_btc4_decimated_band(&dummy, 4, 8, 4, 4, 4, 0..2, &mut guard);
        uyvy_to_btc4_decimated_band(&dummy, 4, 8, 4, 16, 16, 0..4, &mut guard);
        assert_eq!(guard, [0xFACE_B00Cu32; 8]);
    }

    #[test]
    fn btc4_to_r8_and_rgb565_le_bands_match_oracles_and_splits() {
        let u32s_to_bytes = |v: &[u32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.len() * 4);
            for &w in v {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        // Test full multiple-of-4 heights and partial bottom block rows (rem_h = 1, 2, 3),
        // with padded source and destination strides.
        for &(w, h) in &[
            (4usize, 1usize),
            (8, 2),
            (12, 3),
            (16, 4),
            (16, 5),
            (24, 13),
            (32, 19),
        ] {
            let bx = w / 4;
            let by = h.div_ceil(4);
            let src_stride = bx + 2;
            let mut src_blks_u32 = vec![0xDEAD_BEEFu32; by * src_stride];
            let mut src_blks_bytes = vec![0u8; by * src_stride * 4];
            for r in 0..by {
                for c in 0..bx {
                    let lo = ((r * 23 + c * 17 + 11) & 0xFF) as u32;
                    let hi = (lo + 37 + c as u32 * 13) & 0xFF;
                    let mask = ((r * 0x1357 + c * 0x2469 + 0xA55A) & 0xFFFF) as u32;
                    let word = lo | (hi << 8) | (mask << 16);
                    let idx = r * src_stride + c;
                    src_blks_u32[idx] = word;
                    src_blks_bytes[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_le_bytes());
                }
            }

            // --- BTC4 -> R8 ---
            let r8_stride = bx + 1;
            let mut want_r8 = vec![0x5Au8; h * r8_stride * 4];
            crate::mcu::decode_r8_btc4x4_band(
                &src_blks_bytes,
                src_stride * 4,
                w,
                h,
                &mut want_r8,
                r8_stride * 4,
                0..by,
            );
            let mut got_r8_u32 = vec![0x5A5A_5A5Au32; h * r8_stride];
            btc4_to_r8_band(
                &src_blks_u32,
                src_stride,
                w,
                h,
                0..by,
                &mut got_r8_u32,
                r8_stride,
            );
            assert_eq!(u32s_to_bytes(&got_r8_u32), want_r8, "btc4_to_r8 {w}x{h}");

            // Tight last-row destination length (no trailing padding on row h-1).
            let tight_r8_len = (h - 1) * r8_stride + bx;
            let mut tight_r8 = vec![0x5A5A_5A5Au32; tight_r8_len];
            btc4_to_r8_band(
                &src_blks_u32,
                src_stride,
                w,
                h,
                0..by,
                &mut tight_r8,
                r8_stride,
            );
            assert_eq!(tight_r8, got_r8_u32[..tight_r8_len], "tight r8 {w}x{h}");

            // --- BTC4 -> RGB565 LE ---
            let rgb_words = w / 2;
            let rgb_stride = rgb_words + 2;
            let mut want_rgb = vec![0x3Cu8; h * rgb_stride * 4];
            crate::mcu::decode_btc4x4_to_rgb565_le_band(
                &src_blks_bytes,
                src_stride * 4,
                w,
                h,
                &mut want_rgb,
                rgb_stride * 4,
                0..by,
            );
            let mut got_rgb_u32 = vec![0x3C3C_3C3Cu32; h * rgb_stride];
            btc4_to_rgb565_le_band(
                &src_blks_u32,
                src_stride,
                w,
                h,
                0..by,
                &mut got_rgb_u32,
                rgb_stride,
            );
            assert_eq!(
                u32s_to_bytes(&got_rgb_u32),
                want_rgb,
                "btc4_to_rgb565_le {w}x{h}"
            );

            let tight_rgb_len = (h - 1) * rgb_stride + rgb_words;
            let mut tight_rgb = vec![0x3C3C_3C3Cu32; tight_rgb_len];
            btc4_to_rgb565_le_band(
                &src_blks_u32,
                src_stride,
                w,
                h,
                0..by,
                &mut tight_rgb,
                rgb_stride,
            );
            assert_eq!(tight_rgb, got_rgb_u32[..tight_rgb_len], "tight rgb {w}x{h}");

            // 3-way band split parity for both decoders.
            if by >= 3 {
                let s1 = 1;
                let s2 = by - 1;
                let mut sp_r8 = vec![0x5A5A_5A5Au32; h * r8_stride];
                let (b0, rest) = sp_r8.split_at_mut(s1 * 4 * r8_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * 4 * r8_stride);
                btc4_to_r8_band(&src_blks_u32, src_stride, w, h, 0..s1, b0, r8_stride);
                btc4_to_r8_band(&src_blks_u32, src_stride, w, h, s1..s2, b1, r8_stride);
                btc4_to_r8_band(&src_blks_u32, src_stride, w, h, s2..by, b2, r8_stride);
                assert_eq!(sp_r8, got_r8_u32, "btc4_to_r8 split {w}x{h}");

                let mut sp_rgb = vec![0x3C3C_3C3Cu32; h * rgb_stride];
                let (c0, rest) = sp_rgb.split_at_mut(s1 * 4 * rgb_stride);
                let (c1, c2) = rest.split_at_mut((s2 - s1) * 4 * rgb_stride);
                btc4_to_rgb565_le_band(&src_blks_u32, src_stride, w, h, 0..s1, c0, rgb_stride);
                btc4_to_rgb565_le_band(&src_blks_u32, src_stride, w, h, s1..s2, c1, rgb_stride);
                btc4_to_rgb565_le_band(&src_blks_u32, src_stride, w, h, s2..by, c2, rgb_stride);
                assert_eq!(sp_rgb, got_rgb_u32, "btc4_to_rgb565_le split {w}x{h}");
            }
        }

        // Invalid inputs are safe no-ops.
        let mut guard = [0xBEEF_CAFEu32; 8];
        let src = [0u32; 16];
        btc4_to_r8_band(&src, 4, 6, 4, 0..1, &mut guard, 2); // width not % 4
        btc4_to_r8_band(&src, 4, 8, 4, 0..2, &mut guard, 2); // range OOB
        btc4_to_rgb565_le_band(&src, 4, 6, 4, 0..1, &mut guard, 4); // width not % 4
        btc4_to_rgb565_le_band(&src, 4, 8, 4, 0..1, &mut guard, 2); // dst_stride too small
        btc4_to_rgb565_be_band(&src, 4, 6, 4, 0..1, &mut guard, 4); // width not % 4
        btc4_to_rgb565_be_band(&src, 4, 8, 4, 0..1, &mut guard, 2); // dst_stride too small
        assert_eq!(guard, [0xBEEF_CAFEu32; 8]);
    }

    #[test]
    fn btc4_to_rgb565_be_band_matches_oracle_and_splits() {
        let u32s_to_bytes = |v: &[u32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.len() * 4);
            for &w in v {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        for &(w, h) in &[
            (4usize, 1usize),
            (8, 2),
            (12, 3),
            (16, 4),
            (16, 5),
            (24, 13),
            (32, 19),
        ] {
            let bx = w / 4;
            let by = h.div_ceil(4);
            let src_stride = bx + 2;
            let mut src_blks_u32 = vec![0xDEAD_BEEFu32; by * src_stride];
            let mut src_blks_bytes = vec![0u8; by * src_stride * 4];
            for r in 0..by {
                for c in 0..bx {
                    let lo = ((r * 19 + c * 29 + 7) & 0xFF) as u32;
                    let hi = (lo + 53 + c as u32 * 11) & 0xFF;
                    let mask = ((r * 0x3579 + c * 0x1235 + 0x5AA5) & 0xFFFF) as u32;
                    let word = lo | (hi << 8) | (mask << 16);
                    let idx = r * src_stride + c;
                    src_blks_u32[idx] = word;
                    src_blks_bytes[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_le_bytes());
                }
            }

            let rgb_words = w / 2;
            let rgb_stride = rgb_words + 2;
            let mut want_be = vec![0x6Au8; h * rgb_stride * 4];
            crate::mcu::decode_btc4x4_to_rgb565_be_band(
                &src_blks_bytes,
                src_stride * 4,
                w,
                h,
                &mut want_be,
                rgb_stride * 4,
                0..by,
            );
            let mut got_be = vec![0x6A6A_6A6Au32; h * rgb_stride];
            btc4_to_rgb565_be_band(
                &src_blks_u32,
                src_stride,
                w,
                h,
                0..by,
                &mut got_be,
                rgb_stride,
            );
            assert_eq!(u32s_to_bytes(&got_be), want_be, "btc4_to_rgb565_be {w}x{h}");

            // Tight last-row destination length (no trailing padding on row h-1).
            let tight_len = (h - 1) * rgb_stride + rgb_words;
            let mut tight_be = vec![0x6A6A_6A6Au32; tight_len];
            btc4_to_rgb565_be_band(
                &src_blks_u32,
                src_stride,
                w,
                h,
                0..by,
                &mut tight_be,
                rgb_stride,
            );
            assert_eq!(tight_be, got_be[..tight_len], "tight be {w}x{h}");

            // 3-way band split parity.
            if by >= 3 {
                let s1 = 1;
                let s2 = by - 1;
                let mut sp = vec![0x6A6A_6A6Au32; h * rgb_stride];
                let (c0, rest) = sp.split_at_mut(s1 * 4 * rgb_stride);
                let (c1, c2) = rest.split_at_mut((s2 - s1) * 4 * rgb_stride);
                btc4_to_rgb565_be_band(&src_blks_u32, src_stride, w, h, 0..s1, c0, rgb_stride);
                btc4_to_rgb565_be_band(&src_blks_u32, src_stride, w, h, s1..s2, c1, rgb_stride);
                btc4_to_rgb565_be_band(&src_blks_u32, src_stride, w, h, s2..by, c2, rgb_stride);
                assert_eq!(sp, got_be, "btc4_to_rgb565_be split {w}x{h}");
            }
        }
    }

    #[test]
    fn uyvy_to_r8_roi_band_matches_oracle_even_odd_x_and_splits() {
        let sw = 64usize;
        let sh = 48usize;
        let s_words = sw / 2;
        let s_stride = s_words + 3;
        let mut src = vec![0xDEAD_BEEFu32; sh * s_stride];
        for y in 0..sh {
            for wx in 0..s_words {
                let x0 = wx * 2;
                let x1 = x0 + 1;
                let y0 = ((x0 * 5 + y * 9 + 13) & 0xFF) as u32;
                let y1 = ((x1 * 5 + y * 9 + 13) & 0xFF) as u32;
                let u = ((x0 * 3 + y * 7 + 40) & 0xFF) as u32;
                let v = ((x0 * 7 + y * 3 + 110) & 0xFF) as u32;
                src[y * s_stride + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }

        let rois: &[(usize, usize, usize, usize)] = &[
            (0, 0, 64, 48),  // full frame, even roi_x
            (4, 6, 24, 15),  // interior, even roi_x
            (1, 0, 20, 12),  // odd roi_x = 1
            (13, 9, 32, 19), // interior, odd roi_x = 13
            (59, 40, 4, 8),  // right edge, odd roi_x = 59 (59 + 4 = 63 <= 64)
            (60, 40, 4, 8),  // exact right edge, even roi_x = 60 (60 + 4 = 64)
        ];

        for &(rx, ry, rw, rh) in rois {
            let d_words = rw / 4;
            let d_stride = d_words + 2;
            let mut want = vec![0x4242_4242u32; rh * d_stride];
            for oy in 0..rh {
                for dw in 0..d_words {
                    let mut pack = 0u32;
                    for k in 0..4 {
                        let sx = rx + dw * 4 + k;
                        let sy = ry + oy;
                        let w = src[sy * s_stride + sx / 2];
                        let yv = if (sx & 1) == 0 {
                            (w >> 8) & 0xFF
                        } else {
                            w >> 24
                        };
                        pack |= yv << (k * 8);
                    }
                    want[oy * d_stride + dw] = pack;
                }
            }

            let mut got = vec![0x4242_4242u32; rh * d_stride];
            uyvy_to_r8_roi_band(
                &src,
                s_stride,
                sw,
                sh,
                rx,
                ry,
                rw,
                rh,
                &mut got,
                d_stride,
                0..rh,
            );
            assert_eq!(got, want, "uyvy_to_r8_roi ({rx},{ry},{rw},{rh})");

            // Tight last-row destination buffer.
            let tight_len = (rh - 1) * d_stride + d_words;
            let mut tight = vec![0x4242_4242u32; tight_len];
            uyvy_to_r8_roi_band(
                &src,
                s_stride,
                sw,
                sh,
                rx,
                ry,
                rw,
                rh,
                &mut tight,
                d_stride,
                0..rh,
            );
            assert_eq!(tight, want[..tight_len], "tight roi ({rx},{ry},{rw},{rh})");

            // 3-way uneven band split parity.
            let s1 = rh / 3;
            let s2 = (rh * 2) / 3;
            let mut split = vec![0x4242_4242u32; rh * d_stride];
            let (b0, rest) = split.split_at_mut(s1 * d_stride);
            let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
            uyvy_to_r8_roi_band(&src, s_stride, sw, sh, rx, ry, rw, rh, b0, d_stride, 0..s1);
            uyvy_to_r8_roi_band(&src, s_stride, sw, sh, rx, ry, rw, rh, b1, d_stride, s1..s2);
            uyvy_to_r8_roi_band(&src, s_stride, sw, sh, rx, ry, rw, rh, b2, d_stride, s2..rh);
            assert_eq!(split, want, "split roi ({rx},{ry},{rw},{rh})");
        }

        // Invalid inputs are safe no-ops.
        let mut guard = [0xC0DE_1234u32; 8];
        uyvy_to_r8_roi_band(&src, s_stride, sw, sh, 62, 0, 4, 4, &mut guard, 1, 0..4); // OOB X
        uyvy_to_r8_roi_band(&src, s_stride, sw, sh, 0, 0, 6, 4, &mut guard, 2, 0..4); // rw not % 4
        uyvy_to_r8_roi_band(&src, s_stride, sw, sh, 0, 46, 4, 4, &mut guard, 1, 0..4); // OOB Y
        uyvy_to_r8_roi_band(&src, s_stride, sw, sh, 0, 0, 8, 4, &mut guard, 1, 0..4); // dst_stride
        assert_eq!(guard, [0xC0DE_1234u32; 8]);
    }

    #[test]
    fn uyvy_luma_histogram_and_percentile_stretch_lut_scenes_and_splits() {
        // 1. Histogram oracle + 2-core & 3-core arbitrary uneven split merge parity.
        let w = 64usize;
        let h = 37usize;
        let words = w / 2;
        let stride = words + 3;
        let mut src = vec![0xDEAD_BEEFu32; h * stride];
        for y in 0..h {
            for wx in 0..words {
                let x0 = wx * 2;
                let x1 = x0 + 1;
                let y0 = ((x0 * 7 + y * 13 + 19) & 0xFF) as u32;
                let y1 = ((x1 * 7 + y * 13 + 19) & 0xFF) as u32;
                src[y * stride + wx] = 128 | (y0 << 8) | (128 << 16) | (y1 << 24);
            }
        }

        for &(rs, cs) in &[(1usize, 1usize), (2, 1), (3, 2), (4, 3)] {
            let mut want = [0u32; 256];
            for y in (0..h).step_by(rs) {
                for wx in (0..words).step_by(cs) {
                    let word = src[y * stride + wx];
                    want[((word >> 8) & 0xFF) as usize] += 1;
                    want[(word >> 24) as usize] += 1;
                }
            }

            let mut full = [0u32; 256];
            uyvy_luma_histogram_band(&src, stride, w, h, 0..h, rs, cs, &mut full);
            assert_eq!(full, want, "histogram oracle rs={rs} cs={cs}");

            // 2-core uneven split (non-multiple of rs) merged element-wise.
            let mid = 13;
            let mut b0 = [0u32; 256];
            let mut b1 = [0u32; 256];
            uyvy_luma_histogram_band(&src, stride, w, h, 0..mid, rs, cs, &mut b0);
            uyvy_luma_histogram_band(&src, stride, w, h, mid..h, rs, cs, &mut b1);
            let mut merged = [0u32; 256];
            for i in 0..256 {
                merged[i] = b0[i] + b1[i];
            }
            assert_eq!(merged, want, "2-core merge rs={rs} cs={cs}");

            // 3-core sequential accumulation into one bins array.
            let mut accum = [0u32; 256];
            uyvy_luma_histogram_band(&src, stride, w, h, 0..7, rs, cs, &mut accum);
            uyvy_luma_histogram_band(&src, stride, w, h, 7..25, rs, cs, &mut accum);
            uyvy_luma_histogram_band(&src, stride, w, h, 25..h, rs, cs, &mut accum);
            assert_eq!(accum, want, "3-core accum rs={rs} cs={cs}");
        }

        // 2. Low-contrast backlit scene (luma compressed in 84..=124 with 1% dark/bright outliers):
        //    P2..P98 expands cleanly to full 0..255 with monotonic LUT.
        let mut backlit_bins = [0u32; 256];
        backlit_bins[20] = 5; // 0.5% dark outlier
        backlit_bins[245] = 5; // 0.5% specular outlier
        backlit_bins[84..=124].fill(24); // 41 * 24 = 984 in core range
        let mut lut = [0u8; 256];
        let (lo, hi) = build_percentile_stretch_lut(&backlit_bins, 20, 980, 16, &mut lut);
        assert!((84..=86).contains(&lo), "expected lo near 84, got {lo}");
        assert!((122..=124).contains(&hi), "expected hi near 124, got {hi}");
        assert_eq!(lut[0], 0);
        assert_eq!(lut[lo as usize], 0);
        assert_eq!(lut[hi as usize], 255);
        assert_eq!(lut[255], 255);
        for v in 1..256 {
            assert!(lut[v] >= lut[v - 1], "LUT not monotonic at {v}");
        }
        // Check fixed-point accuracy against exact integer formula across (lo..hi).
        let span = (hi - lo) as u32;
        for (offset, &got_v) in lut[(lo as usize)..=(hi as usize)].iter().enumerate() {
            let exact = ((offset as u32 * 255 + span / 2) / span) as u8;
            assert!(
                got_v.abs_diff(exact) <= 1,
                "LUT rounding drift at {}: got {got_v} vs exact {exact}",
                lo as usize + offset
            );
        }

        // 3. Pitch-dark scene (luma in 3..=11, span=8 < min_span=16): MUST return identity LUT
        //    so sensor noise is not amplified.
        let mut dark_bins = [0u32; 256];
        dark_bins[3..=11].fill(100);
        let mut dark_lut = [0xFFu8; 256];
        let (dlo, dhi) = build_percentile_stretch_lut(&dark_bins, 20, 980, 16, &mut dark_lut);
        assert!(dlo >= 3 && dhi <= 11 && dhi - dlo < 16);
        for (i, &val) in dark_lut.iter().enumerate() {
            assert_eq!(val, i as u8, "dark scene must produce identity LUT");
        }

        // 4. Empty histogram, inverted permille, and large total (> 4.3M, no u32 overflow).
        let zero_bins = [0u32; 256];
        let mut id_lut = [0xAAu8; 256];
        assert_eq!(
            build_percentile_stretch_lut(&zero_bins, 20, 980, 16, &mut id_lut),
            (0, 0)
        );
        assert_eq!(id_lut[42], 42);
        assert_eq!(
            build_percentile_stretch_lut(&backlit_bins, 900, 100, 16, &mut id_lut),
            (0, 0)
        );
        assert_eq!(id_lut[200], 200);

        let mut huge_bins = [0u32; 256];
        huge_bins[50] = 5_000_000;
        huge_bins[150] = 5_000_000;
        let mut huge_lut = [0u8; 256];
        assert_eq!(
            build_percentile_stretch_lut(&huge_bins, 20, 980, 16, &mut huge_lut),
            (50, 150)
        );
        assert_eq!(huge_lut[50], 0);
        assert_eq!(huge_lut[100], 128);
        assert_eq!(huge_lut[150], 255);
    }

    #[test]
    fn uyvy_to_r8_and_btc4_lut_decimated_bands_match_oracles_and_splits() {
        let u32s_to_bytes = |v: &[u32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.len() * 4);
            for &w in v {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        // Build a non-trivial contrast-stretch LUT from a low-contrast scene (80..=112).
        let mut hist = [0u32; 256];
        hist[80..=112].fill(50);
        let mut lut = [0u8; 256];
        let (lo, hi) = build_percentile_stretch_lut(&hist, 20, 980, 16, &mut lut);
        assert!(hi - lo >= 16);

        let make_low_contrast_uyvy = |w: usize, h: usize| -> (Vec<u32>, usize) {
            let words = w / 2;
            let stride = words + 2;
            let mut buf = vec![0xDEAD_BEEFu32; h * stride];
            for y in 0..h {
                for wx in 0..words {
                    let x0 = wx * 2;
                    let x1 = x0 + 1;
                    // Low-contrast pattern compressed into 80..=112.
                    let y0 = 80 + (((x0 * 5 + y * 7) % 33) as u32);
                    let y1 = 80 + (((x1 * 5 + y * 7) % 33) as u32);
                    buf[y * stride + wx] = 128 | (y0 << 8) | (128 << 16) | (y1 << 24);
                }
            }
            (buf, stride)
        };

        // 1. uyvy_to_r8_lut_decimated_band across 1x, 2x, 4x vs two-pass oracle + 3-way splits.
        for &(dec, dw, dh) in &[(1usize, 16usize, 12usize), (2, 16, 12), (4, 16, 12)] {
            let sw = dw * dec;
            let sh = dh * dec;
            let (src, sstride) = make_low_contrast_uyvy(sw, sh);
            let dwords = dw / 4;
            let dstride = dwords + 2;

            // Two-pass oracle: decimate (or extract 1x) -> apply LUT.
            let mut base_r8 = vec![0u32; dh * dstride];
            if dec == 1 {
                uyvy_to_r8_roi_band(
                    &src,
                    sstride,
                    sw,
                    sh,
                    0,
                    0,
                    dw,
                    dh,
                    &mut base_r8,
                    dstride,
                    0..dh,
                );
            } else {
                uyvy_to_r8_decimated_band(&src, sstride, &mut base_r8, dstride, dw, dec, 0..dh);
            }
            let mut want = vec![0x5555_5555u32; dh * dstride];
            for oy in 0..dh {
                for xw in 0..dwords {
                    let b = base_r8[oy * dstride + xw].to_le_bytes();
                    want[oy * dstride + xw] = u32::from_le_bytes([
                        lut[b[0] as usize],
                        lut[b[1] as usize],
                        lut[b[2] as usize],
                        lut[b[3] as usize],
                    ]);
                }
            }

            let mut got = vec![0x5555_5555u32; dh * dstride];
            uyvy_to_r8_lut_decimated_band(&src, sstride, &mut got, dstride, dw, dec, 0..dh, &lut);
            assert_eq!(got, want, "uyvy_to_r8_lut dec={dec}");

            // 3-way band split parity.
            let mut sp = vec![0x5555_5555u32; dh * dstride];
            let (b0, rest) = sp.split_at_mut(3 * dstride);
            let (b1, b2) = rest.split_at_mut(5 * dstride);
            uyvy_to_r8_lut_decimated_band(&src, sstride, b0, dstride, dw, dec, 0..3, &lut);
            uyvy_to_r8_lut_decimated_band(&src, sstride, b1, dstride, dw, dec, 3..8, &lut);
            uyvy_to_r8_lut_decimated_band(&src, sstride, b2, dstride, dw, dec, 8..dh, &lut);
            assert_eq!(sp, want, "uyvy_to_r8_lut split dec={dec}");

            // Also verify uyvy_to_btc4_lut_decimated_band matches two-pass R8-LUT -> Btc4x4!
            let bx = dw / 4;
            let by = dh / 4;
            let mut tight_r8_bytes = Vec::with_capacity(dw * dh);
            for oy in 0..dh {
                for xw in 0..dwords {
                    tight_r8_bytes.extend_from_slice(&want[oy * dstride + xw].to_le_bytes());
                }
            }
            let mut want_btc = vec![0u8; bx * 4 * by];
            crate::mcu::encode_r8_btc4x4_band(
                &tight_r8_bytes,
                dw,
                dw,
                dh,
                &mut want_btc,
                bx * 4,
                0..by,
            );

            let mut got_btc = vec![0u32; bx * by];
            uyvy_to_btc4_lut_decimated_band(
                &src,
                sstride,
                sw,
                sh,
                dw,
                dh,
                0..by,
                &lut,
                &mut got_btc,
            );
            assert_eq!(
                u32s_to_bytes(&got_btc),
                want_btc,
                "uyvy_to_btc4_lut dec={dec}"
            );
        }

        // 2. End-to-end low-contrast fiducial boost (5x: 120x80 -> 24x16):
        //    histogram -> P2..P98 stretch LUT -> uyvy_to_btc4_lut_decimated_band -> btc4_to_r8_band
        //    expands luma span from 28 (86..114) to full 255 (0..255)!
        let (dw, dh) = (24usize, 16usize);
        let (sw, sh) = (dw * 5, dh * 5);
        let sstride = sw / 2;
        let mut tag_uyvy = vec![0u32; sh * sstride];
        for sy in 0..sh {
            let oy = sy / 5;
            for wx in 0..sstride {
                let ox0 = (wx * 2) / 5;
                let ox1 = (wx * 2 + 1) / 5;
                let y0 = if ((ox0 / 4 + oy / 4) & 1) == 0 {
                    86u32
                } else {
                    114u32
                };
                let y1 = if ((ox1 / 4 + oy / 4) & 1) == 0 {
                    86u32
                } else {
                    114u32
                };
                tag_uyvy[sy * sstride + wx] = 128 | (y0 << 8) | (128 << 16) | (y1 << 24);
            }
        }
        let mut bins = [0u32; 256];
        uyvy_luma_histogram_band(&tag_uyvy, sstride, sw, sh, 0..sh, 2, 2, &mut bins);
        let mut stretch = [0u8; 256];
        let (tlo, thi) = build_percentile_stretch_lut(&bins, 20, 980, 16, &mut stretch);
        assert_eq!((tlo, thi), (86, 114));

        let mut btc = vec![0u32; (dw / 4) * (dh / 4)];
        uyvy_to_btc4_lut_decimated_band(
            &tag_uyvy,
            sstride,
            sw,
            sh,
            dw,
            dh,
            0..(dh / 4),
            &stretch,
            &mut btc,
        );
        let mut r8 = vec![0u32; (dw / 4) * dh];
        btc4_to_r8_band(&btc, dw / 4, dw, dh, 0..(dh / 4), &mut r8, dw / 4);
        let bytes = u32s_to_bytes(&r8);
        let min_y = *bytes.iter().min().unwrap();
        let max_y = *bytes.iter().max().unwrap();
        assert_eq!((min_y, max_y), (0, 255));

        // 3. Identity LUT on uyvy_to_btc4_lut_decimated_band is bit-exact with unmapped encoder.
        let mut id = [0u8; 256];
        for (i, slot) in id.iter_mut().enumerate() {
            *slot = i as u8;
        }
        let mut btc_plain = vec![0u32; (dw / 4) * (dh / 4)];
        let mut btc_id = vec![0u32; (dw / 4) * (dh / 4)];
        uyvy_to_btc4_decimated_band(
            &tag_uyvy,
            sstride,
            sw,
            sh,
            dw,
            dh,
            0..(dh / 4),
            &mut btc_plain,
        );
        uyvy_to_btc4_lut_decimated_band(
            &tag_uyvy,
            sstride,
            sw,
            sh,
            dw,
            dh,
            0..(dh / 4),
            &id,
            &mut btc_id,
        );
        assert_eq!(btc_id, btc_plain);
    }

    #[test]
    fn radial_undistort_grid_and_r8_uyvy_remaps_identity_barrel_and_splits() {
        let u32s_to_bytes = |v: &[u32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.len() * 4);
            for &w in v {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        // 1. Identity (k1=0, k2=0) bit-exact parity across cell steps 16, 32, 64 and
        //    non-multiple-of-cell-step dimensions (52x37).
        for &(w, h, step) in &[
            (64usize, 48usize, 16usize),
            (64, 48, 32),
            (52, 37, 16),
            (64, 64, 64),
        ] {
            let mut pts = vec![(0i16, 0i16); CoarseRemapGridQ4::required_len(w, h, step)];
            let grid = build_radial_undistort_grid_q4(
                w,
                h,
                (w as u32) * 256,
                (h as u32) * 256,
                (w as i32) * 128,
                (h as i32) * 128,
                0,
                0,
                step,
                &mut pts,
            )
            .expect("valid identity grid");

            let r8_stride = w + 3;
            let mut src_r8 = vec![0x99u8; h * r8_stride];
            let uyvy_words = w / 2;
            let uyvy_stride = uyvy_words + 2;
            let mut src_uyvy = vec![0xDEAD_BEEFu32; h * uyvy_stride];
            for y in 0..h {
                for wx in 0..uyvy_words {
                    let x0 = wx * 2;
                    let x1 = x0 + 1;
                    let y0 = ((x0 * 7 + y * 11 + 17) & 0xFF) as u8;
                    let y1 = ((x1 * 7 + y * 11 + 17) & 0xFF) as u8;
                    src_r8[y * r8_stride + x0] = y0;
                    src_r8[y * r8_stride + x1] = y1;
                    src_uyvy[y * uyvy_stride + wx] =
                        128 | ((y0 as u32) << 8) | (128 << 16) | ((y1 as u32) << 24);
                }
            }

            let dw = w / 4;
            let dstride = dw + 1;
            let mut out_r8 = vec![0x7777_7777u32; h * dstride];
            let mut out_uyvy = vec![0x7777_7777u32; h * dstride];
            remap_r8_bilinear_band(
                &src_r8,
                r8_stride,
                w,
                h,
                grid,
                &mut out_r8,
                dstride,
                w,
                h,
                0..h,
                0x33,
            );
            remap_uyvy_luma_to_r8_band(
                &src_uyvy,
                uyvy_stride,
                w,
                h,
                grid,
                &mut out_uyvy,
                dstride,
                w,
                h,
                0..h,
                0x33,
            );
            assert_eq!(out_uyvy, out_r8, "identity uyvy==r8 {w}x{h} step={step}");
            for y in 0..h {
                let row_bytes = u32s_to_bytes(&out_r8[y * dstride..y * dstride + dw]);
                assert_eq!(
                    &row_bytes[..],
                    &src_r8[y * r8_stride..y * r8_stride + w],
                    "identity mismatch row {y} on {w}x{h} step={step}"
                );
            }
        }

        // 2. Wide-angle Brown-Conrady barrel distortion (256x192, 17x13 = 221 pts = 884 B SRAM):
        //    verify fixed-point grid accuracy against exact arithmetic, barrel inward pull
        //    monotonicity, UYVY==R8 bit-exact parity, border fills, and 3-way uneven band splits.
        let (w, h, step) = (256usize, 192usize, 16usize);
        assert_eq!(CoarseRemapGridQ4::grid_dims(w, h, step), (17, 13));
        assert_eq!(CoarseRemapGridQ4::required_len(w, h, step), 221);

        let fx_q8 = 160u32 * 256;
        let fy_q8 = 160u32 * 256;
        let cx_q8 = 128i32 * 256;
        let cy_q8 = 96i32 * 256;
        let k1_q16 = -18_350i32; // -0.280
        let k2_q16 = 5_243i32; // +0.080

        let mut pts = [(0i16, 0i16); 221];
        let grid = build_radial_undistort_grid_q4(
            w, h, fx_q8, fy_q8, cx_q8, cy_q8, k1_q16, k2_q16, step, &mut pts,
        )
        .expect("valid barrel grid");

        // Compare every grid point against f64 Brown-Conrady oracle (test-only float oracle).
        for gy in 0..13 {
            for gx in 0..17 {
                let u = (gx * step) as f64;
                let v = (gy * step) as f64;
                let xn = (u - 128.0) / 160.0;
                let yn = (v - 96.0) / 160.0;
                let r2 = xn * xn + yn * yn;
                let k1 = k1_q16 as f64 / 65536.0;
                let k2 = k2_q16 as f64 / 65536.0;
                let sc = 1.0 + k1 * r2 + k2 * r2 * r2;
                let want_x = (128.0 + (u - 128.0) * sc) * 16.0;
                let want_y = (96.0 + (v - 96.0) * sc) * 16.0;
                let (got_x, got_y) = grid.points[gy * 17 + gx];
                assert!(
                    ((got_x as f64) - want_x).abs() <= 2.0,
                    "grid x drift at ({gx},{gy}): got {got_x} vs {want_x:.1}"
                );
                assert!(
                    ((got_y as f64) - want_y).abs() <= 2.0,
                    "grid y drift at ({gx},{gy}): got {got_y} vs {want_y:.1}"
                );
            }
        }

        // Pure barrel (k1 < 0, k2 = 0): radial scale ratio decreases monotonically along +x axis.
        let mut barrel_pts = [(0i16, 0i16); 221];
        let barrel = build_radial_undistort_grid_q4(
            w,
            h,
            fx_q8,
            fy_q8,
            cx_q8,
            cy_q8,
            -16_384,
            0,
            step,
            &mut barrel_pts,
        )
        .expect("pure barrel");
        let center_gy = 96 / step; // gy = 6
        let center_gx = 128 / step; // gx = 8
        assert_eq!(
            barrel.points[center_gy * 17 + center_gx],
            (128 * 16, 96 * 16)
        );
        let mut prev_ratio = 1.0f64;
        for gx in (center_gx + 1)..17 {
            let u = (gx * step) as f64;
            let sx = barrel.points[center_gy * 17 + gx].0 as f64 / 16.0;
            let ratio = (sx - 128.0) / (u - 128.0);
            assert!(
                ratio < prev_ratio,
                "barrel monotonicity violated at gx={gx}: {ratio} >= {prev_ratio}"
            );
            prev_ratio = ratio;
        }

        // Build test R8 + UYVY pair and verify pincushion (k1 > 0) triggers OOB border_value,
        // UYVY == R8 bit-exact, and 3-way non-cell-aligned band splits match single-band output!
        let mut pin_pts = [(0i16, 0i16); 221];
        let pincushion = build_radial_undistort_grid_q4(
            w,
            h,
            fx_q8,
            fy_q8,
            cx_q8,
            cy_q8,
            19_661,
            0,
            step,
            &mut pin_pts,
        )
        .expect("pincushion");

        let mut src_r8 = vec![0u8; w * h];
        let mut src_uyvy = vec![0u32; (w / 2) * h];
        for y in 0..h {
            for wx in 0..(w / 2) {
                let x0 = wx * 2;
                let x1 = x0 + 1;
                let y0 = ((x0 * 3 + y * 5 + 30) & 0xFF) as u8;
                let y1 = ((x1 * 3 + y * 5 + 30) & 0xFF) as u8;
                src_r8[y * w + x0] = y0;
                src_r8[y * w + x1] = y1;
                src_uyvy[y * (w / 2) + wx] =
                    128 | ((y0 as u32) << 8) | (128 << 16) | ((y1 as u32) << 24);
            }
        }

        let dw = w / 4;
        let dstride = dw + 2;
        let border = 0x5Au8;
        let mut full_r8 = vec![0xEEEE_EEEEu32; h * dstride];
        let mut full_uyvy = vec![0xEEEE_EEEEu32; h * dstride];
        remap_r8_bilinear_band(
            &src_r8,
            w,
            w,
            h,
            pincushion,
            &mut full_r8,
            dstride,
            w,
            h,
            0..h,
            border,
        );
        remap_uyvy_luma_to_r8_band(
            &src_uyvy,
            w / 2,
            w,
            h,
            pincushion,
            &mut full_uyvy,
            dstride,
            w,
            h,
            0..h,
            border,
        );
        assert_eq!(full_uyvy, full_r8, "pincushion UYVY == R8 bit-exact");
        // Corner (0,0) maps outside source -> filled with border_value!
        assert_eq!((full_r8[0] & 0xFF) as u8, border);

        // 3-way uneven non-cell-aligned band splits (0..13, 13..117, 117..192).
        let mut sp_r8 = vec![0xEEEE_EEEEu32; h * dstride];
        let (a0, rest) = sp_r8.split_at_mut(13 * dstride);
        let (a1, a2) = rest.split_at_mut((117 - 13) * dstride);
        remap_r8_bilinear_band(
            &src_r8,
            w,
            w,
            h,
            pincushion,
            a0,
            dstride,
            w,
            h,
            0..13,
            border,
        );
        remap_r8_bilinear_band(
            &src_r8,
            w,
            w,
            h,
            pincushion,
            a1,
            dstride,
            w,
            h,
            13..117,
            border,
        );
        remap_r8_bilinear_band(
            &src_r8,
            w,
            w,
            h,
            pincushion,
            a2,
            dstride,
            w,
            h,
            117..h,
            border,
        );
        assert_eq!(sp_r8, full_r8, "remap_r8 3-way split parity");

        let mut sp_uyvy = vec![0xEEEE_EEEEu32; h * dstride];
        let (u0, rest) = sp_uyvy.split_at_mut(13 * dstride);
        let (u1, u2) = rest.split_at_mut((117 - 13) * dstride);
        remap_uyvy_luma_to_r8_band(
            &src_uyvy,
            w / 2,
            w,
            h,
            pincushion,
            u0,
            dstride,
            w,
            h,
            0..13,
            border,
        );
        remap_uyvy_luma_to_r8_band(
            &src_uyvy,
            w / 2,
            w,
            h,
            pincushion,
            u1,
            dstride,
            w,
            h,
            13..117,
            border,
        );
        remap_uyvy_luma_to_r8_band(
            &src_uyvy,
            w / 2,
            w,
            h,
            pincushion,
            u2,
            dstride,
            w,
            h,
            117..h,
            border,
        );
        assert_eq!(sp_uyvy, full_uyvy, "remap_uyvy 3-way split parity");

        // Invalid parameters return None / safe no-op.
        let mut tiny = [(0i16, 0i16); 4];
        assert!(
            build_radial_undistort_grid_q4(w, h, 0, fy_q8, cx_q8, cy_q8, 0, 0, 16, &mut tiny)
                .is_none()
        );
        assert!(
            build_radial_undistort_grid_q4(w, h, fx_q8, fy_q8, cx_q8, cy_q8, 0, 0, 24, &mut pts)
                .is_none()
        );
        assert!(
            build_radial_undistort_grid_q4(w, h, fx_q8, fy_q8, cx_q8, cy_q8, 0, 0, 16, &mut tiny)
                .is_none()
        );
    }

    #[test]
    fn uyvy_to_r8_box8_and_pyramid_4x_8x_match_oracles_and_splits() {
        let u32s_to_bytes = |v: &[u32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.len() * 4);
            for &w in v {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        let dw8 = 16usize;
        let dh8 = 9usize;
        let dw4 = dw8 * 2;
        let dh4 = dh8 * 2;
        let sw = dw8 * 8; // 128
        let sh = dh8 * 8; // 72
        let src_words = sw / 2;
        let src_stride = src_words + 3;

        let mut src = vec![0xDEAD_BEEFu32; sh * src_stride];
        for y in 0..sh {
            for wx in 0..src_words {
                let x0 = wx * 2;
                let x1 = x0 + 1;
                let y0 = ((x0 * 5 + y * 9 + ((x0 ^ y) & 15) * 7) & 0xFF) as u32;
                let y1 = ((x1 * 5 + y * 9 + ((x1 ^ y) & 15) * 7) & 0xFF) as u32;
                let u = ((x0 * 3 + y) & 0xFF) as u32;
                let v = ((x0 + y * 3) & 0xFF) as u32;
                src[y * src_stride + wx] = u | (y0 << 8) | (v << 16) | (y1 << 24);
            }
        }

        // 1. Exact scalar 8x8 box oracle: (sum_64 + 32) >> 6.
        let d8_words = dw8 / 4;
        let d8_stride = d8_words + 2;
        let mut want_box8 = vec![0x5A5A_5A5Au32; dh8 * d8_stride];
        for oy in 0..dh8 {
            for ox_w in 0..d8_words {
                let mut packed = 0u32;
                for k in 0..4 {
                    let ox = ox_w * 4 + k;
                    let mut sum = 0u32;
                    for dy in 0..8 {
                        for dx in 0..8 {
                            let sx = ox * 8 + dx;
                            let sy = oy * 8 + dy;
                            let w = src[sy * src_stride + sx / 2];
                            sum += if (sx & 1) == 0 {
                                (w >> 8) & 0xFF
                            } else {
                                w >> 24
                            };
                        }
                    }
                    packed |= ((sum + 32) >> 6) << (k * 8);
                }
                want_box8[oy * d8_stride + ox_w] = packed;
            }
        }

        let mut got_box8 = vec![0x5A5A_5A5Au32; dh8 * d8_stride];
        uyvy_to_r8_box8_band(&src, src_stride, &mut got_box8, d8_stride, dw8, 0..dh8);
        assert_eq!(got_box8, want_box8, "uyvy_to_r8_box8_band oracle");

        let mut got_pyr8 = vec![0x5A5A_5A5Au32; dh8 * d8_stride];
        uyvy_to_r8_pyramid_band(&src, src_stride, &mut got_pyr8, d8_stride, dw8, 8, 0..dh8);
        assert_eq!(got_pyr8, want_box8, "uyvy_to_r8_pyramid_band(8)");

        // 3-way band split parity for box8.
        let mut sp_box8 = vec![0x5A5A_5A5Au32; dh8 * d8_stride];
        let (a0, rest) = sp_box8.split_at_mut(2 * d8_stride);
        let (a1, a2) = rest.split_at_mut(3 * d8_stride);
        uyvy_to_r8_box8_band(&src, src_stride, a0, d8_stride, dw8, 0..2);
        uyvy_to_r8_box8_band(&src, src_stride, a1, d8_stride, dw8, 2..5);
        uyvy_to_r8_box8_band(&src, src_stride, a2, d8_stride, dw8, 5..dh8);
        assert_eq!(sp_box8, want_box8, "box8 3-way split");

        // 2. Simultaneous single-pass 4x + 8x pyramid vs two-pass oracle + tight last-row + splits.
        let d4_words = dw4 / 4;
        let d4_stride = d4_words + 2;
        let mut want4 = vec![0x3C3C_3C3Cu32; dh4 * d4_stride];
        uyvy_to_r8_decimated_band(&src, src_stride, &mut want4, d4_stride, dw4, 4, 0..dh4);

        // Compute scalar 2x2 average of want4 as oracle for dst8.
        let mut want8_from4 = vec![0x6B6B_6B6Bu32; dh8 * d8_stride];
        for oy8 in 0..dh8 {
            let r0 = u32s_to_bytes(&want4[(oy8 * 2) * d4_stride..(oy8 * 2) * d4_stride + d4_words]);
            let r1 = u32s_to_bytes(
                &want4[(oy8 * 2 + 1) * d4_stride..(oy8 * 2 + 1) * d4_stride + d4_words],
            );
            for ox_w in 0..d8_words {
                let mut packed = 0u32;
                for k in 0..4 {
                    let ox8 = ox_w * 4 + k;
                    let s = r0[ox8 * 2] as u32
                        + r0[ox8 * 2 + 1] as u32
                        + r1[ox8 * 2] as u32
                        + r1[ox8 * 2 + 1] as u32;
                    packed |= ((s + 2) >> 2) << (k * 8);
                }
                want8_from4[oy8 * d8_stride + ox_w] = packed;
            }
        }

        let mut got4 = vec![0x3C3C_3C3Cu32; dh4 * d4_stride];
        let mut got8 = vec![0x6B6B_6B6Bu32; dh8 * d8_stride];
        uyvy_to_r8_pyramid_4x_8x_band(
            &src,
            src_stride,
            &mut got4,
            d4_stride,
            &mut got8,
            d8_stride,
            dw8,
            0..dh8,
        );
        assert_eq!(got4, want4, "pyramid 4x matches decimated(4)");
        assert_eq!(got8, want8_from4, "pyramid 8x matches 2x2 average of 4x");

        // Tight last-row buffers on both dst4 and dst8.
        let tight4_len = (dh4 - 1) * d4_stride + d4_words;
        let tight8_len = (dh8 - 1) * d8_stride + d8_words;
        let mut t4 = vec![0x3C3C_3C3Cu32; tight4_len];
        let mut t8 = vec![0x6B6B_6B6Bu32; tight8_len];
        uyvy_to_r8_pyramid_4x_8x_band(
            &src,
            src_stride,
            &mut t4,
            d4_stride,
            &mut t8,
            d8_stride,
            dw8,
            0..dh8,
        );
        assert_eq!(t4, want4[..tight4_len], "tight dst4");
        assert_eq!(t8, want8_from4[..tight8_len], "tight dst8");

        // 3-way uneven band split parity for simultaneous 4x + 8x.
        let mut sp4 = vec![0x3C3C_3C3Cu32; dh4 * d4_stride];
        let mut sp8 = vec![0x6B6B_6B6Bu32; dh8 * d8_stride];
        let (f0, f_rest) = sp4.split_at_mut(4 * d4_stride);
        let (f1, f2) = f_rest.split_at_mut(6 * d4_stride);
        let (e0, e_rest) = sp8.split_at_mut(2 * d8_stride);
        let (e1, e2) = e_rest.split_at_mut(3 * d8_stride);
        uyvy_to_r8_pyramid_4x_8x_band(&src, src_stride, f0, d4_stride, e0, d8_stride, dw8, 0..2);
        uyvy_to_r8_pyramid_4x_8x_band(&src, src_stride, f1, d4_stride, e1, d8_stride, dw8, 2..5);
        uyvy_to_r8_pyramid_4x_8x_band(&src, src_stride, f2, d4_stride, e2, d8_stride, dw8, 5..dh8);
        assert_eq!(sp4, want4, "pyramid 4x 3-way split");
        assert_eq!(sp8, want8_from4, "pyramid 8x 3-way split");

        // Invalid inputs are safe no-ops.
        let mut g4 = [0xBEEF_0001u32; 8];
        let mut g8 = [0xBEEF_0002u32; 8];
        uyvy_to_r8_pyramid_band(&src, src_stride, &mut g8, 4, 16, 3, 0..2);
        uyvy_to_r8_box8_band(&src, src_stride, &mut g8, 4, 6, 0..2);
        uyvy_to_r8_pyramid_4x_8x_band(&src, src_stride, &mut g4, 2, &mut g8, 4, 16, 0..2);
        assert_eq!(g4, [0xBEEF_0001u32; 8]);
        assert_eq!(g8, [0xBEEF_0002u32; 8]);
    }

    #[test]
    fn rgb565_le_to_r8_pyramid_2x_4x_and_roi_match_oracles_and_splits() {
        let u32s_to_bytes = |v: &[u32]| -> Vec<u8> {
            let mut out = Vec::with_capacity(v.len() * 4);
            for &w in v {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out
        };

        // 1. Pure channel exact BT.601 spot checks on both 2x and 4x pyramid levels.
        for &(px, want_y) in &[
            (0x0000u16, 0u8),
            (0xF800, 77),
            (0x07E0, 150),
            (0x001F, 29),
            (0xFFFF, 255),
        ] {
            let word = (px as u32) | ((px as u32) << 16);
            let src = [word; 8 * 4]; // 16x4 RGB565 LE -> 8x2 (2x) + 4x1 (4x)
            let mut d2 = [0u32; 2 * 2];
            let mut d4 = [0u32; 1];
            rgb565_le_to_r8_pyramid_2x_4x_band(&src, 8, &mut d2, 2, &mut d4, 1, 4, 0..1);
            let want_word = u32::from_le_bytes([want_y; 4]);
            assert_eq!(d2, [want_word; 4], "pyramid 2x spot {px:#06x}");
            assert_eq!(d4, [want_word], "pyramid 4x spot {px:#06x}");
        }

        // 2. Full randomized RGB565 LE frame: 64x36 -> 32x18 (2x) + 16x9 (4x) with padded strides.
        let dw4 = 16usize;
        let dh4 = 9usize;
        let dw2 = dw4 * 2;
        let dh2 = dh4 * 2;
        let sw = dw4 * 4; // 64
        let sh = dh4 * 4; // 36
        let src_words = sw / 2;
        let src_stride = src_words + 3;
        let mut src = vec![0xDEAD_BEEFu32; sh * src_stride];
        let mut src_bytes = vec![0u8; sh * src_stride * 4];
        for y in 0..sh {
            for wx in 0..src_words {
                let p0 = ((y * 197 + wx * 313 + 17) & 0xFFFF) as u16;
                let p1 = ((y * 251 + wx * 419 + 41) & 0xFFFF) as u16;
                let w = (p0 as u32) | ((p1 as u32) << 16);
                let idx = y * src_stride + wx;
                src[idx] = w;
                src_bytes[idx * 4..idx * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
        }

        let px_at = |x: usize, y: usize| -> u16 {
            let w = src[y * src_stride + x / 2];
            if (x & 1) == 0 {
                (w & 0xFFFF) as u16
            } else {
                (w >> 16) as u16
            }
        };

        // Scalar oracle for dst2 and dst4.
        let d2_words = dw2 / 4;
        let d2_stride = d2_words + 2;
        let d4_words = dw4 / 4;
        let d4_stride = d4_words + 2;
        let mut want2 = vec![0x4141_4141u32; dh2 * d2_stride];
        for oy in 0..dh2 {
            for ox_w in 0..d2_words {
                let mut pack = 0u32;
                for k in 0..4 {
                    let ox = ox_w * 4 + k;
                    let mut rs = 0u32;
                    let mut gs = 0u32;
                    let mut bs = 0u32;
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let p = px_at(ox * 2 + dx, oy * 2 + dy) as u32;
                            rs += (p >> 11) & 0x1F;
                            gs += (p >> 5) & 0x3F;
                            bs += p & 0x1F;
                        }
                    }
                    let yv = (rs * 633 + gs * 608 + bs * 238 + 512) >> 10;
                    pack |= yv << (k * 8);
                }
                want2[oy * d2_stride + ox_w] = pack;
            }
        }

        let mut want4 = vec![0x7373_7373u32; dh4 * d4_stride];
        for oy4 in 0..dh4 {
            let r0 = u32s_to_bytes(&want2[(oy4 * 2) * d2_stride..(oy4 * 2) * d2_stride + d2_words]);
            let r1 = u32s_to_bytes(
                &want2[(oy4 * 2 + 1) * d2_stride..(oy4 * 2 + 1) * d2_stride + d2_words],
            );
            for ox_w in 0..d4_words {
                let mut pack = 0u32;
                for k in 0..4 {
                    let ox4 = ox_w * 4 + k;
                    let s = r0[ox4 * 2] as u32
                        + r0[ox4 * 2 + 1] as u32
                        + r1[ox4 * 2] as u32
                        + r1[ox4 * 2 + 1] as u32;
                    pack |= ((s + 2) >> 2) << (k * 8);
                }
                want4[oy4 * d4_stride + ox_w] = pack;
            }
        }

        let mut got2 = vec![0x4141_4141u32; dh2 * d2_stride];
        let mut got4 = vec![0x7373_7373u32; dh4 * d4_stride];
        rgb565_le_to_r8_pyramid_2x_4x_band(
            &src,
            src_stride,
            &mut got2,
            d2_stride,
            &mut got4,
            d4_stride,
            dw4,
            0..dh4,
        );
        assert_eq!(got2, want2, "rgb565 pyramid 2x oracle");
        assert_eq!(got4, want4, "rgb565 pyramid 4x oracle");

        // Tight last-row buffers on both outputs.
        let tight2_len = (dh2 - 1) * d2_stride + d2_words;
        let tight4_len = (dh4 - 1) * d4_stride + d4_words;
        let mut t2 = vec![0x4141_4141u32; tight2_len];
        let mut t4 = vec![0x7373_7373u32; tight4_len];
        rgb565_le_to_r8_pyramid_2x_4x_band(
            &src,
            src_stride,
            &mut t2,
            d2_stride,
            &mut t4,
            d4_stride,
            dw4,
            0..dh4,
        );
        assert_eq!(t2, want2[..tight2_len], "tight rgb565 dst2");
        assert_eq!(t4, want4[..tight4_len], "tight rgb565 dst4");

        // 3-way uneven band split parity.
        let mut sp2 = vec![0x4141_4141u32; dh2 * d2_stride];
        let mut sp4 = vec![0x7373_7373u32; dh4 * d4_stride];
        let (a0, a_rest) = sp2.split_at_mut(4 * d2_stride);
        let (a1, a2) = a_rest.split_at_mut(6 * d2_stride);
        let (b0, b_rest) = sp4.split_at_mut(2 * d4_stride);
        let (b1, b2) = b_rest.split_at_mut(3 * d4_stride);
        rgb565_le_to_r8_pyramid_2x_4x_band(
            &src,
            src_stride,
            a0,
            d2_stride,
            b0,
            d4_stride,
            dw4,
            0..2,
        );
        rgb565_le_to_r8_pyramid_2x_4x_band(
            &src,
            src_stride,
            a1,
            d2_stride,
            b1,
            d4_stride,
            dw4,
            2..5,
        );
        rgb565_le_to_r8_pyramid_2x_4x_band(
            &src,
            src_stride,
            a2,
            d2_stride,
            b2,
            d4_stride,
            dw4,
            5..dh4,
        );
        assert_eq!(sp2, want2, "rgb565 pyramid 2x split");
        assert_eq!(sp4, want4, "rgb565 pyramid 4x split");

        // 3. rgb565_le_to_r8_roi_band: bit-exact with mcu::rgb565_le_to_r8_band across even & odd
        //    roi_x, right edge, tight last-row buffers, and 3-way splits.
        let mut full_r8 = vec![0u8; sh * sw];
        crate::mcu::rgb565_le_to_r8_band(&src_bytes, src_stride * 4, &mut full_r8, sw, sw, 0..sh);

        for &(rx, ry, rw, rh) in &[
            (0usize, 0usize, 64usize, 36usize),
            (4, 6, 24, 15),
            (1, 0, 20, 12),
            (13, 7, 32, 19),
            (59, 28, 4, 8),
            (60, 28, 4, 8),
        ] {
            let rw_u32 = rw / 4;
            let r_stride = rw_u32 + 2;
            let mut got = vec![0x9A9A_9A9Au32; rh * r_stride];
            rgb565_le_to_r8_roi_band(
                &src,
                src_stride,
                sw,
                sh,
                rx,
                ry,
                rw,
                rh,
                &mut got,
                r_stride,
                0..rh,
            );
            for oy in 0..rh {
                let row_got = u32s_to_bytes(&got[oy * r_stride..oy * r_stride + rw_u32]);
                let row_want = &full_r8[(ry + oy) * sw + rx..(ry + oy) * sw + rx + rw];
                assert_eq!(
                    &row_got[..],
                    row_want,
                    "rgb565 roi ({rx},{ry},{rw},{rh}) y={oy}"
                );
            }

            // 3-way uneven split parity.
            let s1 = rh / 3;
            let s2 = (rh * 2) / 3;
            let mut sp = vec![0x9A9A_9A9Au32; rh * r_stride];
            let (c0, rest) = sp.split_at_mut(s1 * r_stride);
            let (c1, c2) = rest.split_at_mut((s2 - s1) * r_stride);
            rgb565_le_to_r8_roi_band(
                &src,
                src_stride,
                sw,
                sh,
                rx,
                ry,
                rw,
                rh,
                c0,
                r_stride,
                0..s1,
            );
            rgb565_le_to_r8_roi_band(
                &src,
                src_stride,
                sw,
                sh,
                rx,
                ry,
                rw,
                rh,
                c1,
                r_stride,
                s1..s2,
            );
            rgb565_le_to_r8_roi_band(
                &src,
                src_stride,
                sw,
                sh,
                rx,
                ry,
                rw,
                rh,
                c2,
                r_stride,
                s2..rh,
            );
            assert_eq!(sp, got, "rgb565 roi split ({rx},{ry},{rw},{rh})");
        }

        // Invalid inputs are safe no-ops.
        let mut guard = [0xCAFE_1234u32; 8];
        rgb565_le_to_r8_roi_band(&src, src_stride, sw, sh, 62, 0, 4, 4, &mut guard, 1, 0..4);
        rgb565_le_to_r8_roi_band(&src, src_stride, sw, sh, 0, 0, 6, 4, &mut guard, 2, 0..4);
        rgb565_le_to_r8_pyramid_2x_4x_band(
            &src,
            src_stride,
            &mut guard,
            2,
            &mut [0u32; 4],
            1,
            6,
            0..1,
        );
        assert_eq!(guard, [0xCAFE_1234u32; 8]);
    }

    #[test]
    fn focus_sharpness_and_r8_box_blur_3x3_match_oracles_monotonicity_and_splits() {
        // 1. Exhaustive exactness of ((sum + 4) * 3641) >> 15 == (sum + 4) / 9 for 0..=2295.
        for sum in 0u32..=2295 {
            assert_eq!(
                ((sum + 4) * 3641) >> 15,
                (sum + 4) / 9,
                "3x3 /9 reciprocal mismatch at sum={sum}"
            );
        }

        // 2. r8_box_blur_3x3_band vs scalar clamped-border oracle across 4x1, 4x4, 16x9, 32x19,
        //    padded strides, tight last-row destination, and 3-way splits.
        for &(w, h) in &[(4usize, 1usize), (4, 4), (16, 9), (32, 19)] {
            let rw = w / 4;
            let s_stride = rw + 2;
            let d_stride = rw + 3;
            let mut src_u32 = vec![0xDEAD_BEEFu32; h * s_stride];
            let mut src_b = vec![0u8; h * w];
            for y in 0..h {
                for wx in 0..rw {
                    let mut p = [0u8; 4];
                    for (k, slot) in p.iter_mut().enumerate() {
                        let x = wx * 4 + k;
                        let v = ((x * 13 + y * 29 + ((x ^ y) & 15) * 9) & 0xFF) as u8;
                        *slot = v;
                        src_b[y * w + x] = v;
                    }
                    src_u32[y * s_stride + wx] = u32::from_le_bytes(p);
                }
            }

            let mut want = vec![0x5555_5555u32; h * d_stride];
            for y in 0..h {
                for wx in 0..rw {
                    let mut out = [0u8; 4];
                    for (k, slot) in out.iter_mut().enumerate() {
                        let x = wx * 4 + k;
                        let mut sum = 0u32;
                        for dy in -1i32..=1 {
                            let sy = (y as i32 + dy).clamp(0, (h - 1) as i32) as usize;
                            for dx in -1i32..=1 {
                                let sx = (x as i32 + dx).clamp(0, (w - 1) as i32) as usize;
                                sum += src_b[sy * w + sx] as u32;
                            }
                        }
                        *slot = ((sum + 4) / 9) as u8;
                    }
                    want[y * d_stride + wx] = u32::from_le_bytes(out);
                }
            }

            let mut got = vec![0x5555_5555u32; h * d_stride];
            r8_box_blur_3x3_band(&src_u32, s_stride, w, h, &mut got, d_stride, 0..h);
            assert_eq!(got, want, "r8_box_blur_3x3 {w}x{h}");

            // Tight last-row destination buffer.
            let tight_len = (h - 1) * d_stride + rw;
            let mut tight = vec![0x5555_5555u32; tight_len];
            r8_box_blur_3x3_band(&src_u32, s_stride, w, h, &mut tight, d_stride, 0..h);
            assert_eq!(tight, want[..tight_len], "tight blur {w}x{h}");

            if h >= 4 {
                let s1 = h / 3;
                let s2 = (h * 2) / 3;
                let mut sp = vec![0x5555_5555u32; h * d_stride];
                let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_box_blur_3x3_band(&src_u32, s_stride, w, h, b0, d_stride, 0..s1);
                r8_box_blur_3x3_band(&src_u32, s_stride, w, h, b1, d_stride, s1..s2);
                r8_box_blur_3x3_band(&src_u32, s_stride, w, h, b2, d_stride, s2..h);
                assert_eq!(sp, want, "blur 3-way split {w}x{h}");
            }
        }

        // 3. uyvy_focus_sharpness_band & r8_focus_sharpness_band: oracle parity across odd/even
        //    ROIs & row_steps, UYVY == R8 bit-exact, and 3-way uneven split merge parity.
        let w = 40usize;
        let h = 25usize;
        let r8_stride = w / 4 + 2;
        let uyvy_stride = w / 2 + 2;
        let mut r8_u32 = vec![0xAAAA_AAAAu32; h * r8_stride];
        let mut uyvy_u32 = vec![0xBBBB_BBBBu32; h * uyvy_stride];
        let mut y_plane = vec![0u8; h * w];
        for y in 0..h {
            for x in 0..w {
                y_plane[y * w + x] = ((x * 17 + y * 23 + ((x / 5 + y / 4) & 1) * 120) & 0xFF) as u8;
            }
            for wx in 0..(w / 4) {
                let b = &y_plane[y * w + wx * 4..y * w + wx * 4 + 4];
                r8_u32[y * r8_stride + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
            for wx in 0..(w / 2) {
                let y0 = y_plane[y * w + wx * 2] as u32;
                let y1 = y_plane[y * w + wx * 2 + 1] as u32;
                uyvy_u32[y * uyvy_stride + wx] = 128 | (y0 << 8) | (128 << 16) | (y1 << 24);
            }
        }

        for &(rx, ry, rw, rh, step) in &[
            (0usize, 0usize, w, h, 1usize),
            (3, 2, 29, 17, 1),
            (5, 3, 21, 15, 2),
            (4, 1, 19, 20, 3),
        ] {
            let mut want = FocusSharpnessStats::empty();
            let ix0 = rx.max(1);
            let ix1 = (rx + rw).min(w - 1);
            let iy0 = ry.max(1);
            let iy1 = (ry + rh).min(h - 1);
            for y in iy0..iy1 {
                if y % step != 0 {
                    continue;
                }
                for x in ix0..ix1 {
                    let c = y_plane[y * w + x] as u32;
                    let l = y_plane[y * w + x - 1] as u32;
                    let r = y_plane[y * w + x + 1] as u32;
                    let u = y_plane[(y - 1) * w + x] as u32;
                    let d = y_plane[(y + 1) * w + x] as u32;
                    let g = (c * 4).abs_diff(l + r + u + d);
                    want.grad_energy += g as u64;
                    want.sample_count += 1;
                    if g as u16 > want.max_grad {
                        want.max_grad = g as u16;
                    }
                }
            }

            let got_uyvy =
                uyvy_focus_sharpness_band(&uyvy_u32, uyvy_stride, w, h, rx, ry, rw, rh, 0..h, step);
            let got_r8 =
                r8_focus_sharpness_band(&r8_u32, r8_stride, w, h, rx, ry, rw, rh, 0..h, step);
            assert_eq!(
                got_uyvy, want,
                "uyvy focus oracle ({rx},{ry},{rw},{rh}) step={step}"
            );
            assert_eq!(
                got_r8, want,
                "r8 focus oracle ({rx},{ry},{rw},{rh}) step={step}"
            );

            // 3-way uneven band splits (non-multiples of step) merge bit-exact.
            let mut m_uyvy =
                uyvy_focus_sharpness_band(&uyvy_u32, uyvy_stride, w, h, rx, ry, rw, rh, 0..7, step);
            m_uyvy.merge(uyvy_focus_sharpness_band(
                &uyvy_u32,
                uyvy_stride,
                w,
                h,
                rx,
                ry,
                rw,
                rh,
                7..16,
                step,
            ));
            m_uyvy.merge(uyvy_focus_sharpness_band(
                &uyvy_u32,
                uyvy_stride,
                w,
                h,
                rx,
                ry,
                rw,
                rh,
                16..h,
                step,
            ));
            assert_eq!(m_uyvy, want, "uyvy focus 3-way merge");

            let m_r8 =
                r8_focus_sharpness_band(&r8_u32, r8_stride, w, h, rx, ry, rw, rh, 0..7, step)
                    .merged(r8_focus_sharpness_band(
                        &r8_u32,
                        r8_stride,
                        w,
                        h,
                        rx,
                        ry,
                        rw,
                        rh,
                        7..16,
                        step,
                    ))
                    .merged(r8_focus_sharpness_band(
                        &r8_u32,
                        r8_stride,
                        w,
                        h,
                        rx,
                        ry,
                        rw,
                        rh,
                        16..h,
                        step,
                    ));
            assert_eq!(m_r8, want, "r8 focus 3-way merge");
        }

        // 4. Sharp-vs-blurred monotonicity: sharp checkerboard > 1x blur > 2x blur > flat == 0.
        let (bw, bh) = (32usize, 32usize);
        let bstride = bw / 4;
        let mut sharp = vec![0u32; bh * bstride];
        for y in 0..bh {
            for wx in 0..bstride {
                let mut p = [0u8; 4];
                for (k, slot) in p.iter_mut().enumerate() {
                    let x = wx * 4 + k;
                    *slot = if ((x / 4 + y / 4) & 1) == 0 { 20 } else { 235 };
                }
                sharp[y * bstride + wx] = u32::from_le_bytes(p);
            }
        }
        let mut blur1 = vec![0u32; bh * bstride];
        let mut blur2 = vec![0u32; bh * bstride];
        r8_box_blur_3x3_band(&sharp, bstride, bw, bh, &mut blur1, bstride, 0..bh);
        r8_box_blur_3x3_band(&blur1, bstride, bw, bh, &mut blur2, bstride, 0..bh);
        let flat = vec![0x8080_8080u32; bh * bstride];

        let s_sharp = r8_focus_sharpness_band(&sharp, bstride, bw, bh, 4, 4, 24, 24, 0..bh, 1)
            .mean_sharpness_x100();
        let s_blur1 = r8_focus_sharpness_band(&blur1, bstride, bw, bh, 4, 4, 24, 24, 0..bh, 1)
            .mean_sharpness_x100();
        let s_blur2 = r8_focus_sharpness_band(&blur2, bstride, bw, bh, 4, 4, 24, 24, 0..bh, 1)
            .mean_sharpness_x100();
        let s_flat = r8_focus_sharpness_band(&flat, bstride, bw, bh, 4, 4, 24, 24, 0..bh, 1)
            .mean_sharpness_x100();
        assert!(
            s_sharp > s_blur1 && s_blur1 > s_blur2 && s_blur2 > s_flat && s_flat == 0,
            "monotonicity failed: sharp={s_sharp} blur1={s_blur1} blur2={s_blur2} flat={s_flat}"
        );

        // 5. Large u64 grad_energy (> u32::MAX) exactness in mean_sharpness_x100 (zero __udivdi3).
        let big = FocusSharpnessStats {
            grad_energy: 12_345_678_901u64,
            sample_count: 1_000_000,
            max_grad: 1020,
        };
        let want_big = ((12_345_678_901u128 * 100 + 500_000) / 1_000_000) as u32;
        assert_eq!(big.mean_sharpness_x100(), want_big);
        assert_eq!(FocusSharpnessStats::empty().mean_sharpness_x100(), 0);
    }

    #[test]
    fn r8_sharpen_3x3_and_adaptive_thresh_5x5_match_oracle_and_splits() {
        // 1. Exhaustive exactness proof for / 25 reciprocal multiply over all 5x5 sums 0..=6375.
        for sum in 0u32..=6375 {
            assert_eq!((sum * 5243) >> 17, sum / 25, "trunc /25 at sum={sum}");
            assert_eq!(
                ((sum + 12) * 5243) >> 17,
                (sum + 12) / 25,
                "round /25 at sum={sum}"
            );
        }
        // Document why 17-bit reciprocal (* 5243 >> 17) is needed instead of * 2622 >> 16:
        assert_ne!((4699u32 * 2622) >> 16, 4699 / 25);

        // 2. r8_sharpen_3x3_band: oracle parity across sizes, padded strides, gains, tight dst, splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 2),
            (8, 3, 2, 1),
            (12, 7, 1, 3),
            (28, 17, 3, 2),
            (40, 21, 0, 2),
        ] {
            let rw = w / 4;
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src_u32 = vec![0xDEAD_BEEFu32; h * s_stride];
            let mut src_b = vec![0u8; h * w];
            for y in 0..h {
                for x in 0..w {
                    src_b[y * w + x] =
                        ((x * 29 + y * 43 + ((x ^ y) * 11) + ((x / 3 + y / 2) & 1) * 90) & 0xFF)
                            as u8;
                }
                for wx in 0..rw {
                    let b = &src_b[y * w + wx * 4..y * w + wx * 4 + 4];
                    src_u32[y * s_stride + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
            }

            for &amt in &[0u8, 1, 8, 16, 32, 64, 255] {
                let mut want = vec![0x5555_5555u32; h * d_stride];
                for y in 0..h {
                    for wx in 0..rw {
                        let mut out = [0u8; 4];
                        for (k, slot) in out.iter_mut().enumerate() {
                            let x = wx * 4 + k;
                            let c = src_b[y * w + x] as i32;
                            let mut sum = 0u32;
                            for dy in -1i32..=1 {
                                let sy = (y as i32 + dy).clamp(0, (h - 1) as i32) as usize;
                                for dx in -1i32..=1 {
                                    let sx = (x as i32 + dx).clamp(0, (w - 1) as i32) as usize;
                                    sum += src_b[sy * w + sx] as u32;
                                }
                            }
                            let blur = ((sum + 4) / 9) as i32;
                            let v = c + (((c - blur) * amt as i32) >> 4);
                            *slot = v.clamp(0, 255) as u8;
                        }
                        want[y * d_stride + wx] = u32::from_le_bytes(out);
                    }
                }

                let mut got = vec![0x5555_5555u32; h * d_stride];
                r8_sharpen_3x3_band(&src_u32, s_stride, w, h, amt, &mut got, d_stride, 0..h);
                assert_eq!(got, want, "r8_sharpen_3x3 {w}x{h} amt={amt}");

                // Tight last-row destination buffer.
                let tight_len = (h - 1) * d_stride + rw;
                let mut tight = vec![0x5555_5555u32; tight_len];
                r8_sharpen_3x3_band(&src_u32, s_stride, w, h, amt, &mut tight, d_stride, 0..h);
                assert_eq!(tight, want[..tight_len], "tight sharpen {w}x{h} amt={amt}");

                if h >= 3 {
                    let s1 = (h / 3).max(1);
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut sp = vec![0x5555_5555u32; h * d_stride];
                    let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                    r8_sharpen_3x3_band(&src_u32, s_stride, w, h, amt, b0, d_stride, 0..s1);
                    r8_sharpen_3x3_band(&src_u32, s_stride, w, h, amt, b1, d_stride, s1..s2);
                    if s2 < h {
                        r8_sharpen_3x3_band(&src_u32, s_stride, w, h, amt, b2, d_stride, s2..h);
                    }
                    assert_eq!(sp, want, "sharpen 3-way split {w}x{h} amt={amt}");
                }
            }
        }

        // 3. Sharpening a blurred checkerboard strictly raises measured focus sharpness.
        let (bw, bh) = (32usize, 32usize);
        let bstride = bw / 4;
        let mut checker = vec![0u32; bh * bstride];
        for y in 0..bh {
            for wx in 0..bstride {
                let mut p = [0u8; 4];
                for (k, slot) in p.iter_mut().enumerate() {
                    let x = wx * 4 + k;
                    *slot = if ((x / 4 + y / 4) & 1) == 0 { 40 } else { 215 };
                }
                checker[y * bstride + wx] = u32::from_le_bytes(p);
            }
        }
        let mut blurred = vec![0u32; bh * bstride];
        let mut sharpened = vec![0u32; bh * bstride];
        r8_box_blur_3x3_band(&checker, bstride, bw, bh, &mut blurred, bstride, 0..bh);
        r8_sharpen_3x3_band(
            &blurred,
            bstride,
            bw,
            bh,
            24,
            &mut sharpened,
            bstride,
            0..bh,
        );
        let s_blur = r8_focus_sharpness_band(&blurred, bstride, bw, bh, 4, 4, 24, 24, 0..bh, 1)
            .mean_sharpness_x100();
        let s_sharp = r8_focus_sharpness_band(&sharpened, bstride, bw, bh, 4, 4, 24, 24, 0..bh, 1)
            .mean_sharpness_x100();
        assert!(
            s_sharp > s_blur,
            "sharpen should raise focus sharpness: sharp={s_sharp} blur={s_blur}"
        );

        // 4. r8_adaptive_thresh_5x5_band: oracle parity across sizes, borders, offsets, invert, splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 1),
            (4, 5, 0, 2),
            (8, 3, 2, 1),
            (12, 9, 1, 3),
            (28, 17, 3, 2),
            (40, 21, 0, 2),
        ] {
            let rw = w / 4;
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src_u32 = vec![0xCAFE_BABEu32; h * s_stride];
            let mut src_b = vec![0u8; h * w];
            for y in 0..h {
                for x in 0..w {
                    src_b[y * w + x] =
                        ((x * 19 + y * 31 + ((x * 5 + y * 7) & 31) * 4) & 0xFF) as u8;
                }
                for wx in 0..rw {
                    let b = &src_b[y * w + wx * 4..y * w + wx * 4 + 4];
                    src_u32[y * s_stride + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
            }

            for &offset in &[i16::MIN, -256i16, -15, 0, 7, 256, i16::MAX] {
                for invert in [false, true] {
                    let mut want = vec![0x3333_3333u32; h * d_stride];
                    for y in 0..h {
                        for wx in 0..rw {
                            let mut out = [0u8; 4];
                            for (k, slot) in out.iter_mut().enumerate() {
                                let x = wx * 4 + k;
                                let c = src_b[y * w + x] as i32;
                                let mut sum = 0u32;
                                for dy in -2i32..=2 {
                                    let sy = (y as i32 + dy).clamp(0, (h - 1) as i32) as usize;
                                    for dx in -2i32..=2 {
                                        let sx = (x as i32 + dx).clamp(0, (w - 1) as i32) as usize;
                                        sum += src_b[sy * w + sx] as u32;
                                    }
                                }
                                let mean = ((sum + 12) / 25) as i32;
                                let pass = c > mean - offset as i32;
                                *slot = if pass ^ invert { 0xFF } else { 0x00 };
                            }
                            want[y * d_stride + wx] = u32::from_le_bytes(out);
                        }
                    }

                    let mut got = vec![0x3333_3333u32; h * d_stride];
                    r8_adaptive_thresh_5x5_band(
                        &src_u32,
                        s_stride,
                        w,
                        h,
                        offset,
                        invert,
                        &mut got,
                        d_stride,
                        0..h,
                    );
                    assert_eq!(
                        got, want,
                        "r8_adaptive_thresh_5x5 {w}x{h} off={offset} inv={invert}"
                    );

                    // Tight last-row destination buffer.
                    let tight_len = (h - 1) * d_stride + rw;
                    let mut tight = vec![0x3333_3333u32; tight_len];
                    r8_adaptive_thresh_5x5_band(
                        &src_u32,
                        s_stride,
                        w,
                        h,
                        offset,
                        invert,
                        &mut tight,
                        d_stride,
                        0..h,
                    );
                    assert_eq!(
                        tight,
                        want[..tight_len],
                        "tight thresh5x5 {w}x{h} off={offset} inv={invert}"
                    );

                    if h >= 3 {
                        let s1 = (h / 3).max(1);
                        let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                        let mut sp = vec![0x3333_3333u32; h * d_stride];
                        let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                        let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                        r8_adaptive_thresh_5x5_band(
                            &src_u32,
                            s_stride,
                            w,
                            h,
                            offset,
                            invert,
                            b0,
                            d_stride,
                            0..s1,
                        );
                        r8_adaptive_thresh_5x5_band(
                            &src_u32,
                            s_stride,
                            w,
                            h,
                            offset,
                            invert,
                            b1,
                            d_stride,
                            s1..s2,
                        );
                        if s2 < h {
                            r8_adaptive_thresh_5x5_band(
                                &src_u32,
                                s_stride,
                                w,
                                h,
                                offset,
                                invert,
                                b2,
                                d_stride,
                                s2..h,
                            );
                        }
                        assert_eq!(
                            sp, want,
                            "thresh5x5 3-way split {w}x{h} off={offset} inv={invert}"
                        );
                    }
                }
            }
        }

        // 5. Shadow-immune dark-stroke detection under strong lighting gradient.
        let (gw, gh) = (32usize, 16usize);
        let gstride = gw / 4;
        let mut grad = vec![0u32; gh * gstride];
        for y in 0..gh {
            for wx in 0..gstride {
                let mut p = [0u8; 4];
                for (k, slot) in p.iter_mut().enumerate() {
                    let x = wx * 4 + k;
                    let bg = 70 + (x * 5) as u8;
                    // 1-px vertical dark strokes at x = 8 (dim side) and x = 24 (bright side).
                    *slot = if x == 8 || x == 24 { bg - 45 } else { bg };
                }
                grad[y * gstride + wx] = u32::from_le_bytes(p);
            }
        }
        let mut bin = vec![0u32; gh * gstride];
        r8_adaptive_thresh_5x5_band(&grad, gstride, gw, gh, 12, true, &mut bin, gstride, 0..gh);
        let mid_row = &bin[8 * gstride..9 * gstride];
        let px_at = |x: usize| (mid_row[x / 4] >> ((x & 3) * 8)) & 0xFF;
        assert_eq!(px_at(8), 0xFF);
        assert_eq!(px_at(24), 0xFF);
        assert_eq!(px_at(4), 0x00);
        assert_eq!(px_at(28), 0x00);

        // 6. Invalid inputs leave destination untouched.
        let sentinel = [0xA5A5_A5A5u32; 8];
        let mut dst = sentinel;
        let src_ok = [0u32; 8];
        r8_sharpen_3x3_band(&src_ok, 1, 0, 2, 16, &mut dst, 1, 0..2);
        r8_sharpen_3x3_band(&src_ok, 2, 6, 2, 16, &mut dst, 2, 0..2);
        r8_sharpen_3x3_band(&src_ok, 1, 4, 2, 16, &mut dst, 1, 0..3);
        r8_sharpen_3x3_band(&src_ok[..1], 1, 4, 2, 16, &mut dst, 1, 0..2);
        r8_adaptive_thresh_5x5_band(&src_ok, 1, 0, 2, 8, false, &mut dst, 1, 0..2);
        r8_adaptive_thresh_5x5_band(&src_ok, 2, 6, 2, 8, false, &mut dst, 2, 0..2);
        r8_adaptive_thresh_5x5_band(&src_ok, 1, 4, 2, 8, false, &mut dst, 1, 0..3);
        r8_adaptive_thresh_5x5_band(&src_ok[..1], 1, 4, 2, 8, false, &mut dst, 1, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_gray_morph_3x3_and_mask_to_bitplane_match_oracles_and_splits() {
        // 1. Exhaustive 65,536-pair verification of 4-lane SWAR u8x4_min & u8x4_max across all
        //    4 byte lanes simultaneously (including reversed/crossed high-bit lanes).
        for a in 0u32..=255 {
            for b in 0u32..=255 {
                let a2 = 255 - a;
                let b2 = b ^ 0x80;
                let a3 = a.wrapping_mul(3) & 0xFF;
                let b3 = b.wrapping_mul(5) & 0xFF;
                let wa = a | (a2 << 8) | (a3 << 16) | (b << 24);
                let wb = b | (b2 << 8) | (b3 << 16) | (a << 24);
                let want_min = a.min(b) | (a2.min(b2) << 8) | (a3.min(b3) << 16) | (b.min(a) << 24);
                let want_max = a.max(b) | (a2.max(b2) << 8) | (a3.max(b3) << 16) | (b.max(a) << 24);
                assert_eq!(u8x4_min(wa, wb), want_min, "u8x4_min a={a} b={b}");
                assert_eq!(u8x4_max(wa, wb), want_max, "u8x4_max a={a} b={b}");
            }
        }

        // 2. Exhaustive verification of u8x4_nz_nibble across boundary byte values.
        let vals: [u8; 7] = [0, 1, 2, 127, 128, 254, 255];
        for &v0 in &vals {
            for &v1 in &vals {
                for &v2 in &vals {
                    for &v3 in &vals {
                        let w = u32::from_le_bytes([v0, v1, v2, v3]);
                        let want = u32::from(v0 != 0)
                            | (u32::from(v1 != 0) << 1)
                            | (u32::from(v2 != 0) << 2)
                            | (u32::from(v3 != 0) << 3);
                        assert_eq!(u8x4_nz_nibble(w), want, "nz_nibble {w:#010x}");
                    }
                }
            }
        }

        // 3. r8_gray_erode_3x3_band & r8_gray_dilate_3x3_band: grayscale oracle, tight dst, splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 2),
            (8, 3, 2, 1),
            (12, 7, 1, 3),
            (28, 17, 3, 2),
            (40, 21, 0, 2),
        ] {
            let rw = w / 4;
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src_u32 = vec![0xDEAD_BEEFu32; h * s_stride];
            let mut src_b = vec![0u8; h * w];
            for y in 0..h {
                for x in 0..w {
                    src_b[y * w + x] =
                        ((x * 37 + y * 53 + ((x ^ y) * 17) + ((x / 3 + y / 4) & 1) * 110) & 0xFF)
                            as u8;
                }
                for wx in 0..rw {
                    let b = &src_b[y * w + wx * 4..y * w + wx * 4 + 4];
                    src_u32[y * s_stride + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
            }

            let mut want_erode = vec![0x5555_5555u32; h * d_stride];
            let mut want_dilate = vec![0x5555_5555u32; h * d_stride];
            for y in 0..h {
                for wx in 0..rw {
                    let mut oe = [0u8; 4];
                    let mut od = [0u8; 4];
                    for k in 0..4 {
                        let x = wx * 4 + k;
                        let mut mn = 255u8;
                        let mut mx = 0u8;
                        for dy in -1i32..=1 {
                            let sy = (y as i32 + dy).clamp(0, (h - 1) as i32) as usize;
                            for dx in -1i32..=1 {
                                let sx = (x as i32 + dx).clamp(0, (w - 1) as i32) as usize;
                                let v = src_b[sy * w + sx];
                                mn = mn.min(v);
                                mx = mx.max(v);
                            }
                        }
                        oe[k] = mn;
                        od[k] = mx;
                        assert!(mn <= src_b[y * w + x] && src_b[y * w + x] <= mx);
                    }
                    want_erode[y * d_stride + wx] = u32::from_le_bytes(oe);
                    want_dilate[y * d_stride + wx] = u32::from_le_bytes(od);
                }
            }

            let mut got_e = vec![0x5555_5555u32; h * d_stride];
            let mut got_d = vec![0x5555_5555u32; h * d_stride];
            r8_gray_erode_3x3_band(&src_u32, s_stride, w, h, &mut got_e, d_stride, 0..h);
            r8_gray_dilate_3x3_band(&src_u32, s_stride, w, h, &mut got_d, d_stride, 0..h);
            assert_eq!(got_e, want_erode, "gray erode {w}x{h}");
            assert_eq!(got_d, want_dilate, "gray dilate {w}x{h}");

            // Tight last-row destination buffer.
            let tight_len = (h - 1) * d_stride + rw;
            let mut tight_e = vec![0x5555_5555u32; tight_len];
            let mut tight_d = vec![0x5555_5555u32; tight_len];
            r8_gray_erode_3x3_band(&src_u32, s_stride, w, h, &mut tight_e, d_stride, 0..h);
            r8_gray_dilate_3x3_band(&src_u32, s_stride, w, h, &mut tight_d, d_stride, 0..h);
            assert_eq!(tight_e, want_erode[..tight_len], "tight erode {w}x{h}");
            assert_eq!(tight_d, want_dilate[..tight_len], "tight dilate {w}x{h}");

            if h >= 3 {
                let s1 = (h / 3).max(1);
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp_e = vec![0x5555_5555u32; h * d_stride];
                let mut sp_d = vec![0x5555_5555u32; h * d_stride];
                {
                    let (b0, rest) = sp_e.split_at_mut(s1 * d_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                    r8_gray_erode_3x3_band(&src_u32, s_stride, w, h, b0, d_stride, 0..s1);
                    r8_gray_erode_3x3_band(&src_u32, s_stride, w, h, b1, d_stride, s1..s2);
                    if s2 < h {
                        r8_gray_erode_3x3_band(&src_u32, s_stride, w, h, b2, d_stride, s2..h);
                    }
                }
                {
                    let (b0, rest) = sp_d.split_at_mut(s1 * d_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                    r8_gray_dilate_3x3_band(&src_u32, s_stride, w, h, b0, d_stride, 0..s1);
                    r8_gray_dilate_3x3_band(&src_u32, s_stride, w, h, b1, d_stride, s1..s2);
                    if s2 < h {
                        r8_gray_dilate_3x3_band(&src_u32, s_stride, w, h, b2, d_stride, s2..h);
                    }
                }
                assert_eq!(sp_e, want_erode, "erode 3-way split {w}x{h}");
                assert_eq!(sp_d, want_dilate, "dilate 3-way split {w}x{h}");
            }
        }

        // 4. Binary opening (erode -> dilate) matches mcu binary morph & removes 1-px noise specks.
        let (mw, mh) = (32usize, 16usize);
        let mstride = mw / 4;
        let mut mask_b = vec![0u8; mw * mh];
        for y in 4..12 {
            for x in 8..16 {
                mask_b[y * mw + x] = 0xFF;
            }
        }
        // Isolated 1-px noise specks outside the block.
        mask_b[2 * mw + 2] = 0xFF;
        mask_b[13 * mw + 27] = 0xFF;
        let mut mask_u32 = vec![0u32; mh * mstride];
        for y in 0..mh {
            for wx in 0..mstride {
                let b = &mask_b[y * mw + wx * 4..y * mw + wx * 4 + 4];
                mask_u32[y * mstride + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
        }
        let mut g_eroded = vec![0u32; mh * mstride];
        let mut g_opened = vec![0u32; mh * mstride];
        let mut b_eroded = vec![0u32; mh * mstride];
        let mut b_opened = vec![0u32; mh * mstride];
        r8_gray_erode_3x3_band(&mask_u32, mstride, mw, mh, &mut g_eroded, mstride, 0..mh);
        r8_gray_dilate_3x3_band(&g_eroded, mstride, mw, mh, &mut g_opened, mstride, 0..mh);
        crate::mcu::r8_erode_3x3_band(&mask_u32, mstride, &mut b_eroded, mstride, mw, mh, 0..mh);
        crate::mcu::r8_dilate_3x3_band(&b_eroded, mstride, &mut b_opened, mstride, mw, mh, 0..mh);
        assert_eq!(g_eroded, b_eroded);
        assert_eq!(g_opened, b_opened);
        // Specks gone, interior block preserved.
        let opened_px =
            |x: usize, y: usize| (g_opened[y * mstride + x / 4] >> ((x & 3) * 8)) & 0xFF;
        assert_eq!(opened_px(2, 2), 0x00);
        assert_eq!(opened_px(27, 13), 0x00);
        assert_eq!(opened_px(10, 8), 0xFF);

        // 5. r8_mask_to_bitplane_band: oracle across full 32-px & partial-tail widths, padded
        //    strides, arbitrary non-zero bytes, tight last-row dst, and 3-way splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (8, 2, 1, 1),
            (12, 3, 2, 0),
            (28, 5, 1, 2),
            (32, 6, 0, 1),
            (36, 7, 3, 2),
            (64, 9, 2, 1),
            (100, 11, 1, 2),
        ] {
            let s_rw = w / 4;
            let d_rw = w.div_ceil(32);
            let s_stride = s_rw + s_pad;
            let d_stride = d_rw + d_pad;
            let mut src_u32 = vec![0xFFFF_FFFFu32; h * s_stride];
            let mut src_b = vec![0u8; h * w];
            for y in 0..h {
                for x in 0..w {
                    // Mix of 0 and varied non-zero values (1, 2, 127, 128, 254, 255).
                    let hval = (x * 13 + y * 29 + (x ^ y) * 7) % 11;
                    src_b[y * w + x] = match hval {
                        0..=4 => 0,
                        5 => 1,
                        6 => 2,
                        7 => 127,
                        8 => 128,
                        9 => 254,
                        _ => 255,
                    };
                }
                for wx in 0..s_rw {
                    let b = &src_b[y * w + wx * 4..y * w + wx * 4 + 4];
                    src_u32[y * s_stride + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
            }

            let mut want = vec![0x7777_7777u32; h * d_stride];
            for y in 0..h {
                for dw in 0..d_rw {
                    let mut word = 0u32;
                    for bit in 0..32 {
                        let x = dw * 32 + bit;
                        if x < w && src_b[y * w + x] != 0 {
                            word |= 1u32 << bit;
                        }
                    }
                    want[y * d_stride + dw] = word;
                }
            }

            let mut got = vec![0x7777_7777u32; h * d_stride];
            r8_mask_to_bitplane_band(&src_u32, s_stride, w, h, &mut got, d_stride, 0..h);
            assert_eq!(got, want, "bitplane {w}x{h}");

            // Tight last-row destination buffer.
            let tight_len = (h - 1) * d_stride + d_rw;
            let mut tight = vec![0x7777_7777u32; tight_len];
            r8_mask_to_bitplane_band(&src_u32, s_stride, w, h, &mut tight, d_stride, 0..h);
            assert_eq!(tight, want[..tight_len], "tight bitplane {w}x{h}");

            if h >= 3 {
                let s1 = (h / 3).max(1);
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp = vec![0x7777_7777u32; h * d_stride];
                let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_mask_to_bitplane_band(&src_u32, s_stride, w, h, b0, d_stride, 0..s1);
                r8_mask_to_bitplane_band(&src_u32, s_stride, w, h, b1, d_stride, s1..s2);
                if s2 < h {
                    r8_mask_to_bitplane_band(&src_u32, s_stride, w, h, b2, d_stride, s2..h);
                }
                assert_eq!(sp, want, "bitplane 3-way split {w}x{h}");
            }
        }

        // 6. Invalid inputs leave destination untouched.
        let sentinel = [0xA5A5_A5A5u32; 8];
        let mut dst = sentinel;
        let src_ok = [0u32; 16];
        r8_gray_erode_3x3_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_gray_erode_3x3_band(&src_ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_gray_dilate_3x3_band(&src_ok, 1, 4, 2, &mut dst, 1, 0..3);
        r8_gray_dilate_3x3_band(&src_ok[..1], 1, 4, 2, &mut dst, 1, 0..2);
        r8_mask_to_bitplane_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_mask_to_bitplane_band(&src_ok, 2, 6, 2, &mut dst, 1, 0..2);
        r8_mask_to_bitplane_band(&src_ok, 8, 32, 2, &mut dst, 0, 0..2);
        r8_mask_to_bitplane_band(&src_ok[..7], 8, 32, 2, &mut dst, 1, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn bitplane_morph_3x3_and_unpack_match_oracles_roundtrip_and_splits() {
        // 1. Exhaustive verification of nibble_to_u8x4 for all 16 nibbles (with dirty upper bits).
        for n in 0u32..16 {
            let want = u32::from_le_bytes([
                if (n & 1) != 0 { 0xFF } else { 0x00 },
                if (n & 2) != 0 { 0xFF } else { 0x00 },
                if (n & 4) != 0 { 0xFF } else { 0x00 },
                if (n & 8) != 0 { 0xFF } else { 0x00 },
            ]);
            assert_eq!(nibble_to_u8x4(n), want, "nibble {n}");
            assert_eq!(nibble_to_u8x4(n | 0xABCD_EF00), want, "dirty nibble {n}");
        }

        // 2. bitplane_erode_3x3_band & bitplane_dilate_3x3_band: arbitrary widths (including
        //    non-multiples of 4 and 32), dirty unused tail bits in src, padded strides, tight dst,
        //    and 3-way splits.
        for &(w, h, s_pad, d_pad) in &[
            (1usize, 1usize, 0usize, 0usize),
            (1, 4, 1, 1),
            (3, 2, 0, 2),
            (4, 1, 1, 0),
            (4, 5, 1, 2),
            (7, 3, 2, 1),
            (31, 6, 0, 1),
            (32, 5, 1, 2),
            (33, 7, 2, 0),
            (36, 9, 1, 1),
            (64, 11, 2, 2),
            (100, 13, 1, 2),
        ] {
            let rw = w.div_ceil(32);
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let last_bit = (w - 1) & 31;
            let tail_mask = u32::MAX >> (31 - last_bit);

            let mut src_bits = vec![false; h * w];
            let mut src_u32 = vec![0xDEAD_BEEFu32; h * s_stride];
            for y in 0..h {
                for x in 0..w {
                    src_bits[y * w + x] = ((x * 17 + y * 29 + (x ^ y) * 5) % 5) < 2;
                }
                for wx in 0..rw {
                    // Deliberately set dirty upper tail bits on the final word (alternating
                    // 0xFFFF_FFFF / 0xAAAA_AAAA) to prove they never leak into valid pixels.
                    let mut word = if wx + 1 == rw {
                        let dirty = if (y & 1) == 0 {
                            0xFFFF_FFFFu32
                        } else {
                            0xAAAA_AAAAu32
                        };
                        dirty & !tail_mask
                    } else {
                        0u32
                    };
                    for bit in 0..32 {
                        let x = wx * 32 + bit;
                        if x < w && src_bits[y * w + x] {
                            word |= 1u32 << bit;
                        }
                    }
                    src_u32[y * s_stride + wx] = word;
                }
            }

            let mut want_e = vec![0x5555_5555u32; h * d_stride];
            let mut want_d = vec![0x5555_5555u32; h * d_stride];
            for y in 0..h {
                for wx in 0..rw {
                    let mut we = 0u32;
                    let mut wd = 0u32;
                    for bit in 0..32 {
                        let x = wx * 32 + bit;
                        if x >= w {
                            break;
                        }
                        let mut all_one = true;
                        let mut any_one = false;
                        for dy in -1i32..=1 {
                            let sy = (y as i32 + dy).clamp(0, (h - 1) as i32) as usize;
                            for dx in -1i32..=1 {
                                let sx = (x as i32 + dx).clamp(0, (w - 1) as i32) as usize;
                                let v = src_bits[sy * w + sx];
                                all_one &= v;
                                any_one |= v;
                            }
                        }
                        if all_one {
                            we |= 1u32 << bit;
                        }
                        if any_one {
                            wd |= 1u32 << bit;
                        }
                    }
                    want_e[y * d_stride + wx] = we;
                    want_d[y * d_stride + wx] = wd;
                }
            }

            let mut got_e = vec![0x5555_5555u32; h * d_stride];
            let mut got_d = vec![0x5555_5555u32; h * d_stride];
            bitplane_erode_3x3_band(&src_u32, s_stride, w, h, &mut got_e, d_stride, 0..h);
            bitplane_dilate_3x3_band(&src_u32, s_stride, w, h, &mut got_d, d_stride, 0..h);
            assert_eq!(got_e, want_e, "bitplane erode {w}x{h}");
            assert_eq!(got_d, want_d, "bitplane dilate {w}x{h}");

            // Tight last-row destination buffer.
            let tight_len = (h - 1) * d_stride + rw;
            let mut tight_e = vec![0x5555_5555u32; tight_len];
            let mut tight_d = vec![0x5555_5555u32; tight_len];
            bitplane_erode_3x3_band(&src_u32, s_stride, w, h, &mut tight_e, d_stride, 0..h);
            bitplane_dilate_3x3_band(&src_u32, s_stride, w, h, &mut tight_d, d_stride, 0..h);
            assert_eq!(tight_e, want_e[..tight_len], "tight bp erode {w}x{h}");
            assert_eq!(tight_d, want_d[..tight_len], "tight bp dilate {w}x{h}");

            if h >= 3 {
                let s1 = (h / 3).max(1);
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp_e = vec![0x5555_5555u32; h * d_stride];
                let mut sp_d = vec![0x5555_5555u32; h * d_stride];
                {
                    let (b0, rest) = sp_e.split_at_mut(s1 * d_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                    bitplane_erode_3x3_band(&src_u32, s_stride, w, h, b0, d_stride, 0..s1);
                    bitplane_erode_3x3_band(&src_u32, s_stride, w, h, b1, d_stride, s1..s2);
                    if s2 < h {
                        bitplane_erode_3x3_band(&src_u32, s_stride, w, h, b2, d_stride, s2..h);
                    }
                }
                {
                    let (b0, rest) = sp_d.split_at_mut(s1 * d_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                    bitplane_dilate_3x3_band(&src_u32, s_stride, w, h, b0, d_stride, 0..s1);
                    bitplane_dilate_3x3_band(&src_u32, s_stride, w, h, b1, d_stride, s1..s2);
                    if s2 < h {
                        bitplane_dilate_3x3_band(&src_u32, s_stride, w, h, b2, d_stride, s2..h);
                    }
                }
                assert_eq!(sp_e, want_e, "bp erode 3-way split {w}x{h}");
                assert_eq!(sp_d, want_d, "bp dilate 3-way split {w}x{h}");
            }
        }

        // 3. Bit-exact equivalence between R8 morphology + bitplane morphology + bitplane_to_r8
        //    unpack round-trip (including 3-way split unpack & tight dst).
        for &(w, h, bp_pad, r8_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (12, 4, 1, 2),
            (28, 7, 2, 1),
            (32, 6, 0, 2),
            (36, 9, 1, 1),
            (64, 10, 2, 2),
            (100, 12, 1, 3),
        ] {
            let r8_rw = w / 4;
            let bp_rw = w.div_ceil(32);
            let r8_stride = r8_rw + r8_pad;
            let bp_stride = bp_rw + bp_pad;

            let mut r8_mask = vec![0x3333_3333u32; h * r8_stride];
            for y in 0..h {
                for wx in 0..r8_rw {
                    let mut bytes = [0u8; 4];
                    for (k, slot) in bytes.iter_mut().enumerate() {
                        let x = wx * 4 + k;
                        let on = ((x * 11 + y * 19 + ((x / 3 + y / 2) & 1) * 7) % 5) < 2;
                        *slot = if on { 0xFF } else { 0x00 };
                    }
                    r8_mask[y * r8_stride + wx] = u32::from_le_bytes(bytes);
                }
            }

            // Pack -> bitplane erode/dilate/open -> unpack must match R8 erode/dilate/open bit-exact.
            let mut bp = vec![0x7777_7777u32; h * bp_stride];
            r8_mask_to_bitplane_band(&r8_mask, r8_stride, w, h, &mut bp, bp_stride, 0..h);

            // Round-trip unpack check (also verify padded words untouched & tight dst & 3-way split).
            let mut unpacked = vec![0x3333_3333u32; h * r8_stride];
            bitplane_to_r8_mask_band(&bp, bp_stride, w, h, &mut unpacked, r8_stride, 0..h);
            assert_eq!(unpacked, r8_mask, "round-trip pack/unpack {w}x{h}");

            let tight_len = (h - 1) * r8_stride + r8_rw;
            let mut tight_u = vec![0x3333_3333u32; tight_len];
            bitplane_to_r8_mask_band(&bp, bp_stride, w, h, &mut tight_u, r8_stride, 0..h);
            assert_eq!(tight_u, r8_mask[..tight_len], "tight unpack {w}x{h}");

            if h >= 3 {
                let s1 = (h / 3).max(1);
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp_u = vec![0x3333_3333u32; h * r8_stride];
                let (b0, rest) = sp_u.split_at_mut(s1 * r8_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * r8_stride);
                bitplane_to_r8_mask_band(&bp, bp_stride, w, h, b0, r8_stride, 0..s1);
                bitplane_to_r8_mask_band(&bp, bp_stride, w, h, b1, r8_stride, s1..s2);
                if s2 < h {
                    bitplane_to_r8_mask_band(&bp, bp_stride, w, h, b2, r8_stride, s2..h);
                }
                assert_eq!(sp_u, r8_mask, "unpack 3-way split {w}x{h}");
            }

            // Compare R8 erode -> pack vs bitplane erode, and R8 dilate -> pack vs bitplane dilate.
            let mut r8_e = vec![0x3333_3333u32; h * r8_stride];
            let mut r8_d = vec![0x3333_3333u32; h * r8_stride];
            let mut r8_open = vec![0x3333_3333u32; h * r8_stride];
            r8_gray_erode_3x3_band(&r8_mask, r8_stride, w, h, &mut r8_e, r8_stride, 0..h);
            r8_gray_dilate_3x3_band(&r8_mask, r8_stride, w, h, &mut r8_d, r8_stride, 0..h);
            r8_gray_dilate_3x3_band(&r8_e, r8_stride, w, h, &mut r8_open, r8_stride, 0..h);

            let mut bp_from_r8_e = vec![0x7777_7777u32; h * bp_stride];
            let mut bp_from_r8_d = vec![0x7777_7777u32; h * bp_stride];
            r8_mask_to_bitplane_band(&r8_e, r8_stride, w, h, &mut bp_from_r8_e, bp_stride, 0..h);
            r8_mask_to_bitplane_band(&r8_d, r8_stride, w, h, &mut bp_from_r8_d, bp_stride, 0..h);

            let mut bp_e = vec![0x7777_7777u32; h * bp_stride];
            let mut bp_d = vec![0x7777_7777u32; h * bp_stride];
            let mut bp_open = vec![0x7777_7777u32; h * bp_stride];
            bitplane_erode_3x3_band(&bp, bp_stride, w, h, &mut bp_e, bp_stride, 0..h);
            bitplane_dilate_3x3_band(&bp, bp_stride, w, h, &mut bp_d, bp_stride, 0..h);
            bitplane_dilate_3x3_band(&bp_e, bp_stride, w, h, &mut bp_open, bp_stride, 0..h);

            assert_eq!(bp_e, bp_from_r8_e, "bp_erode == pack(r8_erode) {w}x{h}");
            assert_eq!(bp_d, bp_from_r8_d, "bp_dilate == pack(r8_dilate) {w}x{h}");

            let mut unpacked_open = vec![0x3333_3333u32; h * r8_stride];
            bitplane_to_r8_mask_band(
                &bp_open,
                bp_stride,
                w,
                h,
                &mut unpacked_open,
                r8_stride,
                0..h,
            );
            assert_eq!(unpacked_open, r8_open, "unpack(bp_open) == r8_open {w}x{h}");
        }

        // 4. Invalid inputs leave destination untouched.
        let sentinel = [0xA5A5_A5A5u32; 8];
        let mut dst = sentinel;
        let src_ok = [0u32; 8];
        bitplane_erode_3x3_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        bitplane_erode_3x3_band(&src_ok, 1, 32, 0, &mut dst, 1, 0..1);
        bitplane_dilate_3x3_band(&src_ok, 1, 32, 2, &mut dst, 1, 0..3);
        bitplane_dilate_3x3_band(&src_ok[..1], 1, 32, 2, &mut dst, 1, 0..2);
        bitplane_to_r8_mask_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        bitplane_to_r8_mask_band(&src_ok, 1, 6, 2, &mut dst, 2, 0..2);
        bitplane_to_r8_mask_band(&src_ok, 0, 32, 2, &mut dst, 8, 0..2);
        bitplane_to_r8_mask_band(&src_ok, 1, 32, 2, &mut dst[..7], 8, 0..1);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn fused_adaptive_thresh_5x5_to_bitplane_and_popcount_match_oracles_and_splits() {
        // 1. r8_adaptive_thresh_5x5_to_bitplane_band == r8_mask_to_bitplane_band(
        //    r8_adaptive_thresh_5x5_band(...)) bit-for-bit across widths (4..100), heights (1..17),
        //    padded strides, tight dst, offsets, invert=false/true, and 3-way splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 1),
            (8, 3, 2, 0),
            (12, 5, 1, 2),
            (28, 7, 2, 1),
            (32, 6, 0, 2),
            (36, 9, 1, 1),
            (64, 11, 2, 2),
            (100, 17, 1, 3),
        ] {
            let s_rw = w / 4;
            let d_rw = w.div_ceil(32);
            let s_stride = s_rw + s_pad;
            let d_stride = d_rw + d_pad;
            let last_bit = (w - 1) & 31;
            let tail_mask = u32::MAX >> (31 - last_bit);

            let mut src_u32 = vec![0xCAFE_BABEu32; h * s_stride];
            for y in 0..h {
                for wx in 0..s_rw {
                    let mut p = [0u8; 4];
                    for (k, slot) in p.iter_mut().enumerate() {
                        let x = wx * 4 + k;
                        *slot = ((x * 23 + y * 37 + ((x ^ y) * 13) + ((x / 5 + y / 3) & 1) * 95)
                            & 0xFF) as u8;
                    }
                    src_u32[y * s_stride + wx] = u32::from_le_bytes(p);
                }
            }

            let mut r8_tmp = vec![0u32; h * s_rw];
            for &offset in &[i16::MIN, -256i16, -15, 0, 7, 256, i16::MAX] {
                for invert in [false, true] {
                    r8_adaptive_thresh_5x5_band(
                        &src_u32,
                        s_stride,
                        w,
                        h,
                        offset,
                        invert,
                        &mut r8_tmp,
                        s_rw,
                        0..h,
                    );
                    let mut want = vec![0x7777_7777u32; h * d_stride];
                    r8_mask_to_bitplane_band(&r8_tmp, s_rw, w, h, &mut want, d_stride, 0..h);

                    let mut got = vec![0x7777_7777u32; h * d_stride];
                    r8_adaptive_thresh_5x5_to_bitplane_band(
                        &src_u32,
                        s_stride,
                        w,
                        h,
                        offset,
                        invert,
                        &mut got,
                        d_stride,
                        0..h,
                    );
                    assert_eq!(
                        got, want,
                        "fused thresh->bp {w}x{h} off={offset} inv={invert}"
                    );
                    // Verify upper unused bits on final word per row are strictly 0 even when invert=true.
                    for y in 0..h {
                        assert_eq!(got[y * d_stride + d_rw - 1] & !tail_mask, 0);
                    }

                    // Tight last-row destination buffer.
                    let tight_len = (h - 1) * d_stride + d_rw;
                    let mut tight = vec![0x7777_7777u32; tight_len];
                    r8_adaptive_thresh_5x5_to_bitplane_band(
                        &src_u32,
                        s_stride,
                        w,
                        h,
                        offset,
                        invert,
                        &mut tight,
                        d_stride,
                        0..h,
                    );
                    assert_eq!(
                        tight,
                        want[..tight_len],
                        "tight fused {w}x{h} off={offset} inv={invert}"
                    );

                    if h >= 3 {
                        let s1 = (h / 3).max(1);
                        let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                        let mut sp = vec![0x7777_7777u32; h * d_stride];
                        let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                        let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                        r8_adaptive_thresh_5x5_to_bitplane_band(
                            &src_u32,
                            s_stride,
                            w,
                            h,
                            offset,
                            invert,
                            b0,
                            d_stride,
                            0..s1,
                        );
                        r8_adaptive_thresh_5x5_to_bitplane_band(
                            &src_u32,
                            s_stride,
                            w,
                            h,
                            offset,
                            invert,
                            b1,
                            d_stride,
                            s1..s2,
                        );
                        if s2 < h {
                            r8_adaptive_thresh_5x5_to_bitplane_band(
                                &src_u32,
                                s_stride,
                                w,
                                h,
                                offset,
                                invert,
                                b2,
                                d_stride,
                                s2..h,
                            );
                        }
                        assert_eq!(
                            sp, want,
                            "fused 3-way split {w}x{h} off={offset} inv={invert}"
                        );
                    }
                }
            }
        }

        // 2. bitplane_popcount_band: arbitrary widths including > 992 px (multi-31-word chunks!),
        //    deliberately dirty upper tail bits, all-0s, all-1s, padded strides, and 3-way splits.
        for &(w, h, s_pad) in &[
            (1usize, 1usize, 0usize),
            (3, 2, 1),
            (4, 3, 0),
            (31, 5, 2),
            (32, 6, 1),
            (33, 7, 2),
            (100, 9, 1),
            (992, 4, 2),  // exact 31 words/row boundary (max 248/byte lane)
            (1024, 4, 1), // 32 words/row (1 full 31-word chunk + 1 tail word)
            (1057, 5, 2), // 34 words/row (1 full 31-word chunk + 2 full + 1 partial tail)
        ] {
            let rw = w.div_ceil(32);
            let stride = rw + s_pad;
            let last_bit = (w - 1) & 31;
            let tail_mask = u32::MAX >> (31 - last_bit);

            // All-ones frame (with dirty upper bits & dirty stride padding) -> exact w * h.
            let all_ones = vec![0xFFFF_FFFFu32; h * stride];
            assert_eq!(
                bitplane_popcount_band(&all_ones, stride, w, h, 0..h),
                (w * h) as u32,
                "all-ones popcount {w}x{h}"
            );
            // All-zeros valid bits with all-ones dirty upper tail & padding -> exact 0.
            let mut dirty_zeros = vec![0xFFFF_FFFFu32; h * stride];
            for y in 0..h {
                for wx in 0..rw {
                    dirty_zeros[y * stride + wx] = if wx + 1 == rw { !tail_mask } else { 0 };
                }
            }
            assert_eq!(
                bitplane_popcount_band(&dirty_zeros, stride, w, h, 0..h),
                0,
                "dirty-zeros popcount {w}x{h}"
            );

            // Pseudo-random frame with dirty upper tail bits vs exact scalar count_ones oracle.
            let mut bp = vec![0xFFFF_FFFFu32; h * stride];
            let mut want = 0u32;
            for y in 0..h {
                for wx in 0..rw {
                    let word = ((y * 131 + wx * 37) as u32)
                        .wrapping_mul(0x9E37_79B9)
                        .rotate_left((wx & 31) as u32);
                    let valid = if wx + 1 == rw {
                        // Force dirty 1-bits in unused upper tail.
                        bp[y * stride + wx] = word | !tail_mask;
                        word & tail_mask
                    } else {
                        bp[y * stride + wx] = word;
                        word
                    };
                    want += valid.count_ones();
                }
            }
            assert_eq!(
                bitplane_popcount_band(&bp, stride, w, h, 0..h),
                want,
                "random popcount {w}x{h}"
            );

            if h >= 3 {
                let s1 = (h / 3).max(1);
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let c0 = bitplane_popcount_band(&bp, stride, w, h, 0..s1);
                let c1 = bitplane_popcount_band(&bp, stride, w, h, s1..s2);
                let c2 = if s2 < h {
                    bitplane_popcount_band(&bp, stride, w, h, s2..h)
                } else {
                    0
                };
                assert_eq!(c0 + c1 + c2, want, "popcount 3-way split {w}x{h}");
            }
        }

        // 3. Invalid inputs return 0 / leave destination untouched.
        let sentinel = [0xA5A5_A5A5u32; 8];
        let mut dst = sentinel;
        let src_ok = [0xFFFF_FFFFu32; 8];
        r8_adaptive_thresh_5x5_to_bitplane_band(&src_ok, 1, 0, 2, 8, false, &mut dst, 1, 0..2);
        r8_adaptive_thresh_5x5_to_bitplane_band(&src_ok, 2, 6, 2, 8, false, &mut dst, 1, 0..2);
        r8_adaptive_thresh_5x5_to_bitplane_band(&src_ok, 1, 4, 2, 8, false, &mut dst, 0, 0..2);
        r8_adaptive_thresh_5x5_to_bitplane_band(&src_ok[..1], 1, 4, 2, 8, false, &mut dst, 1, 0..2);
        assert_eq!(dst, sentinel);
        assert_eq!(bitplane_popcount_band(&src_ok, 1, 0, 2, 0..2), 0);
        assert_eq!(bitplane_popcount_band(&src_ok, 1, 32, 0, 0..1), 0);
        assert_eq!(bitplane_popcount_band(&src_ok, 1, 32, 2, 0..3), 0);
        assert_eq!(bitplane_popcount_band(&src_ok, 0, 32, 2, 0..2), 0);
        assert_eq!(bitplane_popcount_band(&src_ok[..1], 1, 32, 2, 0..2), 0);
    }

    #[test]
    fn bitplane_bbox_and_xor_diff_stats_match_oracles_dirty_tails_and_splits() {
        // 1. Exhaustive verification of ctz_u32_swar & msb_u32_swar across all (lo, hi) bit pairs.
        for lo in 0u32..32 {
            for hi in lo..32 {
                let w = (1u32 << lo) | (1u32 << hi);
                assert_eq!(ctz_u32_swar(w), lo, "ctz {lo}..{hi}");
                assert_eq!(msb_u32_swar(w), hi, "msb {lo}..{hi}");
                // Also with all bits filled between lo and hi.
                let span = (u32::MAX >> (31 - (hi - lo))) << lo;
                assert_eq!(ctz_u32_swar(span), lo, "ctz span {lo}..{hi}");
                assert_eq!(msb_u32_swar(span), hi, "msb span {lo}..{hi}");
            }
        }

        // 2. BitplaneBbox empty/merge/merged algebra.
        let e = BitplaneBbox::empty();
        assert!(e.is_empty());
        let a = BitplaneBbox {
            x0: 10,
            y0: 20,
            x1: 30,
            y1: 40,
            active_pixels: 50,
        };
        let b = BitplaneBbox {
            x0: 5,
            y0: 25,
            x1: 45,
            y1: 35,
            active_pixels: 70,
        };
        assert!(!a.is_empty());
        assert_eq!(e.merged(a), a);
        assert_eq!(a.merged(e), a);
        assert_eq!(e.merged(e), e);
        let mut m = a;
        m.merge(b);
        assert_eq!(
            m,
            BitplaneBbox {
                x0: 5,
                y0: 20,
                x1: 45,
                y1: 40,
                active_pixels: 120,
            }
        );
        assert_eq!(a.merged(b), b.merged(a));

        // 3. Oracle helper over arbitrary bitplane widths (respecting tail_mask).
        let scalar_bbox = |bp: &[u32], stride: usize, w: usize, h: usize| -> BitplaneBbox {
            let mut out = BitplaneBbox::empty();
            for y in 0..h {
                for x in 0..w {
                    if ((bp[y * stride + x / 32] >> (x & 31)) & 1) != 0 {
                        out.merge(BitplaneBbox {
                            x0: x as u16,
                            y0: y as u16,
                            x1: x as u16,
                            y1: y as u16,
                            active_pixels: 1,
                        });
                    }
                }
            }
            out
        };

        // 4. Test across arbitrary widths (1..1057 including multi-31-word chunks), dirty upper
        //    tail bits, sparse/diagonal/empty/random scenes, and 3-way uneven band splits.
        for &(w, h, s_pad) in &[
            (1usize, 1usize, 0usize),
            (3, 4, 1),
            (4, 3, 0),
            (31, 6, 2),
            (32, 7, 1),
            (33, 8, 2),
            (64, 9, 1),
            (100, 12, 2),
            (1057, 6, 2),
        ] {
            let rw = w.div_ceil(32);
            let stride = rw + s_pad;
            let last_bit = (w - 1) & 31;
            let tail_mask = u32::MAX >> (31 - last_bit);

            // 4a. Empty valid bits with all-ones dirty upper tail & stride padding -> empty!
            let mut prev_empty = vec![0xFFFF_FFFFu32; h * stride];
            let mut curr_empty = vec![0xAAAA_AAAAu32; h * stride];
            for y in 0..h {
                for wx in 0..rw {
                    prev_empty[y * stride + wx] = if wx + 1 == rw { !tail_mask } else { 0 };
                    curr_empty[y * stride + wx] = if wx + 1 == rw {
                        0xAAAA_AAAAu32 & !tail_mask
                    } else {
                        0
                    };
                }
            }
            assert_eq!(
                bitplane_bbox_band(&prev_empty, stride, w, h, 0..h),
                BitplaneBbox::empty(),
                "dirty-empty bbox {w}x{h}"
            );
            assert_eq!(
                bitplane_xor_diff_stats_band(&prev_empty, &curr_empty, stride, w, h, 0..h),
                BitplaneBbox::empty(),
                "dirty-identical xor {w}x{h}"
            );

            // 4b. Sparse ROI / diagonal points where left_wx moves left and right_wx moves right
            //     across later rows, plus dirty upper tails.
            let mut prev = vec![0xFFFF_FFFFu32; h * stride];
            let mut curr = vec![0xFFFF_FFFFu32; h * stride];
            let mut diff_ref = vec![0u32; h * stride];
            for y in 0..h {
                for wx in 0..rw {
                    let base = ((y * 97 + wx * 41) as u32).wrapping_mul(0x9E37_79B9);
                    let p_word = if wx + 1 == rw {
                        base | !tail_mask
                    } else {
                        base
                    };
                    prev[y * stride + wx] = p_word;
                    curr[y * stride + wx] = if wx + 1 == rw {
                        (base & tail_mask) | (0x5555_5555u32 & !tail_mask)
                    } else {
                        base
                    };
                }
            }
            // Inject sparse motion pixels across distinct rows & columns (including wx=0 & tail).
            let pts = [
                (w / 2, h / 2),
                ((w * 3) / 4, (h.saturating_sub(1)).min(1)),
                (w.saturating_sub(1), h.saturating_sub(1)),
                (if w > 1 { 1 } else { 0 }, h.saturating_sub(1)),
            ];
            for &(px, py) in &pts {
                curr[py * stride + px / 32] ^= 1u32 << (px & 31);
            }
            for y in 0..h {
                for wx in 0..rw {
                    let xw = prev[y * stride + wx] ^ curr[y * stride + wx];
                    diff_ref[y * stride + wx] = if wx + 1 == rw { xw & tail_mask } else { xw };
                }
            }

            let want_bbox = scalar_bbox(&prev, stride, w, h);
            let got_bbox = bitplane_bbox_band(&prev, stride, w, h, 0..h);
            assert_eq!(got_bbox, want_bbox, "bbox {w}x{h}");

            let want_diff = scalar_bbox(&diff_ref, stride, w, h);
            let got_diff = bitplane_xor_diff_stats_band(&prev, &curr, stride, w, h, 0..h);
            assert_eq!(got_diff, want_diff, "xor diff {w}x{h}");
            assert_eq!(
                got_diff.active_pixels,
                bitplane_popcount_band(&diff_ref, stride, w, h, 0..h),
                "xor active_pixels == popcount {w}x{h}"
            );

            // 3-way uneven band splits merge bit-exact for both bbox and xor diff.
            if h >= 3 {
                let s1 = (h / 3).max(1);
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);

                let mut m_bbox = bitplane_bbox_band(&prev, stride, w, h, 0..s1);
                m_bbox.merge(bitplane_bbox_band(&prev, stride, w, h, s1..s2));
                if s2 < h {
                    m_bbox.merge(bitplane_bbox_band(&prev, stride, w, h, s2..h));
                }
                assert_eq!(m_bbox, want_bbox, "bbox 3-way split {w}x{h}");

                let m_diff = bitplane_xor_diff_stats_band(&prev, &curr, stride, w, h, 0..s1)
                    .merged(bitplane_xor_diff_stats_band(
                        &prev,
                        &curr,
                        stride,
                        w,
                        h,
                        s1..s2,
                    ))
                    .merged(if s2 < h {
                        bitplane_xor_diff_stats_band(&prev, &curr, stride, w, h, s2..h)
                    } else {
                        BitplaneBbox::empty()
                    });
                assert_eq!(m_diff, want_diff, "xor diff 3-way split {w}x{h}");
            }
        }

        // 5. Invalid inputs return empty.
        let ok = [0xFFFF_FFFFu32; 4];
        assert_eq!(
            bitplane_bbox_band(&ok, 1, 0, 2, 0..2),
            BitplaneBbox::empty()
        );
        assert_eq!(
            bitplane_bbox_band(&ok, 1, 32, 0, 0..1),
            BitplaneBbox::empty()
        );
        assert_eq!(
            bitplane_bbox_band(&ok, 1, 32, 2, 0..3),
            BitplaneBbox::empty()
        );
        assert_eq!(
            bitplane_bbox_band(&ok[..1], 1, 32, 2, 0..2),
            BitplaneBbox::empty()
        );
        assert_eq!(
            bitplane_xor_diff_stats_band(&ok, &ok, 1, 0, 2, 0..2),
            BitplaneBbox::empty()
        );
        assert_eq!(
            bitplane_xor_diff_stats_band(&ok[..1], &ok, 1, 32, 2, 0..2),
            BitplaneBbox::empty()
        );
        assert_eq!(
            bitplane_xor_diff_stats_band(&ok, &ok[..1], 1, 32, 2, 0..2),
            BitplaneBbox::empty()
        );
    }

    #[test]
    fn r8_and_uyvy_sad_motion_match_oracles_parity_and_splits() {
        // 1. Exhaustive 65,536-pair verification of 4-lane SWAR u8x4_abs_diff across all 4 lanes.
        for a in 0u32..=255 {
            for b in 0u32..=255 {
                let a2 = 255 - a;
                let b2 = b ^ 0x80;
                let a3 = (a * 3) & 0xFF;
                let b3 = (b * 5) & 0xFF;
                let wa = a | (a2 << 8) | (a3 << 16) | (b << 24);
                let wb = b | (b2 << 8) | (b3 << 16) | (a << 24);
                let want = a.abs_diff(b)
                    | (a2.abs_diff(b2) << 8)
                    | (a3.abs_diff(b3) << 16)
                    | (b.abs_diff(a) << 24);
                assert_eq!(u8x4_abs_diff(wa, wb), want, "u8x4_abs_diff {a},{b}");
            }
        }

        // 2. Pure-32-bit overflow-safe ratio getters (sad_sum * 100 > u32::MAX, changed * 1000 > u32::MAX).
        let empty = MotionSadStats::empty();
        assert_eq!(empty.mean_sad_x100(), 0);
        assert_eq!(empty.changed_permille(), 0);

        let huge = MotionSadStats {
            sad_sum: 313_344_000, // 1280*960*255 -> *100 = 31.3e9 > u32::MAX
            sample_count: 1_228_800,
            changed_samples: 1_000_000, // *1000 = 1e9, also test > 5M below
            peak_diff: 255,
        };
        assert_eq!(huge.mean_sad_x100(), 25500);
        assert_eq!(huge.changed_permille(), 814);

        let huge2 = MotionSadStats {
            sad_sum: 987_654_321,
            sample_count: 12_345_678,
            changed_samples: 9_876_543, // *1000 = 9.87e9 > u32::MAX
            peak_diff: 240,
        };
        assert_eq!(
            huge2.mean_sad_x100(),
            ((987_654_321u128 * 100 + 12_345_678 / 2) / 12_345_678) as u32
        );
        assert_eq!(
            huge2.changed_permille(),
            ((9_876_543u128 * 1000 + 12_345_678 / 2) / 12_345_678) as u16
        );

        // 3. Oracle parity for r8_sad_motion_band & uyvy_sad_motion_band, UYVY == R8 parity
        //    (even under different chroma), and 3-way uneven band split associativity.
        for &(w, h, s_pad) in &[
            (4usize, 1usize, 0usize),
            (8, 5, 1),
            (28, 17, 2),
            (40, 21, 3),
        ] {
            let r8_rw = w / 4;
            let uyvy_rp = w / 2;
            let r8_stride = r8_rw + s_pad;
            let uyvy_stride = uyvy_rp + s_pad;

            let mut prev_y = vec![0u8; h * w];
            let mut curr_y = vec![0u8; h * w];
            let mut prev_r8 = vec![0xDEAD_BEEFu32; h * r8_stride];
            let mut curr_r8 = vec![0xCAFE_BABEu32; h * r8_stride];
            let mut prev_uyvy = vec![0x1111_2222u32; h * uyvy_stride];
            let mut curr_uyvy = vec![0x3333_4444u32; h * uyvy_stride];

            for y in 0..h {
                for x in 0..w {
                    let p = ((x * 19 + y * 31 + ((x ^ y) * 7)) & 0xFF) as u8;
                    // Mix identical regions and moving regions with varied magnitudes.
                    let delta = if (x + y) % 5 == 0 {
                        0i32
                    } else if (x * 3 + y) % 7 == 0 {
                        ((x * 13 + y * 5) & 0x7F) as i32 - 64
                    } else {
                        ((x + y * 3) % 15) as i32 - 7
                    };
                    let c = (p as i32 + delta).clamp(0, 255) as u8;
                    prev_y[y * w + x] = p;
                    curr_y[y * w + x] = c;
                }
                for wx in 0..r8_rw {
                    let pb = &prev_y[y * w + wx * 4..y * w + wx * 4 + 4];
                    let cb = &curr_y[y * w + wx * 4..y * w + wx * 4 + 4];
                    prev_r8[y * r8_stride + wx] = u32::from_le_bytes([pb[0], pb[1], pb[2], pb[3]]);
                    curr_r8[y * r8_stride + wx] = u32::from_le_bytes([cb[0], cb[1], cb[2], cb[3]]);
                }
                for px in 0..uyvy_rp {
                    let py0 = prev_y[y * w + px * 2] as u32;
                    let py1 = prev_y[y * w + px * 2 + 1] as u32;
                    let cy0 = curr_y[y * w + px * 2] as u32;
                    let cy1 = curr_y[y * w + px * 2 + 1] as u32;
                    // Deliberately different U/V chroma between prev and curr to verify luma-only!
                    let u_p = ((px * 7 + y * 3) & 0xFF) as u32;
                    let v_p = ((px * 11 + y * 5) & 0xFF) as u32;
                    let u_c = (u_p ^ 0xA5) & 0xFF;
                    let v_c = (v_p ^ 0x5A) & 0xFF;
                    prev_uyvy[y * uyvy_stride + px] = u_p | (py0 << 8) | (v_p << 16) | (py1 << 24);
                    curr_uyvy[y * uyvy_stride + px] = u_c | (cy0 << 8) | (v_c << 16) | (cy1 << 24);
                }
            }

            for &rstep in &[0usize, 1, 2, 3, 4] {
                let eff_rstep = rstep.max(1);
                for &cstep in &[0usize, 1, 2, 3] {
                    let eff_cstep = cstep.max(1);
                    for &thresh in &[0u8, 1, 10, 50, 255] {
                        // Scalar oracle for R8
                        let mut want_r8 = MotionSadStats::empty();
                        for y in (0..h).step_by(eff_rstep) {
                            for wx in (0..r8_rw).step_by(eff_cstep) {
                                for k in 0..4 {
                                    let x = wx * 4 + k;
                                    let d = prev_y[y * w + x].abs_diff(curr_y[y * w + x]);
                                    want_r8.sad_sum += d as u32;
                                    want_r8.sample_count += 1;
                                    if d >= thresh {
                                        want_r8.changed_samples += 1;
                                    }
                                    if d > want_r8.peak_diff {
                                        want_r8.peak_diff = d;
                                    }
                                }
                            }
                        }
                        let got_r8 = r8_sad_motion_band(
                            &prev_r8,
                            &curr_r8,
                            r8_stride,
                            w,
                            h,
                            0..h,
                            rstep,
                            cstep,
                            thresh,
                        );
                        assert_eq!(
                            got_r8, want_r8,
                            "r8 sad {w}x{h} rs={rstep} cs={cstep} th={thresh}"
                        );

                        // Scalar oracle for UYVY
                        let mut want_uyvy = MotionSadStats::empty();
                        for y in (0..h).step_by(eff_rstep) {
                            for px in (0..uyvy_rp).step_by(eff_cstep) {
                                for k in 0..2 {
                                    let x = px * 2 + k;
                                    let d = prev_y[y * w + x].abs_diff(curr_y[y * w + x]);
                                    want_uyvy.sad_sum += d as u32;
                                    want_uyvy.sample_count += 1;
                                    if d >= thresh {
                                        want_uyvy.changed_samples += 1;
                                    }
                                    if d > want_uyvy.peak_diff {
                                        want_uyvy.peak_diff = d;
                                    }
                                }
                            }
                        }
                        let got_uyvy = uyvy_sad_motion_band(
                            &prev_uyvy,
                            &curr_uyvy,
                            uyvy_stride,
                            w,
                            h,
                            0..h,
                            rstep,
                            cstep,
                            thresh,
                        );
                        assert_eq!(
                            got_uyvy, want_uyvy,
                            "uyvy sad {w}x{h} rs={rstep} cs={cstep} th={thresh}"
                        );

                        // Bit-exact UYVY == R8 parity when col_step == 1!
                        if eff_cstep == 1 {
                            assert_eq!(
                                got_uyvy, got_r8,
                                "uyvy == r8 parity {w}x{h} rs={rstep} th={thresh}"
                            );
                        }

                        // 3-way uneven band splits (non-multiples of rstep) merge bit-exact!
                        if h >= 3 {
                            let s1 = (h / 3).max(1);
                            let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                            let mut m_r8 = r8_sad_motion_band(
                                &prev_r8,
                                &curr_r8,
                                r8_stride,
                                w,
                                h,
                                0..s1,
                                rstep,
                                cstep,
                                thresh,
                            );
                            m_r8.merge(r8_sad_motion_band(
                                &prev_r8,
                                &curr_r8,
                                r8_stride,
                                w,
                                h,
                                s1..s2,
                                rstep,
                                cstep,
                                thresh,
                            ));
                            if s2 < h {
                                m_r8.merge(r8_sad_motion_band(
                                    &prev_r8,
                                    &curr_r8,
                                    r8_stride,
                                    w,
                                    h,
                                    s2..h,
                                    rstep,
                                    cstep,
                                    thresh,
                                ));
                            }
                            assert_eq!(
                                m_r8, want_r8,
                                "r8 sad 3-way split {w}x{h} rs={rstep} cs={cstep} th={thresh}"
                            );

                            let m_uyvy = uyvy_sad_motion_band(
                                &prev_uyvy,
                                &curr_uyvy,
                                uyvy_stride,
                                w,
                                h,
                                0..s1,
                                rstep,
                                cstep,
                                thresh,
                            )
                            .merged(uyvy_sad_motion_band(
                                &prev_uyvy,
                                &curr_uyvy,
                                uyvy_stride,
                                w,
                                h,
                                s1..s2,
                                rstep,
                                cstep,
                                thresh,
                            ))
                            .merged(if s2 < h {
                                uyvy_sad_motion_band(
                                    &prev_uyvy,
                                    &curr_uyvy,
                                    uyvy_stride,
                                    w,
                                    h,
                                    s2..h,
                                    rstep,
                                    cstep,
                                    thresh,
                                )
                            } else {
                                MotionSadStats::empty()
                            });
                            assert_eq!(
                                m_uyvy, want_uyvy,
                                "uyvy sad 3-way split {w}x{h} rs={rstep} cs={cstep} th={thresh}"
                            );
                        }
                    }
                }
            }

            // Chroma-only change in UYVY must report 0 SAD, 0 peak, 0 changed (for thresh > 0).
            let mut chroma_only = prev_uyvy.clone();
            for word in &mut chroma_only {
                *word ^= 0x00FF_00FF;
            }
            let ch_stats =
                uyvy_sad_motion_band(&prev_uyvy, &chroma_only, uyvy_stride, w, h, 0..h, 1, 1, 1);
            assert_eq!(ch_stats.sad_sum, 0);
            assert_eq!(ch_stats.changed_samples, 0);
            assert_eq!(ch_stats.peak_diff, 0);
            assert_eq!(ch_stats.sample_count, (w * h) as u32);
        }

        // 4. Invalid inputs return empty.
        let ok = [0u32; 8];
        assert_eq!(
            r8_sad_motion_band(&ok, &ok, 1, 0, 2, 0..2, 1, 1, 8),
            MotionSadStats::empty()
        );
        assert_eq!(
            r8_sad_motion_band(&ok, &ok, 2, 6, 2, 0..2, 1, 1, 8),
            MotionSadStats::empty()
        );
        assert_eq!(
            r8_sad_motion_band(&ok[..1], &ok, 1, 4, 2, 0..2, 1, 1, 8),
            MotionSadStats::empty()
        );
        assert_eq!(
            uyvy_sad_motion_band(&ok, &ok, 1, 0, 2, 0..2, 1, 1, 8),
            MotionSadStats::empty()
        );
        assert_eq!(
            uyvy_sad_motion_band(&ok, &ok, 2, 3, 2, 0..2, 1, 1, 8),
            MotionSadStats::empty()
        );
        assert_eq!(
            uyvy_sad_motion_band(&ok, &ok[..1], 1, 2, 2, 0..2, 1, 1, 8),
            MotionSadStats::empty()
        );
    }

    #[test]
    fn uyvy_rgb_means_band_matches_bt601_oracle_primaries_and_splits() {
        // 1. Overflow-safe pure-32-bit getters on RgbLumaStats (including near u32::MAX sums).
        let empty = RgbLumaStats::empty();
        assert_eq!(empty.mean_r(), 0);
        assert_eq!(empty.mean_g(), 0);
        assert_eq!(empty.mean_b(), 0);
        assert_eq!(empty.mean_luma(), 0);
        assert_eq!(empty.clipped_high_permille(), 0);
        assert_eq!(empty.clipped_dark_permille(), 0);

        let huge = RgbLumaStats {
            r_sum: u32::MAX, // would overflow (sum + count/2) if naive!
            g_sum: 3_000_000_000,
            b_sum: 2_000_000_000,
            y_sum: 2_500_000_000,
            sample_count: 20_000_000,
            clipped_high: 6_543_210, // * 1000 = 6.54e9 > u32::MAX
            clipped_dark: 1_234_567, // * 1000 = 1.23e9
        };
        assert_eq!(
            huge.mean_r(),
            ((u32::MAX as u64 + 10_000_000) / 20_000_000) as u8
        );
        assert_eq!(huge.mean_g(), 150);
        assert_eq!(huge.mean_b(), 100);
        assert_eq!(huge.mean_luma(), 125);
        assert_eq!(
            huge.clipped_high_permille(),
            ((6_543_210u128 * 1000 + 10_000_000) / 20_000_000) as u16
        );
        assert_eq!(
            huge.clipped_dark_permille(),
            ((1_234_567u128 * 1000 + 10_000_000) / 20_000_000) as u16
        );

        // 2. Neutral gray & BT.601 color primaries sanity check.
        // Neutral gray (U=128, V=128, Y0=100, Y1=140) -> R=G=B=Y, mean=120.
        let gray_word = 128u32 | (100 << 8) | (128 << 16) | (140 << 24);
        let gray_frame = [gray_word; 4];
        let gs = uyvy_rgb_means_band(&gray_frame, 2, 4, 2, 0..2, 1, 1, 16, 240);
        assert_eq!(gs.sample_count, 8);
        assert_eq!(gs.r_sum, gs.y_sum);
        assert_eq!(gs.g_sum, gs.y_sum);
        assert_eq!(gs.b_sum, gs.y_sum);
        assert_eq!(gs.mean_luma(), 120);
        assert_eq!(gs.mean_r(), 120);
        assert_eq!(gs.mean_g(), 120);
        assert_eq!(gs.mean_b(), 120);
        assert_eq!(gs.clipped_dark, 0);
        assert_eq!(gs.clipped_high, 0);

        // Reddish (high V, low U) -> mean_r > mean_g && mean_r > mean_b; Bluish (high U, low V) -> mean_b > mean_r.
        let red_word = 85u32 | (76 << 8) | (255 << 16) | (76 << 24);
        let rs = uyvy_rgb_means_band(&[red_word; 2], 2, 4, 1, 0..1, 1, 1, 10, 250);
        assert!(rs.mean_r() > 240 && rs.mean_g() < 30 && rs.mean_b() < 30);
        let blue_word = 255u32 | (29 << 8) | (107 << 16) | (29 << 24);
        let bs = uyvy_rgb_means_band(&[blue_word; 2], 2, 4, 1, 0..1, 1, 1, 10, 250);
        assert!(bs.mean_b() > 240 && bs.mean_r() < 30 && bs.mean_g() < 30);

        // 3. Exhaustive scalar oracle & 3-way uneven split associativity across sizes/steps/thresholds.
        for &(w, h, s_pad) in &[
            (2usize, 1usize, 0usize),
            (6, 5, 1),
            (16, 11, 2),
            (40, 21, 3),
        ] {
            let rp = w / 2;
            let stride = rp + s_pad;
            let mut uyvy = vec![0xDEAD_BEEFu32; h * stride];
            for y in 0..h {
                for px in 0..rp {
                    let u = ((px * 23 + y * 19 + 40) & 0xFF) as u32;
                    let y0 = ((px * 31 + y * 17 + ((px + y) & 1) * 180) & 0xFF) as u32;
                    let v = ((px * 13 + y * 29 + 90) & 0xFF) as u32;
                    let y1 = ((px * 11 + y * 43 + ((px ^ y) & 1) * 200) & 0xFF) as u32;
                    uyvy[y * stride + px] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }

            for &rstep in &[0usize, 1, 2, 3, 4] {
                let eff_rstep = rstep.max(1);
                for &cstep in &[0usize, 1, 2, 3] {
                    let eff_cstep = cstep.max(1);
                    for &(dark_t, high_t) in &[(0u8, 255u8), (20, 235), (128, 128)] {
                        let mut want = RgbLumaStats::empty();
                        for y in (0..h).step_by(eff_rstep) {
                            for px in (0..rp).step_by(eff_cstep) {
                                let w32 = uyvy[y * stride + px];
                                let u = (w32 & 0xFF) as i32;
                                let y0 = (w32 >> 8) & 0xFF;
                                let v = ((w32 >> 16) & 0xFF) as i32;
                                let y1 = w32 >> 24;
                                let du = u - 128;
                                let dv = v - 128;
                                let dr = (359 * dv + 128) >> 8;
                                let dg = (88 * du + 183 * dv + 128) >> 8;
                                let db = (454 * du + 128) >> 8;
                                for yy in [y0, y1] {
                                    let yi = yy as i32;
                                    want.r_sum += (yi + dr).clamp(0, 255) as u32;
                                    want.g_sum += (yi - dg).clamp(0, 255) as u32;
                                    want.b_sum += (yi + db).clamp(0, 255) as u32;
                                    want.y_sum += yy;
                                    want.sample_count += 1;
                                    if yy >= high_t as u32 {
                                        want.clipped_high += 1;
                                    }
                                    if yy <= dark_t as u32 {
                                        want.clipped_dark += 1;
                                    }
                                }
                            }
                        }

                        let got = uyvy_rgb_means_band(
                            &uyvy,
                            stride,
                            w,
                            h,
                            0..h,
                            rstep,
                            cstep,
                            dark_t,
                            high_t,
                        );
                        assert_eq!(
                            got, want,
                            "uyvy_rgb_means {w}x{h} rs={rstep} cs={cstep} d={dark_t} h={high_t}"
                        );

                        // 3-way uneven splits (non-multiples of rstep) merge bit-exact.
                        if h >= 3 {
                            let s1 = (h / 3).max(1);
                            let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                            let mut merged = uyvy_rgb_means_band(
                                &uyvy,
                                stride,
                                w,
                                h,
                                0..s1,
                                rstep,
                                cstep,
                                dark_t,
                                high_t,
                            );
                            merged.merge(uyvy_rgb_means_band(
                                &uyvy,
                                stride,
                                w,
                                h,
                                s1..s2,
                                rstep,
                                cstep,
                                dark_t,
                                high_t,
                            ));
                            if s2 < h {
                                merged = merged.merged(uyvy_rgb_means_band(
                                    &uyvy,
                                    stride,
                                    w,
                                    h,
                                    s2..h,
                                    rstep,
                                    cstep,
                                    dark_t,
                                    high_t,
                                ));
                            }
                            assert_eq!(
                                merged, want,
                                "uyvy_rgb_means 3-way split {w}x{h} rs={rstep} cs={cstep}"
                            );
                        }
                    }
                }
            }
        }

        // 4. Invalid inputs return empty.
        let ok = [0u32; 4];
        assert_eq!(
            uyvy_rgb_means_band(&ok, 1, 0, 2, 0..2, 1, 1, 16, 240),
            RgbLumaStats::empty()
        );
        assert_eq!(
            uyvy_rgb_means_band(&ok, 2, 3, 2, 0..2, 1, 1, 16, 240),
            RgbLumaStats::empty()
        );
        assert_eq!(
            uyvy_rgb_means_band(&ok, 1, 2, 0, 0..1, 1, 1, 16, 240),
            RgbLumaStats::empty()
        );
        assert_eq!(
            uyvy_rgb_means_band(&ok, 1, 2, 2, 0..3, 1, 1, 16, 240),
            RgbLumaStats::empty()
        );
        assert_eq!(
            uyvy_rgb_means_band(&ok[..1], 1, 2, 2, 0..2, 1, 1, 16, 240),
            RgbLumaStats::empty()
        );
    }

    #[test]
    fn uyvy_to_i420_quarter_band_matches_oracle_constants_and_even_splits() {
        // 1. Exhaustive verification of SWAR uyvy_pair_avg_uv across boundary (u, v) combos.
        let vals: [u32; 6] = [0, 1, 127, 128, 254, 255];
        for &u0 in &vals {
            for &u1 in &vals {
                for &v0 in &vals {
                    for &v1 in &vals {
                        let wa = u0 | (0xAA << 8) | (v0 << 16) | (0x55 << 24);
                        let wb = u1 | (0x33 << 8) | (v1 << 16) | (0xCC << 24);
                        let uv = uyvy_pair_avg_uv(wa, wb);
                        assert_eq!(uv & 0xFF, (u0 + u1 + 1) >> 1);
                        assert_eq!((uv >> 16) & 0xFF, (v0 + v1 + 1) >> 1);
                    }
                }
            }
        }

        // 2. Scalar oracle + constant preservation + 3-way uneven (even-aligned) split parity.
        for &(src_w, src_h, s_pad) in &[
            (32usize, 8usize, 0usize),
            (64, 16, 4),
            (96, 32, 6),
            (128, 48, 8),
        ] {
            let src_rp = src_w / 2;
            let src_stride = src_rp + s_pad;
            let dst_w = src_w / 4;
            let dst_h = src_h / 4;
            let y_rw = dst_w / 4;
            let c_rw = dst_w / 8;

            // Uniform frame check: constant (Y, U, V) reproduces exact constant planes.
            let const_w = 90u32 | (177 << 8) | (211 << 16) | (177 << 24);
            let const_src = vec![const_w; src_h * src_stride];
            let mut cy = vec![0u32; dst_h * y_rw];
            let mut ccb = vec![0u32; (dst_h / 2) * c_rw];
            let mut ccr = vec![0u32; (dst_h / 2) * c_rw];
            uyvy_to_i420_quarter_band(
                &const_src,
                src_stride,
                src_w,
                src_h,
                &mut cy,
                &mut ccb,
                &mut ccr,
                0..dst_h,
            );
            assert!(cy.iter().all(|&w| w == 0xB1B1_B1B1));
            assert!(ccb.iter().all(|&w| w == 0x5A5A_5A5A));
            assert!(ccr.iter().all(|&w| w == 0xD3D3_D3D3));

            // Textured frame with deliberate poison on unread rows (y % 4 != 2) & unread odd pairs!
            let mut src = vec![0xDEAD_BEEFu32; src_h * src_stride];
            for y in 0..src_h {
                for px in 0..src_rp {
                    let u = ((px * 17 + y * 13 + 30) & 0xFF) as u32;
                    let y0 = ((px * 29 + y * 7 + 11) & 0xFF) as u32;
                    let v = ((px * 19 + y * 23 + 70) & 0xFF) as u32;
                    let y1 = ((px * 31 + y * 5 + 53) & 0xFF) as u32;
                    src[y * src_stride + px] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }

            // Scalar reference oracle.
            let mut want_y = vec![0u32; dst_h * y_rw];
            let mut want_cb = vec![0u32; (dst_h / 2) * c_rw];
            let mut want_cr = vec![0u32; (dst_h / 2) * c_rw];
            for dy in 0..dst_h {
                let sy = dy * 4 + 2;
                let mut y_bytes = vec![0u8; dst_w];
                for (dx, slot) in y_bytes.iter_mut().enumerate() {
                    let w = src[sy * src_stride + dx * 2];
                    let y0 = (w >> 8) & 0xFF;
                    let y1 = w >> 24;
                    *slot = ((y0 + y1 + 1) >> 1) as u8;
                }
                for wx in 0..y_rw {
                    let b = &y_bytes[wx * 4..wx * 4 + 4];
                    want_y[dy * y_rw + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
                if (dy & 1) == 0 {
                    let mut cb_bytes = vec![0u8; dst_w / 2];
                    let mut cr_bytes = vec![0u8; dst_w / 2];
                    for cx in 0..(dst_w / 2) {
                        let wa = src[sy * src_stride + cx * 4];
                        let wb = src[sy * src_stride + cx * 4 + 2];
                        cb_bytes[cx] = (((wa & 0xFF) + (wb & 0xFF) + 1) >> 1) as u8;
                        cr_bytes[cx] = ((((wa >> 16) & 0xFF) + ((wb >> 16) & 0xFF) + 1) >> 1) as u8;
                    }
                    let c_y = dy / 2;
                    for wx in 0..c_rw {
                        let bb = &cb_bytes[wx * 4..wx * 4 + 4];
                        let rr = &cr_bytes[wx * 4..wx * 4 + 4];
                        want_cb[c_y * c_rw + wx] = u32::from_le_bytes([bb[0], bb[1], bb[2], bb[3]]);
                        want_cr[c_y * c_rw + wx] = u32::from_le_bytes([rr[0], rr[1], rr[2], rr[3]]);
                    }
                }
            }

            let mut got_y = vec![0x5555_5555u32; dst_h * y_rw];
            let mut got_cb = vec![0x6666_6666u32; (dst_h / 2) * c_rw];
            let mut got_cr = vec![0x7777_7777u32; (dst_h / 2) * c_rw];
            uyvy_to_i420_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got_y,
                &mut got_cb,
                &mut got_cr,
                0..dst_h,
            );
            assert_eq!(got_y, want_y, "i420 Y {src_w}x{src_h}");
            assert_eq!(got_cb, want_cb, "i420 Cb {src_w}x{src_h}");
            assert_eq!(got_cr, want_cr, "i420 Cr {src_w}x{src_h}");

            // 3-way uneven (even-aligned) band split parity.
            if dst_h >= 6 {
                let s1 = 2usize;
                let s2 = (dst_h / 2) & !1;
                let s2 = if s2 <= s1 { s1 + 2 } else { s2 };
                let mut sp_y = vec![0x5555_5555u32; dst_h * y_rw];
                let mut sp_cb = vec![0x6666_6666u32; (dst_h / 2) * c_rw];
                let mut sp_cr = vec![0x7777_7777u32; (dst_h / 2) * c_rw];

                let (y0, yrest) = sp_y.split_at_mut(s1 * y_rw);
                let (y1, y2) = yrest.split_at_mut((s2 - s1) * y_rw);
                let (cb0, cbrest) = sp_cb.split_at_mut((s1 / 2) * c_rw);
                let (cb1, cb2) = cbrest.split_at_mut(((s2 - s1) / 2) * c_rw);
                let (cr0, crrest) = sp_cr.split_at_mut((s1 / 2) * c_rw);
                let (cr1, cr2) = crrest.split_at_mut(((s2 - s1) / 2) * c_rw);

                uyvy_to_i420_quarter_band(&src, src_stride, src_w, src_h, y0, cb0, cr0, 0..s1);
                uyvy_to_i420_quarter_band(&src, src_stride, src_w, src_h, y1, cb1, cr1, s1..s2);
                uyvy_to_i420_quarter_band(&src, src_stride, src_w, src_h, y2, cb2, cr2, s2..dst_h);

                assert_eq!(sp_y, want_y, "i420 3-way split Y {src_w}x{src_h}");
                assert_eq!(sp_cb, want_cb, "i420 3-way split Cb {src_w}x{src_h}");
                assert_eq!(sp_cr, want_cr, "i420 3-way split Cr {src_w}x{src_h}");
            }
        }

        // 3. Invalid inputs (odd dst_y_range, bad src_w/src_h, short buffers) leave outputs untouched.
        let src_ok = [0u32; 16 * 8];
        let sy_sent = [0xAAAA_AAAAu32; 4];
        let sc_sent = [0xBBBB_BBBBu32; 2];
        let mut oy = sy_sent;
        let mut ocb = sc_sent;
        let mut ocr = sc_sent;
        // Odd dst_y_range start or end rejected:
        uyvy_to_i420_quarter_band(&src_ok, 16, 32, 8, &mut oy, &mut ocb, &mut ocr, 0..1);
        uyvy_to_i420_quarter_band(&src_ok, 16, 32, 8, &mut oy, &mut ocb, &mut ocr, 1..2);
        // Non-multiple-of-32 src_w or too-small src_h rejected:
        uyvy_to_i420_quarter_band(&src_ok, 16, 24, 8, &mut oy, &mut ocb, &mut ocr, 0..2);
        uyvy_to_i420_quarter_band(&src_ok, 16, 32, 4, &mut oy, &mut ocb, &mut ocr, 0..2);
        // Short output buffers rejected:
        uyvy_to_i420_quarter_band(&src_ok, 16, 32, 8, &mut oy[..3], &mut ocb, &mut ocr, 0..2);
        uyvy_to_i420_quarter_band(&src_ok, 16, 32, 8, &mut oy, &mut ocb[..0], &mut ocr, 0..2);
        assert_eq!(oy, sy_sent);
        assert_eq!(ocb, sc_sent);
        assert_eq!(ocr, sc_sent);
    }

    #[test]
    fn uyvy_to_nv12_quarter_and_i420_uv_pack_match_oracles_and_splits() {
        // 1. Direct verification of SWAR interleave_u8x4_pair.
        let cb = u32::from_le_bytes([0x10, 0x20, 0x30, 0x40]);
        let cr = u32::from_le_bytes([0xA1, 0xB2, 0xC3, 0xD4]);
        let (lo, hi) = interleave_u8x4_pair(cb, cr);
        assert_eq!(lo.to_le_bytes(), [0x10, 0xA1, 0x20, 0xB2]);
        assert_eq!(hi.to_le_bytes(), [0x30, 0xC3, 0x40, 0xD4]);

        // 2. uyvy_to_nv12_quarter_band: scalar oracle + exact parity with
        //    i420_to_nv12_uv_pack_band(uyvy_to_i420_quarter_band) + 3-way even splits.
        for &(src_w, src_h, s_pad) in &[
            (16usize, 8usize, 0usize),
            (32, 8, 2),
            (48, 24, 4),
            (64, 32, 6),
            (128, 48, 8),
        ] {
            let src_rp = src_w / 2;
            let src_stride = src_rp + s_pad;
            let dst_w = src_w / 4;
            let dst_h = src_h / 4;
            let rw = dst_w / 4;

            let mut src = vec![0xDEAD_BEEFu32; src_h * src_stride];
            for y in 0..src_h {
                for px in 0..src_rp {
                    let u = ((px * 19 + y * 11 + 25) & 0xFF) as u32;
                    let y0 = ((px * 23 + y * 7 + 13) & 0xFF) as u32;
                    let v = ((px * 29 + y * 17 + 80) & 0xFF) as u32;
                    let y1 = ((px * 31 + y * 5 + 47) & 0xFF) as u32;
                    src[y * src_stride + px] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }

            // Scalar reference oracle.
            let mut want_y = vec![0u32; dst_h * rw];
            let mut want_uv = vec![0u32; (dst_h / 2) * rw];
            for dy in 0..dst_h {
                let sy = dy * 4 + 2;
                let mut y_bytes = vec![0u8; dst_w];
                for (dx, slot) in y_bytes.iter_mut().enumerate() {
                    let w = src[sy * src_stride + dx * 2];
                    *slot = ((((w >> 8) & 0xFF) + (w >> 24) + 1) >> 1) as u8;
                }
                for wx in 0..rw {
                    let b = &y_bytes[wx * 4..wx * 4 + 4];
                    want_y[dy * rw + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
                if (dy & 1) == 0 {
                    let mut uv_bytes = vec![0u8; dst_w];
                    for cx in 0..(dst_w / 2) {
                        let wa = src[sy * src_stride + cx * 4];
                        let wb = src[sy * src_stride + cx * 4 + 2];
                        uv_bytes[cx * 2] = (((wa & 0xFF) + (wb & 0xFF) + 1) >> 1) as u8;
                        uv_bytes[cx * 2 + 1] =
                            ((((wa >> 16) & 0xFF) + ((wb >> 16) & 0xFF) + 1) >> 1) as u8;
                    }
                    let c_y = dy / 2;
                    for wx in 0..rw {
                        let b = &uv_bytes[wx * 4..wx * 4 + 4];
                        want_uv[c_y * rw + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    }
                }
            }

            let mut got_y = vec![0x5555_5555u32; dst_h * rw];
            let mut got_uv = vec![0x6666_6666u32; (dst_h / 2) * rw];
            uyvy_to_nv12_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got_y,
                &mut got_uv,
                0..dst_h,
            );
            assert_eq!(got_y, want_y, "nv12 Y {src_w}x{src_h}");
            assert_eq!(got_uv, want_uv, "nv12 UV {src_w}x{src_h}");

            // Exact equivalence with uyvy_to_i420_quarter_band + i420_to_nv12_uv_pack_band!
            if (src_w & 31) == 0 {
                let c_rw = dst_w / 8;
                let mut iy = vec![0u32; dst_h * rw];
                let mut icb = vec![0u32; (dst_h / 2) * c_rw];
                let mut icr = vec![0u32; (dst_h / 2) * c_rw];
                uyvy_to_i420_quarter_band(
                    &src,
                    src_stride,
                    src_w,
                    src_h,
                    &mut iy,
                    &mut icb,
                    &mut icr,
                    0..dst_h,
                );
                let mut packed_uv = vec![0x7777_7777u32; (dst_h / 2) * rw];
                i420_to_nv12_uv_pack_band(
                    &icb,
                    &icr,
                    &mut packed_uv,
                    dst_w / 2,
                    dst_h / 2,
                    0..(dst_h / 2),
                );
                assert_eq!(iy, got_y, "i420==nv12 Y {src_w}x{src_h}");
                assert_eq!(packed_uv, got_uv, "i420->nv12 UV {src_w}x{src_h}");

                // 3-way split on i420_to_nv12_uv_pack_band!
                let ch = dst_h / 2;
                if ch >= 3 {
                    let s1 = 1usize;
                    let s2 = (ch * 2) / 3;
                    let mut sp_uv = vec![0x7777_7777u32; ch * rw];
                    let (u0, urest) = sp_uv.split_at_mut(s1 * rw);
                    let (u1, u2) = urest.split_at_mut((s2 - s1) * rw);
                    i420_to_nv12_uv_pack_band(&icb, &icr, u0, dst_w / 2, ch, 0..s1);
                    i420_to_nv12_uv_pack_band(&icb, &icr, u1, dst_w / 2, ch, s1..s2);
                    i420_to_nv12_uv_pack_band(&icb, &icr, u2, dst_w / 2, ch, s2..ch);
                    assert_eq!(sp_uv, want_uv, "uv pack 3-way split {src_w}x{src_h}");
                }
            }

            // 3-way uneven (even-aligned) split on uyvy_to_nv12_quarter_band.
            if dst_h >= 6 {
                let s1 = 2usize;
                let s2 = (dst_h / 2) & !1;
                let s2 = if s2 <= s1 { s1 + 2 } else { s2 };
                let mut sp_y = vec![0x5555_5555u32; dst_h * rw];
                let mut sp_uv = vec![0x6666_6666u32; (dst_h / 2) * rw];
                let (y0, yrest) = sp_y.split_at_mut(s1 * rw);
                let (y1, y2) = yrest.split_at_mut((s2 - s1) * rw);
                let (u0, urest) = sp_uv.split_at_mut((s1 / 2) * rw);
                let (u1, u2) = urest.split_at_mut(((s2 - s1) / 2) * rw);

                uyvy_to_nv12_quarter_band(&src, src_stride, src_w, src_h, y0, u0, 0..s1);
                uyvy_to_nv12_quarter_band(&src, src_stride, src_w, src_h, y1, u1, s1..s2);
                uyvy_to_nv12_quarter_band(&src, src_stride, src_w, src_h, y2, u2, s2..dst_h);

                assert_eq!(sp_y, want_y, "nv12 3-way split Y {src_w}x{src_h}");
                assert_eq!(sp_uv, want_uv, "nv12 3-way split UV {src_w}x{src_h}");
            }
        }

        // 3. Invalid inputs leave outputs untouched.
        let src_ok = [0u32; 8 * 8];
        let y_sent = [0xAAAA_AAAAu32; 4];
        let uv_sent = [0xBBBB_BBBBu32; 4];
        let mut oy = y_sent;
        let mut ouv = uv_sent;
        uyvy_to_nv12_quarter_band(&src_ok, 8, 16, 8, &mut oy, &mut ouv, 0..1);
        uyvy_to_nv12_quarter_band(&src_ok, 8, 16, 8, &mut oy, &mut ouv, 1..2);
        uyvy_to_nv12_quarter_band(&src_ok, 8, 12, 8, &mut oy, &mut ouv, 0..2);
        uyvy_to_nv12_quarter_band(&src_ok, 8, 16, 4, &mut oy, &mut ouv, 0..2);
        uyvy_to_nv12_quarter_band(&src_ok, 8, 16, 8, &mut oy[..1], &mut ouv, 0..2);
        uyvy_to_nv12_quarter_band(&src_ok, 8, 16, 8, &mut oy, &mut ouv[..0], 0..2);
        i420_to_nv12_uv_pack_band(&src_ok, &src_ok, &mut ouv, 0, 2, 0..2);
        i420_to_nv12_uv_pack_band(&src_ok, &src_ok, &mut ouv, 6, 2, 0..2);
        i420_to_nv12_uv_pack_band(&src_ok, &src_ok, &mut ouv, 4, 2, 0..3);
        i420_to_nv12_uv_pack_band(&src_ok, &src_ok, &mut ouv[..3], 4, 2, 0..2);
        assert_eq!(oy, y_sent);
        assert_eq!(ouv, uv_sent);
    }

    #[test]
    fn uyvy_to_rgb565_le_and_be_quarter_band_match_oracle_and_splits() {
        // 1. Direct verification of swap_rgb565x2_u32.
        let p0 = 0x1234u16;
        let p1 = 0xABCDu16;
        let le_word = (p0 as u32) | ((p1 as u32) << 16);
        let be_word = swap_rgb565x2_u32(le_word);
        let b0 = p0.to_be_bytes();
        let b1 = p1.to_be_bytes();
        assert_eq!(be_word.to_le_bytes(), [b0[0], b0[1], b1[0], b1[1]]);

        // 2. Scalar oracle (LE & BE), padded strides, tight last-row dst, and 3-way uneven splits.
        for &(src_w, src_h, s_pad, d_pad) in &[
            (8usize, 4usize, 0usize, 0usize),
            (16, 12, 2, 1),
            (32, 20, 4, 3),
            (64, 36, 6, 2),
        ] {
            let src_rp = src_w / 2;
            let src_stride = src_rp + s_pad;
            let dst_h = src_h / 4;
            let dst_rw = src_w / 8;
            let dst_stride = dst_rw + d_pad;

            let mut src = vec![0xDEAD_BEEFu32; src_h * src_stride];
            for y in 0..src_h {
                for px in 0..src_rp {
                    let u = ((px * 23 + y * 13 + 35) & 0xFF) as u32;
                    let y0 = ((px * 17 + y * 29 + 11) & 0xFF) as u32;
                    let v = ((px * 31 + y * 19 + 85) & 0xFF) as u32;
                    let y1 = ((px * 11 + y * 37 + 61) & 0xFF) as u32;
                    src[y * src_stride + px] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }

            let mut want_le = vec![0x5555_5555u32; dst_h * dst_stride];
            let mut want_be = vec![0x6666_6666u32; dst_h * dst_stride];
            for dy in 0..dst_h {
                let sy = dy * 4 + 2;
                for wx in 0..dst_rw {
                    let mut le_px = [0u16; 2];
                    for (k, slot) in le_px.iter_mut().enumerate() {
                        let w = src[sy * src_stride + wx * 4 + k * 2];
                        let u = (w & 0xFF) as i32;
                        let y0 = (w >> 8) & 0xFF;
                        let v = ((w >> 16) & 0xFF) as i32;
                        let y1 = w >> 24;
                        let ym = ((y0 + y1 + 1) >> 1) as i32;
                        let du = u - 128;
                        let dv = v - 128;
                        let r = (ym + ((359 * dv + 128) >> 8)).clamp(0, 255) as u16;
                        let g = (ym + ((128 - 88 * du - 183 * dv) >> 8)).clamp(0, 255) as u16;
                        let b = (ym + ((454 * du + 128) >> 8)).clamp(0, 255) as u16;
                        *slot = ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3);
                    }
                    want_le[dy * dst_stride + wx] = (le_px[0] as u32) | ((le_px[1] as u32) << 16);
                    let b0 = le_px[0].to_be_bytes();
                    let b1 = le_px[1].to_be_bytes();
                    want_be[dy * dst_stride + wx] =
                        u32::from_le_bytes([b0[0], b0[1], b1[0], b1[1]]);
                }
            }

            let mut got_le = vec![0x5555_5555u32; dst_h * dst_stride];
            let mut got_be = vec![0x6666_6666u32; dst_h * dst_stride];
            uyvy_to_rgb565_le_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got_le,
                dst_stride,
                0..dst_h,
            );
            uyvy_to_rgb565_be_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got_be,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(got_le, want_le, "rgb565 le quarter {src_w}x{src_h}");
            assert_eq!(got_be, want_be, "rgb565 be quarter {src_w}x{src_h}");

            // Tight last-row destination buffer.
            let tight_len = (dst_h - 1) * dst_stride + dst_rw;
            let mut tight_le = vec![0x5555_5555u32; tight_len];
            let mut tight_be = vec![0x6666_6666u32; tight_len];
            uyvy_to_rgb565_le_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut tight_le,
                dst_stride,
                0..dst_h,
            );
            uyvy_to_rgb565_be_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut tight_be,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(tight_le, want_le[..tight_len], "tight le {src_w}x{src_h}");
            assert_eq!(tight_be, want_be[..tight_len], "tight be {src_w}x{src_h}");

            // 3-way uneven (including odd boundaries!) split parity.
            if dst_h >= 3 {
                let s1 = 1usize;
                let s2 = ((dst_h * 2) / 3).max(s1 + 1).min(dst_h);
                let mut sp_le = vec![0x5555_5555u32; dst_h * dst_stride];
                let mut sp_be = vec![0x6666_6666u32; dst_h * dst_stride];
                {
                    let (b0, rest) = sp_le.split_at_mut(s1 * dst_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
                    uyvy_to_rgb565_le_quarter_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b0,
                        dst_stride,
                        0..s1,
                    );
                    uyvy_to_rgb565_le_quarter_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b1,
                        dst_stride,
                        s1..s2,
                    );
                    if s2 < dst_h {
                        uyvy_to_rgb565_le_quarter_band(
                            &src,
                            src_stride,
                            src_w,
                            src_h,
                            b2,
                            dst_stride,
                            s2..dst_h,
                        );
                    }
                }
                {
                    let (b0, rest) = sp_be.split_at_mut(s1 * dst_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
                    uyvy_to_rgb565_be_quarter_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b0,
                        dst_stride,
                        0..s1,
                    );
                    uyvy_to_rgb565_be_quarter_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b1,
                        dst_stride,
                        s1..s2,
                    );
                    if s2 < dst_h {
                        uyvy_to_rgb565_be_quarter_band(
                            &src,
                            src_stride,
                            src_w,
                            src_h,
                            b2,
                            dst_stride,
                            s2..dst_h,
                        );
                    }
                }
                assert_eq!(sp_le, want_le, "rgb565 le 3-way split {src_w}x{src_h}");
                assert_eq!(sp_be, want_be, "rgb565 be 3-way split {src_w}x{src_h}");
            }
        }

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0u32; 4 * 4];
        let sentinel = [0xA5A5_A5A5u32; 4];
        let mut dst = sentinel;
        uyvy_to_rgb565_le_quarter_band(&src_ok, 4, 4, 4, &mut dst, 1, 0..1);
        uyvy_to_rgb565_le_quarter_band(&src_ok, 4, 12, 4, &mut dst, 1, 0..1);
        uyvy_to_rgb565_le_quarter_band(&src_ok, 4, 8, 3, &mut dst, 1, 0..1);
        uyvy_to_rgb565_be_quarter_band(&src_ok, 4, 8, 4, &mut dst, 1, 0..2);
        uyvy_to_rgb565_be_quarter_band(&src_ok[..8], 4, 8, 4, &mut dst, 1, 0..1);
        uyvy_to_rgb565_be_quarter_band(&src_ok, 4, 8, 4, &mut dst[..0], 1, 0..1);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn uyvy_to_r8_quarter_and_half_rgb565_match_oracles_and_splits() {
        // 1. uyvy_to_r8_quarter_band: oracle + parity with uyvy_to_nv12_quarter_band Y plane +
        //    padded strides + tight dst + 3-way uneven splits.
        for &(src_w, src_h, s_pad, d_pad) in &[
            (16usize, 4usize, 0usize, 0usize),
            (16, 12, 2, 1),
            (32, 20, 4, 2),
            (64, 36, 6, 3),
        ] {
            let src_rp = src_w / 2;
            let src_stride = src_rp + s_pad;
            let dst_h = src_h / 4;
            let dst_rw = src_w / 16;
            let dst_stride = dst_rw + d_pad;

            let mut src = vec![0xDEAD_BEEFu32; src_h * src_stride];
            for y in 0..src_h {
                for px in 0..src_rp {
                    let u = ((px * 13 + y * 19 + 40) & 0xFF) as u32;
                    let y0 = ((px * 29 + y * 7 + 17) & 0xFF) as u32;
                    let v = ((px * 11 + y * 23 + 95) & 0xFF) as u32;
                    let y1 = ((px * 31 + y * 5 + 63) & 0xFF) as u32;
                    src[y * src_stride + px] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }

            let mut want = vec![0x5555_5555u32; dst_h * dst_stride];
            for dy in 0..dst_h {
                let sy = dy * 4 + 2;
                for wx in 0..dst_rw {
                    let mut p = [0u8; 4];
                    for (k, slot) in p.iter_mut().enumerate() {
                        let w = src[sy * src_stride + wx * 8 + k * 2];
                        *slot = ((((w >> 8) & 0xFF) + (w >> 24) + 1) >> 1) as u8;
                    }
                    want[dy * dst_stride + wx] = u32::from_le_bytes(p);
                }
            }

            let mut got = vec![0x5555_5555u32; dst_h * dst_stride];
            uyvy_to_r8_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(got, want, "r8 quarter {src_w}x{src_h}");

            // Parity with uyvy_to_nv12_quarter_band Y plane when dst_h is even and >= 2.
            if dst_h >= 2 && (dst_h & 1) == 0 && d_pad == 0 {
                let mut nv_y = vec![0u32; dst_h * dst_rw];
                let mut nv_uv = vec![0u32; (dst_h / 2) * dst_rw];
                uyvy_to_nv12_quarter_band(
                    &src,
                    src_stride,
                    src_w,
                    src_h,
                    &mut nv_y,
                    &mut nv_uv,
                    0..dst_h,
                );
                assert_eq!(got, nv_y, "r8 quarter == nv12 Y {src_w}x{src_h}");
            }

            let tight_len = (dst_h - 1) * dst_stride + dst_rw;
            let mut tight = vec![0x5555_5555u32; tight_len];
            uyvy_to_r8_quarter_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut tight,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(tight, want[..tight_len], "tight r8 quarter {src_w}x{src_h}");

            if dst_h >= 3 {
                let s1 = 1usize;
                let s2 = ((dst_h * 2) / 3).max(s1 + 1).min(dst_h);
                let mut sp = vec![0x5555_5555u32; dst_h * dst_stride];
                let (b0, rest) = sp.split_at_mut(s1 * dst_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
                uyvy_to_r8_quarter_band(&src, src_stride, src_w, src_h, b0, dst_stride, 0..s1);
                uyvy_to_r8_quarter_band(&src, src_stride, src_w, src_h, b1, dst_stride, s1..s2);
                if s2 < dst_h {
                    uyvy_to_r8_quarter_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b2,
                        dst_stride,
                        s2..dst_h,
                    );
                }
                assert_eq!(sp, want, "r8 quarter 3-way split {src_w}x{src_h}");
            }
        }

        // 2. uyvy_half_to_rgb565_{le,be}_band: oracle + padded strides + tight dst + 3-way splits.
        for &(src_w, src_h, s_pad, d_pad) in &[
            (4usize, 2usize, 0usize, 0usize),
            (8, 6, 2, 1),
            (16, 10, 3, 2),
            (40, 22, 4, 3),
        ] {
            let src_rp = src_w / 2;
            let src_stride = src_rp + s_pad;
            let dst_h = src_h / 2;
            let dst_rw = src_w / 4;
            let dst_stride = dst_rw + d_pad;

            let mut src = vec![0xCAFE_BABEu32; src_h * src_stride];
            for y in 0..src_h {
                for px in 0..src_rp {
                    let u = ((px * 23 + y * 11 + 30) & 0xFF) as u32;
                    let y0 = ((px * 17 + y * 29 + 15) & 0xFF) as u32;
                    let v = ((px * 19 + y * 13 + 75) & 0xFF) as u32;
                    let y1 = ((px * 31 + y * 7 + 55) & 0xFF) as u32;
                    src[y * src_stride + px] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }

            let mut want_le = vec![0x5555_5555u32; dst_h * dst_stride];
            let mut want_be = vec![0x6666_6666u32; dst_h * dst_stride];
            for dy in 0..dst_h {
                let sy = dy * 2 + 1;
                for wx in 0..dst_rw {
                    let mut le_px = [0u16; 2];
                    for (k, slot) in le_px.iter_mut().enumerate() {
                        let w = src[sy * src_stride + wx * 2 + k];
                        let u = (w & 0xFF) as i32;
                        let y0 = (w >> 8) & 0xFF;
                        let v = ((w >> 16) & 0xFF) as i32;
                        let y1 = w >> 24;
                        let ym = ((y0 + y1 + 1) >> 1) as i32;
                        let du = u - 128;
                        let dv = v - 128;
                        let r = (ym + ((359 * dv + 128) >> 8)).clamp(0, 255) as u16;
                        let g = (ym + ((128 - 88 * du - 183 * dv) >> 8)).clamp(0, 255) as u16;
                        let b = (ym + ((454 * du + 128) >> 8)).clamp(0, 255) as u16;
                        *slot = ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3);
                    }
                    want_le[dy * dst_stride + wx] = (le_px[0] as u32) | ((le_px[1] as u32) << 16);
                    let b0 = le_px[0].to_be_bytes();
                    let b1 = le_px[1].to_be_bytes();
                    want_be[dy * dst_stride + wx] =
                        u32::from_le_bytes([b0[0], b0[1], b1[0], b1[1]]);
                }
            }

            let mut got_le = vec![0x5555_5555u32; dst_h * dst_stride];
            let mut got_be = vec![0x6666_6666u32; dst_h * dst_stride];
            uyvy_half_to_rgb565_le_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got_le,
                dst_stride,
                0..dst_h,
            );
            uyvy_half_to_rgb565_be_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got_be,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(got_le, want_le, "half rgb565 le {src_w}x{src_h}");
            assert_eq!(got_be, want_be, "half rgb565 be {src_w}x{src_h}");

            let tight_len = (dst_h - 1) * dst_stride + dst_rw;
            let mut tight_le = vec![0x5555_5555u32; tight_len];
            let mut tight_be = vec![0x6666_6666u32; tight_len];
            uyvy_half_to_rgb565_le_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut tight_le,
                dst_stride,
                0..dst_h,
            );
            uyvy_half_to_rgb565_be_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut tight_be,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(
                tight_le,
                want_le[..tight_len],
                "tight half le {src_w}x{src_h}"
            );
            assert_eq!(
                tight_be,
                want_be[..tight_len],
                "tight half be {src_w}x{src_h}"
            );

            if dst_h >= 3 {
                let s1 = 1usize;
                let s2 = ((dst_h * 2) / 3).max(s1 + 1).min(dst_h);
                let mut sp_le = vec![0x5555_5555u32; dst_h * dst_stride];
                let mut sp_be = vec![0x6666_6666u32; dst_h * dst_stride];
                {
                    let (b0, rest) = sp_le.split_at_mut(s1 * dst_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
                    uyvy_half_to_rgb565_le_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b0,
                        dst_stride,
                        0..s1,
                    );
                    uyvy_half_to_rgb565_le_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b1,
                        dst_stride,
                        s1..s2,
                    );
                    if s2 < dst_h {
                        uyvy_half_to_rgb565_le_band(
                            &src,
                            src_stride,
                            src_w,
                            src_h,
                            b2,
                            dst_stride,
                            s2..dst_h,
                        );
                    }
                }
                {
                    let (b0, rest) = sp_be.split_at_mut(s1 * dst_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
                    uyvy_half_to_rgb565_be_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b0,
                        dst_stride,
                        0..s1,
                    );
                    uyvy_half_to_rgb565_be_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b1,
                        dst_stride,
                        s1..s2,
                    );
                    if s2 < dst_h {
                        uyvy_half_to_rgb565_be_band(
                            &src,
                            src_stride,
                            src_w,
                            src_h,
                            b2,
                            dst_stride,
                            s2..dst_h,
                        );
                    }
                }
                assert_eq!(sp_le, want_le, "half le 3-way split {src_w}x{src_h}");
                assert_eq!(sp_be, want_be, "half be 3-way split {src_w}x{src_h}");
            }
        }

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0u32; 8 * 4];
        let sentinel = [0xA5A5_A5A5u32; 4];
        let mut dst = sentinel;
        uyvy_to_r8_quarter_band(&src_ok, 8, 8, 4, &mut dst, 1, 0..1);
        uyvy_to_r8_quarter_band(&src_ok, 8, 16, 3, &mut dst, 1, 0..1);
        uyvy_to_r8_quarter_band(&src_ok[..16], 8, 16, 4, &mut dst, 1, 0..1);
        uyvy_half_to_rgb565_le_band(&src_ok, 2, 2, 2, &mut dst, 1, 0..1);
        uyvy_half_to_rgb565_le_band(&src_ok, 2, 4, 1, &mut dst, 1, 0..1);
        uyvy_half_to_rgb565_be_band(&src_ok, 2, 4, 2, &mut dst, 1, 0..2);
        uyvy_half_to_rgb565_be_band(&src_ok[..2], 2, 4, 2, &mut dst, 1, 0..1);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn uyvy_to_r8_eighth_and_r8_sobel_grad_mag_match_oracles_and_splits() {
        // 1. uyvy_to_r8_eighth_band: oracle + padded strides + tight dst + 3-way splits.
        for &(src_w, src_h, s_pad, d_pad) in &[
            (32usize, 8usize, 0usize, 0usize),
            (32, 24, 4, 1),
            (64, 40, 6, 2),
            (128, 72, 8, 3),
        ] {
            let src_rp = src_w / 2;
            let src_stride = src_rp + s_pad;
            let dst_h = src_h / 8;
            let dst_rw = src_w / 32;
            let dst_stride = dst_rw + d_pad;

            let mut src = vec![0xDEAD_BEEFu32; src_h * src_stride];
            for y in 0..src_h {
                for px in 0..src_rp {
                    let u = ((px * 13 + y * 17 + 35) & 0xFF) as u32;
                    let y0 = ((px * 23 + y * 11 + 19) & 0xFF) as u32;
                    let v = ((px * 29 + y * 7 + 80) & 0xFF) as u32;
                    let y1 = ((px * 31 + y * 5 + 53) & 0xFF) as u32;
                    src[y * src_stride + px] = u | (y0 << 8) | (v << 16) | (y1 << 24);
                }
            }

            let mut want = vec![0x5555_5555u32; dst_h * dst_stride];
            for dy in 0..dst_h {
                let sy = dy * 8 + 4;
                for wx in 0..dst_rw {
                    let mut p = [0u8; 4];
                    for (k, slot) in p.iter_mut().enumerate() {
                        let w = src[sy * src_stride + wx * 16 + k * 4];
                        *slot = ((((w >> 8) & 0xFF) + (w >> 24) + 1) >> 1) as u8;
                    }
                    want[dy * dst_stride + wx] = u32::from_le_bytes(p);
                }
            }

            let mut got = vec![0x5555_5555u32; dst_h * dst_stride];
            uyvy_to_r8_eighth_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut got,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(got, want, "r8 eighth {src_w}x{src_h}");

            let tight_len = (dst_h - 1) * dst_stride + dst_rw;
            let mut tight = vec![0x5555_5555u32; tight_len];
            uyvy_to_r8_eighth_band(
                &src,
                src_stride,
                src_w,
                src_h,
                &mut tight,
                dst_stride,
                0..dst_h,
            );
            assert_eq!(tight, want[..tight_len], "tight r8 eighth {src_w}x{src_h}");

            if dst_h >= 3 {
                let s1 = 1usize;
                let s2 = ((dst_h * 2) / 3).max(s1 + 1).min(dst_h);
                let mut sp = vec![0x5555_5555u32; dst_h * dst_stride];
                let (b0, rest) = sp.split_at_mut(s1 * dst_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
                uyvy_to_r8_eighth_band(&src, src_stride, src_w, src_h, b0, dst_stride, 0..s1);
                uyvy_to_r8_eighth_band(&src, src_stride, src_w, src_h, b1, dst_stride, s1..s2);
                if s2 < dst_h {
                    uyvy_to_r8_eighth_band(
                        &src,
                        src_stride,
                        src_w,
                        src_h,
                        b2,
                        dst_stride,
                        s2..dst_h,
                    );
                }
                assert_eq!(sp, want, "r8 eighth 3-way split {src_w}x{src_h}");
            }
        }

        // 2. r8_sobel_grad_mag_band: exact scalar 3x3 Sobel oracle across sizes/borders/strides,
        //    uniform-zero check, sharp-step saturation check, tight dst, and 3-way splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 2),
            (8, 3, 2, 1),
            (12, 7, 1, 3),
            (28, 17, 3, 2),
            (40, 21, 0, 2),
        ] {
            let rw = w / 4;
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src_u32 = vec![0xDEAD_BEEFu32; h * s_stride];
            let mut src_b = vec![0u8; h * w];
            for y in 0..h {
                for x in 0..w {
                    src_b[y * w + x] =
                        ((x * 37 + y * 53 + ((x / 3 + y / 4) & 1) * 180) & 0xFF) as u8;
                }
                for wx in 0..rw {
                    let b = &src_b[y * w + wx * 4..y * w + wx * 4 + 4];
                    src_u32[y * s_stride + wx] = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                }
            }

            let px_at = |x: i32, y: i32| -> i32 {
                let cx = x.clamp(0, (w - 1) as i32) as usize;
                let cy = y.clamp(0, (h - 1) as i32) as usize;
                src_b[cy * w + cx] as i32
            };

            let mut want = vec![0x5555_5555u32; h * d_stride];
            for y in 0..h {
                let yi = y as i32;
                for wx in 0..rw {
                    let mut out = [0u8; 4];
                    for (k, slot) in out.iter_mut().enumerate() {
                        let xi = (wx * 4 + k) as i32;
                        let tl = px_at(xi - 1, yi - 1);
                        let tc = px_at(xi, yi - 1);
                        let tr = px_at(xi + 1, yi - 1);
                        let ml = px_at(xi - 1, yi);
                        let mr = px_at(xi + 1, yi);
                        let bl = px_at(xi - 1, yi + 1);
                        let bc = px_at(xi, yi + 1);
                        let br = px_at(xi + 1, yi + 1);
                        let gx = (tr + 2 * mr + br) - (tl + 2 * ml + bl);
                        let gy = (bl + 2 * bc + br) - (tl + 2 * tc + tr);
                        let mag = ((gx.unsigned_abs() + gy.unsigned_abs()) >> 2).min(255);
                        *slot = mag as u8;
                    }
                    want[y * d_stride + wx] = u32::from_le_bytes(out);
                }
            }

            let mut got = vec![0x5555_5555u32; h * d_stride];
            r8_sobel_grad_mag_band(&src_u32, s_stride, w, h, &mut got, d_stride, 0..h);
            assert_eq!(got, want, "sobel {w}x{h}");

            let tight_len = (h - 1) * d_stride + rw;
            let mut tight = vec![0x5555_5555u32; tight_len];
            r8_sobel_grad_mag_band(&src_u32, s_stride, w, h, &mut tight, d_stride, 0..h);
            assert_eq!(tight, want[..tight_len], "tight sobel {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp = vec![0x5555_5555u32; h * d_stride];
                let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_sobel_grad_mag_band(&src_u32, s_stride, w, h, b0, d_stride, 0..s1);
                r8_sobel_grad_mag_band(&src_u32, s_stride, w, h, b1, d_stride, s1..s2);
                if s2 < h {
                    r8_sobel_grad_mag_band(&src_u32, s_stride, w, h, b2, d_stride, s2..h);
                }
                assert_eq!(sp, want, "sobel 3-way split {w}x{h}");
            }
        }

        // Flat uniform image -> strictly 0 everywhere; hard 0->255 corner hits 255 saturation.
        let flat = [0x8080_8080u32; 4 * 4];
        let mut flat_out = [0xFFFF_FFFFu32; 4 * 4];
        r8_sobel_grad_mag_band(&flat, 4, 16, 4, &mut flat_out, 4, 0..4);
        assert!(flat_out.iter().all(|&w| w == 0));

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0u32; 16 * 8];
        let sentinel = [0xA5A5_A5A5u32; 4];
        let mut dst = sentinel;
        uyvy_to_r8_eighth_band(&src_ok, 16, 16, 8, &mut dst, 1, 0..1);
        uyvy_to_r8_eighth_band(&src_ok, 16, 32, 7, &mut dst, 1, 0..1);
        uyvy_to_r8_eighth_band(&src_ok[..64], 16, 32, 8, &mut dst, 1, 0..1);
        r8_sobel_grad_mag_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_sobel_grad_mag_band(&src_ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_sobel_grad_mag_band(&src_ok, 1, 4, 2, &mut dst, 1, 0..3);
        r8_sobel_grad_mag_band(&src_ok[..1], 1, 4, 2, &mut dst, 1, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn rgb565_overlay_focus_peaking_and_r8_hist256_match_oracles_and_splits() {
        // 1. rgb565_overlay_focus_peaking_{le,be}_band:
        //    Exhaustive 4-lane bitmask coverage (0b0000..=0b1111), edge thresholds (0, 1, 80,
        //    128, 255), even widths (both %4==0 and %4==2 with dirty grad tail), padded strides,
        //    tight dst, LE & BE parity, and 3-way uneven splits.
        let mut seed = 0x2718_2818u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1a. All 16 4-pixel hit patterns on a 64x1 row for LE and BE.
        {
            let w = 64usize;
            let mut grad = [0u32; 16];
            let mut orig = [0u32; 32];
            for w_slot in &mut orig {
                *w_slot = next_u32();
            }
            let thresh = 100u8;
            for (mask, g_slot) in grad.iter_mut().enumerate() {
                let mut bytes = [0u8; 4];
                for (lane, b) in bytes.iter_mut().enumerate() {
                    *b = if (mask & (1 << lane)) != 0 {
                        thresh.wrapping_add((lane as u8) * 17)
                    } else {
                        thresh - 1 - (lane as u8)
                    };
                }
                *g_slot = u32::from_le_bytes(bytes);
            }
            let hl = 0xF81Fu16; // magenta
            for be in [false, true] {
                let hl_u16 = if be { hl.swap_bytes() } else { hl };
                let mut want = orig;
                for (wx, &gw) in grad.iter().enumerate() {
                    let gbytes = gw.to_le_bytes();
                    for pair in 0..2 {
                        let mut p0 = (want[wx * 2 + pair] & 0xFFFF) as u16;
                        let mut p1 = (want[wx * 2 + pair] >> 16) as u16;
                        if gbytes[pair * 2] >= thresh {
                            p0 = hl_u16;
                        }
                        if gbytes[pair * 2 + 1] >= thresh {
                            p1 = hl_u16;
                        }
                        want[wx * 2 + pair] = (p0 as u32) | ((p1 as u32) << 16);
                    }
                }
                let mut got = orig;
                if be {
                    rgb565_overlay_focus_peaking_be_band(
                        &mut got,
                        32,
                        &grad,
                        16,
                        w,
                        1,
                        thresh,
                        hl,
                        0..1,
                    );
                } else {
                    rgb565_overlay_focus_peaking_le_band(
                        &mut got,
                        32,
                        &grad,
                        16,
                        w,
                        1,
                        thresh,
                        hl,
                        0..1,
                    );
                }
                assert_eq!(got, want, "all-16 mask patterns be={be}");
            }
        }

        // 1b. Multi-size oracle + padded strides + dirty tail + thresholds + 3-way splits.
        for &(w, h, dst_pad, grad_pad) in &[
            (2usize, 1usize, 0usize, 0usize),
            (6, 5, 2, 1),
            (10, 7, 1, 2),
            (16, 9, 3, 2),
            (20, 6, 0, 1),
            (32, 11, 2, 3),
        ] {
            let dst_rw = w / 2;
            let grad_rw = w.div_ceil(4);
            let dst_stride = dst_rw + dst_pad;
            let grad_stride = grad_rw + grad_pad;
            let mut base_fb = vec![0u32; h * dst_stride];
            for slot in &mut base_fb {
                *slot = next_u32();
            }
            let mut grad = vec![0u32; h * grad_stride];
            for y in 0..h {
                for wx in 0..grad_rw {
                    let mut b = [0u8; 4];
                    for (lane, slot) in b.iter_mut().enumerate() {
                        let x = wx * 4 + lane;
                        *slot = if x < w {
                            match (x + y * 5) % 11 {
                                0 => 0,
                                1 => 255,
                                2 => 127,
                                3 => 128,
                                _ => (next_u32() & 0xFF) as u8,
                            }
                        } else {
                            // Dirty high bytes in tail word must never affect dst or padding.
                            0xFF
                        };
                    }
                    grad[y * grad_stride + wx] = u32::from_le_bytes(b);
                }
            }

            for &(thresh, hl) in &[
                (0u8, 0x07E0u16),
                (1, 0xF800),
                (80, 0xFFE0),
                (128, 0x001F),
                (255, 0xA55A),
            ] {
                for be in [false, true] {
                    let hl_wire = if be { hl.swap_bytes() } else { hl };
                    let mut want = base_fb.clone();
                    for y in 0..h {
                        for dx in 0..dst_rw {
                            let x0 = dx * 2;
                            let gw = grad[y * grad_stride + (x0 / 4)].to_le_bytes();
                            let lane0 = x0 & 3;
                            let mut p0 = (want[y * dst_stride + dx] & 0xFFFF) as u16;
                            let mut p1 = (want[y * dst_stride + dx] >> 16) as u16;
                            if gw[lane0] >= thresh {
                                p0 = hl_wire;
                            }
                            if gw[lane0 + 1] >= thresh {
                                p1 = hl_wire;
                            }
                            want[y * dst_stride + dx] = (p0 as u32) | ((p1 as u32) << 16);
                        }
                    }

                    let mut got = base_fb.clone();
                    if be {
                        rgb565_overlay_focus_peaking_be_band(
                            &mut got,
                            dst_stride,
                            &grad,
                            grad_stride,
                            w,
                            h,
                            thresh,
                            hl,
                            0..h,
                        );
                    } else {
                        rgb565_overlay_focus_peaking_le_band(
                            &mut got,
                            dst_stride,
                            &grad,
                            grad_stride,
                            w,
                            h,
                            thresh,
                            hl,
                            0..h,
                        );
                    }
                    assert_eq!(got, want, "peaking {w}x{h} t={thresh} be={be}");

                    let tight_len = (h - 1) * dst_stride + dst_rw;
                    let mut tight = base_fb[..tight_len].to_vec();
                    if be {
                        rgb565_overlay_focus_peaking_be_band(
                            &mut tight,
                            dst_stride,
                            &grad,
                            grad_stride,
                            w,
                            h,
                            thresh,
                            hl,
                            0..h,
                        );
                    } else {
                        rgb565_overlay_focus_peaking_le_band(
                            &mut tight,
                            dst_stride,
                            &grad,
                            grad_stride,
                            w,
                            h,
                            thresh,
                            hl,
                            0..h,
                        );
                    }
                    assert_eq!(
                        tight,
                        want[..tight_len],
                        "peaking tight {w}x{h} t={thresh} be={be}"
                    );

                    if h >= 3 {
                        let s1 = 1usize;
                        let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                        let mut sp = base_fb.clone();
                        let (b0, rest) = sp.split_at_mut(s1 * dst_stride);
                        let (b1, b2) = rest.split_at_mut((s2 - s1) * dst_stride);
                        if be {
                            rgb565_overlay_focus_peaking_be_band(
                                b0,
                                dst_stride,
                                &grad,
                                grad_stride,
                                w,
                                h,
                                thresh,
                                hl,
                                0..s1,
                            );
                            rgb565_overlay_focus_peaking_be_band(
                                b1,
                                dst_stride,
                                &grad,
                                grad_stride,
                                w,
                                h,
                                thresh,
                                hl,
                                s1..s2,
                            );
                            if s2 < h {
                                rgb565_overlay_focus_peaking_be_band(
                                    b2,
                                    dst_stride,
                                    &grad,
                                    grad_stride,
                                    w,
                                    h,
                                    thresh,
                                    hl,
                                    s2..h,
                                );
                            }
                        } else {
                            rgb565_overlay_focus_peaking_le_band(
                                b0,
                                dst_stride,
                                &grad,
                                grad_stride,
                                w,
                                h,
                                thresh,
                                hl,
                                0..s1,
                            );
                            rgb565_overlay_focus_peaking_le_band(
                                b1,
                                dst_stride,
                                &grad,
                                grad_stride,
                                w,
                                h,
                                thresh,
                                hl,
                                s1..s2,
                            );
                            if s2 < h {
                                rgb565_overlay_focus_peaking_le_band(
                                    b2,
                                    dst_stride,
                                    &grad,
                                    grad_stride,
                                    w,
                                    h,
                                    thresh,
                                    hl,
                                    s2..h,
                                );
                            }
                        }
                        assert_eq!(sp, want, "peaking 3-way split {w}x{h} t={thresh} be={be}");
                    }
                }
            }
        }

        // 1c. End-to-end Sobel -> focus peaking pipeline on a sharp synthetic edge.
        {
            let (w, h) = (16usize, 8usize);
            let mut r8 = vec![0u32; h * 4];
            for y in 0..h {
                r8[y * 4] = 0x1010_1010;
                r8[y * 4 + 1] = 0x1010_1010;
                r8[y * 4 + 2] = 0xF0F0_F0F0;
                r8[y * 4 + 3] = 0xF0F0_F0F0;
            }
            let mut grad = vec![0u32; h * 4];
            r8_sobel_grad_mag_band(&r8, 4, w, h, &mut grad, 4, 0..h);
            let mut fb = vec![0x1234_5678u32; h * 8];
            rgb565_overlay_focus_peaking_le_band(&mut fb, 8, &grad, 4, w, h, 80, 0x07E0, 0..h);
            // Edge sits at columns 7 & 8 (dst words 3 hi halfword & 4 lo halfword); flat sides untouched.
            for y in 0..h {
                assert_eq!(fb[y * 8], 0x1234_5678);
                assert_eq!(fb[y * 8 + 7], 0x1234_5678);
                assert_eq!((fb[y * 8 + 3] >> 16) as u16, 0x07E0);
                assert_eq!((fb[y * 8 + 4] & 0xFFFF) as u16, 0x07E0);
            }
        }

        // 2. r8_hist256_band: oracle parity across %4==0 and non-%4 widths (with dirty tail),
        //    row_step/col_step_words combos (including 0->1), accumulation, and 3-way uneven splits.
        for &(w, h, pad) in &[
            (1usize, 1usize, 0usize),
            (2, 3, 1),
            (3, 5, 2),
            (4, 4, 0),
            (5, 7, 1),
            (7, 9, 2),
            (12, 11, 3),
            (19, 13, 1),
            (32, 15, 2),
        ] {
            let rw = w.div_ceil(4);
            let stride = rw + pad;
            let mut img = vec![0xDEAD_BEEFu32; h * stride];
            let mut bytes = vec![0u8; h * w];
            for y in 0..h {
                for wx in 0..rw {
                    let mut lane_bytes = [0xAAu8; 4]; // dirty tail sentinel
                    for (lane, slot) in lane_bytes.iter_mut().enumerate() {
                        let x = wx * 4 + lane;
                        if x < w {
                            let v = (next_u32() & 0xFF) as u8;
                            *slot = v;
                            bytes[y * w + x] = v;
                        }
                    }
                    img[y * stride + wx] = u32::from_le_bytes(lane_bytes);
                }
            }

            for &(rstep, cstep) in &[(0usize, 0usize), (1, 1), (2, 1), (1, 2), (3, 2), (4, 3)] {
                let sy = rstep.max(1);
                let sx = cstep.max(1);
                let mut want = [0u32; 256];
                let mut want_n = 0u32;
                let mut y = 0usize;
                while y < h {
                    let mut wx = 0usize;
                    while wx < rw {
                        let base_x = wx * 4;
                        let end_x = (base_x + 4).min(w);
                        for x in base_x..end_x {
                            want[bytes[y * w + x] as usize] += 1;
                            want_n += 1;
                        }
                        wx += sx;
                    }
                    y += sy;
                }

                let mut got = [0u32; 256];
                let got_n = r8_hist256_band(&img, stride, w, h, 0..h, rstep, cstep, &mut got);
                assert_eq!(got_n, want_n, "hist count {w}x{h} rs={rstep} cs={cstep}");
                assert_eq!(got, want, "hist bins {w}x{h} rs={rstep} cs={cstep}");
                assert_eq!(got.iter().copied().sum::<u32>(), got_n);

                // Accumulation onto pre-existing counts.
                let mut acc = [5u32; 256];
                let acc_n = r8_hist256_band(&img, stride, w, h, 0..h, rstep, cstep, &mut acc);
                assert_eq!(acc_n, want_n);
                for i in 0..256 {
                    assert_eq!(acc[i], want[i] + 5);
                }

                // 3-way uneven split parity (including narrow bands with 0 aligned rows).
                if h >= 3 {
                    let s1 = 1usize;
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut b0 = [0u32; 256];
                    let mut b1 = [0u32; 256];
                    let mut b2 = [0u32; 256];
                    let n0 = r8_hist256_band(&img, stride, w, h, 0..s1, rstep, cstep, &mut b0);
                    let n1 = r8_hist256_band(&img, stride, w, h, s1..s2, rstep, cstep, &mut b1);
                    let n2 = if s2 < h {
                        r8_hist256_band(&img, stride, w, h, s2..h, rstep, cstep, &mut b2)
                    } else {
                        0
                    };
                    let mut merged = [0u32; 256];
                    for i in 0..256 {
                        merged[i] = b0[i] + b1[i] + b2[i];
                    }
                    assert_eq!(
                        n0 + n1 + n2,
                        want_n,
                        "hist split count {w}x{h} rs={rstep} cs={cstep}"
                    );
                    assert_eq!(
                        merged, want,
                        "hist split bins {w}x{h} rs={rstep} cs={cstep}"
                    );
                }
            }
        }

        // 2b. Pairing with uyvy_to_r8_eighth_band -> r8_hist256_band -> build_percentile_stretch_lut.
        {
            let (src_w, src_h) = (64usize, 16usize);
            let mut uyvy = vec![0u32; src_h * (src_w / 2)];
            for y in 0..src_h {
                for px in 0..(src_w / 2) {
                    let luma = (30 + ((y * 7 + px * 5) % 180)) as u8;
                    uyvy[y * (src_w / 2) + px] = u32::from_le_bytes([128, luma, 128, luma]);
                }
            }
            let mut r8 = [0u32; 2 * 2];
            uyvy_to_r8_eighth_band(&uyvy, src_w / 2, src_w, src_h, &mut r8, 2, 0..2);
            let mut bins = [0u32; 256];
            let n = r8_hist256_band(&r8, 2, 8, 2, 0..2, 1, 1, &mut bins);
            assert_eq!(n, 16);
            let mut lut = [0u8; 256];
            let (lo, hi) = build_percentile_stretch_lut(&bins, 50, 950, 16, &mut lut);
            assert!(lo < hi);
            assert!(lut.windows(2).all(|w| w[0] <= w[1]));
            assert_eq!(lut[0], 0);
            assert_eq!(lut[255], 255);
        }

        // 3. Invalid inputs leave destination / bins completely untouched.
        let grad_ok = [0xFFFF_FFFFu32; 4];
        let fb_sentinel = [0x5A5A_A5A5u32; 8];
        let mut fb = fb_sentinel;
        rgb565_overlay_focus_peaking_le_band(&mut fb, 2, &grad_ok, 1, 0, 2, 10, 0xF800, 0..2);
        rgb565_overlay_focus_peaking_le_band(&mut fb, 2, &grad_ok, 1, 3, 2, 10, 0xF800, 0..2);
        rgb565_overlay_focus_peaking_le_band(&mut fb, 2, &grad_ok, 1, 4, 0, 10, 0xF800, 0..0);
        rgb565_overlay_focus_peaking_le_band(&mut fb, 2, &grad_ok, 1, 4, 2, 10, 0xF800, 0..3);
        rgb565_overlay_focus_peaking_be_band(&mut fb, 1, &grad_ok, 1, 4, 2, 10, 0xF800, 0..2);
        rgb565_overlay_focus_peaking_be_band(&mut fb[..3], 2, &grad_ok, 1, 4, 2, 10, 0xF800, 0..2);
        rgb565_overlay_focus_peaking_le_band(&mut fb, 2, &grad_ok[..1], 1, 4, 2, 10, 0xF800, 0..2);
        assert_eq!(fb, fb_sentinel);

        let bins_sentinel = [7u32; 256];
        let mut bins = bins_sentinel;
        assert_eq!(r8_hist256_band(&grad_ok, 1, 0, 2, 0..2, 1, 1, &mut bins), 0);
        assert_eq!(r8_hist256_band(&grad_ok, 1, 4, 0, 0..0, 1, 1, &mut bins), 0);
        assert_eq!(r8_hist256_band(&grad_ok, 1, 4, 2, 0..3, 1, 1, &mut bins), 0);
        assert_eq!(r8_hist256_band(&grad_ok, 1, 8, 2, 0..2, 1, 1, &mut bins), 0);
        assert_eq!(
            r8_hist256_band(&grad_ok[..1], 1, 4, 2, 0..2, 1, 1, &mut bins),
            0
        );
        assert_eq!(r8_hist256_band(&grad_ok, 1, 4, 4, 1..3, 4, 1, &mut bins), 0);
        assert_eq!(bins, bins_sentinel);
    }

    #[test]
    fn r8_apply_lut_and_uyvy_luma_lut_quarter_match_oracles_dirty_tails_and_splits() {
        let mut seed = 0x3141_5926u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // Non-trivial non-monotonic LUT covering all 256 input values.
        let mut lut = [0u8; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            *slot = (((i * 73) ^ (i >> 2) ^ 0xA5) & 0xFF) as u8;
        }
        let mut id_lut = [0u8; 256];
        for (i, slot) in id_lut.iter_mut().enumerate() {
            *slot = i as u8;
        }

        // 1. r8_apply_lut_u32_band & r8_apply_lut_in_place_band:
        //    All 4 width_px % 4 remainders (0, 1, 2, 3), dirty-tail preservation in dst/in-place,
        //    padded strides, tight dst, and 3-way uneven lock-free splits.
        for &(w, h, s_pad, d_pad) in &[
            (1usize, 1usize, 0usize, 0usize),
            (2, 3, 1, 2),
            (3, 5, 2, 1),
            (4, 4, 0, 0),
            (5, 7, 1, 2),
            (7, 9, 2, 1),
            (12, 8, 3, 2),
            (19, 11, 1, 3),
            (32, 10, 2, 2),
        ] {
            let rw = w.div_ceil(4);
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src = vec![0xCAFE_BABEu32; h * s_stride];
            let mut dst_init = vec![0x55AA_33CCu32; h * d_stride];
            for y in 0..h {
                for wx in 0..rw {
                    src[y * s_stride + wx] = next_u32();
                    dst_init[y * d_stride + wx] = next_u32();
                }
            }

            // Scalar byte-by-byte oracle preserving dst tail bytes and stride padding.
            let mut want_oop = dst_init.clone();
            let mut want_ip = src.clone();
            for y in 0..h {
                for wx in 0..rw {
                    let sb = src[y * s_stride + wx].to_le_bytes();
                    let mut db_oop = want_oop[y * d_stride + wx].to_le_bytes();
                    let mut db_ip = want_ip[y * s_stride + wx].to_le_bytes();
                    for lane in 0..4 {
                        if wx * 4 + lane < w {
                            db_oop[lane] = lut[sb[lane] as usize];
                            db_ip[lane] = lut[sb[lane] as usize];
                        }
                    }
                    want_oop[y * d_stride + wx] = u32::from_le_bytes(db_oop);
                    want_ip[y * s_stride + wx] = u32::from_le_bytes(db_ip);
                }
            }

            // Out-of-place single pass
            let mut got_oop = dst_init.clone();
            r8_apply_lut_u32_band(&src, s_stride, w, h, &lut, &mut got_oop, d_stride, 0..h);
            assert_eq!(got_oop, want_oop, "lut oop {w}x{h}");

            // Out-of-place tight dst
            let tight_len = (h - 1) * d_stride + rw;
            let mut tight_oop = dst_init[..tight_len].to_vec();
            r8_apply_lut_u32_band(&src, s_stride, w, h, &lut, &mut tight_oop, d_stride, 0..h);
            assert_eq!(tight_oop, want_oop[..tight_len], "lut oop tight {w}x{h}");

            // In-place single pass
            let mut got_ip = src.clone();
            r8_apply_lut_in_place_band(&mut got_ip, s_stride, w, h, &lut, 0..h);
            assert_eq!(got_ip, want_ip, "lut in-place {w}x{h}");

            // Identity LUT leaves buffer bit-identical (including dirty tails & padding)
            let mut got_id = src.clone();
            r8_apply_lut_in_place_band(&mut got_id, s_stride, w, h, &id_lut, 0..h);
            assert_eq!(got_id, src, "lut identity {w}x{h}");

            // 3-way uneven splits for both out-of-place and in-place
            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);

                let mut sp_oop = dst_init.clone();
                let (b0, rest) = sp_oop.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_apply_lut_u32_band(&src, s_stride, w, h, &lut, b0, d_stride, 0..s1);
                r8_apply_lut_u32_band(&src, s_stride, w, h, &lut, b1, d_stride, s1..s2);
                if s2 < h {
                    r8_apply_lut_u32_band(&src, s_stride, w, h, &lut, b2, d_stride, s2..h);
                }
                assert_eq!(sp_oop, want_oop, "lut oop 3-way split {w}x{h}");

                let mut sp_ip = src.clone();
                let (i0, rest) = sp_ip.split_at_mut(s1 * s_stride);
                let (i1, i2) = rest.split_at_mut((s2 - s1) * s_stride);
                r8_apply_lut_in_place_band(i0, s_stride, w, h, &lut, 0..s1);
                r8_apply_lut_in_place_band(i1, s_stride, w, h, &lut, s1..s2);
                if s2 < h {
                    r8_apply_lut_in_place_band(i2, s_stride, w, h, &lut, s2..h);
                }
                assert_eq!(sp_ip, want_ip, "lut in-place 3-way split {w}x{h}");
            }
        }

        // 2. uyvy_luma_lut_to_r8_quarter_band:
        //    Bit-exact parity against uyvy_to_r8_quarter_band + r8_apply_lut_in_place_band,
        //    scalar oracle, padded strides, tight dst, and 3-way uneven splits.
        for &(src_w, src_h, s_pad, d_pad) in &[
            (16usize, 4usize, 0usize, 0usize),
            (32, 12, 2, 1),
            (48, 20, 3, 2),
            (64, 28, 1, 3),
        ] {
            let dst_h = src_h / 4;
            let src_rw = src_w / 2;
            let dst_rw = src_w / 16;
            let s_stride = src_rw + s_pad;
            let d_stride = dst_rw + d_pad;

            let mut uyvy = vec![0u32; src_h * s_stride];
            for slot in &mut uyvy {
                *slot = next_u32();
            }

            // Two-pass composition oracle
            let mut two_pass = vec![0xA5A5_5A5Au32; dst_h * d_stride];
            uyvy_to_r8_quarter_band(
                &uyvy,
                s_stride,
                src_w,
                src_h,
                &mut two_pass,
                d_stride,
                0..dst_h,
            );
            r8_apply_lut_in_place_band(&mut two_pass, d_stride, src_w / 4, dst_h, &lut, 0..dst_h);

            // Direct scalar oracle
            let mut scalar = vec![0xA5A5_5A5Au32; dst_h * d_stride];
            for dy in 0..dst_h {
                let sy = dy * 4 + 2;
                for wx in 0..dst_rw {
                    let mut out = [0u8; 4];
                    for (lane, slot) in out.iter_mut().enumerate() {
                        let b = uyvy[sy * s_stride + wx * 8 + lane * 2].to_le_bytes();
                        let y_avg = ((b[1] as u16 + b[3] as u16 + 1) >> 1) as usize;
                        *slot = lut[y_avg];
                    }
                    scalar[dy * d_stride + wx] = u32::from_le_bytes(out);
                }
            }
            assert_eq!(two_pass, scalar, "two-pass vs scalar {src_w}x{src_h}");

            // Fused single-pass kernel
            let mut got = vec![0xA5A5_5A5Au32; dst_h * d_stride];
            uyvy_luma_lut_to_r8_quarter_band(
                &uyvy,
                s_stride,
                src_w,
                src_h,
                &lut,
                &mut got,
                d_stride,
                0..dst_h,
            );
            assert_eq!(got, scalar, "fused uyvy lut quarter {src_w}x{src_h}");

            // Tight dst
            let tight_len = (dst_h - 1) * d_stride + dst_rw;
            let mut tight = vec![0xA5A5_5A5Au32; tight_len];
            uyvy_luma_lut_to_r8_quarter_band(
                &uyvy,
                s_stride,
                src_w,
                src_h,
                &lut,
                &mut tight,
                d_stride,
                0..dst_h,
            );
            assert_eq!(
                tight,
                scalar[..tight_len],
                "fused uyvy lut quarter tight {src_w}x{src_h}"
            );

            // 3-way uneven splits
            if dst_h >= 3 {
                let s1 = 1usize;
                let s2 = ((dst_h * 2) / 3).max(s1 + 1).min(dst_h);
                let mut sp = vec![0xA5A5_5A5Au32; dst_h * d_stride];
                let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                uyvy_luma_lut_to_r8_quarter_band(
                    &uyvy,
                    s_stride,
                    src_w,
                    src_h,
                    &lut,
                    b0,
                    d_stride,
                    0..s1,
                );
                uyvy_luma_lut_to_r8_quarter_band(
                    &uyvy,
                    s_stride,
                    src_w,
                    src_h,
                    &lut,
                    b1,
                    d_stride,
                    s1..s2,
                );
                if s2 < dst_h {
                    uyvy_luma_lut_to_r8_quarter_band(
                        &uyvy,
                        s_stride,
                        src_w,
                        src_h,
                        &lut,
                        b2,
                        d_stride,
                        s2..dst_h,
                    );
                }
                assert_eq!(
                    sp, scalar,
                    "fused uyvy lut quarter 3-way split {src_w}x{src_h}"
                );
            }
        }

        // 2b. End-to-end low-light contrast stretch:
        //     uyvy_to_r8_eighth_band -> r8_hist256_band -> build_percentile_stretch_lut ->
        //     uyvy_luma_lut_to_r8_quarter_band stretches narrow low-light range [20..50] to [0..255].
        {
            let (src_w, src_h) = (64usize, 32usize);
            let mut uyvy = vec![0u32; src_h * (src_w / 2)];
            for y in 0..src_h {
                for px in 0..(src_w / 2) {
                    let luma = (20 + ((y * 3 + px * 5) % 31)) as u8;
                    uyvy[y * (src_w / 2) + px] = u32::from_le_bytes([128, luma, 128, luma]);
                }
            }
            let mut thumb = vec![0u32; 4 * 2];
            uyvy_to_r8_eighth_band(&uyvy, src_w / 2, src_w, src_h, &mut thumb, 2, 0..4);
            let mut bins = [0u32; 256];
            let n = r8_hist256_band(&thumb, 2, 8, 4, 0..4, 1, 1, &mut bins);
            assert_eq!(n, 32);
            let mut stretch = [0u8; 256];
            build_percentile_stretch_lut(&bins, 50, 950, 8, &mut stretch);
            let mut boosted = vec![0u32; 8 * 4];
            uyvy_luma_lut_to_r8_quarter_band(
                &uyvy,
                src_w / 2,
                src_w,
                src_h,
                &stretch,
                &mut boosted,
                4,
                0..8,
            );
            let mut min_v = 255u8;
            let mut max_v = 0u8;
            for &w in &boosted {
                for b in w.to_le_bytes() {
                    min_v = min_v.min(b);
                    max_v = max_v.max(b);
                }
            }
            assert!(
                min_v <= 20 && max_v >= 235,
                "stretched range [{min_v}..{max_v}]"
            );
        }

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0u32; 8 * 4];
        let sentinel = [0xDEAD_BEEFu32; 4];
        let mut dst = sentinel;
        r8_apply_lut_u32_band(&src_ok, 1, 0, 2, &lut, &mut dst, 1, 0..2);
        r8_apply_lut_u32_band(&src_ok, 1, 4, 0, &lut, &mut dst, 1, 0..0);
        r8_apply_lut_u32_band(&src_ok, 1, 4, 2, &lut, &mut dst, 1, 0..3);
        r8_apply_lut_u32_band(&src_ok[..1], 1, 4, 2, &lut, &mut dst, 1, 0..2);
        r8_apply_lut_u32_band(&src_ok, 1, 8, 2, &lut, &mut dst, 2, 0..2);
        r8_apply_lut_in_place_band(&mut dst, 1, 0, 2, &lut, 0..2);
        r8_apply_lut_in_place_band(&mut dst, 1, 4, 2, &lut, 0..3);
        r8_apply_lut_in_place_band(&mut dst[..1], 1, 4, 2, &lut, 0..2);
        uyvy_luma_lut_to_r8_quarter_band(&src_ok, 8, 12, 4, &lut, &mut dst, 1, 0..1);
        uyvy_luma_lut_to_r8_quarter_band(&src_ok, 8, 16, 3, &lut, &mut dst, 1, 0..1);
        uyvy_luma_lut_to_r8_quarter_band(&src_ok, 8, 16, 4, &lut, &mut dst, 1, 0..2);
        uyvy_luma_lut_to_r8_quarter_band(&src_ok[..16], 8, 16, 4, &lut, &mut dst, 1, 0..1);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_downsample_2x2_and_upsample_2x2_nearest_match_oracles_and_splits() {
        let mut seed = 0x1618_0339u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1. r8_downsample_2x2_band: scalar oracle across sizes (even & odd src_h), extremes,
        //    rounding boundaries, padded strides, tight dst, and 3-way uneven splits.
        for &(src_w, src_h, s_pad, d_pad) in &[
            (8usize, 2usize, 0usize, 0usize),
            (8, 3, 1, 1),
            (16, 6, 2, 1),
            (24, 11, 1, 3),
            (32, 14, 3, 2),
        ] {
            let dst_w = src_w / 2;
            let dst_h = src_h / 2;
            let src_rw = src_w / 4;
            let dst_rw = src_w / 8;
            let s_stride = src_rw + s_pad;
            let d_stride = dst_rw + d_pad;

            let mut src_bytes = vec![0u8; src_h * src_w];
            let mut src = vec![0xDEAD_BEEFu32; src_h * s_stride];
            for y in 0..src_h {
                for wx in 0..src_rw {
                    let mut b = [0u8; 4];
                    for (lane, slot) in b.iter_mut().enumerate() {
                        let x = wx * 4 + lane;
                        let v = match (x + y * 3) % 9 {
                            0 => 0,
                            1 => 255,
                            2 => 1,
                            3 => 254,
                            _ => (next_u32() & 0xFF) as u8,
                        };
                        *slot = v;
                        src_bytes[y * src_w + x] = v;
                    }
                    src[y * s_stride + wx] = u32::from_le_bytes(b);
                }
            }

            let mut want = vec![0xA5A5_5A5Au32; dst_h * d_stride];
            for dy in 0..dst_h {
                for wx in 0..dst_rw {
                    let mut out = [0u8; 4];
                    for (lane, slot) in out.iter_mut().enumerate() {
                        let dx = wx * 4 + lane;
                        let sx = dx * 2;
                        let sy = dy * 2;
                        let a = src_bytes[sy * src_w + sx] as u16;
                        let b = src_bytes[sy * src_w + sx + 1] as u16;
                        let c = src_bytes[(sy + 1) * src_w + sx] as u16;
                        let d = src_bytes[(sy + 1) * src_w + sx + 1] as u16;
                        *slot = ((a + b + c + d + 2) >> 2) as u8;
                    }
                    want[dy * d_stride + wx] = u32::from_le_bytes(out);
                }
            }
            let _ = dst_w;

            let mut got = vec![0xA5A5_5A5Au32; dst_h * d_stride];
            r8_downsample_2x2_band(&src, s_stride, src_w, src_h, &mut got, d_stride, 0..dst_h);
            assert_eq!(got, want, "down2x2 {src_w}x{src_h}");

            let tight_len = (dst_h - 1) * d_stride + dst_rw;
            let mut tight = vec![0xA5A5_5A5Au32; tight_len];
            r8_downsample_2x2_band(&src, s_stride, src_w, src_h, &mut tight, d_stride, 0..dst_h);
            assert_eq!(tight, want[..tight_len], "down2x2 tight {src_w}x{src_h}");

            if dst_h >= 3 {
                let s1 = 1usize;
                let s2 = ((dst_h * 2) / 3).max(s1 + 1).min(dst_h);
                let mut sp = vec![0xA5A5_5A5Au32; dst_h * d_stride];
                let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_downsample_2x2_band(&src, s_stride, src_w, src_h, b0, d_stride, 0..s1);
                r8_downsample_2x2_band(&src, s_stride, src_w, src_h, b1, d_stride, s1..s2);
                if s2 < dst_h {
                    r8_downsample_2x2_band(&src, s_stride, src_w, src_h, b2, d_stride, s2..dst_h);
                }
                assert_eq!(sp, want, "down2x2 3-way split {src_w}x{src_h}");
            }
        }

        // 2. r8_upsample_2x2_nearest_band: scalar oracle across sizes, padded strides, tight dst,
        //    3-way uneven splits, and exact upsample->downsample identity roundtrip!
        for &(src_w, src_h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 3, 2, 1),
            (8, 5, 1, 2),
            (12, 7, 3, 1),
            (20, 9, 2, 3),
        ] {
            let src_rw = src_w / 4;
            let dst_w = src_w * 2;
            let dst_h = src_h * 2;
            let dst_rw = src_w / 2;
            let s_stride = src_rw + s_pad;
            let d_stride = dst_rw + d_pad;

            let mut src = vec![0xCAFE_BABEu32; src_h * s_stride];
            let mut src_bytes = vec![0u8; src_h * src_w];
            for y in 0..src_h {
                for wx in 0..src_rw {
                    let w = next_u32();
                    src[y * s_stride + wx] = w;
                    let b = w.to_le_bytes();
                    for lane in 0..4 {
                        src_bytes[y * src_w + wx * 4 + lane] = b[lane];
                    }
                }
            }

            let mut want = vec![0x55AA_AA55u32; dst_h * d_stride];
            for dy in 0..dst_h {
                for wx in 0..dst_rw {
                    let mut out = [0u8; 4];
                    for (lane, slot) in out.iter_mut().enumerate() {
                        let dx = wx * 4 + lane;
                        *slot = src_bytes[(dy / 2) * src_w + (dx / 2)];
                    }
                    want[dy * d_stride + wx] = u32::from_le_bytes(out);
                }
            }

            let mut got = vec![0x55AA_AA55u32; dst_h * d_stride];
            r8_upsample_2x2_nearest_band(
                &src,
                s_stride,
                src_w,
                src_h,
                &mut got,
                d_stride,
                0..src_h,
            );
            assert_eq!(got, want, "up2x2 {src_w}x{src_h}");

            let tight_len = (dst_h - 1) * d_stride + dst_rw;
            let mut tight = vec![0x55AA_AA55u32; tight_len];
            r8_upsample_2x2_nearest_band(
                &src,
                s_stride,
                src_w,
                src_h,
                &mut tight,
                d_stride,
                0..src_h,
            );
            assert_eq!(tight, want[..tight_len], "up2x2 tight {src_w}x{src_h}");

            if src_h >= 3 {
                let s1 = 1usize;
                let s2 = ((src_h * 2) / 3).max(s1 + 1).min(src_h);
                let mut sp = vec![0x55AA_AA55u32; dst_h * d_stride];
                let (b0, rest) = sp.split_at_mut(s1 * 2 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * 2 * d_stride);
                r8_upsample_2x2_nearest_band(&src, s_stride, src_w, src_h, b0, d_stride, 0..s1);
                r8_upsample_2x2_nearest_band(&src, s_stride, src_w, src_h, b1, d_stride, s1..s2);
                if s2 < src_h {
                    r8_upsample_2x2_nearest_band(
                        &src,
                        s_stride,
                        src_w,
                        src_h,
                        b2,
                        d_stride,
                        s2..src_h,
                    );
                }
                assert_eq!(sp, want, "up2x2 3-way split {src_w}x{src_h}");
            }

            // Roundtrip: upsample 2x2 -> downsample 2x2 recovers original image bit-for-bit!
            let mut rt = vec![0xCAFE_BABEu32; src_h * s_stride];
            r8_downsample_2x2_band(&got, d_stride, dst_w, dst_h, &mut rt, s_stride, 0..src_h);
            assert_eq!(rt, src, "up2x2 -> down2x2 exact roundtrip {src_w}x{src_h}");
        }

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0xFFFF_FFFFu32; 8];
        let sentinel = [0x3333_CCCCu32; 8];
        let mut dst = sentinel;
        r8_downsample_2x2_band(&src_ok, 2, 4, 2, &mut dst, 1, 0..1);
        r8_downsample_2x2_band(&src_ok, 2, 12, 2, &mut dst, 2, 0..1);
        r8_downsample_2x2_band(&src_ok, 2, 8, 1, &mut dst, 1, 0..1);
        r8_downsample_2x2_band(&src_ok, 2, 8, 2, &mut dst, 1, 0..2);
        r8_downsample_2x2_band(&src_ok[..3], 2, 8, 2, &mut dst, 1, 0..1);
        r8_upsample_2x2_nearest_band(&src_ok, 1, 0, 2, &mut dst, 2, 0..2);
        r8_upsample_2x2_nearest_band(&src_ok, 2, 6, 2, &mut dst, 3, 0..2);
        r8_upsample_2x2_nearest_band(&src_ok, 1, 4, 0, &mut dst, 2, 0..0);
        r8_upsample_2x2_nearest_band(&src_ok, 1, 4, 2, &mut dst, 2, 0..3);
        r8_upsample_2x2_nearest_band(&src_ok, 1, 4, 2, &mut dst, 1, 0..2);
        r8_upsample_2x2_nearest_band(&src_ok, 1, 4, 2, &mut dst[..3], 2, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_gaussian_3x3_u32_and_laplacian_3x3_abs_match_oracles_and_splits() {
        let mut seed = 0x2718_2818u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1. Both kernels across widths (including single-word w=4, h=1), extremes, padded
        //    strides, tight dst, and 3-way uneven lock-free splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 2),
            (4, 5, 2, 1),
            (8, 1, 1, 1),
            (8, 6, 2, 3),
            (12, 7, 1, 1),
            (20, 9, 3, 2),
            (32, 11, 2, 2),
        ] {
            let rw = w / 4;
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src_bytes = vec![0u8; h * w];
            let mut src = vec![0xDEAD_BEEFu32; h * s_stride];
            for y in 0..h {
                for wx in 0..rw {
                    let mut b = [0u8; 4];
                    for (lane, slot) in b.iter_mut().enumerate() {
                        let x = wx * 4 + lane;
                        let v = match (x * 7 + y * 13) % 10 {
                            0 => 0,
                            1 => 255,
                            2 => 1,
                            3 => 254,
                            _ => (next_u32() & 0xFF) as u8,
                        };
                        *slot = v;
                        src_bytes[y * w + x] = v;
                    }
                    src[y * s_stride + wx] = u32::from_le_bytes(b);
                }
            }

            let px = |x: isize, y: isize| -> i32 {
                let cx = x.clamp(0, (w - 1) as isize) as usize;
                let cy = y.clamp(0, (h - 1) as isize) as usize;
                src_bytes[cy * w + cx] as i32
            };

            let mut want_g = vec![0x55AA_55AAu32; h * d_stride];
            let mut want_l = vec![0x55AA_55AAu32; h * d_stride];
            for y in 0..h {
                let yi = y as isize;
                for wx in 0..rw {
                    let mut og = [0u8; 4];
                    let mut ol = [0u8; 4];
                    for lane in 0..4 {
                        let xi = (wx * 4 + lane) as isize;
                        let gsum = px(xi - 1, yi - 1)
                            + 2 * px(xi, yi - 1)
                            + px(xi + 1, yi - 1)
                            + 2 * px(xi - 1, yi)
                            + 4 * px(xi, yi)
                            + 2 * px(xi + 1, yi)
                            + px(xi - 1, yi + 1)
                            + 2 * px(xi, yi + 1)
                            + px(xi + 1, yi + 1);
                        og[lane] = ((gsum + 8) >> 4) as u8;

                        let c = px(xi, yi);
                        let lap = 4 * c
                            - (px(xi, yi - 1) + px(xi, yi + 1) + px(xi - 1, yi) + px(xi + 1, yi));
                        ol[lane] = lap.unsigned_abs().min(255) as u8;
                    }
                    want_g[y * d_stride + wx] = u32::from_le_bytes(og);
                    want_l[y * d_stride + wx] = u32::from_le_bytes(ol);
                }
            }

            // Gaussian single pass + tight + 3-way split
            let mut got_g = vec![0x55AA_55AAu32; h * d_stride];
            r8_gaussian_3x3_u32_band(&src, s_stride, w, h, &mut got_g, d_stride, 0..h);
            assert_eq!(got_g, want_g, "gauss3x3 {w}x{h}");

            let tight_len = (h - 1) * d_stride + rw;
            let mut tight_g = vec![0x55AA_55AAu32; tight_len];
            r8_gaussian_3x3_u32_band(&src, s_stride, w, h, &mut tight_g, d_stride, 0..h);
            assert_eq!(tight_g, want_g[..tight_len], "gauss3x3 tight {w}x{h}");

            // Laplacian single pass + tight + 3-way split
            let mut got_l = vec![0x55AA_55AAu32; h * d_stride];
            r8_laplacian_3x3_abs_band(&src, s_stride, w, h, &mut got_l, d_stride, 0..h);
            assert_eq!(got_l, want_l, "laplacian3x3 {w}x{h}");

            let mut tight_l = vec![0x55AA_55AAu32; tight_len];
            r8_laplacian_3x3_abs_band(&src, s_stride, w, h, &mut tight_l, d_stride, 0..h);
            assert_eq!(tight_l, want_l[..tight_len], "laplacian3x3 tight {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);

                let mut sp_g = vec![0x55AA_55AAu32; h * d_stride];
                let (g0, rest) = sp_g.split_at_mut(s1 * d_stride);
                let (g1, g2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_gaussian_3x3_u32_band(&src, s_stride, w, h, g0, d_stride, 0..s1);
                r8_gaussian_3x3_u32_band(&src, s_stride, w, h, g1, d_stride, s1..s2);
                if s2 < h {
                    r8_gaussian_3x3_u32_band(&src, s_stride, w, h, g2, d_stride, s2..h);
                }
                assert_eq!(sp_g, want_g, "gauss3x3 3-way split {w}x{h}");

                let mut sp_l = vec![0x55AA_55AAu32; h * d_stride];
                let (l0, rest) = sp_l.split_at_mut(s1 * d_stride);
                let (l1, l2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_laplacian_3x3_abs_band(&src, s_stride, w, h, l0, d_stride, 0..s1);
                r8_laplacian_3x3_abs_band(&src, s_stride, w, h, l1, d_stride, s1..s2);
                if s2 < h {
                    r8_laplacian_3x3_abs_band(&src, s_stride, w, h, l2, d_stride, s2..h);
                }
                assert_eq!(sp_l, want_l, "laplacian3x3 3-way split {w}x{h}");
            }
        }

        // 2. Analytic invariants:
        //    - Uniform plane: Gaussian preserves constant bit-for-bit; Laplacian is strictly 0.
        //    - Isolated 255 impulse on 0 background: Gaussian peaks at (4*255+8)>>4 = 64;
        //      Laplacian saturates at 255 on center & hits 255 on 4 orthogonal neighbors.
        let flat = [0x9393_9393u32; 4 * 4];
        let mut flat_g = [0u32; 4 * 4];
        let mut flat_l = [0xFFFF_FFFFu32; 4 * 4];
        r8_gaussian_3x3_u32_band(&flat, 4, 16, 4, &mut flat_g, 4, 0..4);
        r8_laplacian_3x3_abs_band(&flat, 4, 16, 4, &mut flat_l, 4, 0..4);
        assert_eq!(flat_g, flat);
        assert!(flat_l.iter().all(|&w| w == 0));

        let mut impulse = [0u32; 5 * 2]; // 8x5
        impulse[2 * 2] = 0x00FF_0000; // pixel (2, 2) = 255
        let mut imp_g = [0u32; 5 * 2];
        let mut imp_l = [0u32; 5 * 2];
        r8_gaussian_3x3_u32_band(&impulse, 2, 8, 5, &mut imp_g, 2, 0..5);
        r8_laplacian_3x3_abs_band(&impulse, 2, 8, 5, &mut imp_l, 2, 0..5);
        assert_eq!(imp_g[2 * 2].to_le_bytes()[2], 64);
        assert_eq!(imp_l[2 * 2].to_le_bytes(), [0, 255, 255, 255]);
        assert_eq!(imp_l[2].to_le_bytes()[2], 255);
        assert_eq!(imp_l[3 * 2].to_le_bytes()[2], 255);

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0u32; 8];
        let sentinel = [0x7777_8888u32; 4];
        let mut dst = sentinel;
        r8_gaussian_3x3_u32_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_gaussian_3x3_u32_band(&src_ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_gaussian_3x3_u32_band(&src_ok, 1, 4, 2, &mut dst, 1, 0..3);
        r8_gaussian_3x3_u32_band(&src_ok[..1], 1, 4, 2, &mut dst, 1, 0..2);
        r8_laplacian_3x3_abs_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_laplacian_3x3_abs_band(&src_ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_laplacian_3x3_abs_band(&src_ok, 1, 4, 2, &mut dst, 1, 0..3);
        r8_laplacian_3x3_abs_band(&src_ok[..1], 1, 4, 2, &mut dst, 1, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_unsharp_mask_3x3_u32_and_box_blur_3x3_u32_match_oracles_and_splits() {
        // 0. Exhaustive exactness proof for div9_round_u32 across all 0..=2295.
        for sum in 0u32..=2295 {
            assert_eq!(
                div9_round_u32(sum),
                (sum + 4) / 9,
                "div9_round_u32 exactness failed at sum={sum}"
            );
        }

        let mut seed = 0x5772_1566u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1. Both kernels across widths (including single-word w=4, h=1), extremes, multiple
        //    amount_q4 values (0, 8, 16, 32, 255), padded strides, tight dst, and 3-way splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 2),
            (4, 5, 2, 1),
            (8, 1, 1, 1),
            (8, 6, 2, 3),
            (12, 7, 1, 1),
            (20, 9, 3, 2),
            (32, 11, 2, 2),
        ] {
            let rw = w / 4;
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src_bytes = vec![0u8; h * w];
            let mut src = vec![0xDEAD_BEEFu32; h * s_stride];
            for y in 0..h {
                for wx in 0..rw {
                    let mut b = [0u8; 4];
                    for (lane, slot) in b.iter_mut().enumerate() {
                        let x = wx * 4 + lane;
                        let v = match (x * 11 + y * 5) % 10 {
                            0 => 0,
                            1 => 255,
                            2 => 1,
                            3 => 254,
                            _ => (next_u32() & 0xFF) as u8,
                        };
                        *slot = v;
                        src_bytes[y * w + x] = v;
                    }
                    src[y * s_stride + wx] = u32::from_le_bytes(b);
                }
            }

            let px = |x: isize, y: isize| -> i32 {
                let cx = x.clamp(0, (w - 1) as isize) as usize;
                let cy = y.clamp(0, (h - 1) as isize) as usize;
                src_bytes[cy * w + cx] as i32
            };

            // Box blur 3x3 oracle
            let mut want_box = vec![0x55AA_55AAu32; h * d_stride];
            let mut gauss_ref = vec![0u8; h * w];
            for y in 0..h {
                let yi = y as isize;
                for wx in 0..rw {
                    let mut ob = [0u8; 4];
                    for lane in 0..4 {
                        let xi = (wx * 4 + lane) as isize;
                        let mut bsum = 0i32;
                        for dy in -1..=1 {
                            for dx in -1..=1 {
                                bsum += px(xi + dx, yi + dy);
                            }
                        }
                        ob[lane] = ((bsum + 4) / 9) as u8;

                        let gsum = px(xi - 1, yi - 1)
                            + 2 * px(xi, yi - 1)
                            + px(xi + 1, yi - 1)
                            + 2 * px(xi - 1, yi)
                            + 4 * px(xi, yi)
                            + 2 * px(xi + 1, yi)
                            + px(xi - 1, yi + 1)
                            + 2 * px(xi, yi + 1)
                            + px(xi + 1, yi + 1);
                        gauss_ref[y * w + wx * 4 + lane] = ((gsum + 8) >> 4) as u8;
                    }
                    want_box[y * d_stride + wx] = u32::from_le_bytes(ob);
                }
            }

            let tight_len = (h - 1) * d_stride + rw;

            let mut got_box = vec![0x55AA_55AAu32; h * d_stride];
            r8_box_blur_3x3_u32_band(&src, s_stride, w, h, &mut got_box, d_stride, 0..h);
            assert_eq!(got_box, want_box, "box3x3 {w}x{h}");

            let mut tight_box = vec![0x55AA_55AAu32; tight_len];
            r8_box_blur_3x3_u32_band(&src, s_stride, w, h, &mut tight_box, d_stride, 0..h);
            assert_eq!(tight_box, want_box[..tight_len], "box3x3 tight {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp_box = vec![0x55AA_55AAu32; h * d_stride];
                let (b0, rest) = sp_box.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_box_blur_3x3_u32_band(&src, s_stride, w, h, b0, d_stride, 0..s1);
                r8_box_blur_3x3_u32_band(&src, s_stride, w, h, b1, d_stride, s1..s2);
                if s2 < h {
                    r8_box_blur_3x3_u32_band(&src, s_stride, w, h, b2, d_stride, s2..h);
                }
                assert_eq!(sp_box, want_box, "box3x3 3-way split {w}x{h}");
            }

            // Unsharp mask 3x3 oracle across multiple amount_q4 settings
            for &amt in &[0u8, 8, 16, 32, 255] {
                let mut want_u = vec![0x55AA_55AAu32; h * d_stride];
                for y in 0..h {
                    for wx in 0..rw {
                        let mut ou = [0u8; 4];
                        for (lane, slot) in ou.iter_mut().enumerate() {
                            let idx = y * w + wx * 4 + lane;
                            let c = src_bytes[idx] as i32;
                            let g = gauss_ref[idx] as i32;
                            *slot = (c + (((c - g) * (amt as i32)) >> 4)).clamp(0, 255) as u8;
                        }
                        want_u[y * d_stride + wx] = u32::from_le_bytes(ou);
                    }
                }

                let mut got_u = vec![0x55AA_55AAu32; h * d_stride];
                r8_unsharp_mask_3x3_u32_band(&src, s_stride, w, h, amt, &mut got_u, d_stride, 0..h);
                assert_eq!(got_u, want_u, "unsharp3x3 {w}x{h} amt={amt}");

                if amt == 0 {
                    // Identity: active words match src bit-for-bit.
                    for y in 0..h {
                        assert_eq!(
                            &got_u[y * d_stride..y * d_stride + rw],
                            &src[y * s_stride..y * s_stride + rw]
                        );
                    }
                }

                let mut tight_u = vec![0x55AA_55AAu32; tight_len];
                r8_unsharp_mask_3x3_u32_band(
                    &src,
                    s_stride,
                    w,
                    h,
                    amt,
                    &mut tight_u,
                    d_stride,
                    0..h,
                );
                assert_eq!(
                    tight_u,
                    want_u[..tight_len],
                    "unsharp3x3 tight {w}x{h} amt={amt}"
                );

                if h >= 3 && (amt == 16 || amt == 255) {
                    let s1 = 1usize;
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut sp_u = vec![0x55AA_55AAu32; h * d_stride];
                    let (u0, rest) = sp_u.split_at_mut(s1 * d_stride);
                    let (u1, u2) = rest.split_at_mut((s2 - s1) * d_stride);
                    r8_unsharp_mask_3x3_u32_band(&src, s_stride, w, h, amt, u0, d_stride, 0..s1);
                    r8_unsharp_mask_3x3_u32_band(&src, s_stride, w, h, amt, u1, d_stride, s1..s2);
                    if s2 < h {
                        r8_unsharp_mask_3x3_u32_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            amt,
                            u2,
                            d_stride,
                            s2..h,
                        );
                    }
                    assert_eq!(sp_u, want_u, "unsharp3x3 3-way split {w}x{h} amt={amt}");
                }
            }
        }

        // 2. Uniform plane invariant: both kernels preserve constant bit-for-bit.
        let flat = [0xC7C7_C7C7u32; 4 * 4];
        let mut flat_u = [0u32; 4 * 4];
        let mut flat_b = [0u32; 4 * 4];
        r8_unsharp_mask_3x3_u32_band(&flat, 4, 16, 4, 32, &mut flat_u, 4, 0..4);
        r8_box_blur_3x3_u32_band(&flat, 4, 16, 4, &mut flat_b, 4, 0..4);
        assert_eq!(flat_u, flat);
        assert_eq!(flat_b, flat);

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0u32; 8];
        let sentinel = [0x9999_6666u32; 4];
        let mut dst = sentinel;
        r8_unsharp_mask_3x3_u32_band(&src_ok, 1, 0, 2, 16, &mut dst, 1, 0..2);
        r8_unsharp_mask_3x3_u32_band(&src_ok, 2, 6, 2, 16, &mut dst, 2, 0..2);
        r8_unsharp_mask_3x3_u32_band(&src_ok, 1, 4, 2, 16, &mut dst, 1, 0..3);
        r8_unsharp_mask_3x3_u32_band(&src_ok[..1], 1, 4, 2, 16, &mut dst, 1, 0..2);
        r8_box_blur_3x3_u32_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_box_blur_3x3_u32_band(&src_ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_box_blur_3x3_u32_band(&src_ok, 1, 4, 2, &mut dst, 1, 0..3);
        r8_box_blur_3x3_u32_band(&src_ok[..1], 1, 4, 2, &mut dst, 1, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_median_3x3_u32_and_abs_diff_u32_match_oracles_and_splits() {
        // 0. Exhaustive 0-1 principle proof over all 2^9 = 512 binary 3x3 neighborhoods.
        for mask in 0u32..512 {
            let mut vals = [0u8; 9];
            for (i, slot) in vals.iter_mut().enumerate() {
                *slot = ((mask >> i) & 1) as u8 * 255;
            }
            let c0 = u8x4_sort3(vals[0] as u32, vals[1] as u32, vals[2] as u32);
            let t = (vals[3] as u32) | ((vals[6] as u32) << 8);
            let m = (vals[4] as u32) | ((vals[7] as u32) << 8);
            let b = (vals[5] as u32) | ((vals[8] as u32) << 8);
            let cur = u8x4_sort3(t, m, b);
            let got = (pack_median_word(c0, cur, (0, 0, 0)) & 0xFF) as u8;
            vals.sort_unstable();
            assert_eq!(got, vals[4], "0-1 principle failed at mask={mask:#x}");
        }

        let mut seed = 0x9E37_79B9u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1. r8_median_3x3_u32_band: sort9 oracle across sizes (including w=4, h=1), extremes,
        //    padded strides, tight dst, and 3-way uneven lock-free splits.
        for &(w, h, s_pad, d_pad) in &[
            (4usize, 1usize, 0usize, 0usize),
            (4, 2, 1, 2),
            (4, 5, 2, 1),
            (8, 1, 1, 1),
            (8, 6, 2, 3),
            (12, 7, 1, 1),
            (20, 9, 3, 2),
            (32, 11, 2, 2),
        ] {
            let rw = w / 4;
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut src_bytes = vec![0u8; h * w];
            let mut src = vec![0xDEAD_BEEFu32; h * s_stride];
            for y in 0..h {
                for wx in 0..rw {
                    let mut b = [0u8; 4];
                    for (lane, slot) in b.iter_mut().enumerate() {
                        let x = wx * 4 + lane;
                        let v = match (x * 7 + y * 11) % 10 {
                            0 => 0,
                            1 => 255,
                            2 => 127,
                            3 => 128,
                            _ => (next_u32() & 0xFF) as u8,
                        };
                        *slot = v;
                        src_bytes[y * w + x] = v;
                    }
                    src[y * s_stride + wx] = u32::from_le_bytes(b);
                }
            }

            let px = |x: isize, y: isize| -> u8 {
                let cx = x.clamp(0, (w - 1) as isize) as usize;
                let cy = y.clamp(0, (h - 1) as isize) as usize;
                src_bytes[cy * w + cx]
            };

            let mut want = vec![0x55AA_55AAu32; h * d_stride];
            for y in 0..h {
                let yi = y as isize;
                for wx in 0..rw {
                    let mut out = [0u8; 4];
                    for (lane, slot) in out.iter_mut().enumerate() {
                        let xi = (wx * 4 + lane) as isize;
                        let mut win = [
                            px(xi - 1, yi - 1),
                            px(xi, yi - 1),
                            px(xi + 1, yi - 1),
                            px(xi - 1, yi),
                            px(xi, yi),
                            px(xi + 1, yi),
                            px(xi - 1, yi + 1),
                            px(xi, yi + 1),
                            px(xi + 1, yi + 1),
                        ];
                        win.sort_unstable();
                        *slot = win[4];
                    }
                    want[y * d_stride + wx] = u32::from_le_bytes(out);
                }
            }

            let mut got = vec![0x55AA_55AAu32; h * d_stride];
            r8_median_3x3_u32_band(&src, s_stride, w, h, &mut got, d_stride, 0..h);
            assert_eq!(got, want, "median3x3 {w}x{h}");

            let tight_len = (h - 1) * d_stride + rw;
            let mut tight = vec![0x55AA_55AAu32; tight_len];
            r8_median_3x3_u32_band(&src, s_stride, w, h, &mut tight, d_stride, 0..h);
            assert_eq!(tight, want[..tight_len], "median3x3 tight {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp = vec![0x55AA_55AAu32; h * d_stride];
                let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_median_3x3_u32_band(&src, s_stride, w, h, b0, d_stride, 0..s1);
                r8_median_3x3_u32_band(&src, s_stride, w, h, b1, d_stride, s1..s2);
                if s2 < h {
                    r8_median_3x3_u32_band(&src, s_stride, w, h, b2, d_stride, s2..h);
                }
                assert_eq!(sp, want, "median3x3 3-way split {w}x{h}");
            }
        }

        // 1b. Salt-and-pepper hot-pixel rejection + sharp step-edge preservation.
        {
            let mut noisy = [0x8080_8080u32; 5 * 2]; // 8x5 flat 128
            noisy[2 * 2] = 0x80FF_8080; // hot pixel at (2, 2) = 255
            noisy[3 * 2 + 1] = 0x8080_0080; // dead pixel at (5, 3) = 0
            let mut clean = [0u32; 5 * 2];
            r8_median_3x3_u32_band(&noisy, 2, 8, 5, &mut clean, 2, 0..5);
            assert!(clean.iter().all(|&w| w == 0x8080_8080));

            let mut step = [0u32; 4 * 2]; // 8x4 sharp vertical edge at x=4
            for y in 0..4 {
                step[y * 2] = 0x1010_1010;
                step[y * 2 + 1] = 0xF0F0_F0F0;
            }
            let mut step_out = [0u32; 4 * 2];
            r8_median_3x3_u32_band(&step, 2, 8, 4, &mut step_out, 2, 0..4);
            assert_eq!(step_out, step);
        }

        // 2. r8_abs_diff_u32_band: all width_px % 4 remainders, dirty-tail preservation,
        //    symmetry |a - b| == |b - a|, self-diff == 0, tight dst, and 3-way uneven splits.
        for &(w, h, s_pad, d_pad) in &[
            (1usize, 1usize, 0usize, 0usize),
            (2, 3, 1, 2),
            (3, 5, 2, 1),
            (4, 4, 0, 0),
            (5, 7, 1, 2),
            (7, 9, 2, 1),
            (12, 8, 3, 2),
            (19, 11, 1, 3),
            (32, 10, 2, 2),
        ] {
            let rw = w.div_ceil(4);
            let s_stride = rw + s_pad;
            let d_stride = rw + d_pad;
            let mut a = vec![0xCAFE_BABEu32; h * s_stride];
            let mut b = vec![0x1357_9BDFu32; h * s_stride];
            let mut dst_init = vec![0xAA55_33CCu32; h * d_stride];
            for y in 0..h {
                for wx in 0..rw {
                    a[y * s_stride + wx] = next_u32();
                    b[y * s_stride + wx] = next_u32();
                    dst_init[y * d_stride + wx] = next_u32();
                }
            }

            let mut want = dst_init.clone();
            for y in 0..h {
                for wx in 0..rw {
                    let ab = a[y * s_stride + wx].to_le_bytes();
                    let bb = b[y * s_stride + wx].to_le_bytes();
                    let mut db = want[y * d_stride + wx].to_le_bytes();
                    for lane in 0..4 {
                        if wx * 4 + lane < w {
                            db[lane] = ab[lane].abs_diff(bb[lane]);
                        }
                    }
                    want[y * d_stride + wx] = u32::from_le_bytes(db);
                }
            }

            let mut got_ab = dst_init.clone();
            r8_abs_diff_u32_band(&a, &b, s_stride, w, h, &mut got_ab, d_stride, 0..h);
            assert_eq!(got_ab, want, "abs_diff a-b {w}x{h}");

            // Symmetry |b - a| == |a - b|
            let mut got_ba = dst_init.clone();
            r8_abs_diff_u32_band(&b, &a, s_stride, w, h, &mut got_ba, d_stride, 0..h);
            assert_eq!(got_ba, want, "abs_diff symmetry {w}x{h}");

            // Tight dst
            let tight_len = (h - 1) * d_stride + rw;
            let mut tight = dst_init[..tight_len].to_vec();
            r8_abs_diff_u32_band(&a, &b, s_stride, w, h, &mut tight, d_stride, 0..h);
            assert_eq!(tight, want[..tight_len], "abs_diff tight {w}x{h}");

            // 3-way uneven split
            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut sp = dst_init.clone();
                let (d0, rest) = sp.split_at_mut(s1 * d_stride);
                let (d1, d2) = rest.split_at_mut((s2 - s1) * d_stride);
                r8_abs_diff_u32_band(&a, &b, s_stride, w, h, d0, d_stride, 0..s1);
                r8_abs_diff_u32_band(&a, &b, s_stride, w, h, d1, d_stride, s1..s2);
                if s2 < h {
                    r8_abs_diff_u32_band(&a, &b, s_stride, w, h, d2, d_stride, s2..h);
                }
                assert_eq!(sp, want, "abs_diff 3-way split {w}x{h}");
            }
        }

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0x1234_5678u32; 8];
        let sentinel = [0xBEEF_CAFEu32; 4];
        let mut dst = sentinel;
        r8_median_3x3_u32_band(&src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_median_3x3_u32_band(&src_ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_median_3x3_u32_band(&src_ok, 1, 4, 2, &mut dst, 1, 0..3);
        r8_median_3x3_u32_band(&src_ok[..1], 1, 4, 2, &mut dst, 1, 0..2);
        r8_abs_diff_u32_band(&src_ok, &src_ok, 1, 0, 2, &mut dst, 1, 0..2);
        r8_abs_diff_u32_band(&src_ok, &src_ok, 1, 4, 0, &mut dst, 1, 0..0);
        r8_abs_diff_u32_band(&src_ok, &src_ok, 1, 4, 2, &mut dst, 1, 0..3);
        r8_abs_diff_u32_band(&src_ok[..1], &src_ok, 1, 4, 2, &mut dst, 1, 0..2);
        r8_abs_diff_u32_band(&src_ok, &src_ok[..1], 1, 4, 2, &mut dst, 1, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_threshold_to_bitplane_and_blend_ema_match_oracles_convergence_and_splits() {
        let mut seed = 0x4242_1337u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1. r8_threshold_to_bitplane_band: arbitrary widths (dirty src tails + zero dst tail
        //    garbage), invert=false/true, thresh edge values, padded strides, tight dst, 3-way splits.
        for &(w, h, s_pad, d_pad) in &[
            (1usize, 1usize, 0usize, 0usize),
            (3, 4, 1, 1),
            (4, 3, 2, 0),
            (17, 7, 1, 2),
            (31, 6, 0, 1),
            (32, 5, 2, 1),
            (33, 8, 1, 2),
            (63, 7, 2, 1),
            (64, 9, 1, 3),
        ] {
            let srw = w.div_ceil(4);
            let drw = w.div_ceil(32);
            let s_stride = srw + s_pad;
            let d_stride = drw + d_pad;
            let mut src_bytes = vec![0u8; h * w];
            let mut src = vec![0xFFFF_FFFFu32; h * s_stride];
            for y in 0..h {
                for wx in 0..srw {
                    let mut b = [0xFFu8; 4]; // dirty tail sentinel
                    for (lane, slot) in b.iter_mut().enumerate() {
                        let x = wx * 4 + lane;
                        if x < w {
                            let v = match (x * 5 + y * 9) % 10 {
                                0 => 0,
                                1 => 255,
                                2 => 64,
                                3 => 128,
                                _ => (next_u32() & 0xFF) as u8,
                            };
                            *slot = v;
                            src_bytes[y * w + x] = v;
                        }
                    }
                    src[y * s_stride + wx] = u32::from_le_bytes(b);
                }
            }

            for &thresh in &[0u8, 1, 64, 128, 255] {
                for invert in [false, true] {
                    let mut want = vec![0xDEAD_BEEFu32; h * d_stride];
                    for y in 0..h {
                        for dw in 0..drw {
                            let mut word = 0u32;
                            for bit in 0..32 {
                                let x = dw * 32 + bit;
                                if x < w {
                                    let px = src_bytes[y * w + x];
                                    let hit = if invert { px < thresh } else { px >= thresh };
                                    if hit {
                                        word |= 1u32 << bit;
                                    }
                                }
                            }
                            want[y * d_stride + dw] = word;
                        }
                    }

                    let mut got = vec![0xDEAD_BEEFu32; h * d_stride];
                    r8_threshold_to_bitplane_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        thresh,
                        invert,
                        &mut got,
                        d_stride,
                        0..h,
                    );
                    assert_eq!(got, want, "thresh_bp {w}x{h} t={thresh} inv={invert}");

                    // Confirm strictly zero tail bits past width_px
                    let rem = w & 31;
                    if rem != 0 {
                        let invalid_mask = !((1u32 << rem) - 1);
                        for y in 0..h {
                            assert_eq!(got[y * d_stride + drw - 1] & invalid_mask, 0);
                        }
                    }

                    let tight_len = (h - 1) * d_stride + drw;
                    let mut tight = vec![0xDEAD_BEEFu32; tight_len];
                    r8_threshold_to_bitplane_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        thresh,
                        invert,
                        &mut tight,
                        d_stride,
                        0..h,
                    );
                    assert_eq!(
                        tight,
                        want[..tight_len],
                        "thresh_bp tight {w}x{h} t={thresh} inv={invert}"
                    );

                    if h >= 3 && (thresh == 64 || thresh == 128) {
                        let s1 = 1usize;
                        let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                        let mut sp = vec![0xDEAD_BEEFu32; h * d_stride];
                        let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                        let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                        r8_threshold_to_bitplane_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            thresh,
                            invert,
                            b0,
                            d_stride,
                            0..s1,
                        );
                        r8_threshold_to_bitplane_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            thresh,
                            invert,
                            b1,
                            d_stride,
                            s1..s2,
                        );
                        if s2 < h {
                            r8_threshold_to_bitplane_band(
                                &src,
                                s_stride,
                                w,
                                h,
                                thresh,
                                invert,
                                b2,
                                d_stride,
                                s2..h,
                            );
                        }
                        assert_eq!(
                            sp, want,
                            "thresh_bp 3-way split {w}x{h} t={thresh} inv={invert}"
                        );
                    }
                }
            }
        }

        // 2. r8_blend_ema_u32_band: scalar oracle across all width%4 remainders, all shifts
        //    (including out-of-range clamp 0->1, 7->4), dirty-tail preservation, and 3-way splits.
        let scalar_ema = |bg: u8, curr: u8, shift: u8| -> u8 {
            let s = shift.clamp(1, 4) as u16;
            let r = (1u16 << s) - 1;
            if curr >= bg {
                bg + (((curr as u16 - bg as u16) + r) >> s) as u8
            } else {
                bg - (((bg as u16 - curr as u16) + r) >> s) as u8
            }
        };

        for &(w, h, pad) in &[
            (1usize, 1usize, 0usize),
            (2, 3, 1),
            (3, 5, 2),
            (4, 4, 0),
            (5, 7, 1),
            (7, 8, 2),
            (12, 9, 1),
            (19, 10, 2),
            (32, 8, 1),
        ] {
            let rw = w.div_ceil(4);
            let stride = rw + pad;
            let mut bg_init = vec![0xCAFE_BABEu32; h * stride];
            let mut curr = vec![0x1357_9BDFu32; h * stride];
            for y in 0..h {
                for wx in 0..rw {
                    bg_init[y * stride + wx] = next_u32();
                    curr[y * stride + wx] = next_u32();
                }
            }

            for &shift in &[0u8, 1, 2, 3, 4, 7] {
                let mut want = bg_init.clone();
                for y in 0..h {
                    for wx in 0..rw {
                        let mut bb = want[y * stride + wx].to_le_bytes();
                        let cb = curr[y * stride + wx].to_le_bytes();
                        for lane in 0..4 {
                            if wx * 4 + lane < w {
                                bb[lane] = scalar_ema(bb[lane], cb[lane], shift);
                            }
                        }
                        want[y * stride + wx] = u32::from_le_bytes(bb);
                    }
                }

                let mut got = bg_init.clone();
                r8_blend_ema_u32_band(&mut got, &curr, stride, w, h, shift, 0..h);
                assert_eq!(got, want, "ema {w}x{h} shift={shift}");

                let tight_len = (h - 1) * stride + rw;
                let mut tight = bg_init[..tight_len].to_vec();
                r8_blend_ema_u32_band(&mut tight, &curr, stride, w, h, shift, 0..h);
                assert_eq!(tight, want[..tight_len], "ema tight {w}x{h} shift={shift}");

                if h >= 3 && (shift == 1 || shift == 4) {
                    let s1 = 1usize;
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut sp = bg_init.clone();
                    let (b0, rest) = sp.split_at_mut(s1 * stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * stride);
                    r8_blend_ema_u32_band(b0, &curr, stride, w, h, shift, 0..s1);
                    r8_blend_ema_u32_band(b1, &curr, stride, w, h, shift, s1..s2);
                    if s2 < h {
                        r8_blend_ema_u32_band(b2, &curr, stride, w, h, shift, s2..h);
                    }
                    assert_eq!(sp, want, "ema 3-way split {w}x{h} shift={shift}");
                }
            }
        }

        // 2b. Static convergence proof: for all shifts 1..=4, every target in 0..=255 converges
        //     strictly from both 0 and 255 without stalling 1 LSB short, and stays fixed thereafter.
        let mut target_words = [0u32; 64];
        for (i, slot) in target_words.iter_mut().enumerate() {
            let b = (i * 4) as u8;
            *slot = u32::from_le_bytes([b, b + 1, b + 2, b + 3]);
        }
        for shift in 1u8..=4 {
            let max_iters = match shift {
                1 => 8,
                2 => 17,
                3 => 31,
                _ => 53,
            };
            for init_word in [0x0000_0000u32, 0xFFFF_FFFFu32] {
                let mut bg = [init_word; 64];
                for _ in 0..max_iters {
                    r8_blend_ema_u32_band(&mut bg, &target_words, 64, 256, 1, shift, 0..1);
                }
                assert_eq!(
                    bg, target_words,
                    "ema failed to converge in {max_iters} steps for shift={shift} init={init_word:#x}"
                );
                // Fixed-point stability after convergence.
                r8_blend_ema_u32_band(&mut bg, &target_words, 64, 256, 1, shift, 0..1);
                assert_eq!(bg, target_words);
            }
        }

        // 2c. End-to-end foreground segmentation pipeline:
        //     EMA background -> abs_diff -> threshold_to_bitplane -> bitplane_bbox_band.
        {
            let (w, h) = (32usize, 12usize);
            let rw = w / 4;
            let mut bg = vec![0x4040_4040u32; h * rw];
            let mut fg_frame = bg.clone();
            // Place a 4x3 bright moving object at x=8..12, y=4..7 (word 2).
            for y in 4..7 {
                fg_frame[y * rw + 2] = 0xE0E0_E0E0;
            }
            // One slow background adaptation step keeps object strongly visible.
            r8_blend_ema_u32_band(&mut bg, &fg_frame, rw, w, h, 4, 0..h);
            let mut diff = vec![0u32; h * rw];
            r8_abs_diff_u32_band(&fg_frame, &bg, rw, w, h, &mut diff, rw, 0..h);
            let mut mask = vec![0u32; h];
            r8_threshold_to_bitplane_band(&diff, rw, w, h, 64, false, &mut mask, 1, 0..h);
            let bbox = bitplane_bbox_band(&mask, 1, w, h, 0..h);
            assert_eq!(bbox.x0, 8);
            assert_eq!(bbox.x1, 11);
            assert_eq!(bbox.y0, 4);
            assert_eq!(bbox.y1, 6);
            assert_eq!(bbox.active_pixels, 12);
        }

        // 3. Invalid inputs leave destination untouched.
        let src_ok = [0xFFFF_FFFFu32; 8];
        let sentinel = [0x1122_3344u32; 4];
        let mut dst = sentinel;
        r8_threshold_to_bitplane_band(&src_ok, 1, 0, 2, 10, false, &mut dst, 1, 0..2);
        r8_threshold_to_bitplane_band(&src_ok, 1, 4, 0, 10, false, &mut dst, 1, 0..0);
        r8_threshold_to_bitplane_band(&src_ok, 1, 4, 2, 10, false, &mut dst, 1, 0..3);
        r8_threshold_to_bitplane_band(&src_ok[..1], 1, 4, 2, 10, false, &mut dst, 1, 0..2);
        r8_threshold_to_bitplane_band(&src_ok, 1, 4, 2, 10, false, &mut dst[..1], 1, 0..2);
        r8_blend_ema_u32_band(&mut dst, &src_ok, 1, 0, 2, 2, 0..2);
        r8_blend_ema_u32_band(&mut dst, &src_ok, 1, 4, 0, 2, 0..0);
        r8_blend_ema_u32_band(&mut dst, &src_ok, 1, 4, 2, 2, 0..3);
        r8_blend_ema_u32_band(&mut dst, &src_ok[..1], 1, 4, 2, 2, 0..2);
        r8_blend_ema_u32_band(&mut dst[..1], &src_ok, 1, 4, 2, 2, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn bitplane_overlay_rgb565_and_centroid_match_oracles_dirty_tails_and_splits() {
        let mut seed = 0x517C_C1B7u32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 0. Exhaustive single-bit & all-pairs check on bitplane_word_cnt_and_pos_sum.
        assert_eq!(bitplane_word_cnt_and_pos_sum(0), (0, 0));
        assert_eq!(bitplane_word_cnt_and_pos_sum(u32::MAX), (32, 496));
        for i in 0u32..32 {
            assert_eq!(bitplane_word_cnt_and_pos_sum(1u32 << i), (1, i));
            for j in (i + 1)..32 {
                assert_eq!(
                    bitplane_word_cnt_and_pos_sum((1u32 << i) | (1u32 << j)),
                    (2, i + j)
                );
            }
        }

        // 1. bitplane_overlay_rgb565_{le,be}_band:
        //    Even widths spanning %32==0 and %32!=0 (with dirty tail bits set in final bitplane
        //    word!), all-zero words (fast-skip), all-one words (full fill), single/pair hits,
        //    padded strides, tight dst, LE & BE endianness, and 3-way uneven splits.
        for &(w, h, dst_pad, bits_pad) in &[
            (2usize, 1usize, 0usize, 0usize),
            (6, 5, 2, 1),
            (30, 7, 1, 2),
            (32, 6, 3, 1),
            (34, 8, 2, 1),
            (64, 9, 1, 2),
            (70, 7, 2, 2),
        ] {
            let dst_rw = w / 2;
            let bits_rw = w.div_ceil(32);
            let dst_stride = dst_rw + dst_pad;
            let bits_stride = bits_rw + bits_pad;

            let mut base_fb = vec![0u32; h * dst_stride];
            for slot in &mut base_fb {
                *slot = next_u32();
            }
            let mut bits = vec![0xFFFF_FFFFu32; h * bits_stride];
            for y in 0..h {
                for wx in 0..bits_rw {
                    let word = match (y * 3 + wx) % 5 {
                        0 => 0u32,
                        1 => 0xFFFF_FFFFu32,
                        2 => 0x5555_5555u32,
                        3 => 0xAAAA_AAAAu32,
                        _ => next_u32(),
                    };
                    // Deliberately inject dirty high bits past width_px on final word.
                    let rem = w & 31;
                    let with_dirty = if wx + 1 == bits_rw && rem != 0 {
                        word | !((1u32 << rem) - 1)
                    } else {
                        word
                    };
                    bits[y * bits_stride + wx] = with_dirty;
                }
            }

            let hl = 0xF81Fu16; // magenta (distinct bytes 0xF8 vs 0x1F)
            for be in [false, true] {
                let hl_wire = if be { hl.swap_bytes() } else { hl };
                let mut want = base_fb.clone();
                for y in 0..h {
                    for dx in 0..dst_rw {
                        let x0 = dx * 2;
                        let x1 = x0 + 1;
                        let b0 = (bits[y * bits_stride + x0 / 32] >> (x0 & 31)) & 1;
                        let b1 = (bits[y * bits_stride + x1 / 32] >> (x1 & 31)) & 1;
                        let mut p0 = (want[y * dst_stride + dx] & 0xFFFF) as u16;
                        let mut p1 = (want[y * dst_stride + dx] >> 16) as u16;
                        if b0 != 0 {
                            p0 = hl_wire;
                        }
                        if b1 != 0 {
                            p1 = hl_wire;
                        }
                        want[y * dst_stride + dx] = (p0 as u32) | ((p1 as u32) << 16);
                    }
                }

                let mut got = base_fb.clone();
                if be {
                    bitplane_overlay_rgb565_be_band(
                        &mut got,
                        dst_stride,
                        &bits,
                        bits_stride,
                        w,
                        h,
                        hl,
                        0..h,
                    );
                } else {
                    bitplane_overlay_rgb565_le_band(
                        &mut got,
                        dst_stride,
                        &bits,
                        bits_stride,
                        w,
                        h,
                        hl,
                        0..h,
                    );
                }
                assert_eq!(got, want, "bp_overlay {w}x{h} be={be}");

                let tight_len = (h - 1) * dst_stride + dst_rw;
                let mut tight = base_fb[..tight_len].to_vec();
                if be {
                    bitplane_overlay_rgb565_be_band(
                        &mut tight,
                        dst_stride,
                        &bits,
                        bits_stride,
                        w,
                        h,
                        hl,
                        0..h,
                    );
                } else {
                    bitplane_overlay_rgb565_le_band(
                        &mut tight,
                        dst_stride,
                        &bits,
                        bits_stride,
                        w,
                        h,
                        hl,
                        0..h,
                    );
                }
                assert_eq!(tight, want[..tight_len], "bp_overlay tight {w}x{h} be={be}");

                if h >= 3 {
                    let s1 = 1usize;
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut sp = base_fb.clone();
                    let (d0, rest) = sp.split_at_mut(s1 * dst_stride);
                    let (d1, d2) = rest.split_at_mut((s2 - s1) * dst_stride);
                    if be {
                        bitplane_overlay_rgb565_be_band(
                            d0,
                            dst_stride,
                            &bits,
                            bits_stride,
                            w,
                            h,
                            hl,
                            0..s1,
                        );
                        bitplane_overlay_rgb565_be_band(
                            d1,
                            dst_stride,
                            &bits,
                            bits_stride,
                            w,
                            h,
                            hl,
                            s1..s2,
                        );
                        if s2 < h {
                            bitplane_overlay_rgb565_be_band(
                                d2,
                                dst_stride,
                                &bits,
                                bits_stride,
                                w,
                                h,
                                hl,
                                s2..h,
                            );
                        }
                    } else {
                        bitplane_overlay_rgb565_le_band(
                            d0,
                            dst_stride,
                            &bits,
                            bits_stride,
                            w,
                            h,
                            hl,
                            0..s1,
                        );
                        bitplane_overlay_rgb565_le_band(
                            d1,
                            dst_stride,
                            &bits,
                            bits_stride,
                            w,
                            h,
                            hl,
                            s1..s2,
                        );
                        if s2 < h {
                            bitplane_overlay_rgb565_le_band(
                                d2,
                                dst_stride,
                                &bits,
                                bits_stride,
                                w,
                                h,
                                hl,
                                s2..h,
                            );
                        }
                    }
                    assert_eq!(sp, want, "bp_overlay 3-way split {w}x{h} be={be}");
                }
            }
        }

        // 2. bitplane_centroid_band + BitplaneMoments:
        //    Arbitrary widths (dirty tail bits ignored!), empty planes, full planes, subpixel Q4
        //    centroids, large-sum overflow safety (sum_x * 16 > u32::MAX), and 3-way associative
        //    merge parity.
        for &(w, h, pad) in &[
            (1usize, 1usize, 0usize),
            (5, 4, 1),
            (31, 7, 2),
            (32, 6, 0),
            (33, 8, 1),
            (63, 9, 2),
            (96, 11, 1),
        ] {
            let rw = w.div_ceil(32);
            let stride = rw + pad;
            let mut bits = vec![0xFFFF_FFFFu32; h * stride];
            for y in 0..h {
                for wx in 0..rw {
                    let word = match (y + wx * 2) % 4 {
                        0 => 0u32,
                        1 => 0xFFFF_FFFFu32,
                        _ => next_u32(),
                    };
                    let rem = w & 31;
                    bits[y * stride + wx] = if wx + 1 == rw && rem != 0 {
                        word | !((1u32 << rem) - 1)
                    } else {
                        word
                    };
                }
            }

            let mut want_area = 0u32;
            let mut want_sx = 0u32;
            let mut want_sy = 0u32;
            for y in 0..h {
                for x in 0..w {
                    if ((bits[y * stride + x / 32] >> (x & 31)) & 1) != 0 {
                        want_area += 1;
                        want_sx += x as u32;
                        want_sy += y as u32;
                    }
                }
            }
            let want = BitplaneMoments {
                area: want_area,
                sum_x: want_sx,
                sum_y: want_sy,
            };

            let got = bitplane_centroid_band(&bits, stride, w, h, 0..h);
            assert_eq!(got, want, "centroid {w}x{h}");
            let want_cx = if want_area == 0 {
                0
            } else {
                (((want_sx as u64) * 16 + (want_area as u64) / 2) / (want_area as u64)) as u32
            };
            let want_cy = if want_area == 0 {
                0
            } else {
                (((want_sy as u64) * 16 + (want_area as u64) / 2) / (want_area as u64)) as u32
            };
            assert_eq!(got.centroid_x_x16(), want_cx, "cx_x16 {w}x{h}");
            assert_eq!(got.centroid_y_x16(), want_cy, "cy_x16 {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let m0 = bitplane_centroid_band(&bits, stride, w, h, 0..s1);
                let m1 = bitplane_centroid_band(&bits, stride, w, h, s1..s2);
                let m2 = if s2 < h {
                    bitplane_centroid_band(&bits, stride, w, h, s2..h)
                } else {
                    BitplaneMoments::empty()
                };
                let mut merged = m0;
                merged.merge(m1);
                let merged = merged.merged(m2);
                assert_eq!(merged, want, "centroid 3-way merge {w}x{h}");
            }
        }

        // 2b. Empty bitplane + high-value overflow safety (sum_x * 16 > u32::MAX).
        let zeros = [0u32; 8];
        let empty_m = bitplane_centroid_band(&zeros, 2, 64, 4, 0..4);
        assert_eq!(empty_m, BitplaneMoments::empty());
        assert_eq!(empty_m.centroid_x_x16(), 0);
        assert_eq!(empty_m.centroid_y_x16(), 0);

        let big = BitplaneMoments {
            area: 1_228_800,
            sum_x: 785_817_600, // 785_817_600 * 16 = 12_573_081_600 > u32::MAX!
            sum_y: 589_209_600,
        };
        assert_eq!(big.centroid_x_x16(), 10232); // 639.5 * 16 = 10232.0
        assert_eq!(big.centroid_y_x16(), 7672); // 479.5 * 16 = 7672.0

        // 3. Invalid inputs leave destination untouched / return empty moments.
        let bits_ok = [0xFFFF_FFFFu32; 4];
        let fb_sentinel = [0x900D_F00Du32; 8];
        let mut fb = fb_sentinel;
        bitplane_overlay_rgb565_le_band(&mut fb, 2, &bits_ok, 1, 0, 2, 0xF800, 0..2);
        bitplane_overlay_rgb565_le_band(&mut fb, 2, &bits_ok, 1, 3, 2, 0xF800, 0..2);
        bitplane_overlay_rgb565_le_band(&mut fb, 2, &bits_ok, 1, 4, 0, 0xF800, 0..0);
        bitplane_overlay_rgb565_be_band(&mut fb, 2, &bits_ok, 1, 4, 2, 0xF800, 0..3);
        bitplane_overlay_rgb565_be_band(&mut fb[..3], 2, &bits_ok, 1, 4, 2, 0xF800, 0..2);
        bitplane_overlay_rgb565_le_band(&mut fb, 2, &bits_ok[..1], 1, 4, 2, 0xF800, 0..2);
        assert_eq!(fb, fb_sentinel);

        assert_eq!(
            bitplane_centroid_band(&bits_ok, 1, 0, 2, 0..2),
            BitplaneMoments::empty()
        );
        assert_eq!(
            bitplane_centroid_band(&bits_ok, 1, 32, 0, 0..0),
            BitplaneMoments::empty()
        );
        assert_eq!(
            bitplane_centroid_band(&bits_ok, 1, 32, 2, 0..3),
            BitplaneMoments::empty()
        );
        assert_eq!(
            bitplane_centroid_band(&bits_ok, 1, 64, 2, 0..2),
            BitplaneMoments::empty()
        );
        assert_eq!(
            bitplane_centroid_band(&bits_ok[..1], 1, 32, 2, 0..2),
            BitplaneMoments::empty()
        );
    }

    #[test]
    fn uyvy_color_range_and_bitplane_combine_match_oracles_and_splits() {
        let mut seed = 0x7331_CAFEu32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1. uyvy_color_range_to_bitplane_band:
        //    Even widths spanning %32==0 and %32!=0 (strictly zero tail bits past width_px!),
        //    full range, tight box, single-value box, inverted/empty range, independent Y0/Y1
        //    hits within a matching (U,V) pair, padded strides, tight dst, and 3-way splits.
        let ranges = [
            YuvRange {
                y_lo: 40,
                y_hi: 210,
                u_lo: 60,
                u_hi: 140,
                v_lo: 140,
                v_hi: 230,
            },
            YuvRange {
                y_lo: 0,
                y_hi: 255,
                u_lo: 0,
                u_hi: 255,
                v_lo: 0,
                v_hi: 255,
            },
            YuvRange {
                y_lo: 128,
                y_hi: 128,
                u_lo: 100,
                u_hi: 100,
                v_lo: 180,
                v_hi: 180,
            },
            YuvRange {
                y_lo: 200,
                y_hi: 100, // inverted -> empty
                u_lo: 0,
                u_hi: 255,
                v_lo: 0,
                v_hi: 255,
            },
        ];

        for &(w, h, s_pad, d_pad) in &[
            (2usize, 1usize, 0usize, 0usize),
            (6, 5, 2, 1),
            (30, 7, 1, 2),
            (32, 6, 3, 1),
            (34, 8, 2, 1),
            (64, 9, 1, 2),
        ] {
            let srw = w / 2;
            let drw = w.div_ceil(32);
            let s_stride = srw + s_pad;
            let d_stride = drw + d_pad;
            let mut uyvy = vec![0xDEAD_BEEFu32; h * s_stride];
            for y in 0..h {
                for px in 0..srw {
                    uyvy[y * s_stride + px] = match (y + px) % 7 {
                        0 => u32::from_le_bytes([100, 128, 180, 128]), // exact single-value hit
                        1 => u32::from_le_bytes([100, 128, 180, 10]),  // only Y0 hits
                        2 => u32::from_le_bytes([100, 10, 180, 128]),  // only Y1 hits
                        _ => next_u32(),
                    };
                }
            }

            for &range in &ranges {
                let mut want = vec![0xA5A5_5A5Au32; h * d_stride];
                for y in 0..h {
                    for dw in 0..drw {
                        let mut word = 0u32;
                        for bit in 0..32 {
                            let x = dw * 32 + bit;
                            if x < w {
                                let pair = uyvy[y * s_stride + x / 2].to_le_bytes();
                                let u = pair[0];
                                let v = pair[2];
                                let luma = if (x & 1) == 0 { pair[1] } else { pair[3] };
                                if luma >= range.y_lo
                                    && luma <= range.y_hi
                                    && u >= range.u_lo
                                    && u <= range.u_hi
                                    && v >= range.v_lo
                                    && v <= range.v_hi
                                {
                                    word |= 1u32 << bit;
                                }
                            }
                        }
                        want[y * d_stride + dw] = word;
                    }
                }

                let mut got = vec![0xA5A5_5A5Au32; h * d_stride];
                uyvy_color_range_to_bitplane_band(
                    &uyvy,
                    s_stride,
                    w,
                    h,
                    range,
                    &mut got,
                    d_stride,
                    0..h,
                );
                assert_eq!(got, want, "uyvy_color_range {w}x{h} {range:?}");

                let rem = w & 31;
                if rem != 0 {
                    let invalid_mask = !((1u32 << rem) - 1);
                    for y in 0..h {
                        assert_eq!(got[y * d_stride + drw - 1] & invalid_mask, 0);
                    }
                }

                let tight_len = (h - 1) * d_stride + drw;
                let mut tight = vec![0xA5A5_5A5Au32; tight_len];
                uyvy_color_range_to_bitplane_band(
                    &uyvy,
                    s_stride,
                    w,
                    h,
                    range,
                    &mut tight,
                    d_stride,
                    0..h,
                );
                assert_eq!(tight, want[..tight_len], "uyvy_color_range tight {w}x{h}");

                if h >= 3 {
                    let s1 = 1usize;
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut sp = vec![0xA5A5_5A5Au32; h * d_stride];
                    let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                    uyvy_color_range_to_bitplane_band(
                        &uyvy,
                        s_stride,
                        w,
                        h,
                        range,
                        b0,
                        d_stride,
                        0..s1,
                    );
                    uyvy_color_range_to_bitplane_band(
                        &uyvy,
                        s_stride,
                        w,
                        h,
                        range,
                        b1,
                        d_stride,
                        s1..s2,
                    );
                    if s2 < h {
                        uyvy_color_range_to_bitplane_band(
                            &uyvy,
                            s_stride,
                            w,
                            h,
                            range,
                            b2,
                            d_stride,
                            s2..h,
                        );
                    }
                    assert_eq!(sp, want, "uyvy_color_range 3-way split {w}x{h}");
                }
            }
        }

        // 2. bitplane_combine_band: all 4 ops (And, Or, Xor, AndNot), arbitrary widths with
        //    dirty input tails masked to 0 in dst, padded strides, tight dst, and 3-way splits.
        for &(w, h, pad) in &[
            (1usize, 1usize, 0usize),
            (5, 4, 1),
            (31, 7, 2),
            (32, 6, 0),
            (33, 8, 1),
            (63, 7, 2),
            (64, 9, 1),
        ] {
            let rw = w.div_ceil(32);
            let stride = rw + pad;
            let mut a = vec![0xFFFF_FFFFu32; h * stride];
            let mut b = vec![0xFFFF_FFFFu32; h * stride];
            for y in 0..h {
                for wx in 0..rw {
                    a[y * stride + wx] = next_u32();
                    b[y * stride + wx] = next_u32();
                }
            }
            let rem = w & 31;
            let tail_mask = if rem != 0 {
                (1u32 << rem) - 1
            } else {
                u32::MAX
            };

            for op in [
                BitplaneOp::And,
                BitplaneOp::Or,
                BitplaneOp::Xor,
                BitplaneOp::AndNot,
            ] {
                let mut want = vec![0x55AA_55AAu32; h * stride];
                for y in 0..h {
                    for wx in 0..rw {
                        let av = a[y * stride + wx];
                        let bv = b[y * stride + wx];
                        let raw = match op {
                            BitplaneOp::And => av & bv,
                            BitplaneOp::Or => av | bv,
                            BitplaneOp::Xor => av ^ bv,
                            BitplaneOp::AndNot => av & !bv,
                        };
                        want[y * stride + wx] = if wx + 1 == rw { raw & tail_mask } else { raw };
                    }
                }

                let mut got = vec![0x55AA_55AAu32; h * stride];
                bitplane_combine_band(&a, &b, stride, w, h, op, &mut got, 0..h);
                assert_eq!(got, want, "bp_combine {w}x{h} {op:?}");

                if rem != 0 {
                    for y in 0..h {
                        assert_eq!(got[y * stride + rw - 1] & !tail_mask, 0);
                    }
                }

                let tight_len = (h - 1) * stride + rw;
                let mut tight = vec![0x55AA_55AAu32; tight_len];
                bitplane_combine_band(&a, &b, stride, w, h, op, &mut tight, 0..h);
                assert_eq!(tight, want[..tight_len], "bp_combine tight {w}x{h} {op:?}");

                if h >= 3 {
                    let s1 = 1usize;
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut sp = vec![0x55AA_55AAu32; h * stride];
                    let (d0, rest) = sp.split_at_mut(s1 * stride);
                    let (d1, d2) = rest.split_at_mut((s2 - s1) * stride);
                    bitplane_combine_band(&a, &b, stride, w, h, op, d0, 0..s1);
                    bitplane_combine_band(&a, &b, stride, w, h, op, d1, s1..s2);
                    if s2 < h {
                        bitplane_combine_band(&a, &b, stride, w, h, op, d2, s2..h);
                    }
                    assert_eq!(sp, want, "bp_combine 3-way split {w}x{h} {op:?}");
                }
            }
        }

        // 2b. End-to-end color-blob + motion mask intersection -> centroid + bbox!
        {
            let (w, h) = (32usize, 12usize);
            let mut uyvy = vec![u32::from_le_bytes([128, 60, 128, 60]); h * (w / 2)];
            // Two orange blobs: left blob (static) at x=4..8, y=2..6; right blob (moving) at x=16..20, y=5..9.
            for y in 2..6 {
                uyvy[y * 16 + 2] = u32::from_le_bytes([70, 170, 210, 170]);
                uyvy[y * 16 + 3] = u32::from_le_bytes([70, 170, 210, 170]);
            }
            for y in 5..9 {
                uyvy[y * 16 + 8] = u32::from_le_bytes([70, 170, 210, 170]);
                uyvy[y * 16 + 9] = u32::from_le_bytes([70, 170, 210, 170]);
            }
            let orange = YuvRange {
                y_lo: 140,
                y_hi: 220,
                u_lo: 50,
                u_hi: 90,
                v_lo: 190,
                v_hi: 230,
            };
            let mut color_mask = vec![0u32; h];
            uyvy_color_range_to_bitplane_band(&uyvy, 16, w, h, orange, &mut color_mask, 1, 0..h);
            // Motion mask only active on right half x >= 16.
            let motion_mask = vec![0xFFFF_0000u32; h];
            let mut moving_orange = vec![0u32; h];
            bitplane_combine_band(
                &color_mask,
                &motion_mask,
                1,
                w,
                h,
                BitplaneOp::And,
                &mut moving_orange,
                0..h,
            );
            let m = bitplane_centroid_band(&moving_orange, 1, w, h, 0..h);
            assert_eq!(m.area, 16);
            assert_eq!(m.centroid_x_x16(), 17 * 16 + 8); // center of 16..=19 is 17.5
            assert_eq!(m.centroid_y_x16(), 6 * 16 + 8); // center of 5..=8 is 6.5
        }

        // 3. Invalid inputs leave destination untouched.
        let ok = [0xFFFF_FFFFu32; 8];
        let sentinel = [0x2233_4455u32; 4];
        let mut dst = sentinel;
        uyvy_color_range_to_bitplane_band(&ok, 2, 0, 2, ranges[0], &mut dst, 1, 0..2);
        uyvy_color_range_to_bitplane_band(&ok, 2, 3, 2, ranges[0], &mut dst, 1, 0..2);
        uyvy_color_range_to_bitplane_band(&ok, 2, 4, 0, ranges[0], &mut dst, 1, 0..0);
        uyvy_color_range_to_bitplane_band(&ok, 2, 4, 2, ranges[0], &mut dst, 1, 0..3);
        uyvy_color_range_to_bitplane_band(&ok[..2], 2, 4, 2, ranges[0], &mut dst, 1, 0..2);
        uyvy_color_range_to_bitplane_band(&ok, 2, 4, 2, ranges[0], &mut dst[..1], 1, 0..2);
        bitplane_combine_band(&ok, &ok, 1, 0, 2, BitplaneOp::And, &mut dst, 0..2);
        bitplane_combine_band(&ok, &ok, 1, 32, 0, BitplaneOp::Or, &mut dst, 0..0);
        bitplane_combine_band(&ok, &ok, 1, 32, 2, BitplaneOp::Xor, &mut dst, 0..3);
        bitplane_combine_band(&ok[..1], &ok, 1, 32, 2, BitplaneOp::AndNot, &mut dst, 0..2);
        bitplane_combine_band(&ok, &ok[..1], 1, 32, 2, BitplaneOp::And, &mut dst, 0..2);
        bitplane_combine_band(&ok, &ok, 1, 32, 2, BitplaneOp::And, &mut dst[..1], 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn uyvy_quarter_color_range_and_bitplane_run_stats_match_oracles_and_splits() {
        let mut seed = 0xBADC_0FFEu32;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed
        };

        // 1. uyvy_quarter_color_range_to_bitplane_band:
        //    Widths giving dst_w % 32 == 0 and % 32 != 0 (e.g. dst_w = 1, 7, 31, 32, 33, 64),
        //    non-multiple-of-4 src_h, tight box / full box / empty inverted box, zero tail bits,
        //    padded strides, tight dst, and 3-way uneven splits.
        let ranges = [
            YuvRange {
                y_lo: 50,
                y_hi: 210,
                u_lo: 60,
                u_hi: 140,
                v_lo: 140,
                v_hi: 230,
            },
            YuvRange {
                y_lo: 0,
                y_hi: 255,
                u_lo: 0,
                u_hi: 255,
                v_lo: 0,
                v_hi: 255,
            },
            YuvRange {
                y_lo: 180,
                y_hi: 100, // inverted -> empty
                u_lo: 0,
                u_hi: 255,
                v_lo: 0,
                v_hi: 255,
            },
        ];

        for &(src_w, src_h, s_pad, d_pad) in &[
            (4usize, 4usize, 0usize, 0usize),
            (28, 12, 2, 1),
            (124, 15, 1, 2),
            (128, 16, 3, 1),
            (132, 20, 2, 2),
            (256, 24, 1, 1),
        ] {
            let dst_w = src_w / 4;
            let dst_h = src_h / 4;
            let src_rw = src_w / 2;
            let dst_rw = dst_w.div_ceil(32);
            let s_stride = src_rw + s_pad;
            let d_stride = dst_rw + d_pad;
            let mut uyvy = vec![0xDEAD_BEEFu32; src_h * s_stride];
            for y in 0..src_h {
                for px in 0..src_rw {
                    uyvy[y * s_stride + px] = match (y + px) % 5 {
                        0 => u32::from_le_bytes([90, 140, 190, 141]), // mean_y = 141
                        1 => u32::from_le_bytes([90, 49, 190, 50]),   // mean_y = 50 (boundary hit)
                        2 => u32::from_le_bytes([90, 49, 190, 49]),   // mean_y = 49 (miss)
                        _ => next_u32(),
                    };
                }
            }

            for &range in &ranges {
                let mut want = vec![0x5A5A_A5A5u32; dst_h * d_stride];
                for dy in 0..dst_h {
                    let sy = dy * 4 + 2;
                    for dw in 0..dst_rw {
                        let mut word = 0u32;
                        for bit in 0..32 {
                            let dx = dw * 32 + bit;
                            if dx < dst_w {
                                let p = uyvy[sy * s_stride + dx * 2].to_le_bytes();
                                let u = p[0];
                                let v = p[2];
                                let y_avg = ((p[1] as u16 + p[3] as u16 + 1) >> 1) as u8;
                                if y_avg >= range.y_lo
                                    && y_avg <= range.y_hi
                                    && u >= range.u_lo
                                    && u <= range.u_hi
                                    && v >= range.v_lo
                                    && v <= range.v_hi
                                {
                                    word |= 1u32 << bit;
                                }
                            }
                        }
                        want[dy * d_stride + dw] = word;
                    }
                }

                let mut got = vec![0x5A5A_A5A5u32; dst_h * d_stride];
                uyvy_quarter_color_range_to_bitplane_band(
                    &uyvy,
                    s_stride,
                    src_w,
                    src_h,
                    range,
                    &mut got,
                    d_stride,
                    0..dst_h,
                );
                assert_eq!(got, want, "q_color_bp {src_w}x{src_h} {range:?}");

                let rem = dst_w & 31;
                if rem != 0 {
                    let invalid_mask = !((1u32 << rem) - 1);
                    for dy in 0..dst_h {
                        assert_eq!(got[dy * d_stride + dst_rw - 1] & invalid_mask, 0);
                    }
                }

                let tight_len = (dst_h - 1) * d_stride + dst_rw;
                let mut tight = vec![0x5A5A_A5A5u32; tight_len];
                uyvy_quarter_color_range_to_bitplane_band(
                    &uyvy,
                    s_stride,
                    src_w,
                    src_h,
                    range,
                    &mut tight,
                    d_stride,
                    0..dst_h,
                );
                assert_eq!(tight, want[..tight_len], "q_color_bp tight {src_w}x{src_h}");

                if dst_h >= 3 {
                    let s1 = 1usize;
                    let s2 = ((dst_h * 2) / 3).max(s1 + 1).min(dst_h);
                    let mut sp = vec![0x5A5A_A5A5u32; dst_h * d_stride];
                    let (b0, rest) = sp.split_at_mut(s1 * d_stride);
                    let (b1, b2) = rest.split_at_mut((s2 - s1) * d_stride);
                    uyvy_quarter_color_range_to_bitplane_band(
                        &uyvy,
                        s_stride,
                        src_w,
                        src_h,
                        range,
                        b0,
                        d_stride,
                        0..s1,
                    );
                    uyvy_quarter_color_range_to_bitplane_band(
                        &uyvy,
                        s_stride,
                        src_w,
                        src_h,
                        range,
                        b1,
                        d_stride,
                        s1..s2,
                    );
                    if s2 < dst_h {
                        uyvy_quarter_color_range_to_bitplane_band(
                            &uyvy,
                            s_stride,
                            src_w,
                            src_h,
                            range,
                            b2,
                            d_stride,
                            s2..dst_h,
                        );
                    }
                    assert_eq!(sp, want, "q_color_bp 3-way split {src_w}x{src_h}");
                }
            }
        }

        // 2. bitplane_run_stats_band + BitplaneRunStats:
        //    Exact bit-by-bit oracle across arbitrary widths (dirty tail bits ignored!),
        //    cross-word-boundary continuous runs, alternating 0x5555_5555/0xAAAA_AAAA checker
        //    patterns, >31 non-zero words exercising SWAR batch flush, empty rows, and 3-way
        //    associative merge parity.
        for &(w, h, pad) in &[
            (1usize, 1usize, 0usize),
            (5, 4, 1),
            (31, 7, 2),
            (32, 6, 0),
            (33, 8, 1),
            (63, 9, 2),
            (64, 12, 1),
            (130, 15, 2), // > 60 words total -> tests 31-word SWAR batch flush!
        ] {
            let rw = w.div_ceil(32);
            let stride = rw + pad;
            let mut bits = vec![0xFFFF_FFFFu32; h * stride];
            for y in 0..h {
                for wx in 0..rw {
                    let word = match (y * 5 + wx) % 7 {
                        0 => 0u32,
                        1 => 0xFFFF_FFFFu32, // spans across word boundary!
                        2 => 0x8000_0001u32, // bit 0 & bit 31 set
                        3 => 0x5555_5555u32, // 16 isolated runs
                        4 => 0xAAAA_AAAAu32, // 16 isolated runs ending at bit 31
                        _ => next_u32(),
                    };
                    let rem = w & 31;
                    bits[y * stride + wx] = if wx + 1 == rw && rem != 0 {
                        word | !((1u32 << rem) - 1)
                    } else {
                        word
                    };
                }
                // Make every 4th row completely empty (with dirty tail bits if rem != 0).
                if y % 4 == 3 {
                    let rem = w & 31;
                    for wx in 0..rw {
                        bits[y * stride + wx] = if wx + 1 == rw && rem != 0 {
                            !((1u32 << rem) - 1)
                        } else {
                            0
                        };
                    }
                }
            }

            let mut want_px = 0u32;
            let mut want_runs = 0u32;
            let mut want_rows = 0u32;
            for y in 0..h {
                let mut prev = false;
                let mut any = false;
                for x in 0..w {
                    let cur = ((bits[y * stride + x / 32] >> (x & 31)) & 1) != 0;
                    if cur {
                        want_px += 1;
                        any = true;
                        if !prev {
                            want_runs += 1;
                        }
                    }
                    prev = cur;
                }
                if any {
                    want_rows += 1;
                }
            }
            let want = BitplaneRunStats {
                active_pixels: want_px,
                horizontal_runs: want_runs,
                active_rows: want_rows,
            };

            let got = bitplane_run_stats_band(&bits, stride, w, h, 0..h);
            assert_eq!(got, want, "run_stats {w}x{h}");

            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let r0 = bitplane_run_stats_band(&bits, stride, w, h, 0..s1);
                let r1 = bitplane_run_stats_band(&bits, stride, w, h, s1..s2);
                let r2 = if s2 < h {
                    bitplane_run_stats_band(&bits, stride, w, h, s2..h)
                } else {
                    BitplaneRunStats::empty()
                };
                let mut merged = r0;
                merged.merge(r1);
                let merged = merged.merged(r2);
                assert_eq!(merged, want, "run_stats 3-way merge {w}x{h}");
            }
        }

        // 2b. Single continuous 64-pixel run spanning 2 full words -> 64 px, 1 run, 1 row.
        let full64 = [0xFFFF_FFFFu32; 2];
        assert_eq!(
            bitplane_run_stats_band(&full64, 2, 64, 1, 0..1),
            BitplaneRunStats {
                active_pixels: 64,
                horizontal_runs: 1,
                active_rows: 1,
            }
        );

        // 3. Invalid inputs leave destination untouched / return empty stats.
        let ok = [0xFFFF_FFFFu32; 8];
        let sentinel = [0x4455_6677u32; 4];
        let mut dst = sentinel;
        uyvy_quarter_color_range_to_bitplane_band(&ok, 2, 0, 4, ranges[0], &mut dst, 1, 0..1);
        uyvy_quarter_color_range_to_bitplane_band(&ok, 2, 6, 4, ranges[0], &mut dst, 1, 0..1);
        uyvy_quarter_color_range_to_bitplane_band(&ok, 2, 4, 3, ranges[0], &mut dst, 1, 0..1);
        uyvy_quarter_color_range_to_bitplane_band(&ok, 2, 4, 4, ranges[0], &mut dst, 1, 0..2);
        uyvy_quarter_color_range_to_bitplane_band(&ok[..4], 2, 4, 4, ranges[0], &mut dst, 1, 0..1);
        assert_eq!(dst, sentinel);

        assert_eq!(
            bitplane_run_stats_band(&ok, 1, 0, 2, 0..2),
            BitplaneRunStats::empty()
        );
        assert_eq!(
            bitplane_run_stats_band(&ok, 1, 32, 0, 0..0),
            BitplaneRunStats::empty()
        );
        assert_eq!(
            bitplane_run_stats_band(&ok, 1, 32, 2, 0..3),
            BitplaneRunStats::empty()
        );
        assert_eq!(
            bitplane_run_stats_band(&ok, 1, 64, 2, 0..2),
            BitplaneRunStats::empty()
        );
        assert_eq!(
            bitplane_run_stats_band(&ok[..1], 1, 32, 2, 0..2),
            BitplaneRunStats::empty()
        );
    }

    #[test]
    fn bitplane_tile_grid_8x6_and_r8_flip_h_match_oracles_involution_and_splits() {
        // 1. bitplane_tile_grid_8x6_band: scalar oracle parity across edge, narrow, standard,
        //    and non-multiple-of-32 sizes with dirty tail bits, padded strides, and 3-way splits.
        let tile_cases: &[(usize, usize, usize)] = &[
            (1, 1, 0),
            (3, 2, 1),
            (7, 5, 0),
            (15, 9, 2),
            (32, 12, 1),
            (33, 13, 0),
            (64, 24, 1),
            (160, 120, 2),
            (320, 240, 1),
            (325, 65, 2),
        ];
        for &(w, h, pad) in tile_cases {
            let row_words = w.div_ceil(32);
            let stride = row_words + pad;
            let mut bits = vec![0xFFFF_FFFFu32; h * stride];
            let mut want_counts = [0u32; 48];
            let mut rng = (w as u32).wrapping_mul(2654435761) ^ (h as u32).wrapping_mul(2246822519);
            for y in 0..h {
                // Deliberately include all-zero rows to exercise fast-skip path.
                let zero_row = h >= 12 && (y % 5 == 0);
                for wi in 0..row_words {
                    let word = if zero_row {
                        0u32
                    } else {
                        rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                        // Mix sparse zero words and dense words.
                        if (rng & 3) == 0 { 0u32 } else { rng }
                    };
                    // Inject dirty upper bits beyond width_px on the final word.
                    let stored = if wi + 1 == row_words && (w & 31) != 0 {
                        let valid_mask = (1u32 << (w & 31)) - 1;
                        (word & valid_mask) | !valid_mask
                    } else {
                        word
                    };
                    bits[y * stride + wi] = stored;
                }
                let tr = (y * 6) / h;
                for x in 0..w {
                    let bit = (bits[y * stride + (x >> 5)] >> (x & 31)) & 1;
                    if bit != 0 {
                        let tc = (x * 8) / w;
                        want_counts[tr * 8 + tc] += 1;
                    }
                }
            }
            let want = BitplaneTileGrid8x6 {
                counts: want_counts,
            };
            let got = bitplane_tile_grid_8x6_band(&bits, stride, w, h, 0..h);
            assert_eq!(got, want, "tile_grid_8x6 {w}x{h} pad={pad}");

            // active_mask parity across thresholds (bits 48..64 must always be 0).
            for thresh in [0u32, 1, 5, 64, 500, u32::MAX] {
                let mut want_mask = 0u64;
                for (idx, &cnt) in want_counts.iter().enumerate() {
                    if cnt >= thresh {
                        want_mask |= 1u64 << idx;
                    }
                }
                let got_mask = got.active_mask(thresh);
                assert_eq!(got_mask >> 48, 0, "upper 16 bits must be zero");
                assert_eq!(got_mask, want_mask, "active_mask {w}x{h} thresh={thresh}");
            }

            // 3-way uneven split parity.
            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let g0 = bitplane_tile_grid_8x6_band(&bits, stride, w, h, 0..s1);
                let g1 = bitplane_tile_grid_8x6_band(&bits, stride, w, h, s1..s2);
                let g2 = if s2 < h {
                    bitplane_tile_grid_8x6_band(&bits, stride, w, h, s2..h)
                } else {
                    BitplaneTileGrid8x6::empty()
                };
                let mut merged = g0;
                merged.merge(&g1);
                let merged = merged.merged(&g2);
                assert_eq!(merged, want, "tile_grid_8x6 3-way split {w}x{h}");
            }
        }

        // 2. r8_flip_h_u32_band & r8_flip_h_in_place_band: scalar oracle parity, odd & even word
        //    counts, padding preservation, double-flip involution, and 3-way uneven splits.
        let flip_cases: &[(usize, usize, usize, usize)] = &[
            (4, 1, 0, 0),
            (4, 5, 1, 2),
            (8, 7, 0, 1),
            (12, 9, 2, 0),
            (16, 11, 1, 1),
            (20, 13, 0, 2),
            (64, 17, 2, 3),
            (320, 48, 1, 2),
        ];
        for &(w, h, s_pad, d_pad) in flip_cases {
            let words = w / 4;
            let s_stride = words + s_pad;
            let d_stride = words + d_pad;
            let mut src = vec![0xCAFE_BABEu32; h * s_stride];
            let mut src_bytes = vec![0u8; h * w];
            for y in 0..h {
                for x in 0..w {
                    src_bytes[y * w + x] =
                        ((x.wrapping_mul(37) ^ y.wrapping_mul(53)).wrapping_add(11)) as u8;
                }
                for wi in 0..words {
                    let base = y * w + wi * 4;
                    src[y * s_stride + wi] = u32::from_le_bytes([
                        src_bytes[base],
                        src_bytes[base + 1],
                        src_bytes[base + 2],
                        src_bytes[base + 3],
                    ]);
                }
            }

            // Scalar byte-level mirror oracle.
            let mut want_dst = vec![0xDEAD_BEEFu32; h * d_stride];
            for y in 0..h {
                let mut row_mir = vec![0u8; w];
                for x in 0..w {
                    row_mir[x] = src_bytes[y * w + (w - 1 - x)];
                }
                for wi in 0..words {
                    want_dst[y * d_stride + wi] = u32::from_le_bytes([
                        row_mir[wi * 4],
                        row_mir[wi * 4 + 1],
                        row_mir[wi * 4 + 2],
                        row_mir[wi * 4 + 3],
                    ]);
                }
            }

            // Full-frame out-of-place flip.
            let mut got_dst = vec![0xDEAD_BEEFu32; h * d_stride];
            r8_flip_h_u32_band(&src, s_stride, w, h, &mut got_dst, d_stride, 0..h);
            assert_eq!(got_dst, want_dst, "r8_flip_h_u32_band {w}x{h}");

            // In-place flip parity + double-flip involution identity.
            let mut inp = src.clone();
            r8_flip_h_in_place_band(&mut inp, s_stride, w, h, 0..h);
            for y in 0..h {
                assert_eq!(
                    &inp[y * s_stride..y * s_stride + words],
                    &want_dst[y * d_stride..y * d_stride + words],
                    "r8_flip_h_in_place_band {w}x{h} row={y}"
                );
                // Padding words in src stride must remain untouched.
                for p in words..s_stride {
                    assert_eq!(inp[y * s_stride + p], 0xCAFE_BABEu32);
                }
            }
            r8_flip_h_in_place_band(&mut inp, s_stride, w, h, 0..h);
            assert_eq!(
                inp, src,
                "r8_flip_h_in_place_band double-flip identity {w}x{h}"
            );

            // 3-way uneven split parity for both out-of-place and in-place.
            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut split_dst = vec![0xDEAD_BEEFu32; h * d_stride];
                r8_flip_h_u32_band(&src, s_stride, w, h, &mut split_dst, d_stride, 0..s1);
                r8_flip_h_u32_band(&src, s_stride, w, h, &mut split_dst, d_stride, s1..s2);
                if s2 < h {
                    r8_flip_h_u32_band(&src, s_stride, w, h, &mut split_dst, d_stride, s2..h);
                }
                assert_eq!(
                    split_dst, want_dst,
                    "r8_flip_h_u32_band 3-way split {w}x{h}"
                );

                let mut split_inp = src.clone();
                r8_flip_h_in_place_band(&mut split_inp, s_stride, w, h, 0..s1);
                // Rows >= s1 must still be untouched after first band.
                assert_eq!(
                    &split_inp[s1 * s_stride..],
                    &src[s1 * s_stride..],
                    "r8_flip_h_in_place_band leaked past y_range"
                );
                r8_flip_h_in_place_band(&mut split_inp, s_stride, w, h, s1..s2);
                if s2 < h {
                    r8_flip_h_in_place_band(&mut split_inp, s_stride, w, h, s2..h);
                }
                for y in 0..h {
                    assert_eq!(
                        &split_inp[y * s_stride..y * s_stride + words],
                        &want_dst[y * d_stride..y * d_stride + words],
                        "r8_flip_h_in_place_band 3-way split {w}x{h} row={y}"
                    );
                }
            }
        }

        // 3. Invalid inputs return empty / leave destination untouched.
        let ok = [0xFFFF_FFFFu32; 8];
        assert_eq!(
            bitplane_tile_grid_8x6_band(&ok, 1, 0, 2, 0..2),
            BitplaneTileGrid8x6::empty()
        );
        assert_eq!(
            bitplane_tile_grid_8x6_band(&ok, 1, 32, 0, 0..0),
            BitplaneTileGrid8x6::empty()
        );
        assert_eq!(
            bitplane_tile_grid_8x6_band(&ok, 1, 32, 2, 0..3),
            BitplaneTileGrid8x6::empty()
        );
        assert_eq!(
            bitplane_tile_grid_8x6_band(&ok, 1, 64, 2, 0..2),
            BitplaneTileGrid8x6::empty()
        );
        assert_eq!(
            bitplane_tile_grid_8x6_band(&ok[..1], 1, 32, 2, 0..2),
            BitplaneTileGrid8x6::empty()
        );

        let sentinel = [0x1122_3344u32; 4];
        let mut dst = sentinel;
        r8_flip_h_u32_band(&ok, 2, 0, 2, &mut dst, 2, 0..2);
        r8_flip_h_u32_band(&ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_flip_h_u32_band(&ok, 2, 8, 0, &mut dst, 2, 0..0);
        r8_flip_h_u32_band(&ok, 2, 8, 2, &mut dst, 2, 0..3);
        r8_flip_h_u32_band(&ok, 1, 8, 2, &mut dst, 2, 0..2);
        r8_flip_h_u32_band(&ok, 2, 8, 2, &mut dst, 1, 0..2);
        r8_flip_h_u32_band(&ok[..2], 2, 8, 2, &mut dst, 2, 0..2);
        assert_eq!(dst, sentinel);

        r8_flip_h_in_place_band(&mut dst, 2, 0, 2, 0..2);
        r8_flip_h_in_place_band(&mut dst, 2, 6, 2, 0..2);
        r8_flip_h_in_place_band(&mut dst, 2, 8, 0, 0..0);
        r8_flip_h_in_place_band(&mut dst, 2, 8, 2, 0..3);
        r8_flip_h_in_place_band(&mut dst, 1, 8, 2, 0..2);
        r8_flip_h_in_place_band(&mut dst[..2], 2, 8, 2, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn rgb565_flip_h_and_r8_rgb565_rotate_180_match_oracles_involution_and_splits() {
        // 1. rgb565_flip_h_u32_band, rgb565_flip_h_in_place_band, and rgb565_rotate_180_u32_band:
        //    both odd and even word counts (width_px = 2, 4, 6, 8, 10, 14, 64, 320), LE & BE
        //    pixel order preservation, padding preservation, double-op involution, 3-way splits.
        let rgb_cases: &[(usize, usize, usize, usize)] = &[
            (2, 1, 0, 0),
            (2, 5, 1, 2),
            (4, 6, 0, 1),
            (6, 7, 2, 0),
            (8, 9, 1, 1),
            (10, 11, 0, 2),
            (14, 13, 2, 1),
            (64, 19, 1, 2),
            (320, 48, 2, 1),
        ];
        for &(w, h, s_pad, d_pad) in rgb_cases {
            let words = w / 2;
            let s_stride = words + s_pad;
            let d_stride = words + d_pad;
            let mut src = vec![0xCAFE_BABEu32; h * s_stride];
            let mut src_px = vec![0u16; h * w];
            for y in 0..h {
                for x in 0..w {
                    // Distinct asymmetric 16-bit values (both bytes unique -> proves LE & BE agnostic).
                    let lo = ((x.wrapping_mul(29) ^ y.wrapping_mul(41)).wrapping_add(7)) as u8;
                    let hi = ((x.wrapping_mul(13) ^ y.wrapping_mul(73)).wrapping_add(131)) as u8;
                    src_px[y * w + x] = u16::from_le_bytes([lo, hi]);
                }
                for wi in 0..words {
                    let p0 = src_px[y * w + wi * 2] as u32;
                    let p1 = src_px[y * w + wi * 2 + 1] as u32;
                    src[y * s_stride + wi] = p0 | (p1 << 16);
                }
            }

            // Scalar oracles for flip_h and rotate_180.
            let mut want_flip = vec![0xDEAD_BEEFu32; h * d_stride];
            let mut want_rot = vec![0xDEAD_BEEFu32; h * d_stride];
            for y in 0..h {
                for wi in 0..words {
                    let f0 = src_px[y * w + (w - 1 - wi * 2)] as u32;
                    let f1 = src_px[y * w + (w - 2 - wi * 2)] as u32;
                    want_flip[y * d_stride + wi] = f0 | (f1 << 16);

                    let sy = h - 1 - y;
                    let r0 = src_px[sy * w + (w - 1 - wi * 2)] as u32;
                    let r1 = src_px[sy * w + (w - 2 - wi * 2)] as u32;
                    want_rot[y * d_stride + wi] = r0 | (r1 << 16);
                }
            }

            // Out-of-place RGB565 flip_h.
            let mut got_flip = vec![0xDEAD_BEEFu32; h * d_stride];
            rgb565_flip_h_u32_band(&src, s_stride, w, h, &mut got_flip, d_stride, 0..h);
            assert_eq!(got_flip, want_flip, "rgb565_flip_h_u32_band {w}x{h}");

            // In-place RGB565 flip_h + padding preservation + double-flip identity.
            let mut inp = src.clone();
            rgb565_flip_h_in_place_band(&mut inp, s_stride, w, h, 0..h);
            for y in 0..h {
                assert_eq!(
                    &inp[y * s_stride..y * s_stride + words],
                    &want_flip[y * d_stride..y * d_stride + words],
                    "rgb565_flip_h_in_place_band {w}x{h} row={y}"
                );
                for p in words..s_stride {
                    assert_eq!(inp[y * s_stride + p], 0xCAFE_BABEu32);
                }
            }
            rgb565_flip_h_in_place_band(&mut inp, s_stride, w, h, 0..h);
            assert_eq!(inp, src, "rgb565_flip_h_in_place_band involution {w}x{h}");

            // RGB565 rotate_180 + double-rotation involution.
            let mut got_rot = vec![0xDEAD_BEEFu32; h * d_stride];
            rgb565_rotate_180_u32_band(&src, s_stride, w, h, &mut got_rot, d_stride, 0..h);
            assert_eq!(got_rot, want_rot, "rgb565_rotate_180_u32_band {w}x{h}");

            let mut rot_back = vec![0xCAFE_BABEu32; h * s_stride];
            rgb565_rotate_180_u32_band(&got_rot, d_stride, w, h, &mut rot_back, s_stride, 0..h);
            assert_eq!(
                rot_back, src,
                "rgb565_rotate_180_u32_band double-rotation involution {w}x{h}"
            );

            // 3-way uneven split parity for all three RGB565 kernels.
            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);

                let mut split_flip = vec![0xDEAD_BEEFu32; h * d_stride];
                rgb565_flip_h_u32_band(&src, s_stride, w, h, &mut split_flip, d_stride, 0..s1);
                rgb565_flip_h_u32_band(&src, s_stride, w, h, &mut split_flip, d_stride, s1..s2);
                if s2 < h {
                    rgb565_flip_h_u32_band(&src, s_stride, w, h, &mut split_flip, d_stride, s2..h);
                }
                assert_eq!(split_flip, want_flip, "rgb565_flip_h 3-way split {w}x{h}");

                let mut split_inp = src.clone();
                rgb565_flip_h_in_place_band(&mut split_inp, s_stride, w, h, 0..s1);
                assert_eq!(
                    &split_inp[s1 * s_stride..],
                    &src[s1 * s_stride..],
                    "rgb565_flip_h_in_place_band leaked past y_range"
                );
                rgb565_flip_h_in_place_band(&mut split_inp, s_stride, w, h, s1..s2);
                if s2 < h {
                    rgb565_flip_h_in_place_band(&mut split_inp, s_stride, w, h, s2..h);
                }
                for y in 0..h {
                    assert_eq!(
                        &split_inp[y * s_stride..y * s_stride + words],
                        &want_flip[y * d_stride..y * d_stride + words],
                        "rgb565_flip_h_in_place_band 3-way split {w}x{h}"
                    );
                }

                let mut split_rot = vec![0xDEAD_BEEFu32; h * d_stride];
                rgb565_rotate_180_u32_band(&src, s_stride, w, h, &mut split_rot, d_stride, 0..s1);
                assert_eq!(
                    &split_rot[s1 * d_stride..],
                    &vec![0xDEAD_BEEFu32; (h - s1) * d_stride][..],
                    "rgb565_rotate_180_u32_band leaked past dst_y_range"
                );
                rgb565_rotate_180_u32_band(&src, s_stride, w, h, &mut split_rot, d_stride, s1..s2);
                if s2 < h {
                    rgb565_rotate_180_u32_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        &mut split_rot,
                        d_stride,
                        s2..h,
                    );
                }
                assert_eq!(split_rot, want_rot, "rgb565_rotate_180 3-way split {w}x{h}");
            }
        }

        // 2. r8_rotate_180_u32_band: scalar oracle, double-rotation involution, 3-way splits.
        let r8_cases: &[(usize, usize, usize, usize)] = &[
            (4, 1, 0, 0),
            (4, 5, 1, 2),
            (8, 7, 0, 1),
            (12, 9, 2, 0),
            (16, 11, 1, 1),
            (20, 13, 0, 2),
            (64, 19, 2, 3),
            (320, 48, 1, 2),
        ];
        for &(w, h, s_pad, d_pad) in r8_cases {
            let words = w / 4;
            let s_stride = words + s_pad;
            let d_stride = words + d_pad;
            let mut src = vec![0xCAFE_BABEu32; h * s_stride];
            let mut src_bytes = vec![0u8; h * w];
            for y in 0..h {
                for x in 0..w {
                    src_bytes[y * w + x] =
                        ((x.wrapping_mul(31) ^ y.wrapping_mul(59)).wrapping_add(19)) as u8;
                }
                for wi in 0..words {
                    let b = y * w + wi * 4;
                    src[y * s_stride + wi] = u32::from_le_bytes([
                        src_bytes[b],
                        src_bytes[b + 1],
                        src_bytes[b + 2],
                        src_bytes[b + 3],
                    ]);
                }
            }

            let mut want_rot = vec![0xDEAD_BEEFu32; h * d_stride];
            for y in 0..h {
                let sy = h - 1 - y;
                let mut row_rot = vec![0u8; w];
                for x in 0..w {
                    row_rot[x] = src_bytes[sy * w + (w - 1 - x)];
                }
                for wi in 0..words {
                    want_rot[y * d_stride + wi] = u32::from_le_bytes([
                        row_rot[wi * 4],
                        row_rot[wi * 4 + 1],
                        row_rot[wi * 4 + 2],
                        row_rot[wi * 4 + 3],
                    ]);
                }
            }

            let mut got_rot = vec![0xDEAD_BEEFu32; h * d_stride];
            r8_rotate_180_u32_band(&src, s_stride, w, h, &mut got_rot, d_stride, 0..h);
            assert_eq!(got_rot, want_rot, "r8_rotate_180_u32_band {w}x{h}");

            // Double rotation returns exact original buffer.
            let mut rot_back = vec![0xCAFE_BABEu32; h * s_stride];
            r8_rotate_180_u32_band(&got_rot, d_stride, w, h, &mut rot_back, s_stride, 0..h);
            assert_eq!(
                rot_back, src,
                "r8_rotate_180_u32_band double-rotation involution {w}x{h}"
            );

            if h >= 3 {
                let s1 = 1usize;
                let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                let mut split_rot = vec![0xDEAD_BEEFu32; h * d_stride];
                r8_rotate_180_u32_band(&src, s_stride, w, h, &mut split_rot, d_stride, 0..s1);
                r8_rotate_180_u32_band(&src, s_stride, w, h, &mut split_rot, d_stride, s1..s2);
                if s2 < h {
                    r8_rotate_180_u32_band(&src, s_stride, w, h, &mut split_rot, d_stride, s2..h);
                }
                assert_eq!(split_rot, want_rot, "r8_rotate_180 3-way split {w}x{h}");
            }
        }

        // 3. Invalid inputs leave destination untouched.
        let ok = [0xFFFF_FFFFu32; 8];
        let sentinel = [0x5566_7788u32; 4];
        let mut dst = sentinel;
        rgb565_flip_h_u32_band(&ok, 2, 0, 2, &mut dst, 2, 0..2);
        rgb565_flip_h_u32_band(&ok, 2, 3, 2, &mut dst, 2, 0..2);
        rgb565_flip_h_u32_band(&ok, 2, 4, 0, &mut dst, 2, 0..0);
        rgb565_flip_h_u32_band(&ok, 2, 4, 2, &mut dst, 2, 0..3);
        rgb565_flip_h_u32_band(&ok, 1, 4, 2, &mut dst, 2, 0..2);
        rgb565_flip_h_u32_band(&ok[..2], 2, 4, 2, &mut dst, 2, 0..2);

        rgb565_flip_h_in_place_band(&mut dst, 2, 0, 2, 0..2);
        rgb565_flip_h_in_place_band(&mut dst, 2, 3, 2, 0..2);
        rgb565_flip_h_in_place_band(&mut dst, 2, 4, 2, 0..3);
        rgb565_flip_h_in_place_band(&mut dst, 1, 4, 2, 0..2);
        rgb565_flip_h_in_place_band(&mut dst[..2], 2, 4, 2, 0..2);

        r8_rotate_180_u32_band(&ok, 2, 0, 2, &mut dst, 2, 0..2);
        r8_rotate_180_u32_band(&ok, 2, 6, 2, &mut dst, 2, 0..2);
        r8_rotate_180_u32_band(&ok, 2, 8, 2, &mut dst, 2, 0..3);
        r8_rotate_180_u32_band(&ok, 1, 8, 2, &mut dst, 2, 0..2);
        r8_rotate_180_u32_band(&ok[..2], 2, 8, 2, &mut dst, 2, 0..2);

        rgb565_rotate_180_u32_band(&ok, 2, 0, 2, &mut dst, 2, 0..2);
        rgb565_rotate_180_u32_band(&ok, 2, 3, 2, &mut dst, 2, 0..2);
        rgb565_rotate_180_u32_band(&ok, 2, 4, 2, &mut dst, 2, 0..3);
        rgb565_rotate_180_u32_band(&ok, 1, 4, 2, &mut dst, 2, 0..2);
        rgb565_rotate_180_u32_band(&ok[..2], 2, 4, 2, &mut dst, 2, 0..2);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_and_rgb565_rotate_90_cw_u32_match_oracles_group_laws_and_splits() {
        // 1. r8_rotate_90_cw_u32_band: scalar oracle parity across square, portrait, landscape,
        //    non-32-aligned multiples of 4, padded strides, rot90^2 == rot180, rot90^4 == id,
        //    and 3-way uneven multiple-of-4 splits.
        let r8_cases: &[(usize, usize, usize, usize)] = &[
            (4, 4, 0, 0),
            (8, 4, 1, 2),
            (4, 12, 2, 1),
            (12, 20, 1, 0),
            (36, 44, 2, 3),
            (64, 48, 0, 2),
            (80, 60, 1, 1),
        ];
        for &(sw, sh, s_pad, d_pad) in r8_cases {
            let dw = sh;
            let dh = sw;
            let sw_u32 = sw / 4;
            let dw_u32 = dw / 4;
            let s_stride = sw_u32 + s_pad;
            let d_stride = dw_u32 + d_pad;

            let mut src = vec![0xCAFE_BABEu32; sh * s_stride];
            let mut src_bytes = vec![0u8; sw * sh];
            for y in 0..sh {
                for x in 0..sw {
                    src_bytes[y * sw + x] =
                        ((x.wrapping_mul(23) ^ y.wrapping_mul(67)).wrapping_add(13)) as u8;
                }
                for wi in 0..sw_u32 {
                    let b = y * sw + wi * 4;
                    src[y * s_stride + wi] = u32::from_le_bytes([
                        src_bytes[b],
                        src_bytes[b + 1],
                        src_bytes[b + 2],
                        src_bytes[b + 3],
                    ]);
                }
            }

            // Scalar CW 90 oracle: dst(dx, dy) = src(dy, sh - 1 - dx).
            let mut want = vec![0xDEAD_BEEFu32; dh * d_stride];
            for dy in 0..dh {
                let mut row = vec![0u8; dw];
                for dx in 0..dw {
                    row[dx] = src_bytes[(sh - 1 - dx) * sw + dy];
                }
                for wi in 0..dw_u32 {
                    want[dy * d_stride + wi] = u32::from_le_bytes([
                        row[wi * 4],
                        row[wi * 4 + 1],
                        row[wi * 4 + 2],
                        row[wi * 4 + 3],
                    ]);
                }
            }

            let mut got = vec![0xDEAD_BEEFu32; dh * d_stride];
            r8_rotate_90_cw_u32_band(&src, s_stride, sw, sh, &mut got, d_stride, 0..dh);
            assert_eq!(got, want, "r8_rotate_90_cw_u32_band {sw}x{sh}");

            // Group laws: rot90^2 == rot180 and rot90^4 == identity.
            let mut rot2 = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_90_cw_u32_band(&got, d_stride, dw, dh, &mut rot2, s_stride, 0..sh);
            let mut want_rot180 = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_180_u32_band(&src, s_stride, sw, sh, &mut want_rot180, s_stride, 0..sh);
            assert_eq!(rot2, want_rot180, "r8 rot90^2 == rot180 {sw}x{sh}");

            let mut rot3 = vec![0xDEAD_BEEFu32; dh * d_stride];
            r8_rotate_90_cw_u32_band(&rot2, s_stride, sw, sh, &mut rot3, d_stride, 0..dh);
            let mut rot4 = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_90_cw_u32_band(&rot3, d_stride, dw, dh, &mut rot4, s_stride, 0..sh);
            assert_eq!(rot4, src, "r8 rot90^4 == identity {sw}x{sh}");

            // 3-way uneven multiple-of-4 split parity.
            if dh >= 12 {
                let s1 = 4usize;
                let s2 = (((dh * 2) / 3) & !3).max(s1 + 4).min(dh);
                let mut split_dst = vec![0xDEAD_BEEFu32; dh * d_stride];
                r8_rotate_90_cw_u32_band(&src, s_stride, sw, sh, &mut split_dst, d_stride, 0..s1);
                assert_eq!(
                    &split_dst[s1 * d_stride..],
                    &vec![0xDEAD_BEEFu32; (dh - s1) * d_stride][..],
                    "r8_rotate_90_cw leaked past dst_y_range"
                );
                r8_rotate_90_cw_u32_band(&src, s_stride, sw, sh, &mut split_dst, d_stride, s1..s2);
                if s2 < dh {
                    r8_rotate_90_cw_u32_band(
                        &src,
                        s_stride,
                        sw,
                        sh,
                        &mut split_dst,
                        d_stride,
                        s2..dh,
                    );
                }
                assert_eq!(split_dst, want, "r8_rotate_90_cw 3-way split {sw}x{sh}");
            }
        }

        // 2. rgb565_rotate_90_cw_u32_band: scalar oracle parity across even dimensions, LE & BE
        //    agnosticism, rot90^2 == rot180, rot90^4 == identity, and 3-way uneven even splits.
        let rgb_cases: &[(usize, usize, usize, usize)] = &[
            (2, 2, 0, 0),
            (4, 2, 1, 2),
            (2, 6, 2, 1),
            (6, 10, 1, 0),
            (34, 38, 2, 1),
            (64, 48, 0, 2),
            (80, 60, 1, 2),
        ];
        for &(sw, sh, s_pad, d_pad) in rgb_cases {
            let dw = sh;
            let dh = sw;
            let sw_u32 = sw / 2;
            let dw_u32 = dw / 2;
            let s_stride = sw_u32 + s_pad;
            let d_stride = dw_u32 + d_pad;

            let mut src = vec![0xCAFE_BABEu32; sh * s_stride];
            let mut src_px = vec![0u16; sw * sh];
            for y in 0..sh {
                for x in 0..sw {
                    let lo = ((x.wrapping_mul(17) ^ y.wrapping_mul(43)).wrapping_add(5)) as u8;
                    let hi = ((x.wrapping_mul(29) ^ y.wrapping_mul(71)).wrapping_add(101)) as u8;
                    src_px[y * sw + x] = u16::from_le_bytes([lo, hi]);
                }
                for wi in 0..sw_u32 {
                    let p0 = src_px[y * sw + wi * 2] as u32;
                    let p1 = src_px[y * sw + wi * 2 + 1] as u32;
                    src[y * s_stride + wi] = p0 | (p1 << 16);
                }
            }

            let mut want = vec![0xDEAD_BEEFu32; dh * d_stride];
            for dy in 0..dh {
                for wi in 0..dw_u32 {
                    let p0 = src_px[(sh - 1 - wi * 2) * sw + dy] as u32;
                    let p1 = src_px[(sh - 2 - wi * 2) * sw + dy] as u32;
                    want[dy * d_stride + wi] = p0 | (p1 << 16);
                }
            }

            let mut got = vec![0xDEAD_BEEFu32; dh * d_stride];
            rgb565_rotate_90_cw_u32_band(&src, s_stride, sw, sh, &mut got, d_stride, 0..dh);
            assert_eq!(got, want, "rgb565_rotate_90_cw_u32_band {sw}x{sh}");

            // Group laws: rot90^2 == rot180 and rot90^4 == identity.
            let mut rot2 = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_90_cw_u32_band(&got, d_stride, dw, dh, &mut rot2, s_stride, 0..sh);
            let mut want_rot180 = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_180_u32_band(&src, s_stride, sw, sh, &mut want_rot180, s_stride, 0..sh);
            assert_eq!(rot2, want_rot180, "rgb565 rot90^2 == rot180 {sw}x{sh}");

            let mut rot3 = vec![0xDEAD_BEEFu32; dh * d_stride];
            rgb565_rotate_90_cw_u32_band(&rot2, s_stride, sw, sh, &mut rot3, d_stride, 0..dh);
            let mut rot4 = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_90_cw_u32_band(&rot3, d_stride, dw, dh, &mut rot4, s_stride, 0..sh);
            assert_eq!(rot4, src, "rgb565 rot90^4 == identity {sw}x{sh}");

            // 3-way uneven even-aligned split parity.
            if dh >= 6 {
                let s1 = 2usize;
                let s2 = (((dh * 2) / 3) & !1).max(s1 + 2).min(dh);
                let mut split_dst = vec![0xDEAD_BEEFu32; dh * d_stride];
                rgb565_rotate_90_cw_u32_band(
                    &src,
                    s_stride,
                    sw,
                    sh,
                    &mut split_dst,
                    d_stride,
                    0..s1,
                );
                assert_eq!(
                    &split_dst[s1 * d_stride..],
                    &vec![0xDEAD_BEEFu32; (dh - s1) * d_stride][..],
                    "rgb565_rotate_90_cw leaked past dst_y_range"
                );
                rgb565_rotate_90_cw_u32_band(
                    &src,
                    s_stride,
                    sw,
                    sh,
                    &mut split_dst,
                    d_stride,
                    s1..s2,
                );
                if s2 < dh {
                    rgb565_rotate_90_cw_u32_band(
                        &src,
                        s_stride,
                        sw,
                        sh,
                        &mut split_dst,
                        d_stride,
                        s2..dh,
                    );
                }
                assert_eq!(split_dst, want, "rgb565_rotate_90_cw 3-way split {sw}x{sh}");
            }
        }

        // 3. Invalid inputs leave destination untouched.
        let ok = [0xFFFF_FFFFu32; 16];
        let sentinel = [0x8877_6655u32; 8];
        let mut dst = sentinel;
        r8_rotate_90_cw_u32_band(&ok, 1, 0, 4, &mut dst, 1, 0..4);
        r8_rotate_90_cw_u32_band(&ok, 2, 6, 4, &mut dst, 1, 0..4);
        r8_rotate_90_cw_u32_band(&ok, 1, 4, 6, &mut dst, 2, 0..4);
        r8_rotate_90_cw_u32_band(&ok, 2, 8, 4, &mut dst, 1, 2..6);
        r8_rotate_90_cw_u32_band(&ok, 1, 4, 4, &mut dst, 1, 0..8);
        r8_rotate_90_cw_u32_band(&ok[..2], 1, 4, 4, &mut dst, 1, 0..4);

        rgb565_rotate_90_cw_u32_band(&ok, 2, 0, 2, &mut dst, 1, 0..2);
        rgb565_rotate_90_cw_u32_band(&ok, 2, 3, 2, &mut dst, 1, 0..2);
        rgb565_rotate_90_cw_u32_band(&ok, 2, 4, 3, &mut dst, 2, 0..4);
        rgb565_rotate_90_cw_u32_band(&ok, 2, 4, 2, &mut dst, 1, 1..3);
        rgb565_rotate_90_cw_u32_band(&ok, 2, 4, 2, &mut dst, 1, 0..6);
        rgb565_rotate_90_cw_u32_band(&ok[..2], 2, 4, 2, &mut dst, 1, 0..4);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn r8_and_rgb565_rotate_90_ccw_u32_match_oracles_group_laws_and_splits() {
        // 1. r8_rotate_90_ccw_u32_band: scalar oracle parity across square, portrait, landscape,
        //    non-32-aligned multiples of 4, padded strides, full D4 group laws
        //    (cw(ccw(x)) == x, ccw(cw(x)) == x, ccw^2 == rot180, ccw^4 == id), and 3-way splits.
        let r8_cases: &[(usize, usize, usize, usize)] = &[
            (4, 4, 0, 0),
            (8, 4, 1, 2),
            (4, 12, 2, 1),
            (12, 20, 1, 0),
            (36, 44, 2, 3),
            (64, 48, 0, 2),
            (80, 60, 1, 1),
        ];
        for &(sw, sh, s_pad, d_pad) in r8_cases {
            let dw = sh;
            let dh = sw;
            let sw_u32 = sw / 4;
            let dw_u32 = dw / 4;
            let s_stride = sw_u32 + s_pad;
            let d_stride = dw_u32 + d_pad;

            let mut src = vec![0xCAFE_BABEu32; sh * s_stride];
            let mut src_bytes = vec![0u8; sw * sh];
            for y in 0..sh {
                for x in 0..sw {
                    src_bytes[y * sw + x] =
                        ((x.wrapping_mul(19) ^ y.wrapping_mul(73)).wrapping_add(29)) as u8;
                }
                for wi in 0..sw_u32 {
                    let b = y * sw + wi * 4;
                    src[y * s_stride + wi] = u32::from_le_bytes([
                        src_bytes[b],
                        src_bytes[b + 1],
                        src_bytes[b + 2],
                        src_bytes[b + 3],
                    ]);
                }
            }

            // Scalar CCW 90 oracle: dst(dx, dy) = src(sw - 1 - dy, dx).
            let mut want = vec![0xDEAD_BEEFu32; dh * d_stride];
            for dy in 0..dh {
                let mut row = vec![0u8; dw];
                for dx in 0..dw {
                    row[dx] = src_bytes[dx * sw + (sw - 1 - dy)];
                }
                for wi in 0..dw_u32 {
                    want[dy * d_stride + wi] = u32::from_le_bytes([
                        row[wi * 4],
                        row[wi * 4 + 1],
                        row[wi * 4 + 2],
                        row[wi * 4 + 3],
                    ]);
                }
            }

            let mut ccw = vec![0xDEAD_BEEFu32; dh * d_stride];
            r8_rotate_90_ccw_u32_band(&src, s_stride, sw, sh, &mut ccw, d_stride, 0..dh);
            assert_eq!(ccw, want, "r8_rotate_90_ccw_u32_band {sw}x{sh}");

            // Group laws: cw(ccw(x)) == x, ccw(cw(x)) == x, ccw^2 == rot180, ccw^4 == id.
            let mut cw_of_ccw = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_90_cw_u32_band(&ccw, d_stride, dw, dh, &mut cw_of_ccw, s_stride, 0..sh);
            assert_eq!(cw_of_ccw, src, "r8 cw(ccw(x)) == x {sw}x{sh}");

            let mut cw = vec![0xDEAD_BEEFu32; dh * d_stride];
            r8_rotate_90_cw_u32_band(&src, s_stride, sw, sh, &mut cw, d_stride, 0..dh);
            let mut ccw_of_cw = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_90_ccw_u32_band(&cw, d_stride, dw, dh, &mut ccw_of_cw, s_stride, 0..sh);
            assert_eq!(ccw_of_cw, src, "r8 ccw(cw(x)) == x {sw}x{sh}");

            let mut ccw2 = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_90_ccw_u32_band(&ccw, d_stride, dw, dh, &mut ccw2, s_stride, 0..sh);
            let mut want_rot180 = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_180_u32_band(&src, s_stride, sw, sh, &mut want_rot180, s_stride, 0..sh);
            assert_eq!(ccw2, want_rot180, "r8 ccw^2 == rot180 {sw}x{sh}");

            let mut ccw3 = vec![0xDEAD_BEEFu32; dh * d_stride];
            r8_rotate_90_ccw_u32_band(&ccw2, s_stride, sw, sh, &mut ccw3, d_stride, 0..dh);
            let mut ccw4 = vec![0xCAFE_BABEu32; sh * s_stride];
            r8_rotate_90_ccw_u32_band(&ccw3, d_stride, dw, dh, &mut ccw4, s_stride, 0..sh);
            assert_eq!(ccw4, src, "r8 ccw^4 == identity {sw}x{sh}");

            // 3-way uneven multiple-of-4 split parity.
            if dh >= 12 {
                let s1 = 4usize;
                let s2 = (((dh * 2) / 3) & !3).max(s1 + 4).min(dh);
                let mut split_dst = vec![0xDEAD_BEEFu32; dh * d_stride];
                r8_rotate_90_ccw_u32_band(&src, s_stride, sw, sh, &mut split_dst, d_stride, 0..s1);
                assert_eq!(
                    &split_dst[s1 * d_stride..],
                    &vec![0xDEAD_BEEFu32; (dh - s1) * d_stride][..],
                    "r8_rotate_90_ccw leaked past dst_y_range"
                );
                r8_rotate_90_ccw_u32_band(&src, s_stride, sw, sh, &mut split_dst, d_stride, s1..s2);
                if s2 < dh {
                    r8_rotate_90_ccw_u32_band(
                        &src,
                        s_stride,
                        sw,
                        sh,
                        &mut split_dst,
                        d_stride,
                        s2..dh,
                    );
                }
                assert_eq!(split_dst, want, "r8_rotate_90_ccw 3-way split {sw}x{sh}");
            }
        }

        // 2. rgb565_rotate_90_ccw_u32_band: scalar oracle, LE/BE agnosticism, full group laws,
        //    and 3-way uneven even-aligned split parity.
        let rgb_cases: &[(usize, usize, usize, usize)] = &[
            (2, 2, 0, 0),
            (4, 2, 1, 2),
            (2, 6, 2, 1),
            (6, 10, 1, 0),
            (34, 38, 2, 1),
            (64, 48, 0, 2),
            (80, 60, 1, 2),
        ];
        for &(sw, sh, s_pad, d_pad) in rgb_cases {
            let dw = sh;
            let dh = sw;
            let sw_u32 = sw / 2;
            let dw_u32 = dw / 2;
            let s_stride = sw_u32 + s_pad;
            let d_stride = dw_u32 + d_pad;

            let mut src = vec![0xCAFE_BABEu32; sh * s_stride];
            let mut src_px = vec![0u16; sw * sh];
            for y in 0..sh {
                for x in 0..sw {
                    let lo = ((x.wrapping_mul(37) ^ y.wrapping_mul(11)).wrapping_add(3)) as u8;
                    let hi = ((x.wrapping_mul(13) ^ y.wrapping_mul(83)).wrapping_add(149)) as u8;
                    src_px[y * sw + x] = u16::from_le_bytes([lo, hi]);
                }
                for wi in 0..sw_u32 {
                    let p0 = src_px[y * sw + wi * 2] as u32;
                    let p1 = src_px[y * sw + wi * 2 + 1] as u32;
                    src[y * s_stride + wi] = p0 | (p1 << 16);
                }
            }

            let mut want = vec![0xDEAD_BEEFu32; dh * d_stride];
            for dy in 0..dh {
                for wi in 0..dw_u32 {
                    let p0 = src_px[(wi * 2) * sw + (sw - 1 - dy)] as u32;
                    let p1 = src_px[(wi * 2 + 1) * sw + (sw - 1 - dy)] as u32;
                    want[dy * d_stride + wi] = p0 | (p1 << 16);
                }
            }

            let mut ccw = vec![0xDEAD_BEEFu32; dh * d_stride];
            rgb565_rotate_90_ccw_u32_band(&src, s_stride, sw, sh, &mut ccw, d_stride, 0..dh);
            assert_eq!(ccw, want, "rgb565_rotate_90_ccw_u32_band {sw}x{sh}");

            let mut cw_of_ccw = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_90_cw_u32_band(&ccw, d_stride, dw, dh, &mut cw_of_ccw, s_stride, 0..sh);
            assert_eq!(cw_of_ccw, src, "rgb565 cw(ccw(x)) == x {sw}x{sh}");

            let mut cw = vec![0xDEAD_BEEFu32; dh * d_stride];
            rgb565_rotate_90_cw_u32_band(&src, s_stride, sw, sh, &mut cw, d_stride, 0..dh);
            let mut ccw_of_cw = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_90_ccw_u32_band(&cw, d_stride, dw, dh, &mut ccw_of_cw, s_stride, 0..sh);
            assert_eq!(ccw_of_cw, src, "rgb565 ccw(cw(x)) == x {sw}x{sh}");

            let mut ccw2 = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_90_ccw_u32_band(&ccw, d_stride, dw, dh, &mut ccw2, s_stride, 0..sh);
            let mut want_rot180 = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_180_u32_band(&src, s_stride, sw, sh, &mut want_rot180, s_stride, 0..sh);
            assert_eq!(ccw2, want_rot180, "rgb565 ccw^2 == rot180 {sw}x{sh}");

            let mut ccw3 = vec![0xDEAD_BEEFu32; dh * d_stride];
            rgb565_rotate_90_ccw_u32_band(&ccw2, s_stride, sw, sh, &mut ccw3, d_stride, 0..dh);
            let mut ccw4 = vec![0xCAFE_BABEu32; sh * s_stride];
            rgb565_rotate_90_ccw_u32_band(&ccw3, d_stride, dw, dh, &mut ccw4, s_stride, 0..sh);
            assert_eq!(ccw4, src, "rgb565 ccw^4 == identity {sw}x{sh}");

            if dh >= 6 {
                let s1 = 2usize;
                let s2 = (((dh * 2) / 3) & !1).max(s1 + 2).min(dh);
                let mut split_dst = vec![0xDEAD_BEEFu32; dh * d_stride];
                rgb565_rotate_90_ccw_u32_band(
                    &src,
                    s_stride,
                    sw,
                    sh,
                    &mut split_dst,
                    d_stride,
                    0..s1,
                );
                assert_eq!(
                    &split_dst[s1 * d_stride..],
                    &vec![0xDEAD_BEEFu32; (dh - s1) * d_stride][..],
                    "rgb565_rotate_90_ccw leaked past dst_y_range"
                );
                rgb565_rotate_90_ccw_u32_band(
                    &src,
                    s_stride,
                    sw,
                    sh,
                    &mut split_dst,
                    d_stride,
                    s1..s2,
                );
                if s2 < dh {
                    rgb565_rotate_90_ccw_u32_band(
                        &src,
                        s_stride,
                        sw,
                        sh,
                        &mut split_dst,
                        d_stride,
                        s2..dh,
                    );
                }
                assert_eq!(
                    split_dst, want,
                    "rgb565_rotate_90_ccw 3-way split {sw}x{sh}"
                );
            }
        }

        // 3. Invalid inputs leave destination untouched.
        let ok = [0xFFFF_FFFFu32; 16];
        let sentinel = [0x9988_7766u32; 8];
        let mut dst = sentinel;
        r8_rotate_90_ccw_u32_band(&ok, 1, 0, 4, &mut dst, 1, 0..4);
        r8_rotate_90_ccw_u32_band(&ok, 2, 6, 4, &mut dst, 1, 0..4);
        r8_rotate_90_ccw_u32_band(&ok, 1, 4, 6, &mut dst, 2, 0..4);
        r8_rotate_90_ccw_u32_band(&ok, 2, 8, 4, &mut dst, 1, 2..6);
        r8_rotate_90_ccw_u32_band(&ok, 1, 4, 4, &mut dst, 1, 0..8);
        r8_rotate_90_ccw_u32_band(&ok[..2], 1, 4, 4, &mut dst, 1, 0..4);

        rgb565_rotate_90_ccw_u32_band(&ok, 2, 0, 2, &mut dst, 1, 0..2);
        rgb565_rotate_90_ccw_u32_band(&ok, 2, 3, 2, &mut dst, 1, 0..2);
        rgb565_rotate_90_ccw_u32_band(&ok, 2, 4, 3, &mut dst, 2, 0..4);
        rgb565_rotate_90_ccw_u32_band(&ok, 2, 4, 2, &mut dst, 1, 1..3);
        rgb565_rotate_90_ccw_u32_band(&ok, 2, 4, 2, &mut dst, 1, 0..6);
        rgb565_rotate_90_ccw_u32_band(&ok[..2], 2, 4, 2, &mut dst, 1, 0..4);
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn bitplane_morph_open_close_box_and_cross_match_oracles_laws_and_splits() {
        let scalar_morph = |bits: &[u32],
                            stride: usize,
                            w: usize,
                            h: usize,
                            kernel: MorphKernel,
                            dilate: bool|
         -> Vec<u32> {
            let row_words = w.div_ceil(32);
            let mut out = vec![0u32; h * row_words];
            let get = |x: usize, y: usize| -> bool {
                ((bits[y * stride + (x >> 5)] >> (x & 31)) & 1) != 0
            };
            for y in 0..h {
                let ym = y.saturating_sub(1);
                let yp = (y + 1).min(h - 1);
                for x in 0..w {
                    let xm = x.saturating_sub(1);
                    let xp = (x + 1).min(w - 1);
                    let val = match kernel {
                        MorphKernel::Box3x3 => {
                            let mut acc = !dilate;
                            for ny in [ym, y, yp] {
                                for nx in [xm, x, xp] {
                                    let b = get(nx, ny);
                                    acc = if dilate { acc | b } else { acc & b };
                                }
                            }
                            acc
                        }
                        MorphKernel::Cross3x3 => {
                            let pts = [get(x, ym), get(xm, y), get(x, y), get(xp, y), get(x, yp)];
                            if dilate {
                                pts.iter().any(|&b| b)
                            } else {
                                pts.iter().all(|&b| b)
                            }
                        }
                    };
                    if val {
                        out[y * row_words + (x >> 5)] |= 1u32 << (x & 31);
                    }
                }
            }
            out
        };

        let is_subset = |a: &[u32], b: &[u32], stride: usize, row_words: usize, h: usize| -> bool {
            for y in 0..h {
                for wi in 0..row_words {
                    let av = a[y * stride + wi];
                    let bv = b[y * stride + wi];
                    if (av & !bv) != 0 {
                        return false;
                    }
                }
            }
            true
        };

        let cases: &[(usize, usize, usize, usize)] = &[
            (1, 1, 0, 0),
            (2, 1, 1, 0),
            (1, 2, 0, 1),
            (2, 2, 1, 1),
            (3, 3, 0, 2),
            (7, 5, 2, 1),
            (31, 7, 1, 0),
            (32, 8, 0, 2),
            (33, 9, 2, 1),
            (63, 11, 1, 1),
            (64, 12, 0, 1),
            (65, 13, 2, 2),
            (97, 19, 1, 2),
        ];

        for &(w, h, s_pad, d_pad) in cases {
            let row_words = w.div_ceil(32);
            let s_stride = row_words + s_pad;
            let d_stride = row_words + d_pad;
            let last_bit = (w - 1) & 31;
            let tail_mask = u32::MAX >> (31 - last_bit);

            let mut src = vec![0xFFFF_FFFFu32; h * s_stride];
            let mut src_clean = vec![0u32; h * row_words];
            let mut rng = (w as u32).wrapping_mul(2654435761) ^ (h as u32).wrapping_mul(2246822519);
            for y in 0..h {
                for wi in 0..row_words {
                    rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    // Mix dense and sparser bit patterns so opening/closing produce rich outputs.
                    let word = rng & rng.rotate_left(7);
                    let clean = if wi + 1 == row_words {
                        word & tail_mask
                    } else {
                        word
                    };
                    src_clean[y * row_words + wi] = clean;
                    // Inject dirty upper padding bits into src on the final word.
                    src[y * s_stride + wi] = if wi + 1 == row_words {
                        clean | !tail_mask
                    } else {
                        clean
                    };
                }
            }

            let mut box_e_full = vec![0u32; h * row_words];
            let mut box_d_full = vec![0u32; h * row_words];
            let mut cross_e_full = vec![0u32; h * row_words];
            let mut cross_d_full = vec![0u32; h * row_words];

            for kernel in [MorphKernel::Box3x3, MorphKernel::Cross3x3] {
                let want_e = scalar_morph(&src, s_stride, w, h, kernel, false);
                let want_d = scalar_morph(&src, s_stride, w, h, kernel, true);
                let want_open = scalar_morph(&want_e, row_words, w, h, kernel, true);
                let want_close = scalar_morph(&want_d, row_words, w, h, kernel, false);

                let sentinel = 0xA5A5_5A5Au32;
                let mut got_e = vec![sentinel; h * d_stride];
                let mut got_d = vec![sentinel; h * d_stride];
                let mut got_open = vec![sentinel; h * d_stride];
                let mut got_close = vec![sentinel; h * d_stride];

                bitplane_morph_3x3_band(
                    &src,
                    s_stride,
                    w,
                    h,
                    kernel,
                    false,
                    &mut got_e,
                    d_stride,
                    0..h,
                );
                bitplane_morph_3x3_band(
                    &src,
                    s_stride,
                    w,
                    h,
                    kernel,
                    true,
                    &mut got_d,
                    d_stride,
                    0..h,
                );
                bitplane_open_3x3_band(&src, s_stride, w, h, kernel, &mut got_open, d_stride, 0..h);
                bitplane_close_3x3_band(
                    &src,
                    s_stride,
                    w,
                    h,
                    kernel,
                    &mut got_close,
                    d_stride,
                    0..h,
                );

                for y in 0..h {
                    let dr = y * d_stride..y * d_stride + row_words;
                    let wr = y * row_words..y * row_words + row_words;
                    assert_eq!(
                        &got_e[dr.clone()],
                        &want_e[wr.clone()],
                        "erode {kernel:?} {w}x{h} y={y}"
                    );
                    assert_eq!(
                        &got_d[dr.clone()],
                        &want_d[wr.clone()],
                        "dilate {kernel:?} {w}x{h} y={y}"
                    );
                    assert_eq!(
                        &got_open[dr.clone()],
                        &want_open[wr.clone()],
                        "open {kernel:?} {w}x{h} y={y}"
                    );
                    assert_eq!(
                        &got_close[dr], &want_close[wr],
                        "close {kernel:?} {w}x{h} y={y}"
                    );
                    // Padding words beyond row_words must be untouched.
                    for p in row_words..d_stride {
                        assert_eq!(got_e[y * d_stride + p], sentinel);
                        assert_eq!(got_d[y * d_stride + p], sentinel);
                        assert_eq!(got_open[y * d_stride + p], sentinel);
                        assert_eq!(got_close[y * d_stride + p], sentinel);
                    }
                    // Unused upper tail bits must be zeroed.
                    assert_eq!(got_e[y * d_stride + row_words - 1] & !tail_mask, 0);
                    assert_eq!(got_d[y * d_stride + row_words - 1] & !tail_mask, 0);
                    assert_eq!(got_open[y * d_stride + row_words - 1] & !tail_mask, 0);
                    assert_eq!(got_close[y * d_stride + row_words - 1] & !tail_mask, 0);
                }

                // Parity with existing Box3x3 bitplane_{erode,dilate}_3x3_band.
                if kernel == MorphKernel::Box3x3 {
                    let mut legacy_e = vec![0u32; h * row_words];
                    let mut legacy_d = vec![0u32; h * row_words];
                    bitplane_erode_3x3_band(&src, s_stride, w, h, &mut legacy_e, row_words, 0..h);
                    bitplane_dilate_3x3_band(&src, s_stride, w, h, &mut legacy_d, row_words, 0..h);
                    assert_eq!(legacy_e, want_e);
                    assert_eq!(legacy_d, want_d);
                    box_e_full.copy_from_slice(&want_e);
                    box_d_full.copy_from_slice(&want_d);
                } else {
                    cross_e_full.copy_from_slice(&want_e);
                    cross_d_full.copy_from_slice(&want_d);
                }

                // Algebraic laws:
                // 1) erode(X) <= open(X) <= X <= close(X) <= dilate(X)
                assert!(is_subset(&want_e, &want_open, row_words, row_words, h));
                assert!(is_subset(&want_open, &src_clean, row_words, row_words, h));
                assert!(is_subset(&src_clean, &want_close, row_words, row_words, h));
                assert!(is_subset(&want_close, &want_d, row_words, row_words, h));

                // 2) Idempotence: open(open(X)) == open(X), close(close(X)) == close(X).
                let mut open2 = vec![0u32; h * row_words];
                let mut close2 = vec![0u32; h * row_words];
                bitplane_open_3x3_band(
                    &want_open,
                    row_words,
                    w,
                    h,
                    kernel,
                    &mut open2,
                    row_words,
                    0..h,
                );
                bitplane_close_3x3_band(
                    &want_close,
                    row_words,
                    w,
                    h,
                    kernel,
                    &mut close2,
                    row_words,
                    0..h,
                );
                assert_eq!(open2, want_open, "open idempotence {kernel:?} {w}x{h}");
                assert_eq!(close2, want_close, "close idempotence {kernel:?} {w}x{h}");

                // 3) Monotonicity: A = src_clean & want_open <= B = src_clean | want_close.
                let mut sub_a = vec![0u32; h * row_words];
                let mut sup_b = vec![0u32; h * row_words];
                for i in 0..(h * row_words) {
                    sub_a[i] = src_clean[i] & want_open[i];
                    sup_b[i] = src_clean[i] | want_close[i];
                }
                let mut op_a = vec![0u32; h * row_words];
                let mut op_b = vec![0u32; h * row_words];
                bitplane_open_3x3_band(&sub_a, row_words, w, h, kernel, &mut op_a, row_words, 0..h);
                bitplane_open_3x3_band(&sup_b, row_words, w, h, kernel, &mut op_b, row_words, 0..h);
                assert!(
                    is_subset(&op_a, &op_b, row_words, row_words, h),
                    "open monotonicity"
                );
                bitplane_close_3x3_band(
                    &sub_a,
                    row_words,
                    w,
                    h,
                    kernel,
                    &mut op_a,
                    row_words,
                    0..h,
                );
                bitplane_close_3x3_band(
                    &sup_b,
                    row_words,
                    w,
                    h,
                    kernel,
                    &mut op_b,
                    row_words,
                    0..h,
                );
                assert!(
                    is_subset(&op_a, &op_b, row_words, row_words, h),
                    "close monotonicity"
                );

                // 4) 3-way uneven split parity for morph, open, and close.
                if h >= 3 {
                    let s1 = 1usize;
                    let s2 = ((h * 2) / 3).max(s1 + 1).min(h);
                    let mut sp_e = vec![sentinel; h * d_stride];
                    let mut sp_d = vec![sentinel; h * d_stride];
                    let mut sp_o = vec![sentinel; h * d_stride];
                    let mut sp_c = vec![sentinel; h * d_stride];

                    bitplane_morph_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        false,
                        &mut sp_e,
                        d_stride,
                        0..s1,
                    );
                    bitplane_morph_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        true,
                        &mut sp_d,
                        d_stride,
                        0..s1,
                    );
                    bitplane_open_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        &mut sp_o,
                        d_stride,
                        0..s1,
                    );
                    bitplane_close_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        &mut sp_c,
                        d_stride,
                        0..s1,
                    );
                    // Rows >= s1 untouched after first band.
                    assert_eq!(
                        &sp_o[s1 * d_stride..],
                        &vec![sentinel; (h - s1) * d_stride][..]
                    );

                    bitplane_morph_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        false,
                        &mut sp_e,
                        d_stride,
                        s1..s2,
                    );
                    bitplane_morph_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        true,
                        &mut sp_d,
                        d_stride,
                        s1..s2,
                    );
                    bitplane_open_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        &mut sp_o,
                        d_stride,
                        s1..s2,
                    );
                    bitplane_close_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        &mut sp_c,
                        d_stride,
                        s1..s2,
                    );
                    if s2 < h {
                        bitplane_morph_3x3_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            kernel,
                            false,
                            &mut sp_e,
                            d_stride,
                            s2..h,
                        );
                        bitplane_morph_3x3_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            kernel,
                            true,
                            &mut sp_d,
                            d_stride,
                            s2..h,
                        );
                        bitplane_open_3x3_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            kernel,
                            &mut sp_o,
                            d_stride,
                            s2..h,
                        );
                        bitplane_close_3x3_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            kernel,
                            &mut sp_c,
                            d_stride,
                            s2..h,
                        );
                    }
                    assert_eq!(sp_e, got_e, "morph erode 3-way split {kernel:?} {w}x{h}");
                    assert_eq!(sp_d, got_d, "morph dilate 3-way split {kernel:?} {w}x{h}");
                    assert_eq!(sp_o, got_open, "open 3-way split {kernel:?} {w}x{h}");
                    assert_eq!(sp_c, got_close, "close 3-way split {kernel:?} {w}x{h}");
                }
            }

            // Cross vs Box ordering: erode_box <= erode_cross <= X <= dilate_cross <= dilate_box.
            assert!(is_subset(
                &box_e_full,
                &cross_e_full,
                row_words,
                row_words,
                h
            ));
            assert!(is_subset(
                &cross_e_full,
                &src_clean,
                row_words,
                row_words,
                h
            ));
            assert!(is_subset(
                &src_clean,
                &cross_d_full,
                row_words,
                row_words,
                h
            ));
            assert!(is_subset(
                &cross_d_full,
                &box_d_full,
                row_words,
                row_words,
                h
            ));
        }

        // Invalid inputs leave destination untouched.
        let ok = [0xFFFF_FFFFu32; 8];
        let sentinel = [0x1357_2468u32; 4];
        let mut dst = sentinel;
        for kernel in [MorphKernel::Box3x3, MorphKernel::Cross3x3] {
            bitplane_morph_3x3_band(&ok, 1, 0, 2, kernel, false, &mut dst, 1, 0..2);
            bitplane_morph_3x3_band(&ok, 1, 32, 0, kernel, true, &mut dst, 1, 0..0);
            bitplane_morph_3x3_band(&ok, 1, 32, 2, kernel, false, &mut dst, 1, 0..3);
            bitplane_morph_3x3_band(&ok[..1], 1, 32, 2, kernel, true, &mut dst, 1, 0..2);

            bitplane_open_3x3_band(&ok, 1, 0, 2, kernel, &mut dst, 1, 0..2);
            bitplane_open_3x3_band(&ok, 1, 32, 2, kernel, &mut dst, 1, 0..3);
            bitplane_open_3x3_band(&ok[..1], 1, 32, 2, kernel, &mut dst, 1, 0..2);

            bitplane_close_3x3_band(&ok, 1, 0, 2, kernel, &mut dst, 1, 0..2);
            bitplane_close_3x3_band(&ok, 1, 32, 2, kernel, &mut dst, 1, 0..3);
            bitplane_close_3x3_band(&ok[..1], 1, 32, 2, kernel, &mut dst, 1, 0..2);
        }
        assert_eq!(dst, sentinel);
    }

    #[test]
    fn bitplane_boundary_3x3_matches_two_pass_identities_and_splits() {
        let cases: &[(usize, usize, usize, usize)] = &[
            (1, 1, 0, 0),
            (2, 1, 1, 0),
            (1, 2, 0, 1),
            (3, 3, 1, 1),
            (7, 5, 2, 1),
            (31, 7, 1, 0),
            (32, 8, 0, 2),
            (33, 9, 2, 1),
            (63, 11, 1, 1),
            (64, 12, 0, 1),
            (65, 13, 2, 2),
            (97, 19, 1, 2),
        ];

        for &(w, h, s_pad, d_pad) in cases {
            let row_words = w.div_ceil(32);
            let s_stride = row_words + s_pad;
            let d_stride = row_words + d_pad;
            let last_bit = (w - 1) & 31;
            let tail_mask = u32::MAX >> (31 - last_bit);

            let mut src = vec![0xFFFF_FFFFu32; h * s_stride];
            let mut src_clean = vec![0u32; h * row_words];
            let mut want_src_px = 0u32;
            let mut rng = (w as u32).wrapping_mul(2654435761) ^ (h as u32).wrapping_mul(2246822519);
            for y in 0..h {
                for wi in 0..row_words {
                    rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    let word = rng & rng.rotate_left(5);
                    let clean = if wi + 1 == row_words {
                        word & tail_mask
                    } else {
                        word
                    };
                    src_clean[y * row_words + wi] = clean;
                    want_src_px += clean.count_ones();
                    // Inject dirty upper tail bits in source.
                    src[y * s_stride + wi] = if wi + 1 == row_words {
                        clean | !tail_mask
                    } else {
                        clean
                    };
                }
            }

            let sentinel = 0x5A5A_A5A5u32;
            for kernel in [MorphKernel::Box3x3, MorphKernel::Cross3x3] {
                // Two-pass reference via bitplane_morph_3x3_band.
                let mut erode = vec![0u32; h * row_words];
                let mut dilate = vec![0u32; h * row_words];
                bitplane_morph_3x3_band(
                    &src,
                    s_stride,
                    w,
                    h,
                    kernel,
                    false,
                    &mut erode,
                    row_words,
                    0..h,
                );
                bitplane_morph_3x3_band(
                    &src,
                    s_stride,
                    w,
                    h,
                    kernel,
                    true,
                    &mut dilate,
                    row_words,
                    0..h,
                );

                let mut want_inner = vec![0u32; h * row_words];
                let mut want_outer = vec![0u32; h * row_words];
                let mut want_grad = vec![0u32; h * row_words];
                for i in 0..(h * row_words) {
                    want_inner[i] = src_clean[i] & !erode[i];
                    want_outer[i] = dilate[i] & !src_clean[i];
                    want_grad[i] = dilate[i] ^ erode[i];
                    // Algebraic identities: Gradient == Inner | Outer, Inner & Outer == 0.
                    assert_eq!(want_grad[i], want_inner[i] | want_outer[i]);
                    assert_eq!(want_inner[i] & want_outer[i], 0);
                }

                let modes = [
                    (BoundaryMode::Inner, &want_inner),
                    (BoundaryMode::Outer, &want_outer),
                    (BoundaryMode::Gradient, &want_grad),
                ];

                let mut got_inner_buf = vec![0u32; h * d_stride];
                let mut got_outer_buf = vec![0u32; h * d_stride];
                let mut got_grad_buf = vec![0u32; h * d_stride];

                for (mode, want_buf) in modes {
                    // Exact scalar summary oracle on want_buf.
                    let mut bnd_px = 0u32;
                    let mut fx = u32::MAX;
                    let mut lx = 0u32;
                    let mut fy = u32::MAX;
                    let mut ly = 0u32;
                    for y in 0..h {
                        for x in 0..w {
                            let bit = (want_buf[y * row_words + (x >> 5)] >> (x & 31)) & 1;
                            if bit != 0 {
                                bnd_px += 1;
                                if (x as u32) < fx {
                                    fx = x as u32;
                                }
                                if (x as u32) > lx {
                                    lx = x as u32;
                                }
                                if (y as u32) < fy {
                                    fy = y as u32;
                                }
                                if (y as u32) > ly {
                                    ly = y as u32;
                                }
                            }
                        }
                    }
                    let want_sum = BitplaneBoundarySummary {
                        boundary_pixels: bnd_px,
                        source_pixels: want_src_px,
                        first_x: fx,
                        last_x: lx,
                        first_y: fy,
                        last_y: ly,
                    };

                    let mut got = vec![sentinel; h * d_stride];
                    let got_sum = bitplane_boundary_3x3_band(
                        &src,
                        s_stride,
                        w,
                        h,
                        kernel,
                        mode,
                        &mut got,
                        d_stride,
                        0..h,
                    );
                    assert_eq!(got_sum, want_sum, "summary {kernel:?} {mode:?} {w}x{h}");
                    assert_eq!(got_sum.is_empty(), bnd_px == 0);

                    for y in 0..h {
                        assert_eq!(
                            &got[y * d_stride..y * d_stride + row_words],
                            &want_buf[y * row_words..y * row_words + row_words],
                            "bits {kernel:?} {mode:?} {w}x{h} y={y}"
                        );
                        for p in row_words..d_stride {
                            assert_eq!(got[y * d_stride + p], sentinel);
                        }
                        assert_eq!(got[y * d_stride + row_words - 1] & !tail_mask, 0);
                    }

                    match mode {
                        BoundaryMode::Inner => got_inner_buf.copy_from_slice(&got),
                        BoundaryMode::Outer => got_outer_buf.copy_from_slice(&got),
                        BoundaryMode::Gradient => got_grad_buf.copy_from_slice(&got),
                    }

                    // 3-way uneven split parity for both output bits and merged summary.
                    if h >= 3 {
                        let s1 = 1usize;
                        let s2 = if (h * 2) / 3 > s1 + 1 {
                            (h * 2) / 3
                        } else if s1 + 1 < h {
                            s1 + 1
                        } else {
                            h
                        };
                        let mut split_dst = vec![sentinel; h * d_stride];
                        let m0 = bitplane_boundary_3x3_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            kernel,
                            mode,
                            &mut split_dst,
                            d_stride,
                            0..s1,
                        );
                        assert_eq!(
                            &split_dst[s1 * d_stride..],
                            &vec![sentinel; (h - s1) * d_stride][..],
                            "boundary leaked past y_range"
                        );
                        let m1 = bitplane_boundary_3x3_band(
                            &src,
                            s_stride,
                            w,
                            h,
                            kernel,
                            mode,
                            &mut split_dst,
                            d_stride,
                            s1..s2,
                        );
                        let m2 = if s2 < h {
                            bitplane_boundary_3x3_band(
                                &src,
                                s_stride,
                                w,
                                h,
                                kernel,
                                mode,
                                &mut split_dst,
                                d_stride,
                                s2..h,
                            )
                        } else {
                            BitplaneBoundarySummary::empty()
                        };
                        assert_eq!(split_dst, got, "split bits {kernel:?} {mode:?} {w}x{h}");
                        let mut merged = m0;
                        merged.merge(m1);
                        let merged = merged.merged(m2);
                        assert_eq!(
                            merged, want_sum,
                            "split summary {kernel:?} {mode:?} {w}x{h}"
                        );
                    }
                }

                // Direct output identity check: Gradient == Inner | Outer, Inner & Outer == 0.
                for y in 0..h {
                    for wi in 0..row_words {
                        let idx = y * d_stride + wi;
                        assert_eq!(got_grad_buf[idx], got_inner_buf[idx] | got_outer_buf[idx]);
                        assert_eq!(got_inner_buf[idx] & got_outer_buf[idx], 0);
                    }
                }
            }
        }

        // Solid all-ones image: boundary_pixels == 0 (clamped border!), source_pixels == w*h,
        // associative merge preserves source_pixels even when all bands have zero boundary.
        let solid = vec![0xFFFF_FFFFu32; 6 * 2];
        let mut solid_out = vec![0x1234_5678u32; 6 * 2];
        let s_full = bitplane_boundary_3x3_band(
            &solid,
            2,
            40,
            6,
            MorphKernel::Box3x3,
            BoundaryMode::Gradient,
            &mut solid_out,
            2,
            0..6,
        );
        assert_eq!(s_full.boundary_pixels, 0);
        assert_eq!(s_full.source_pixels, 240);
        assert_eq!(s_full.first_x, u32::MAX);
        assert_eq!(s_full.last_x, 0);
        let sa = bitplane_boundary_3x3_band(
            &solid,
            2,
            40,
            6,
            MorphKernel::Box3x3,
            BoundaryMode::Gradient,
            &mut solid_out,
            2,
            0..2,
        );
        let sb = bitplane_boundary_3x3_band(
            &solid,
            2,
            40,
            6,
            MorphKernel::Box3x3,
            BoundaryMode::Gradient,
            &mut solid_out,
            2,
            2..6,
        );
        assert_eq!(sa.merged(sb), s_full);

        // Invalid inputs return empty summary and leave destination untouched.
        let ok = [0xFFFF_FFFFu32; 8];
        let sentinel = [0x2468_1357u32; 4];
        let mut dst = sentinel;
        assert_eq!(
            bitplane_boundary_3x3_band(
                &ok,
                1,
                0,
                2,
                MorphKernel::Box3x3,
                BoundaryMode::Inner,
                &mut dst,
                1,
                0..2
            ),
            BitplaneBoundarySummary::empty()
        );
        assert_eq!(
            bitplane_boundary_3x3_band(
                &ok,
                1,
                32,
                2,
                MorphKernel::Cross3x3,
                BoundaryMode::Outer,
                &mut dst,
                1,
                0..3
            ),
            BitplaneBoundarySummary::empty()
        );
        assert_eq!(
            bitplane_boundary_3x3_band(
                &ok[..1],
                1,
                32,
                2,
                MorphKernel::Box3x3,
                BoundaryMode::Gradient,
                &mut dst,
                1,
                0..2
            ),
            BitplaneBoundarySummary::empty()
        );
        assert_eq!(dst, sentinel);
    }
}
