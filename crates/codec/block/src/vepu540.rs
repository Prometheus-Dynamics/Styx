//! Rockchip VEPU540 H.264 hardware register encodings, scratch-buffer sizing formulas, and
//! intra-frame defaults.
//!
//! Transcribed verbatim from Lemnos `origin/next` commit `b4c78b43`
//! (`drivers/rkvenc/src/vepu541_h264/vepu540.rs`, Apache-2.0 provenance from
//! `rockchip-linux/mpp` at `9b56348cc61393c84662e6d6dd78feae67773a36`). Replace this module with
//! `lemnos_driver_rkvenc::vepu541_h264::vepu540` once Styx's workspace Lemnos pin advances past
//! `b4c78b43` in sync with Orion.

use lemnos_driver_rkvenc::layout::{AddressReg, Field};
use lemnos_driver_rkvenc::vepu541_h264::{RegisterSet, SetError, l2, set};

use crate::rkvenc::Scratch;

/// `SRC_CFMT` (`reg017`, bits 5:2) encoding for 8-bit semi-planar YUV 4:2:0 (NV12, CbCr order).
pub const SRC_CFMT_NV12: i64 = 6;

/// `ENC_STND` (`reg013`, bit 0) encoding for H.264/AVC (`0 = H.264`, `1 = H.265`).
pub const ENC_STND_H264: i64 = 0;

/// Bitstream ring bottom/base address register (`ADR_BSBB`, `reg084`, 128 B aligned).
pub const BITSTREAM_BASE: AddressReg = set::reg084::BSBB_ADDR;

/// Bitstream ring top/end address register (`ADR_BSBT`, `reg083`, 128 B aligned).
pub const BITSTREAM_TOP: AddressReg = set::reg083::BSBT_ADDR;

/// Bitstream ring read pointer register (`ADR_BSBR`, `reg085`, 128 B aligned).
pub const BITSTREAM_READ: AddressReg = set::reg085::BSBR_ADDR;

/// Bitstream write start address register (`ADR_BSBS`, `reg086`, 1 B aligned).
pub const BITSTREAM_START: AddressReg = set::reg086::ADR_BSBS;

/// The VEPU540 writes the Annex-B start code, NAL header, and H.264 slice header itself.
pub const WRITES_SLICE_HEADER: bool = true;

const fn align_up(v: u32, align: u32) -> u32 {
    let rem = v % align;
    if rem == 0 { v } else { v + (align - rem) }
}

/// `PIC_WFILL` / `PIC_HFILL` (`reg012`): `align_up(dim, 16) - dim` (`0..=15`).
pub const fn pic_fill(dim: u32) -> i64 {
    (align_up(dim, 16) - dim) as i64
}

/// `PIC_WD8_M1` / `PIC_HD8_M1` (`reg012`): `align_up(dim, 16) / 8 - 1` (1080p -> 135).
pub const fn pic_d8_m1(dim: u32) -> i64 {
    (align_up(dim, 16) / 8 - 1) as i64
}

/// Compressed reconstructed-frame FBC header size for `ADR_RFPW_H` (`reg074`, 4 KiB aligned).
pub fn rfpw_header_bytes(width: u32, height: u32) -> u32 {
    let aligned_w = align_up(width, 64);
    let aligned_h = align_up(height, 64) + 16;
    align_up(aligned_w * aligned_h / 64, 8192)
}

/// Compressed reconstructed-frame FBC body size for `ADR_RFPW_B` (`reg075`, 4 KiB aligned).
pub fn rfpw_body_bytes(width: u32, height: u32) -> u32 {
    let aligned_w = align_up(width, 64);
    let aligned_h = align_up(height, 64) + 16;
    aligned_w * aligned_h * 3 / 2
}

/// Down-sampled thumbnail reference frame size for `ADR_DSPW` (`reg080`, 1 KiB aligned).
pub fn dspw_bytes(width: u32, height: u32) -> u32 {
    let aligned_w = align_up(width, 64);
    let aligned_h = align_up(height, 64) + 16;
    align_up((aligned_w / 64) * (aligned_h / 64) * 256, 8192)
}

/// Scratch write targets an H.264 intra-only job provides (`ADR_RFPW_H`, `ADR_RFPW_B`, `ADR_DSPW`).
/// `ADR_CMVW` (HEVC-only) and `ADR_MEIW` (`MEI_STOR = 0`) are omitted (0).
pub const INTRA_SCRATCH: &[Scratch] = &[
    Scratch {
        register: set::reg074::RFPW_H_ADDR,
        bytes: rfpw_header_bytes,
    },
    Scratch {
        register: set::reg075::RFPW_B_ADDR,
        bytes: rfpw_body_bytes,
    },
    Scratch {
        register: set::reg080::DSPW_ADDR,
        bytes: dspw_bytes,
    },
];

/// Static L1 (`Region::Set`) non-H.264 hardware defaults for a VEPU540 H.264 intra (I/IDR) frame.
pub const INTRA_START_L1: &[(Field, i64)] = &[
    // reg001 ENC_STRT
    (set::reg001::LKT_NUM, 0),
    (set::reg001::RKVENC_CMD, 1),
    (set::reg001::CLK_GATE_EN, 1),
    (set::reg001::RESETN_HW_EN, 0),
    (set::reg001::ENC_DONE_TMVP_EN, 1),
    // reg004 INT_EN (all except watchdog)
    (set::reg004::ENC_DONE_EN, 1),
    (set::reg004::LKT_DONE_EN, 1),
    (set::reg004::SCLR_DONE_EN, 1),
    (set::reg004::ENC_SLICE_DONE_EN, 1),
    (set::reg004::OFLW_DONE_EN, 1),
    (set::reg004::BRSP_DONE_EN, 1),
    (set::reg004::BERR_DONE_EN, 1),
    (set::reg004::RERR_DONE_EN, 1),
    (set::reg004::WDG_DONE_EN, 0),
    // reg013 ENC_PIC non-QP/non-standard flags for IDR with Annex-B start code
    (set::reg013::CUR_FRM_REF, 1),
    (set::reg013::BS_SCP, 1),
    (set::reg013::LAMB_MOD_SEL, 0),
    // reg015 DTRNS_MAP (BSW little-endian byte swap = 7, AFBC burst = 1)
    (set::reg015::BSW_BUS_EDIN, 7),
    (set::reg015::AFBC_BSIZE, 1),
    // reg016 DTRNS_CFG (VEPU540 union arm)
    (set::reg016::VEPU540_DSPR_OTSD, 1),
    (set::reg016::VEPU540_AXI_BRSP_CKE, 0),
    // reg022 / reg023 prep flags
    (set::reg022::TXA_EN, 1),
    (set::reg023::SLI_CRS_EN, 1),
    // reg025..reg049 chroma KLUT weight table for I-slice
    (set::reg025::CHRM_KLUT_OFST, 0),
    (set::reg026::CHRM_KLUT_WGT0, 0x10),
    (set::reg026::CHRM_KLUT_WGT1_L9, 0x14),
    (set::reg027::CHRM_KLUT_WGT1_H9, 0x0),
    (set::reg027::CHRM_KLUT_WGT2, 0x19),
    (set::reg028::CHRM_KLUT_WGT3, 0x20),
    (set::reg028::CHRM_KLUT_WGT4_L9, 0x28),
    (set::reg029::CHRM_KLUT_WGT4_H9, 0x0),
    (set::reg029::CHRM_KLUT_WGT5, 0x32),
    (set::reg030::CHRM_KLUT_WGT6, 0x40),
    (set::reg030::CHRM_KLUT_WGT7_L9, 0x50),
    (set::reg031::CHRM_KLUT_WGT7_H9, 0x0),
    (set::reg031::CHRM_KLUT_WGT8, 0x65),
    (set::reg032::CHRM_KLUT_WGT9, 0x80),
    (set::reg032::CHRM_KLUT_WGT10_L9, 0xa1),
    (set::reg033::CHRM_KLUT_WGT10_H9, 0x0),
    (set::reg033::CHRM_KLUT_WGT11, 0xcb),
    (set::reg034::CHRM_KLUT_WGT12, 0x100),
    (set::reg034::CHRM_KLUT_WGT13_L9, 0x142),
    (set::reg035::CHRM_KLUT_WGT13_H9, 0x0),
    (set::reg035::CHRM_KLUT_WGT14, 0x196),
    (set::reg036::CHRM_KLUT_WGT15, 0x200),
    (set::reg036::CHRM_KLUT_WGT16_L9, 0x85),
    (set::reg037::CHRM_KLUT_WGT16_H9, 0x1),
    (set::reg037::CHRM_KLUT_WGT17, 0x32c),
    (set::reg038::CHRM_KLUT_WGT18, 0x400),
    (set::reg038::CHRM_KLUT_WGT19_L9, 0x10a),
    (set::reg039::CHRM_KLUT_WGT19_H9, 0x2),
    (set::reg039::CHRM_KLUT_WGT20, 0x659),
    (set::reg040::CHRM_KLUT_WGT21, 0x800),
    (set::reg040::CHRM_KLUT_WGT22_L9, 0x14),
    (set::reg041::CHRM_KLUT_WGT22_H9, 0x5),
    (set::reg041::CHRM_KLUT_WGT23, 0xcb2),
    (set::reg042::CHRM_KLUT_WGT24, 0x1000),
    (set::reg042::CHRM_KLUT_WGT25_L9, 0x28),
    (set::reg043::CHRM_KLUT_WGT25_H9, 0xa),
    (set::reg043::CHRM_KLUT_WGT26, 0x1965),
    (set::reg044::CHRM_KLUT_WGT27, 0x2000),
    (set::reg044::CHRM_KLUT_WGT28_L9, 0x51),
    (set::reg045::CHRM_KLUT_WGT28_H9, 0x14),
    (set::reg045::CHRM_KLUT_WGT29, 0x32cb),
    (set::reg046::CHRM_KLUT_WGT30, 0x4000),
    (set::reg046::CHRM_KLUT_WGT31_L9, 0xa2),
    (set::reg047::CHRM_KLUT_WGT31_H9, 0x28),
    (set::reg047::CHRM_KLUT_WGT32, 0x6597),
    (set::reg048::CHRM_KLUT_WGT33, 0x8000),
    (set::reg048::CHRM_KLUT_WGT34_L9, 0x145),
    (set::reg049::CHRM_KLUT_WGT34_H9, 0x50),
    // reg089 / reg090 fixed ME sub-pel & PMV defaults for I-slice
    (set::reg089::RME_SRCH_H, 7),
    (set::reg089::RME_SRCH_V, 5),
    (set::reg090::PMV_MDST_H, 0),
    (set::reg090::PMV_MDST_V, 0),
    (set::reg090::MV_LIMIT, 2),
    (set::reg090::PMV_NUM, 2),
    // reg101 / reg102 RDO defaults (normal non-IPC mode)
    (set::reg101::VTHD_Y, 2501),
    (set::reg101::VTHD_C, 2501),
    (set::reg102::INTER_4X4, 1),
    (set::reg102::RDO_MASK, 0),
    (set::reg102::CHRM_SPCL, 1),
    (set::reg102::CCWA_E, 1),
    (set::reg102::ATR_E, 1),
    (set::reg102::ATF_EDG, 0),
    (set::reg102::ATF_LVL_E, 0),
    (set::reg102::ATF_INTRA_E, 0),
    (set::reg102::SATD_BYPS_FLG, 0),
];

/// Static L2 (`Region::L2`) hardware weights, thresholds, and lambda tables for a VEPU540 H.264
/// intra (I/IDR) frame.
pub const INTRA_START_L2: &[(Field, i64)] = &[
    // Intra prediction texture thresholds
    (l2::iprd_tthdy4::IPRD_TTHDY4[0], 1),
    (l2::iprd_tthdy4::IPRD_TTHDY4[1], 4),
    (l2::iprd_tthdy4::IPRD_TTHDY4[2], 9),
    (l2::iprd_tthdy4::IPRD_TTHDY4[3], 36),
    (l2::iprd_tthdc8::IPRD_TTHDC8[0], 1),
    (l2::iprd_tthdc8::IPRD_TTHDC8[1], 4),
    (l2::iprd_tthdc8::IPRD_TTHDC8[2], 9),
    (l2::iprd_tthdc8::IPRD_TTHDC8[3], 36),
    (l2::iprd_tthdy8::IPRD_TTHDY8[0], 1),
    (l2::iprd_tthdy8::IPRD_TTHDY8[1], 4),
    (l2::iprd_tthdy8::IPRD_TTHDY8[2], 9),
    (l2::iprd_tthdy8::IPRD_TTHDY8[3], 36),
    (l2::iprd_tthd_ul::IPRD_TTHD_UL, 0x9c5),
    // Intra prediction weights
    (l2::iprd_wgty8::IPRD_WGTY8[0], 0x30),
    (l2::iprd_wgty8::IPRD_WGTY8[1], 0x3c),
    (l2::iprd_wgty8::IPRD_WGTY8[2], 0x28),
    (l2::iprd_wgty8::IPRD_WGTY8[3], 0x30),
    (l2::iprd_wgty4::IPRD_WGTY4[0], 0x30),
    (l2::iprd_wgty4::IPRD_WGTY4[1], 0x3c),
    (l2::iprd_wgty4::IPRD_WGTY4[2], 0x28),
    (l2::iprd_wgty4::IPRD_WGTY4[3], 0x30),
    (l2::iprd_wgty16::IPRD_WGTY16[0], 0x30),
    (l2::iprd_wgty16::IPRD_WGTY16[1], 0x3c),
    (l2::iprd_wgty16::IPRD_WGTY16[2], 0x28),
    (l2::iprd_wgty16::IPRD_WGTY16[3], 0x30),
    (l2::iprd_wgtc8::IPRD_WGTC8[0], 0x24),
    (l2::iprd_wgtc8::IPRD_WGTC8[1], 0x2a),
    (l2::iprd_wgtc8::IPRD_WGTC8[2], 0x1c),
    (l2::iprd_wgtc8::IPRD_WGTC8[3], 0x20),
    // Quantization dead-zone bias
    (l2::qnt_bias_comb::QNT_BIAS_I, 683),
    (l2::qnt_bias_comb::QNT_BIAS_P, 171),
    // ATR thresholds & weights (I-slice, normal mode)
    (l2::atr_thd0_h264::ATR_THD0, 1),
    (l2::atr_thd0_h264::ATR_THD1, 4),
    (l2::atr_thd1_h264::ATR_THD2, 36),
    (l2::atr_thd1_h264::ATR_QP, 45),
    (l2::atr_wgt16_h264::ATR_LV16_WGT0, 16),
    (l2::atr_wgt16_h264::ATR_LV16_WGT1, 16),
    (l2::atr_wgt16_h264::ATR_LV16_WGT2, 16),
    (l2::atr_wgt8_h264::ATR_LV8_WGT0, 20),
    (l2::atr_wgt8_h264::ATR_LV8_WGT1, 20),
    (l2::atr_wgt8_h264::ATR_LV8_WGT2, 20),
    (l2::atr_wgt4_h264::ATR_LV4_WGT0, 20),
    (l2::atr_wgt4_h264::ATR_LV4_WGT1, 18),
    (l2::atr_wgt4_h264::ATR_LV4_WGT2, 16),
    // ATF thresholds, weights & offsets
    (l2::atf_tthd::ATF_TTHD[0], 0),
    (l2::atf_tthd::ATF_TTHD[1], 64),
    (l2::atf_tthd::ATF_TTHD[2], 144),
    (l2::atf_tthd::ATF_TTHD[3], 2500),
    (l2::atf_sthd0_h264::ATF_STHD_10, 80),
    (l2::atf_sthd0_h264::ATF_STHD_MAX, 280),
    (l2::atf_sthd1_h264::ATF_STHD_11, 144),
    (l2::atf_sthd1_h264::ATF_STHD_20, 192),
    (l2::atf_wgt0_h264::ATF_WGT10, 26),
    (l2::atf_wgt0_h264::ATF_WGT11, 24),
    (l2::atf_wgt1_h264::ATF_WGT12, 19),
    (l2::atf_wgt1_h264::ATF_WGT20, 22),
    (l2::atf_wgt2_h264::ATF_WGT21, 19),
    (l2::atf_wgt2_h264::ATF_WGT30, 19),
    (l2::atf_ofst0_h264::ATF_OFST10, 3500),
    (l2::atf_ofst0_h264::ATF_OFST11, 3500),
    (l2::atf_ofst1_h264::ATF_OFST12, 0),
    (l2::atf_ofst1_h264::ATF_OFST20, 3500),
    (l2::atf_ofst2_h264::ATF_OFST21, 1000),
    (l2::atf_ofst2_h264::ATF_OFST30, 0),
    // wgt_qp_grpa: vepu5xx_h264e_lambda_default_58[6..58]
    (l2::wgt_qp_grpa::WGT_QP_GRPA[0], 0x0000_000e),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[1], 0x0000_0012),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[2], 0x0000_0016),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[3], 0x0000_001c),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[4], 0x0000_0024),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[5], 0x0000_002d),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[6], 0x0000_0039),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[7], 0x0000_0048),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[8], 0x0000_005b),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[9], 0x0000_0073),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[10], 0x0000_0091),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[11], 0x0000_00b6),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[12], 0x0000_00e6),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[13], 0x0000_0122),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[14], 0x0000_016d),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[15], 0x0000_01cc),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[16], 0x0000_0244),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[17], 0x0000_02db),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[18], 0x0000_0399),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[19], 0x0000_0489),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[20], 0x0000_05b6),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[21], 0x0000_0733),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[22], 0x0000_0912),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[23], 0x0000_0b6d),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[24], 0x0000_0e66),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[25], 0x0000_1224),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[26], 0x0000_16db),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[27], 0x0000_1ccc),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[28], 0x0000_2449),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[29], 0x0000_2db7),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[30], 0x0000_3999),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[31], 0x0000_4892),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[32], 0x0000_5b6f),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[33], 0x0000_7333),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[34], 0x0000_9124),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[35], 0x0000_b6de),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[36], 0x0000_e666),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[37], 0x0001_2249),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[38], 0x0001_6dbc),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[39], 0x0001_cccc),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[40], 0x0002_4492),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[41], 0x0002_db79),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[42], 0x0003_9999),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[43], 0x0004_8924),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[44], 0x0005_b6f2),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[45], 0x0007_3333),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[46], 0x0009_1249),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[47], 0x000b_6de5),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[48], 0x000e_6666),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[49], 0x0012_2492),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[50], 0x0016_dbcb),
    (l2::wgt_qp_grpa::WGT_QP_GRPA[51], 0x001c_cccc),
    // wgt_qp_grpb: vepu5xx_h264e_lambda_default_58[5..57]
    (l2::wgt_qp_grpb::WGT_QP_GRPB[0], 0x0000_000b),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[1], 0x0000_000e),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[2], 0x0000_0012),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[3], 0x0000_0016),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[4], 0x0000_001c),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[5], 0x0000_0024),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[6], 0x0000_002d),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[7], 0x0000_0039),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[8], 0x0000_0048),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[9], 0x0000_005b),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[10], 0x0000_0073),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[11], 0x0000_0091),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[12], 0x0000_00b6),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[13], 0x0000_00e6),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[14], 0x0000_0122),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[15], 0x0000_016d),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[16], 0x0000_01cc),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[17], 0x0000_0244),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[18], 0x0000_02db),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[19], 0x0000_0399),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[20], 0x0000_0489),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[21], 0x0000_05b6),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[22], 0x0000_0733),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[23], 0x0000_0912),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[24], 0x0000_0b6d),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[25], 0x0000_0e66),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[26], 0x0000_1224),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[27], 0x0000_16db),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[28], 0x0000_1ccc),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[29], 0x0000_2449),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[30], 0x0000_2db7),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[31], 0x0000_3999),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[32], 0x0000_4892),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[33], 0x0000_5b6f),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[34], 0x0000_7333),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[35], 0x0000_9124),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[36], 0x0000_b6de),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[37], 0x0000_e666),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[38], 0x0001_2249),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[39], 0x0001_6dbc),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[40], 0x0001_cccc),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[41], 0x0002_4492),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[42], 0x0002_db79),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[43], 0x0003_9999),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[44], 0x0004_8924),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[45], 0x0005_b6f2),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[46], 0x0007_3333),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[47], 0x0009_1249),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[48], 0x000b_6de5),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[49], 0x000e_6666),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[50], 0x0012_2492),
    (l2::wgt_qp_grpb::WGT_QP_GRPB[51], 0x0016_dbcb),
    // AQ thresholds and I-slice steps (6-bit two's complement masked with 0x3f)
    (l2::aq_tthd::AQ_TTHD[0], 0),
    (l2::aq_tthd::AQ_TTHD[1], 0),
    (l2::aq_tthd::AQ_TTHD[2], 0),
    (l2::aq_tthd::AQ_TTHD[3], 0),
    (l2::aq_tthd::AQ_TTHD[4], 3),
    (l2::aq_tthd::AQ_TTHD[5], 3),
    (l2::aq_tthd::AQ_TTHD[6], 5),
    (l2::aq_tthd::AQ_TTHD[7], 5),
    (l2::aq_tthd::AQ_TTHD[8], 8),
    (l2::aq_tthd::AQ_TTHD[9], 8),
    (l2::aq_tthd::AQ_TTHD[10], 8),
    (l2::aq_tthd::AQ_TTHD[11], 15),
    (l2::aq_tthd::AQ_TTHD[12], 15),
    (l2::aq_tthd::AQ_TTHD[13], 20),
    (l2::aq_tthd::AQ_TTHD[14], 25),
    (l2::aq_tthd::AQ_TTHD[15], 25),
    (l2::aq_step::AQ_STEP[0], 0x38),
    (l2::aq_step::AQ_STEP[1], 0x39),
    (l2::aq_step::AQ_STEP[2], 0x3a),
    (l2::aq_step::AQ_STEP[3], 0x3b),
    (l2::aq_step::AQ_STEP[4], 0x3c),
    (l2::aq_step::AQ_STEP[5], 0x3d),
    (l2::aq_step::AQ_STEP[6], 0x3e),
    (l2::aq_step::AQ_STEP[7], 0x3f),
    (l2::aq_step::AQ_STEP[8], 0),
    (l2::aq_step::AQ_STEP[9], 1),
    (l2::aq_step::AQ_STEP[10], 3),
    (l2::aq_step::AQ_STEP[11], 3),
    (l2::aq_step::AQ_STEP[12], 4),
    (l2::aq_step::AQ_STEP[13], 5),
    (l2::aq_step::AQ_STEP[14], 8),
    (l2::aq_step::AQ_STEP[15], 8),
    // RME MVD penalty (normal mode)
    (l2::rme_mvd_penalty::MVD_PNLT_E, 0),
    (l2::rme_mvd_penalty::MVD_PNLT_COEF, 0),
    (l2::rme_mvd_penalty::MVD_PNLT_CNST, 16000),
    (l2::rme_mvd_penalty::MVD_PNLT_LTHD, 0),
    (l2::rme_mvd_penalty::MVD_PNLT_HTHD, 0),
    // ATR1 thresholds
    (l2::atr1_thd0_h264::ATR1_THD0, 1),
    (l2::atr1_thd0_h264::ATR1_THD1, 4),
    (l2::atr1_thd1_h264::ATR1_THD2, 49),
];

/// Picture-size-dependent VEPU540 motion-estimation / CIME line-buffer fields (`reg089`, `reg091`).
pub fn me_fields(width: u32, height: u32) -> [(Field, i64); 5] {
    let mb_w = align_up(width, 16) / 16;
    let mb_h = align_up(height, 16) / 16;
    let pic_w = mb_w * 16;
    let pic_wd64 = i64::from(pic_w.div_ceil(64));

    let mut cime_blk_w_max: i64 = 44;
    let mut cime_blk_h_max: i64 = 28;
    if cime_blk_w_max / 4 * 2 > (i64::from(mb_w) * 2 + 1) / 2 {
        cime_blk_w_max = (i64::from(mb_w) * 2 + 1) / 2 / 2 * 4;
    }
    let h_lim = i64::from(align_up(mb_h * 16, 64)) / 128 * 4;
    if cime_blk_h_max / 4 > h_lim {
        cime_blk_h_max = i64::from(align_up(mb_h * 16, 64)) / 128 * 16;
    }
    let cme_srch_h = cime_blk_w_max / 4;
    let cme_srch_v = cime_blk_h_max / 4;

    let pic_temp = align_up(align_up(width, 16), 64);
    let cime_linebuf_w = i64::from(pic_temp / 64);
    let w_temp: i64 = 1296;
    let mut h_temp: i64 = 1;
    while w_temp > ((h_temp - 1) * cime_linebuf_w * 4 + (18 - h_temp) * 4 * 7) && h_temp < 17 {
        h_temp += 1;
    }
    if w_temp < ((h_temp - 1) * cime_linebuf_w * 4 + (18 - h_temp) * 4 * 7) {
        h_temp -= 1;
    }
    let cme_rama_h = h_temp;

    let swin_scope_wd16 = (cme_srch_h + 3) / 4 * 2 + 1;
    let temp0 = (2 * cme_srch_v + 1).min(cme_rama_h);
    let temp1 = if pic_wd64 >= swin_scope_wd16 {
        swin_scope_wd16
    } else {
        pic_wd64 * 2
    };
    let cme_rama_max = pic_wd64 * (temp0 - 1) + temp1;

    [
        (set::reg089::CME_SRCH_H, cme_srch_h),
        (set::reg089::CME_SRCH_V, cme_srch_v),
        (set::reg091::CME_LINEBUF_W, cime_linebuf_w),
        (set::reg091::CME_RAMA_H, cme_rama_h),
        (set::reg091::CME_RAMA_MAX, cme_rama_max),
    ]
}

/// VEPU540 forced per-row slice split fields required when `width > 1920`.
pub fn wide_slice_split_fields(width: u32) -> Option<[(Field, i64); 7]> {
    if width <= 1920 {
        return None;
    }
    let mb_w = i64::from(align_up(width, 16) >> 4);
    Some([
        (set::reg087::SLI_SPLT, 1),
        (set::reg087::SLI_SPLT_MODE, 1),
        (set::reg087::SLI_SPLT_CPST, 0),
        (set::reg087::SLI_MAX_NUM_M1, 500),
        (set::reg087::SLI_FLSH, 1),
        (set::reg087::SLI_SPLT_CNUM_M1, mb_w - 1),
        (set::reg023::SLI_CRS_EN, 0),
    ])
}

/// Applies all VEPU540 non-H.264 hardware defaults for an intra (I/IDR) frame.
pub fn apply_intra_defaults(
    regs: &mut RegisterSet,
    width: u32,
    height: u32,
) -> Result<(), SetError> {
    for &(field, value) in INTRA_START_L1 {
        regs.set(field, value)?;
    }
    for (field, value) in me_fields(width, height) {
        regs.set(field, value)?;
    }
    if let Some(split) = wide_slice_split_fields(width) {
        for (field, value) in split {
            regs.set(field, value)?;
        }
    }
    for &(field, value) in INTRA_START_L2 {
        regs.set_l2(field, value)?;
    }
    Ok(())
}
