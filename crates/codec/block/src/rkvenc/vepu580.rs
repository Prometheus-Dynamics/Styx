//! Rockchip VEPU580 (RK3588/RK3588S) H.264 encoder runner over `codec.block/1`.
//!
//! Register classes `0..=5` (`BASE`, `PIC`, `RC`, `PAR`, `SQI`, `SCL`) and read-only status class
//! `7` (`ST`, words `4096..4276`) are cross-checked against Lemnos `kernel/rs/regjob_vepu580.rs`
//! (commit `908bd07`) and `lemnos_driver_rkvenc::vepu580_h264`.
//!
//! Hardware status: untested on board (RK3588 VEPU580 DT binding pending).

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use lemnos_driver_rkvenc::layout::{AddressReg, Field, Region};
use lemnos_driver_rkvenc::vepu541_h264::vepu540;
use lemnos_driver_rkvenc::vepu580_h264::{
    self, READ_BACK, RegisterSet, SetError, WRITE_RUNS, base, par, pic, rc, sqi, st,
};
use styx_codec_api::{Codec, CodecDescriptor, CodecError, Encoder};
use styx_format::{FourCc, MediaFormat};
use styx_frame::{FrameEntry, FrameLease, Layouts, PlaneLayout};
use styx_h264::{ParameterSets, RateTarget, SHAPE};

use super::{
    HwRcConfig, NAME, PingPongScratch, RateControl, TAG_READ, TAG_WRITE, align_up, descriptor,
    ping_pong_scratch_bytes, rejected,
};
use crate::decoder::Session;
use crate::link::Link;

/// Serialized `codec.block/1` work-buffer size for VEPU580 classes `0..=5`.
///
/// The six writable classes total `23 + 94 + 57 + 374 + 122 + 679 = 1349` words (`5396` bytes),
/// plus item headers, work header, and up to 18 `BufferRef` descriptors (`~5788` bytes worst
/// case). `8192` bytes leaves generous headroom and fits well within `work.rs`'s `32 KiB`.
pub const VEPU580_WORK_BYTES: usize = 8192;

/// Exact byte length of VEPU580 class 7 (`ST`) read-back (`180` words).
pub const VEPU580_READ_BACK_BYTES: usize = 4 * READ_BACK.count as usize;

/// Required byte alignments enforced by Lemnos `kernel/rs/regjob_vepu580.rs` (`VEPU580_SLOTS`).
///
/// `lemnos_driver_rkvenc::vepu580_h264::pic` leaves header `align` at `1` where the vendor header
/// comment omits it, so we enforce the kernel's exact slot alignments explicitly before serializing.
const ALIGN_RFP: u32 = 4096;
const ALIGN_CMV: u32 = 1024;
const ALIGN_DSP: u32 = 1024;
const ALIGN_BS_RING: u32 = 128;

/// Decoded status fields from VEPU580 class 7 (`ST`, words `4096..4276`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vepu580Status {
    /// 40-bit encoded bitstream length in bytes (`reg4096 | (reg4097[7:0] << 32)`).
    pub bs_lgth: u64,
    /// `reg4104::ST_ENC` (bits `1:0`).
    pub st_enc: u8,
    /// `reg4104::ST_SCLR` (bit `2`).
    pub st_sclr: bool,
    /// `reg4107::BSBW_OVFL` (bit `0`): bitstream buffer overflow flag.
    pub bsbw_ovfl: bool,
    /// `reg4107::BSBW_ADDR` (bits `30:3`): hardware bitstream write pointer word.
    pub bsbw_addr: u32,
}

fn read_word(read_back: &[u8], word: u16) -> Result<u32, CodecError> {
    let rel = usize::from(word)
        .checked_sub(usize::from(READ_BACK.first))
        .ok_or_else(|| rejected(format!("VEPU580 status reg{word} is before READ_BACK")))?;
    let off = rel * 4;
    let bytes = read_back.get(off..off + 4).ok_or_else(|| {
        CodecError::Failed(format!(
            "{NAME}: VEPU580 read-back ({} bytes) missing reg{word}",
            read_back.len()
        ))
    })?;
    Ok(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
}

/// Parses VEPU580 class 7 (`ST`) read-back words (`reg4096/4097` 40-bit `bs_lgth`, `reg4104`,
/// `reg4107`).
pub fn parse_vepu580_status(read_back: &[u8]) -> Result<Vepu580Status, CodecError> {
    let low = read_word(read_back, 4096)?;
    let reg4097 = read_word(read_back, st::reg4097::BS_LGTH_H8.word)?;
    let high8 = (reg4097 >> st::reg4097::BS_LGTH_H8.lsb) & st::reg4097::BS_LGTH_H8.mask();
    let bs_lgth = u64::from(low) | (u64::from(high8) << 32);

    let reg4104 = read_word(read_back, st::reg4104::ST_ENC.word)?;
    let st_enc = ((reg4104 >> st::reg4104::ST_ENC.lsb) & st::reg4104::ST_ENC.mask()) as u8;
    let st_sclr = ((reg4104 >> st::reg4104::ST_SCLR.lsb) & 1) != 0;

    let reg4107 = read_word(read_back, st::reg4107::BSBW_OVFL.word)?;
    let bsbw_ovfl = ((reg4107 >> st::reg4107::BSBW_OVFL.lsb) & 1) != 0;
    let bsbw_addr = (reg4107 >> st::reg4107::BSBW_ADDR.lsb) & st::reg4107::BSBW_ADDR.mask();

    Ok(Vepu580Status {
        bs_lgth,
        st_enc,
        st_sclr,
        bsbw_ovfl,
        bsbw_addr,
    })
}

fn set_err(what: &str, error: SetError) -> CodecError {
    rejected(format!("vepu580 {what}: {error:?}"))
}

fn set_field(regs: &mut RegisterSet, field: Field, value: i64, what: &str) -> Result<(), CodecError> {
    regs.set(field, value).map_err(|e| set_err(what, e))
}

fn set_addr(
    regs: &mut RegisterSet,
    reg: AddressReg,
    align: u32,
    buffer: u32,
    offset: u32,
    what: &str,
) -> Result<(), CodecError> {
    if !offset.is_multiple_of(align.max(1)) {
        return Err(rejected(format!(
            "vepu580 {what} offset {offset} is not {align}-byte aligned"
        )));
    }
    regs.set_stream_address(reg, buffer, offset)
        .map_err(|e| set_err(what, e))
}

/// Picture-size-dependent VEPU580 motion-estimation / CIME line-buffer fields (`reg0220`,
/// `reg0222`).
#[must_use]
pub fn vepu580_me_fields(width: u32, height: u32) -> [(Field, i64); 5] {
    let mb_w = width.div_ceil(16);
    let mb_h = height.div_ceil(16);
    let pic_w = mb_w * 16;
    let pic_wd64 = pic_w.div_ceil(64) as i64;

    let mut cime_blk_w_max: i64 = 44;
    let mut cime_blk_h_max: i64 = 28;
    if cime_blk_w_max / 4 * 2 > (i64::from(mb_w) * 2 + 1) / 2 {
        cime_blk_w_max = (i64::from(mb_w) * 2 + 1) / 2 / 2 * 4;
    }
    let h_lim = i64::from((mb_h * 16).next_multiple_of(64)) / 128 * 4;
    if cime_blk_h_max / 4 > h_lim {
        cime_blk_h_max = i64::from((mb_h * 16).next_multiple_of(64)) / 128 * 16;
    }
    let cme_srch_h = (cime_blk_w_max / 4).clamp(0, 15);
    let cme_srch_v = (cime_blk_h_max / 4).clamp(0, 15);

    let pic_temp = (mb_w * 16).next_multiple_of(64);
    let cime_linebuf_w = i64::from(pic_temp / 64).min(511);
    let w_temp: i64 = 1296;
    let mut h_temp: i64 = 1;
    while w_temp > ((h_temp - 1) * cime_linebuf_w * 4 + (18 - h_temp) * 4 * 7) && h_temp < 17 {
        h_temp += 1;
    }
    if w_temp < ((h_temp - 1) * cime_linebuf_w * 4 + (18 - h_temp) * 4 * 7) {
        h_temp -= 1;
    }
    let cme_rama_h = h_temp.clamp(1, 31);

    let swin_scope_wd16 = (cme_srch_h + 3) / 4 * 2 + 1;
    let temp0 = (2 * cme_srch_v + 1).min(cme_rama_h);
    let temp1 = if pic_wd64 >= swin_scope_wd16 {
        swin_scope_wd16
    } else {
        pic_wd64 * 2
    };
    let cme_rama_max = (pic_wd64 * (temp0 - 1) + temp1).clamp(0, 2047);

    [
        (pic::reg0220::CME_SRCH_H, cme_srch_h),
        (pic::reg0220::CME_SRCH_V, cme_srch_v),
        (pic::reg0222::CME_LINEBUF_W, cime_linebuf_w),
        (pic::reg0222::CME_RAMA_H, cme_rama_h),
        (pic::reg0222::CME_RAMA_MAX, cme_rama_max),
    ]
}

/// VEPU580 class 2 (`RC`) chroma KLUT weights (`reg1056..reg1080`), matching VEPU540's table.
const KLUT_DEFAULTS: &[(Field, i64)] = &[
    (rc::reg1056::CHRM_KLUT_OFST, 0),
    (rc::reg1057::CHRM_KLUT_WGT0, 0x10),
    (rc::reg1057::CHRM_KLUT_WGT1_L9, 0x14),
    (rc::reg1058::CHRM_KLUT_WGT1_H9, 0x0),
    (rc::reg1058::CHRM_KLUT_WGT2, 0x19),
    (rc::reg1059::CHRM_KLUT_WGT3, 0x20),
    (rc::reg1059::CHRM_KLUT_WGT4_L9, 0x28),
    (rc::reg1060::CHRM_KLUT_WGT4_H9, 0x0),
    (rc::reg1060::CHRM_KLUT_WGT5, 0x32),
    (rc::reg1061::CHRM_KLUT_WGT6, 0x40),
    (rc::reg1061::CHRM_KLUT_WGT7_L9, 0x50),
    (rc::reg1062::CHRM_KLUT_WGT7_H9, 0x0),
    (rc::reg1062::CHRM_KLUT_WGT8, 0x65),
    (rc::reg1063::CHRM_KLUT_WGT9, 0x80),
    (rc::reg1063::CHRM_KLUT_WGT10_L9, 0xa1),
    (rc::reg1064::CHRM_KLUT_WGT10_H9, 0x0),
    (rc::reg1064::CHRM_KLUT_WGT11, 0xcb),
    (rc::reg1065::CHRM_KLUT_WGT12, 0x100),
    (rc::reg1065::CHRM_KLUT_WGT13_L9, 0x142),
    (rc::reg1066::CHRM_KLUT_WGT13_H9, 0x0),
    (rc::reg1066::CHRM_KLUT_WGT14, 0x196),
    (rc::reg1067::CHRM_KLUT_WGT15, 0x200),
    (rc::reg1067::CHRM_KLUT_WGT16_L9, 0x85),
    (rc::reg1068::CHRM_KLUT_WGT16_H9, 0x1),
    (rc::reg1068::CHRM_KLUT_WGT17, 0x32c),
    (rc::reg1069::CHRM_KLUT_WGT18, 0x400),
    (rc::reg1069::CHRM_KLUT_WGT19_L9, 0x10a),
    (rc::reg1070::CHRM_KLUT_WGT19_H9, 0x2),
    (rc::reg1070::CHRM_KLUT_WGT20, 0x659),
    (rc::reg1071::CHRM_KLUT_WGT21, 0x800),
    (rc::reg1071::CHRM_KLUT_WGT22_L9, 0x14),
    (rc::reg1072::CHRM_KLUT_WGT22_H9, 0x5),
    (rc::reg1072::CHRM_KLUT_WGT23, 0xcb2),
    (rc::reg1073::CHRM_KLUT_WGT24, 0x1000),
    (rc::reg1073::CHRM_KLUT_WGT25_L9, 0x28),
    (rc::reg1074::CHRM_KLUT_WGT25_H9, 0xa),
    (rc::reg1074::CHRM_KLUT_WGT26, 0x1965),
    (rc::reg1075::CHRM_KLUT_WGT27, 0x2000),
    (rc::reg1075::CHRM_KLUT_WGT28_L9, 0x51),
    (rc::reg1076::CHRM_KLUT_WGT28_H9, 0x14),
    (rc::reg1076::CHRM_KLUT_WGT29, 0x32cb),
    (rc::reg1077::CHRM_KLUT_WGT30, 0x4000),
    (rc::reg1077::CHRM_KLUT_WGT31_L9, 0xa2),
    (rc::reg1078::CHRM_KLUT_WGT31_H9, 0x28),
    (rc::reg1078::CHRM_KLUT_WGT32, 0x6597),
    (rc::reg1079::CHRM_KLUT_WGT33, 0x8000),
    (rc::reg1079::CHRM_KLUT_WGT34_L9, 0x145),
    (rc::reg1080::CHRM_KLUT_WGT34_H9, 0x50),
];

/// Packed AQ threshold words (`reg1041..1044`) and I/P step words (`reg1045..1048`) matching
/// VEPU540's `aq_tthd`/`aq_step` bytes.
const AQ_TTHD_WORDS: [u32; 4] = [0x0000_0000, 0x0505_0303, 0x0f08_0808, 0x1919_140f];
const AQ_STEP_WORDS: [u32; 4] = [0x3b3a_3938, 0x3f3e_3d3c, 0x0303_0100, 0x0808_0504];

/// VEPU580 class 3 (`PAR`) RDO lambda table (`reg1600..1651`: `vepu5xx_h264e_lambda_default_58[6..58]`).
const PAR_LAMBDA_GRPA: [u32; 52] = [
    0x0000_000e, 0x0000_0012, 0x0000_0016, 0x0000_001c, 0x0000_0024, 0x0000_002d, 0x0000_0039,
    0x0000_0048, 0x0000_005b, 0x0000_0073, 0x0000_0091, 0x0000_00b6, 0x0000_00e6, 0x0000_0122,
    0x0000_016d, 0x0000_01cc, 0x0000_0244, 0x0000_02db, 0x0000_0399, 0x0000_0489, 0x0000_05b6,
    0x0000_0733, 0x0000_0912, 0x0000_0b6d, 0x0000_0e66, 0x0000_1224, 0x0000_16db, 0x0000_1ccc,
    0x0000_2449, 0x0000_2db7, 0x0000_3999, 0x0000_4892, 0x0000_5b6f, 0x0000_7333, 0x0000_9124,
    0x0000_b6de, 0x0000_e666, 0x0001_2249, 0x0001_6dbc, 0x0001_cccc, 0x0002_4492, 0x0002_db79,
    0x0003_9999, 0x0004_8924, 0x0005_b6f2, 0x0007_3333, 0x0009_1249, 0x000b_6de5, 0x000e_6666,
    0x0012_2492, 0x0016_dbcb, 0x001c_cccc,
];

/// Populates VEPU580 writable classes `0..=5` (`BASE`, `PIC` non-address, `RC`, `PAR`, `SQI`,
/// `SCL`) for an H.264 frame. Never writes `reg0193` (`DUAL_CORE`) or `reg0021::RESETN_HW_EN`,
/// matching Lemnos `kernel/rs/regjob_vepu580.rs` confinement verbatim.
pub fn apply_vepu580_defaults(
    regs: &mut RegisterSet,
    width: u32,
    height: u32,
    hw_rc: Option<HwRcConfig>,
) -> Result<(), CodecError> {
    // Class 0: BASE (`reg0004..reg0022`).
    set_field(regs, base::reg0004::LKT_NUM, 0, "LKT_NUM")?;
    set_field(regs, base::reg0004::VEPU_CMD, 1, "VEPU_CMD")?;
    // Interrupt enables matching `INT_EN_MASK = 0x02ff` (all except watchdog bit 8).
    set_field(regs, base::reg0008::ENC_DONE_EN, 1, "ENC_DONE_EN")?;
    set_field(regs, base::reg0008::LKT_NODE_DONE_EN, 1, "LKT_NODE_DONE_EN")?;
    set_field(regs, base::reg0008::SCLR_DONE_EN, 1, "SCLR_DONE_EN")?;
    set_field(regs, base::reg0008::SLC_DONE_EN, 1, "SLC_DONE_EN")?;
    set_field(regs, base::reg0008::BSF_OFLW_EN, 1, "BSF_OFLW_EN")?;
    set_field(regs, base::reg0008::BRSP_OTSD_EN, 1, "BRSP_OTSD_EN")?;
    set_field(regs, base::reg0008::WBUS_ERR_EN, 1, "WBUS_ERR_EN")?;
    set_field(regs, base::reg0008::RBUS_ERR_EN, 1, "RBUS_ERR_EN")?;
    set_field(regs, base::reg0008::WDG_EN, 0, "WDG_EN")?;
    set_field(regs, base::reg0008::LKT_ERR_INT_EN, 1, "LKT_ERR_INT_EN")?;
    set_field(regs, base::reg0012::BSW_BUS_EDIN, 7, "BSW_BUS_EDIN")?;
    set_field(regs, base::reg0012::AFBC_BSIZE, 1, "AFBC_BSIZE")?;
    set_field(regs, base::reg0013::DSPR_OTSD, 1, "DSPR_OTSD")?;
    // `RESETN_HW_EN` (bit 1) stays 0 per `FUNC_EN_MASK = 0xffff_fffd`.
    set_field(regs, base::reg0021::CKE, 1, "CKE")?;
    set_field(regs, base::reg0021::RESETN_HW_EN, 0, "RESETN_HW_EN")?;
    set_field(regs, base::reg0021::ENC_DONE_TMVP_EN, 1, "ENC_DONE_TMVP_EN")?;
    set_field(regs, base::reg0021::SRAM_CKG_EN, 1, "SRAM_CKG_EN")?;

    // Class 1: PIC non-address defaults (never touch `reg0193` DUAL_CORE).
    set_field(regs, pic::reg0203::TXA_EN, 1, "TXA_EN")?;
    set_field(regs, pic::reg0220::RME_SRCH_H, 7, "RME_SRCH_H")?;
    set_field(regs, pic::reg0220::RME_SRCH_V, 5, "RME_SRCH_V")?;
    set_field(regs, pic::reg0221::PMV_MDST_H, 0, "PMV_MDST_H")?;
    set_field(regs, pic::reg0221::PMV_MDST_V, 0, "PMV_MDST_V")?;
    set_field(regs, pic::reg0221::MV_LIMIT, 2, "MV_LIMIT")?;
    set_field(regs, pic::reg0221::PMV_NUM, 2, "PMV_NUM")?;
    for (f, v) in vepu580_me_fields(width, height) {
        set_field(regs, f, v, "me")?;
    }
    set_field(regs, pic::reg0233::VTHD_Y, 2501, "VTHD_Y")?;
    set_field(regs, pic::reg0233::VTHD_C, 2501, "VTHD_C")?;
    set_field(regs, pic::reg0232::INTER_4X4, 1, "INTER_4X4")?;
    set_field(regs, pic::reg0232::CHRM_SPCL, 1, "CHRM_SPCL")?;
    set_field(regs, pic::reg0232::CCWA_E, 1, "CCWA_E")?;
    set_field(regs, pic::reg0232::ATR_E, 1, "ATR_E")?;
    set_field(regs, pic::reg0232::ATF_INTRA_E, 0, "ATF_INTRA_E")?;
    if width > 1920 {
        let mb_w = i64::from(width.div_ceil(16));
        set_field(regs, pic::reg0216::SLI_SPLT, 1, "SLI_SPLT")?;
        set_field(regs, pic::reg0216::SLI_SPLT_MODE, 1, "SLI_SPLT_MODE")?;
        set_field(regs, pic::reg0216::SLI_SPLT_CPST, 0, "SLI_SPLT_CPST")?;
        set_field(regs, pic::reg0216::SLI_FLSH, 1, "SLI_FLSH")?;
        set_field(regs, pic::reg0216::SLI_MAX_NUM_M1, 500, "SLI_MAX_NUM_M1")?;
        set_field(regs, pic::reg0218::SLI_SPLT_CNUM_M1, mb_w - 1, "SLI_SPLT_CNUM_M1")?;
        set_field(regs, pic::reg0252::SLI_CRS_EN, 0, "SLI_CRS_EN")?;
    } else {
        set_field(regs, pic::reg0252::SLI_CRS_EN, 1, "SLI_CRS_EN")?;
    }

    // Class 1: Phase 2 HW CTU Rate Control (`reg0212..reg0214`).
    if let Some(cfg) = hw_rc {
        let ctu_num = i64::from(width.div_ceil(16) * height.div_ceil(16));
        set_field(regs, pic::reg0212::RC_EN, i64::from(cfg.enabled), "RC_EN")?;
        set_field(regs, pic::reg0212::AQ_EN, i64::from(cfg.aq_enabled), "AQ_EN")?;
        set_field(regs, pic::reg0212::AQ_MODE, i64::from(cfg.aq_mode), "AQ_MODE")?;
        set_field(regs, pic::reg0212::RC_CTU_NUM, ctu_num, "RC_CTU_NUM")?;
        set_field(regs, pic::reg0213::RC_MIN_QP, i64::from(cfg.min_qp.min(51)), "RC_MIN_QP")?;
        set_field(regs, pic::reg0213::RC_MAX_QP, i64::from(cfg.max_qp.min(51)), "RC_MAX_QP")?;
        set_field(
            regs,
            pic::reg0213::RC_QP_RANGE,
            i64::from(cfg.qp_range.min(15)),
            "RC_QP_RANGE",
        )?;
        set_field(
            regs,
            pic::reg0214::CTU_EBIT,
            i64::from(cfg.ctu_ebit & 0x000f_ffff),
            "CTU_EBIT",
        )?;
    }

    // Class 2: RC (`reg1041..1048` AQ tables, `reg1056..1080` chroma KLUT).
    for (i, &w) in AQ_TTHD_WORDS.iter().enumerate() {
        let f = Field::new(Region::Class(2), 1041 + i as u16, 0, 32, false, true, &[]);
        set_field(regs, f, i64::from(w), "AQ_TTHD")?;
    }
    for (i, &w) in AQ_STEP_WORDS.iter().enumerate() {
        let f = Field::new(Region::Class(2), 1045 + i as u16, 0, 32, false, true, &[]);
        set_field(regs, f, i64::from(w), "AQ_STEP")?;
    }
    for &(f, v) in KLUT_DEFAULTS {
        set_field(regs, f, v, "KLUT")?;
    }

    // Class 3: PAR (`reg1472..1845`: quant bias, ATR thresholds/weights, CIME/RIME SQI, lambdas).
    set_field(regs, par::reg1484::QUANT_F_BIAS_I, 683, "QUANT_F_BIAS_I")?;
    set_field(regs, par::reg1484::QUANT_F_BIAS_P, 171, "QUANT_F_BIAS_P")?;
    set_field(regs, par::reg1488::ATR_THD0, 1, "ATR_THD0")?;
    set_field(regs, par::reg1488::ATR_THD1, 4, "ATR_THD1")?;
    set_field(regs, par::reg1489::ATR_THD2, 36, "ATR_THD2")?;
    set_field(regs, par::reg1489::ATR_THDQP, 45, "ATR_THDQP")?;
    set_field(regs, par::reg1490::ATR1_THD0, 1, "ATR1_THD0")?;
    set_field(regs, par::reg1490::ATR1_THD1, 4, "ATR1_THD1")?;
    set_field(regs, par::reg1491::ATR1_THD2, 49, "ATR1_THD2")?;
    set_field(regs, par::reg1492::LVL16_ATR_WGT0, 16, "LVL16_ATR_WGT0")?;
    set_field(regs, par::reg1492::LVL16_ATR_WGT1, 16, "LVL16_ATR_WGT1")?;
    set_field(regs, par::reg1492::LVL16_ATR_WGT2, 16, "LVL16_ATR_WGT2")?;
    set_field(regs, par::reg1493::LVL8_ATR_WGT0, 20, "LVL8_ATR_WGT0")?;
    set_field(regs, par::reg1493::LVL8_ATR_WGT1, 20, "LVL8_ATR_WGT1")?;
    set_field(regs, par::reg1493::LVL8_ATR_WGT2, 20, "LVL8_ATR_WGT2")?;
    set_field(regs, par::reg1494::LVL4_ATR_WGT0, 20, "LVL4_ATR_WGT0")?;
    set_field(regs, par::reg1494::LVL4_ATR_WGT1, 18, "LVL4_ATR_WGT1")?;
    set_field(regs, par::reg1494::LVL4_ATR_WGT2, 16, "LVL4_ATR_WGT2")?;
    for (i, &w) in PAR_LAMBDA_GRPA.iter().enumerate() {
        let f = Field::new(Region::Class(3), 1600 + i as u16, 0, 32, false, true, &[]);
        set_field(regs, f, i64::from(w), "RDO_WGTA_QP_GRPA")?;
    }

    // Class 4: SQI (`reg2048`).
    set_field(regs, sqi::reg2048::ATF_PSKIP_EN, 0, "ATF_PSKIP_EN")?;

    // Class 5: SCL (`reg2854`, flat scaling-list clock select).
    let scl_clk = Field::new(Region::Class(5), 2854, 0, 1, false, true, &[]);
    set_field(regs, scl_clk, 0, "SCAL_CLK_SEL")?;

    Ok(())
}

/// Rockchip VEPU580 (RK3588/RK3588S) H.264 encoder using register classes `0..=5` and status
/// class `7` (`ST`).
pub struct Vepu580 {
    descriptor: CodecDescriptor,
    link: Link,
    qp: u8,
    gop: u32,
    scratch: (u32, u32),
    sets: ParameterSets,
    regs: RegisterSet,
    work: Vec<u8>,
    item: Vec<u8>,
    read_back: Vec<u8>,
    idr_pic_id: u32,
    frame_index: u64,
    frame_num: u32,
    ref_slot: u8,
    rate_control: Option<RateControl>,
    hw_rc: Option<HwRcConfig>,
    last_qp: u8,
    last_frame_is_idr: bool,
    last_status: Option<Vepu580Status>,
}

impl std::fmt::Debug for Vepu580 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vepu580")
            .field("qp", &self.qp)
            .field("gop", &self.gop)
            .field("scratch", &self.scratch)
            .field("frame_index", &self.frame_index)
            .field("ref_slot", &self.ref_slot)
            .field("last_qp", &self.last_qp)
            .field("last_status", &self.last_status)
            .finish_non_exhaustive()
    }
}

impl Vepu580 {
    /// Creates a new VEPU580 H.264 encoder. Defaults to intra-only (`gop = 1`).
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
        scratch: (u32, u32),
        qp: u8,
    ) -> Result<Self, CodecError> {
        if qp > 51 {
            return Err(rejected(format!("QP {qp} is above 51")));
        }
        // Largest class is SCL (679 words) + 1 word for the starting register.
        let max_item_bytes = 4 * (1 + vepu580_h264::VEPU580_CLASSES[5].words as usize);
        Ok(Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            qp,
            gop: 1,
            scratch,
            sets: ParameterSets::new(),
            regs: RegisterSet::new(),
            work: vec![0; VEPU580_WORK_BYTES],
            item: Vec::with_capacity(max_item_bytes),
            read_back: vec![0; VEPU580_READ_BACK_BYTES],
            idr_pic_id: 0,
            frame_index: 0,
            frame_num: 0,
            ref_slot: 0,
            rate_control: None,
            hw_rc: None,
            last_qp: qp,
            last_frame_is_idr: true,
            last_status: None,
        })
    }

    /// Sets the GOP length (`0` or `1` = all-IDR; `> 1` = IDR with SPS/PPS followed by `gop - 1`
    /// P-frames using 2-slot ping-pong `RFPW/RFPR`, `DSPW/DSPR`, `CMVW/CMVR`).
    #[must_use]
    pub fn with_gop(mut self, gop: u32) -> Self {
        self.gop = gop.max(1);
        self
    }

    /// Updates the GOP length at runtime.
    pub fn set_gop(&mut self, gop: u32) {
        self.gop = gop.max(1);
    }

    /// Enables Phase 1 host bitrate control fed from `bs_lgth`.
    #[must_use]
    pub fn with_rate_control(mut self, target: RateTarget) -> Self {
        self.rate_control = Some(RateControl::new(target));
        self
    }

    /// Updates Phase 1 host bitrate control at runtime.
    pub fn set_rate_control(&mut self, target: Option<RateTarget>) {
        self.rate_control = target.map(RateControl::new);
    }

    /// Enables Phase 2 hardware CTU rate-control registers (`reg0212..reg0214`).
    #[must_use]
    pub fn with_hw_rc(mut self, cfg: HwRcConfig) -> Self {
        self.hw_rc = Some(cfg);
        self
    }

    /// Updates Phase 2 hardware CTU rate-control config at runtime.
    pub fn set_hw_rc(&mut self, cfg: Option<HwRcConfig>) {
        self.hw_rc = cfg;
    }

    /// Whether the underlying block session is open.
    pub fn is_open(&self) -> bool {
        self.link.is_open()
    }

    /// Register set of the most recent job.
    pub fn registers(&self) -> &RegisterSet {
        &self.regs
    }

    /// Last parsed class 7 (`ST`) status read-back.
    pub fn last_status(&self) -> Option<Vepu580Status> {
        self.last_status
    }

    /// QP used on the most recent frame.
    pub fn last_qp(&self) -> u8 {
        self.last_qp
    }

    /// Whether the most recent frame was an IDR.
    pub fn last_frame_is_idr(&self) -> bool {
        self.last_frame_is_idr
    }

    /// Active ping-pong reference slot index (`0` or `1`).
    pub fn ref_slot(&self) -> u8 {
        self.ref_slot
    }

    /// Current `idr_pic_id` (`0` or `1`).
    pub fn idr_pic_id(&self) -> u32 {
        self.idr_pic_id
    }

    /// Current `frame_num`.
    pub fn frame_num(&self) -> u32 {
        self.frame_num
    }

    /// Active host rate controller, if enabled.
    pub fn rate_control(&self) -> Option<&RateControl> {
        self.rate_control.as_ref()
    }

    fn fill(
        &mut self,
        (width, height): (u32, u32),
        source: (u32, PlaneLayout, PlaneLayout),
        bitstream: (u32, u32, u32, u32),
        is_idr: bool,
        qp: u8,
    ) -> Result<(), CodecError> {
        let inter = self.gop > 1;
        self.regs.clear();

        // Picture & QP.
        set_field(&mut self.regs, pic::reg0192::ENC_STND, vepu540::ENC_STND_H264, "ENC_STND")?;
        set_field(&mut self.regs, pic::reg0192::CUR_FRM_REF, 1, "CUR_FRM_REF")?;
        set_field(&mut self.regs, pic::reg0192::BS_SCP, 1, "BS_SCP")?;
        set_field(&mut self.regs, pic::reg0192::PIC_QP, i64::from(qp), "PIC_QP")?;
        set_field(
            &mut self.regs,
            pic::reg0196::PIC_WD8_M1,
            vepu540::pic_d8_m1(width),
            "PIC_WD8_M1",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0196::PIC_HD8_M1,
            vepu540::pic_d8_m1(height),
            "PIC_HD8_M1",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0197::PIC_WFILL,
            vepu540::pic_fill(width),
            "PIC_WFILL",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0197::PIC_HFILL,
            vepu540::pic_fill(height),
            "PIC_HFILL",
        )?;

        // Source NV12.
        let (input, luma, chroma) = source;
        set_field(&mut self.regs, pic::reg0198::SRC_CFMT, vepu540::SRC_CFMT_NV12, "SRC_CFMT")?;
        set_field(&mut self.regs, pic::reg0205::SRC_STRD0, luma.stride as i64, "SRC_STRD0")?;
        set_field(&mut self.regs, pic::reg0206::SRC_STRD1, chroma.stride as i64, "SRC_STRD1")?;
        let offset = |p: PlaneLayout| u32::try_from(p.offset).map_err(|_| rejected("plane offset"));
        let chroma_off = offset(chroma)?;
        set_addr(&mut self.regs, pic::reg0160::ADR_SRC0, 1, input, offset(luma)?, "ADR_SRC0")?;
        set_addr(&mut self.regs, pic::reg0161::ADR_SRC1, 1, input, chroma_off, "ADR_SRC1")?;
        set_addr(&mut self.regs, pic::reg0162::ADR_SRC2, 1, input, chroma_off, "ADR_SRC2")?;

        // Slice syntax.
        set_field(
            &mut self.regs,
            pic::reg0237::MAX_FNUM,
            i64::from(SHAPE.log2_max_frame_num - 4),
            "MAX_FNUM",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0238::ETPY_MODE,
            i64::from(SHAPE.cabac),
            "ETPY_MODE",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0238::CSIP_FLAG,
            i64::from(SHAPE.constrained_intra_pred),
            "CSIP_FLAG",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0238::NUM_REF0_IDX,
            i64::from(SHAPE.num_ref_idx_l0_default - 1),
            "NUM_REF0_IDX",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0238::PIC_INIT_QP,
            i64::from(SHAPE.pic_init_qp),
            "PIC_INIT_QP",
        )?;
        set_field(
            &mut self.regs,
            pic::reg0238::DBF_CP_FLG,
            i64::from(SHAPE.deblocking_filter_control_present),
            "DBF_CP_FLG",
        )?;
        set_field(&mut self.regs, pic::reg0239::PPS_ID, i64::from(SHAPE.ids), "PPS_ID")?;
        set_field(&mut self.regs, pic::reg0241::DIS_DBLK_IDC, 0, "DIS_DBLK_IDC")?;

        if is_idr {
            set_field(&mut self.regs, pic::reg0236::NAL_REF_IDC, 3, "NAL_REF_IDC")?;
            set_field(&mut self.regs, pic::reg0236::NAL_UNIT_TYPE, 5, "NAL_UNIT_TYPE")?;
            set_field(&mut self.regs, pic::reg0239::SLI_TYPE, 2, "SLI_TYPE")?;
            set_field(&mut self.regs, pic::reg0239::FRM_NUM, 0, "FRM_NUM")?;
            set_field(&mut self.regs, pic::reg0240::IDR_PID, i64::from(self.idr_pic_id), "IDR_PID")?;
            set_field(&mut self.regs, pic::reg0240::POC_LSB, 0, "POC_LSB")?;
            set_field(&mut self.regs, pic::reg0220::DLT_FRM_NUM, 0, "DLT_FRM_NUM")?;
        } else {
            let poc_lsb = (self.frame_num * 2) & 0xffff;
            set_field(&mut self.regs, pic::reg0236::NAL_REF_IDC, 2, "NAL_REF_IDC")?;
            set_field(&mut self.regs, pic::reg0236::NAL_UNIT_TYPE, 1, "NAL_UNIT_TYPE")?;
            set_field(&mut self.regs, pic::reg0239::SLI_TYPE, 0, "SLI_TYPE")?;
            set_field(&mut self.regs, pic::reg0239::FRM_NUM, i64::from(self.frame_num), "FRM_NUM")?;
            set_field(&mut self.regs, pic::reg0240::IDR_PID, 0, "IDR_PID")?;
            set_field(&mut self.regs, pic::reg0240::POC_LSB, i64::from(poc_lsb), "POC_LSB")?;
            set_field(&mut self.regs, pic::reg0220::DLT_FRM_NUM, 1, "DLT_FRM_NUM")?;
        }

        // Bitstream ring buffer.
        let (output, base_off, top, start) = bitstream;
        set_addr(&mut self.regs, pic::reg0173::BSBB_ADDR, ALIGN_BS_RING, output, base_off, "BSBB_ADDR")?;
        set_addr(&mut self.regs, pic::reg0172::BSBT_ADDR, ALIGN_BS_RING, output, top, "BSBT_ADDR")?;
        set_addr(&mut self.regs, pic::reg0174::BSBR_ADDR, ALIGN_BS_RING, output, base_off, "BSBR_ADDR")?;
        set_addr(&mut self.regs, pic::reg0175::ADR_BSBS, 1, output, start, "ADR_BSBS")?;

        // Scratch & ping-pong reference buffers.
        let (scratch, room) = self.scratch;
        if inter {
            let pp = PingPongScratch::compute(width, height)
                .ok_or_else(|| rejected("VEPU580 ping-pong scratch size overflow"))?;
            if pp.total_bytes > room {
                return Err(rejected(format!(
                    "VEPU580 ping-pong scratch needs {} bytes, buffer holds {room}",
                    pp.total_bytes
                )));
            }
            let wr = pp.slots[usize::from(self.ref_slot)];
            set_addr(&mut self.regs, pic::reg0163::RFPW_H_ADDR, ALIGN_RFP, scratch, wr.rfp_h, "RFPW_H")?;
            set_addr(&mut self.regs, pic::reg0164::RFPW_B_ADDR, ALIGN_RFP, scratch, wr.rfp_b, "RFPW_B")?;
            set_addr(&mut self.regs, pic::reg0169::DSPW_ADDR, ALIGN_DSP, scratch, wr.dsp, "DSPW")?;
            set_addr(&mut self.regs, pic::reg0167::CMVW_ADDR, ALIGN_CMV, scratch, wr.cmv, "CMVW")?;
            if !is_idr {
                let rd = pp.slots[usize::from(self.ref_slot ^ 1)];
                set_addr(&mut self.regs, pic::reg0165::RFPR_H_ADDR, ALIGN_RFP, scratch, rd.rfp_h, "RFPR_H")?;
                set_addr(&mut self.regs, pic::reg0166::RFPR_B_ADDR, ALIGN_RFP, scratch, rd.rfp_b, "RFPR_B")?;
                set_addr(&mut self.regs, pic::reg0170::DSPR_ADDR, ALIGN_DSP, scratch, rd.dsp, "DSPR")?;
                set_addr(&mut self.regs, pic::reg0168::CMVR_ADDR, ALIGN_CMV, scratch, rd.cmv, "CMVR")?;
            }
        } else {
            let mut at = 0u32;
            let specs: [(AddressReg, u32, fn(u32, u32) -> u32, &str); 3] = [
                (pic::reg0163::RFPW_H_ADDR, ALIGN_RFP, vepu540::rfpw_header_bytes, "RFPW_H"),
                (pic::reg0164::RFPW_B_ADDR, ALIGN_RFP, vepu540::rfpw_body_bytes, "RFPW_B"),
                (pic::reg0169::DSPW_ADDR, ALIGN_DSP, vepu540::dspw_bytes, "DSPW"),
            ];
            for (reg, align, bytes_fn, label) in specs {
                at = align_up(at, align).ok_or_else(|| rejected("scratch offset overflow"))?;
                let bytes = bytes_fn(width, height);
                let end = at
                    .checked_add(bytes)
                    .filter(|&e| e <= room)
                    .ok_or_else(|| {
                        rejected(format!(
                            "the scratch buffer holds {room} bytes, VEPU580 needs more"
                        ))
                    })?;
                set_addr(&mut self.regs, reg, align, scratch, at, label)?;
                at = end;
            }
        }

        // Apply classes 0..=5 defaults (must run before setting COLMV_STOR/LOAD).
        apply_vepu580_defaults(&mut self.regs, width, height, self.hw_rc)?;
        if inter {
            set_field(&mut self.regs, pic::reg0221::COLMV_STOR, 1, "COLMV_STOR")?;
            set_field(&mut self.regs, pic::reg0221::COLMV_LOAD, i64::from(!is_idr), "COLMV_LOAD")?;
        }

        Ok(())
    }

    fn build_work(&mut self) -> Result<usize, CodecError> {
        let job = self.regs.codec_job().map_err(|e| set_err("codec_job", e))?;
        let full = || rejected("VEPU580 job work does not fit its buffer");
        let mut builder = Builder::new(&mut self.work).ok_or_else(full)?;
        for r in job.refs {
            builder
                .reference(BufferRef {
                    slot: u32::from(r.register),
                    buffer: r.buffer,
                    offset: r.offset,
                    length: 0,
                })
                .ok_or_else(full)?;
        }
        for run in job.runs.iter().take(WRITE_RUNS) {
            self.item.clear();
            self.item
                .extend_from_slice(&u32::from(run.first).to_le_bytes());
            for w in run.registers {
                self.item.extend_from_slice(&w.to_le_bytes());
            }
            builder.item(TAG_WRITE, &self.item).ok_or_else(full)?;
        }
        let mut read = [0u8; 8];
        read[..4].copy_from_slice(&u32::from(job.read.first).to_le_bytes());
        read[4..].copy_from_slice(&u32::from(job.read.count).to_le_bytes());
        builder.item(TAG_READ, &read).ok_or_else(full)?;
        Ok(builder.finish())
    }
}

impl<M> Codec<M> for Vepu580 {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for Vepu580 {
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let format = *input.format();
        if format.code != FourCc::NV12 {
            return Err(rejected(format!("encodes NV12, not {}", format.code)));
        }
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let planes = &input.entry().layouts;
        let (Some(&luma), Some(&chroma)) = (planes.first(), planes.get(1)) else {
            return Err(rejected("an NV12 input has two planes"));
        };
        let input_buffer =
            u32::try_from(input.buffer_index()).map_err(|_| rejected("input buffer number"))?;
        let output_buffer =
            u32::try_from(output.buffer_index()).map_err(|_| rejected("output buffer number"))?;
        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| rejected("the output has no plane"))?;
        let base_off = u32::try_from(room.offset).map_err(|_| rejected("output offset"))?;
        if !base_off.is_multiple_of(ALIGN_BS_RING) {
            return Err(rejected(format!(
                "the output plane starts at {base_off}, not on {ALIGN_BS_RING} bytes"
            )));
        }

        let is_idr = self.gop <= 1 || self.frame_index.is_multiple_of(u64::from(self.gop));
        let qp = self
            .rate_control
            .map_or(self.qp, |rc| rc.qp(is_idr, self.qp));

        let header = if is_idr {
            let sets = self.sets.write(width as usize, height as usize)?;
            let header_len = sets.len();
            let mut write = output
                .write()
                .ok_or_else(|| rejected("the output is shared or not writable"))?;
            let plane = write
                .plane(0)
                .ok_or_else(|| rejected("the output has no plane"))?;
            plane
                .data
                .get_mut(..header_len)
                .ok_or_else(|| rejected("the output is smaller than the parameter sets"))?
                .copy_from_slice(sets);
            header_len
        } else {
            0
        };

        let room_len = u32::try_from(room.len).map_err(|_| rejected("output length"))?;
        let top = base_off + room_len / ALIGN_BS_RING * ALIGN_BS_RING;
        let start = base_off + header as u32;
        if start >= top {
            return Err(rejected("the output has no room after the parameter sets"));
        }

        self.fill(
            (width, height),
            (input_buffer, luma, chroma),
            (output_buffer, base_off, top, start),
            is_idr,
            qp,
        )?;
        let len = self.build_work()?;
        let work = std::mem::take(&mut self.work);
        let mut read_back = std::mem::take(&mut self.read_back);
        let ran = self.link.run_reading(&work[..len], &mut read_back);
        self.work = work;
        self.read_back = read_back;
        let count = ran?;
        let status = parse_vepu580_status(&self.read_back[..count as usize])?;
        if status.bsbw_ovfl {
            return Err(CodecError::Failed(format!(
                "{NAME}: VEPU580 bitstream buffer overflow (st_enc={}, bsbw_addr=0x{:x})",
                status.st_enc, status.bsbw_addr
            )));
        }
        let slice = usize::try_from(status.bs_lgth)
            .map_err(|_| CodecError::Failed(format!("{NAME}: VEPU580 bs_lgth overflow")))?;
        let total = header
            .checked_add(slice)
            .filter(|&t| t <= room.len)
            .ok_or_else(|| {
                CodecError::Failed(format!(
                    "{NAME}: VEPU580 wrote {slice} bytes past {header} into {} of room",
                    room.len
                ))
            })?;

        if let Some(rc) = &mut self.rate_control {
            rc.coded(is_idr, qp, total.saturating_mul(8));
        }
        self.last_status = Some(status);
        self.last_qp = qp;
        self.last_frame_is_idr = is_idr;
        let max_frame_num = 1u32 << SHAPE.log2_max_frame_num;
        if is_idr {
            self.idr_pic_id ^= 1;
            self.frame_num = 1 % max_frame_num;
        } else {
            self.frame_num = (self.frame_num + 1) % max_frame_num;
        }
        if self.gop > 1 {
            self.ref_slot ^= 1;
        }
        self.frame_index += 1;

        let layouts = Layouts::new(&[PlaneLayout::new(room.offset, total, total)])
            .ok_or_else(|| CodecError::Failed("one plane does not fit a layout".into()))?;
        let entry = FrameEntry::new(
            input.id(),
            input.timestamp_ns(),
            MediaFormat::new(FourCc::H264, format.resolution, format.color, format.range),
            layouts,
        );
        output
            .set_entry(entry)
            .map_err(|error| rejected(error.to_string()))
    }
}

/// Returns the total ping-pong scratch buffer size required for VEPU580 inter (IDR + P) encoding.
#[must_use]
pub fn vepu580_inter_scratch_bytes(width: u32, height: u32) -> Option<u32> {
    ping_pong_scratch_bytes(width, height)
}
