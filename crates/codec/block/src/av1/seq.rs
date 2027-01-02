//! AV1 Sequence Header OBU parser (AV1 spec 5.5).

use crate::av1::obu::Av1Bits;
use crate::bitstream::{Error, Result};

/// `MAX_OPERATING_POINTS` (`1 << 5`).
pub const MAX_OPERATING_POINTS: usize = 32;
/// Sentinel indicating `seq_force_screen_content_tools` / `seq_force_integer_mv` is chosen per frame.
pub const SELECT_SCREEN_CONTENT_TOOLS: u8 = 2;
pub const SELECT_INTEGER_MV: u8 = 2;

/// Color description constants (AV1 spec 6.4.2).
pub const CP_BT_709: u8 = 1;
pub const CP_UNSPECIFIED: u8 = 2;
pub const TC_UNSPECIFIED: u8 = 2;
pub const TC_SRGB: u8 = 13;
pub const MC_IDENTITY: u8 = 0;
pub const MC_UNSPECIFIED: u8 = 2;

/// Parsed AV1 Sequence Header (`OBU_SEQUENCE_HEADER`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SequenceHeader {
    pub seq_profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub timing_info_present_flag: bool,
    pub decoder_model_info_present_flag: bool,
    pub buffer_delay_length_minus_1: u8,
    pub frame_presentation_time_length_minus_1: u8,
    pub equal_picture_interval: bool,
    pub initial_display_delay_present_flag: bool,
    pub operating_points_cnt_minus_1: u8,
    pub operating_point_idc: [u16; MAX_OPERATING_POINTS],
    pub seq_level_idx: [u8; MAX_OPERATING_POINTS],
    pub seq_tier: [u8; MAX_OPERATING_POINTS],
    pub decoder_model_present_for_op: [bool; MAX_OPERATING_POINTS],
    pub frame_width_bits_minus_1: u8,
    pub frame_height_bits_minus_1: u8,
    pub max_frame_width_minus_1: u16,
    pub max_frame_height_minus_1: u16,
    pub frame_id_numbers_present_flag: bool,
    pub delta_frame_id_length_minus_2: u8,
    pub additional_frame_id_length_minus_1: u8,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    pub enable_order_hint: bool,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    pub seq_choose_screen_content_tools: bool,
    pub seq_force_screen_content_tools: u8,
    pub seq_choose_integer_mv: bool,
    pub seq_force_integer_mv: u8,
    pub order_hint_bits_minus_1: u8,
    /// `0` when `enable_order_hint` is false, otherwise `order_hint_bits_minus_1 + 1`.
    pub order_hint_bits: u8,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub bit_depth: u8,
    pub mono_chrome: bool,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub separate_uv_delta_q: bool,
    pub film_grain_params_present: bool,
}

impl SequenceHeader {
    /// Number of bits in `current_frame_id` (`additional_frame_id_length_minus_1 + delta_frame_id_length_minus_2 + 3`).
    #[inline]
    pub const fn frame_id_length(&self) -> u8 {
        self.additional_frame_id_length_minus_1 + self.delta_frame_id_length_minus_2 + 3
    }

    /// Number of chroma planes: `1` for monochrome, `3` otherwise.
    #[inline]
    pub const fn num_planes(&self) -> usize {
        if self.mono_chrome { 1 } else { 3 }
    }
}

/// Parses an AV1 Sequence Header OBU payload (AV1 spec 5.5.1).
pub fn parse_sequence_header(payload: &[u8]) -> Result<SequenceHeader> {
    let mut b = Av1Bits::new(payload);

    let seq_profile = b.bits(3)? as u8;
    if seq_profile > 2 {
        return Err(Error::Invalid("seq_profile must be 0..=2"));
    }
    let still_picture = b.flag()?;
    let reduced_still_picture_header = b.flag()?;

    let mut timing_info_present_flag = false;
    let mut decoder_model_info_present_flag = false;
    let mut buffer_delay_length_minus_1 = 0u8;
    let mut frame_presentation_time_length_minus_1 = 0u8;
    let mut equal_picture_interval = false;
    let mut initial_display_delay_present_flag = false;
    let mut operating_points_cnt_minus_1 = 0u8;
    let mut operating_point_idc = [0u16; MAX_OPERATING_POINTS];
    let mut seq_level_idx = [0u8; MAX_OPERATING_POINTS];
    let mut seq_tier = [0u8; MAX_OPERATING_POINTS];
    let mut decoder_model_present_for_op = [false; MAX_OPERATING_POINTS];

    if reduced_still_picture_header {
        seq_level_idx[0] = b.bits(5)? as u8;
    } else {
        timing_info_present_flag = b.flag()?;
        if timing_info_present_flag {
            // timing_info() (AV1 5.5.3)
            b.bits(32)?; // num_units_in_display_tick
            b.bits(32)?; // time_scale
            equal_picture_interval = b.flag()?;
            if equal_picture_interval {
                let _ = b.uvlc()?; // num_ticks_per_picture_minus_1
            }
            decoder_model_info_present_flag = b.flag()?;
            if decoder_model_info_present_flag {
                // decoder_model_info() (AV1 5.5.4)
                buffer_delay_length_minus_1 = b.bits(5)? as u8;
                b.bits(32)?; // num_units_in_decoding_tick
                b.bits(5)?; // buffer_removal_time_length_minus_1
                frame_presentation_time_length_minus_1 = b.bits(5)? as u8;
            }
        }
        initial_display_delay_present_flag = b.flag()?;
        operating_points_cnt_minus_1 = b.bits(5)? as u8;
        let op_cnt = usize::from(operating_points_cnt_minus_1) + 1;
        for i in 0..op_cnt {
            operating_point_idc[i] = b.bits(12)? as u16;
            seq_level_idx[i] = b.bits(5)? as u8;
            if seq_level_idx[i] > 7 {
                seq_tier[i] = b.bits(1)? as u8;
            }
            if decoder_model_info_present_flag {
                let present = b.flag()?;
                decoder_model_present_for_op[i] = present;
                if present {
                    // operating_parameters_info(i) (AV1 5.5.5)
                    let n = u32::from(buffer_delay_length_minus_1) + 1;
                    b.skip(n as usize)?; // decoder_buffer_delay
                    b.skip(n as usize)?; // encoder_buffer_delay
                    b.skip(1)?; // low_delay_mode_flag
                }
            }
            if initial_display_delay_present_flag {
                let delay_present = b.flag()?;
                if delay_present {
                    b.skip(4)?; // initial_display_delay_minus_1
                }
            }
        }
    }

    let frame_width_bits_minus_1 = b.bits(4)? as u8;
    let frame_height_bits_minus_1 = b.bits(4)? as u8;
    let max_w = b.bits(u32::from(frame_width_bits_minus_1) + 1)?;
    let max_h = b.bits(u32::from(frame_height_bits_minus_1) + 1)?;
    let max_frame_width_minus_1 =
        u16::try_from(max_w).map_err(|_| Error::Invalid("max_frame_width_minus_1 overflow"))?;
    let max_frame_height_minus_1 =
        u16::try_from(max_h).map_err(|_| Error::Invalid("max_frame_height_minus_1 overflow"))?;

    let (frame_id_numbers_present_flag, delta_frame_id_length_minus_2, additional_frame_id_length_minus_1) =
        if reduced_still_picture_header {
            (false, 0, 0)
        } else {
            let present = b.flag()?;
            if present {
                let delta = b.bits(4)? as u8;
                let add = b.bits(3)? as u8;
                (true, delta, add)
            } else {
                (false, 0, 0)
            }
        };

    let use_128x128_superblock = b.flag()?;
    let enable_filter_intra = b.flag()?;
    let enable_intra_edge_filter = b.flag()?;

    let (
        enable_interintra_compound,
        enable_masked_compound,
        enable_warped_motion,
        enable_dual_filter,
        enable_order_hint,
        enable_jnt_comp,
        enable_ref_frame_mvs,
        seq_choose_screen_content_tools,
        seq_force_screen_content_tools,
        seq_choose_integer_mv,
        seq_force_integer_mv,
        order_hint_bits_minus_1,
        order_hint_bits,
    ) = if reduced_still_picture_header {
        (
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            true,
            SELECT_SCREEN_CONTENT_TOOLS,
            true,
            SELECT_INTEGER_MV,
            0,
            0,
        )
    } else {
        let interintra = b.flag()?;
        let masked = b.flag()?;
        let warped = b.flag()?;
        let dual_filter = b.flag()?;
        let order_hint = b.flag()?;
        let (jnt, ref_mvs) = if order_hint {
            (b.flag()?, b.flag()?)
        } else {
            (false, false)
        };
        let choose_scc = b.flag()?;
        let force_scc = if choose_scc {
            SELECT_SCREEN_CONTENT_TOOLS
        } else {
            b.bits(1)? as u8
        };
        let (choose_int_mv, force_int_mv) = if force_scc > 0 {
            let choose = b.flag()?;
            let force = if choose {
                SELECT_INTEGER_MV
            } else {
                b.bits(1)? as u8
            };
            (choose, force)
        } else {
            (false, SELECT_INTEGER_MV)
        };
        let (oh_bits_m1, oh_bits) = if order_hint {
            let m1 = b.bits(3)? as u8;
            (m1, m1 + 1)
        } else {
            (0, 0)
        };
        (
            interintra,
            masked,
            warped,
            dual_filter,
            order_hint,
            jnt,
            ref_mvs,
            choose_scc,
            force_scc,
            choose_int_mv,
            force_int_mv,
            oh_bits_m1,
            oh_bits,
        )
    };

    let enable_superres = b.flag()?;
    let enable_cdef = b.flag()?;
    let enable_restoration = b.flag()?;

    // color_config() (AV1 5.5.2)
    let high_bitdepth = b.flag()?;
    let bit_depth = if seq_profile == 2 && high_bitdepth {
        let twelve_bit = b.flag()?;
        if twelve_bit { 12 } else { 10 }
    } else if seq_profile <= 2 {
        if high_bitdepth { 10 } else { 8 }
    } else {
        8
    };

    let mono_chrome = if seq_profile == 1 { false } else { b.flag()? };
    let color_description_present_flag = b.flag()?;
    let (color_primaries, transfer_characteristics, matrix_coefficients) =
        if color_description_present_flag {
            (b.bits(8)? as u8, b.bits(8)? as u8, b.bits(8)? as u8)
        } else {
            (CP_UNSPECIFIED, TC_UNSPECIFIED, MC_UNSPECIFIED)
        };

    let (color_range, subsampling_x, subsampling_y, chroma_sample_position) = if mono_chrome {
        let cr = b.flag()?;
        (cr, true, true, 0u8)
    } else if color_primaries == CP_BT_709
        && transfer_characteristics == TC_SRGB
        && matrix_coefficients == MC_IDENTITY
    {
        (true, false, false, 0u8)
    } else {
        let cr = b.flag()?;
        let (sx, sy) = match seq_profile {
            0 => (true, true),
            1 => (false, false),
            _ => {
                if bit_depth == 12 {
                    let sx = b.flag()?;
                    let sy = if sx { b.flag()? } else { false };
                    (sx, sy)
                } else {
                    (true, false)
                }
            }
        };
        let csp = if sx && sy { b.bits(2)? as u8 } else { 0 };
        (cr, sx, sy, csp)
    };

    let separate_uv_delta_q = if mono_chrome { false } else { b.flag()? };
    let film_grain_params_present = b.flag()?;

    Ok(SequenceHeader {
        seq_profile,
        still_picture,
        reduced_still_picture_header,
        timing_info_present_flag,
        decoder_model_info_present_flag,
        buffer_delay_length_minus_1,
        frame_presentation_time_length_minus_1,
        equal_picture_interval,
        initial_display_delay_present_flag,
        operating_points_cnt_minus_1,
        operating_point_idc,
        seq_level_idx,
        seq_tier,
        decoder_model_present_for_op,
        frame_width_bits_minus_1,
        frame_height_bits_minus_1,
        max_frame_width_minus_1,
        max_frame_height_minus_1,
        frame_id_numbers_present_flag,
        delta_frame_id_length_minus_2,
        additional_frame_id_length_minus_1,
        use_128x128_superblock,
        enable_filter_intra,
        enable_intra_edge_filter,
        enable_interintra_compound,
        enable_masked_compound,
        enable_warped_motion,
        enable_dual_filter,
        enable_order_hint,
        enable_jnt_comp,
        enable_ref_frame_mvs,
        seq_choose_screen_content_tools,
        seq_force_screen_content_tools,
        seq_choose_integer_mv,
        seq_force_integer_mv,
        order_hint_bits_minus_1,
        order_hint_bits,
        enable_superres,
        enable_cdef,
        enable_restoration,
        bit_depth,
        mono_chrome,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        color_range,
        subsampling_x,
        subsampling_y,
        chroma_sample_position,
        separate_uv_delta_q,
        film_grain_params_present,
    })
}
