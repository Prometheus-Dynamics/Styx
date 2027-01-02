//! Stateless HEVC controls from parsed headers: the parameter sets, and an IDR
//! slice's slice and decode parameters, in the layout of
//! `lemnos_linux_sys::v4l2::hevc`. The headers come from this crate's parser
//! ([`crate::hevc`]); the job that carries the controls is built by
//! [`crate::work`] and run by the block.
//!
//! Provenance: moved from Lemnos `drivers/m2m-decode/src/hevc.rs` (lock 04d09360).
//!
//! Every value is narrowed with a check into the control's field: a header
//! value that does not fit is refused, never truncated.
//!
//! The buffer a stateless decoder takes for a slice is the NAL unit with its
//! start code in front (`START_CODE_ANNEX_B`), so the slice data's offset in the
//! buffer is the start code's length plus the NAL unit's offset to the data.

use std::io;

use crate::hevc;
use lemnos_linux_sys::v4l2::hevc as sys;

/// Local copies of constants added in Lemnos `889e1e8` (`backends/linux-sys/src/v4l2/hevc.rs`).
pub const CID_ENTRY_POINT_OFFSETS: u32 = 0x00a4_0a97;
pub const CID_EXT_SPS_ST_RPS: u32 = 0x00a4_0a98;
pub const CID_EXT_SPS_LT_RPS: u32 = 0x00a4_0a99;
pub const SLICE_TYPE_B: u8 = 0;
pub const SLICE_TYPE_P: u8 = 1;
pub const SLICE_TYPE_I: u8 = 2;

/// Local copies of `V4L2_HEVC_SLICE_PARAMS_FLAG_*` added in Lemnos `889e1e8`.
pub mod slice_flags {
    pub const TEMPORAL_MVP_ENABLED: u64 = 1 << 2;
    pub const MVD_L1_ZERO: u64 = 1 << 3;
    pub const CABAC_INIT: u64 = 1 << 4;
    pub const COLLOCATED_FROM_L0: u64 = 1 << 5;
    pub const USE_INTEGER_MV: u64 = 1 << 6;
}

/// Stateless HEVC decode mode (`V4L2_CID_STATELESS_HEVC_DECODE_MODE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecodeMode {
    /// One slice per request (`V4L2_STATELESS_HEVC_DECODE_MODE_SLICE_BASED`).
    SliceBased,
    /// One full frame per request (`V4L2_STATELESS_HEVC_DECODE_MODE_FRAME_BASED`).
    #[default]
    FrameBased,
}

impl DecodeMode {
    pub const fn cid_value(self) -> i32 {
        match self {
            Self::SliceBased => sys::DECODE_MODE_SLICE_BASED,
            Self::FrameBased => sys::DECODE_MODE_FRAME_BASED,
        }
    }
}

/// Stateless HEVC start-code mode (`V4L2_CID_STATELESS_HEVC_START_CODE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartCode {
    /// No Annex B start code (`V4L2_STATELESS_HEVC_START_CODE_NONE`).
    None,
    /// Annex B `00 00 01` start code (`V4L2_STATELESS_HEVC_START_CODE_ANNEX_B`).
    #[default]
    AnnexB,
}

impl StartCode {
    pub const fn prefix_len(self) -> usize {
        match self {
            Self::None => 0,
            Self::AnnexB => START_CODE_LEN,
        }
    }

    pub const fn cid_value(self) -> i32 {
        match self {
            Self::None => sys::START_CODE_NONE,
            Self::AnnexB => sys::START_CODE_ANNEX_B,
        }
    }
}

/// Driver-specific HEVC stateless control matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriverProfile {
    pub decode_mode: DecodeMode,
    pub start_code: StartCode,
    pub send_slice_params: bool,
    pub send_entry_point_offsets: bool,
    pub hold_capture_buf: bool,
}

impl Default for DriverProfile {
    /// Default profile preserves backward compatibility with existing IDR frame tests
    /// (`FrameBased` + `AnnexB` + `CID_SLICE_PARAMS`). Use [`Self::rkvdec`], [`Self::hantro`],
    /// [`Self::rpi_hevc_dec`], or [`Self::sunxi_cedrus`] to select an exact hardware driver matrix.
    fn default() -> Self {
        Self {
            decode_mode: DecodeMode::FrameBased,
            start_code: StartCode::AnnexB,
            send_slice_params: true,
            send_entry_point_offsets: false,
            hold_capture_buf: false,
        }
    }
}

impl DriverProfile {
    /// Rockchip `rkvdec`: `FrameBased` + `AnnexB`, no `CID_SLICE_PARAMS` or `CID_ENTRY_POINT_OFFSETS`.
    pub const fn rkvdec() -> Self {
        Self {
            decode_mode: DecodeMode::FrameBased,
            start_code: StartCode::AnnexB,
            send_slice_params: false,
            send_entry_point_offsets: false,
            hold_capture_buf: false,
        }
    }

    /// Hantro G2: `FrameBased` + `AnnexB`, no `CID_SLICE_PARAMS` or `CID_ENTRY_POINT_OFFSETS`.
    pub const fn hantro() -> Self {
        Self::rkvdec()
    }

    /// Raspberry Pi `rpi-hevc-dec`: `SliceBased` + `None`, with `CID_SLICE_PARAMS`,
    /// `CID_ENTRY_POINT_OFFSETS`, and `HOLD_CAPTURE_BUF` on non-last slices.
    pub const fn rpi_hevc_dec() -> Self {
        Self {
            decode_mode: DecodeMode::SliceBased,
            start_code: StartCode::None,
            send_slice_params: true,
            send_entry_point_offsets: true,
            hold_capture_buf: true,
        }
    }

    /// Allwinner `sunxi-cedrus`: `SliceBased` + `None`, with `CID_SLICE_PARAMS` and
    /// `HOLD_CAPTURE_BUF` on non-last slices.
    pub const fn sunxi_cedrus() -> Self {
        Self {
            decode_mode: DecodeMode::SliceBased,
            start_code: StartCode::None,
            send_slice_params: true,
            send_entry_point_offsets: false,
            hold_capture_buf: true,
        }
    }
}

/// The length of an Annex B start code (`00 00 01`), in front of a NAL unit in
/// the buffer.
pub const START_CODE_LEN: usize = 3;

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what)
}

fn narrow_u8(value: u32, what: &'static str) -> io::Result<u8> {
    u8::try_from(value).map_err(|_| invalid(what))
}

fn narrow_i8(value: i32, what: &'static str) -> io::Result<i8> {
    i8::try_from(value).map_err(|_| invalid(what))
}

/// `V4L2_CID_STATELESS_HEVC_SPS` for `sps`. Fails when a value does not fit
/// the control's fields (a sub-layer latency above 255).
pub fn sps_control(s: &hevc::Sps) -> io::Result<sys::Sps> {
    use sys::sps_flags as f;
    let mut flags = 0;
    let mut set = |on: bool, bit: u64| {
        if on {
            flags |= bit;
        }
    };
    set(s.separate_colour_plane, f::SEPARATE_COLOUR_PLANE);
    set(s.scaling_list_enabled, f::SCALING_LIST_ENABLED);
    set(s.amp_enabled, f::AMP_ENABLED);
    set(s.sao_enabled, f::SAMPLE_ADAPTIVE_OFFSET);
    set(s.pcm_enabled, f::PCM_ENABLED);
    set(s.pcm_loop_filter_disabled, f::PCM_LOOP_FILTER_DISABLED);
    set(s.long_term_ref_pics_present, f::LONG_TERM_REF_PICS_PRESENT);
    set(s.temporal_mvp_enabled, f::TEMPORAL_MVP_ENABLED);
    set(s.strong_intra_smoothing, f::STRONG_INTRA_SMOOTHING_ENABLED);
    Ok(sys::Sps {
        video_parameter_set_id: s.vps_id,
        seq_parameter_set_id: s.id,
        pic_width_in_luma_samples: u16::try_from(s.width).map_err(|_| invalid("width"))?,
        pic_height_in_luma_samples: u16::try_from(s.height).map_err(|_| invalid("height"))?,
        bit_depth_luma_minus8: s.bit_depth_luma_minus8,
        bit_depth_chroma_minus8: s.bit_depth_chroma_minus8,
        log2_max_pic_order_cnt_lsb_minus4: s.log2_max_poc_lsb_minus4,
        sps_max_dec_pic_buffering_minus1: s.max_dec_pic_buffering_minus1,
        sps_max_num_reorder_pics: s.max_num_reorder_pics,
        sps_max_latency_increase_plus1: narrow_u8(
            s.max_latency_increase_plus1,
            "sps_max_latency_increase_plus1",
        )?,
        log2_min_luma_coding_block_size_minus3: s.log2_min_cb_minus3,
        log2_diff_max_min_luma_coding_block_size: s.log2_diff_max_min_cb,
        log2_min_luma_transform_block_size_minus2: s.log2_min_tb_minus2,
        log2_diff_max_min_luma_transform_block_size: s.log2_diff_max_min_tb,
        max_transform_hierarchy_depth_inter: s.max_transform_hierarchy_depth_inter,
        max_transform_hierarchy_depth_intra: s.max_transform_hierarchy_depth_intra,
        pcm_sample_bit_depth_luma_minus1: s.pcm_bit_depth_luma_minus1,
        pcm_sample_bit_depth_chroma_minus1: s.pcm_bit_depth_chroma_minus1,
        log2_min_pcm_luma_coding_block_size_minus3: s.log2_min_pcm_cb_minus3,
        log2_diff_max_min_pcm_luma_coding_block_size: s.log2_diff_max_min_pcm,
        num_short_term_ref_pic_sets: s.num_short_term_ref_pic_sets,
        num_long_term_ref_pics_sps: s.num_long_term_ref_pics_sps,
        chroma_format_idc: s.chroma_format_idc,
        sps_max_sub_layers_minus1: s.max_sub_layers_minus1,
        reserved: [0; 6],
        flags,
    })
}

/// `V4L2_CID_STATELESS_HEVC_PPS` for `p`. Fails when a tile size does not fit
/// the control's byte fields.
pub fn pps_control(p: &hevc::Pps) -> io::Result<sys::Pps> {
    use sys::pps_flags as f;
    let mut flags = 0;
    let mut set = |on: bool, bit: u64| {
        if on {
            flags |= bit;
        }
    };
    set(
        p.dependent_slice_segments_enabled,
        f::DEPENDENT_SLICE_SEGMENT_ENABLED,
    );
    set(p.output_flag_present, f::OUTPUT_FLAG_PRESENT);
    set(p.sign_data_hiding, f::SIGN_DATA_HIDING_ENABLED);
    set(p.cabac_init_present, f::CABAC_INIT_PRESENT);
    set(p.constrained_intra_pred, f::CONSTRAINED_INTRA_PRED);
    set(p.transform_skip_enabled, f::TRANSFORM_SKIP_ENABLED);
    set(p.cu_qp_delta_enabled, f::CU_QP_DELTA_ENABLED);
    set(
        p.slice_chroma_qp_offsets_present,
        f::SLICE_CHROMA_QP_OFFSETS_PRESENT,
    );
    set(p.weighted_pred, f::WEIGHTED_PRED);
    set(p.weighted_bipred, f::WEIGHTED_BIPRED);
    set(p.transquant_bypass_enabled, f::TRANSQUANT_BYPASS_ENABLED);
    set(p.tiles_enabled, f::TILES_ENABLED);
    set(
        p.entropy_coding_sync_enabled,
        f::ENTROPY_CODING_SYNC_ENABLED,
    );
    set(
        p.loop_filter_across_tiles,
        f::LOOP_FILTER_ACROSS_TILES_ENABLED,
    );
    set(
        p.loop_filter_across_slices,
        f::LOOP_FILTER_ACROSS_SLICES_ENABLED,
    );
    set(
        p.deblocking_filter_override_enabled,
        f::DEBLOCKING_FILTER_OVERRIDE_ENABLED,
    );
    set(p.deblocking_filter_disabled, f::DISABLE_DEBLOCKING_FILTER);
    set(p.lists_modification_present, f::LISTS_MODIFICATION_PRESENT);
    set(
        p.slice_header_extension_present,
        f::SLICE_SEGMENT_HEADER_EXTENSION_PRESENT,
    );
    set(
        p.deblocking_filter_control_present,
        f::DEBLOCKING_FILTER_CONTROL_PRESENT,
    );
    set(p.uniform_spacing, f::UNIFORM_SPACING);

    let mut column_width_minus1 = [0u8; 20];
    for (dst, src) in column_width_minus1.iter_mut().zip(p.column_width_minus1) {
        *dst = narrow_u8(u32::from(src), "column_width_minus1")?;
    }
    let mut row_height_minus1 = [0u8; 22];
    for (dst, src) in row_height_minus1.iter_mut().zip(p.row_height_minus1) {
        *dst = narrow_u8(u32::from(src), "row_height_minus1")?;
    }
    Ok(sys::Pps {
        pic_parameter_set_id: p.id,
        num_extra_slice_header_bits: p.num_extra_slice_header_bits,
        num_ref_idx_l0_default_active_minus1: p.num_ref_idx_l0_default_active_minus1,
        num_ref_idx_l1_default_active_minus1: p.num_ref_idx_l1_default_active_minus1,
        init_qp_minus26: p.init_qp_minus26,
        diff_cu_qp_delta_depth: p.diff_cu_qp_delta_depth,
        pps_cb_qp_offset: p.cb_qp_offset,
        pps_cr_qp_offset: p.cr_qp_offset,
        num_tile_columns_minus1: p.num_tile_columns_minus1,
        num_tile_rows_minus1: p.num_tile_rows_minus1,
        column_width_minus1,
        row_height_minus1,
        pps_beta_offset_div2: p.beta_offset_div2,
        pps_tc_offset_div2: p.tc_offset_div2,
        log2_parallel_merge_level_minus2: p.log2_parallel_merge_level_minus2,
        reserved: 0,
        flags,
    })
}

/// The slice and decode parameters of one IDR slice segment, with the buffer
/// that holds it.
#[derive(Clone, Copy, Debug)]
pub struct IdrSlice {
    /// `V4L2_CID_STATELESS_HEVC_SLICE_PARAMS` (one element).
    pub slice: sys::SliceParams,
    /// `V4L2_CID_STATELESS_HEVC_DECODE_PARAMS`.
    pub decode: sys::DecodeParams,
}

/// Resolves the effective `V4L2_CID_STATELESS_HEVC_SCALING_MATRIX` for `(sps, pps)` (PPS
/// overrides SPS; defaults per H.265 Tables 7-3/4/5/6 when `scaling_list_enabled` is true and
/// neither parameter set carries explicit data).
pub fn scaling_matrix_control(sps: &hevc::Sps, pps: &hevc::Pps) -> Option<sys::ScalingMatrix> {
    if !sps.scaling_list_enabled {
        return None;
    }
    let defaults = hevc::ScalingListData::default_h265();
    let data = pps
        .scaling_list
        .as_deref()
        .or(sps.scaling_list.as_deref())
        .unwrap_or(&defaults);
    Some(sys::ScalingMatrix {
        scaling_list_4x4: data.scaling_list_4x4,
        scaling_list_8x8: data.scaling_list_8x8,
        scaling_list_16x16: data.scaling_list_16x16,
        scaling_list_32x32: data.scaling_list_32x32,
        scaling_list_dc_coef_16x16: data.dc_coef_16x16,
        scaling_list_dc_coef_32x32: data.dc_coef_32x32,
    })
}

/// Encodes `entry_point_offset_minus1[]` as little-endian `u32` values for
/// `CID_ENTRY_POINT_OFFSETS` (`entry_point_offset_minus1 + 1` per V4L2 specification, saturating
/// at `u32::MAX` only if a raw 32-bit offset were maximal).
pub fn entry_point_offsets_bytes(header: &hevc::SliceHeader) -> Vec<u8> {
    let mut out = Vec::with_capacity(header.entry_point_offset_minus1.len() * 4);
    for &minus1 in &header.entry_point_offset_minus1 {
        out.extend_from_slice(&minus1.saturating_add(1).to_le_bytes());
    }
    out
}

/// Builds `V4L2_CID_STATELESS_HEVC_SLICE_PARAMS` for any I/P/B slice segment.
pub fn slice_control(
    header: &hevc::SliceHeader,
    raw: &[u8],
    unit_type: u8,
    temporal_id_plus1: u8,
    buffer_len: usize,
    start_code: StartCode,
    poc: i32,
    ref_idx_l0: [u8; 16],
    ref_idx_l1: [u8; 16],
) -> io::Result<sys::SliceParams> {
    use sys::slice_flags as f;
    if !hevc::is_vcl(unit_type) {
        return Err(invalid("not a VCL slice NAL unit"));
    }
    let data_at =
        hevc::raw_index(raw, header.data_offset).ok_or_else(|| invalid("slice data offset"))?;
    let mut flags = 0u64;
    if header.sao_luma {
        flags |= f::SAO_LUMA;
    }
    if header.sao_chroma {
        flags |= f::SAO_CHROMA;
    }
    if header.temporal_mvp_enabled {
        flags |= slice_flags::TEMPORAL_MVP_ENABLED;
    }
    if header.mvd_l1_zero {
        flags |= slice_flags::MVD_L1_ZERO;
    }
    if header.cabac_init {
        flags |= slice_flags::CABAC_INIT;
    }
    if header.collocated_from_l0 {
        flags |= slice_flags::COLLOCATED_FROM_L0;
    }
    if header.deblocking_disabled {
        flags |= f::DEBLOCKING_FILTER_DISABLED;
    }
    if header.loop_filter_across_slices {
        flags |= f::LOOP_FILTER_ACROSS_SLICES_ENABLED;
    }
    if header.dependent {
        flags |= f::DEPENDENT_SLICE_SEGMENT;
    }
    let data_byte_offset = start_code.prefix_len() + data_at;
    let bit_size = buffer_len
        .checked_sub(data_byte_offset)
        .ok_or_else(|| invalid("slice data offset past the buffer"))?
        .checked_mul(8)
        .and_then(|bits| u32::try_from(bits).ok())
        .ok_or_else(|| invalid("buffer size"))?;
    let slice_type = match header.slice_type {
        hevc::SLICE_B => SLICE_TYPE_B,
        hevc::SLICE_P => SLICE_TYPE_P,
        hevc::SLICE_I => SLICE_TYPE_I,
        _ => return Err(invalid("slice_type")),
    };
    Ok(sys::SliceParams {
        bit_size,
        data_byte_offset: u32::try_from(data_byte_offset)
            .map_err(|_| invalid("slice data offset"))?,
        num_entry_point_offsets: header.num_entry_point_offsets,
        nal_unit_type: unit_type,
        nuh_temporal_id_plus1: temporal_id_plus1,
        slice_type,
        colour_plane_id: header.colour_plane_id,
        slice_pic_order_cnt: poc,
        num_ref_idx_l0_active_minus1: header.num_ref_idx_l0_active.saturating_sub(1),
        num_ref_idx_l1_active_minus1: header.num_ref_idx_l1_active.saturating_sub(1),
        collocated_ref_idx: header.collocated_ref_idx,
        five_minus_max_num_merge_cand: header.five_minus_max_num_merge_cand,
        slice_qp_delta: narrow_i8(header.qp_delta, "slice_qp_delta")?,
        slice_cb_qp_offset: narrow_i8(header.cb_qp_offset, "slice_cb_qp_offset")?,
        slice_cr_qp_offset: narrow_i8(header.cr_qp_offset, "slice_cr_qp_offset")?,
        slice_beta_offset_div2: narrow_i8(header.beta_offset_div2, "slice_beta_offset_div2")?,
        slice_tc_offset_div2: narrow_i8(header.tc_offset_div2, "slice_tc_offset_div2")?,
        slice_segment_addr: header.segment_address,
        ref_idx_l0,
        ref_idx_l1,
        short_term_ref_pic_set_size: header.short_term_ref_pic_set_size,
        long_term_ref_pic_set_size: header.long_term_ref_pic_set_size,
        pred_weight_table: header.pred_weight_table.unwrap_or_default(),
        flags,
        ..sys::SliceParams::default()
    })
}

/// The slice parameters of an IDR slice segment, for the buffer holding its
/// NAL unit `raw` (see [`hevc::nal_units`]) with [`START_CODE_LEN`] bytes
/// of start code in front; `buffer_len` is the buffer's length in bytes.
/// `header` is that segment's parsed header, which
/// `hevc::parse_slice_header` read from the unescaped copy of `raw`.
pub fn idr_slice(
    header: &hevc::SliceHeader,
    raw: &[u8],
    unit_type: u8,
    temporal_id_plus1: u8,
    buffer_len: usize,
) -> io::Result<IdrSlice> {
    if !hevc::is_idr(unit_type) {
        return Err(invalid("a slice of a picture that is not IDR"));
    }
    let slice = slice_control(
        header,
        raw,
        unit_type,
        temporal_id_plus1,
        buffer_len,
        StartCode::AnnexB,
        0,
        [0; 16],
        [0; 16],
    )?;
    let mut decode_flags = sys::decode_flags::IRAP_PIC | sys::decode_flags::IDR_PIC;
    if header.no_output_of_prior_pics {
        decode_flags |= sys::decode_flags::NO_OUTPUT_OF_PRIOR;
    }
    let decode = sys::DecodeParams {
        flags: decode_flags,
        ..sys::DecodeParams::default()
    };
    Ok(IdrSlice { slice, decode })
}

#[cfg(test)]
mod tests {
    use super::*;

    const STREAM: &[u8] = include_bytes!("fixtures/idr320.h265");

    fn parsed() -> (
        hevc::Sps,
        hevc::Pps,
        hevc::NalUnit<'static>,
        hevc::SliceHeader,
    ) {
        let mut buf = [0u8; 4096];
        let (mut sps, mut pps, mut slice) = (None, None, None);
        for nal in hevc::nal_units(STREAM) {
            let n = hevc::unescape(nal.raw, &mut buf).unwrap();
            match nal.unit_type {
                33 => sps = Some(hevc::parse_sps(&buf[..n]).unwrap()),
                34 => pps = Some(hevc::parse_pps(&buf[..n]).unwrap()),
                19 => {
                    let h = hevc::parse_slice_header(
                        &buf[..n],
                        nal.unit_type,
                        sps.as_ref().unwrap(),
                        pps.as_ref().unwrap(),
                    )
                    .unwrap();
                    slice = Some((nal, h));
                }
                _ => {}
            }
        }
        let (nal, header) = slice.unwrap();
        (sps.unwrap(), pps.unwrap(), nal, header)
    }

    #[test]
    fn the_fixtures_headers_become_controls() {
        let (sps, pps, nal, header) = parsed();
        let s = sps_control(&sps).unwrap();
        assert_eq!(
            (s.pic_width_in_luma_samples, s.pic_height_in_luma_samples),
            (320, 240)
        );
        assert_eq!(s.chroma_format_idc, 1);
        assert_eq!(s.flags & sys::sps_flags::SCALING_LIST_ENABLED, 0);
        let p = pps_control(&pps).unwrap();
        assert_eq!(p.pic_parameter_set_id, 0);
        assert_eq!(p.flags & sys::pps_flags::TILES_ENABLED, 0);

        let buffer_len = START_CODE_LEN + nal.raw.len();
        let idr = idr_slice(
            &header,
            nal.raw,
            nal.unit_type,
            nal.temporal_id_plus1,
            buffer_len,
        )
        .unwrap();
        let at = hevc::raw_index(nal.raw, header.data_offset).unwrap();
        assert_eq!(idr.slice.data_byte_offset as usize, START_CODE_LEN + at);
        // The data runs to the end of the buffer: what the board's driver wants.
        assert_eq!(
            idr.slice.bit_size as usize,
            (buffer_len - START_CODE_LEN - at) * 8
        );
        assert_eq!(idr.slice.nal_unit_type, 19);
        assert_eq!(idr.slice.slice_type, sys::SLICE_TYPE_I);
        assert_ne!(idr.decode.flags & sys::decode_flags::IDR_PIC, 0);
        assert_ne!(idr.decode.flags & sys::decode_flags::IRAP_PIC, 0);
    }

    #[test]
    fn values_that_do_not_fit_their_fields_are_refused() {
        let (sps, pps, nal, header) = parsed();
        let wide = hevc::Sps {
            width: 70_000,
            ..sps.clone()
        };
        assert!(sps_control(&wide).is_err());
        let latent = hevc::Sps {
            max_latency_increase_plus1: 256,
            ..sps
        };
        assert!(sps_control(&latent).is_err());
        let scaled = hevc::Pps {
            scaling_list_data_present: true,
            ..pps.clone()
        };
        assert!(pps_control(&scaled).is_ok());
        let tiled = hevc::Pps {
            column_width_minus1: [300; 20],
            ..pps
        };
        assert!(pps_control(&tiled).is_err());
        // A buffer shorter than the slice header, a non-IDR type, a QP out of range.
        assert!(idr_slice(&header, nal.raw, nal.unit_type, 1, 2).is_err());
        assert!(idr_slice(&header, nal.raw, 1, 1, 4096).is_err());
        let hot = hevc::SliceHeader {
            qp_delta: 200,
            ..header.clone()
        };
        assert!(idr_slice(&hot, nal.raw, nal.unit_type, 1, 4096).is_err());
        let past = hevc::SliceHeader {
            data_offset: nal.raw.len() + 10,
            ..header
        };
        assert!(idr_slice(&past, nal.raw, nal.unit_type, 1, 4096).is_err());
    }
}
