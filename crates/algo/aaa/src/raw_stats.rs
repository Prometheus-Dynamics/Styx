//! Statistics from raw Bayer rows, for a frame path whose ISP gives none: rows are handed over as
//! a pass that already reads them goes (a copy into an ISP's input, a statistics pass of its own),
//! and every `row_step`-th quad row and `col_step`-th quad of it is counted.
//!
//! Each counted 2x2 quad gives one R, the mean of its two Gs and one B, black level removed and
//! normalised so full scale is `1.0` (see [`crate::stats`]). A quad with any sample at or above the
//! saturation level is left out of the colour zones and still counted in the luma zones and the
//! histogram, as [`crate::StatsAccumulator`] does. The sums are kept in integers in the samples'
//! own units and scaled once, in [`BayerStats::finish_into`].
//!
//! Every buffer is sized when the accumulator is made: a frame's rows, its reset and its
//! [`finish_into`](BayerStats::finish_into) a [`Statistics`] whose buffers have grown allocate
//! nothing.

use alloc::{vec, vec::Vec};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::stats::{ColourZone, LumaZone, Statistics, ZoneGrid};

/// The Bayer order of the rows: the colours of the top-left quad, row by row, or `Mono` for a
/// monochrome sensor with no colour filter array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum Cfa {
    /// R G / G B.
    Rggb,
    /// G R / B G.
    Grbg,
    /// G B / R G.
    Gbrg,
    /// B G / G R.
    Bggr,
    /// Monochrome (no colour filter array): all four samples in each 2x2 quad are equal-weight
    /// luma.
    Mono,
}

/// Channel indices: 0 red, 1 green, 2 blue (the tests' frames; the count's positions are fixed
/// per CFA in `BayerStats::add`).
#[cfg(test)]
const R: u8 = 0;
#[cfg(test)]
const G: u8 = 1;
#[cfg(test)]
const B: u8 = 2;

#[cfg(test)]
impl Cfa {
    /// The channel at each position of a quad: `[top left, top right, bottom left, bottom right]`.
    fn channels(self) -> [u8; 4] {
        match self {
            Cfa::Rggb => [R, G, G, B],
            Cfa::Grbg => [G, R, B, G],
            Cfa::Gbrg => [G, B, R, G],
            Cfa::Bggr => [B, G, G, R],
            Cfa::Mono => [G, G, G, G],
        }
    }
}

/// What a [`BayerStats`] counts and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BayerStatsConfig {
    /// Frame width and height, in pixels.
    pub width: u32,
    pub height: u32,
    /// The Bayer order.
    pub cfa: Cfa,
    /// Significant bits of the samples handed over (8, 10, 12 or 16), in the low bits.
    pub bits: u8,
    /// Colour and luma zones across and down.
    pub zones: (u32, u32),
    /// Histogram bins over normalised luma.
    pub bins: u32,
    /// Count every `row_step`-th quad row (1: every one).
    pub row_step: u32,
    /// Count every `col_step`-th quad of a counted row (1: every one).
    pub col_step: u32,
}

impl BayerStatsConfig {
    /// The back end's colour grid (32x32), a 128-bin histogram, and every other quad of every
    /// other quad row (a sixteenth of the pixels).
    pub fn new(width: u32, height: u32, cfa: Cfa, bits: u8) -> Self {
        Self {
            width,
            height,
            cfa,
            bits,
            zones: (32, 32),
            bins: 128,
            row_step: 2,
            col_step: 2,
        }
    }
}

/// Rec.601 luma weights of R, mean G and B, in 1/1024.
const LUMA_R: u32 = 306;
const LUMA_G: u32 = 601;
const LUMA_B: u32 = 117;

/// The accumulator. See the [module documentation](self).
#[derive(Debug, Clone)]
pub struct BayerStats {
    config: BayerStatsConfig,
    quad_rows: usize,
    /// The counted quads of a row, by zone column: `(first, end, zone column)` over counted-quad
    /// indices, in order.
    segments: Vec<(usize, usize, usize)>,
    /// Black level and saturation, in sample units.
    black: u32,
    saturation: u32,
    max: u32,
    /// Per zone: R, G (both greens) and B sums of unsaturated quads, black removed.
    rgb: Vec<[u64; 3]>,
    count: Vec<u32>,
    /// Per zone: luma sums (in 1/1024 of sample units, black removed) and quads, of every quad.
    luma: Vec<u64>,
    quads: Vec<u32>,
    histogram: Vec<u64>,
    /// The upper row of the quad row being read: the two samples of each counted quad only
    /// (indexed by counted quad), and its frame row.
    upper: Vec<[u16; 2]>,
    upper_y: Option<usize>,
}

/// A lower row and what its count needs, found once per row.
struct Quads<'a, S> {
    row: &'a [S],
    zone_row: usize,
    n: usize,
    step: usize,
    scale: u64,
    bins: u64,
}

/// The sums of a run of quads in one zone.
#[derive(Default)]
struct Run {
    rgb: [u64; 3],
    count: u32,
    luma: u64,
    quads: u32,
}

impl BayerStats {
    /// An accumulator for frames of `config`, with black level `black` in sample units.
    pub fn new(config: BayerStatsConfig, black: u32) -> Self {
        let mut config = config;
        config.zones.0 = config.zones.0.max(1);
        config.zones.1 = config.zones.1.max(1);
        config.bins = config.bins.max(1);
        config.row_step = config.row_step.max(1);
        config.col_step = config.col_step.max(1);
        config.bits = config.bits.clamp(1, 16);
        let quad_cols = (config.width / 2) as usize;
        let quad_rows = ((config.height / 2) as usize).max(1);
        let zones = (config.zones.0 * config.zones.1) as usize;
        let mut segments: Vec<(usize, usize, usize)> = Vec::new();
        for (i, qx) in (0..quad_cols).step_by(config.col_step as usize).enumerate() {
            let zx = qx * config.zones.0 as usize / quad_cols.max(1);
            match segments.last_mut() {
                Some(last) if last.2 == zx => last.1 = i + 1,
                _ => segments.push((i, i + 1, zx)),
            }
        }
        let max = (1u32 << config.bits) - 1;
        let mut stats = Self {
            config,
            quad_rows,
            segments,
            black: 0,
            saturation: max,
            max,
            rgb: vec![[0; 3]; zones],
            count: vec![0; zones],
            luma: vec![0; zones],
            quads: vec![0; zones],
            histogram: vec![0; config.bins as usize],
            upper: vec![[0; 2]; quad_cols.div_ceil(config.col_step as usize)],
            upper_y: None,
        };
        stats.set_black(black);
        stats
    }

    /// The configuration.
    pub fn config(&self) -> &BayerStatsConfig {
        &self.config
    }

    /// Sets the black level, in sample units, from the next row on. Saturation is 1/64 below
    /// full scale.
    pub fn set_black(&mut self, black: u32) {
        self.black = black.min(self.max.saturating_sub(1));
        self.saturation = self.max - (self.max >> 6);
    }

    /// Whether frame row `y` is in a counted quad row (the caller may skip handing it over).
    pub fn wants(&self, y: usize) -> bool {
        (y / 2).is_multiple_of(self.config.row_step as usize)
    }

    /// Clears the sums for a new frame.
    pub fn reset(&mut self) {
        self.rgb.fill([0; 3]);
        self.count.fill(0);
        self.luma.fill(0);
        self.quads.fill(0);
        self.histogram.fill(0);
        self.upper_y = None;
    }

    /// Hands over frame row `y`, its samples in the low `bits` bits. A row outside a counted quad
    /// row, or a lower row without its upper one, is ignored.
    pub fn add_row(&mut self, y: usize, row: &[u16]) {
        self.add(y, row);
    }

    /// [`BayerStats::add_row`] for 8-bit samples, read as they are: a pass over 8-bit Bayer
    /// hands its rows over with no widening copy. Counts exactly what `add_row` counts for the
    /// same samples widened.
    pub fn add_row_u8(&mut self, y: usize, row: &[u8]) {
        self.add(y, row);
    }

    fn add<S: Copy + Into<u32>>(&mut self, y: usize, row: &[S]) {
        if !self.wants(y) || y / 2 >= self.quad_rows {
            return;
        }
        let width = (self.config.width as usize).min(row.len());
        let step = self.config.col_step as usize;
        if y.is_multiple_of(2) {
            // Only the counted quads' samples: the lower row reads no others.
            let upper = &mut self.upper;
            let r = &row[..width];
            match step {
                1 => capture_upper_stride::<S, 2>(upper, r),
                2 => capture_upper_stride::<S, 4>(upper, r),
                4 => capture_upper_stride::<S, 8>(upper, r),
                _ => {
                    for (pair, chunk) in upper.iter_mut().zip(r.chunks(2 * step)) {
                        let [a, b, ..] = *chunk else {
                            break;
                        };
                        *pair = [a.into() as u16, b.into() as u16];
                    }
                }
            }
            self.upper_y = Some(y);
            return;
        }
        if self.upper_y != Some(y - 1) {
            return;
        }
        self.upper_y = None;
        let zy = (y / 2) * self.config.zones.1 as usize / self.quad_rows;
        let zone_row = zy * self.config.zones.0 as usize;
        let span = u64::from(self.max - self.black).max(1);
        let bins = self.histogram.len() as u64;
        // The histogram bin by a multiply and a shift, not a divide per quad: `y_sum * bins /
        // (1024 * span)`, one bin lower at most on a bin's edge. `y_sum` is at most 1024 * span
        // (26 bits at 16-bit samples) and `scale` at most 2^29, so the product fits.
        let scale = (bins << 32) / (1024 * span);
        // Counted quads whose two columns are in the row: quad `i` starts at column `2 * i * step`.
        let n = if width >= 2 {
            ((width - 2) / (2 * step) + 1).min(self.upper.len())
        } else {
            0
        };
        // Where R, the two Gs and B sit in a quad (`[top left, top right, bottom left, bottom
        // right]`), fixed per CFA at compile time: each quad adds fixed positions, with no add
        // into a channel chosen per sample and no index read at run time.
        let quads = Quads {
            row,
            zone_row,
            n,
            step,
            scale,
            bins,
        };
        match self.config.cfa {
            Cfa::Rggb => self.count::<S, false>(quads, 0),
            Cfa::Grbg => self.count::<S, false>(quads, 2),
            Cfa::Gbrg => self.count::<S, false>(quads, 1),
            Cfa::Bggr => self.count::<S, false>(quads, 3),
            Cfa::Mono => self.count::<S, true>(quads, 0),
        }
    }

    /// Counts a lower row's quads against the stored upper row. `cfa_swap` encodes the Bayer
    /// permutation into RGGB order (bit 0: swap upper/lower rows, bit 1: swap left/right columns).
    #[inline(never)]
    fn count<S: Copy + Into<u32>, const MONO: bool>(&mut self, q: Quads<'_, S>, cfa_swap: u8) {
        let (black, saturation) = (self.black, self.saturation);
        let Quads {
            row,
            zone_row,
            n,
            step,
            scale,
            bins,
        } = q;
        #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
        if !MONO
            && core::mem::size_of::<S>() == 1
            && (step == 1 || step == 2)
            && scale <= u32::MAX as u64
            && black <= 255
            && saturation <= 65535
            && !self.histogram.is_empty()
            && std::is_x86_feature_detected!("avx2")
        {
            // SAFETY: `size_of::<S>() == 1` ensures `S` is `u8`, `step` is 1 or 2, and AVX2 is supported.
            let bytes =
                unsafe { core::slice::from_raw_parts(row.as_ptr().cast::<u8>(), row.len()) };
            // SAFETY: preconditions match `count_u8_avx2`.
            unsafe {
                if step == 1 {
                    self.count_u8_avx2::<2>(bytes, zone_row, n, scale, cfa_swap);
                } else {
                    self.count_u8_avx2::<4>(bytes, zone_row, n, scale, cfa_swap);
                }
            }
            return;
        }
        for si in 0..self.segments.len() {
            let (first, end, zx) = self.segments[si];
            let end = end.min(n);
            if first >= end {
                break;
            }
            // A zone's run of quads, summed here and added to the zone once.
            let mut run = run_quads::<S, MONO>(
                &self.upper[first..end],
                &row[2 * first * step..],
                step,
                cfa_swap,
                (black, saturation, scale, bins),
                &mut self.histogram,
            );
            run.quads = (end - first) as u32;
            self.flush(zone_row + zx, &run);
        }
    }

    /// Adds a run of quads' sums to zone `z`.
    #[inline(always)]
    fn flush(&mut self, z: usize, run: &Run) {
        if run.quads == 0 {
            return;
        }
        let acc = &mut self.rgb[z];
        acc[0] += run.rgb[0];
        acc[1] += run.rgb[1];
        acc[2] += run.rgb[2];
        self.count[z] += run.count;
        self.luma[z] += run.luma;
        self.quads[z] += run.quads;
    }

    #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
    /// Counts all zone segments of a `u8` row with AVX2 constants and split histogram hoisted
    /// once per row (`!MONO`, `STRIDE` in `{2, 4}`).
    ///
    /// # Safety
    /// Caller must ensure `STRIDE` is 2 or 4, `scale <= u32::MAX as u64`, `self.black <= 255`,
    /// `self.saturation <= 65535`, `!self.histogram.is_empty()`, and AVX2 is supported.
    #[target_feature(enable = "avx2")]
    unsafe fn count_u8_avx2<const STRIDE: usize>(
        &mut self,
        row: &[u8],
        zone_row: usize,
        n: usize,
        scale: u64,
        cfa_swap: u8,
    ) {
        use core::arch::x86_64::*;

        let swap_rows = (cfa_swap & 1) != 0;
        let swap_cols = (cfa_swap & 2) != 0;
        let (black, saturation) = (self.black, self.saturation);
        let hist_len = self.histogram.len();
        let hist_last = hist_len - 1;
        let use_split = hist_len <= 64;
        let mut hist_b = [0u64; 64];

        let mask16 = _mm256_set1_epi32(0x0000_FFFF);
        let black16 = _mm256_set1_epi16(black as i16);
        let sat32 = _mm256_set1_epi32(saturation as i32);
        let scale32 = _mm256_set1_epi32(scale as i32);
        let hist_last32 = _mm256_set1_epi32(hist_last as i32);
        let c_luma_r = _mm256_set1_epi32(LUMA_R as i32);
        let c_luma_g = _mm256_set1_epi32(LUMA_G as i32);
        let c_luma_b = _mm256_set1_epi32(LUMA_B as i32);
        let zero = _mm256_setzero_si256();
        let shuf4 = _mm256_setr_epi8(
            0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1, 0, 1, 4, 5, 8, 9, 12, 13,
            -1, -1, -1, -1, -1, -1, -1, -1,
        );

        let step = STRIDE / 2;
        for si in 0..self.segments.len() {
            let (first, end, zx) = self.segments[si];
            let end = end.min(n);
            if first >= end {
                break;
            }
            let upper_seg = &self.upper[first..end];
            let row_seg = &row[2 * first * step..];
            let avail = upper_seg.len().min(row_seg.len() / STRIDE);
            let n8 = avail / 8;

            let mut run = Run::default();
            let mut v_r = _mm256_setzero_si256();
            let mut v_g = _mm256_setzero_si256();
            let mut v_b = _mm256_setzero_si256();
            let mut v_cnt = _mm256_setzero_si256();
            let mut v_luma = _mm256_setzero_si256();

            let u_ptr = upper_seg.as_ptr().cast::<u16>();
            let r_ptr = row_seg.as_ptr();
            for i in 0..n8 {
                // SAFETY: `i < n8` guarantees 16 `u16`s in `upper_seg` and `8 * STRIDE` bytes in `row_seg`.
                let (u_vec, l_vec) = unsafe {
                    let uv = _mm256_loadu_si256(u_ptr.add(i * 16).cast::<__m256i>());
                    let lv = if STRIDE == 2 {
                        let b = _mm_loadu_si128(r_ptr.add(i * 16).cast::<__m128i>());
                        _mm256_cvtepu8_epi16(b)
                    } else {
                        let raw = _mm256_loadu_si256(r_ptr.add(i * 32).cast::<__m256i>());
                        let packed = _mm256_shuffle_epi8(raw, shuf4);
                        let merged = _mm256_permute4x64_epi64::<0xD8>(packed);
                        _mm256_cvtepu8_epi16(_mm256_castsi256_si128(merged))
                    };
                    (uv, lv)
                };

                let m2 = _mm256_max_epu16(u_vec, l_vec);
                let m4 = _mm256_max_epu16(m2, _mm256_srli_epi32::<16>(m2));
                let unclipped = _mm256_cmpgt_epi32(sat32, _mm256_and_si256(m4, mask16));

                let mut u_sub = _mm256_subs_epu16(u_vec, black16);
                let mut l_sub = _mm256_subs_epu16(l_vec, black16);
                if swap_rows {
                    core::mem::swap(&mut u_sub, &mut l_sub);
                }
                if swap_cols {
                    u_sub = _mm256_or_si256(
                        _mm256_slli_epi32::<16>(u_sub),
                        _mm256_srli_epi32::<16>(u_sub),
                    );
                    l_sub = _mm256_or_si256(
                        _mm256_slli_epi32::<16>(l_sub),
                        _mm256_srli_epi32::<16>(l_sub),
                    );
                }
                let c0 = _mm256_and_si256(u_sub, mask16);
                let c1 = _mm256_add_epi32(
                    _mm256_srli_epi32::<16>(u_sub),
                    _mm256_and_si256(l_sub, mask16),
                );
                let c2 = _mm256_srli_epi32::<16>(l_sub);

                let term_r = _mm256_mullo_epi32(c0, c_luma_r);
                let term_g = _mm256_srli_epi32::<1>(_mm256_mullo_epi32(c1, c_luma_g));
                let term_b = _mm256_mullo_epi32(c2, c_luma_b);
                let y_sum = _mm256_add_epi32(_mm256_add_epi32(term_r, term_g), term_b);

                let y_lo64 = _mm256_unpacklo_epi32(y_sum, zero);
                let y_hi64 = _mm256_unpackhi_epi32(y_sum, zero);
                v_luma = _mm256_add_epi64(v_luma, _mm256_add_epi64(y_lo64, y_hi64));

                let b_even = _mm256_srli_epi64::<32>(_mm256_mul_epu32(y_sum, scale32));
                let b_odd = _mm256_mul_epu32(_mm256_srli_epi64::<32>(y_sum), scale32);
                let bins_v =
                    _mm256_min_epu32(_mm256_blend_epi32::<0xAA>(b_even, b_odd), hist_last32);

                let mut bins_arr = [0u32; 8];
                // SAFETY: `bins_arr` is 32 bytes on the stack.
                unsafe { _mm256_storeu_si256(bins_arr.as_mut_ptr().cast::<__m256i>(), bins_v) };
                if use_split {
                    self.histogram[bins_arr[0] as usize] += 1;
                    hist_b[bins_arr[1] as usize] += 1;
                    self.histogram[bins_arr[2] as usize] += 1;
                    hist_b[bins_arr[3] as usize] += 1;
                    self.histogram[bins_arr[4] as usize] += 1;
                    hist_b[bins_arr[5] as usize] += 1;
                    self.histogram[bins_arr[6] as usize] += 1;
                    hist_b[bins_arr[7] as usize] += 1;
                } else {
                    for &b in &bins_arr {
                        self.histogram[b as usize] += 1;
                    }
                }

                v_r = _mm256_add_epi32(v_r, _mm256_and_si256(c0, unclipped));
                v_g = _mm256_add_epi32(v_g, _mm256_and_si256(c1, unclipped));
                v_b = _mm256_add_epi32(v_b, _mm256_and_si256(c2, unclipped));
                v_cnt = _mm256_sub_epi32(v_cnt, unclipped);
            }

            if n8 > 0 {
                let hsum_u32 = |v: __m256i| -> u64 {
                    let mut a = [0u32; 8];
                    // SAFETY: `a` is 32 bytes on the stack.
                    unsafe { _mm256_storeu_si256(a.as_mut_ptr().cast::<__m256i>(), v) };
                    u64::from(a[0])
                        + u64::from(a[1])
                        + u64::from(a[2])
                        + u64::from(a[3])
                        + u64::from(a[4])
                        + u64::from(a[5])
                        + u64::from(a[6])
                        + u64::from(a[7])
                };
                let mut l_arr = [0u64; 4];
                // SAFETY: `l_arr` is 32 bytes on the stack.
                unsafe { _mm256_storeu_si256(l_arr.as_mut_ptr().cast::<__m256i>(), v_luma) };
                run.luma += l_arr[0] + l_arr[1] + l_arr[2] + l_arr[3];
                run.rgb[0] += hsum_u32(v_r);
                run.rgb[1] += hsum_u32(v_g);
                run.rgb[2] += hsum_u32(v_b);
                run.count += hsum_u32(v_cnt) as u32;
            }

            let done = n8 * 8;
            let (chunks, rem) = row_seg[done * STRIDE..].as_chunks::<STRIDE>();
            let n_chunks = upper_seg[done..].len().min(chunks.len());
            for (&[u0, u1], chunk) in upper_seg[done..done + n_chunks]
                .iter()
                .zip(&chunks[..n_chunks])
            {
                let s = [
                    u32::from(u0),
                    u32::from(u1),
                    u32::from(chunk[0]),
                    u32::from(chunk[1]),
                ];
                accum_quad::<false>(
                    s,
                    cfa_swap,
                    black,
                    saturation,
                    scale,
                    hist_last,
                    &mut run,
                    &mut self.histogram,
                );
            }
            if done + n_chunks < upper_seg.len()
                && let [b0, b1, ..] = *rem
            {
                let [u0, u1] = upper_seg[done + n_chunks];
                let s = [u32::from(u0), u32::from(u1), u32::from(b0), u32::from(b1)];
                accum_quad::<false>(
                    s,
                    cfa_swap,
                    black,
                    saturation,
                    scale,
                    hist_last,
                    &mut run,
                    &mut self.histogram,
                );
            }
            run.quads = (end - first) as u32;
            self.flush(zone_row + zx, &run);
        }

        if use_split {
            for (dst, &src) in self.histogram.iter_mut().zip(&hist_b[..hist_len]) {
                *dst += src;
            }
        }
    }

    /// Quads counted in the frame so far (each once, saturated or not).
    pub fn quads(&self) -> u64 {
        self.quads.iter().map(|&q| u64::from(q)).sum()
    }

    /// The frame's statistics, written into `out` (its buffers reused): colour and luma zones,
    /// the histogram, no focus figures, taken before white balance and lens shading.
    pub fn finish_into(&self, out: &mut Statistics) {
        let (w, h) = self.config.zones;
        let span = f64::from(self.max - self.black).max(1.0);
        let inv_span = 1.0 / span;
        let inv_2span = 0.5 / span;
        let inv_y_span = 1.0 / (1024.0 * span);
        out.colour.width = w;
        out.colour.height = h;
        out.colour.zones.clear();
        out.colour
            .zones
            .extend(self.rgb.iter().zip(&self.count).map(|(s, &n)| ColourZone {
                r: s[0] as f64 * inv_span,
                g: s[1] as f64 * inv_2span,
                b: s[2] as f64 * inv_span,
                counted: n,
            }));
        let luma = out.luma.get_or_insert_with(|| ZoneGrid::new(0, 0));
        luma.width = w;
        luma.height = h;
        luma.zones.clear();
        luma.zones
            .extend(self.luma.iter().zip(&self.quads).map(|(&y, &n)| LumaZone {
                y: y as f64 * inv_y_span,
                counted: n,
            }));
        out.histogram.set_bins(self.histogram.iter().copied());
        out.focus = None;
        out.pdaf = None;
        out.before_wb = true;
        out.before_lsc = true;
    }
}

#[inline(always)]
fn capture_upper_stride<S: Copy + Into<u32>, const STRIDE: usize>(
    upper: &mut [[u16; 2]],
    row: &[S],
) {
    #[cfg(all(feature = "std-core", target_arch = "x86_64"))]
    if core::mem::size_of::<S>() == 1
        && (STRIDE == 2 || STRIDE == 4)
        && std::is_x86_feature_detected!("avx2")
    {
        // SAFETY: `size_of::<S>() == 1` ensures `S` is `u8`-sized (this helper is only called
        // with `u8` or `u16`), `row` is valid for `row.len()` bytes, and AVX2 was checked.
        let done = unsafe {
            let bytes = core::slice::from_raw_parts(row.as_ptr().cast::<u8>(), row.len());
            capture_upper_u8_avx2::<STRIDE>(upper, bytes)
        };
        let rest_upper = &mut upper[done..];
        let (rest_chunks, rem) = row[done * STRIDE..].as_chunks::<STRIDE>();
        let rest_n = rest_upper.len().min(rest_chunks.len());
        for (pair, chunk) in rest_upper[..rest_n].iter_mut().zip(&rest_chunks[..rest_n]) {
            *pair = [chunk[0].into() as u16, chunk[1].into() as u16];
        }
        if rest_n < rest_upper.len()
            && let [a, b, ..] = *rem
        {
            rest_upper[rest_n] = [a.into() as u16, b.into() as u16];
        }
        return;
    }
    let (chunks, rem) = row.as_chunks::<STRIDE>();
    let n = upper.len().min(chunks.len());
    let (u4, u_tail) = upper[..n].as_chunks_mut::<4>();
    let (c4, c_tail) = chunks[..n].as_chunks::<4>();
    for (u_grp, c_grp) in u4.iter_mut().zip(c4) {
        *u_grp = [
            [c_grp[0][0].into() as u16, c_grp[0][1].into() as u16],
            [c_grp[1][0].into() as u16, c_grp[1][1].into() as u16],
            [c_grp[2][0].into() as u16, c_grp[2][1].into() as u16],
            [c_grp[3][0].into() as u16, c_grp[3][1].into() as u16],
        ];
    }
    for (pair, chunk) in u_tail.iter_mut().zip(c_tail) {
        *pair = [chunk[0].into() as u16, chunk[1].into() as u16];
    }
    if n < upper.len()
        && let [a, b, ..] = *rem
    {
        upper[n] = [a.into() as u16, b.into() as u16];
    }
}

#[cfg(all(feature = "std-core", target_arch = "x86_64"))]
/// Widens 8 upper-row quad pairs per iteration from `u8` into `[[u16; 2]]` (`STRIDE` is 2 or 4).
///
/// # Safety
/// Caller must ensure `STRIDE` is 2 or 4 and AVX2 is supported on the current CPU.
#[target_feature(enable = "avx2")]
unsafe fn capture_upper_u8_avx2<const STRIDE: usize>(
    upper: &mut [[u16; 2]],
    row: &[u8],
) -> usize {
    use core::arch::x86_64::*;

    let n = upper.len().min(row.len() / STRIDE);
    let n8 = n / 8;
    let out_ptr = upper.as_mut_ptr().cast::<u16>();
    let in_ptr = row.as_ptr();
    if STRIDE == 2 {
        for i in 0..n8 {
            // SAFETY: `i < n / 8` guarantees `in_ptr + i*16 .. +16` and `out_ptr + i*16 .. +16`
            // lie within `row` and `upper`.
            unsafe {
                let b = _mm_loadu_si128(in_ptr.add(i * 16).cast::<__m128i>());
                let w = _mm256_cvtepu8_epi16(b);
                _mm256_storeu_si256(out_ptr.add(i * 16).cast::<__m256i>(), w);
            }
        }
    } else {
        let shuf = _mm256_setr_epi8(
            0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1, 0, 1, 4, 5, 8, 9, 12, 13,
            -1, -1, -1, -1, -1, -1, -1, -1,
        );
        for i in 0..n8 {
            // SAFETY: `STRIDE == 4` and `i < n / 8` guarantee 32 bytes in `row` and 16 `u16`s in `upper`.
            unsafe {
                let raw = _mm256_loadu_si256(in_ptr.add(i * 32).cast::<__m256i>());
                let packed = _mm256_shuffle_epi8(raw, shuf);
                let merged = _mm256_permute4x64_epi64::<0xD8>(packed);
                let w = _mm256_cvtepu8_epi16(_mm256_castsi256_si128(merged));
                _mm256_storeu_si256(out_ptr.add(i * 16).cast::<__m256i>(), w);
            }
        }
    }
    n8 * 8
}

/// Sums one zone's run of quads: `upper` holds their upper rows' samples, `row` the lower row
/// from the first quad's column on. A free function over slices, so the histogram's stores are
/// known not to move the slices the loop reads (through `&mut self` every field is reloaded).
#[inline(always)]
fn run_quads<S: Copy + Into<u32>, const MONO: bool>(
    upper: &[[u16; 2]],
    row: &[S],
    step: usize,
    cfa_swap: u8,
    params: (u32, u32, u64, u64),
    histogram: &mut [u64],
) -> Run {
    match step {
        1 => run_quads_stride::<S, MONO, 2>(upper, row, cfa_swap, params, histogram),
        2 => run_quads_stride::<S, MONO, 4>(upper, row, cfa_swap, params, histogram),
        4 => run_quads_stride::<S, MONO, 8>(upper, row, cfa_swap, params, histogram),
        _ => run_quads_var::<S, MONO>(upper, row, step, cfa_swap, params, histogram),
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn accum_quad<const MONO: bool>(
    mut s: [u32; 4],
    cfa_swap: u8,
    black: u32,
    saturation: u32,
    scale: u64,
    hist_last: usize,
    run: &mut Run,
    histogram: &mut [u64],
) {
    let unclipped = s[0].max(s[1]).max(s[2]).max(s[3]) < saturation;
    let mask = u64::from(unclipped).wrapping_neg();
    if MONO {
        let sum4 = s[0].saturating_sub(black)
            + s[1].saturating_sub(black)
            + s[2].saturating_sub(black)
            + s[3].saturating_sub(black);
        let y_sum = sum4 << 8;
        run.luma += u64::from(y_sum);
        let bin = (((u64::from(y_sum) * scale) >> 32) as usize).min(hist_last);
        histogram[bin] += 1;
        let q = (sum4 + 2) >> 2;
        run.rgb[0] += u64::from(q) & mask;
        run.rgb[1] += u64::from((sum4 + 1) >> 1) & mask;
        run.rgb[2] += u64::from(q) & mask;
        run.count += u32::from(unclipped);
    } else {
        if (cfa_swap & 1) != 0 {
            s.swap(0, 2);
            s.swap(1, 3);
        }
        if (cfa_swap & 2) != 0 {
            s.swap(0, 1);
            s.swap(2, 3);
        }
        let c0 = s[0].saturating_sub(black);
        let c1 = s[1].saturating_sub(black) + s[2].saturating_sub(black);
        let c2 = s[3].saturating_sub(black);
        let y_sum = LUMA_R * c0 + ((LUMA_G * c1) >> 1) + LUMA_B * c2;
        run.luma += u64::from(y_sum);
        let bin = (((u64::from(y_sum) * scale) >> 32) as usize).min(hist_last);
        histogram[bin] += 1;
        run.rgb[0] += u64::from(c0) & mask;
        run.rgb[1] += u64::from(c1) & mask;
        run.rgb[2] += u64::from(c2) & mask;
        run.count += u32::from(unclipped);
    }
}

/// Compile-time-stride quad loop (`STRIDE == 2 * step`): chunking `row` by `STRIDE` eliminates
/// per-quad bounds checks on `row` and keeps the pixel stride constant, while clamping `bin`
/// against `histogram.len() - 1` eliminates the per-quad histogram bounds check.
#[inline(always)]
fn run_quads_stride<S: Copy + Into<u32>, const MONO: bool, const STRIDE: usize>(
    upper: &[[u16; 2]],
    row: &[S],
    cfa_swap: u8,
    (black, saturation, scale, _bins): (u32, u32, u64, u64),
    histogram: &mut [u64],
) -> Run {
    let mut run = Run::default();
    let Some(hist_last) = histogram.len().checked_sub(1) else {
        return run;
    };
    let (chunks, rem) = row.as_chunks::<STRIDE>();
    let n_chunks = upper.len().min(chunks.len());
    let (u4, u_tail) = upper[..n_chunks].as_chunks::<4>();
    let (c4, c_tail) = chunks[..n_chunks].as_chunks::<4>();
    for (u_grp, c_grp) in u4.iter().zip(c4) {
        let s0 = [
            u32::from(u_grp[0][0]),
            u32::from(u_grp[0][1]),
            c_grp[0][0].into(),
            c_grp[0][1].into(),
        ];
        let s1 = [
            u32::from(u_grp[1][0]),
            u32::from(u_grp[1][1]),
            c_grp[1][0].into(),
            c_grp[1][1].into(),
        ];
        let s2 = [
            u32::from(u_grp[2][0]),
            u32::from(u_grp[2][1]),
            c_grp[2][0].into(),
            c_grp[2][1].into(),
        ];
        let s3 = [
            u32::from(u_grp[3][0]),
            u32::from(u_grp[3][1]),
            c_grp[3][0].into(),
            c_grp[3][1].into(),
        ];
        accum_quad::<MONO>(
            s0, cfa_swap, black, saturation, scale, hist_last, &mut run, histogram,
        );
        accum_quad::<MONO>(
            s1, cfa_swap, black, saturation, scale, hist_last, &mut run, histogram,
        );
        accum_quad::<MONO>(
            s2, cfa_swap, black, saturation, scale, hist_last, &mut run, histogram,
        );
        accum_quad::<MONO>(
            s3, cfa_swap, black, saturation, scale, hist_last, &mut run, histogram,
        );
    }
    for (&[u0, u1], chunk) in u_tail.iter().zip(c_tail) {
        let s = [
            u32::from(u0),
            u32::from(u1),
            chunk[0].into(),
            chunk[1].into(),
        ];
        accum_quad::<MONO>(
            s, cfa_swap, black, saturation, scale, hist_last, &mut run, histogram,
        );
    }
    // Tail quad when `row.len()` is shorter than `n * STRIDE` (e.g. only the final 2 pixels exist).
    if n_chunks < upper.len()
        && let [b0, b1, ..] = *rem
    {
        let [u0, u1] = upper[n_chunks];
        let s = [u32::from(u0), u32::from(u1), b0.into(), b1.into()];
        accum_quad::<MONO>(
            s, cfa_swap, black, saturation, scale, hist_last, &mut run, histogram,
        );
    }
    run
}

#[inline(always)]
fn run_quads_var<S: Copy + Into<u32>, const MONO: bool>(
    upper: &[[u16; 2]],
    row: &[S],
    step: usize,
    cfa_swap: u8,
    (black, saturation, scale, _bins): (u32, u32, u64, u64),
    histogram: &mut [u64],
) -> Run {
    let mut run = Run::default();
    let Some(hist_last) = histogram.len().checked_sub(1) else {
        return run;
    };
    for (&[u0, u1], chunk) in upper.iter().zip(row.chunks(2 * step)) {
        let [b0, b1, ..] = *chunk else {
            break;
        };
        let s = [u32::from(u0), u32::from(u1), b0.into(), b1.into()];
        accum_quad::<MONO>(
            s, cfa_swap, black, saturation, scale, hist_last, &mut run, histogram,
        );
    }
    run
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flat frame: every R, G and B sample at its own value.
    fn flat(config: BayerStatsConfig, black: u32, rgb: [u16; 3]) -> Statistics {
        let ch = config.cfa.channels();
        let mut stats = BayerStats::new(config, black);
        let w = config.width as usize;
        let mut row = vec![0u16; w];
        for y in 0..config.height as usize {
            for (x, v) in row.iter_mut().enumerate() {
                *v = rgb[ch[(y % 2) * 2 + x % 2] as usize];
            }
            if stats.wants(y) {
                stats.add_row(y, &row);
            }
        }
        let mut out = Statistics::new(ZoneGrid::new(0, 0), None, Default::default(), None);
        stats.finish_into(&mut out);
        out
    }

    #[test]
    fn a_flat_frame_gives_its_levels_less_black_in_every_zone_for_every_order() {
        for cfa in [Cfa::Rggb, Cfa::Grbg, Cfa::Gbrg, Cfa::Bggr] {
            let mut config = BayerStatsConfig::new(64, 48, cfa, 10);
            config.zones = (4, 3);
            let s = flat(config, 64, [64 + 480, 64 + 240, 64 + 96]);
            assert_eq!((s.colour.width, s.colour.height), (4, 3));
            for z in &s.colour.zones {
                assert!(z.counted > 0, "{cfa:?}");
                let (r, g, b) = z.mean();
                let span = 1023.0 - 64.0;
                assert!((r - 480.0 / span).abs() < 1e-9, "{cfa:?} r {r}");
                assert!((g - 240.0 / span).abs() < 1e-9, "{cfa:?} g {g}");
                assert!((b - 96.0 / span).abs() < 1e-9, "{cfa:?} b {b}");
            }
            let y = crate::stats::rec601(480.0, 240.0, 96.0) / (1023.0 - 64.0);
            assert!(
                (s.mean_luma() - y).abs() < 2e-3,
                "{cfa:?} {}",
                s.mean_luma()
            );
        }
    }

    #[test]
    fn a_sixteenth_of_the_quads_is_counted_by_default() {
        let config = BayerStatsConfig::new(64, 64, Cfa::Rggb, 10);
        let s = flat(config, 0, [100, 100, 100]);
        // 32x32 quads; every other quad of every other quad row.
        assert_eq!(s.histogram.total(), 16 * 16);
    }

    #[test]
    fn saturated_quads_leave_the_colour_zones_and_stay_in_luma_and_the_histogram() {
        let mut config = BayerStatsConfig::new(8, 8, Cfa::Rggb, 10);
        config.zones = (1, 1);
        (config.row_step, config.col_step) = (1, 1);
        let s = flat(config, 0, [1023, 100, 100]);
        assert_eq!(s.colour.zones[0].counted, 0);
        assert_eq!(s.luma.as_ref().expect("luma").zones[0].counted, 16);
        assert_eq!(s.histogram.total(), 16);
    }

    #[test]
    fn a_lower_row_without_its_upper_row_counts_nothing_and_reset_clears() {
        let mut config = BayerStatsConfig::new(8, 4, Cfa::Rggb, 8);
        config.zones = (1, 1);
        (config.row_step, config.col_step) = (1, 1);
        let mut stats = BayerStats::new(config, 0);
        stats.add_row(1, &[10; 8]);
        assert_eq!(stats.quads(), 0);
        stats.add_row(0, &[10; 8]);
        stats.add_row(1, &[10; 8]);
        assert_eq!(stats.quads(), 4);
        stats.reset();
        assert_eq!(stats.quads(), 0);
    }

    /// 8-bit rows counted as they are give exactly the statistics of the same rows widened, for
    /// every order and sampling, with clipped samples and a width that is not a whole number of
    /// counted quads.
    #[test]
    fn bytes_count_as_the_same_samples_widened() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for cfa in [Cfa::Rggb, Cfa::Grbg, Cfa::Gbrg, Cfa::Bggr, Cfa::Mono] {
            for (rows, cols) in [(1, 1), (2, 2), (4, 2), (3, 5)] {
                let mut config = BayerStatsConfig::new(70, 22, cfa, 8);
                (config.row_step, config.col_step) = (rows, cols);
                config.zones = (5, 3);
                config.bins = 16;
                let (mut narrow, mut wide) =
                    (BayerStats::new(config, 16), BayerStats::new(config, 16));
                let mut bytes = vec![0u8; 70];
                for y in 0..22 {
                    bytes.iter_mut().for_each(|b| *b = next());
                    let widened: Vec<u16> = bytes.iter().map(|&b| u16::from(b)).collect();
                    narrow.add_row_u8(y, &bytes);
                    wide.add_row(y, &widened);
                }
                let mut a = Statistics::new(ZoneGrid::new(0, 0), None, Default::default(), None);
                let mut b = Statistics::new(ZoneGrid::new(0, 0), None, Default::default(), None);
                narrow.finish_into(&mut a);
                wide.finish_into(&mut b);
                assert!(narrow.quads() > 0, "{cfa:?} {rows}x{cols}");
                assert_eq!(a, b, "{cfa:?} {rows}x{cols}");
            }
        }
    }

    #[test]
    fn finishing_into_grown_statistics_reuses_their_buffers() {
        let config = BayerStatsConfig::new(64, 64, Cfa::Rggb, 10);
        let mut stats = BayerStats::new(config, 0);
        let mut out = Statistics::new(ZoneGrid::new(0, 0), None, Default::default(), None);
        stats.finish_into(&mut out);
        let ptr = out.colour.zones.as_ptr();
        stats.reset();
        stats.add_row(0, &[5; 64]);
        stats.add_row(1, &[5; 64]);
        stats.finish_into(&mut out);
        assert_eq!(out.colour.zones.as_ptr(), ptr);
    }

    #[test]
    fn mono_counts_equal_weight_luma_and_neutral_channels() {
        let mut config = BayerStatsConfig::new(32, 32, Cfa::Mono, 10);
        config.zones = (2, 2);
        config.row_step = 1;
        config.col_step = 1;
        let mut stats = BayerStats::new(config, 64);
        // Alternating pattern inside each 2x2 quad: [64+100, 64+200] / [64+300, 64+400] -> mean 250.
        let mut top = vec![0u16; 32];
        let mut bot = vec![0u16; 32];
        for x in 0..32 {
            top[x] = if x % 2 == 0 { 64 + 100 } else { 64 + 200 };
            bot[x] = if x % 2 == 0 { 64 + 300 } else { 64 + 400 };
        }
        for y in 0..32 {
            stats.add_row(y, if y % 2 == 0 { &top } else { &bot });
        }
        let mut out = Statistics::new(ZoneGrid::new(0, 0), None, Default::default(), None);
        stats.finish_into(&mut out);
        let want = 250.0 / (1023.0 - 64.0);
        for z in &out.colour.zones {
            assert!(z.counted > 0);
            let (r, g, b) = z.mean();
            assert!((r - want).abs() < 1e-9, "r={r} want={want}");
            assert!((g - want).abs() < 1e-9, "g={g} want={want}");
            assert!((b - want).abs() < 1e-9, "b={b} want={want}");
        }
        for z in &out.luma.as_ref().unwrap().zones {
            let y = z.y / f64::from(z.counted);
            assert!((y - want).abs() < 1e-9, "y={y} want={want}");
        }
    }
}
