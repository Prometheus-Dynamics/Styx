//! One macroblock's residual: transform and quantisation against a prediction, the
//! reconstruction the decoder will make of it, the coefficient counts CAVLC predicts from,
//! and the residual syntax (7.3.5.3).

use crate::bits::Bits;
use crate::cavlc;
use crate::picture::Plane;
use crate::tables::ZIGZAG;
use crate::transform::{dequant_chroma_dc, dequant_luma_dc, quant_chroma_dc, quant_luma_dc};
use styx_simd::h264::{self, Quant4};

/// The (x, y) in 4x4 blocks of luma block `blk` (`luma4x4BlkIdx`, 8x8 quadrants in raster,
/// 4x4 blocks in raster within each).
pub(super) const fn blk_xy(blk: usize) -> (usize, usize) {
    let (i8, i4) = (blk / 4, blk % 4);
    ((i8 & 1) * 2 + (i4 & 1), (i8 >> 1) * 2 + (i4 >> 1))
}

/// A macroblock's levels, blocks in raster order over the macroblock, raster within each.
#[derive(Debug, Default)]
pub(super) struct MbCode {
    /// Luma blocks (`by * 4 + bx`); Intra16x16 keeps position 0 at zero.
    pub(super) luma: [[i32; 16]; 16],
    /// Nonzero coefficient counts per raster luma block (populated by `code_luma`).
    pub(super) luma_nz: [u8; 16],
    /// Nonzero zigzag bitmasks per raster luma block (bits below `from` cleared).
    pub(super) luma_mask: [u16; 16],
    /// Intra16x16 luma DC, raster by block position.
    pub(super) luma_dc: [i32; 16],
    /// Nonzero zigzag bitmask for `luma_dc` (Intra16x16 only).
    pub(super) luma_dc_mask: u16,
    /// Nonzero coefficient count for `luma_dc` (Intra16x16 only).
    pub(super) luma_dc_nz: u8,
    /// Chroma DC (Cb, Cr), raster by block position.
    pub(super) chroma_dc: [[i32; 4]; 2],
    /// Chroma blocks (Cb, Cr) in raster; position 0 at zero.
    pub(super) chroma_ac: [[[i32; 16]; 4]; 2],
    /// Nonzero coefficient counts per chroma AC block (populated by `code_chroma`).
    pub(super) chroma_nz: [[u8; 4]; 2],
    /// Nonzero zigzag bitmasks per chroma AC block (bit 0 cleared).
    pub(super) chroma_mask: [[u16; 4]; 2],
    /// `CodedBlockPatternLuma`: a bit per 8x8 quadrant (Intra16x16: 0 or 15).
    pub(super) cbp_luma: u8,
    /// `CodedBlockPatternChroma`: 0, 1 (DC only) or 2.
    pub(super) cbp_chroma: u8,
}

/// Raster-to-reversed-zigzag bit permutation + popcount tables for a 4x4 block's 16-bit nonzero
/// mask. Bit `p` of the returned mask corresponds to zigzag position `15 - p` (so bit 0 is the
/// highest frequency and `trailing_zeros()` walks MSB->LSB in zigzag order with `rem &= rem - 1`).
/// Each entry packs `(popcount << 16) | rev_zigzag_mask`; since the low/high halves map disjoint
/// positions, `sum = lo + hi` yields `zm = sum as u16` and `nz = (sum >> 16) as u8`.
const RASTER_TO_ZZ_LO: [u32; 256] = raster_to_zz_half(0);
const RASTER_TO_ZZ_HI: [u32; 256] = raster_to_zz_half(8);

const fn raster_to_zz_half(offset: usize) -> [u32; 256] {
    let mut pos = [0u32; 16];
    let mut zz = 0;
    while zz < 16 {
        pos[ZIGZAG[zz] as usize] = (15 - zz) as u32;
        zz += 1;
    }
    let mut tbl = [0u32; 256];
    let mut b = 0;
    while b < 256 {
        let mut m = 0u32;
        let mut c = 0u32;
        let mut k = 0;
        while k < 8 {
            if (b >> k) & 1 != 0 {
                m |= 1u32 << pos[offset + k];
                c += 1;
            }
            k += 1;
        }
        tbl[b] = (c << 16) | m;
        b += 1;
    }
    tbl
}

#[inline(always)]
fn raster_to_zz_nz(m: u16) -> (u16, u8) {
    let sum = RASTER_TO_ZZ_LO[(m & 0xFF) as usize] + RASTER_TO_ZZ_HI[(m >> 8) as usize];
    (sum as u16, (sum >> 16) as u8)
}

/// The 8x8 quadrant of raster luma block `b`.
const fn quadrant(b: usize) -> usize {
    (b / 8) * 2 + (b % 4) / 2
}

/// `plane` from (`x`, `y`) on, for a kernel's grid.
fn from(plane: &Plane, (x, y): (usize, usize)) -> &[u8] {
    &plane.data[y * plane.w + x..]
}

fn from_mut(plane: &mut Plane, (x, y): (usize, usize)) -> &mut [u8] {
    &mut plane.data[y * plane.w + x..]
}

impl MbCode {
    /// Quantises luma: `src`'s macroblock at `xy` against `pred` (16x16 with row stride
    /// `pred_stride`), Intra16x16 (DC through its own transform) or inter.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn code_luma(
        &mut self,
        src: &Plane,
        xy: (usize, usize),
        pred: &[u8],
        pred_stride: usize,
        qp: u8,
        q: &Quant4,
        thr: &[u16; 16],
        i16: bool,
    ) {
        self.code_luma_raw(
            from(src, xy),
            src.w,
            pred,
            pred_stride,
            qp,
            q,
            thr,
            i16,
        );
    }

    /// Raw-slice variant of [`Self::code_luma`] for zero-copy row-slice encoding.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn code_luma_raw(
        &mut self,
        src: &[u8],
        src_stride: usize,
        pred: &[u8],
        pred_stride: usize,
        qp: u8,
        q: &Quant4,
        thr: &[u16; 16],
        i16: bool,
    ) {
        let mut dc = [0i32; 16];
        let mut rmasks = [0u16; 16];
        h264::residual_quant_masks_thr(
            src,
            src_stride,
            pred,
            pred_stride,
            (4, 4),
            q,
            thr,
            i16,
            &mut dc,
            &mut self.luma,
            &mut rmasks,
        );
        let mut nz8 = [0u16; 4];
        for (b, &rm) in rmasks.iter().enumerate() {
            if rm == 0 {
                self.luma_mask[b] = 0;
                self.luma_nz[b] = 0;
                continue;
            }
            let (zm, nz) = raster_to_zz_nz(rm);
            self.luma_mask[b] = zm;
            self.luma_nz[b] = nz;
            nz8[quadrant(b)] |= zm;
        }
        if i16 {
            quant_luma_dc(&dc, qp, &mut self.luma_dc);
            let mut dc_rm = 0u16;
            let mut dc_nz = 0u8;
            for (i, &v) in self.luma_dc.iter().enumerate() {
                if v != 0 {
                    dc_rm |= 1u16 << i;
                    dc_nz += 1;
                }
            }
            self.luma_dc_mask = raster_to_zz_nz(dc_rm).0;
            self.luma_dc_nz = dc_nz;
            self.cbp_luma = if (nz8[0] | nz8[1] | nz8[2] | nz8[3]) != 0 {
                15
            } else {
                0
            };
        } else {
            self.luma_dc = [0; 16];
            self.luma_dc_mask = 0;
            self.luma_dc_nz = 0;
            let mut cbp = 0u8;
            for (i, &n) in nz8.iter().enumerate() {
                if n != 0 {
                    cbp |= 1 << i;
                }
            }
            self.cbp_luma = cbp;
            if cbp != 0 && cbp != 15 {
                for (b, l) in self.luma.iter_mut().enumerate() {
                    if cbp >> quadrant(b) & 1 == 0 {
                        *l = [0; 16];
                        self.luma_nz[b] = 0;
                        self.luma_mask[b] = 0;
                    }
                }
            }
        }
    }

    /// Quantises chroma: `src`'s 8x8 blocks at `xy` against `pred` (Cb, Cr).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn code_chroma(
        &mut self,
        src: [&Plane; 2],
        xy: (usize, usize),
        pred: [&[u8; 64]; 2],
        qpc: u8,
        q: &Quant4,
        thr: &[u16; 16],
        intra: bool,
    ) {
        self.code_chroma_raw(
            [(from(src[0], xy), src[0].w), (from(src[1], xy), src[1].w)],
            pred,
            qpc,
            q,
            thr,
            intra,
        );
    }

    /// Raw-slice variant of [`Self::code_chroma`] for zero-copy row-slice encoding.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn code_chroma_raw(
        &mut self,
        src: [(&[u8], usize); 2],
        pred: [&[u8; 64]; 2],
        qpc: u8,
        q: &Quant4,
        thr: &[u16; 16],
        intra: bool,
    ) {
        let (mut any_dc, mut ac_or) = (false, 0u16);
        for c in 0..2 {
            let mut dc = [0i32; 4];
            let mut rmasks = [0u16; 4];
            let ac = &mut self.chroma_ac[c];
            h264::residual_quant_masks_thr(
                src[c].0,
                src[c].1,
                pred[c],
                8,
                (2, 2),
                q,
                thr,
                true,
                &mut dc,
                ac,
                &mut rmasks,
            );
            for (b, &rm) in rmasks.iter().enumerate() {
                if rm == 0 {
                    self.chroma_mask[c][b] = 0;
                    self.chroma_nz[c][b] = 0;
                    continue;
                }
                let (zm, nz) = raster_to_zz_nz(rm);
                self.chroma_mask[c][b] = zm;
                self.chroma_nz[c][b] = nz;
                ac_or |= zm;
            }
            any_dc |= quant_chroma_dc(&dc, qpc, intra, &mut self.chroma_dc[c]) > 0;
        }
        let any_ac = ac_or != 0;
        self.cbp_chroma = if any_ac { 2 } else { u8::from(any_dc) };
        if !any_ac && any_dc {
            self.chroma_ac = [[[0; 16]; 4]; 2];
            self.chroma_nz = [[0; 4]; 2];
            self.chroma_mask = [[0; 4]; 2];
        }
    }

    /// The decoder's luma: `pred` (16x16 with row stride `pred_stride`) plus the dequantised
    /// residual, into `rec` at `xy`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn recon_luma(
        &self,
        rec: &mut Plane,
        xy: (usize, usize),
        pred: &[u8],
        pred_stride: usize,
        qp: u8,
        sc: &[i32; 16],
        i16: bool,
    ) {
        let w = rec.w;
        self.recon_luma_raw(from_mut(rec, xy), w, pred, pred_stride, qp, sc, i16);
    }

    /// Raw-slice variant of [`Self::recon_luma`] for zero-copy disjoint row-band writes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn recon_luma_raw(
        &self,
        rec: &mut [u8],
        rec_stride: usize,
        pred: &[u8],
        pred_stride: usize,
        qp: u8,
        sc: &[i32; 16],
        i16: bool,
    ) {
        if !i16 && self.cbp_luma == 0 {
            for r in 0..16 {
                rec[r * rec_stride..][..16].copy_from_slice(&pred[r * pred_stride..][..16]);
            }
            return;
        }
        let dc = i16.then(|| dequant_luma_dc(&self.luma_dc, qp));
        h264::recon(
            &self.luma,
            sc,
            dc.as_ref().map(|d| &d[..]),
            pred,
            pred_stride,
            rec,
            rec_stride,
            (4, 4),
        );
    }

    /// The decoder's chroma into `rec` (Cb, Cr) at `xy`.
    pub(super) fn recon_chroma(
        &self,
        rec: [&mut Plane; 2],
        xy: (usize, usize),
        pred: [&[u8; 64]; 2],
        qpc: u8,
        sc: &[i32; 16],
    ) {
        let [u, v] = rec;
        let (uw, vw) = (u.w, v.w);
        self.recon_chroma_raw(
            [(from_mut(u, xy), uw), (from_mut(v, xy), vw)],
            pred,
            qpc,
            sc,
        );
    }

    /// Raw-slice variant of [`Self::recon_chroma`] for zero-copy disjoint row-band writes.
    pub(super) fn recon_chroma_raw(
        &self,
        rec: [(&mut [u8], usize); 2],
        pred: [&[u8; 64]; 2],
        qpc: u8,
        sc: &[i32; 16],
    ) {
        if self.cbp_chroma == 0 {
            for (c, (dst, stride)) in rec.into_iter().enumerate() {
                for r in 0..8 {
                    dst[r * stride..][..8].copy_from_slice(&pred[c][r * 8..][..8]);
                }
            }
            return;
        }
        for (c, (dst, stride)) in rec.into_iter().enumerate() {
            let dc = dequant_chroma_dc(&self.chroma_dc[c], qpc);
            h264::recon(
                &self.chroma_ac[c],
                sc,
                Some(&dc),
                pred[c],
                8,
                dst,
                stride,
                (2, 2),
            );
        }
    }
}

/// Total coefficient counts per 4x4 block over the picture, for CAVLC's nC.
#[derive(Debug, Default)]
pub(super) struct Counts {
    /// Luma, `mb_w * 4` per row.
    pub(super) luma: Vec<u8>,
    /// Cb and Cr, `mb_w * 2` per row each.
    pub(super) chroma: [Vec<u8>; 2],
    /// Width in macroblocks.
    pub(super) mb_w: usize,
}

impl Counts {
    pub(super) fn new((mb_w, mb_h): (usize, usize)) -> Self {
        Self {
            luma: vec![0; mb_w * mb_h * 16],
            chroma: [vec![0; mb_w * mb_h * 4], vec![0; mb_w * mb_h * 4]],
            mb_w,
        }
    }

    pub(super) fn resize(&mut self, (mb_w, mb_h): (usize, usize)) {
        self.mb_w = mb_w;
        self.luma.resize(mb_w * mb_h * 16, 0);
        self.chroma[0].resize(mb_w * mb_h * 4, 0);
        self.chroma[1].resize(mb_w * mb_h * 4, 0);
    }

    /// nC for the luma block at (`x`, `y`) in 4x4 blocks.
    fn luma_nc(&self, x: usize, y: usize) -> i32 {
        let w = self.mb_w * 4;
        cavlc::predict_nc(
            (x > 0).then(|| self.luma[y * w + x - 1]),
            (y > 0).then(|| self.luma[(y - 1) * w + x]),
        )
    }

    fn chroma_nc(&self, c: usize, x: usize, y: usize) -> i32 {
        let w = self.mb_w * 2;
        cavlc::predict_nc(
            (x > 0).then(|| self.chroma[c][y * w + x - 1]),
            (y > 0).then(|| self.chroma[c][(y - 1) * w + x]),
        )
    }

    /// Records macroblock (`mbx`, `mby`)'s counts from `code` (all zero for `None`, a skip).
    pub(super) fn set(&mut self, (mbx, mby): (usize, usize), code: Option<&MbCode>) {
        let w = self.mb_w * 4;
        let row_y = mby * 4;
        let col_x = mbx * 4;
        match code {
            Some(c) if c.cbp_luma != 0 => {
                for by in 0..4 {
                    self.luma[(row_y + by) * w + col_x..][..4]
                        .copy_from_slice(&c.luma_nz[by * 4..][..4]);
                }
            }
            _ => {
                for by in 0..4 {
                    self.luma[(row_y + by) * w + col_x..][..4].fill(0);
                }
            }
        }
        let cw = self.mb_w * 2;
        let row_c = mby * 2;
        let col_c = mbx * 2;
        match code {
            Some(m) if m.cbp_chroma == 2 => {
                for c in 0..2 {
                    self.chroma[c][row_c * cw + col_c..][..2]
                        .copy_from_slice(&m.chroma_nz[c][0..2]);
                    self.chroma[c][(row_c + 1) * cw + col_c..][..2]
                        .copy_from_slice(&m.chroma_nz[c][2..4]);
                }
            }
            _ => {
                for plane in &mut self.chroma {
                    for by in 0..2 {
                        plane[(row_c + by) * cw + col_c..][..2].fill(0);
                    }
                }
            }
        }
    }
}

/// Writes macroblock (`mbx`, `mby`)'s `residual()` (its counts already [`Counts::set`]).
///
/// Reserves worst-case capacity once per macroblock (at most 27 blocks × 88 B = 2376 B < 2560 B)
/// and streams every symbol through a single MSB-aligned 64-bit register accumulator.
pub(super) fn write_residual(
    bits: &mut Bits,
    code: &MbCode,
    counts: &Counts,
    (mbx, mby): (usize, usize),
    i16: bool,
) {
    let mut raw = bits.begin_mb(2560);
    let mut cur = cavlc::Cursor::from_raw(&raw);
    // SAFETY: `raw` was reserved with 2560 bytes for the entire macroblock.
    unsafe {
        if i16 {
            cavlc::block_zigzag_cur(
                &mut cur,
                &code.luma_dc,
                0,
                code.luma_dc_mask,
                usize::from(code.luma_dc_nz),
                counts.luma_nc(mbx * 4, mby * 4),
            );
        }
        let from = usize::from(i16);
        if code.cbp_luma != 0 {
            let lw = counts.mb_w * 4;
            if mbx > 0 && mby > 0 {
                let row_base = mby * 4 * lw + mbx * 4;
                for q in 0..4 {
                    if (code.cbp_luma >> q) & 1 == 0 {
                        continue;
                    }
                    let base = q * 4;
                    for sub in 0..4 {
                        let (bx, by) = blk_xy(base + sub);
                        let idx = by * 4 + bx;
                        let c_idx = row_base + by * lw + bx;
                        let nc = (i32::from(*counts.luma.get_unchecked(c_idx - 1))
                            + i32::from(*counts.luma.get_unchecked(c_idx - lw))
                            + 1)
                            >> 1;
                        cavlc::block_zigzag_cur(
                            &mut cur,
                            code.luma.get_unchecked(idx),
                            from,
                            *code.luma_mask.get_unchecked(idx),
                            usize::from(*code.luma_nz.get_unchecked(idx)),
                            nc,
                        );
                    }
                }
            } else {
                for q in 0..4 {
                    if (code.cbp_luma >> q) & 1 == 0 {
                        continue;
                    }
                    let base = q * 4;
                    for sub in 0..4 {
                        let (bx, by) = blk_xy(base + sub);
                        let idx = by * 4 + bx;
                        cavlc::block_zigzag_cur(
                            &mut cur,
                            &code.luma[idx],
                            from,
                            code.luma_mask[idx],
                            usize::from(code.luma_nz[idx]),
                            counts.luma_nc(mbx * 4 + bx, mby * 4 + by),
                        );
                    }
                }
            }
        }
        if code.cbp_chroma > 0 {
            for dc in &code.chroma_dc {
                cavlc::block_cur(&mut cur, dc, -1);
            }
        }
        if code.cbp_chroma == 2 {
            let cw = counts.mb_w * 2;
            if mbx > 0 && mby > 0 {
                let c_row_base = mby * 2 * cw + mbx * 2;
                for (c, plane) in code.chroma_ac.iter().enumerate() {
                    let c_plane = &counts.chroma[c];
                    for (b, block) in plane.iter().enumerate() {
                        let c_idx = c_row_base + (b >> 1) * cw + (b & 1);
                        let nc = (i32::from(*c_plane.get_unchecked(c_idx - 1))
                            + i32::from(*c_plane.get_unchecked(c_idx - cw))
                            + 1)
                            >> 1;
                        cavlc::block_zigzag_cur(
                            &mut cur,
                            block,
                            1,
                            code.chroma_mask[c][b],
                            usize::from(code.chroma_nz[c][b]),
                            nc,
                        );
                    }
                }
            } else {
                for (c, plane) in code.chroma_ac.iter().enumerate() {
                    for (b, block) in plane.iter().enumerate() {
                        let nc = counts.chroma_nc(c, mbx * 2 + (b & 1), mby * 2 + (b >> 1));
                        cavlc::block_zigzag_cur(
                            &mut cur,
                            block,
                            1,
                            code.chroma_mask[c][b],
                            usize::from(code.chroma_nz[c][b]),
                            nc,
                        );
                    }
                }
            }
        }
    }
    cur.write_back(&mut raw);
    raw.finish();
}
