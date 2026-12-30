//! The row loop: a worker turns a band of output rows into pixels, keeping a small ring of
//! front-end rows (unpacked, black level, gains, lens shading) around the current row.

use alloc::{vec, vec::Vec};

use crate::format::RawPacking;
use crate::output::{OutputBuffers, Scale};
use crate::params::Demosaic;
use crate::prepare::{Arith, IntPrep, Prepared};
use crate::simd::half::{self, Chroma, ColourOut};
use crate::simd::{self, RowKind};
use crate::stats::StatsAccum;

/// Samples of padding on each side of a front row (reflected neighbours for the 5x5 filters).
const PAD: usize = 2;
/// Front rows kept: more than the 5-row window, so a window never evicts itself.
const SLOTS: usize = 8;

/// The raw input frame.
pub(crate) struct Source<'a> {
    pub data: &'a [u8],
    pub stride: usize,
    pub packing: RawPacking,
    /// True when the input mapping is uncached / write-combined (e.g. `dma_alloc_coherent`),
    /// so each row is staged once sequentially into L1 before unpacking.
    pub uncached: bool,
}

/// Which part of the frame a call makes, and how: output pixel `(0, 0)` and the mosaic around
/// it. Origins are even (so the Bayer phase is the frame's) and the front end's columns start on
/// a multiple of 4 (a whole packed group of every packing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Geom {
    pub sample: Sample,
    /// The mosaic column and row of output pixel `(0, 0)` (its quad's, when sampling quads).
    pub x0: usize,
    pub y0: usize,
    /// Output pixels per row.
    pub ow: usize,
    /// Front rows hold mosaic columns `fx0 .. fx0 + fw`: the output's, with the neighbours the
    /// demosaic reads (reflected only at the frame's edges).
    pub fx0: usize,
    pub fw: usize,
    /// Gather the whole frame's statistics (geometries of the frame's full width only).
    pub stats: bool,
}

/// How output pixels come from the mosaic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sample {
    /// One per mosaic pixel, demosaiced ([`Scale::Full`]).
    Full,
    /// One per quad (2x2 cell): every `step`-th quad of every `step`-th quad row (1:
    /// [`Scale::Half`], each quad; more: a binned picture of 1/(2 `step`) size).
    Quads { step: usize },
}

impl Geom {
    /// The whole frame at `scale`.
    pub fn frame(width: usize, scale: Scale, stats: bool) -> Self {
        let sample = match scale {
            Scale::Full => Sample::Full,
            Scale::Half => Sample::Quads { step: 1 },
        };
        let ow = match scale {
            Scale::Full => width,
            Scale::Half => width / 2,
        };
        Self {
            sample,
            x0: 0,
            y0: 0,
            ow,
            fx0: 0,
            fw: width,
            stats,
        }
    }

    /// Mosaic columns `x0 .. x0 + w` and the rows from `y0` (both even) at `scale`, of a
    /// `width`-wide frame; `margin`: neighbours the demosaic reads on each side.
    pub fn window(
        width: usize,
        (x0, y0, w): (usize, usize, usize),
        scale: Scale,
        margin: usize,
    ) -> Self {
        let (sample, ow, margin) = match scale {
            Scale::Full => (Sample::Full, w, margin),
            Scale::Half => (Sample::Quads { step: 1 }, w / 2, 0),
        };
        let fx0 = x0.saturating_sub(margin) & !3;
        let fx1 = (x0 + w + margin).next_multiple_of(4).min(width);
        Self {
            sample,
            x0,
            y0,
            ow,
            fx0,
            fw: fx1 - fx0,
            stats: false,
        }
    }

    /// The whole frame, every `step`-th quad of every `step`-th quad row: `out_w` pixels per
    /// row.
    pub fn quads(width: usize, step: usize, out_w: usize, stats: bool) -> Self {
        Self {
            sample: Sample::Quads { step },
            x0: 0,
            y0: 0,
            ow: out_w,
            fx0: 0,
            fw: width,
            stats,
        }
    }

    /// Index of output column 0's sample in a front row (`PAD` + its offset in the span).
    fn col(&self) -> usize {
        PAD + self.x0 - self.fx0
    }
}

impl Source<'_> {
    /// Bytes `off .. off + bytes` of input row `y`, straight from the frame: the raw input is
    /// read in place, never copied.
    fn row(&self, y: usize, (off, bytes): (usize, usize)) -> &[u8] {
        &self.data[y * self.stride + off..][..bytes]
    }

    /// The bytes of mosaic columns `x0 .. x0 + width` (`x0` a multiple of 4) in a row.
    fn span(&self, x0: usize, width: usize) -> (usize, usize) {
        (self.packing.row_bytes(x0), self.packing.row_bytes(width))
    }
}

fn unpack_bytes(packing: RawPacking, row: &[u8], width: usize, dst: &mut [u16]) {
    match packing {
        RawPacking::Csi2Raw10 => drop(simd::unpack_raw10_row(row, dst, width)),
        RawPacking::Csi2Raw12 => drop(simd::unpack_raw12_row(row, dst, width)),
        RawPacking::U8 => dst[..width]
            .iter_mut()
            .zip(row)
            .for_each(|(d, &s)| *d = s as u16),
        RawPacking::U16Le { bits } => {
            let max = ((1u32 << bits) - 1) as u16;
            for (d, s) in dst[..width].iter_mut().zip(row.as_chunks::<2>().0) {
                *d = u16::from_le_bytes([s[0], s[1]]).min(max);
            }
        }
    }
}

/// Mirror row or column `i` into `0..n`, keeping its parity (so its colour).
fn reflect(i: isize, n: usize) -> usize {
    let n = n as isize;
    let r = if i < 0 {
        -i
    } else if i >= n {
        2 * n - 2 - i
    } else {
        i
    };
    r.clamp(0, n - 1) as usize
}

/// `row` from column `x0`.
fn from_col(row: half::LscRow<'_>, x0: usize) -> half::LscRow<'_> {
    half::LscRow {
        a: &row.a[x0..],
        d: &row.d[x0..],
        t: row.t,
    }
}

/// Where [`Worker::colour_row`] puts a row besides `rgb8[k]`.
enum Dest<'a> {
    Packed(&'a mut [u8]),
    Luma(&'a mut [u8]),
    /// Only fill planar 8-bit `rgb8[k]` (the caller computes YCbCr in a fused pair pass).
    Planes,
    /// Luma, Cb/Cr (interleaved, or Cb with Cr apart).
    LumaChroma(&'a mut [u8], &'a mut [u8], Option<&'a mut [u8]>),
}

    /// Scratch rows of one band's processing.
#[derive(Default)]
pub(crate) struct Worker {
    width: usize,
    raw_row: Vec<u8>,
    slots: Vec<Vec<u16>>,
    tags: [Option<usize>; SLOTS],
    gains: Vec<u16>,
    rgb16: [Vec<u16>; 3],
    rgb8: [[Vec<u8>; 3]; 2],
    luma16: Vec<u16>,
    quad: [Vec<u16>; 3],
    /// Sampled quads of two front rows (every `step`-th quad).
    dec: [Vec<u16>; 2],
    pub stats: Option<StatsAccum>,
    /// An accumulator kept for a later frame gathering statistics.
    pub spare_stats: Option<StatsAccum>,
}

impl Worker {
    /// Size the scratch for `p` and reset the statistics, at the start of a frame.
    pub fn begin_frame(&mut self, p: &Prepared, stats: bool) {
        let w = p.width;
        if self.width != w {
            self.width = w;
            self.raw_row = vec![0; w * 2];
            self.slots = vec![vec![0; w + 2 * PAD]; SLOTS];
            self.rgb16 = core::array::from_fn(|_| vec![0; w]);
            self.rgb8 = core::array::from_fn(|_| core::array::from_fn(|_| vec![0; w]));
            self.luma16 = vec![0; w];
            self.quad = core::array::from_fn(|_| vec![0; w / 2]);
            self.dec = core::array::from_fn(|_| vec![0; w]);
            // Grown on use otherwise: on the frame a thread first claims a band of a new
            // kind, which with bands claimed by whichever thread is free can be any frame.
            self.gains = vec![0; w];
        }
        let kept = self.stats.take().or_else(|| self.spare_stats.take());
        match (p.stats.as_ref().filter(|_| stats), kept) {
            (Some(setup), Some(mut acc)) if acc.fits(setup) => {
                acc.reset();
                self.stats = Some(acc);
            }
            (Some(setup), _) => self.stats = Some(StatsAccum::new(setup)),
            (None, kept) => self.spare_stats = kept,
        }
    }

    /// The slot holding front row `y` (reflected into the frame), columns `g.fx0 ..`,
    /// computing it if needed.
    fn front(&mut self, p: &Prepared, src: &Source, g: &Geom, y: isize) -> usize {
        let ry = reflect(y, p.height);
        let slot = ry % SLOTS;
        if self.tags[slot] == Some(ry) {
            return slot;
        }
        let (x0, w) = (g.fx0, g.fw);
        let row = &mut self.slots[slot];
        let raw_span = src.row(ry, src.span(x0, w));
        // Stage raw row into L1 cache once sequentially only for uncached / write-combined
        // DMA-BUF mappings (such as dma_alloc_coherent on A733); skip redundant memcpy for
        // normal cached RAM.
        let bytes = if src.uncached && raw_span.len() <= self.raw_row.len() {
            let staged = &mut self.raw_row[..raw_span.len()];
            staged.copy_from_slice(raw_span);
            &*staged
        } else {
            raw_span
        };
        if let (Arith::Half(h), RawPacking::Csi2Raw10) = (&p.arith, src.packing) {
            let lsc = h.lsc.as_ref().map(|l| from_col(l.row(ry), x0));
            let (black, gain) = (h.black[ry & 1], h.gain[ry & 1]);
            half::front_raw10_row(bytes, &mut row[PAD..PAD + w], black, gain, lsc, w);
        } else if let (Arith::Int(ip), RawPacking::Csi2Raw10) = (&p.arith, src.packing)
            && simd::has_fused_raw10()
        {
            let gains = ip.gains.row(ry, x0, w, &mut self.gains);
            simd::front_raw10_row(bytes, &mut row[PAD..PAD + w], ip.black[ry & 1], gains, w);
        } else if let (Arith::Int(ip), RawPacking::U8) = (&p.arith, src.packing)
            && simd::has_fused_u8()
        {
            let gains = ip.gains.row(ry, x0, w, &mut self.gains);
            simd::front_u8_row(bytes, &mut row[PAD..PAD + w], ip.black[ry & 1], gains, w);
        } else {
            unpack_bytes(src.packing, bytes, g.fw, &mut row[PAD..PAD + w]);
            match &p.arith {
                Arith::Int(ip) => {
                    let gains = ip.gains.row(ry, x0, w, &mut self.gains);
                    simd::front_row(&mut row[PAD..], ip.black[ry & 1], gains, ip.shift, w);
                }
                Arith::Half(h) => {
                    let lsc = h.lsc.as_ref().map(|l| from_col(l.row(ry), x0));
                    half::front_row(&mut row[PAD..], h.black[ry & 1], h.gain[ry & 1], lsc, w);
                }
            }
        }
        if matches!(g.sample, Sample::Full) {
            for k in 1..=PAD {
                row[PAD - k] = row[PAD + k];
                row[PAD + w - 1 + k] = row[PAD + w - 1 - k];
            }
        }
        self.tags[slot] = Some(ry);
        slot
    }

    /// Front rows `y - r ..= y + r`.
    fn window<const N: usize>(
        &mut self,
        p: &Prepared,
        src: &Source,
        g: &Geom,
        y: usize,
    ) -> [usize; N] {
        let r = (N / 2) as isize;
        core::array::from_fn(|i| self.front(p, src, g, y as isize - r + i as isize))
    }

    /// The mosaic row of output row `oy`'s pixels (the top row of its quads).
    fn mosaic_row(g: &Geom, oy: usize) -> usize {
        match g.sample {
            Sample::Full => g.y0 + oy,
            Sample::Quads { step } => g.y0 + 2 * step * oy,
        }
    }

    /// The two front rows of output row `oy`'s quads: slots, or with `step` > 1 the sampled
    /// quads gathered into `dec`.
    fn quad_rows(&mut self, p: &Prepared, src: &Source, g: &Geom, oy: usize) -> Quads {
        let y = Self::mosaic_row(g, oy) as isize;
        let (t, b) = (self.front(p, src, g, y), self.front(p, src, g, y + 1));
        match g.sample {
            Sample::Quads { step } if step > 1 => {
                let col = g.col();
                for (dst, s) in self.dec.iter_mut().zip([t, b]) {
                    let row = &self.slots[s][col..];
                    let quads = row.chunks(2 * step);
                    for (d, q) in dst[..2 * g.ow].as_chunks_mut::<2>().0.iter_mut().zip(quads) {
                        d.copy_from_slice(&q[..2]);
                    }
                }
                Quads::Gathered
            }
            _ => Quads::Slots(t, b),
        }
    }

    /// Output row `oy`: planar 8-bit RGB in `rgb8[k]` and its luma, or packed instead, or (fp16 only, the second row of a 4:2:0 pair, `k` 1) luma and the
    /// pair's chroma with `rgb8[0]` holding the first row. Returns `true` when this call already
    /// folded `g.stats` for `oy` (reusing `rgb16` before CCM on the integer quad path).
    fn colour_row(
        &mut self,
        p: &Prepared,
        src: &Source,
        g: &Geom,
        oy: usize,
        k: usize,
        dest: Dest,
    ) -> bool {
        let n = g.ow;
        let my = Self::mosaic_row(g, oy);
        let col = g.col();
        if let Arith::Half(h) = &p.arith {
            let rows = match g.sample {
                Sample::Full => Ok(self.window::<3>(p, src, g, my)),
                Sample::Quads { .. } => Err(self.quad_rows(p, src, g, oy)),
            };
            let [first, second] = &mut self.rgb8;
            let out = match dest {
                Dest::LumaChroma(y, u, v) => {
                    let top = [&first[0][..], &first[1][..], &first[2][..]];
                    let [r, g, b] = second;
                    ColourOut::LumaChroma([r, g, b], y, Chroma { top, u, v }, &p.yuv)
                }
                dest => {
                    let [r, g, b] = if k == 0 { first } else { second };
                    match dest {
                        Dest::Packed(d) => ColourOut::Packed(d),
                        Dest::Luma(y) => ColourOut::PlanesLuma([r, g, b], y, &p.yuv),
                        Dest::Planes | Dest::LumaChroma(..) => unreachable!(),
                    }
                }
            };
            match rows {
                Ok(slots) => {
                    let rows = slots.map(|s| &self.slots[s][col - 1..]);
                    half::colour_row(rows, out, n, &h.colour[my & 1], &h.tone);
                }
                Err(q) => {
                    let (t, b) = q.rows(&self.slots, &self.dec, col);
                    half::quad_colour_row(t, b, out, n, &h.quad, p.pattern.into(), &h.tone);
                }
            }
            return false;
        }
        let Arith::Int(ip) = &p.arith else {
            unreachable!()
        };
        let mut stats_done = false;
        match g.sample {
            Sample::Full => {
                let kind = RowKind::of(p.pattern.into(), my);
                match p.demosaic {
                    Demosaic::Bilinear => {
                        let s = self.window::<3>(p, src, g, my);
                        let rows = s.map(|s| &self.slots[s][col - 1..]);
                        let [r, g, b] = &mut self.rgb16;
                        simd::demosaic_bilinear_row(rows, [r, g, b], n, kind);
                    }
                    Demosaic::Mhc => {
                        let s = self.window::<5>(p, src, g, my);
                        let rows = s.map(|s| &self.slots[s][col - 2..]);
                        let [r, g, b] = &mut self.rgb16;
                        simd::demosaic_mhc_row(rows, [r, g, b], n, kind);
                    }
                    Demosaic::EdgeDirected => {
                        let s = self.window::<5>(p, src, g, my);
                        let rows = s.map(|s| &self.slots[s][col - 2..]);
                        let [r, g, b] = &mut self.rgb16;
                        simd::demosaic_edge_row(rows, [r, g, b], n, kind);
                    }
                }
            }
            Sample::Quads { step } => {
                let q = self.quad_rows(p, src, g, oy);
                let (t, b) = q.rows(&self.slots, &self.dec, col);
                let [rr, gg, bb] = &mut self.rgb16;
                simd::quad_rgb_row(t, b, [rr, gg, bb], n, p.pattern.into());
                if g.stats
                    && step == 1
                    && let (Some(setup), Some(acc)) = (&p.stats, &mut self.stats)
                {
                    let qy = my / 2;
                    if qy.is_multiple_of(setup.config.row_step as usize) {
                        acc.add_row(
                            setup,
                            qy,
                            [
                                &self.rgb16[0][..n],
                                &self.rgb16[1][..n],
                                &self.rgb16[2][..n],
                            ],
                        );
                    }
                    stats_done = true;
                }
            }
        }
        let [r, g, b] = &mut self.rgb16;
        if let Some(m) = &ip.ccm {
            simd::ccm_row([r, g, b], m, n);
        }
        for (src16, dst8) in self.rgb16.iter().zip(self.rgb8[k].iter_mut()) {
            tone(ip, src16, dst8, n);
        }
        let planes = self.rgb8[k].each_ref().map(|v| &v[..]);
        match dest {
            Dest::Packed(d) => drop(simd::interleave_rgb_row(planes, d, n)),
            Dest::Luma(y) => drop(simd::rgb_to_y_row(planes, y, n, &p.yuv)),
            Dest::Planes => {}
            Dest::LumaChroma(..) => unreachable!("the integer path makes chroma from planes"),
        }
        stats_done
    }

    /// Output row `oy` as 8-bit luma into `dst`.
    fn luma_row(&mut self, p: &Prepared, src: &Source, g: &Geom, oy: usize, dst: &mut [u8]) {
        let n = g.ow;
        let my = Self::mosaic_row(g, oy);
        let col = g.col();
        if let Arith::Half(h) = &p.arith {
            match g.sample {
                Sample::Full => {
                    let s = self.window::<3>(p, src, g, my);
                    let rows = s.map(|s| &self.slots[s][col - 1..]);
                    half::luma_row(rows, dst, n, &h.tone);
                }
                Sample::Quads { .. } => {
                    let q = self.quad_rows(p, src, g, oy);
                    let (t, b) = q.rows(&self.slots, &self.dec, col);
                    half::quad_luma_row(t, b, dst, n, &h.tone);
                }
            }
            return;
        }
        let Arith::Int(ip) = &p.arith else {
            unreachable!()
        };
        if ip.direct_u8
            && !matches!(g.sample, Sample::Quads { step } if step > 1)
            && !(p.monochrome && matches!(g.sample, Sample::Full) && ip.poly.is_some())
        {
            self.luma_row_u8(p, src, g, oy, ip, dst);
            return;
        }
        match g.sample {
            Sample::Full if p.monochrome => {
                // Monochrome sensor: bypass the 3x3 Bayer luma filter so full spatial detail is kept.
                let s = self.front(p, src, g, my as isize);
                tone(ip, &self.slots[s][col..col + n], dst, n);
                return;
            }
            Sample::Full => {
                let s = self.window::<3>(p, src, g, my);
                let rows = s.map(|s| &self.slots[s][col - 1..]);
                simd::bayer_luma_row(rows, &mut self.luma16, n);
            }
            Sample::Quads { .. } => {
                let q = self.quad_rows(p, src, g, oy);
                let (t, b) = q.rows(&self.slots, &self.dec, col);
                simd::quad_luma_row(t, b, &mut self.luma16, n);
            }
        }
        tone(ip, &self.luma16, dst, n);
    }

    /// Output row `oy` as 8-bit luma into `dst` from the source bytes, for [`IntPrep::direct_u8`]:
    /// no front rows (the samples are 16 times the bytes, see there), then the tone table.
    fn luma_row_u8(
        &mut self,
        p: &Prepared,
        src: &Source,
        g: &Geom,
        oy: usize,
        ip: &IntPrep,
        dst: &mut [u8],
    ) {
        let n = g.ow;
        let my = Self::mosaic_row(g, oy);
        let w = p.width;
        if p.monochrome && matches!(g.sample, Sample::Full) {
            let row = src.row(my, (g.x0, n));
            if let Some(lut) = ip.lut.as_deref() {
                let nodes = lut.nodes();
                let (d_chunks, d_rem) = dst[..n].as_chunks_mut::<8>();
                let (s_chunks, s_rem) = row[..n].as_chunks::<8>();
                for (d, s) in d_chunks.iter_mut().zip(s_chunks) {
                    *d = [
                        nodes[s[0] as usize],
                        nodes[s[1] as usize],
                        nodes[s[2] as usize],
                        nodes[s[3] as usize],
                        nodes[s[4] as usize],
                        nodes[s[5] as usize],
                        nodes[s[6] as usize],
                        nodes[s[7] as usize],
                    ];
                }
                for (d, &s) in d_rem.iter_mut().zip(s_rem) {
                    *d = nodes[s as usize];
                }
            } else {
                dst[..n].copy_from_slice(row);
            }
            return;
        }
        // The tone table applied to the sums in the same pass (`Paths::luma_lut8`).
        if let (true, Some(lut)) = (ip.luma_lut8, ip.lut.as_deref()) {
            match g.sample {
                Sample::Full => {
                    let rows = [-1isize, 0, 1]
                        .map(|d| src.row(reflect(my as isize + d, p.height), (0, w)));
                    simd::bayer_tone_u8_row(rows, g.x0, dst, n, w, lut.full());
                }
                Sample::Quads { .. } => {
                    let top = src.row(my, (g.x0, 2 * n));
                    let bottom = src.row(my + 1, (g.x0, 2 * n));
                    simd::quad_tone_u8_row(top, bottom, dst, n, lut.full());
                }
            }
            return;
        }
        match g.sample {
            Sample::Full => {
                let rows =
                    [-1isize, 0, 1].map(|d| src.row(reflect(my as isize + d, p.height), (0, w)));
                simd::bayer_luma_u8_row(rows, g.x0, &mut self.luma16, n, w);
            }
            Sample::Quads { .. } => {
                let top = src.row(my, (g.x0, 2 * n));
                let bottom = src.row(my + 1, (g.x0, 2 * n));
                simd::quad_luma_u8_row(top, bottom, &mut self.luma16, n);
            }
        }
        tone(ip, &self.luma16, dst, n);
    }

    /// Statistics of the quad row starting at mosaic row `y` (even), when sampled. `g` spans
    /// the frame's width.
    pub fn stats_pair(&mut self, p: &Prepared, src: &Source, g: &Geom, y: usize) {
        let (Some(setup), Some(_)) = (&p.stats, &self.stats) else {
            return;
        };
        let qy = y / 2;
        if !qy.is_multiple_of(setup.config.row_step as usize) {
            return;
        }
        debug_assert!(g.fx0 == 0 && g.fw == p.width);
        let quads = p.width / 2;
        if p.monochrome && matches!(&p.arith, Arith::Int(ip) if ip.direct_u8) {
            let t = src.row(y, (0, quads * 2));
            let b = src.row(y + 1, (0, quads * 2));
            let y_quad = &mut self.quad[0][..quads];
            simd::quad_luma_u8_row(t, b, y_quad, quads);
            let acc = self.stats.as_mut().expect("checked above");
            acc.add_mono_row(setup, qy, &self.quad[0][..quads]);
            return;
        }
        let (t, b) = (
            self.front(p, src, g, y as isize),
            self.front(p, src, g, y as isize + 1),
        );
        let [r, g, bl] = &mut self.quad;
        let (t, b) = (&self.slots[t][PAD..], &self.slots[b][PAD..]);
        if p.monochrome {
            simd::quad_luma_row(t, b, r, quads);
            let acc = self.stats.as_mut().expect("checked above");
            acc.add_mono_row(setup, qy, &self.quad[0][..quads]);
            return;
        } else {
            match &p.arith {
                Arith::Int(_) => drop(simd::quad_rgb_row(
                    t,
                    b,
                    [r, g, bl],
                    p.width / 2,
                    p.pattern.into(),
                )),
                Arith::Half(h) => half::quad_stats_row(
                    t,
                    b,
                    [r, g, bl],
                    p.width / 2,
                    p.pattern.into(),
                    h.stats_scale,
                ),
            }
        }
        let acc = self.stats.as_mut().expect("checked above");
        acc.add_row(setup, qy, [&self.quad[0], &self.quad[1], &self.quad[2]]);
    }

    /// Statistics for the source rows output row `oy` completes.
    fn stats_after(&mut self, p: &Prepared, src: &Source, g: &Geom, oy: usize) {
        if !g.stats {
            return;
        }
        let my = Self::mosaic_row(g, oy);
        match g.sample {
            Sample::Full if my % 2 == 1 => self.stats_pair(p, src, g, my - 1),
            Sample::Full => {}
            Sample::Quads { step } => {
                for q in 0..step {
                    let y = my + 2 * q;
                    if y + 1 < p.height {
                        self.stats_pair(p, src, g, y);
                    }
                }
            }
        }
    }

    /// Start a band (or a pass of its own): nothing cached from another part of the frame.
    pub fn begin_band(&mut self) {
        self.tags = [None; SLOTS];
    }

    /// Output rows `o0 .. o0 + rows` of `g` directly as planar JFIF YCbCr (`[Y, Cb, Cr]`),
    /// skipping the interleaved RGB24 buffer round-trip when the post stages are enabled.
    #[cfg(feature = "post")]
    pub fn run_ycbcr_band(
        &mut self,
        p: &Prepared,
        src: &Source,
        g: &Geom,
        o0: usize,
        rows: usize,
        planes: [&mut [u8]; 3],
    ) {
        self.begin_band();
        let ow = g.ow;
        let [py, pcb, pcr] = planes;
        for i in 0..rows {
            if p.monochrome {
                self.luma_row(p, src, g, o0 + i, &mut py[i * ow..][..ow]);
                pcb[i * ow..][..ow].fill(128);
                pcr[i * ow..][..ow].fill(128);
            } else if matches!(p.arith, Arith::Half(_)) {
                let done = self.colour_row(p, src, g, o0 + i, 0, Dest::Luma(&mut py[i * ow..][..ow]));
                let rgb = self.rgb8[0].each_ref().map(|v| &v[..ow]);
                simd::post::rgb_planes_to_ycbcr_row(
                    rgb,
                    &mut py[i * ow..][..ow],
                    &mut pcb[i * ow..][..ow],
                    &mut pcr[i * ow..][..ow],
                    ow,
                );
                if !done {
                    self.stats_after(p, src, g, o0 + i);
                }
                continue;
            } else {
                let done = self.colour_row(p, src, g, o0 + i, 0, Dest::Planes);
                let rgb = self.rgb8[0].each_ref().map(|v| &v[..ow]);
                simd::post::rgb_planes_to_ycbcr_row(
                    rgb,
                    &mut py[i * ow..][..ow],
                    &mut pcb[i * ow..][..ow],
                    &mut pcr[i * ow..][..ow],
                    ow,
                );
                if !done {
                    self.stats_after(p, src, g, o0 + i);
                }
                continue;
            }
            self.stats_after(p, src, g, o0 + i);
        }
    }

    /// Output rows `o0 .. o0 + rows` of `g` into `out`, whose first row is `o0`.
    pub fn run_band(
        &mut self,
        p: &Prepared,
        src: &Source,
        g: &Geom,
        o0: usize,
        rows: usize,
        out: OutputBuffers,
    ) {
        self.begin_band();
        let ow = g.ow;
        match out {
            OutputBuffers::Luma { data, stride } => {
                for i in 0..rows {
                    self.luma_row(p, src, g, o0 + i, &mut data[i * stride..][..ow]);
                    self.stats_after(p, src, g, o0 + i);
                }
            }
            OutputBuffers::Rgb24 { data, stride } => {
                if p.monochrome {
                    let mut tmp = core::mem::take(&mut self.rgb8[0][0]);
                    for i in 0..rows {
                        self.luma_row(p, src, g, o0 + i, &mut tmp[..ow]);
                        let row = &mut data[i * stride..][..3 * ow];
                        for (dst, &v) in row.as_chunks_mut::<3>().0.iter_mut().zip(&tmp[..ow]) {
                            *dst = [v, v, v];
                        }
                        self.stats_after(p, src, g, o0 + i);
                    }
                    self.rgb8[0][0] = tmp;
                } else {
                    for i in 0..rows {
                        let row = &mut data[i * stride..][..3 * ow];
                        let done = self.colour_row(p, src, g, o0 + i, 0, Dest::Packed(row));
                        if !done {
                            self.stats_after(p, src, g, o0 + i);
                        }
                    }
                }
            }
            OutputBuffers::Nv12 {
                y,
                y_stride,
                uv,
                uv_stride,
            } => {
                self.yuv_rows(p, src, g, (o0, rows), (y, y_stride), (uv, uv_stride), None);
            }
            OutputBuffers::I420 {
                y,
                y_stride,
                u,
                u_stride,
                v,
                v_stride,
            } => {
                self.yuv_rows(
                    p,
                    src,
                    g,
                    (o0, rows),
                    (y, y_stride),
                    (u, u_stride),
                    Some((v, v_stride)),
                );
            }
        }
    }

    /// 4:2:0 output: rows in pairs; `v` is `None` for NV12 (UV interleaved in `u`).
    #[allow(clippy::too_many_arguments)]
    fn yuv_rows(
        &mut self,
        p: &Prepared,
        src: &Source,
        g: &Geom,
        (o0, rows): (usize, usize),
        (y, y_stride): (&mut [u8], usize),
        (u, u_stride): (&mut [u8], usize),
        mut v: Option<(&mut [u8], usize)>,
    ) {
        let ow = g.ow;
        for i in (0..rows).step_by(2) {
            let (y0, y1) = y[i * y_stride..].split_at_mut(y_stride);
            let (y0, y1) = (&mut y0[..ow], &mut y1[..ow]);
            let u_row = &mut u[i / 2 * u_stride..];
            if p.monochrome {
                self.luma_row(p, src, g, o0 + i, y0);
                self.stats_after(p, src, g, o0 + i);
                self.luma_row(p, src, g, o0 + i + 1, y1);
                match &mut v {
                    None => u_row[..ow].fill(128),
                    Some((v, v_stride)) => {
                        u_row[..ow / 2].fill(128);
                        v[i / 2 * *v_stride..][..ow / 2].fill(128);
                    }
                }
            } else if matches!(p.arith, Arith::Half(_)) {
                // fp16: the second row's kernel makes the pair's chroma. Each row's statistics
                // straight after it, while its front rows are still in the ring.
                self.colour_row(p, src, g, o0 + i, 0, Dest::Luma(y0));
                self.stats_after(p, src, g, o0 + i);
                let (u_row, v_row) = match &mut v {
                    None => (&mut u_row[..ow], None),
                    Some((v, v_stride)) => (
                        &mut u_row[..ow / 2],
                        Some(&mut v[i / 2 * *v_stride..][..ow / 2]),
                    ),
                };
                let dest = Dest::LumaChroma(y1, u_row, v_row);
                self.colour_row(p, src, g, o0 + i + 1, 1, dest);
            } else if let Arith::Int(ip) = &p.arith
                && simd::has_fused_bilinear_lut_yuv()
                && matches!(g.sample, Sample::Full)
                && p.demosaic == Demosaic::Bilinear
                && ip.ccm.is_none()
                && ip.poly.is_none()
                && let Some(lut) = ip.lut.as_deref()
            {
                let my0 = Self::mosaic_row(g, o0 + i) as isize;
                let s0 = self.front(p, src, g, my0 - 1);
                let s1 = self.front(p, src, g, my0);
                let s2 = self.front(p, src, g, my0 + 1);
                let s3 = self.front(p, src, g, my0 + 2);
                let col = g.col();
                let kind0 = RowKind::of(p.pattern.into(), my0 as usize);
                let (interleaved, u_row, v_row) = match &mut v {
                    None => (true, &mut u_row[..ow], &mut [][..]),
                    Some((v, v_stride)) => (
                        false,
                        &mut u_row[..ow / 2],
                        &mut v[i / 2 * *v_stride..][..ow / 2],
                    ),
                };
                simd::bilinear_lut_yuv420_rows(
                    [
                        &self.slots[s0][col - 1..],
                        &self.slots[s1][col - 1..],
                        &self.slots[s2][col - 1..],
                        &self.slots[s3][col - 1..],
                    ],
                    y0,
                    y1,
                    u_row,
                    v_row,
                    ow,
                    kind0,
                    lut.full(),
                    &p.yuv,
                    interleaved,
                );
                self.stats_after(p, src, g, o0 + i);
            } else if let Arith::Int(ip) = &p.arith
                && simd::has_fused_quad_yuv()
                && matches!(g.sample, Sample::Quads { step: 1 })
                && ip.ccm.is_none()
                && ip.lut.is_none()
                && ip.poly.is_none()
            {
                let my0 = Self::mosaic_row(g, o0 + i) as isize;
                let (t0, b0) = (self.front(p, src, g, my0), self.front(p, src, g, my0 + 1));
                let my1 = Self::mosaic_row(g, o0 + i + 1) as isize;
                let (t1, b1) = (self.front(p, src, g, my1), self.front(p, src, g, my1 + 1));
                let col = g.col();
                let (interleaved, u_row, v_row) = match &mut v {
                    None => (true, &mut u_row[..ow], &mut [][..]),
                    Some((v, v_stride)) => (
                        false,
                        &mut u_row[..ow / 2],
                        &mut v[i / 2 * *v_stride..][..ow / 2],
                    ),
                };
                simd::quad_rgb_narrow_yuv_rows(
                    &self.slots[t0][col..],
                    &self.slots[b0][col..],
                    &self.slots[t1][col..],
                    &self.slots[b1][col..],
                    y0,
                    y1,
                    u_row,
                    v_row,
                    ow,
                    p.pattern.into(),
                    &p.yuv,
                    interleaved,
                );
                self.stats_after(p, src, g, o0 + i);
            } else if let Arith::Int(ip) = &p.arith
                && simd::has_fused_quad_lut_yuv()
                && matches!(g.sample, Sample::Quads { step: 1 })
                && ip.ccm.is_none()
                && ip.poly.is_none()
                && let Some(lut) = ip.lut.as_deref()
            {
                let my0 = Self::mosaic_row(g, o0 + i) as isize;
                let (t0, b0) = (self.front(p, src, g, my0), self.front(p, src, g, my0 + 1));
                let my1 = Self::mosaic_row(g, o0 + i + 1) as isize;
                let (t1, b1) = (self.front(p, src, g, my1), self.front(p, src, g, my1 + 1));
                let col = g.col();
                let (interleaved, u_row, v_row) = match &mut v {
                    None => (true, &mut u_row[..ow], &mut [][..]),
                    Some((v, v_stride)) => (
                        false,
                        &mut u_row[..ow / 2],
                        &mut v[i / 2 * *v_stride..][..ow / 2],
                    ),
                };
                simd::quad_rgb_lut_yuv_rows(
                    &self.slots[t0][col..],
                    &self.slots[b0][col..],
                    &self.slots[t1][col..],
                    &self.slots[b1][col..],
                    y0,
                    y1,
                    u_row,
                    v_row,
                    ow,
                    p.pattern.into(),
                    lut.full(),
                    &p.yuv,
                    interleaved,
                );
                self.stats_after(p, src, g, o0 + i);
            } else {
                let done0 = self.colour_row(p, src, g, o0 + i, 0, Dest::Planes);
                if !done0 {
                    self.stats_after(p, src, g, o0 + i);
                }
                let done1 = self.colour_row(p, src, g, o0 + i + 1, 1, Dest::Planes);
                let top = self.rgb8[0].each_ref().map(|v| &v[..]);
                let bottom = self.rgb8[1].each_ref().map(|v| &v[..]);
                match &mut v {
                    None => drop(simd::rgb8_pair_to_yuv420_rows(
                        top,
                        bottom,
                        y0,
                        y1,
                        u_row,
                        &mut [],
                        ow,
                        &p.yuv,
                        true,
                    )),
                    Some((v, v_stride)) => {
                        let v_row = &mut v[i / 2 * *v_stride..];
                        simd::rgb8_pair_to_yuv420_rows(
                            top,
                            bottom,
                            y0,
                            y1,
                            u_row,
                            v_row,
                            ow,
                            &p.yuv,
                            false,
                        );
                    }
                }
                if !done1 {
                    self.stats_after(p, src, g, o0 + i + 1);
                }
                continue;
            }
            self.stats_after(p, src, g, o0 + i + 1);
        }
    }
}

/// Where an output row's quads are.
#[derive(Clone, Copy)]
enum Quads {
    /// The top and bottom front rows' slots.
    Slots(usize, usize),
    /// Gathered into `Worker::dec`.
    Gathered,
}

impl Quads {
    fn rows<'a>(
        self,
        slots: &'a [Vec<u16>],
        dec: &'a [Vec<u16>; 2],
        col: usize,
    ) -> (&'a [u16], &'a [u16]) {
        match self {
            Self::Slots(t, b) => (&slots[t][col..], &slots[b][col..]),
            Self::Gathered => (&dec[0][..], &dec[1][..]),
        }
    }
}

fn tone(p: &IntPrep, src: &[u16], dst: &mut [u8], n: usize) {
    match (&p.poly, &p.lut) {
        // Quadratics exist only with feature `poly-tone`: without it the arm (and the kernel)
        // is dead code.
        (Some(poly), _) if cfg!(feature = "poly-tone") => drop(simd::poly_row(src, dst, poly, n)),
        (_, Some(lut)) => drop(simd::lut_row(src, dst, lut, n)),
        (_, None) => drop(simd::narrow_row(src, dst, n)),
    }
}
