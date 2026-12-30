//! Quarter-pel luma motion compensation (8.4.2.2.1): the reference's half-pel planes, made
//! once a picture, and predictions from them (whole and half positions read, quarter
//! positions the rounded-up mean of two).
//!
//! The planes cover the picture and [`PAD`] samples around it, every sample from the
//! reference with its coordinates clamped as the decoder clamps them; blocks reaching
//! further take the per-sample path ([`sample`]), which is also the tests' oracle.

use std::sync::Mutex;

use styx_simd::h264;

use crate::picture::Plane;
use crate::pool::Pool;

/// Reusable per-worker scratch buffers for [`HalfPel::build_mt_pool`].
#[derive(Debug, Default)]
pub(super) struct BuildScratch {
    b1: Vec<i16>,
    dummy_b: Vec<u8>,
}

/// Samples of the half-pel planes beyond each edge.
pub(super) const PAD: usize = 8;

const TAPS: [i32; 6] = [1, -5, 20, 20, -5, 1];

/// A plane and the offset of a block in it.
type Read<'a> = (&'a Vec<u8>, usize);

fn clip(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// The reference's full-pel samples (`g`) and its half-pel planes: `b` between (x, y) and
/// (x + 1, y), `h` between (x, y) and (x, y + 1), `j` in the middle of the four; all
/// `stride` wide, (x, y) at `(y + PAD) * stride + x + PAD`.
#[derive(Debug, Default)]
pub(super) struct HalfPel {
    g: Vec<u8>,
    b: Vec<u8>,
    h: Vec<u8>,
    j: Vec<u8>,
    /// The horizontal filter's unrounded sums on the picture's rows.
    b1: Vec<i16>,
    stride: usize,
    size: (usize, usize),
}

impl HalfPel {
    /// Makes the planes from `rf` using a persistent [`Pool`] and reusable per-worker scratch
    /// buffers (zero thread spawns and zero steady-state allocations per frame).
    pub(super) fn build_mt_pool(
        &mut self,
        rf: &Plane,
        threads: usize,
        pool: &Pool,
        scratch: &[Mutex<BuildScratch>],
    ) {
        let n_active = threads.min(pool.helpers() + 1).min(scratch.len());
        if n_active <= 1 || rf.h < n_active * 4 {
            self.build(rf);
            return;
        }
        const B1_RING: usize = 8;
        let (w, h) = (rf.w, rf.h);
        let stride = w + 2 * PAD;
        let rows = h + 2 * PAD;
        self.size = (w, h);
        self.stride = stride;
        for p in [&mut self.g, &mut self.b, &mut self.h, &mut self.j] {
            p.resize(stride * rows, 0);
        }
        let clamp_row = |y: isize| y.clamp(0, h as isize - 1) as usize;
        let chunk_s = h.div_ceil(n_active);
        let n_bands = h.div_ceil(chunk_s);

        // Pass 1: horizontally padded full-pel plane `g` in parallel row bands.
        {
            let g_inner = &mut self.g[PAD * stride..(PAD + h) * stride];
            let g_bands: Vec<Mutex<&mut [u8]>> = g_inner
                .chunks_mut(chunk_s * stride)
                .map(Mutex::new)
                .collect();
            let rf_data = &rf.data;
            pool.run(n_bands, &|t| {
                let mut dst_band = g_bands[t].lock().unwrap_or_else(|e| e.into_inner());
                let s0 = t * chunk_s;
                let s_len = dst_band.len() / stride;
                for i in 0..s_len {
                    let src = &rf_data[(s0 + i) * w..][..w];
                    let dst = &mut dst_band[i * stride..][..stride];
                    dst[..PAD].fill(src[0]);
                    dst[PAD..PAD + w].copy_from_slice(src);
                    dst[PAD + w..].fill(src[w - 1]);
                }
            });
        }
        let top_start = PAD * stride;
        let bot_start = (PAD + h - 1) * stride;
        for y in 0..PAD {
            self.g.copy_within(top_start..top_start + stride, y * stride);
            self.g
                .copy_within(bot_start..bot_start + stride, (PAD + h + y) * stride);
        }

        // Pass 2: compute `b`, `h`, `j` in parallel row bands reusing per-worker `b1` rings.
        {
            let g_plane = &self.g;
            let b_inner = &mut self.b[PAD * stride..(PAD + h) * stride];
            let h_plane = &mut self.h[..rows * stride];
            let j_plane = &mut self.j[..rows * stride];

            let b_bands: Vec<Mutex<&mut [u8]>> = b_inner
                .chunks_mut(chunk_s * stride)
                .map(Mutex::new)
                .collect();
            let mut h_bands: Vec<Mutex<&mut [u8]>> = Vec::with_capacity(n_bands);
            let mut j_bands: Vec<Mutex<&mut [u8]>> = Vec::with_capacity(n_bands);
            let mut h_rest: &mut [u8] = h_plane;
            let mut j_rest: &mut [u8] = j_plane;
            let mut y_starts = Vec::with_capacity(n_bands);
            for t in 0..n_bands {
                let s0 = t * chunk_s;
                let s1 = (s0 + chunk_s).min(h);
                let y0 = if t == 0 { 0 } else { s0 + PAD };
                let y1 = if t + 1 == n_bands { rows } else { s1 + PAD };
                let bytes = (y1 - y0) * stride;
                let (hb, hr) = h_rest.split_at_mut(bytes);
                let (jb, jr) = j_rest.split_at_mut(bytes);
                h_rest = hr;
                j_rest = jr;
                h_bands.push(Mutex::new(hb));
                j_bands.push(Mutex::new(jb));
                y_starts.push((s0, s1, y0, y1));
            }

            pool.run(n_bands, &|t| {
                let (s0, s1, y0, y1) = y_starts[t];
                let mut b_band = b_bands[t].lock().unwrap_or_else(|e| e.into_inner());
                let mut h_band = h_bands[t].lock().unwrap_or_else(|e| e.into_inner());
                let mut j_band = j_bands[t].lock().unwrap_or_else(|e| e.into_inner());
                let mut sc_guard = scratch[t].lock().unwrap_or_else(|e| e.into_inner());
                let sc = &mut *sc_guard;
                sc.b1.resize(stride * B1_RING, 0);
                sc.dummy_b.resize(stride, 0);
                let b1 = &mut sc.b1;
                let dummy_b = &mut sc.dummy_b;
                let need_lo = clamp_row(y0 as isize - PAD as isize - 2).min(s0);
                let need_hi = clamp_row(y1 as isize - 1 - PAD as isize + 3).max(s1 - 1);
                let mut next_y = y0;
                for src_y in need_lo..=need_hi {
                    let g = &g_plane[(src_y + PAD) * stride..][..stride];
                    let s_left = g[0];
                    let s_right = g[stride - 1];
                    let ring_slot = src_y & (B1_RING - 1);
                    let b1_row = &mut b1[ring_slot * stride..][..stride];
                    let b_row = if src_y >= s0 && src_y < s1 {
                        &mut b_band[(src_y - s0) * stride..][..stride]
                    } else {
                        &mut dummy_b[..]
                    };
                    b1_row[..2].fill(i16::from(s_left) * 32);
                    b_row[..2].fill(s_left);
                    b1_row[stride - 3..].fill(i16::from(s_right) * 32);
                    b_row[stride - 3..].fill(s_right);
                    h264::hpel_h(g, &mut b1_row[2..stride - 3], &mut b_row[2..stride - 3]);
                    while next_y < y1 && (next_y as isize - PAD as isize + 3) <= src_y as isize {
                        let yc = next_y as isize - PAD as isize;
                        let h_dst = &mut h_band[(next_y - y0) * stride..][..stride];
                        let j_dst = &mut j_band[(next_y - y0) * stride..][..stride];
                        if yc + 3 <= 0 {
                            h_dst.copy_from_slice(&g_plane[top_start..top_start + stride]);
                            j_dst.copy_from_slice(&b_band[..stride]);
                        } else if yc - 2 >= h as isize - 1 {
                            h_dst.copy_from_slice(&g_plane[bot_start..bot_start + stride]);
                            j_dst.copy_from_slice(&b_band[(s1 - 1 - s0) * stride..][..stride]);
                        } else {
                            let taps: [usize; 6] =
                                core::array::from_fn(|k| clamp_row(yc - 2 + k as isize));
                            h264::hpel_v(
                                taps.map(|r| &g_plane[(r + PAD) * stride..][..stride]),
                                h_dst,
                            );
                            h264::hpel_j(
                                taps.map(|r| &b1[(r & (B1_RING - 1)) * stride..][..stride]),
                                j_dst,
                            );
                        }
                        next_y += 1;
                    }
                }
                while next_y < y1 {
                    let yc = next_y as isize - PAD as isize;
                    let h_dst = &mut h_band[(next_y - y0) * stride..][..stride];
                    let j_dst = &mut j_band[(next_y - y0) * stride..][..stride];
                    if yc - 2 >= h as isize - 1 {
                        h_dst.copy_from_slice(&g_plane[bot_start..bot_start + stride]);
                        j_dst.copy_from_slice(&b_band[(s1 - 1 - s0) * stride..][..stride]);
                    } else {
                        let taps: [usize; 6] =
                            core::array::from_fn(|k| clamp_row(yc - 2 + k as isize));
                        h264::hpel_v(
                            taps.map(|r| &g_plane[(r + PAD) * stride..][..stride]),
                            h_dst,
                        );
                        h264::hpel_j(
                            taps.map(|r| &b1[(r & (B1_RING - 1)) * stride..][..stride]),
                            j_dst,
                        );
                    }
                    next_y += 1;
                }
            });
        }
        for y in 0..PAD {
            self.b.copy_within(top_start..top_start + stride, y * stride);
            self.b
                .copy_within(bot_start..bot_start + stride, (PAD + h + y) * stride);
        }
    }

    /// Makes the planes from `rf` (allocating only when its size changes). Uses row-parallel
    /// bands via `std::thread::scope` when `threads > 1` and the picture is tall enough.
    #[cfg(test)]
    pub(super) fn build_mt(&mut self, rf: &Plane, threads: usize) {
        if threads <= 1 || rf.h < threads * 4 {
            self.build(rf);
            return;
        }
        let pool = Pool::new(threads - 1);
        let scratch: Vec<Mutex<BuildScratch>> =
            (0..threads).map(|_| Mutex::new(BuildScratch::default())).collect();
        self.build_mt_pool(rf, threads, &pool, &scratch);
    }

    /// Makes the planes from `rf` (allocating only when its size changes).
    ///
    /// Uses an 8-row ring buffer for `b1` so horizontal sums stay L1/L2-resident instead of
    /// round-tripping a full `i16` plane through DRAM, and filters directly from the already
    /// horizontally padded `g` plane with zero per-row staging copy.
    pub(super) fn build(&mut self, rf: &Plane) {
        const B1_RING: usize = 8;
        let (w, h) = (rf.w, rf.h);
        let stride = w + 2 * PAD;
        let rows = h + 2 * PAD;
        self.size = (w, h);
        self.stride = stride;
        for p in [&mut self.g, &mut self.b, &mut self.h, &mut self.j] {
            p.resize(stride * rows, 0);
        }
        self.b1.resize(stride * B1_RING, 0);
        let clamp_row = |y: isize| y.clamp(0, h as isize - 1) as usize;
        // Full-pel rows, padded horizontally; top/bottom padding copies the edge rows in place.
        for y in 0..h {
            let src = &rf.data[y * w..][..w];
            let dst = &mut self.g[(y + PAD) * stride..][..stride];
            dst[..PAD].fill(src[0]);
            dst[PAD..PAD + w].copy_from_slice(src);
            dst[PAD + w..].fill(src[w - 1]);
        }
        let top_start = PAD * stride;
        let bot_start = (PAD + h - 1) * stride;
        for y in 0..PAD {
            self.g.copy_within(top_start..top_start + stride, y * stride);
            self.g
                .copy_within(bot_start..bot_start + stride, (PAD + h + y) * stride);
        }
        let emit_row = |y: usize,
                        g: &[u8],
                        b: &[u8],
                        b1: &[i16],
                        h_plane: &mut [u8],
                        j_plane: &mut [u8]| {
            let yc = y as isize - PAD as isize;
            // When all 6 vertical taps clamp to row 0 or row h - 1, `h` matches `g` and `j`
            // matches `b` bit-for-bit since `1 - 5 + 20 + 20 - 5 + 1 == 32`.
            if yc + 3 <= 0 {
                h_plane[y * stride..][..stride]
                    .copy_from_slice(&g[top_start..top_start + stride]);
                j_plane[y * stride..][..stride]
                    .copy_from_slice(&b[top_start..top_start + stride]);
                return;
            }
            if yc - 2 >= h as isize - 1 {
                h_plane[y * stride..][..stride]
                    .copy_from_slice(&g[bot_start..bot_start + stride]);
                j_plane[y * stride..][..stride]
                    .copy_from_slice(&b[bot_start..bot_start + stride]);
                return;
            }
            // Vertical taps: rows yc - 2 to yc + 3, clamped.
            let taps: [usize; 6] = core::array::from_fn(|k| clamp_row(yc - 2 + k as isize));
            h264::hpel_v(
                taps.map(|t| &g[(t + PAD) * stride..][..stride]),
                &mut h_plane[y * stride..][..stride],
            );
            h264::hpel_j(
                taps.map(|t| &b1[(t & (B1_RING - 1)) * stride..][..stride]),
                &mut j_plane[y * stride..][..stride],
            );
        };
        // Fused pass: compute horizontal sums directly from padded `g` into the 8-row ring
        // buffer (PAD = 8 >= 5, so outer border columns are constant) and immediately emit
        // every vertical/diagonal row whose 6 taps are now ready in cache.
        let mut next_y = 0usize;
        for src_y in 0..h {
            let g = &self.g[(src_y + PAD) * stride..][..stride];
            let s0 = g[0];
            let s1 = g[stride - 1];
            let ring_slot = src_y & (B1_RING - 1);
            let b1_row = &mut self.b1[ring_slot * stride..][..stride];
            let b_row = &mut self.b[(src_y + PAD) * stride..][..stride];
            b1_row[..2].fill(i16::from(s0) * 32);
            b_row[..2].fill(s0);
            b1_row[stride - 3..].fill(i16::from(s1) * 32);
            b_row[stride - 3..].fill(s1);
            h264::hpel_h(g, &mut b1_row[2..stride - 3], &mut b_row[2..stride - 3]);
            if src_y == 0 {
                for y in 0..PAD {
                    self.b.copy_within(top_start..top_start + stride, y * stride);
                }
            }
            while next_y < rows && (next_y as isize - PAD as isize + 3) <= src_y as isize {
                emit_row(next_y, &self.g, &self.b, &self.b1, &mut self.h, &mut self.j);
                next_y += 1;
            }
        }
        for y in 0..PAD {
            self.b
                .copy_within(bot_start..bot_start + stride, (PAD + h + y) * stride);
        }
        while next_y < rows {
            emit_row(next_y, &self.g, &self.b, &self.b1, &mut self.h, &mut self.j);
            next_y += 1;
        }
    }

    /// The luma prediction of the 16x16 block at (`x`, `y`) moved by `mv` (quarter pels).
    pub(super) fn predict(
        &self,
        rf: &Plane,
        (x, y): (usize, usize),
        mv: [i32; 2],
        out: &mut [u8; 256],
    ) {
        let (fx, fy) = ((mv[0] & 3) as usize, (mv[1] & 3) as usize);
        let sx = x as isize + (mv[0] >> 2) as isize;
        let sy = y as isize + (mv[1] >> 2) as isize;
        let (w, h) = (self.size.0 as isize, self.size.1 as isize);
        let pad = PAD as isize;
        // Every read is within one sample right and below of the block.
        if sx < -pad || sy < -pad || sx + 17 > w + pad || sy + 17 > h + pad {
            for r in 0..16 {
                for c in 0..16 {
                    out[r * 16 + c] = sample(rf, sx + c as isize, sy + r as isize, fx, fy);
                }
            }
            return;
        }
        let at = |dx: isize, dy: isize| {
            ((sy + dy + pad) as usize) * self.stride + (sx + dx + pad) as usize
        };
        // The two planes (and offsets) each fraction averages; one alone where both match.
        let (g, b, hh, j) = (&self.g, &self.b, &self.h, &self.j);
        let (p, q): (Read<'_>, Read<'_>) = match (fx, fy) {
            (0, 0) => ((g, at(0, 0)), (g, at(0, 0))),
            (0, 1) => ((g, at(0, 0)), (hh, at(0, 0))),
            (0, 2) => ((hh, at(0, 0)), (hh, at(0, 0))),
            (0, 3) => ((g, at(0, 1)), (hh, at(0, 0))),
            (1, 0) => ((g, at(0, 0)), (b, at(0, 0))),
            (1, 1) => ((b, at(0, 0)), (hh, at(0, 0))),
            (1, 2) => ((hh, at(0, 0)), (j, at(0, 0))),
            (1, 3) => ((hh, at(0, 0)), (b, at(0, 1))),
            (2, 0) => ((b, at(0, 0)), (b, at(0, 0))),
            (2, 1) => ((b, at(0, 0)), (j, at(0, 0))),
            (2, 2) => ((j, at(0, 0)), (j, at(0, 0))),
            (2, 3) => ((j, at(0, 0)), (b, at(0, 1))),
            (3, 0) => ((g, at(1, 0)), (b, at(0, 0))),
            (3, 1) => ((b, at(0, 0)), (hh, at(1, 0))),
            (3, 2) => ((j, at(0, 0)), (hh, at(1, 0))),
            _ => ((hh, at(1, 0)), (b, at(0, 1))),
        };
        h264::avg16(&p.0[p.1..], self.stride, &q.0[q.1..], self.stride, out);
    }

    /// Fast half-pel + quarter-pel refinement around whole-pel `best`, checking bounds once
    /// when all 16 candidates stay inside the padded half-pel planes and using the pre-resolved
    /// `SadFn` pointers to avoid per-candidate slice assertions and atomic policy loads.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn refine(
        &self,
        rf: &Plane,
        src: &Plane,
        (x, y): (usize, usize),
        mut best: ([i32; 2], u32),
        mvp: [i32; 2],
        lambda: u32,
        sad: &h264::SadFn,
    ) -> ([i32; 2], u32) {
        let sx = x as isize + (best.0[0] >> 2) as isize;
        let sy = y as isize + (best.0[1] >> 2) as isize;
        let (w, h) = (self.size.0 as isize, self.size.1 as isize);
        let pad = PAD as isize;
        let interior = sx >= 1 - pad && sy >= 1 - pad && sx + 18 <= w + pad && sy + 18 <= h + pad;
        let src_w = src.w;
        let stride = self.stride;
        let (g, b, hh, j) = (&self.g, &self.b, &self.h, &self.j);
        let at = |msx: isize, msy: isize, dx: isize, dy: isize| {
            ((msy + dy + pad) as usize) * stride + (msx + dx + pad) as usize
        };

        if interior {
            // SAFETY: `interior` guarantees all half-pel (radius 2) and quarter-pel (radius 1)
            // 16x16 windows stay within the `PAD`-bordered planes; `src` has a 16x16 block at `(x, y)`.
            let src_ptr = unsafe { src.data.as_ptr().add(y * src_w + x) };
            let gp = g.as_ptr();
            let bp = b.as_ptr();
            let hp = hh.as_ptr();
            let jp = j.as_ptr();
            let sad16 = sad.sad16_limit;
            let sad_avg16 = sad.sad_avg16_limit;

            // Step 2: 4-point diamond half-pel search around the whole-pel MV (4 pure half-pel SADs).
            let centre = best.0;
            let base = ((sy + pad) as usize) * stride + (sx + pad) as usize;
            let half_cands: [([i32; 2], *const u8, usize); 4] = [
                ([0, -2], hp, base - stride),
                ([-2, 0], bp, base - 1),
                ([2, 0], bp, base),
                ([0, 2], hp, base),
            ];
            for (d, ptr, off) in half_cands {
                let mv = [centre[0] + d[0], centre[1] + d[1]];
                let mv_cost = lambda * crate::stream::mv_bits(mv[0] - mvp[0], mv[1] - mvp[1]);
                if mv_cost >= best.1 {
                    continue;
                }
                // SAFETY: guaranteed by `interior` check above.
                let cost = unsafe { sad16(src_ptr, src_w, ptr.add(off), stride, best.1 - mv_cost) }
                    .saturating_add(mv_cost);
                if cost < best.1 {
                    best = (mv, cost);
                }
            }
            // Step 1: 4-point diamond quarter-pel search around the half-pel centre (4 SADs).
            let centre = best.0;
            for d in [[0, -1], [-1, 0], [1, 0], [0, 1]] {
                let mv = [centre[0] + d[0], centre[1] + d[1]];
                let mv_cost = lambda * crate::stream::mv_bits(mv[0] - mvp[0], mv[1] - mvp[1]);
                if mv_cost >= best.1 {
                    continue;
                }
                let (fx, fy) = ((mv[0] & 3) as usize, (mv[1] & 3) as usize);
                let msx = x as isize + (mv[0] >> 2) as isize;
                let msy = y as isize + (mv[1] >> 2) as isize;
                let lim = best.1 - mv_cost;
                // SAFETY: guaranteed by `interior` check above.
                let sad_val = unsafe {
                    match (fx, fy) {
                        (0, 0) => sad16(src_ptr, src_w, gp.add(at(msx, msy, 0, 0)), stride, lim),
                        (0, 2) => sad16(src_ptr, src_w, hp.add(at(msx, msy, 0, 0)), stride, lim),
                        (2, 0) => sad16(src_ptr, src_w, bp.add(at(msx, msy, 0, 0)), stride, lim),
                        (2, 2) => sad16(src_ptr, src_w, jp.add(at(msx, msy, 0, 0)), stride, lim),
                        (0, 1) => sad_avg16(src_ptr, src_w, gp.add(at(msx, msy, 0, 0)), stride, hp.add(at(msx, msy, 0, 0)), stride, lim),
                        (0, 3) => sad_avg16(src_ptr, src_w, gp.add(at(msx, msy, 0, 1)), stride, hp.add(at(msx, msy, 0, 0)), stride, lim),
                        (1, 0) => sad_avg16(src_ptr, src_w, gp.add(at(msx, msy, 0, 0)), stride, bp.add(at(msx, msy, 0, 0)), stride, lim),
                        (1, 1) => sad_avg16(src_ptr, src_w, bp.add(at(msx, msy, 0, 0)), stride, hp.add(at(msx, msy, 0, 0)), stride, lim),
                        (1, 2) => sad_avg16(src_ptr, src_w, hp.add(at(msx, msy, 0, 0)), stride, jp.add(at(msx, msy, 0, 0)), stride, lim),
                        (1, 3) => sad_avg16(src_ptr, src_w, hp.add(at(msx, msy, 0, 0)), stride, bp.add(at(msx, msy, 0, 1)), stride, lim),
                        (2, 1) => sad_avg16(src_ptr, src_w, bp.add(at(msx, msy, 0, 0)), stride, jp.add(at(msx, msy, 0, 0)), stride, lim),
                        (2, 3) => sad_avg16(src_ptr, src_w, jp.add(at(msx, msy, 0, 0)), stride, bp.add(at(msx, msy, 0, 1)), stride, lim),
                        (3, 0) => sad_avg16(src_ptr, src_w, gp.add(at(msx, msy, 1, 0)), stride, bp.add(at(msx, msy, 0, 0)), stride, lim),
                        (3, 1) => sad_avg16(src_ptr, src_w, bp.add(at(msx, msy, 0, 0)), stride, hp.add(at(msx, msy, 1, 0)), stride, lim),
                        (3, 2) => sad_avg16(src_ptr, src_w, jp.add(at(msx, msy, 0, 0)), stride, hp.add(at(msx, msy, 1, 0)), stride, lim),
                        _ => sad_avg16(src_ptr, src_w, hp.add(at(msx, msy, 1, 0)), stride, bp.add(at(msx, msy, 0, 1)), stride, lim),
                    }
                };
                let cost = sad_val.saturating_add(mv_cost);
                if cost < best.1 {
                    best = (mv, cost);
                }
            }
            return best;
        }

        for step in [2, 1] {
            let centre = best.0;
            for d in [[0, -1], [-1, 0], [1, 0], [0, 1]] {
                let mv = [centre[0] + step * d[0], centre[1] + step * d[1]];
                let mv_cost = lambda * crate::stream::mv_bits(mv[0] - mvp[0], mv[1] - mvp[1]);
                if mv_cost >= best.1 {
                    continue;
                }
                let cost = self
                    .sad_limit(rf, src, (x, y), mv, best.1 - mv_cost)
                    .saturating_add(mv_cost);
                if cost < best.1 {
                    best = (mv, cost);
                }
            }
        }
        best
    }

    /// Fused SAD of `src`'s 16x16 block at (`x`, `y`) against the quarter-pel prediction from
    /// `rf` at `mv`, exiting early once the partial SAD reaches `limit`.
    pub(super) fn sad_limit(
        &self,
        rf: &Plane,
        src: &Plane,
        (x, y): (usize, usize),
        mv: [i32; 2],
        limit: u32,
    ) -> u32 {
        let (fx, fy) = ((mv[0] & 3) as usize, (mv[1] & 3) as usize);
        let sx = x as isize + (mv[0] >> 2) as isize;
        let sy = y as isize + (mv[1] >> 2) as isize;
        let (w, h) = (self.size.0 as isize, self.size.1 as isize);
        let pad = PAD as isize;
        if sx < -pad || sy < -pad || sx + 17 > w + pad || sy + 17 > h + pad {
            let mut out = [0u8; 256];
            for r in 0..16 {
                for c in 0..16 {
                    out[r * 16 + c] = sample(rf, sx + c as isize, sy + r as isize, fx, fy);
                }
            }
            return h264::sad16_limit(&src.data[y * src.w + x..], src.w, &out, 16, limit);
        }
        let at = |dx: isize, dy: isize| {
            ((sy + dy + pad) as usize) * self.stride + (sx + dx + pad) as usize
        };
        let (g, b, hh, j) = (&self.g, &self.b, &self.h, &self.j);
        let src_slice = &src.data[y * src.w + x..];
        let single = |p: &Vec<u8>, off: usize| {
            h264::sad16_limit(src_slice, src.w, &p[off..], self.stride, limit)
        };
        let pair = |p: &Vec<u8>, po: usize, q: &Vec<u8>, qo: usize| {
            h264::sad_avg16_limit(
                src_slice,
                src.w,
                &p[po..],
                self.stride,
                &q[qo..],
                self.stride,
                limit,
            )
        };
        match (fx, fy) {
            (0, 0) => single(g, at(0, 0)),
            (0, 2) => single(hh, at(0, 0)),
            (2, 0) => single(b, at(0, 0)),
            (2, 2) => single(j, at(0, 0)),
            (0, 1) => pair(g, at(0, 0), hh, at(0, 0)),
            (0, 3) => pair(g, at(0, 1), hh, at(0, 0)),
            (1, 0) => pair(g, at(0, 0), b, at(0, 0)),
            (1, 1) => pair(b, at(0, 0), hh, at(0, 0)),
            (1, 2) => pair(hh, at(0, 0), j, at(0, 0)),
            (1, 3) => pair(hh, at(0, 0), b, at(0, 1)),
            (2, 1) => pair(b, at(0, 0), j, at(0, 0)),
            (2, 3) => pair(j, at(0, 0), b, at(0, 1)),
            (3, 0) => pair(g, at(1, 0), b, at(0, 0)),
            (3, 1) => pair(b, at(0, 0), hh, at(1, 0)),
            (3, 2) => pair(j, at(0, 0), hh, at(1, 0)),
            _ => pair(hh, at(1, 0), b, at(0, 1)),
        }
    }
}

/// One predicted luma sample at whole position (`x`, `y`) plus (`fx`, `fy`) quarters, from
/// the clamped reference as 8.4.2.2.1 writes it.
pub(super) fn sample(rf: &Plane, x: isize, y: isize, fx: usize, fy: usize) -> u8 {
    let px = |x: isize, y: isize| -> i32 {
        let x = x.clamp(0, rf.w as isize - 1) as usize;
        let y = y.clamp(0, rf.h as isize - 1) as usize;
        i32::from(rf.data[y * rf.w + x])
    };
    let b1 =
        |x: isize, y: isize| -> i32 { (0..6).map(|k| TAPS[k] * px(x - 2 + k as isize, y)).sum() };
    let h1 =
        |x: isize, y: isize| -> i32 { (0..6).map(|k| TAPS[k] * px(x, y - 2 + k as isize)).sum() };
    let half = |s: i32| i32::from(clip((s + 16) >> 5));
    let gs = |dx: isize, dy: isize| px(x + dx, y + dy);
    let b = |dy: isize| half(b1(x, y + dy));
    let h = |dx: isize| half(h1(x + dx, y));
    let j = || {
        let s: i32 = (0..6).map(|k| TAPS[k] * b1(x, y - 2 + k as isize)).sum();
        i32::from(clip((s + 512) >> 10))
    };
    let avg = |a: i32, b: i32| ((a + b + 1) >> 1) as u8;
    match (fx, fy) {
        (0, 0) => gs(0, 0) as u8,
        (0, 1) => avg(gs(0, 0), h(0)),
        (0, 2) => h(0) as u8,
        (0, 3) => avg(gs(0, 1), h(0)),
        (1, 0) => avg(gs(0, 0), b(0)),
        (1, 1) => avg(b(0), h(0)),
        (1, 2) => avg(h(0), j()),
        (1, 3) => avg(h(0), b(1)),
        (2, 0) => b(0) as u8,
        (2, 1) => avg(b(0), j()),
        (2, 2) => j() as u8,
        (2, 3) => avg(j(), b(1)),
        (3, 0) => avg(gs(1, 0), b(0)),
        (3, 1) => avg(b(0), h(1)),
        (3, 2) => avg(j(), h(1)),
        _ => avg(h(1), b(1)),
    }
}
