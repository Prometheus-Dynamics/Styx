//! VP9 Annex B superframe index splitter (`0xC0..=0xDF`) and uncompressed frame header parser
//! (VP9 spec section 6.2).

use crate::bitstream::{BitReader, Error, Result};
use crate::vp9::controls::{
    Frame, LoopFilter, Quantization, Segmentation, frame_flags, interp_filter, loop_filter_flags,
    reset_frame_ctx, segmentation_flags, sign_bias,
};
use crate::vp9::dpb::{DEFAULT_MODE_DELTAS, DEFAULT_REF_DELTAS, Dpb, RefSlot};

/// VP9 `frame_sync_code` bytes (VP9 spec 6.2.1).
pub const FRAME_SYNC_CODE: [u8; 3] = [0x49, 0x83, 0x42];

/// VP9 color space values (VP9 spec 6.2.2).
pub const CS_UNKNOWN: u8 = 0;
pub const CS_BT_601: u8 = 1;
pub const CS_RGB: u8 = 7;

/// VP9 `SEG_LVL_MAX` feature bit widths and signedness (VP9 spec 6.2.10).
const SEG_FEATURE_BITS: [u32; 4] = [8, 6, 2, 0];
const SEG_FEATURE_SIGNED: [bool; 4] = [true, true, false, false];

/// VP9 2-bit interpolation filter mapping (VP9 spec 6.2.7).
const INTERP_FILTER_MAP: [u8; 4] = [
    interp_filter::EIGHTTAP_SMOOTH,
    interp_filter::EIGHTTAP,
    interp_filter::EIGHTTAP_SHARP,
    interp_filter::BILINEAR,
];

/// Splits a VP9 Annex B superframe into its constituent frame slices.
///
/// If the trailing byte is not a valid superframe marker (`0xC0..=0xDF`) with a matching leading
/// marker byte, returns `vec![data]` (a single normal frame).
pub fn split_superframe(data: &[u8]) -> Result<Vec<&[u8]>> {
    let Some(&marker) = data.last() else {
        return Err(Error::Truncated);
    };
    if (marker & 0xe0) != 0xc0 {
        return Ok(vec![data]);
    }
    let bytes_per_framesize = usize::from((marker >> 3) & 0x03) + 1;
    let frames_in_superframe = usize::from(marker & 0x07) + 1;
    let index_size = 2 + frames_in_superframe * bytes_per_framesize;
    if data.len() < index_size {
        return Ok(vec![data]);
    }
    let index_start = data.len() - index_size;
    if data[index_start] != marker {
        return Ok(vec![data]);
    }

    let mut frames = Vec::with_capacity(frames_in_superframe);
    let mut offset = 0usize;
    let payload_end = index_start;
    for i in 0..frames_in_superframe {
        let sz_pos = index_start + 1 + i * bytes_per_framesize;
        let mut sz = 0usize;
        for b in 0..bytes_per_framesize {
            sz |= usize::from(data[sz_pos + b]) << (b * 8);
        }
        let end = offset
            .checked_add(sz)
            .filter(|&e| e <= payload_end)
            .ok_or(Error::Invalid("VP9 superframe frame size out of bounds"))?;
        frames.push(&data[offset..end]);
        offset = end;
    }
    Ok(frames)
}

/// Parsed VP9 uncompressed frame header (VP9 spec 6.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UncompressedHeader {
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: u8,
    pub key_frame: bool,
    pub intra_only: bool,
    pub show_frame: bool,
    pub error_resilient_mode: bool,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; 3],
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub lossless: bool,
    pub allow_high_precision_mv: bool,
    pub refresh_frame_context: bool,
    pub parallel_dec_mode: bool,
    pub frame_context_idx: u8,
    pub reset_frame_context: u8,
    pub compressed_header_size: u16,
    pub uncompressed_header_size: u16,
    pub lf_ref_deltas: [i8; 4],
    pub lf_mode_deltas: [i8; 2],
    pub ctrl: Frame,
}

impl UncompressedHeader {
    /// Returns `true` for key frames and intra-only frames.
    #[inline]
    pub const fn frame_is_intra(&self) -> bool {
        self.key_frame || self.intra_only
    }

    /// Returns `true` when VP9 compound prediction is allowed for this frame (spec 6.3.8).
    #[inline]
    pub const fn compound_reference_allowed(&self) -> bool {
        if self.frame_is_intra() {
            return false;
        }
        let sb = self.ctrl.ref_frame_sign_bias;
        let last = (sb & sign_bias::LAST) != 0;
        let gold = (sb & sign_bias::GOLDEN) != 0;
        let alt = (sb & sign_bias::ALT) != 0;
        !(last == gold && last == alt)
    }

    /// Builds the [`RefSlot`] snapshot for refreshed slots after decode succeeds.
    pub fn to_ref_slot(&self, stamp_ns: u64) -> RefSlot {
        RefSlot {
            valid: true,
            stamp_ns,
            width: self.ctrl.frame_width_minus_1.saturating_add(1),
            height: self.ctrl.frame_height_minus_1.saturating_add(1),
            subsampling_x: self.subsampling_x,
            subsampling_y: self.subsampling_y,
            bit_depth: self.ctrl.bit_depth,
        }
    }
}

/// Parses a single VP9 frame's uncompressed header (VP9 spec 6.2).
pub fn parse_uncompressed_header(data: &[u8], dpb: &Dpb) -> Result<UncompressedHeader> {
    let mut b = BitReader::new(data);
    let mut ctrl = Frame::default();

    let frame_marker = b.bits(2)?;
    if frame_marker != 2 {
        return Err(Error::Invalid("VP9 frame_marker must be 2"));
    }
    let profile_low = b.bits(1)? as u8;
    let profile_high = b.bits(1)? as u8;
    let profile = (profile_high << 1) | profile_low;
    if profile == 3 {
        let reserved = b.bits(1)?;
        if reserved != 0 {
            return Err(Error::Invalid("VP9 profile 3 reserved bit must be 0"));
        }
    }

    let show_existing_frame = b.flag()?;
    if show_existing_frame {
        let frame_to_show_map_idx = b.bits(3)? as u8;
        ctrl.profile = profile;
        return Ok(UncompressedHeader {
            show_existing_frame: true,
            frame_to_show_map_idx,
            key_frame: false,
            intra_only: false,
            show_frame: true,
            error_resilient_mode: false,
            refresh_frame_flags: 0,
            ref_frame_idx: [0; 3],
            subsampling_x: true,
            subsampling_y: true,
            lossless: false,
            allow_high_precision_mv: false,
            refresh_frame_context: false,
            parallel_dec_mode: false,
            frame_context_idx: 0,
            reset_frame_context: reset_frame_ctx::NONE,
            compressed_header_size: 0,
            uncompressed_header_size: 0,
            lf_ref_deltas: dpb.lf_ref_deltas,
            lf_mode_deltas: dpb.lf_mode_deltas,
            ctrl,
        });
    }

    let frame_type_bit = b.bits(1)?;
    let key_frame = frame_type_bit == 0;
    let show_frame = b.flag()?;
    let error_resilient_mode = b.flag()?;

    let mut intra_only = false;
    let mut reset_ctx = reset_frame_ctx::NONE;
    let mut bit_depth = 8u8;
    let mut color_range_full = false;
    let mut subsampling_x = true;
    let mut subsampling_y = true;
    let mut width_minus_1 = 0u16;
    let mut height_minus_1 = 0u16;
    let render_w_minus_1;
    let render_h_minus_1;
    let mut refresh_frame_flags = 0xffu8;
    let mut ref_frame_idx = [0u8; 3];
    let mut ref_sign_bias = 0u8;
    let mut allow_high_precision_mv = false;
    let mut interpolation_filter = interp_filter::EIGHTTAP;

    if key_frame {
        read_sync_code(&mut b)?;
        let (bd, cr, sx, sy) = read_color_config(&mut b, profile)?;
        bit_depth = bd;
        color_range_full = cr;
        subsampling_x = sx;
        subsampling_y = sy;
        let (w1, h1) = read_frame_size(&mut b)?;
        width_minus_1 = w1;
        height_minus_1 = h1;
        let (rw1, rh1) = read_render_size(&mut b, w1, h1)?;
        render_w_minus_1 = rw1;
        render_h_minus_1 = rh1;
    } else {
        if !show_frame {
            intra_only = b.flag()?;
        }
        if !error_resilient_mode {
            let raw_reset = b.bits(2)? as u8;
            reset_ctx = match raw_reset {
                2 => reset_frame_ctx::SPEC,
                3 => reset_frame_ctx::ALL,
                _ => reset_frame_ctx::NONE,
            };
        }
        if intra_only {
            read_sync_code(&mut b)?;
            if profile > 0 {
                let (bd, cr, sx, sy) = read_color_config(&mut b, profile)?;
                bit_depth = bd;
                color_range_full = cr;
                subsampling_x = sx;
                subsampling_y = sy;
            }
            refresh_frame_flags = b.bits(8)? as u8;
            let (w1, h1) = read_frame_size(&mut b)?;
            width_minus_1 = w1;
            height_minus_1 = h1;
            let (rw1, rh1) = read_render_size(&mut b, w1, h1)?;
            render_w_minus_1 = rw1;
            render_h_minus_1 = rh1;
        } else {
            refresh_frame_flags = b.bits(8)? as u8;
            for slot in &mut ref_frame_idx {
                *slot = b.bits(3)? as u8;
            }
            if b.flag()? {
                ref_sign_bias |= sign_bias::LAST;
            }
            if b.flag()? {
                ref_sign_bias |= sign_bias::GOLDEN;
            }
            if b.flag()? {
                ref_sign_bias |= sign_bias::ALT;
            }

            let mut found_ref = false;
            for &idx in &ref_frame_idx {
                if b.flag()? {
                    if let Some(slot) = dpb.slot(usize::from(idx)) {
                        width_minus_1 = slot.width.saturating_sub(1);
                        height_minus_1 = slot.height.saturating_sub(1);
                        subsampling_x = slot.subsampling_x;
                        subsampling_y = slot.subsampling_y;
                        bit_depth = slot.bit_depth;
                    }
                    found_ref = true;
                    break;
                }
            }
            if !found_ref {
                let (w1, h1) = read_frame_size(&mut b)?;
                width_minus_1 = w1;
                height_minus_1 = h1;
            }
            let (rw1, rh1) = read_render_size(&mut b, width_minus_1, height_minus_1)?;
            render_w_minus_1 = rw1;
            render_h_minus_1 = rh1;

            allow_high_precision_mv = b.flag()?;
            interpolation_filter = if b.flag()? {
                interp_filter::SWITCHABLE
            } else {
                INTERP_FILTER_MAP[b.bits(2)? as usize]
            };
        }
    }

    let (refresh_frame_context, parallel_dec_mode) = if !error_resilient_mode {
        (b.flag()?, b.flag()?)
    } else {
        (false, true)
    };
    let frame_context_idx = b.bits(2)? as u8;

    let reset_deltas = key_frame || intra_only || error_resilient_mode;
    let init_ref_deltas = if reset_deltas {
        DEFAULT_REF_DELTAS
    } else {
        dpb.lf_ref_deltas
    };
    let init_mode_deltas = if reset_deltas {
        DEFAULT_MODE_DELTAS
    } else {
        dpb.lf_mode_deltas
    };

    ctrl.lf = parse_loop_filter_params(&mut b, init_ref_deltas, init_mode_deltas)?;
    ctrl.quant = parse_quantization_params(&mut b)?;
    ctrl.seg = parse_segmentation_params(&mut b)?;

    let lossless = ctrl.quant.base_q_idx == 0
        && ctrl.quant.delta_q_y_dc == 0
        && ctrl.quant.delta_q_uv_dc == 0
        && ctrl.quant.delta_q_uv_ac == 0;

    let frame_width = u32::from(width_minus_1) + 1;
    let mi_cols = (frame_width + 7) >> 3;
    let sb64_cols = (mi_cols + 7) >> 3;
    let (tile_cols_log2, tile_rows_log2) = parse_tile_info(&mut b, sb64_cols)?;

    let compressed_header_size = b.bits(16)? as u16;
    let uncompressed_header_size = ((b.bit_pos() + 7) >> 3) as u16;

    let mut flags = 0u32;
    let mut set = |on: bool, bit: u32| {
        if on {
            flags |= bit;
        }
    };
    set(key_frame, frame_flags::KEY_FRAME);
    set(show_frame, frame_flags::SHOW_FRAME);
    set(error_resilient_mode, frame_flags::ERROR_RESILIENT);
    set(intra_only, frame_flags::INTRA_ONLY);
    set(allow_high_precision_mv, frame_flags::ALLOW_HIGH_PREC_MV);
    set(refresh_frame_context, frame_flags::REFRESH_FRAME_CTX);
    set(parallel_dec_mode, frame_flags::PARALLEL_DEC_MODE);
    set(subsampling_x, frame_flags::X_SUBSAMPLING);
    set(subsampling_y, frame_flags::Y_SUBSAMPLING);
    set(color_range_full, frame_flags::COLOR_RANGE_FULL_SWING);

    ctrl.flags = flags;
    ctrl.compressed_header_size = compressed_header_size;
    ctrl.uncompressed_header_size = uncompressed_header_size;
    ctrl.frame_width_minus_1 = width_minus_1;
    ctrl.frame_height_minus_1 = height_minus_1;
    ctrl.render_width_minus_1 = render_w_minus_1;
    ctrl.render_height_minus_1 = render_h_minus_1;
    ctrl.last_frame_ts = dpb
        .slot(usize::from(ref_frame_idx[0]))
        .map_or(0, |s| s.stamp_ns);
    ctrl.golden_frame_ts = dpb
        .slot(usize::from(ref_frame_idx[1]))
        .map_or(0, |s| s.stamp_ns);
    ctrl.alt_frame_ts = dpb
        .slot(usize::from(ref_frame_idx[2]))
        .map_or(0, |s| s.stamp_ns);
    ctrl.ref_frame_sign_bias = ref_sign_bias;
    ctrl.reset_frame_context = reset_ctx;
    ctrl.frame_context_idx = frame_context_idx;
    ctrl.profile = profile;
    ctrl.bit_depth = bit_depth;
    ctrl.interpolation_filter = interpolation_filter;
    ctrl.tile_cols_log2 = tile_cols_log2;
    ctrl.tile_rows_log2 = tile_rows_log2;

    Ok(UncompressedHeader {
        show_existing_frame: false,
        frame_to_show_map_idx: 0,
        key_frame,
        intra_only,
        show_frame,
        error_resilient_mode,
        refresh_frame_flags,
        ref_frame_idx,
        subsampling_x,
        subsampling_y,
        lossless,
        allow_high_precision_mv,
        refresh_frame_context,
        parallel_dec_mode,
        frame_context_idx,
        reset_frame_context: reset_ctx,
        compressed_header_size,
        uncompressed_header_size,
        lf_ref_deltas: ctrl.lf.ref_deltas,
        lf_mode_deltas: ctrl.lf.mode_deltas,
        ctrl,
    })
}

fn read_sync_code(b: &mut BitReader<'_>) -> Result<()> {
    let b0 = b.bits(8)? as u8;
    let b1 = b.bits(8)? as u8;
    let b2 = b.bits(8)? as u8;
    if [b0, b1, b2] != FRAME_SYNC_CODE {
        return Err(Error::Invalid("invalid VP9 frame sync code"));
    }
    Ok(())
}

fn read_color_config(b: &mut BitReader<'_>, profile: u8) -> Result<(u8, bool, bool, bool)> {
    let bit_depth = if profile >= 2 {
        if b.flag()? { 12 } else { 10 }
    } else {
        8
    };
    let color_space = b.bits(3)? as u8;
    if color_space != CS_RGB {
        let color_range_full = b.flag()?;
        let (sx, sy) = if profile == 1 || profile == 3 {
            let sx = b.flag()?;
            let sy = b.flag()?;
            b.skip(1)?; // reserved_zero
            (sx, sy)
        } else {
            (true, true)
        };
        Ok((bit_depth, color_range_full, sx, sy))
    } else {
        if profile == 1 || profile == 3 {
            b.skip(1)?; // reserved_zero
        }
        Ok((bit_depth, true, false, false))
    }
}

fn read_frame_size(b: &mut BitReader<'_>) -> Result<(u16, u16)> {
    let w = b.bits(16)? as u16;
    let h = b.bits(16)? as u16;
    Ok((w, h))
}

fn read_render_size(b: &mut BitReader<'_>, width_minus_1: u16, height_minus_1: u16) -> Result<(u16, u16)> {
    if b.flag()? {
        let rw = b.bits(16)? as u16;
        let rh = b.bits(16)? as u16;
        Ok((rw, rh))
    } else {
        Ok((width_minus_1, height_minus_1))
    }
}

fn read_signed_bits(b: &mut BitReader<'_>, n: u32) -> Result<i8> {
    let mag = b.bits(n)? as i8;
    if b.flag()? { Ok(-mag) } else { Ok(mag) }
}

fn parse_loop_filter_params(
    b: &mut BitReader<'_>,
    ref_deltas: [i8; 4],
    mode_deltas: [i8; 2],
) -> Result<LoopFilter> {
    let mut lf = LoopFilter {
        ref_deltas,
        mode_deltas,
        level: b.bits(6)? as u8,
        sharpness: b.bits(3)? as u8,
        ..LoopFilter::default()
    };
    if b.flag()? {
        lf.flags |= loop_filter_flags::DELTA_ENABLED;
        if b.flag()? {
            lf.flags |= loop_filter_flags::DELTA_UPDATE;
            for delta in &mut lf.ref_deltas {
                if b.flag()? {
                    *delta = read_signed_bits(b, 6)?;
                }
            }
            for delta in &mut lf.mode_deltas {
                if b.flag()? {
                    *delta = read_signed_bits(b, 6)?;
                }
            }
        }
    }
    Ok(lf)
}

fn read_delta_q(b: &mut BitReader<'_>) -> Result<i8> {
    if b.flag()? {
        read_signed_bits(b, 4)
    } else {
        Ok(0)
    }
}

fn parse_quantization_params(b: &mut BitReader<'_>) -> Result<Quantization> {
    Ok(Quantization {
        base_q_idx: b.bits(8)? as u8,
        delta_q_y_dc: read_delta_q(b)?,
        delta_q_uv_dc: read_delta_q(b)?,
        delta_q_uv_ac: read_delta_q(b)?,
        reserved: [0; 4],
    })
}

fn parse_segmentation_params(b: &mut BitReader<'_>) -> Result<Segmentation> {
    let mut seg = Segmentation {
        tree_probs: [255; 7],
        pred_probs: [255; 3],
        ..Segmentation::default()
    };
    if !b.flag()? {
        return Ok(seg);
    }
    seg.flags |= segmentation_flags::ENABLED;
    if b.flag()? {
        seg.flags |= segmentation_flags::UPDATE_MAP;
        for p in &mut seg.tree_probs {
            if b.flag()? {
                *p = b.bits(8)? as u8;
            }
        }
        if b.flag()? {
            seg.flags |= segmentation_flags::TEMPORAL_UPDATE;
            for p in &mut seg.pred_probs {
                if b.flag()? {
                    *p = b.bits(8)? as u8;
                }
            }
        }
    }
    if b.flag()? {
        seg.flags |= segmentation_flags::UPDATE_DATA;
        if b.flag()? {
            seg.flags |= segmentation_flags::ABS_OR_DELTA_UPDATE;
        }
        for i in 0..8 {
            for j in 0..4 {
                if b.flag()? {
                    seg.feature_enabled[i] |= 1u8 << j;
                    let bits = SEG_FEATURE_BITS[j];
                    let mag = if bits > 0 { b.bits(bits)? as i16 } else { 0 };
                    let val = if SEG_FEATURE_SIGNED[j] && b.flag()? {
                        -mag
                    } else {
                        mag
                    };
                    seg.feature_data[i][j] = val;
                }
            }
        }
    }
    Ok(seg)
}

fn parse_tile_info(b: &mut BitReader<'_>, sb64_cols: u32) -> Result<(u8, u8)> {
    const MAX_TILE_WIDTH_B64: u32 = 64;
    const MIN_TILE_WIDTH_B64: u32 = 4;

    let mut min_log2_cols = 0u32;
    while (MAX_TILE_WIDTH_B64 << min_log2_cols) < sb64_cols {
        min_log2_cols += 1;
    }
    let mut max_log2_cols = 0u32;
    while (sb64_cols >> max_log2_cols) >= MIN_TILE_WIDTH_B64 {
        max_log2_cols += 1;
    }
    if max_log2_cols > 0 {
        max_log2_cols -= 1;
    }
    let max_log2_cols = max_log2_cols.max(min_log2_cols);

    let mut tile_cols_log2 = min_log2_cols;
    while tile_cols_log2 < max_log2_cols && b.flag()? {
        tile_cols_log2 += 1;
    }

    let mut tile_rows_log2 = 0u8;
    if b.flag()? {
        tile_rows_log2 = 1;
        if b.flag()? {
            tile_rows_log2 = 2;
        }
    }
    Ok((tile_cols_log2 as u8, tile_rows_log2))
}
