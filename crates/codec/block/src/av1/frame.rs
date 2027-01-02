//! AV1 uncompressed frame header parser (AV1 spec 5.9), tile group parser (5.11), and
//! `setup_shear()` warp validity check (7.11.3.6 / 7.11.3.7).

use crate::av1::controls::{
    AR_COEFFS_SIZE, CDEF_MAX, Cdef, FilmGrain, Frame, GlobalMotion, LoopFilter, LoopRestoration,
    MAX_OPERATING_POINTS, MAX_SEGMENTS, MAX_TILE_COLS, MAX_TILE_COUNT, MAX_TILE_ROWS,
    NUM_PLANES_MAX, Quantization, REFS_PER_FRAME, SEG_LVL_MAX, Segmentation,
    TOTAL_REFS_PER_FRAME, TileGroupEntry, TileInfo, film_grain_flags, frame_flags, frame_type,
    global_motion_flags, interpolation_filter, loop_filter_flags, loop_restoration_flags,
    quantization_flags, restoration_type, segmentation_flags, tile_info_flags, tx_mode,
    warp_model,
};
use crate::av1::dpb::{DEFAULT_MODE_DELTAS, DEFAULT_REF_DELTAS, Dpb, DpbSlot, identity_gm_params};
use crate::av1::obu::Av1Bits;
use crate::av1::seq::{SELECT_INTEGER_MV, SELECT_SCREEN_CONTENT_TOOLS, SequenceHeader};
use crate::bitstream::{Error, Result};

/// `PRIMARY_REF_NONE` (AV1 5.9.2).
pub const PRIMARY_REF_NONE: u8 = 7;
/// `SUPERRES_DENOM_MIN` / `SUPERRES_NUM` (AV1 5.9.8).
pub const SUPERRES_NUM: u32 = 8;
pub const SUPERRES_DENOM_MIN: u32 = 9;
pub const SUPERRES_DENOM_BITS: u32 = 3;

/// Warp / global motion fixed-point constants (AV1 3 & 7.11.3.6).
pub const WARPEDMODEL_PREC_BITS: i32 = 16;
const WARP_PARAM_REDUCE_BITS: u32 = 6;
const GM_ABS_TRANS_BITS: u32 = 12;
const GM_ABS_TRANS_ONLY_BITS: u32 = 9;
const GM_ABS_ALPHA_BITS: u32 = 12;
const GM_TRANS_PREC_BITS: u32 = 6;
const GM_TRANS_ONLY_PREC_BITS: u32 = 3;
const GM_ALPHA_PREC_BITS: u32 = 15;
const GM_TRANS_DECODE_FACTOR: i32 = 1 << (WARPEDMODEL_PREC_BITS as u32 - GM_TRANS_PREC_BITS);
const GM_TRANS_ONLY_DECODE_FACTOR: i32 =
    1 << (WARPEDMODEL_PREC_BITS as u32 - GM_TRANS_ONLY_PREC_BITS);
const GM_ALPHA_DECODE_FACTOR: i32 = 1 << (WARPEDMODEL_PREC_BITS as u32 - GM_ALPHA_PREC_BITS);
const GM_TRANS_MAX: i32 = 1 << GM_ABS_TRANS_BITS;
const GM_TRANS_ONLY_MAX: i32 = 1 << GM_ABS_TRANS_ONLY_BITS;
const GM_ALPHA_MAX: i32 = 1 << GM_ABS_ALPHA_BITS;
const DIV_LUT_BITS: u32 = 8;
const DIV_LUT_PREC_BITS: u32 = 14;

/// Segmentation feature bit widths, signedness, and max magnitudes (AV1 5.9.14).
const SEG_FEATURE_BITS: [u32; SEG_LVL_MAX] = [8, 6, 6, 6, 6, 3, 0, 0];
const SEG_FEATURE_SIGNED: [bool; SEG_LVL_MAX] = [true, true, true, true, true, false, false, false];
const SEG_FEATURE_MAX: [i16; SEG_LVL_MAX] = [255, 63, 63, 63, 63, 7, 0, 0];

/// `Interpolation_Filter` mapping for 2-bit code (AV1 5.9.10).
const INTERP_FILTER_MAP: [u32; 4] = [
    interpolation_filter::EIGHTTAP,
    interpolation_filter::EIGHTTAP_SMOOTH,
    interpolation_filter::EIGHTTAP_SHARP,
    interpolation_filter::BILINEAR,
];

/// `Remap_Lr_Type` mapping (AV1 5.9.20).
const REMAP_LR_TYPE: [u32; 4] = [
    restoration_type::NONE,
    restoration_type::SWITCHABLE,
    restoration_type::WIENER,
    restoration_type::SGRPROJ,
];

/// Parsed AV1 uncompressed frame header plus derived V4L2 control payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: u8,
    pub display_frame_id: u32,
    pub show_frame: bool,
    pub showable_frame: bool,
    pub frame_type: u32,
    pub order_hint: u32,
    pub current_frame_id: u32,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [i8; REFS_PER_FRAME],
    pub upscaled_width: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub mi_cols: u32,
    pub mi_rows: u32,
    pub ctrl: Frame,
    pub film_grain: Option<FilmGrain>,
    /// Byte offset inside the OBU payload where tile-group data begins (when parsing `OBU_FRAME`).
    pub header_bytes: usize,
}

impl FrameHeader {
    /// Builds the [`DpbSlot`] snapshot to store in refreshed DPB slots after decode completes.
    pub fn to_dpb_slot(&self, seq: &SequenceHeader, stamp_ns: u64) -> DpbSlot {
        DpbSlot {
            valid: true,
            stamp_ns,
            order_hint: self.order_hint,
            current_frame_id: self.current_frame_id,
            frame_type: self.frame_type,
            upscaled_width: self.upscaled_width,
            frame_width: self.frame_width,
            frame_height: self.frame_height,
            render_width: self.render_width,
            render_height: self.render_height,
            mi_cols: self.mi_cols,
            mi_rows: self.mi_rows,
            subsampling_x: seq.subsampling_x,
            subsampling_y: seq.subsampling_y,
            bit_depth: seq.bit_depth,
            showable_frame: self.showable_frame,
            saved_gm_params: self.ctrl.global_motion.params,
            saved_ref_deltas: self.ctrl.loop_filter.ref_deltas,
            saved_mode_deltas: self.ctrl.loop_filter.mode_deltas,
            saved_feature_enabled: self.ctrl.segmentation.feature_enabled,
            saved_feature_data: self.ctrl.segmentation.feature_data,
            saved_film_grain: self.film_grain,
        }
    }
}

/// Parsed AV1 tile group (`OBU_TILE_GROUP` or embedded tail of `OBU_FRAME`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileGroup {
    pub tg_start: u32,
    pub tg_end: u32,
    pub entries: Vec<TileGroupEntry>,
}

/// `tile_log2(blk_size, target)` (AV1 spec 5.9.15).
#[inline]
const fn tile_log2(blk_size: u32, target: u32) -> u32 {
    let mut k = 0;
    while (blk_size << k) < target {
        k += 1;
    }
    k
}

/// `round2_signed(x, n)` (AV1 spec 4.7).
#[inline]
const fn round2_signed(x: i64, n: u32) -> i64 {
    if n == 0 {
        return x;
    }
    let offset = 1i64 << (n - 1);
    if x >= 0 {
        (x + offset) >> n
    } else {
        -((-x + offset) >> n)
    }
}

/// Exact AV1 spec 7.11.3.7 divisor lookup table entry (`Div_Lut[0..=256]`).
///
/// Matches `Div_Lut[0] = 16384`, `Div_Lut[1] = 16320`, `Div_Lut[2] = 16257`, `Div_Lut[3] = 16194`,
/// ..., `Div_Lut[256] = 8192`.
#[inline]
const fn div_lut(idx: usize) -> i32 {
    let denom = 256u32 + (idx as u32);
    (((1u32 << (DIV_LUT_BITS + DIV_LUT_PREC_BITS)) + (denom / 2)) / denom) as i32
}

/// `resolve_divisor(d)` (AV1 spec 7.11.3.7): returns `(div_shift, div_factor)`.
fn resolve_divisor(d: i64) -> (i32, i32) {
    let abs_d = d.unsigned_abs();
    let n = 63 - abs_d.leading_zeros();
    let e = abs_d - (1u64 << n);
    let f = if n > DIV_LUT_BITS {
        (e >> (n - DIV_LUT_BITS)) as usize
    } else {
        (e << (DIV_LUT_BITS - n)) as usize
    };
    let shift = n as i32 + DIV_LUT_PREC_BITS as i32;
    let mag = div_lut(f.min(256));
    let div_factor = if d < 0 { -mag } else { mag };
    (shift, div_factor)
}

/// `setup_shear(warpParams)` validity check (AV1 spec 7.11.3.6).
///
/// Returns `true` when the affine parameters decompose into valid shear parameters (`warpValid`),
/// and `false` otherwise.
pub fn setup_shear(warp_params: &[i32; 6]) -> bool {
    if warp_params[2] == 0 {
        return false;
    }
    let alpha0 = (i64::from(warp_params[2]) - (1i64 << WARPEDMODEL_PREC_BITS))
        .clamp(-32768, 32767) as i32;
    let beta0 = i64::from(warp_params[3]).clamp(-32768, 32767) as i32;

    let (div_shift, div_factor) = resolve_divisor(i64::from(warp_params[2]));
    let v = i64::from(warp_params[4]) << WARPEDMODEL_PREC_BITS;
    let gamma0 = round2_signed(v * i64::from(div_factor), div_shift as u32)
        .clamp(-32768, 32767) as i32;
    let w = i64::from(warp_params[3]) * i64::from(warp_params[4]);
    let delta0 = (i64::from(warp_params[5])
        - (1i64 << WARPEDMODEL_PREC_BITS)
        - round2_signed(w * i64::from(div_factor), div_shift as u32))
    .clamp(-32768, 32767) as i32;

    // Rounded shear values per AV1 spec 7.11.3.6 (retained for completeness / overflow checks).
    let _alpha = round2_signed(i64::from(alpha0), WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS;
    let _beta = round2_signed(i64::from(beta0), WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS;
    let _gamma = round2_signed(i64::from(gamma0), WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS;
    let _delta = round2_signed(i64::from(delta0), WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS;

    if 4 * alpha0.abs() + 7 * beta0.abs() >= (1 << WARPEDMODEL_PREC_BITS) {
        return false;
    }
    if 4 * gamma0.abs() + 4 * delta0.abs() >= (1 << WARPEDMODEL_PREC_BITS) {
        return false;
    }
    true
}

/// Parses an AV1 uncompressed frame header (AV1 spec 5.9.2).
pub fn parse_frame_header(
    payload: &[u8],
    seq: &SequenceHeader,
    dpb: &Dpb,
    prev_frame_id: u32,
) -> Result<FrameHeader> {
    let mut b = Av1Bits::new(payload);
    let mut ctrl = Frame::default();

    let id_len = if seq.frame_id_numbers_present_flag {
        seq.frame_id_length()
    } else {
        0
    };
    let all_frames: u8 = 0xff;

    let mut show_existing_frame = false;
    let mut frame_to_show_map_idx = 0u8;
    let mut display_frame_id = 0u32;
    let mut show_frame = true;
    let mut showable_frame = false;
    let mut ftype = frame_type::KEY_FRAME;
    let mut error_resilient_mode = false;
    let mut disable_cdf_update = false;
    let mut allow_screen_content_tools = false;
    let mut force_integer_mv = false;
    let mut current_frame_id = prev_frame_id;
    let mut frame_size_override_flag = false;
    let mut order_hint = 0u32;
    let mut primary_ref_frame = PRIMARY_REF_NONE;
    let mut refresh_frame_flags = all_frames;
    let mut allow_high_precision_mv = false;
    let mut is_motion_mode_switchable = false;
    let mut use_ref_frame_mvs = false;
    let disable_frame_end_update_cdf;
    let mut allow_intrabc = false;
    let mut allow_warped_motion = false;
    let mut reference_select = false;
    let mut skip_mode_allowed = false;
    let mut skip_mode_present = false;
    let reduced_tx_set;
    let mut buffer_removal_time_present = false;
    let mut frame_refs_short_signaling = false;
    let mut use_superres = false;
    let mut superres_denom = SUPERRES_NUM as u8;
    let mut ref_frame_idx = [-1i8; REFS_PER_FRAME];
    let mut interp_filter = interpolation_filter::EIGHTTAP;

    let (
        mut frame_width,
        mut frame_height,
        mut upscaled_width,
        mut render_width,
        mut render_height,
        mut mi_cols,
        mut mi_rows,
    ) = (0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32);

    if seq.reduced_still_picture_header {
        // Still picture simplified path.
        frame_width = u32::from(seq.max_frame_width_minus_1) + 1;
        frame_height = u32::from(seq.max_frame_height_minus_1) + 1;
        upscaled_width = frame_width;
        render_width = frame_width;
        render_height = frame_height;
        mi_cols = 2 * ((frame_width + 7) >> 3);
        mi_rows = 2 * ((frame_height + 7) >> 3);
        disable_frame_end_update_cdf = true;
    } else {
        show_existing_frame = b.flag()?;
        if show_existing_frame {
            frame_to_show_map_idx = b.bits(3)? as u8;
            if seq.decoder_model_info_present_flag && !seq.equal_picture_interval {
                let n = u32::from(seq.frame_presentation_time_length_minus_1) + 1;
                b.skip(n as usize)?;
            }
            if seq.frame_id_numbers_present_flag {
                display_frame_id = b.bits(u32::from(id_len))?;
            }
            let slot = dpb.slot(usize::from(frame_to_show_map_idx));
            let header_bytes = b.byte_offset_aligned()?;
            return Ok(FrameHeader {
                show_existing_frame: true,
                frame_to_show_map_idx,
                display_frame_id,
                show_frame: true,
                showable_frame: false,
                frame_type: slot.map_or(frame_type::INTER_FRAME, |s| s.frame_type),
                order_hint: slot.map_or(0, |s| s.order_hint),
                current_frame_id: display_frame_id,
                refresh_frame_flags: 0,
                ref_frame_idx: [-1; REFS_PER_FRAME],
                upscaled_width: slot.map_or(0, |s| s.upscaled_width),
                frame_width: slot.map_or(0, |s| s.frame_width),
                frame_height: slot.map_or(0, |s| s.frame_height),
                render_width: slot.map_or(0, |s| s.render_width),
                render_height: slot.map_or(0, |s| s.render_height),
                mi_cols: slot.map_or(0, |s| s.mi_cols),
                mi_rows: slot.map_or(0, |s| s.mi_rows),
                ctrl,
                film_grain: slot.and_then(|s| s.saved_film_grain),
                header_bytes,
            });
        }

        ftype = b.bits(2)?;
        let frame_is_intra =
            ftype == frame_type::INTRA_ONLY_FRAME || ftype == frame_type::KEY_FRAME;
        show_frame = b.flag()?;
        if show_frame && seq.decoder_model_info_present_flag && !seq.equal_picture_interval {
            let n = u32::from(seq.frame_presentation_time_length_minus_1) + 1;
            b.skip(n as usize)?;
        }
        showable_frame = if show_frame {
            ftype != frame_type::KEY_FRAME
        } else {
            b.flag()?
        };

        error_resilient_mode =
            if ftype == frame_type::SWITCH_FRAME || (ftype == frame_type::KEY_FRAME && show_frame) {
                true
            } else {
                b.flag()?
            };
        disable_cdf_update = b.flag()?;
        allow_screen_content_tools = if seq.seq_force_screen_content_tools == SELECT_SCREEN_CONTENT_TOOLS {
            b.flag()?
        } else {
            seq.seq_force_screen_content_tools != 0
        };
        force_integer_mv = if allow_screen_content_tools {
            if seq.seq_force_integer_mv == SELECT_INTEGER_MV {
                b.flag()?
            } else {
                seq.seq_force_integer_mv != 0
            }
        } else {
            false
        };
        if frame_is_intra {
            force_integer_mv = true;
        }
        if seq.frame_id_numbers_present_flag {
            current_frame_id = b.bits(u32::from(id_len))?;
        }
        frame_size_override_flag = if ftype == frame_type::SWITCH_FRAME {
            true
        } else {
            b.flag()?
        };
        order_hint = if seq.enable_order_hint {
            b.bits(u32::from(seq.order_hint_bits))?
        } else {
            0
        };
        primary_ref_frame = if frame_is_intra || error_resilient_mode {
            PRIMARY_REF_NONE
        } else {
            b.bits(3)? as u8
        };
        if seq.decoder_model_info_present_flag {
            buffer_removal_time_present = b.flag()?;
            if buffer_removal_time_present {
                let op_cnt = usize::from(seq.operating_points_cnt_minus_1) + 1;
                for op in 0..op_cnt.min(MAX_OPERATING_POINTS) {
                    if seq.decoder_model_present_for_op[op] {
                        let n = u32::from(seq.buffer_delay_length_minus_1) + 1;
                        ctrl.buffer_removal_time[op] = b.bits(n)?;
                    }
                }
            }
        }

        let mut frame_size_from_refs = false;
        if ftype == frame_type::SWITCH_FRAME || (ftype == frame_type::KEY_FRAME && show_frame) {
            refresh_frame_flags = all_frames;
        } else {
            refresh_frame_flags = b.bits(8)? as u8;
        }

        if (!frame_is_intra || refresh_frame_flags != all_frames)
            && error_resilient_mode
            && seq.enable_order_hint
        {
            for _ in 0..TOTAL_REFS_PER_FRAME {
                b.skip(usize::from(seq.order_hint_bits))?;
            }
        }

        if frame_is_intra {
            let (fw, fh, uw, sr, denom, mc, mr) =
                read_frame_size_and_superres(&mut b, seq, frame_size_override_flag)?;
            frame_width = fw;
            frame_height = fh;
            upscaled_width = uw;
            use_superres = sr;
            superres_denom = denom;
            mi_cols = mc;
            mi_rows = mr;
            let (rw, rh) = read_render_size(&mut b, upscaled_width, frame_height)?;
            render_width = rw;
            render_height = rh;
            if allow_screen_content_tools && upscaled_width == frame_width {
                allow_intrabc = b.flag()?;
            }
        } else {
            if seq.enable_order_hint {
                frame_refs_short_signaling = b.flag()?;
                if frame_refs_short_signaling {
                    let last_idx = b.bits(3)? as u8;
                    let gold_idx = b.bits(3)? as u8;
                    ref_frame_idx = dpb.set_frame_refs(order_hint, seq.order_hint_bits, last_idx, gold_idx);
                }
            }
            for slot in &mut ref_frame_idx {
                if !frame_refs_short_signaling {
                    *slot = b.bits(3)? as i8;
                }
                if seq.frame_id_numbers_present_flag {
                    b.skip(usize::from(seq.delta_frame_id_length_minus_2) + 2)?;
                }
            }

            if frame_size_override_flag && !error_resilient_mode {
                let mut found = false;
                let mut ref_w = 0u32;
                let mut ref_h = 0u32;
                let mut ref_rw = 0u32;
                let mut ref_rh = 0u32;
                for &idx in &ref_frame_idx {
                    if b.flag()? {
                        if let Some(s) = dpb.slot(idx.max(0) as usize) {
                            ref_w = s.upscaled_width;
                            ref_h = s.frame_height;
                            ref_rw = s.render_width;
                            ref_rh = s.render_height;
                        } else {
                            ref_w = u32::from(seq.max_frame_width_minus_1) + 1;
                            ref_h = u32::from(seq.max_frame_height_minus_1) + 1;
                            ref_rw = ref_w;
                            ref_rh = ref_h;
                        }
                        found = true;
                        break;
                    }
                }
                if found {
                    let (sr, denom) = read_superres_params(&mut b, seq)?;
                    use_superres = sr;
                    superres_denom = denom;
                    upscaled_width = ref_w;
                    frame_width = if use_superres {
                        (upscaled_width * SUPERRES_NUM + (u32::from(denom) / 2)) / u32::from(denom)
                    } else {
                        upscaled_width
                    };
                    frame_height = ref_h;
                    mi_cols = 2 * ((frame_width + 7) >> 3);
                    mi_rows = 2 * ((frame_height + 7) >> 3);
                    render_width = ref_rw;
                    render_height = ref_rh;
                    frame_size_from_refs = true;
                }
            }

            if !frame_size_from_refs {
                let (fw, fh, uw, sr, denom, mc, mr) =
                    read_frame_size_and_superres(&mut b, seq, frame_size_override_flag)?;
                frame_width = fw;
                frame_height = fh;
                upscaled_width = uw;
                use_superres = sr;
                superres_denom = denom;
                mi_cols = mc;
                mi_rows = mr;
                let (rw, rh) = read_render_size(&mut b, upscaled_width, frame_height)?;
                render_width = rw;
                render_height = rh;
            }

            allow_high_precision_mv = if force_integer_mv { false } else { b.flag()? };
            interp_filter = read_interpolation_filter(&mut b)?;
            is_motion_mode_switchable = b.flag()?;
            use_ref_frame_mvs = if error_resilient_mode || !seq.enable_ref_frame_mvs {
                false
            } else {
                b.flag()?
            };
        }

        disable_frame_end_update_cdf = if seq.reduced_still_picture_header || disable_cdf_update {
            true
        } else {
            b.flag()?
        };
    }

    let frame_is_intra = ftype == frame_type::INTRA_ONLY_FRAME || ftype == frame_type::KEY_FRAME;
    let coded_lossless;

    // tile_info() (AV1 5.9.15)
    ctrl.tile_info = parse_tile_info(&mut b, seq, mi_cols, mi_rows)?;

    // quantization_params() (AV1 5.9.12)
    ctrl.quantization = parse_quantization_params(&mut b, seq)?;

    // segmentation_params() (AV1 5.9.14)
    let prev_seg = if primary_ref_frame == PRIMARY_REF_NONE {
        None
    } else {
        ref_frame_idx
            .get(usize::from(primary_ref_frame))
            .and_then(|&i| dpb.slot(i.max(0) as usize))
            .map(|s| (s.saved_feature_enabled, s.saved_feature_data))
    };
    ctrl.segmentation = parse_segmentation_params(&mut b, primary_ref_frame, prev_seg)?;

    // Check lossless status for loop filter / cdef / lr / tx_mode.
    coded_lossless = is_coded_lossless(&ctrl.quantization, &ctrl.segmentation);
    let all_lossless = coded_lossless && frame_width == upscaled_width;

    // delta_q_params() (AV1 5.9.17)
    if ctrl.quantization.base_q_idx > 0 && b.flag()? {
        ctrl.quantization.flags |= quantization_flags::DELTA_Q_PRESENT;
        ctrl.quantization.delta_q_res = b.bits(2)? as u8;
    }

    // delta_lf_params() (AV1 5.9.18)
    let mut loop_filter_flags_bits = 0u8;
    let mut delta_lf_res = 0u8;
    if (ctrl.quantization.flags & quantization_flags::DELTA_Q_PRESENT) != 0 && !allow_intrabc {
        if b.flag()? {
            loop_filter_flags_bits |= loop_filter_flags::DELTA_LF_PRESENT;
            delta_lf_res = b.bits(2)? as u8;
            if b.flag()? {
                loop_filter_flags_bits |= loop_filter_flags::DELTA_LF_MULTI;
            }
        }
    }

    // loop_filter_params() (AV1 5.9.11)
    let prev_lf = if primary_ref_frame == PRIMARY_REF_NONE {
        None
    } else {
        ref_frame_idx
            .get(usize::from(primary_ref_frame))
            .and_then(|&i| dpb.slot(i.max(0) as usize))
            .map(|s| (s.saved_ref_deltas, s.saved_mode_deltas))
    };
    ctrl.loop_filter = parse_loop_filter_params(
        &mut b,
        seq,
        coded_lossless || allow_intrabc,
        loop_filter_flags_bits,
        delta_lf_res,
        prev_lf,
    )?;

    // cdef_params() (AV1 5.9.19)
    ctrl.cdef = parse_cdef_params(&mut b, seq, coded_lossless || allow_intrabc)?;

    // lr_params() (AV1 5.9.20)
    ctrl.loop_restoration = parse_lr_params(&mut b, seq, all_lossless || allow_intrabc)?;

    // read_tx_mode() (AV1 5.9.21)
    ctrl.tx_mode = if coded_lossless {
        tx_mode::ONLY_4X4
    } else if b.flag()? {
        tx_mode::SELECT
    } else {
        tx_mode::LARGEST
    };

    // frame_reference_mode() (AV1 5.9.22)
    if !frame_is_intra {
        reference_select = b.flag()?;
    }

    // skip_mode_params() (AV1 5.9.23)
    if !frame_is_intra && reference_select && seq.enable_order_hint {
        let mut forward_idx = -1i32;
        let mut backward_idx = -1i32;
        let mut forward_hint = 0i32;
        let mut backward_hint = 0i32;
        for i in 0..REFS_PER_FRAME {
            let slot_idx = ref_frame_idx[i];
            if slot_idx < 0 {
                continue;
            }
            let Some(slot) = dpb.slot(slot_idx as usize) else {
                continue;
            };
            let dist = crate::av1::dpb::get_relative_dist(slot.order_hint, order_hint, seq.order_hint_bits);
            if dist < 0 {
                if forward_idx < 0 || crate::av1::dpb::get_relative_dist(slot.order_hint, forward_hint as u32, seq.order_hint_bits) > 0 {
                    forward_idx = i as i32;
                    forward_hint = slot.order_hint as i32;
                }
            } else if dist > 0
                && (backward_idx < 0 || crate::av1::dpb::get_relative_dist(slot.order_hint, backward_hint as u32, seq.order_hint_bits) < 0)
            {
                backward_idx = i as i32;
                backward_hint = slot.order_hint as i32;
            }
        }
        if forward_idx >= 0 && backward_idx >= 0 {
            skip_mode_allowed = true;
            ctrl.skip_mode_frame = [(forward_idx + 1) as u8, (backward_idx + 1) as u8];
        } else if forward_idx >= 0 {
            let mut second_idx = -1i32;
            let mut second_hint = 0i32;
            for i in 0..REFS_PER_FRAME {
                let slot_idx = ref_frame_idx[i];
                if slot_idx < 0 {
                    continue;
                }
                let Some(slot) = dpb.slot(slot_idx as usize) else {
                    continue;
                };
                if crate::av1::dpb::get_relative_dist(slot.order_hint, forward_hint as u32, seq.order_hint_bits) < 0
                    && (second_idx < 0 || crate::av1::dpb::get_relative_dist(slot.order_hint, second_hint as u32, seq.order_hint_bits) > 0)
                {
                    second_idx = i as i32;
                    second_hint = slot.order_hint as i32;
                }
            }
            if second_idx >= 0 {
                skip_mode_allowed = true;
                ctrl.skip_mode_frame = [(second_idx + 1) as u8, (forward_idx + 1) as u8];
            }
        }
    }
    if skip_mode_allowed {
        skip_mode_present = b.flag()?;
    }

    // allow_warped_motion
    if !frame_is_intra && !error_resilient_mode && seq.enable_warped_motion {
        allow_warped_motion = b.flag()?;
    }

    // reduced_tx_set
    reduced_tx_set = b.flag()?;

    // global_motion_params() (AV1 5.9.24)
    let prev_gm = if primary_ref_frame == PRIMARY_REF_NONE {
        identity_gm_params()
    } else {
        ref_frame_idx
            .get(usize::from(primary_ref_frame))
            .and_then(|&i| dpb.slot(i.max(0) as usize))
            .map_or_else(identity_gm_params, |s| s.saved_gm_params)
    };
    ctrl.global_motion = parse_global_motion_params(
        &mut b,
        frame_is_intra,
        allow_high_precision_mv,
        &prev_gm,
    )?;

    // film_grain_params() (AV1 5.9.30)
    let film_grain = if seq.film_grain_params_present && (show_frame || showable_frame) {
        parse_film_grain_params(&mut b, seq, dpb)?
    } else {
        None
    };

    let header_bytes = b.byte_offset_aligned()?;

    let mut flags = 0u32;
    let mut set_flag = |on: bool, bit: u32| {
        if on {
            flags |= bit;
        }
    };
    set_flag(show_frame, frame_flags::SHOW_FRAME);
    set_flag(showable_frame, frame_flags::SHOWABLE_FRAME);
    set_flag(error_resilient_mode, frame_flags::ERROR_RESILIENT_MODE);
    set_flag(disable_cdf_update, frame_flags::DISABLE_CDF_UPDATE);
    set_flag(
        allow_screen_content_tools,
        frame_flags::ALLOW_SCREEN_CONTENT_TOOLS,
    );
    set_flag(force_integer_mv, frame_flags::FORCE_INTEGER_MV);
    set_flag(allow_intrabc, frame_flags::ALLOW_INTRABC);
    set_flag(use_superres, frame_flags::USE_SUPERRES);
    set_flag(
        allow_high_precision_mv,
        frame_flags::ALLOW_HIGH_PRECISION_MV,
    );
    set_flag(
        is_motion_mode_switchable,
        frame_flags::IS_MOTION_MODE_SWITCHABLE,
    );
    set_flag(use_ref_frame_mvs, frame_flags::USE_REF_FRAME_MVS);
    set_flag(
        disable_frame_end_update_cdf,
        frame_flags::DISABLE_FRAME_END_UPDATE_CDF,
    );
    set_flag(allow_warped_motion, frame_flags::ALLOW_WARPED_MOTION);
    set_flag(reference_select, frame_flags::REFERENCE_SELECT);
    set_flag(reduced_tx_set, frame_flags::REDUCED_TX_SET);
    set_flag(skip_mode_allowed, frame_flags::SKIP_MODE_ALLOWED);
    set_flag(skip_mode_present, frame_flags::SKIP_MODE_PRESENT);
    set_flag(frame_size_override_flag, frame_flags::FRAME_SIZE_OVERRIDE);
    set_flag(
        buffer_removal_time_present,
        frame_flags::BUFFER_REMOVAL_TIME_PRESENT,
    );
    set_flag(
        frame_refs_short_signaling,
        frame_flags::FRAME_REFS_SHORT_SIGNALING,
    );

    ctrl.superres_denom = superres_denom;
    ctrl.primary_ref_frame = primary_ref_frame;
    ctrl.flags = flags;
    ctrl.frame_type = ftype;
    ctrl.order_hint = order_hint;
    ctrl.upscaled_width = upscaled_width;
    ctrl.interpolation_filter = interp_filter;
    ctrl.frame_width_minus_1 = frame_width.saturating_sub(1);
    ctrl.frame_height_minus_1 = frame_height.saturating_sub(1);
    ctrl.render_width_minus_1 = render_width.saturating_sub(1) as u16;
    ctrl.render_height_minus_1 = render_height.saturating_sub(1) as u16;
    ctrl.current_frame_id = current_frame_id;
    ctrl.order_hints = dpb.order_hints(&ref_frame_idx);
    ctrl.reference_frame_ts = dpb.reference_frame_ts();
    ctrl.ref_frame_idx = ref_frame_idx;
    ctrl.refresh_frame_flags = refresh_frame_flags;

    Ok(FrameHeader {
        show_existing_frame,
        frame_to_show_map_idx,
        display_frame_id,
        show_frame,
        showable_frame,
        frame_type: ftype,
        order_hint,
        current_frame_id,
        refresh_frame_flags,
        ref_frame_idx,
        upscaled_width,
        frame_width,
        frame_height,
        render_width,
        render_height,
        mi_cols,
        mi_rows,
        ctrl,
        film_grain,
        header_bytes,
    })
}

fn read_frame_size_and_superres(
    b: &mut Av1Bits<'_>,
    seq: &SequenceHeader,
    frame_size_override_flag: bool,
) -> Result<(u32, u32, u32, bool, u8, u32, u32)> {
    let (upscaled_width, frame_height) = if frame_size_override_flag {
        let w = b.bits(u32::from(seq.frame_width_bits_minus_1) + 1)? + 1;
        let h = b.bits(u32::from(seq.frame_height_bits_minus_1) + 1)? + 1;
        (w, h)
    } else {
        (
            u32::from(seq.max_frame_width_minus_1) + 1,
            u32::from(seq.max_frame_height_minus_1) + 1,
        )
    };
    let (use_superres, superres_denom) = read_superres_params(b, seq)?;
    let frame_width = if use_superres {
        (upscaled_width * SUPERRES_NUM + (u32::from(superres_denom) / 2)) / u32::from(superres_denom)
    } else {
        upscaled_width
    };
    let mi_cols = 2 * ((frame_width + 7) >> 3);
    let mi_rows = 2 * ((frame_height + 7) >> 3);
    Ok((
        frame_width,
        frame_height,
        upscaled_width,
        use_superres,
        superres_denom,
        mi_cols,
        mi_rows,
    ))
}

fn read_superres_params(b: &mut Av1Bits<'_>, seq: &SequenceHeader) -> Result<(bool, u8)> {
    let use_superres = if seq.enable_superres { b.flag()? } else { false };
    let denom = if use_superres {
        b.bits(SUPERRES_DENOM_BITS)? + SUPERRES_DENOM_MIN
    } else {
        SUPERRES_NUM
    };
    Ok((use_superres, denom as u8))
}

fn read_render_size(
    b: &mut Av1Bits<'_>,
    upscaled_width: u32,
    frame_height: u32,
) -> Result<(u32, u32)> {
    if b.flag()? {
        Ok((b.bits(16)? + 1, b.bits(16)? + 1))
    } else {
        Ok((upscaled_width, frame_height))
    }
}

fn read_interpolation_filter(b: &mut Av1Bits<'_>) -> Result<u32> {
    if b.flag()? {
        Ok(interpolation_filter::SWITCHABLE)
    } else {
        Ok(INTERP_FILTER_MAP[b.bits(2)? as usize])
    }
}

fn parse_tile_info(
    b: &mut Av1Bits<'_>,
    seq: &SequenceHeader,
    mi_cols: u32,
    mi_rows: u32,
) -> Result<TileInfo> {
    let mut info = TileInfo::default();
    let sb_cols = if seq.use_128x128_superblock {
        (mi_cols + 31) >> 5
    } else {
        (mi_cols + 15) >> 4
    };
    let sb_rows = if seq.use_128x128_superblock {
        (mi_rows + 31) >> 5
    } else {
        (mi_rows + 15) >> 4
    };
    let sb_shift = if seq.use_128x128_superblock { 5 } else { 4 };
    let sb_size = sb_shift + 2;
    let max_tile_width_sb = 4096u32 >> sb_size;
    let max_tile_area_sb = (4096u32 * 2304u32) >> (2 * sb_size);
    let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
    let max_log2_tile_cols = tile_log2(1, sb_cols.min(MAX_TILE_COLS as u32));
    let max_log2_tile_rows = tile_log2(1, sb_rows.min(MAX_TILE_ROWS as u32));
    let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));

    let uniform = b.flag()?;
    let mut tile_cols_log2 = min_log2_tile_cols;
    let mut tile_rows_log2;
    let mut tile_cols = 0usize;
    let mut tile_rows = 0usize;

    if uniform {
        info.flags |= tile_info_flags::UNIFORM_TILE_SPACING;
        while tile_cols_log2 < max_log2_tile_cols {
            if !b.flag()? {
                break;
            }
            tile_cols_log2 += 1;
        }
        let tile_width_sb = (sb_cols + (1 << tile_cols_log2) - 1) >> tile_cols_log2;
        let mut start_sb = 0u32;
        while start_sb < sb_cols && tile_cols < MAX_TILE_COLS {
            info.mi_col_starts[tile_cols] = start_sb << sb_shift;
            let w_sb = tile_width_sb.min(sb_cols - start_sb);
            info.width_in_sbs_minus_1[tile_cols] = w_sb.saturating_sub(1);
            start_sb += tile_width_sb;
            tile_cols += 1;
        }
        info.mi_col_starts[tile_cols] = mi_cols;

        let min_log2_tile_rows = min_log2_tiles.saturating_sub(tile_cols_log2);
        tile_rows_log2 = min_log2_tile_rows;
        while tile_rows_log2 < max_log2_tile_rows {
            if !b.flag()? {
                break;
            }
            tile_rows_log2 += 1;
        }
        let tile_height_sb = (sb_rows + (1 << tile_rows_log2) - 1) >> tile_rows_log2;
        start_sb = 0;
        while start_sb < sb_rows && tile_rows < MAX_TILE_ROWS {
            info.mi_row_starts[tile_rows] = start_sb << sb_shift;
            let h_sb = tile_height_sb.min(sb_rows - start_sb);
            info.height_in_sbs_minus_1[tile_rows] = h_sb.saturating_sub(1);
            start_sb += tile_height_sb;
            tile_rows += 1;
        }
        info.mi_row_starts[tile_rows] = mi_rows;
    } else {
        let mut widest_tile_sb = 0u32;
        let mut start_sb = 0u32;
        while start_sb < sb_cols && tile_cols < MAX_TILE_COLS {
            info.mi_col_starts[tile_cols] = start_sb << sb_shift;
            let max_width = (sb_cols - start_sb).min(max_tile_width_sb);
            let width_in_sbs_minus_1 = b.ns(max_width)?;
            let size_sb = width_in_sbs_minus_1 + 1;
            info.width_in_sbs_minus_1[tile_cols] = width_in_sbs_minus_1;
            widest_tile_sb = widest_tile_sb.max(size_sb);
            start_sb += size_sb;
            tile_cols += 1;
        }
        info.mi_col_starts[tile_cols] = mi_cols;
        tile_cols_log2 = tile_log2(1, tile_cols as u32);

        let max_tile_height_sb = if min_log2_tiles > 0 {
            (max_tile_area_sb >> (min_log2_tiles - 1)).max(1)
        } else {
            max_tile_area_sb
        };
        let max_tile_height_sb = (max_tile_height_sb / widest_tile_sb.max(1)).max(1);
        start_sb = 0;
        while start_sb < sb_rows && tile_rows < MAX_TILE_ROWS {
            info.mi_row_starts[tile_rows] = start_sb << sb_shift;
            let max_height = (sb_rows - start_sb).min(max_tile_height_sb);
            let height_in_sbs_minus_1 = b.ns(max_height)?;
            let size_sb = height_in_sbs_minus_1 + 1;
            info.height_in_sbs_minus_1[tile_rows] = height_in_sbs_minus_1;
            start_sb += size_sb;
            tile_rows += 1;
        }
        info.mi_row_starts[tile_rows] = mi_rows;
        tile_rows_log2 = tile_log2(1, tile_rows as u32);
    }

    if tile_cols * tile_rows > MAX_TILE_COUNT {
        return Err(Error::Invalid("AV1 tile count exceeds MAX_TILE_COUNT (512)"));
    }

    info.tile_cols = tile_cols as u8;
    info.tile_rows = tile_rows as u8;
    if tile_cols_log2 > 0 || tile_rows_log2 > 0 {
        info.context_update_tile_id = b.bits(tile_cols_log2 + tile_rows_log2)? as u8;
        let tile_size_bytes_minus_1 = b.bits(2)? as u8;
        info.tile_size_bytes = tile_size_bytes_minus_1 + 1;
    } else {
        info.context_update_tile_id = 0;
        info.tile_size_bytes = 0;
    }
    Ok(info)
}

fn read_delta_q(b: &mut Av1Bits<'_>) -> Result<i8> {
    if b.flag()? {
        Ok(b.su(7)? as i8)
    } else {
        Ok(0)
    }
}

fn parse_quantization_params(b: &mut Av1Bits<'_>, seq: &SequenceHeader) -> Result<Quantization> {
    let mut q = Quantization::default();
    q.base_q_idx = b.bits(8)? as u8;
    q.delta_q_y_dc = read_delta_q(b)?;
    if seq.num_planes() > 1 {
        let diff_uv_delta = if seq.separate_uv_delta_q {
            b.flag()?
        } else {
            false
        };
        if diff_uv_delta {
            q.flags |= quantization_flags::DIFF_UV_DELTA;
        }
        q.delta_q_u_dc = read_delta_q(b)?;
        q.delta_q_u_ac = read_delta_q(b)?;
        if diff_uv_delta {
            q.delta_q_v_dc = read_delta_q(b)?;
            q.delta_q_v_ac = read_delta_q(b)?;
        } else {
            q.delta_q_v_dc = q.delta_q_u_dc;
            q.delta_q_v_ac = q.delta_q_u_ac;
        }
    }
    if b.flag()? {
        q.flags |= quantization_flags::USING_QMATRIX;
        q.qm_y = b.bits(4)? as u8;
        q.qm_u = b.bits(4)? as u8;
        q.qm_v = if seq.separate_uv_delta_q {
            b.bits(4)? as u8
        } else {
            q.qm_u
        };
    }
    Ok(q)
}

fn parse_segmentation_params(
    b: &mut Av1Bits<'_>,
    primary_ref_frame: u8,
    prev: Option<([u8; MAX_SEGMENTS], [[i16; SEG_LVL_MAX]; MAX_SEGMENTS])>,
) -> Result<Segmentation> {
    let mut seg = Segmentation::default();
    if !b.flag()? {
        return Ok(seg);
    }
    seg.flags |= segmentation_flags::ENABLED;
    let update_data = if primary_ref_frame == PRIMARY_REF_NONE {
        seg.flags |= segmentation_flags::UPDATE_MAP | segmentation_flags::UPDATE_DATA;
        true
    } else {
        if b.flag()? {
            seg.flags |= segmentation_flags::UPDATE_MAP;
            if b.flag()? {
                seg.flags |= segmentation_flags::TEMPORAL_UPDATE;
            }
        }
        let upd = b.flag()?;
        if upd {
            seg.flags |= segmentation_flags::UPDATE_DATA;
        }
        upd
    };
    if update_data {
        for i in 0..MAX_SEGMENTS {
            for j in 0..SEG_LVL_MAX {
                if b.flag()? {
                    seg.feature_enabled[i] |= 1u8 << j;
                    let bits = SEG_FEATURE_BITS[j];
                    let raw = if bits > 0 { b.bits(bits)? as i16 } else { 0 };
                    let val = if SEG_FEATURE_SIGNED[j] && b.flag()? {
                        -raw
                    } else {
                        raw
                    };
                    let max_mag = SEG_FEATURE_MAX[j];
                    seg.feature_data[i][j] = val.clamp(-max_mag, max_mag);
                    seg.last_active_seg_id = i as u8;
                    if j >= 5 {
                        seg.flags |= segmentation_flags::SEG_ID_PRE_SKIP;
                    }
                }
            }
        }
    } else if let Some((fe, fd)) = prev {
        seg.feature_enabled = fe;
        seg.feature_data = fd;
        for (i, &mask) in fe.iter().enumerate() {
            if mask != 0 {
                seg.last_active_seg_id = i as u8;
                if (mask & 0xe0) != 0 {
                    seg.flags |= segmentation_flags::SEG_ID_PRE_SKIP;
                }
            }
        }
    }
    Ok(seg)
}

fn is_coded_lossless(q: &Quantization, seg: &Segmentation) -> bool {
    let seg_enabled = (seg.flags & segmentation_flags::ENABLED) != 0;
    for i in 0..MAX_SEGMENTS {
        let qindex = if seg_enabled && (seg.feature_enabled[i] & 1) != 0 {
            (i16::from(q.base_q_idx) + seg.feature_data[i][0]).clamp(0, 255)
        } else {
            i16::from(q.base_q_idx)
        };
        let lossless = qindex == 0
            && q.delta_q_y_dc == 0
            && q.delta_q_u_dc == 0
            && q.delta_q_u_ac == 0
            && q.delta_q_v_dc == 0
            && q.delta_q_v_ac == 0;
        if !lossless {
            return false;
        }
    }
    true
}

fn parse_loop_filter_params(
    b: &mut Av1Bits<'_>,
    seq: &SequenceHeader,
    skip_lf: bool,
    initial_flags: u8,
    delta_lf_res: u8,
    prev: Option<([i8; TOTAL_REFS_PER_FRAME], [i8; 2])>,
) -> Result<LoopFilter> {
    let mut lf = LoopFilter {
        flags: initial_flags,
        ref_deltas: prev.map_or(DEFAULT_REF_DELTAS, |p| p.0),
        mode_deltas: prev.map_or(DEFAULT_MODE_DELTAS, |p| p.1),
        delta_lf_res,
        ..LoopFilter::default()
    };
    if skip_lf {
        return Ok(lf);
    }
    lf.level[0] = b.bits(6)? as u8;
    lf.level[1] = b.bits(6)? as u8;
    if seq.num_planes() > 1 && (lf.level[0] != 0 || lf.level[1] != 0) {
        lf.level[2] = b.bits(6)? as u8;
        lf.level[3] = b.bits(6)? as u8;
    }
    lf.sharpness = b.bits(3)? as u8;
    if b.flag()? {
        lf.flags |= loop_filter_flags::DELTA_ENABLED;
        if b.flag()? {
            lf.flags |= loop_filter_flags::DELTA_UPDATE;
            for delta in &mut lf.ref_deltas {
                if b.flag()? {
                    *delta = b.su(7)? as i8;
                }
            }
            for delta in &mut lf.mode_deltas {
                if b.flag()? {
                    *delta = b.su(7)? as i8;
                }
            }
        }
    }
    Ok(lf)
}

fn parse_cdef_params(b: &mut Av1Bits<'_>, seq: &SequenceHeader, skip_cdef: bool) -> Result<Cdef> {
    let mut cdef = Cdef::default();
    if skip_cdef || !seq.enable_cdef {
        return Ok(cdef);
    }
    cdef.damping_minus_3 = b.bits(2)? as u8;
    cdef.bits = b.bits(2)? as u8;
    let count = 1usize << cdef.bits;
    for i in 0..count.min(CDEF_MAX) {
        cdef.y_pri_strength[i] = b.bits(4)? as u8;
        cdef.y_sec_strength[i] = b.bits(2)? as u8;
        if seq.num_planes() > 1 {
            cdef.uv_pri_strength[i] = b.bits(4)? as u8;
            cdef.uv_sec_strength[i] = b.bits(2)? as u8;
        }
    }
    Ok(cdef)
}

fn parse_lr_params(
    b: &mut Av1Bits<'_>,
    seq: &SequenceHeader,
    skip_lr: bool,
) -> Result<LoopRestoration> {
    let mut lr = LoopRestoration::default();
    if skip_lr || !seq.enable_restoration {
        return Ok(lr);
    }
    let mut uses_lr = false;
    let mut uses_chroma_lr = false;
    for i in 0..seq.num_planes().min(NUM_PLANES_MAX) {
        let lr_type = REMAP_LR_TYPE[b.bits(2)? as usize];
        lr.frame_restoration_type[i] = lr_type;
        if lr_type != restoration_type::NONE {
            uses_lr = true;
            if i > 0 {
                uses_chroma_lr = true;
            }
        }
    }
    if uses_lr {
        lr.flags |= loop_restoration_flags::USES_LR;
        if uses_chroma_lr {
            lr.flags |= loop_restoration_flags::USES_CHROMA_LR;
        }
        let mut lr_unit_shift = if seq.use_128x128_superblock {
            b.bits(1)? as u8
        } else {
            let first = b.bits(1)? as u8;
            if first != 0 {
                first + b.bits(1)? as u8
            } else {
                0
            }
        };
        if seq.use_128x128_superblock {
            lr_unit_shift += 1;
        }
        lr.lr_unit_shift = lr_unit_shift;
        lr.lr_uv_shift = if seq.subsampling_x && seq.subsampling_y && uses_chroma_lr {
            b.bits(1)? as u8
        } else {
            0
        };
        let y_size = 1u32 << (6 + lr_unit_shift);
        lr.loop_restoration_size[0] = y_size;
        lr.loop_restoration_size[1] = y_size >> lr.lr_uv_shift;
        lr.loop_restoration_size[2] = y_size >> lr.lr_uv_shift;
    }
    Ok(lr)
}

fn decode_subexp(b: &mut Av1Bits<'_>, num_syms: u32) -> Result<u32> {
    let mut i = 0u32;
    let mut mk = 0u32;
    let k = 3u32;
    loop {
        let b2 = if i > 0 { k + i - 1 } else { k };
        let a = 1u32 << b2;
        if num_syms <= mk + 3 * a {
            return Ok(b.ns(num_syms - mk)? + mk);
        }
        if b.flag()? {
            i += 1;
            mk += a;
        } else {
            return Ok(b.bits(b2)? + mk);
        }
    }
}

fn inv_recenter_nonneg(v: u32, m: u32) -> u32 {
    if v > 2 * m {
        v
    } else if (v & 1) != 0 {
        m + ((v + 1) >> 1)
    } else {
        m - (v >> 1)
    }
}

fn decode_unsigned_subexp_with_ref(b: &mut Av1Bits<'_>, mx: u32, r: u32) -> Result<u32> {
    let v = decode_subexp(b, mx)?;
    if (r << 1) <= mx {
        Ok(inv_recenter_nonneg(v, r))
    } else {
        Ok(mx - 1 - inv_recenter_nonneg(v, mx - 1 - r))
    }
}

fn decode_signed_subexp_with_ref(b: &mut Av1Bits<'_>, low: i32, high: i32, r: i32) -> Result<i32> {
    let mx = (high - low) as u32;
    let ref_val = (r - low) as u32;
    Ok(decode_unsigned_subexp_with_ref(b, mx, ref_val)? as i32 + low)
}

fn read_global_param(
    b: &mut Av1Bits<'_>,
    gm_type: u32,
    idx: usize,
    prev_val: i32,
    allow_high_precision_mv: bool,
) -> Result<i32> {
    let (abs_bits, prec_bits, round_bits, sub) = if idx < 2 {
        if gm_type == warp_model::TRANSLATION {
            let prec_diff = WARPEDMODEL_PREC_BITS as u32 - GM_TRANS_ONLY_PREC_BITS;
            let prec_diff = if allow_high_precision_mv {
                prec_diff
            } else {
                prec_diff + 1
            };
            (
                GM_ABS_TRANS_ONLY_BITS - u32::from(!allow_high_precision_mv),
                GM_TRANS_ONLY_PREC_BITS - u32::from(!allow_high_precision_mv),
                prec_diff,
                0i32,
            )
        } else {
            (
                GM_ABS_TRANS_BITS,
                GM_TRANS_PREC_BITS,
                WARPEDMODEL_PREC_BITS as u32 - GM_TRANS_PREC_BITS,
                0i32,
            )
        }
    } else {
        (
            GM_ABS_ALPHA_BITS,
            GM_ALPHA_PREC_BITS,
            WARPEDMODEL_PREC_BITS as u32 - GM_ALPHA_PREC_BITS,
            if idx == 2 || idx == 5 { 1i32 << GM_ALPHA_PREC_BITS } else { 0 },
        )
    };
    let _ = prec_bits;
    let mx = 1i32 << abs_bits;
    let r = (prev_val >> round_bits) - sub;
    let decoded = decode_signed_subexp_with_ref(b, -mx, mx + 1, r)?;
    let _ = (GM_TRANS_DECODE_FACTOR, GM_TRANS_ONLY_DECODE_FACTOR, GM_ALPHA_DECODE_FACTOR, GM_TRANS_MAX, GM_TRANS_ONLY_MAX, GM_ALPHA_MAX);
    Ok((decoded + sub) << round_bits)
}

fn parse_global_motion_params(
    b: &mut Av1Bits<'_>,
    frame_is_intra: bool,
    allow_high_precision_mv: bool,
    prev_gm_params: &[[i32; 6]; TOTAL_REFS_PER_FRAME],
) -> Result<GlobalMotion> {
    let mut gm = GlobalMotion {
        params: identity_gm_params(),
        ..GlobalMotion::default()
    };
    if frame_is_intra {
        return Ok(gm);
    }
    for ref_idx in 1..TOTAL_REFS_PER_FRAME {
        let is_global = b.flag()?;
        if !is_global {
            gm.r#type[ref_idx] = warp_model::IDENTITY;
            continue;
        }
        let mut flags = global_motion_flags::IS_GLOBAL;
        let is_rot_zoom = b.flag()?;
        let gm_type = if is_rot_zoom {
            flags |= global_motion_flags::IS_ROT_ZOOM;
            warp_model::ROTZOOM
        } else if b.flag()? {
            flags |= global_motion_flags::IS_TRANSLATION;
            warp_model::TRANSLATION
        } else {
            warp_model::AFFINE
        };
        gm.flags[ref_idx] = flags;
        gm.r#type[ref_idx] = gm_type;

        if gm_type >= warp_model::ROTZOOM {
            gm.params[ref_idx][2] =
                read_global_param(b, gm_type, 2, prev_gm_params[ref_idx][2], allow_high_precision_mv)?;
            gm.params[ref_idx][3] =
                read_global_param(b, gm_type, 3, prev_gm_params[ref_idx][3], allow_high_precision_mv)?;
            if gm_type == warp_model::AFFINE {
                gm.params[ref_idx][4] = read_global_param(
                    b,
                    gm_type,
                    4,
                    prev_gm_params[ref_idx][4],
                    allow_high_precision_mv,
                )?;
                gm.params[ref_idx][5] = read_global_param(
                    b,
                    gm_type,
                    5,
                    prev_gm_params[ref_idx][5],
                    allow_high_precision_mv,
                )?;
            } else {
                gm.params[ref_idx][4] = -gm.params[ref_idx][3];
                gm.params[ref_idx][5] = gm.params[ref_idx][2];
            }
        }
        if gm_type >= warp_model::TRANSLATION {
            gm.params[ref_idx][0] =
                read_global_param(b, gm_type, 0, prev_gm_params[ref_idx][0], allow_high_precision_mv)?;
            gm.params[ref_idx][1] =
                read_global_param(b, gm_type, 1, prev_gm_params[ref_idx][1], allow_high_precision_mv)?;
        }
        if !setup_shear(&gm.params[ref_idx]) {
            gm.invalid |= 1u8 << ref_idx;
        }
    }
    Ok(gm)
}

fn parse_film_grain_params(
    b: &mut Av1Bits<'_>,
    seq: &SequenceHeader,
    dpb: &Dpb,
) -> Result<Option<FilmGrain>> {
    let apply_grain = b.flag()?;
    if !apply_grain {
        return Ok(None);
    }
    let mut fg = FilmGrain::default();
    fg.flags |= film_grain_flags::APPLY_GRAIN;
    fg.grain_seed = b.bits(16)? as u16;
    let update_grain = b.flag()?;
    if update_grain {
        fg.flags |= film_grain_flags::UPDATE_GRAIN;
    } else {
        fg.film_grain_params_ref_idx = b.bits(3)? as u8;
        let seed = fg.grain_seed;
        if let Some(prev) = dpb
            .slot(usize::from(fg.film_grain_params_ref_idx))
            .and_then(|s| s.saved_film_grain)
        {
            fg = prev;
            fg.grain_seed = seed;
            fg.flags |= film_grain_flags::APPLY_GRAIN;
            fg.flags &= !film_grain_flags::UPDATE_GRAIN;
        }
        return Ok(Some(fg));
    }

    fg.num_y_points = b.bits(4)? as u8;
    for i in 0..usize::from(fg.num_y_points) {
        fg.point_y_value[i] = b.bits(8)? as u8;
        fg.point_y_scaling[i] = b.bits(8)? as u8;
    }
    let chroma_scaling_from_luma = if seq.mono_chrome {
        false
    } else {
        b.flag()?
    };
    if chroma_scaling_from_luma {
        fg.flags |= film_grain_flags::CHROMA_SCALING_FROM_LUMA;
    }
    if !seq.mono_chrome && !chroma_scaling_from_luma {
        fg.num_cb_points = b.bits(4)? as u8;
        for i in 0..usize::from(fg.num_cb_points) {
            fg.point_cb_value[i] = b.bits(8)? as u8;
            fg.point_cb_scaling[i] = b.bits(8)? as u8;
        }
        fg.num_cr_points = b.bits(4)? as u8;
        for i in 0..usize::from(fg.num_cr_points) {
            fg.point_cr_value[i] = b.bits(8)? as u8;
            fg.point_cr_scaling[i] = b.bits(8)? as u8;
        }
    }
    fg.grain_scaling_minus_8 = b.bits(2)? as u8;
    fg.ar_coeff_lag = b.bits(2)? as u8;
    let num_pos_luma = (2 * usize::from(fg.ar_coeff_lag) * (usize::from(fg.ar_coeff_lag) + 1))
        .min(AR_COEFFS_SIZE);
    if fg.num_y_points > 0 {
        for i in 0..num_pos_luma {
            fg.ar_coeffs_y_plus_128[i] = b.bits(8)? as u8;
        }
    }
    let num_pos_chroma = (num_pos_luma + usize::from(fg.num_y_points > 0)).min(AR_COEFFS_SIZE);
    if chroma_scaling_from_luma || fg.num_cb_points > 0 {
        for i in 0..num_pos_chroma {
            fg.ar_coeffs_cb_plus_128[i] = b.bits(8)? as u8;
        }
    }
    if chroma_scaling_from_luma || fg.num_cr_points > 0 {
        for i in 0..num_pos_chroma {
            fg.ar_coeffs_cr_plus_128[i] = b.bits(8)? as u8;
        }
    }
    fg.ar_coeff_shift_minus_6 = b.bits(2)? as u8;
    fg.grain_scale_shift = b.bits(2)? as u8;
    if fg.num_cb_points > 0 {
        fg.cb_mult = b.bits(8)? as u8;
        fg.cb_luma_mult = b.bits(8)? as u8;
        fg.cb_offset = b.bits(9)? as u16;
    }
    if fg.num_cr_points > 0 {
        fg.cr_mult = b.bits(8)? as u8;
        fg.cr_luma_mult = b.bits(8)? as u8;
        fg.cr_offset = b.bits(9)? as u16;
    }
    if b.flag()? {
        fg.flags |= film_grain_flags::OVERLAP;
    }
    if b.flag()? {
        fg.flags |= film_grain_flags::CLIP_TO_RESTRICTED_RANGE;
    }
    Ok(Some(fg))
}

/// Parses an AV1 tile group payload (AV1 spec 5.11.1), computing byte offsets relative to
/// `base_offset` (the offset of `payload[0]` inside the decoder's `SLOT_SOURCE` buffer).
pub fn parse_tile_group(
    payload: &[u8],
    tile_info: &TileInfo,
    base_offset: usize,
) -> Result<TileGroup> {
    let tile_cols = usize::from(tile_info.tile_cols).max(1);
    let tile_rows = usize::from(tile_info.tile_rows).max(1);
    let num_tiles = tile_cols * tile_rows;
    if num_tiles > MAX_TILE_COUNT {
        return Err(Error::Invalid("tile count exceeds MAX_TILE_COUNT (512)"));
    }

    let mut pos = 0usize;
    let (tg_start, tg_end) = if num_tiles > 1 {
        let mut b = Av1Bits::new(payload);
        let tile_start_and_end_present = b.flag()?;
        let (s, e) = if tile_start_and_end_present {
            let tile_bits = tile_log2(1, tile_cols as u32) + tile_log2(1, tile_rows as u32);
            let s = b.bits(tile_bits)? as usize;
            let e = b.bits(tile_bits)? as usize;
            (s, e)
        } else {
            (0, num_tiles - 1)
        };
        pos = b.byte_offset_aligned()?;
        (s, e)
    } else {
        (0, 0)
    };

    if tg_start > tg_end || tg_end >= num_tiles {
        return Err(Error::Invalid("tile group range out of bounds"));
    }

    let mut entries = Vec::with_capacity(tg_end - tg_start + 1);
    for tile_num in tg_start..=tg_end {
        let tile_size = if tile_num == tg_end {
            if pos > payload.len() {
                return Err(Error::Truncated);
            }
            payload.len() - pos
        } else {
            let size_bytes = usize::from(tile_info.tile_size_bytes);
            if size_bytes == 0 || pos + size_bytes > payload.len() {
                return Err(Error::Truncated);
            }
            let mut sz = 0usize;
            for i in 0..size_bytes {
                sz |= usize::from(payload[pos + i]) << (i * 8);
            }
            pos += size_bytes;
            let tile_size = sz
                .checked_add(1)
                .ok_or(Error::Invalid("tile_size overflow"))?;
            if pos + tile_size > payload.len() {
                return Err(Error::Truncated);
            }
            tile_size
        };

        entries.push(TileGroupEntry {
            tile_offset: u32::try_from(base_offset + pos)
                .map_err(|_| Error::Invalid("tile_offset overflow"))?,
            tile_size: u32::try_from(tile_size)
                .map_err(|_| Error::Invalid("tile_size overflow"))?,
            tile_row: (tile_num / tile_cols) as u32,
            tile_col: (tile_num % tile_cols) as u32,
        });
        pos += tile_size;
    }

    Ok(TileGroup {
        tg_start: tg_start as u32,
        tg_end: tg_end as u32,
        entries,
    })
}
