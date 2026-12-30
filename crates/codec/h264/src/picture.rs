//! Pictures in macroblock-padded planes, and what is read from them: the input copied in
//! with its edges repeated, intra prediction (Intra16x16, chroma DC), motion-compensated
//! prediction (whole-pel luma, bilinear chroma, coordinates clamped as the decoder clamps
//! them) and SAD.

/// One plane, `w` x `h`, rows `w` apart.
#[derive(Debug, Default)]
pub(super) struct Plane {
    pub(super) data: Vec<u8>,
    pub(super) w: usize,
    pub(super) h: usize,
}

impl Plane {
    fn new(w: usize, h: usize) -> Self {
        Self {
            data: vec![0; w * h],
            w,
            h,
        }
    }

    /// The sample at (`x`, `y`) with both clamped into the plane (8.4.2.2).
    fn clamped(&self, x: isize, y: isize) -> u8 {
        let x = x.clamp(0, self.w as isize - 1) as usize;
        let y = y.clamp(0, self.h as isize - 1) as usize;
        self.data[y * self.w + x]
    }

    /// Copies `w` x `h` samples of `src` (rows `stride` apart, `step` bytes per sample) in,
    /// repeating the last column and row over the padding.
    pub(super) fn fill(&mut self, src: &[u8], stride: usize, step: usize, (w, h): (usize, usize)) {
        for y in 0..self.h {
            let row = &src[y.min(h - 1) * stride..];
            let dst = &mut self.data[y * self.w..][..self.w];
            if step == 1 {
                dst[..w].copy_from_slice(&row[..w]);
            } else {
                for (d, s) in dst[..w].iter_mut().zip(row.iter().step_by(step)) {
                    *d = *s;
                }
            }
            let last = dst[w - 1];
            dst[w..].fill(last);
        }
    }

    /// Fills the plane with `v`.
    pub(super) fn flat(&mut self, v: u8) {
        self.data.fill(v);
    }

    /// Writes an `n` x `n` block at (`x`, `y`).
    pub(super) fn put(&mut self, x: usize, y: usize, n: usize, block: &[u8]) {
        for r in 0..n {
            self.data[(y + r) * self.w + x..][..n].copy_from_slice(&block[r * n..][..n]);
        }
    }
}

/// Luma and the two chroma planes, 4:2:0.
#[derive(Debug, Default)]
pub(super) struct Picture {
    pub(super) y: Plane,
    pub(super) u: Plane,
    pub(super) v: Plane,
}

impl Picture {
    /// A picture of `mb_w` x `mb_h` macroblocks.
    pub(super) fn new((mb_w, mb_h): (usize, usize)) -> Self {
        Self {
            y: Plane::new(mb_w * 16, mb_h * 16),
            u: Plane::new(mb_w * 8, mb_h * 8),
            v: Plane::new(mb_w * 8, mb_h * 8),
        }
    }
}

/// Intra16x16 prediction modes.
pub(super) const I16_VERTICAL: u8 = 0;
pub(super) const I16_HORIZONTAL: u8 = 1;
pub(super) const I16_DC: u8 = 2;

/// Intra16x16 prediction of macroblock (`mbx`, `mby`) from raw row-slice `rec` (stride `w`) in
/// `mode`, or `false` when the mode needs a neighbour that is not there.
pub(super) fn intra16_raw(
    rec: &[u8],
    w: usize,
    (mbx, mby): (usize, usize),
    mode: u8,
    out: &mut [u8; 256],
) -> bool {
    let (x0, y0) = (mbx * 16, mby * 16);
    let (top, left) = (mby > 0, mbx > 0);
    match mode {
        I16_VERTICAL if top => {
            for r in 0..16 {
                out[r * 16..][..16].copy_from_slice(&rec[(y0 - 1) * w + x0..][..16]);
            }
        }
        I16_HORIZONTAL if left => {
            for r in 0..16 {
                out[r * 16..][..16].fill(rec[(y0 + r) * w + x0 - 1]);
            }
        }
        I16_DC => {
            let st: u32 = if top {
                (0..16).map(|i| u32::from(rec[(y0 - 1) * w + x0 + i])).sum()
            } else {
                0
            };
            let sl: u32 = if left {
                (0..16).map(|i| u32::from(rec[(y0 + i) * w + x0 - 1])).sum()
            } else {
                0
            };
            let dc = match (top, left) {
                (true, true) => (st + sl + 16) >> 5,
                (true, false) => (st + 8) >> 4,
                (false, true) => (sl + 8) >> 4,
                (false, false) => 128,
            };
            out.fill(dc as u8);
        }
        _ => return false,
    }
    true
}

/// Intra16x16 prediction of macroblock (`mbx`, `mby`) from `rec` in `mode`, or `None` when
/// the mode needs a neighbour that is not there.
pub(super) fn intra16(rec: &Plane, at: (usize, usize), mode: u8, out: &mut [u8; 256]) -> bool {
    intra16_raw(&rec.data, rec.w, at, mode, out)
}

/// Chroma DC prediction (8.3.4.1-3) of macroblock (`mbx`, `mby`) from raw row-slice `rec`
/// (stride `w`).
pub(super) fn chroma_dc_raw(rec: &[u8], w: usize, (mbx, mby): (usize, usize), out: &mut [u8; 64]) {
    let (x0, y0) = (mbx * 8, mby * 8);
    let (top, left) = (mby > 0, mbx > 0);
    for b in 0..4 {
        let (bx, by) = ((b & 1) * 4, (b >> 1) * 4);
        let st = || -> u32 { (0..4).map(|i| u32::from(rec[(y0 - 1) * w + x0 + bx + i])).sum() };
        let sl = || -> u32 { (0..4).map(|i| u32::from(rec[(y0 + by + i) * w + x0 - 1])).sum() };
        let dc = match (bx, by) {
            // Top-right: the samples above first.
            (4, 0) if top => (st() + 2) >> 2,
            (4, 0) if left => (sl() + 2) >> 2,
            // Bottom-left: the samples to the left first.
            (0, 4) if left => (sl() + 2) >> 2,
            (0, 4) if top => (st() + 2) >> 2,
            (4, 0) | (0, 4) => 128,
            _ => match (top, left) {
                (true, true) => (st() + sl() + 4) >> 3,
                (true, false) => (st() + 2) >> 2,
                (false, true) => (sl() + 2) >> 2,
                (false, false) => 128,
            },
        };
        for r in 0..4 {
            out[(by + r) * 8 + bx..][..4].fill(dc as u8);
        }
    }
}

/// Chroma DC prediction (8.3.4.1-3) of macroblock (`mbx`, `mby`): each 4x4 block from the
/// four samples above and/or left of it, by the block's position.
pub(super) fn chroma_dc(rec: &Plane, at: (usize, usize), out: &mut [u8; 64]) {
    chroma_dc_raw(&rec.data, rec.w, at, out);
}

/// Writes an `n` x `n` block into raw row-slice `dst` (stride `w`) at (`x`, `y`).
pub(super) fn put_raw(dst: &mut [u8], w: usize, x: usize, y: usize, n: usize, block: &[u8]) {
    for r in 0..n {
        dst[(y + r) * w + x..][..n].copy_from_slice(&block[r * n..][..n]);
    }
}

/// Luma prediction of the 16x16 block at (`x`, `y`) moved by the whole-pel `mv` (quarter
/// pels, a multiple of 4).
pub(super) fn luma_mc(rf: &Plane, (x, y): (usize, usize), mv: [i32; 2], out: &mut [u8; 256]) {
    debug_assert!(mv[0] % 4 == 0 && mv[1] % 4 == 0);
    let (sx, sy) = (
        x as isize + (mv[0] >> 2) as isize,
        y as isize + (mv[1] >> 2) as isize,
    );
    let inside = sx >= 0 && sy >= 0 && sx as usize + 16 <= rf.w && sy as usize + 16 <= rf.h;
    for r in 0..16 {
        let o = &mut out[r * 16..][..16];
        if inside {
            o.copy_from_slice(&rf.data[(sy as usize + r) * rf.w + sx as usize..][..16]);
        } else {
            for (c, v) in o.iter_mut().enumerate() {
                *v = rf.clamped(sx + c as isize, sy + r as isize);
            }
        }
    }
}

/// Chroma prediction of the 8x8 block at (`x`, `y`) moved by `mv` (eighth chroma pels, the
/// luma vector as it is): bilinear (8.4.2.2.2). Uses AArch64 NEON on interior blocks.
pub(super) fn chroma_mc(rf: &Plane, (x, y): (usize, usize), mv: [i32; 2], out: &mut [u8; 64]) {
    let (fx, fy) = (mv[0] & 7, mv[1] & 7);
    let (sx, sy) = (
        x as isize + (mv[0] >> 3) as isize,
        y as isize + (mv[1] >> 3) as isize,
    );
    let (w, h) = (rf.w, rf.h);
    let pad = usize::from(fx != 0 || fy != 0);
    if sx >= 0 && sy >= 0 && (sx as usize) + 8 + pad <= w && (sy as usize) + 8 + pad <= h {
        let (ux, uy) = (sx as usize, sy as usize);
        if fx == 0 && fy == 0 {
            for r in 0..8 {
                out[r * 8..][..8].copy_from_slice(&rf.data[(uy + r) * w + ux..][..8]);
            }
            return;
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON is AArch64 baseline; bounds checked above (`ux + 8 + pad <= w`,
            // `uy + 8 + pad <= h`).
            unsafe {
                chroma_mc_neon(
                    rf.data.as_ptr().add(uy * w + ux),
                    w,
                    fx as u8,
                    fy as u8,
                    out.as_mut_ptr(),
                );
            }
            return;
        }
        #[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2"))]
        {
            // SAFETY: SSE2 enabled at compile time; bounds checked above (`ux + 8 + pad <= w`,
            // `uy + 8 + pad <= h`).
            unsafe {
                chroma_mc_sse2(
                    rf.data.as_ptr().add(uy * w + ux),
                    w,
                    fx as u8,
                    fy as u8,
                    out.as_mut_ptr(),
                );
            }
            return;
        }
        #[cfg(not(any(
            target_arch = "aarch64",
            all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2")
        )))]
        {
            if fy == 0 {
                let w0 = (8 - fx) as u16;
                let w1 = fx as u16;
                for r in 0..8 {
                    let row0 = &rf.data[(uy + r) * w + ux..][..9];
                    let dst = &mut out[r * 8..][..8];
                    for c in 0..8 {
                        dst[c] =
                            ((w0 * u16::from(row0[c]) + w1 * u16::from(row0[c + 1]) + 4) >> 3)
                                as u8;
                    }
                }
                return;
            }
            if fx == 0 {
                let w0 = (8 - fy) as u16;
                let w1 = fy as u16;
                for r in 0..8 {
                    let row0 = &rf.data[(uy + r) * w + ux..][..8];
                    let row1 = &rf.data[(uy + r + 1) * w + ux..][..8];
                    let dst = &mut out[r * 8..][..8];
                    for c in 0..8 {
                        dst[c] =
                            ((w0 * u16::from(row0[c]) + w1 * u16::from(row1[c]) + 4) >> 3)
                                as u8;
                    }
                }
                return;
            }
            let w00 = ((8 - fx) * (8 - fy)) as u16;
            let w10 = (fx * (8 - fy)) as u16;
            let w01 = ((8 - fx) * fy) as u16;
            let w11 = (fx * fy) as u16;
            for r in 0..8 {
                let row0 = &rf.data[(uy + r) * w + ux..][..9];
                let row1 = &rf.data[(uy + r + 1) * w + ux..][..9];
                let dst = &mut out[r * 8..][..8];
                for c in 0..8 {
                    let a = u16::from(row0[c]);
                    let b = u16::from(row0[c + 1]);
                    let cc = u16::from(row1[c]);
                    let d = u16::from(row1[c + 1]);
                    dst[c] = ((w00 * a + w10 * b + w01 * cc + w11 * d + 32) >> 6) as u8;
                }
            }
            return;
        }
    }
    let w00 = (8 - fx) * (8 - fy);
    let w10 = fx * (8 - fy);
    let w01 = (8 - fx) * fy;
    let w11 = fx * fy;
    for r in 0..8 {
        for c in 0..8 {
            let (px, py) = (sx + c as isize, sy + r as isize);
            let a = i32::from(rf.clamped(px, py));
            out[r * 8 + c] = if fx == 0 && fy == 0 {
                a as u8
            } else {
                let b = i32::from(rf.clamped(px + 1, py));
                let cc = i32::from(rf.clamped(px, py + 1));
                let d = i32::from(rf.clamped(px + 1, py + 1));
                ((w00 * a + w10 * b + w01 * cc + w11 * d + 32) >> 6) as u8
            };
        }
    }
}

#[cfg(all(any(target_arch = "x86", target_arch = "x86_64"), target_feature = "sse2"))]
#[target_feature(enable = "sse2")]
unsafe fn chroma_mc_sse2(src: *const u8, stride: usize, fx: u8, fy: u8, out: *mut u8) {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;

    let zero = _mm_setzero_si128();
    // SAFETY: caller verified `8 + (fx != 0)` columns and `8 + (fy != 0)` rows readable,
    // and `out` holds 64 writable bytes.
    unsafe {
        if fy == 0 {
            let w0 = _mm_set1_epi16((8 - fx) as i16);
            let w1 = _mm_set1_epi16(fx as i16);
            let four = _mm_set1_epi16(4);
            for r in 0..8 {
                let row = src.add(r * stride);
                let a = _mm_unpacklo_epi8(_mm_loadl_epi64(row.cast()), zero);
                let b = _mm_unpacklo_epi8(_mm_loadl_epi64(row.add(1).cast()), zero);
                let s = _mm_add_epi16(
                    _mm_add_epi16(_mm_mullo_epi16(a, w0), _mm_mullo_epi16(b, w1)),
                    four,
                );
                let p = _mm_packus_epi16(_mm_srli_epi16::<3>(s), zero);
                _mm_storel_epi64(out.add(r * 8).cast(), p);
            }
            return;
        }
        if fx == 0 {
            let w0 = _mm_set1_epi16((8 - fy) as i16);
            let w1 = _mm_set1_epi16(fy as i16);
            let four = _mm_set1_epi16(4);
            let mut a = _mm_unpacklo_epi8(_mm_loadl_epi64(src.cast()), zero);
            for r in 0..8 {
                let b = _mm_unpacklo_epi8(_mm_loadl_epi64(src.add((r + 1) * stride).cast()), zero);
                let s = _mm_add_epi16(
                    _mm_add_epi16(_mm_mullo_epi16(a, w0), _mm_mullo_epi16(b, w1)),
                    four,
                );
                let p = _mm_packus_epi16(_mm_srli_epi16::<3>(s), zero);
                _mm_storel_epi64(out.add(r * 8).cast(), p);
                a = b;
            }
            return;
        }
        let w00 = _mm_set1_epi16(((8 - fx) * (8 - fy)) as i16);
        let w10 = _mm_set1_epi16((fx * (8 - fy)) as i16);
        let w01 = _mm_set1_epi16(((8 - fx) * fy) as i16);
        let w11 = _mm_set1_epi16((fx * fy) as i16);
        let r32 = _mm_set1_epi16(32);
        let mut a = _mm_unpacklo_epi8(_mm_loadl_epi64(src.cast()), zero);
        let mut b = _mm_unpacklo_epi8(_mm_loadl_epi64(src.add(1).cast()), zero);
        for r in 0..8 {
            let next_row = src.add((r + 1) * stride);
            let cc = _mm_unpacklo_epi8(_mm_loadl_epi64(next_row.cast()), zero);
            let d = _mm_unpacklo_epi8(_mm_loadl_epi64(next_row.add(1).cast()), zero);
            let top = _mm_add_epi16(_mm_mullo_epi16(a, w00), _mm_mullo_epi16(b, w10));
            let bot = _mm_add_epi16(_mm_mullo_epi16(cc, w01), _mm_mullo_epi16(d, w11));
            let s = _mm_add_epi16(_mm_add_epi16(top, bot), r32);
            let p = _mm_packus_epi16(_mm_srli_epi16::<6>(s), zero);
            _mm_storel_epi64(out.add(r * 8).cast(), p);
            a = cc;
            b = d;
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn chroma_mc_neon(src: *const u8, stride: usize, fx: u8, fy: u8, out: *mut u8) {
    use core::arch::aarch64::*;
    // SAFETY: caller guarantees `src` holds 8+pad rows of 8+pad readable bytes and `out` 64 bytes.
    unsafe {
        if fy == 0 {
            let w0 = vdup_n_u8(8 - fx);
            let w1 = vdup_n_u8(fx);
            for r in 0..8 {
                let p = src.add(r * stride);
                let a = vld1_u8(p);
                let b = vld1_u8(p.add(1));
                let sum = vmlal_u8(vmull_u8(a, w0), b, w1);
                vst1_u8(out.add(r * 8), vrshrn_n_u16::<3>(sum));
            }
        } else if fx == 0 {
            let w0 = vdup_n_u8(8 - fy);
            let w1 = vdup_n_u8(fy);
            let mut a = vld1_u8(src);
            for r in 0..8 {
                let b = vld1_u8(src.add((r + 1) * stride));
                let sum = vmlal_u8(vmull_u8(a, w0), b, w1);
                vst1_u8(out.add(r * 8), vrshrn_n_u16::<3>(sum));
                a = b;
            }
        } else {
            let w00 = vdup_n_u8((8 - fx) * (8 - fy));
            let w10 = vdup_n_u8(fx * (8 - fy));
            let w01 = vdup_n_u8((8 - fx) * fy);
            let w11 = vdup_n_u8(fx * fy);
            let mut a = vld1_u8(src);
            let mut b = vld1_u8(src.add(1));
            for r in 0..8 {
                let p1 = src.add((r + 1) * stride);
                let c = vld1_u8(p1);
                let d = vld1_u8(p1.add(1));
                let s0 = vmlal_u8(vmull_u8(a, w00), b, w10);
                let s1 = vmlal_u8(s0, c, w01);
                let s2 = vmlal_u8(s1, d, w11);
                vst1_u8(out.add(r * 8), vrshrn_n_u16::<6>(s2));
                a = c;
                b = d;
            }
        }
    }
}

/// SAD of the 16x16 block at (`x`, `y`) of `src` against `pred`, exiting early at `limit`.
pub(super) fn sad16_limit(src: &Plane, (x, y): (usize, usize), pred: &[u8; 256], limit: u32) -> u32 {
    styx_simd::h264::sad16_limit(&src.data[y * src.w + x..], src.w, pred, 16, limit)
}
