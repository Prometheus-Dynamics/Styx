//! HEVC slice segment header parser (ITU-T H.265 7.3.6.1) for all VCL NAL unit types `0..=21`
//! (I, P, and B slices), including short-term and long-term reference picture sets, list
//! modifications, weighted prediction tables, dependent slice inheritance, and tile/WPP entry
//! point offsets.

use lemnos_linux_sys::v4l2::hevc as sys;

use crate::hevc::bits::{BitReader, Error, Result};
use crate::hevc::ps::{Pps, Sps, StRps, parse_st_rps_from_pool};

/// `slice_type` for a B slice.
pub const SLICE_B: u32 = 0;
/// `slice_type` for a P slice.
pub const SLICE_P: u32 = 1;
/// `slice_type` for an I slice.
pub const SLICE_I: u32 = 2;

/// VCL NAL unit types (H.265 Table 7-1).
pub const TRAIL_N: u8 = 0;
pub const TRAIL_R: u8 = 1;
pub const TSA_N: u8 = 2;
pub const TSA_R: u8 = 3;
pub const STSA_N: u8 = 4;
pub const STSA_R: u8 = 5;
pub const RADL_N: u8 = 6;
pub const RADL_R: u8 = 7;
pub const RASL_N: u8 = 8;
pub const RASL_R: u8 = 9;
pub const BLA_W_LP: u8 = 16;
pub const BLA_W_RADL: u8 = 17;
pub const BLA_N_LP: u8 = 18;
/// `nal_unit_type` of an IDR picture with RADL leading pictures.
pub const IDR_W_RADL: u8 = 19;
/// `nal_unit_type` of an IDR picture without leading pictures or RADL pictures.
pub const IDR_N_LP: u8 = 20;
pub const CRA_NUT: u8 = 21;

/// Maximum reference list entries per list (`V4L2_HEVC_DPB_ENTRIES_NUM_MAX`).
const MAX_REFS: usize = 16;
/// Sanity cap on `num_entry_point_offsets` to guard against untrusted allocations.
const MAX_ENTRY_POINT_OFFSETS: u32 = 4096;

/// Whether `nal_unit_type` is an accepted VCL slice (`0..=21`).
pub const fn is_vcl(unit_type: u8) -> bool {
    unit_type <= CRA_NUT
}

/// Whether `nal_unit_type` is an IDR picture (`19` or `20`).
pub const fn is_idr(unit_type: u8) -> bool {
    unit_type == IDR_W_RADL || unit_type == IDR_N_LP
}

/// Whether `nal_unit_type` is a BLA picture (`16..=18`).
pub const fn is_bla(unit_type: u8) -> bool {
    unit_type >= BLA_W_LP && unit_type <= BLA_N_LP
}

/// Whether `nal_unit_type` is a CRA picture (`21`).
pub const fn is_cra(unit_type: u8) -> bool {
    unit_type == CRA_NUT
}

/// Whether `nal_unit_type` is an IRAP picture (`16..=23`).
pub const fn is_irap(unit_type: u8) -> bool {
    unit_type >= 16 && unit_type <= 23
}

/// Whether `nal_unit_type` is a RADL picture (`6` or `7`).
pub const fn is_radl(unit_type: u8) -> bool {
    unit_type == RADL_N || unit_type == RADL_R
}

/// Whether `nal_unit_type` is a RASL picture (`8` or `9`).
pub const fn is_rasl(unit_type: u8) -> bool {
    unit_type == RASL_N || unit_type == RASL_R
}

/// Whether `nal_unit_type` is a sub-layer non-reference picture (H.265 7.4.2.2).
pub const fn is_sub_layer_non_ref(unit_type: u8) -> bool {
    matches!(unit_type, 0 | 2 | 4 | 6 | 8 | 10 | 12 | 14)
}

/// `Ceil(Log2(n))`, returning `0` for `n <= 1`.
fn ceil_log2(n: u32) -> u32 {
    let mut bits = 0;
    while (1u64 << bits) < u64::from(n) {
        bits += 1;
    }
    bits
}

/// The parsed fields of an HEVC slice segment header (I, P, or B).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceHeader {
    /// `first_slice_segment_in_pic_flag`.
    pub first_slice_segment_in_pic: bool,
    /// `no_output_of_prior_pics_flag` (IRAP pictures).
    pub no_output_of_prior_pics: bool,
    /// `slice_pic_parameter_set_id`.
    pub pps_id: u8,
    /// `dependent_slice_segment_flag`.
    pub dependent: bool,
    /// `slice_segment_address`, in CTBs (0 for the first slice).
    pub segment_address: u32,
    /// `slice_type` (`0 = B`, `1 = P`, `2 = I`).
    pub slice_type: u32,
    /// `pic_output_flag` (true when the PPS does not signal it).
    pub pic_output: bool,
    /// `colour_plane_id`.
    pub colour_plane_id: u8,
    /// `slice_pic_order_cnt_lsb` (0 for IDR pictures).
    pub poc_lsb: u32,
    /// `short_term_ref_pic_set_sps_flag`.
    pub short_term_ref_pic_set_sps: bool,
    /// `short_term_ref_pic_set_idx` (when `short_term_ref_pic_set_sps` is true).
    pub short_term_ref_pic_set_idx: u8,
    /// Inline `st_ref_pic_set()` parsed when `short_term_ref_pic_set_sps` is false.
    pub inline_st_rps: Option<StRps>,
    /// Exact bit length of the inline `st_ref_pic_set()` (0 when taken from SPS or IDR).
    pub short_term_ref_pic_set_size: u16,
    /// `NumDeltaPocs[RefRpsIdx]` for predicted inline ST RPS (0 otherwise).
    pub num_delta_pocs_of_ref_rps_idx: u8,
    /// `num_long_term_sps`.
    pub num_long_term_sps: u8,
    /// `num_long_term_pics`.
    pub num_long_term_pics: u8,
    /// `poc_lsb_lt` for each long-term reference entry.
    pub poc_lsb_lt: [u16; MAX_REFS],
    /// `UsedByCurrPicLt` for each long-term reference entry.
    pub used_by_curr_pic_lt: [bool; MAX_REFS],
    /// `delta_poc_msb_present_flag` for each long-term reference entry.
    pub delta_poc_msb_present_lt: [bool; MAX_REFS],
    /// Accumulated `DeltaPocMsbCycleLt` for each long-term reference entry.
    pub delta_poc_msb_cycle_lt: [u32; MAX_REFS],
    /// Exact bit length of the long-term RPS syntax in the slice header.
    pub long_term_ref_pic_set_size: u16,
    /// `slice_temporal_mvp_enabled_flag`.
    pub temporal_mvp_enabled: bool,
    /// `slice_sao_luma_flag`.
    pub sao_luma: bool,
    /// `slice_sao_chroma_flag`.
    pub sao_chroma: bool,
    /// `num_ref_idx_active_override_flag`.
    pub num_ref_idx_active_override: bool,
    /// Active L0 reference count (`num_ref_idx_l0_active_minus1 + 1`; 0 for I slices).
    pub num_ref_idx_l0_active: u8,
    /// Active L1 reference count (`num_ref_idx_l1_active_minus1 + 1`; 0 for I/P slices).
    pub num_ref_idx_l1_active: u8,
    /// `ref_pic_list_modification_flag_l0`.
    pub ref_pic_list_modification_flag_l0: bool,
    /// `list_entry_l0[]`.
    pub list_entry_l0: [u8; MAX_REFS],
    /// `ref_pic_list_modification_flag_l1`.
    pub ref_pic_list_modification_flag_l1: bool,
    /// `list_entry_l1[]`.
    pub list_entry_l1: [u8; MAX_REFS],
    /// `mvd_l1_zero_flag`.
    pub mvd_l1_zero: bool,
    /// `cabac_init_flag`.
    pub cabac_init: bool,
    /// `collocated_from_l0_flag` (defaults to true for P slices).
    pub collocated_from_l0: bool,
    /// `collocated_ref_idx`.
    pub collocated_ref_idx: u8,
    /// Parsed `pred_weight_table()`, if present.
    pub pred_weight_table: Option<sys::PredWeightTable>,
    /// `five_minus_max_num_merge_cand`.
    pub five_minus_max_num_merge_cand: u8,
    /// `slice_qp_delta`.
    pub qp_delta: i32,
    /// `slice_cb_qp_offset` (0 without the PPS's chroma offsets).
    pub cb_qp_offset: i32,
    /// `slice_cr_qp_offset` (0 without the PPS's chroma offsets).
    pub cr_qp_offset: i32,
    /// `slice_deblocking_filter_disabled_flag` (the PPS's value when not overridden).
    pub deblocking_disabled: bool,
    /// `slice_beta_offset_div2`.
    pub beta_offset_div2: i32,
    /// `slice_tc_offset_div2`.
    pub tc_offset_div2: i32,
    /// `slice_loop_filter_across_slices_enabled_flag`.
    pub loop_filter_across_slices: bool,
    /// `num_entry_point_offsets`.
    pub num_entry_point_offsets: u32,
    /// `entry_point_offset_minus1[]` (length == `num_entry_point_offsets`).
    pub entry_point_offset_minus1: Vec<u32>,
    /// The byte offset of the slice data in the RBSP (header included), which
    /// is where `byte_alignment()` ends.
    pub data_offset: usize,
}

impl Default for SliceHeader {
    fn default() -> Self {
        Self {
            first_slice_segment_in_pic: true,
            no_output_of_prior_pics: false,
            pps_id: 0,
            dependent: false,
            segment_address: 0,
            slice_type: SLICE_I,
            pic_output: true,
            colour_plane_id: 0,
            poc_lsb: 0,
            short_term_ref_pic_set_sps: false,
            short_term_ref_pic_set_idx: 0,
            inline_st_rps: None,
            short_term_ref_pic_set_size: 0,
            num_delta_pocs_of_ref_rps_idx: 0,
            num_long_term_sps: 0,
            num_long_term_pics: 0,
            poc_lsb_lt: [0; MAX_REFS],
            used_by_curr_pic_lt: [false; MAX_REFS],
            delta_poc_msb_present_lt: [false; MAX_REFS],
            delta_poc_msb_cycle_lt: [0; MAX_REFS],
            long_term_ref_pic_set_size: 0,
            temporal_mvp_enabled: false,
            sao_luma: false,
            sao_chroma: false,
            num_ref_idx_active_override: false,
            num_ref_idx_l0_active: 0,
            num_ref_idx_l1_active: 0,
            ref_pic_list_modification_flag_l0: false,
            list_entry_l0: [0; MAX_REFS],
            ref_pic_list_modification_flag_l1: false,
            list_entry_l1: [0; MAX_REFS],
            mvd_l1_zero: false,
            cabac_init: false,
            collocated_from_l0: true,
            collocated_ref_idx: 0,
            pred_weight_table: None,
            five_minus_max_num_merge_cand: 0,
            qp_delta: 0,
            cb_qp_offset: 0,
            cr_qp_offset: 0,
            deblocking_disabled: false,
            beta_offset_div2: 0,
            tc_offset_div2: 0,
            loop_filter_across_slices: false,
            num_entry_point_offsets: 0,
            entry_point_offset_minus1: Vec::new(),
            data_offset: 0,
        }
    }
}

impl SliceHeader {
    /// Returns the active short-term RPS for this slice (inline or indexed from `sps`).
    pub fn active_st_rps<'a>(&'a self, sps: &'a Sps) -> Option<&'a StRps> {
        if self.short_term_ref_pic_set_sps {
            sps.st_rps.get(usize::from(self.short_term_ref_pic_set_idx))
        } else {
            self.inline_st_rps.as_ref()
        }
    }

    /// Computes `NumPicTotalCurr` from the active short-term and long-term RPS (H.265 7.4.7.1).
    pub fn num_pic_total_curr(&self, sps: &Sps) -> usize {
        let mut total = 0usize;
        if let Some(st) = self.active_st_rps(sps) {
            for i in 0..usize::from(st.num_negative) {
                if st.used_s0[i] {
                    total += 1;
                }
            }
            for i in 0..usize::from(st.num_positive) {
                if st.used_s1[i] {
                    total += 1;
                }
            }
        }
        let lt_count = usize::from(self.num_long_term_sps) + usize::from(self.num_long_term_pics);
        for i in 0..lt_count.min(MAX_REFS) {
            if self.used_by_curr_pic_lt[i] {
                total += 1;
            }
        }
        total
    }
}

/// Peeks `slice_pic_parameter_set_id` from an unescaped slice segment RBSP (NAL header included).
pub fn peek_pps_id(rbsp: &[u8], unit_type: u8) -> Result<u8> {
    if !is_vcl(unit_type) {
        return Err(Error::Unsupported("not a VCL slice NAL unit"));
    }
    let mut r = BitReader::new(rbsp);
    r.skip(16)?;
    let _first = r.flag()?;
    if is_irap(unit_type) {
        let _no_output = r.flag()?;
    }
    Ok(r.ue_max(63, "slice_pic_parameter_set_id")? as u8)
}

/// Parses `pred_weight_table()` (ITU-T H.265 7.3.6.3).
fn parse_pred_weight_table(
    r: &mut BitReader<'_>,
    sps: &Sps,
    slice_type: u32,
    num_l0: usize,
    num_l1: usize,
) -> Result<sys::PredWeightTable> {
    let mut t = sys::PredWeightTable {
        luma_log2_weight_denom: r.ue_max(7, "luma_log2_weight_denom")? as u8,
        ..sys::PredWeightTable::default()
    };
    let has_chroma = sps.chroma_array_type() != 0;
    let chroma_denom = if has_chroma {
        t.delta_chroma_log2_weight_denom =
            r.se_range(-7, 7, "delta_chroma_log2_weight_denom")? as i8;
        let cd = i32::from(t.luma_log2_weight_denom) + i32::from(t.delta_chroma_log2_weight_denom);
        if !(0..=7).contains(&cd) {
            return Err(Error::Invalid("ChromaLog2WeightDenom"));
        }
        cd
    } else {
        0
    };

    let wp_offset = 1i32 << (u32::from(sps.bit_depth_chroma_minus8) + 7);
    let parse_list = |r: &mut BitReader<'_>,
                      count: usize,
                      delta_luma: &mut [i8; MAX_REFS],
                      luma_off: &mut [i8; MAX_REFS],
                      delta_chroma: &mut [[i8; 2]; MAX_REFS],
                      chroma_off: &mut [[i8; 2]; MAX_REFS]|
     -> Result<()> {
        let mut luma_flag = [false; MAX_REFS];
        let mut chroma_flag = [false; MAX_REFS];
        for f in luma_flag.iter_mut().take(count) {
            *f = r.flag()?;
        }
        if has_chroma {
            for f in chroma_flag.iter_mut().take(count) {
                *f = r.flag()?;
            }
        }
        for i in 0..count {
            if luma_flag[i] {
                delta_luma[i] = r.se_range(-128, 127, "delta_luma_weight")? as i8;
                luma_off[i] = r.se_range(-128, 127, "luma_offset")? as i8;
            }
            if chroma_flag[i] {
                for j in 0..2 {
                    let dcw = r.se_range(-128, 127, "delta_chroma_weight")?;
                    let dco = r.se_range(-4 * wp_offset, 4 * wp_offset - 1, "delta_chroma_offset")?;
                    delta_chroma[i][j] = dcw as i8;
                    let cw = (1i32 << chroma_denom) + dcw;
                    let derived = dco + wp_offset - ((wp_offset * cw) >> chroma_denom);
                    chroma_off[i][j] = derived.clamp(-wp_offset, wp_offset - 1).clamp(-128, 127) as i8;
                }
            }
        }
        Ok(())
    };

    parse_list(
        r,
        num_l0.min(MAX_REFS),
        &mut t.delta_luma_weight_l0,
        &mut t.luma_offset_l0,
        &mut t.delta_chroma_weight_l0,
        &mut t.chroma_offset_l0,
    )?;
    if slice_type == SLICE_B {
        parse_list(
            r,
            num_l1.min(MAX_REFS),
            &mut t.delta_luma_weight_l1,
            &mut t.luma_offset_l1,
            &mut t.delta_chroma_weight_l1,
            &mut t.chroma_offset_l1,
        )?;
    }
    Ok(t)
}

/// Parses an HEVC slice segment header (VCL NAL types `0..=21`). For dependent slice segments,
/// pass the preceding independent slice header via [`parse_slice_header_with_prev`].
pub fn parse_slice_header(rbsp: &[u8], unit_type: u8, sps: &Sps, pps: &Pps) -> Result<SliceHeader> {
    parse_slice_header_with_prev(rbsp, unit_type, sps, pps, None)
}

/// Parses an HEVC slice segment header, inheriting independent fields from `prev_independent`
/// when `dependent_slice_segment_flag` is set (ITU-T H.265 7.3.6.1).
pub fn parse_slice_header_with_prev(
    rbsp: &[u8],
    unit_type: u8,
    sps: &Sps,
    pps: &Pps,
    prev_independent: Option<&SliceHeader>,
) -> Result<SliceHeader> {
    if !is_vcl(unit_type) {
        return Err(Error::Unsupported("not a VCL slice NAL unit"));
    }
    let mut r = BitReader::new(rbsp);
    r.skip(16)?; // the NAL unit header
    let first = r.flag()?;
    let no_output_of_prior_pics = if is_irap(unit_type) { r.flag()? } else { false };
    let pps_id = r.ue_max(63, "slice_pic_parameter_set_id")? as u8;
    let mut dependent = false;
    let mut segment_address = 0u32;
    if !first {
        if pps.dependent_slice_segments_enabled {
            dependent = r.flag()?;
        }
        let ctbs = sps
            .ctbs()
            .and_then(|(w, hgt)| w.checked_mul(hgt))
            .ok_or(Error::Invalid("the SPS's picture size in CTBs"))?;
        segment_address = r.bits(ceil_log2(ctbs))?;
        if segment_address >= ctbs {
            return Err(Error::Invalid("slice_segment_address"));
        }
    }

    let mut h = if dependent {
        let Some(prev) = prev_independent else {
            return Err(Error::Invalid(
                "dependent slice segment with no preceding independent slice",
            ));
        };
        let mut inherited = prev.clone();
        inherited.first_slice_segment_in_pic = first;
        inherited.no_output_of_prior_pics = no_output_of_prior_pics;
        inherited.pps_id = pps_id;
        inherited.dependent = true;
        inherited.segment_address = segment_address;
        inherited.num_entry_point_offsets = 0;
        inherited.entry_point_offset_minus1.clear();
        inherited.data_offset = 0;
        inherited
    } else {
        SliceHeader {
            first_slice_segment_in_pic: first,
            no_output_of_prior_pics,
            pps_id,
            dependent: false,
            segment_address,
            deblocking_disabled: pps.deblocking_filter_disabled,
            beta_offset_div2: i32::from(pps.beta_offset_div2),
            tc_offset_div2: i32::from(pps.tc_offset_div2),
            loop_filter_across_slices: pps.loop_filter_across_slices,
            ..SliceHeader::default()
        }
    };

    if !dependent {
        r.skip(pps.num_extra_slice_header_bits as usize)?;
        h.slice_type = r.ue_max(2, "slice_type")?;
        if pps.output_flag_present {
            h.pic_output = r.flag()?;
        }
        if sps.separate_colour_plane {
            let cp = r.bits(2)? as u8;
            if cp >= 3 {
                return Err(Error::Invalid("colour_plane_id"));
            }
            h.colour_plane_id = cp;
        }
        if !is_idr(unit_type) {
            let log2_max_poc_lsb = u32::from(sps.log2_max_poc_lsb_minus4) + 4;
            h.poc_lsb = r.bits(log2_max_poc_lsb)?;

            // Short-term reference picture set.
            h.short_term_ref_pic_set_sps = r.flag()?;
            if !h.short_term_ref_pic_set_sps {
                let st_start = r.bit_pos();
                let (rps, num_delta_ref) =
                    parse_st_rps_from_pool(&mut r, sps.num_short_term_ref_pic_sets as u32, &sps.st_rps)?;
                let st_bits = r.bit_pos() - st_start;
                h.short_term_ref_pic_set_size =
                    u16::try_from(st_bits).map_err(|_| Error::Invalid("short_term_ref_pic_set_size"))?;
                h.num_delta_pocs_of_ref_rps_idx = num_delta_ref;
                h.inline_st_rps = Some(rps);
            } else if sps.num_short_term_ref_pic_sets > 1 {
                let bits = ceil_log2(u32::from(sps.num_short_term_ref_pic_sets));
                let idx = r.bits(bits)? as u8;
                if idx >= sps.num_short_term_ref_pic_sets {
                    return Err(Error::Invalid("short_term_ref_pic_set_idx"));
                }
                h.short_term_ref_pic_set_idx = idx;
                h.short_term_ref_pic_set_size = 0;
            } else {
                h.short_term_ref_pic_set_idx = 0;
                h.short_term_ref_pic_set_size = 0;
            }

            // Long-term reference picture set.
            if sps.long_term_ref_pics_present {
                let lt_start = r.bit_pos();
                let num_lt_sps = if sps.num_long_term_ref_pics_sps > 0 {
                    r.ue_max(
                        u32::from(sps.num_long_term_ref_pics_sps),
                        "num_long_term_sps",
                    )? as usize
                } else {
                    0
                };
                let num_lt_pics = r.ue_max(
                    (MAX_REFS.saturating_sub(num_lt_sps)) as u32,
                    "num_long_term_pics",
                )? as usize;
                let total_lt = num_lt_sps + num_lt_pics;
                if total_lt > MAX_REFS {
                    return Err(Error::Invalid("too many long-term reference pictures"));
                }
                h.num_long_term_sps = num_lt_sps as u8;
                h.num_long_term_pics = num_lt_pics as u8;
                let mut prev_delta_msb_cycle = 0u32;
                for i in 0..total_lt {
                    if i < num_lt_sps {
                        let lt_idx_sps = if sps.num_long_term_ref_pics_sps > 1 {
                            let bits = ceil_log2(u32::from(sps.num_long_term_ref_pics_sps));
                            r.bits(bits)? as usize
                        } else {
                            0
                        };
                        if lt_idx_sps >= usize::from(sps.num_long_term_ref_pics_sps) {
                            return Err(Error::Invalid("lt_idx_sps"));
                        }
                        h.poc_lsb_lt[i] = sps.lt_ref_pic_poc_lsb_sps[lt_idx_sps];
                        h.used_by_curr_pic_lt[i] = sps.used_by_curr_pic_lt_sps[lt_idx_sps];
                    } else {
                        h.poc_lsb_lt[i] = r.bits(log2_max_poc_lsb)? as u16;
                        h.used_by_curr_pic_lt[i] = r.flag()?;
                    }
                    let msb_present = r.flag()?;
                    h.delta_poc_msb_present_lt[i] = msb_present;
                    if msb_present {
                        let delta = r.ue()?;
                        let cycle = if i == 0 || i == num_lt_sps {
                            delta
                        } else {
                            prev_delta_msb_cycle
                                .checked_add(delta)
                                .ok_or(Error::Invalid("delta_poc_msb_cycle_lt"))?
                        };
                        h.delta_poc_msb_cycle_lt[i] = cycle;
                        prev_delta_msb_cycle = cycle;
                    }
                }
                let lt_bits = r.bit_pos() - lt_start;
                h.long_term_ref_pic_set_size =
                    u16::try_from(lt_bits).map_err(|_| Error::Invalid("long_term_ref_pic_set_size"))?;
            }

            if sps.temporal_mvp_enabled {
                h.temporal_mvp_enabled = r.flag()?;
            }
        }

        if sps.sao_enabled {
            h.sao_luma = r.flag()?;
            if sps.chroma_array_type() != 0 {
                h.sao_chroma = r.flag()?;
            }
        }

        if h.slice_type == SLICE_P || h.slice_type == SLICE_B {
            h.num_ref_idx_l0_active = pps.num_ref_idx_l0_default_active_minus1 + 1;
            h.num_ref_idx_l1_active = if h.slice_type == SLICE_B {
                pps.num_ref_idx_l1_default_active_minus1 + 1
            } else {
                0
            };
            h.num_ref_idx_active_override = r.flag()?;
            if h.num_ref_idx_active_override {
                h.num_ref_idx_l0_active =
                    r.ue_max(14, "num_ref_idx_l0_active_minus1")? as u8 + 1;
                if h.slice_type == SLICE_B {
                    h.num_ref_idx_l1_active =
                        r.ue_max(14, "num_ref_idx_l1_active_minus1")? as u8 + 1;
                }
            }

            let num_total_curr = h.num_pic_total_curr(sps);
            if pps.lists_modification_present && num_total_curr > 1 {
                let entry_bits = ceil_log2(num_total_curr as u32);
                h.ref_pic_list_modification_flag_l0 = r.flag()?;
                if h.ref_pic_list_modification_flag_l0 {
                    for i in 0..usize::from(h.num_ref_idx_l0_active).min(MAX_REFS) {
                        let entry = r.bits(entry_bits)? as u8;
                        if usize::from(entry) >= num_total_curr {
                            return Err(Error::Invalid("list_entry_l0"));
                        }
                        h.list_entry_l0[i] = entry;
                    }
                }
                if h.slice_type == SLICE_B {
                    h.ref_pic_list_modification_flag_l1 = r.flag()?;
                    if h.ref_pic_list_modification_flag_l1 {
                        for i in 0..usize::from(h.num_ref_idx_l1_active).min(MAX_REFS) {
                            let entry = r.bits(entry_bits)? as u8;
                            if usize::from(entry) >= num_total_curr {
                                return Err(Error::Invalid("list_entry_l1"));
                            }
                            h.list_entry_l1[i] = entry;
                        }
                    }
                }
            }

            if h.slice_type == SLICE_B {
                h.mvd_l1_zero = r.flag()?;
            }
            if pps.cabac_init_present {
                h.cabac_init = r.flag()?;
            }
            if h.temporal_mvp_enabled {
                if h.slice_type == SLICE_B {
                    h.collocated_from_l0 = r.flag()?;
                } else {
                    h.collocated_from_l0 = true;
                }
                if (h.collocated_from_l0 && h.num_ref_idx_l0_active > 1)
                    || (!h.collocated_from_l0 && h.num_ref_idx_l1_active > 1)
                {
                    let max_idx = if h.collocated_from_l0 {
                        h.num_ref_idx_l0_active - 1
                    } else {
                        h.num_ref_idx_l1_active - 1
                    };
                    h.collocated_ref_idx =
                        r.ue_max(u32::from(max_idx), "collocated_ref_idx")? as u8;
                }
            }
            if (pps.weighted_pred && h.slice_type == SLICE_P)
                || (pps.weighted_bipred && h.slice_type == SLICE_B)
            {
                h.pred_weight_table = Some(parse_pred_weight_table(
                    &mut r,
                    sps,
                    h.slice_type,
                    usize::from(h.num_ref_idx_l0_active),
                    usize::from(h.num_ref_idx_l1_active),
                )?);
            }
            h.five_minus_max_num_merge_cand =
                r.ue_max(4, "five_minus_max_num_merge_cand")? as u8;
        }

        // SliceQpY = 26 + init_qp_minus26 + slice_qp_delta stays in -QpBdOffsetY..=51.
        h.qp_delta = r.se_range(-125, 125, "slice_qp_delta")?;
        if pps.slice_chroma_qp_offsets_present {
            h.cb_qp_offset = r.se_range(-12, 12, "slice_cb_qp_offset")?;
            h.cr_qp_offset = r.se_range(-12, 12, "slice_cr_qp_offset")?;
        }
        let mut override_deblocking = false;
        if pps.deblocking_filter_override_enabled {
            override_deblocking = r.flag()?;
        }
        if override_deblocking {
            h.deblocking_disabled = r.flag()?;
            if !h.deblocking_disabled {
                h.beta_offset_div2 = r.se_range(-6, 6, "slice_beta_offset_div2")?;
                h.tc_offset_div2 = r.se_range(-6, 6, "slice_tc_offset_div2")?;
            } else {
                h.beta_offset_div2 = 0;
                h.tc_offset_div2 = 0;
            }
        }
        if pps.loop_filter_across_slices && (h.sao_luma || h.sao_chroma || !h.deblocking_disabled) {
            h.loop_filter_across_slices = r.flag()?;
        }
    }

    if pps.tiles_enabled || pps.entropy_coding_sync_enabled {
        let count = r.ue_max(MAX_ENTRY_POINT_OFFSETS, "num_entry_point_offsets")?;
        h.num_entry_point_offsets = count;
        if count > 0 {
            let offset_len_minus1 = r.ue_max(31, "offset_len_minus1")?;
            let bits = offset_len_minus1 + 1;
            let mut offsets = Vec::with_capacity(count as usize);
            for _ in 0..count {
                offsets.push(r.bits(bits)?);
            }
            h.entry_point_offset_minus1 = offsets;
        }
    }

    if pps.slice_header_extension_present {
        let length = r.ue_max(256, "slice_segment_header_extension_length")?;
        r.skip(8 * length as usize)?;
    }
    r.byte_alignment()?;
    h.data_offset = r.byte_offset();
    if h.data_offset > rbsp.len() {
        return Err(Error::Truncated);
    }
    Ok(h)
}
