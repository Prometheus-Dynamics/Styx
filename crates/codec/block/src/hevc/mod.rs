//! HEVC (H.265) bitstream parsing for a stateless decoder's control structures:
//! Annex B NAL units, the VPS, SPS and PPS (with scaling lists and multi-SPS/PPS support),
//! slice segment headers (I/P/B, VCL NAL `0..=21`, ST/LT RPS, weighted prediction, dependent
//! slice inheritance, and tile/WPP entry points), POC tracking (8.3.1), and DPB/RPS/ref-pic-list
//! management (8.3.2 & 8.3.4). No `unsafe`.

#![forbid(unsafe_code)]

mod bits;
pub mod controls;
pub mod dpb;
pub mod poc;
mod ps;
mod slice;

#[cfg(test)]
mod tests;

pub use bits::{BitReader, Error, NalUnit, NalUnits, Result, nal_units, raw_index, unescape};
pub use controls::{DecodeMode, DriverProfile, StartCode};
pub use dpb::{DPB_SIZE, Dpb, DpbPic, NONE as DPB_NONE, RpsSets, SliceRefs, dpb_flags};
pub use poc::{PocResult, PocState};
pub use ps::{
    DEFAULT_8X8_INTER, DEFAULT_8X8_INTRA, DIAG_SCAN_4X4, DIAG_SCAN_8X8, Pps, ScalingListData, Sps,
    StRps, Vps, parse_pps, parse_scaling_list_data, parse_sps, parse_st_rps,
    parse_st_rps_from_pool, parse_vps,
};
pub use slice::{
    BLA_N_LP, BLA_W_LP, BLA_W_RADL, CRA_NUT, IDR_N_LP, IDR_W_RADL, RADL_N, RADL_R, RASL_N, RASL_R,
    SLICE_B, SLICE_I, SLICE_P, STSA_N, STSA_R, SliceHeader, TRAIL_N, TRAIL_R, TSA_N, TSA_R,
    is_bla, is_cra, is_idr, is_irap, is_radl, is_rasl, is_sub_layer_non_ref, is_vcl,
    parse_slice_header, parse_slice_header_with_prev, peek_pps_id,
};
