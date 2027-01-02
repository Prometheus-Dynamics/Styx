//! VP9 compressed header parser (VP9 spec section 6.3) producing
//! `V4L2_CID_STATELESS_VP9_COMPRESSED_HDR` (required by Hantro G2; optional on `rkvdec`).

use crate::bitstream::Result;
use crate::vp9::bool_dec::BoolDecoder;
use crate::vp9::controls::{CompressedHdr, interp_filter, reference_mode, tx_mode};
use crate::vp9::header::UncompressedHeader;

const PROB_UPDATE_PROB: u8 = 252;
const COUNT_SAT: u32 = 20;
const MAX_PROB: u8 = 255;

/// Parses the VP9 compressed header bytes starting from `initial_ctx`, returning the updated
/// [`CompressedHdr`] probability table and derived `reference_mode`.
pub fn parse_compressed_header(
    data: &[u8],
    hdr: &UncompressedHeader,
    initial_ctx: &CompressedHdr,
) -> Result<(CompressedHdr, u8)> {
    let mut dec = BoolDecoder::new(data)?;
    let mut ctx = *initial_ctx;

    // 6.3.1 read_tx_mode()
    let mode = if hdr.lossless {
        tx_mode::ONLY_4X4
    } else {
        let mut m = dec.read_literal(2)? as u8;
        if m == tx_mode::ALLOW_32X32 {
            m += u8::from(dec.read_bit()?);
        }
        m
    };
    ctx.tx_mode = mode;

    // 6.3.2 tx_mode_probs()
    if mode == tx_mode::SELECT {
        for row in &mut ctx.tx8 {
            for p in row {
                diff_update_prob(&mut dec, p)?;
            }
        }
        for row in &mut ctx.tx16 {
            for p in row {
                diff_update_prob(&mut dec, p)?;
            }
        }
        for row in &mut ctx.tx32 {
            for p in row {
                diff_update_prob(&mut dec, p)?;
            }
        }
    }

    // 6.3.3 read_coef_probs()
    let max_tx_size = mode.min(tx_mode::ALLOW_32X32) as usize;
    for tx_size in 0..=max_tx_size {
        if dec.read_bit()? {
            for plane in 0..2 {
                for is_inter in 0..2 {
                    for band in 0..6 {
                        let max_ctx = if band == 0 { 3 } else { 6 };
                        for c in 0..max_ctx {
                            for p in &mut ctx.coef[tx_size][plane][is_inter][band][c] {
                                diff_update_prob(&mut dec, p)?;
                            }
                        }
                    }
                }
            }
        }
    }

    // 6.3.4 read_skip_prob()
    for p in &mut ctx.skip {
        diff_update_prob(&mut dec, p)?;
    }

    let ref_mode = if !hdr.frame_is_intra() {
        // 6.3.5 read_inter_mode_probs()
        for row in &mut ctx.inter_mode {
            for p in row {
                diff_update_prob(&mut dec, p)?;
            }
        }

        // 6.3.6 read_interp_filter_probs()
        if hdr.ctrl.interpolation_filter == interp_filter::SWITCHABLE {
            for row in &mut ctx.interp_filter {
                for p in row {
                    diff_update_prob(&mut dec, p)?;
                }
            }
        }

        // 6.3.7 read_is_inter_probs()
        for p in &mut ctx.is_inter {
            diff_update_prob(&mut dec, p)?;
        }

        // 6.3.8 frame_reference_mode()
        let rm = if hdr.compound_reference_allowed() {
            if dec.read_bit()? {
                if dec.read_bit()? {
                    reference_mode::SELECT
                } else {
                    reference_mode::COMPOUND_REFERENCE
                }
            } else {
                reference_mode::SINGLE_REFERENCE
            }
        } else {
            reference_mode::SINGLE_REFERENCE
        };

        // 6.3.9 frame_reference_mode_probs()
        if rm == reference_mode::SELECT {
            for p in &mut ctx.comp_mode {
                diff_update_prob(&mut dec, p)?;
            }
        }
        if rm != reference_mode::COMPOUND_REFERENCE {
            for pair in &mut ctx.single_ref {
                for p in pair {
                    diff_update_prob(&mut dec, p)?;
                }
            }
        }
        if rm != reference_mode::SINGLE_REFERENCE {
            for p in &mut ctx.comp_ref {
                diff_update_prob(&mut dec, p)?;
            }
        }

        // 6.3.10 read_y_mode_probs()
        for row in &mut ctx.y_mode {
            for p in row {
                diff_update_prob(&mut dec, p)?;
            }
        }

        // 6.3.11 read_partition_probs()
        for row in &mut ctx.partition {
            for p in row {
                diff_update_prob(&mut dec, p)?;
            }
        }

        // 6.3.12 mv_probs()
        for p in &mut ctx.mv.joint {
            update_mv_prob(&mut dec, p)?;
        }
        for j in 0..2 {
            update_mv_prob(&mut dec, &mut ctx.mv.sign[j])?;
            for p in &mut ctx.mv.classes[j] {
                update_mv_prob(&mut dec, p)?;
            }
            update_mv_prob(&mut dec, &mut ctx.mv.class0_bit[j])?;
            for p in &mut ctx.mv.bits[j] {
                update_mv_prob(&mut dec, p)?;
            }
        }
        for j in 0..2 {
            for mat in &mut ctx.mv.class0_fr[j] {
                for p in mat {
                    update_mv_prob(&mut dec, p)?;
                }
            }
            for p in &mut ctx.mv.fr[j] {
                update_mv_prob(&mut dec, p)?;
            }
        }
        if hdr.allow_high_precision_mv {
            for j in 0..2 {
                update_mv_prob(&mut dec, &mut ctx.mv.class0_hp[j])?;
                update_mv_prob(&mut dec, &mut ctx.mv.hp[j])?;
            }
        }

        rm
    } else {
        reference_mode::SINGLE_REFERENCE
    };

    Ok((ctx, ref_mode))
}

#[inline]
fn diff_update_prob(dec: &mut BoolDecoder<'_>, prob: &mut u8) -> Result<()> {
    if dec.read_bool(PROB_UPDATE_PROB)? {
        let delta = decode_prob_diff(dec)?;
        *prob = inv_remap_prob(delta, *prob);
    }
    Ok(())
}

#[inline]
fn update_mv_prob(dec: &mut BoolDecoder<'_>, prob: &mut u8) -> Result<()> {
    if dec.read_bool(PROB_UPDATE_PROB)? {
        *prob = (dec.read_literal(7)? as u8) << 1 | 1;
    }
    Ok(())
}

/// `decode_prob_diff` (VP9 spec 6.3.14).
fn decode_prob_diff(dec: &mut BoolDecoder<'_>) -> Result<u8> {
    let delp = decode_subexp(dec, 255, 4)?;
    Ok(delp as u8)
}

fn decode_subexp(dec: &mut BoolDecoder<'_>, n: u32, k: u32) -> Result<u32> {
    let mut i = 0u32;
    let mut mk = 0u32;
    loop {
        let b2 = if i > 0 { k + i - 1 } else { k };
        let a = 1u32 << b2;
        if n <= mk + 3 * a {
            let rem = n - mk;
            return Ok(decode_uniform(dec, rem)? + mk);
        }
        if dec.read_bit()? {
            i += 1;
            mk += a;
        } else {
            return Ok(dec.read_literal(b2)? + mk);
        }
    }
}

fn decode_uniform(dec: &mut BoolDecoder<'_>, n: u32) -> Result<u32> {
    if n <= 1 {
        return Ok(0);
    }
    let l = 32 - n.leading_zeros();
    let m = (1u32 << l) - n;
    let v = dec.read_literal(l - 1)?;
    if v < m {
        Ok(v)
    } else {
        Ok((v << 1) - m + u32::from(dec.read_bit()?))
    }
}

/// `inv_remap_prob(delta_prob, prob)` (VP9 spec 6.3.15).
pub(crate) fn inv_remap_prob(delta_prob: u8, prob: u8) -> u8 {
    let m = u32::from(prob) - 1;
    let v = inv_recenter_nonneg(u32::from(delta_prob), m);
    let p = (v + 1).clamp(1, u32::from(MAX_PROB));
    let _ = COUNT_SAT;
    p as u8
}

#[inline]
fn inv_recenter_nonneg(v: u32, m: u32) -> u32 {
    if v > 2 * m {
        v
    } else if (v & 1) != 0 {
        m + ((v + 1) >> 1)
    } else {
        m - (v >> 1)
    }
}
