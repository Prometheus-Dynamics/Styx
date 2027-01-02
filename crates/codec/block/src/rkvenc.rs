//! H.264 on Rockchip rkvenc blocks (`rk-mpp:rkvenc`: VEPU540/VEPU541 and VEPU580), through
//! `codec.block/1`: NV12 frames in, IDR and P-frame H.264 access units out.
//!
//! Lemnos owns the block and its register layout (`lemnos-driver-rkvenc`'s `RegisterSet`, the
//! job builder), and Styx owns the bitstream: the SPS and PPS ([`styx_h264::ParameterSets`]),
//! the values of the slice's syntax elements, the GOP cadence, and rate control.
//!
//! # Variants
//!
//! [`RkvencH264`] dispatches cleanly between:
//! - [`Vepu540`]: VEPU540/VEPU541 flat L1+L2 register set (RK3566/RK3568, `regjob_vepu540.rs`).
//! - [`Vepu580`]: VEPU580 class-based register set (classes `0..=5` write, class `7` read-back;
//!   RK3588/RK3588S, `regjob_vepu580.rs`).
//!
//! # P-frames and Rate Control
//!
//! By default (`gop = 1`) both variants emit intra-only IDR access units matching the original
//! scratch layout (`RFPW_H`, `RFPW_B`, `DSPW`). Setting `gop > 1` (via [`Vepu540::with_gop`] or
//! [`Vepu580::with_gop`]) enables 2-slot ping-pong reference/reconstructed buffers (`RFPW/RFPR`,
//! `DSPW/DSPR`, `CMVW/CMVR`) and emits periodic IDRs with SPS/PPS followed by P-frames
//! (`NAL_UNIT_TYPE = 1`, `SLI_TYPE = 0`, `DLT_FRM_NUM = 1`, `COLMV_STOR/LOAD`).
//!
//! Phase 1 host rate control ([`RateControl`], mirroring `styx_h264::rate::RateControl` over
//! [`styx_h264::RateTarget`]) updates QP from each frame's `BS_LGTH` read-back. Phase 2 hardware
//! CTU rate control ([`HwRcConfig`]) programs `RC_EN`, `AQ_EN`, `AQ_MODE`, `RC_CTU_NUM`,
//! `RC_MIN_QP`, `RC_MAX_QP`, `RC_QP_RANGE`, and `CTU_EBIT`.
//!
//! Hardware status: untested on board.

mod vepu580;

pub use vepu580::{
    VEPU580_READ_BACK_BYTES, VEPU580_WORK_BYTES, Vepu580, Vepu580Status, apply_vepu580_defaults,
    parse_vepu580_status, vepu580_inter_scratch_bytes, vepu580_me_fields,
};

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use lemnos_driver_rkvenc::layout::{AddressReg, Field, Region};
use lemnos_driver_rkvenc::vepu541_h264::vepu540;
use lemnos_driver_rkvenc::vepu541_h264::{READ_BACK, RegisterSet, SetError, ret, set};
use styx_codec_api::{
    Backend, Candidate, Codec, CodecDescriptor, CodecError, CodecKind, Encoder, Implementation,
};
use styx_format::{FourCc, MediaFormat};
use styx_frame::{FrameEntry, FrameLease, Layouts, PlaneLayout};
use styx_h264::{ParameterSets, RateTarget, SHAPE};

use crate::decoder::Session;
use crate::link::Link;

/// The name the encoder registers under.
pub const NAME: &str = "h264-rkvenc";

/// The block name `codec.block/1` gives the encoder (`rk-mpp`'s `codec` module).
pub const BLOCK: &str = "rk-mpp:rkvenc";

/// The rk-mpp block's work item that carries register values: the first register, then the
/// values (`lemnos-driver-rk-mpp`'s `codec::TAG_WRITE`; the tests check it is the same).
pub const TAG_WRITE: u32 = 1;
/// The rk-mpp block's work item that names the registers read back: the first and how many
/// (`codec::TAG_READ`).
pub const TAG_READ: u32 = 2;

/// The VEPU540 facts Lemnos was asked for: all six were answered in Lemnos `b4c78b43`
/// (`lemnos_driver_rkvenc::vepu541_h264::vepu540`), so none remain missing.
pub const MISSING: [&str; 0] = [];

/// A buffer the block writes for its own use: the register that names it, and its size for a
/// `width` x `height` picture.
pub use lemnos_driver_rkvenc::vepu541_h264::vepu540::ScratchSpec as Scratch;

/// Callback that applies picture-size-dependent L1 and L2 hardware defaults to a [`RegisterSet`].
pub type DefaultsFn = fn(&mut RegisterSet, u32, u32) -> Result<(), SetError>;

/// How many bytes of work one job takes at most.
///
/// Bumped from `4096` to `8192` so VEPU580 classes `0..=5` (`5396` B of register payload plus
/// headers and up to 18 `BufferRef`s) fit in a single work buffer.
const WORK_BYTES: usize = 8192;

/// The read-back's bytes for VEPU540/VEPU541: every register from `READ_BACK.first`, 4 bytes each.
const READ_BACK_BYTES: usize = 4 * READ_BACK.count as usize;

/// Required alignments for ping-pong scratch targets (`regjob_vepu540.rs` / `regjob_vepu580.rs`).
const ALIGN_RFP: u32 = 4096;
const ALIGN_DSP: u32 = 1024;
const ALIGN_CMV: u32 = 1024;

// ---------------------------------------------------------------------------------------------
// Rate control (Phase 1 host loop + Phase 2 hardware CTU RC register config)

const RC_I_WEIGHT: f64 = 3.0;
const RC_CATCH_UP: f64 = 1.0 / 8.0;
const RC_MAX_STEP: i32 = 4;
const RC_QP_RANGE: (i32, i32) = (10, 51);

fn qstep(qp: i32) -> f64 {
    2f64.powf(f64::from(qp) / 6.0)
}

#[derive(Clone, Copy, Debug, Default)]
struct RcKind {
    last: Option<(f64, i32)>,
}

/// Picture-level host rate controller driven by [`styx_h264::RateTarget`] and fed from hardware
/// `BS_LGTH` read-back.
///
/// Mirrors `styx_h264::rate::RateControl` (which is `pub(super)` in `styx-h264`) so both
/// hardware encoders (`rkvenc` and `a733_ve`) share one zero-allocation QP adjustment loop.
#[derive(Clone, Copy, Debug)]
pub struct RateControl {
    target: RateTarget,
    excess: f64,
    intra: RcKind,
    inter: RcKind,
}

impl RateControl {
    /// Creates a new rate controller aiming for `target`.
    #[must_use]
    pub fn new(target: RateTarget) -> Self {
        Self {
            target,
            excess: 0.0,
            intra: RcKind::default(),
            inter: RcKind::default(),
        }
    }

    /// Configured bitrate and frame-rate target.
    #[must_use]
    pub fn target(&self) -> RateTarget {
        self.target
    }

    /// Accumulated excess (positive) or deficit (negative) bits relative to target.
    #[must_use]
    pub fn excess_bits(&self) -> f64 {
        self.excess
    }

    fn per_picture(&self) -> f64 {
        f64::from(self.target.bits_per_second) / self.target.fps.max(1e-3)
    }

    /// Picks the QP for the next picture (`idr = true` for I/IDR), falling back to `fallback`
    /// before any picture of either type has been coded.
    #[must_use]
    pub fn qp(&self, idr: bool, fallback: u8) -> u8 {
        let (kind, other) = if idr {
            (&self.intra, &self.inter)
        } else {
            (&self.inter, &self.intra)
        };
        let weight = if idr { RC_I_WEIGHT } else { 1.0 };
        let budget = (weight * self.per_picture() - RC_CATCH_UP * self.excess)
            .max(weight * self.per_picture() / 8.0);
        let qp = match kind.last {
            Some((complexity, last)) => {
                let qp = (6.0 * (complexity / budget).log2()).round() as i32;
                qp.clamp(last - RC_MAX_STEP, last + RC_MAX_STEP)
            }
            None => other.last.map_or(i32::from(fallback), |(_, qp)| qp),
        };
        qp.clamp(RC_QP_RANGE.0, RC_QP_RANGE.1) as u8
    }

    /// Records a coded picture's type, QP, and total encoded size in bits.
    pub fn coded(&mut self, idr: bool, qp: u8, bits: usize) {
        let bits = bits as f64;
        self.excess += bits - self.per_picture();
        let kind = if idr {
            &mut self.intra
        } else {
            &mut self.inter
        };
        kind.last = Some((bits.max(1.0) * qstep(i32::from(qp)), i32::from(qp)));
    }
}

/// Phase 2 hardware CTU-level rate-control register settings (`RC_EN`, `AQ_EN`, `AQ_MODE`,
/// `CTU_EBIT`, `RC_MIN_QP`, `RC_MAX_QP`, `RC_QP_RANGE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwRcConfig {
    pub enabled: bool,
    pub aq_enabled: bool,
    pub aq_mode: bool,
    pub min_qp: u8,
    pub max_qp: u8,
    /// Allowed per-CTU delta QP step around the picture QP (`0..=7` signed on VEPU540, `0..=15`
    /// on VEPU580).
    pub qp_range: u8,
    /// Expected bits per CTU (`CTU_EBIT`, 20-bit field).
    pub ctu_ebit: u32,
}

impl HwRcConfig {
    /// Builds a hardware CTU rate-control config derived from `target` and picture size.
    #[must_use]
    pub fn for_target(target: RateTarget, width: u32, height: u32, min_qp: u8, max_qp: u8) -> Self {
        let ctu_count = (width.div_ceil(16) * height.div_ceil(16)).max(1);
        let bits_per_frame = f64::from(target.bits_per_second) / target.fps.max(1e-3);
        let ctu_ebit = (bits_per_frame / f64::from(ctu_count))
            .round()
            .clamp(1.0, f64::from((1u32 << 20) - 1)) as u32;
        Self {
            enabled: true,
            aq_enabled: true,
            aq_mode: false,
            min_qp: min_qp.min(51),
            max_qp: max_qp.min(51).max(min_qp.min(51)),
            qp_range: 4,
            ctu_ebit,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Ping-pong reference scratch layout for inter (P-frame) encoding

/// Colocated motion-vector buffer size (`align_up(w, 64) * align_up(h, 64) / 16`), matching
/// Lemnos `kernel/rs/regjob_vepu540.rs` and `regjob_vepu580.rs`.
#[must_use]
pub fn colmv_bytes(width: u32, height: u32) -> u32 {
    let aw = align_up(width, 64).unwrap_or(0);
    let ah = align_up(height, 64).unwrap_or(0);
    aw.saturating_mul(ah) / 16
}

/// Byte offsets of one ping-pong reference/reconstructed buffer slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefSlotOffsets {
    pub rfp_h: u32,
    pub rfp_b: u32,
    pub dsp: u32,
    pub cmv: u32,
}

/// Two-slot ping-pong reference/reconstructed scratch layout (`RFPW/RFPR`, `DSPW/DSPR`,
/// `CMVW/CMVR`) carved from one scratch buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PingPongScratch {
    pub slots: [RefSlotOffsets; 2],
    pub total_bytes: u32,
}

impl PingPongScratch {
    /// Computes aligned offsets for both reference slots for a `width x height` NV12 frame.
    #[must_use]
    pub fn compute(width: u32, height: u32) -> Option<Self> {
        let rfp_h_sz = vepu540::rfpw_header_bytes(width, height);
        let rfp_b_sz = vepu540::rfpw_body_bytes(width, height);
        let dsp_sz = vepu540::dspw_bytes(width, height);
        let cmv_sz = colmv_bytes(width, height);

        let mut at = 0u32;
        let mut alloc = |bytes: u32, align: u32| -> Option<u32> {
            at = align_up(at, align)?;
            let start = at;
            at = at.checked_add(bytes)?;
            Some(start)
        };
        let slot0 = RefSlotOffsets {
            rfp_h: alloc(rfp_h_sz, ALIGN_RFP)?,
            rfp_b: alloc(rfp_b_sz, ALIGN_RFP)?,
            dsp: alloc(dsp_sz, ALIGN_DSP)?,
            cmv: alloc(cmv_sz, ALIGN_CMV)?,
        };
        let slot1 = RefSlotOffsets {
            rfp_h: alloc(rfp_h_sz, ALIGN_RFP)?,
            rfp_b: alloc(rfp_b_sz, ALIGN_RFP)?,
            dsp: alloc(dsp_sz, ALIGN_DSP)?,
            cmv: alloc(cmv_sz, ALIGN_CMV)?,
        };
        Some(Self {
            slots: [slot0, slot1],
            total_bytes: at,
        })
    }
}

/// Total bytes needed in one scratch buffer for 2-slot ping-pong inter encoding (`gop > 1`).
#[must_use]
pub fn ping_pong_scratch_bytes(width: u32, height: u32) -> Option<u32> {
    PingPongScratch::compute(width, height).map(|p| p.total_bytes)
}

// ---------------------------------------------------------------------------------------------
// Facts

/// The encoder's facts about the block, as Lemnos states them.
#[derive(Clone, Copy, Debug)]
pub struct EncoderFacts {
    /// `SRC_CFMT` for NV12.
    pub source_nv12: i64,
    /// `ENC_STND` for H.264.
    pub standard_h264: i64,
    /// The register that holds the bitstream buffer's first byte.
    pub bitstream_base: AddressReg,
    /// The register that holds the end of the room the block may write to.
    pub bitstream_top: AddressReg,
    /// The register that holds the read pointer.
    pub bitstream_read: AddressReg,
    /// The register that holds where the block starts writing.
    pub bitstream_start: AddressReg,
    /// Whether the block writes the slice header itself, from the syntax registers.
    pub writes_slice_header: bool,
    /// `PIC_WD8_M1` for a width, and `PIC_HD8_M1` for a height.
    pub pic_d8_m1: fn(u32) -> i64,
    /// `PIC_WFILL` for a width, and `PIC_HFILL` for a height.
    pub fill: fn(u32) -> i64,
    /// The buffers the block writes for itself, carved from one scratch buffer in this order.
    pub scratch: &'static [Scratch],
    /// Static L1 fields the job sets, with their values.
    pub start: &'static [(Field, i64)],
    /// Optional picture-size-dependent L1 and L2 hardware defaults (`me_fields`, wide slice split,
    /// L2 weights/thresholds/lambdas) applied per frame.
    pub apply_defaults: Option<DefaultsFn>,
}

/// The VEPU540's facts, from Lemnos `b4c78b43` (`lemnos_driver_rkvenc::vepu541_h264::vepu540`).
pub fn vepu540_facts() -> Result<EncoderFacts, CodecError> {
    Ok(EncoderFacts {
        source_nv12: vepu540::SRC_CFMT_NV12,
        standard_h264: vepu540::ENC_STND_H264,
        bitstream_base: vepu540::BITSTREAM_BASE,
        bitstream_top: vepu540::BITSTREAM_TOP,
        bitstream_read: vepu540::BITSTREAM_READ,
        bitstream_start: vepu540::BITSTREAM_START,
        writes_slice_header: vepu540::WRITES_SLICE_HEADER,
        pic_d8_m1: vepu540::pic_d8_m1,
        fill: vepu540::pic_fill,
        scratch: vepu540::INTRA_SCRATCH,
        start: &[],
        apply_defaults: Some(vepu540::apply_intra_defaults),
    })
}

/// The VEPU541's facts (same register map as VEPU540).
pub fn vepu541_facts() -> Result<EncoderFacts, CodecError> {
    vepu540_facts()
}

/// VEPU580 (RK3588/RK3588S) H.264 scratch write targets (`ADR_RFPW_H`, `ADR_RFPW_B`, `ADR_DSPW`),
/// using `lemnos_driver_rkvenc::vepu580_h264::pic` register coordinates.
pub const VEPU580_INTRA_SCRATCH: &[Scratch] = &[
    Scratch {
        register: lemnos_driver_rkvenc::vepu580_h264::pic::reg0163::RFPW_H_ADDR,
        bytes: vepu540::rfpw_header_bytes,
    },
    Scratch {
        register: lemnos_driver_rkvenc::vepu580_h264::pic::reg0164::RFPW_B_ADDR,
        bytes: vepu540::rfpw_body_bytes,
    },
    Scratch {
        register: lemnos_driver_rkvenc::vepu580_h264::pic::reg0169::DSPW_ADDR,
        bytes: vepu540::dspw_bytes,
    },
];

/// The VEPU580's (RK3588/RK3588S) facts, using `lemnos_driver_rkvenc::vepu580_h264` register
/// coordinates (`Region::Class(1)`).
pub fn vepu580_facts() -> Result<EncoderFacts, CodecError> {
    use lemnos_driver_rkvenc::vepu580_h264::pic;
    Ok(EncoderFacts {
        source_nv12: vepu540::SRC_CFMT_NV12,
        standard_h264: vepu540::ENC_STND_H264,
        bitstream_base: pic::reg0173::BSBB_ADDR,
        bitstream_top: pic::reg0172::BSBT_ADDR,
        bitstream_read: pic::reg0174::BSBR_ADDR,
        bitstream_start: pic::reg0175::ADR_BSBS,
        writes_slice_header: true,
        pic_d8_m1: vepu540::pic_d8_m1,
        fill: vepu540::pic_fill,
        scratch: VEPU580_INTRA_SCRATCH,
        start: &[],
        apply_defaults: None,
    })
}

/// Total scratch buffer size (in bytes) required by `facts.scratch` for a `width` x `height`
/// NV12 picture, including each target's register alignment.
#[must_use]
pub fn scratch_bytes(facts: &EncoderFacts, width: u32, height: u32) -> Option<u32> {
    let is_vepu580 = facts.bitstream_base.region == Region::Class(1);
    let mut at = 0u32;
    for target in facts.scratch {
        let align = if is_vepu580 {
            // Enforce kernel slot alignments from `regjob_vepu580.rs` (`4096` RFP, `1024` DSP).
            if target.register.word == 163 || target.register.word == 164 {
                ALIGN_RFP
            } else {
                ALIGN_DSP
            }
        } else {
            target.register.align
        };
        at = align_up(at, align)?;
        at = at.checked_add((target.bytes)(width, height))?;
    }
    Some(at)
}

pub(crate) fn align_up(value: u32, align: u32) -> Option<u32> {
    value.checked_next_multiple_of(align.max(1))
}

pub(crate) fn rejected(what: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(format!("{NAME}: {what}"))
}

fn set_error(what: &str, error: SetError) -> CodecError {
    rejected(format!("{what}: {error:?}"))
}

// ---------------------------------------------------------------------------------------------
// VEPU540 / VEPU541 encoder

/// Rockchip VEPU540/VEPU541 H.264 encoder on one `rk-mpp:rkvenc` session.
pub struct Vepu540 {
    descriptor: CodecDescriptor,
    link: Link,
    facts: EncoderFacts,
    qp: u8,
    gop: u32,
    /// The job stream buffer the block's own writes go to, and its length.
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
}

impl std::fmt::Debug for Vepu540 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vepu540")
            .field("qp", &self.qp)
            .field("gop", &self.gop)
            .field("scratch", &self.scratch)
            .field("frame_index", &self.frame_index)
            .field("ref_slot", &self.ref_slot)
            .field("last_qp", &self.last_qp)
            .finish_non_exhaustive()
    }
}

impl Vepu540 {
    /// Creates a VEPU540/VEPU541 encoder at fixed `qp`. Defaults to intra-only (`gop = 1`).
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
        facts: EncoderFacts,
        scratch: (u32, u32),
        qp: u8,
    ) -> Result<Self, CodecError> {
        if qp > 51 {
            return Err(rejected(format!("QP {qp} is above 51")));
        }
        if !facts.writes_slice_header {
            return Err(rejected(
                "the block does not write the slice header, and this encoder writes none",
            ));
        }
        Ok(Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            facts,
            qp,
            gop: 1,
            scratch,
            sets: ParameterSets::new(),
            regs: RegisterSet::new(),
            work: vec![0; WORK_BYTES],
            item: Vec::with_capacity(4 * (1 + lemnos_driver_rkvenc::vepu541_h264::L2_WORDS)),
            read_back: vec![0; READ_BACK_BYTES],
            idr_pic_id: 0,
            frame_index: 0,
            frame_num: 0,
            ref_slot: 0,
            rate_control: None,
            hw_rc: None,
            last_qp: qp,
            last_frame_is_idr: true,
        })
    }

    /// Sets the GOP length (`0` or `1` = intra-only IDRs; `> 1` = IDR + P-frames with 2-slot
    /// ping-pong reference buffers `RFPW/RFPR`, `DSPW/DSPR`, `CMVW/CMVR`).
    #[must_use]
    pub fn with_gop(mut self, gop: u32) -> Self {
        self.gop = gop.max(1);
        self
    }

    /// Updates the GOP length at runtime.
    pub fn set_gop(&mut self, gop: u32) {
        self.gop = gop.max(1);
    }

    /// Enables Phase 1 host rate control fed from `BS_LGTH`.
    #[must_use]
    pub fn with_rate_control(mut self, target: RateTarget) -> Self {
        self.rate_control = Some(RateControl::new(target));
        self
    }

    /// Updates Phase 1 host rate control at runtime.
    pub fn set_rate_control(&mut self, target: Option<RateTarget>) {
        self.rate_control = target.map(RateControl::new);
    }

    /// Enables Phase 2 hardware CTU rate-control registers (`reg050..reg052`).
    #[must_use]
    pub fn with_hw_rc(mut self, cfg: HwRcConfig) -> Self {
        self.hw_rc = Some(cfg);
        self
    }

    /// Updates Phase 2 hardware CTU rate-control config at runtime.
    pub fn set_hw_rc(&mut self, cfg: Option<HwRcConfig>) {
        self.hw_rc = cfg;
    }

    /// Whether the block session is open.
    pub fn is_open(&self) -> bool {
        self.link.is_open()
    }

    /// The register values of the last job (for tests and board run records).
    pub fn registers(&self) -> &RegisterSet {
        &self.regs
    }

    /// QP used on the most recent frame.
    pub fn last_qp(&self) -> u8 {
        self.last_qp
    }

    /// Whether the most recent frame was an IDR.
    pub fn last_frame_is_idr(&self) -> bool {
        self.last_frame_is_idr
    }

    /// Active ping-pong reference slot (`0` or `1`).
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

    fn set(&mut self, field: Field, value: i64, what: &str) -> Result<(), CodecError> {
        self.regs.set(field, value).map_err(|e| set_error(what, e))
    }

    fn address(
        &mut self,
        reg: AddressReg,
        buffer: u32,
        offset: u32,
        what: &str,
    ) -> Result<(), CodecError> {
        self.regs
            .set_stream_address(reg, buffer, offset)
            .map_err(|e| set_error(what, e))
    }

    fn fill(
        &mut self,
        (width, height): (u32, u32),
        source: (u32, PlaneLayout, PlaneLayout),
        bitstream: (u32, u32, u32, u32),
        is_idr: bool,
        qp: u8,
    ) -> Result<(), CodecError> {
        let facts = self.facts;
        let inter = self.gop > 1;
        self.regs.clear();

        // Picture & QP.
        self.set(set::reg013::ENC_STND, facts.standard_h264, "ENC_STND")?;
        self.set(
            set::reg012::PIC_WD8_M1,
            (facts.pic_d8_m1)(width),
            "PIC_WD8_M1",
        )?;
        self.set(
            set::reg012::PIC_HD8_M1,
            (facts.pic_d8_m1)(height),
            "PIC_HD8_M1",
        )?;
        self.set(set::reg012::PIC_WFILL, (facts.fill)(width), "PIC_WFILL")?;
        self.set(set::reg012::PIC_HFILL, (facts.fill)(height), "PIC_HFILL")?;
        self.set(set::reg013::PIC_QP, i64::from(qp), "PIC_QP")?;

        // Source NV12.
        let (input, luma, chroma) = source;
        self.set(set::reg017::SRC_CFMT, facts.source_nv12, "SRC_CFMT")?;
        self.set(set::reg069::SRC_STRD0, luma.stride as i64, "SRC_STRD0")?;
        self.set(set::reg069::SRC_STRD1, chroma.stride as i64, "SRC_STRD1")?;
        let offset = |p: PlaneLayout| u32::try_from(p.offset).map_err(|_| rejected("plane offset"));
        let chroma_off = offset(chroma)?;
        self.address(set::reg070::ADR_SRC0, input, offset(luma)?, "ADR_SRC0")?;
        self.address(set::reg071::ADR_SRC1, input, chroma_off, "ADR_SRC1")?;
        self.address(set::reg072::ADR_SRC2, input, chroma_off, "ADR_SRC2")?;

        // Slice syntax elements.
        self.set(
            set::reg104::MAX_FNUM,
            i64::from(SHAPE.log2_max_frame_num - 4),
            "MAX_FNUM",
        )?;
        self.set(set::reg105::ETPY_MODE, i64::from(SHAPE.cabac), "ETPY_MODE")?;
        self.set(
            set::reg105::CSIP_FLAG,
            i64::from(SHAPE.constrained_intra_pred),
            "CSIP_FLAG",
        )?;
        self.set(
            set::reg105::NUM_REF0_IDX,
            i64::from(SHAPE.num_ref_idx_l0_default - 1),
            "NUM_REF0_IDX",
        )?;
        self.set(
            set::reg105::PIC_INIT_QP,
            i64::from(SHAPE.pic_init_qp),
            "PIC_INIT_QP",
        )?;
        self.set(
            set::reg105::DBF_CP_FLG,
            i64::from(SHAPE.deblocking_filter_control_present),
            "DBF_CP_FLG",
        )?;
        self.set(set::reg106::PPS_ID, i64::from(SHAPE.ids), "PPS_ID")?;
        self.set(set::reg108::DIS_DBLK_IDC, 0, "DIS_DBLK_IDC")?;

        if is_idr {
            self.set(set::reg103::NAL_REF_IDC, 3, "NAL_REF_IDC")?;
            self.set(set::reg103::NAL_UNIT_TYPE, 5, "NAL_UNIT_TYPE")?;
            self.set(set::reg106::SLI_TYPE, 2, "SLI_TYPE")?;
            self.set(set::reg106::FRM_NUM, 0, "FRM_NUM")?;
            self.set(set::reg107::IDR_PIC_ID, i64::from(self.idr_pic_id), "IDR_PIC_ID")?;
            self.set(set::reg107::POC_LSB, 0, "POC_LSB")?;
            self.set(set::reg089::DLT_FRM_NUM, 0, "DLT_FRM_NUM")?;
        } else {
            let poc_lsb = (self.frame_num * 2) & 0xffff;
            self.set(set::reg103::NAL_REF_IDC, 2, "NAL_REF_IDC")?;
            self.set(set::reg103::NAL_UNIT_TYPE, 1, "NAL_UNIT_TYPE")?;
            self.set(set::reg106::SLI_TYPE, 0, "SLI_TYPE")?;
            self.set(set::reg106::FRM_NUM, i64::from(self.frame_num), "FRM_NUM")?;
            self.set(set::reg107::IDR_PIC_ID, 0, "IDR_PIC_ID")?;
            self.set(set::reg107::POC_LSB, i64::from(poc_lsb), "POC_LSB")?;
            self.set(set::reg089::DLT_FRM_NUM, 1, "DLT_FRM_NUM")?;
        }

        // Bitstream buffer.
        let (output, base, top, start) = bitstream;
        self.address(facts.bitstream_base, output, base, "the bitstream base")?;
        self.address(facts.bitstream_top, output, top, "the bitstream top")?;
        self.address(facts.bitstream_read, output, base, "the bitstream read pointer")?;
        self.address(facts.bitstream_start, output, start, "the bitstream start")?;

        // Scratch & ping-pong reference buffers.
        let (scratch, room) = self.scratch;
        if inter {
            let pp = PingPongScratch::compute(width, height)
                .ok_or_else(|| rejected("ping-pong scratch size overflow"))?;
            if pp.total_bytes > room {
                return Err(rejected(format!(
                    "the scratch buffer holds {room} bytes, ping-pong inter needs {}",
                    pp.total_bytes
                )));
            }
            let wr = pp.slots[usize::from(self.ref_slot)];
            self.address(set::reg074::RFPW_H_ADDR, scratch, wr.rfp_h, "RFPW_H")?;
            self.address(set::reg075::RFPW_B_ADDR, scratch, wr.rfp_b, "RFPW_B")?;
            self.address(set::reg080::DSPW_ADDR, scratch, wr.dsp, "DSPW")?;
            self.address(set::reg078::CMVW_ADDR, scratch, wr.cmv, "CMVW")?;
            if !is_idr {
                let rd = pp.slots[usize::from(self.ref_slot ^ 1)];
                self.address(set::reg076::RFPR_H_ADDR, scratch, rd.rfp_h, "RFPR_H")?;
                self.address(set::reg077::RFPR_B_ADDR, scratch, rd.rfp_b, "RFPR_B")?;
                self.address(set::reg081::DSPR_ADDR, scratch, rd.dsp, "DSPR")?;
                self.address(set::reg079::CMVR_ADDR, scratch, rd.cmv, "CMVR")?;
            }
        } else {
            let mut at = 0u32;
            for target in facts.scratch {
                at = align_up(at, target.register.align)
                    .ok_or_else(|| rejected("scratch offset"))?;
                let bytes = (target.bytes)(width, height);
                let end = at
                    .checked_add(bytes)
                    .filter(|&end| end <= room)
                    .ok_or_else(|| {
                        rejected(format!(
                            "the scratch buffer holds {room} bytes, the block's writes need more"
                        ))
                    })?;
                self.address(target.register, scratch, at, "a scratch write")?;
                at = end;
            }
        }

        for &(field, value) in facts.start {
            self.set(field, value, "a start field")?;
        }
        if let Some(apply) = facts.apply_defaults {
            apply(&mut self.regs, width, height)
                .map_err(|e| set_error("intra hardware defaults", e))?;
        }
        if inter {
            self.set(set::reg090::COLMV_STOR, 1, "COLMV_STOR")?;
            self.set(set::reg090::COLMV_LOAD, i64::from(!is_idr), "COLMV_LOAD")?;
        }
        // Phase 2 hardware CTU rate control (`reg050..reg052`).
        if let Some(cfg) = self.hw_rc {
            let ctu_num = i64::from(width.div_ceil(16) * height.div_ceil(16));
            self.set(set::reg050::RC_EN, i64::from(cfg.enabled), "RC_EN")?;
            self.set(set::reg050::AQ_EN, i64::from(cfg.aq_enabled), "AQ_EN")?;
            self.set(set::reg050::AQ_MODE, i64::from(cfg.aq_mode), "AQ_MODE")?;
            self.set(set::reg050::RC_CTU_NUM, ctu_num, "RC_CTU_NUM")?;
            self.set(
                set::reg051::RC_QP_RANGE,
                i64::from(cfg.qp_range.min(7)),
                "RC_QP_RANGE",
            )?;
            self.set(set::reg051::RC_MAX_QP, i64::from(cfg.max_qp.min(51)), "RC_MAX_QP")?;
            self.set(set::reg051::RC_MIN_QP, i64::from(cfg.min_qp.min(51)), "RC_MIN_QP")?;
            self.set(
                set::reg052::CTU_EBIT,
                i64::from(cfg.ctu_ebit & 0x000f_ffff),
                "CTU_EBIT",
            )?;
        }
        Ok(())
    }

    fn build_work(&mut self) -> Result<usize, CodecError> {
        let job = self.regs.codec_job().map_err(|e| set_error("the job", e))?;
        let full = || rejected("the job's work does not fit its buffer");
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
        self.item.clear();
        self.item.extend_from_slice(&0u32.to_le_bytes());
        for w in job.write {
            self.item.extend_from_slice(&w.to_le_bytes());
        }
        builder.item(TAG_WRITE, &self.item).ok_or_else(full)?;
        if let Some(run) = job.l2 {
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

    fn bitstream_len(&self, count: u32) -> Result<u32, CodecError> {
        let field = ret::st_bsl::BS_LGTH;
        let word = usize::from(field.word)
            .checked_sub(usize::from(READ_BACK.first))
            .ok_or_else(|| rejected("BS_LGTH is before the read-back window"))?;
        let bytes = self
            .read_back
            .get(4 * word..4 * word + 4)
            .filter(|_| 4 * word + 4 <= count as usize)
            .ok_or_else(|| {
                CodecError::Failed(format!(
                    "{NAME}: the read-back ({count} bytes) has no BS_LGTH"
                ))
            })?;
        let value = u32::from_le_bytes(bytes.try_into().expect("four bytes"));
        let mask = if field.width >= 32 {
            u32::MAX
        } else {
            (1u32 << field.width) - 1
        };
        Ok((value >> field.lsb) & mask)
    }
}

impl<M> Codec<M> for Vepu540 {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for Vepu540 {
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
        let base = u32::try_from(room.offset).map_err(|_| rejected("output offset"))?;
        let base_align = self.facts.bitstream_base.align.max(1);
        if !base.is_multiple_of(base_align) {
            return Err(rejected(format!(
                "the output plane starts at {base}, not on {base_align} bytes"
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
        let top_align = self.facts.bitstream_top.align.max(1);
        let top = base + room_len / top_align * top_align;
        let start = base + header as u32;
        if start >= top {
            return Err(rejected("the output has no room after the parameter sets"));
        }

        self.fill(
            (width, height),
            (input_buffer, luma, chroma),
            (output_buffer, base, top, start),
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
        let slice = self.bitstream_len(count)?;
        let total = header + slice as usize;
        if total > room.len {
            return Err(CodecError::Failed(format!(
                "{NAME}: the block wrote {slice} bytes past {header} into {} of room",
                room.len
            )));
        }
        if let Some(rc) = &mut self.rate_control {
            rc.coded(is_idr, qp, total.saturating_mul(8));
        }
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

// ---------------------------------------------------------------------------------------------
// Unified enum wrapper keeping existing `RkvencH264` API intact

/// H.264 encoder on a Rockchip rkvenc block, dispatched cleanly into [`Vepu540`] or [`Vepu580`].
#[derive(Debug)]
pub enum RkvencH264 {
    Vepu540(Vepu540),
    Vepu580(Vepu580),
}

impl RkvencH264 {
    /// Creates either [`Self::Vepu540`] or [`Self::Vepu580`] based on `facts.bitstream_base.region`.
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
        facts: EncoderFacts,
        scratch: (u32, u32),
        qp: u8,
    ) -> Result<Self, CodecError> {
        if facts.bitstream_base.region == Region::Class(1) {
            if !facts.writes_slice_header {
                return Err(rejected(
                    "the block does not write the slice header, and this encoder writes none",
                ));
            }
            Ok(Self::Vepu580(Vepu580::new(open, scratch, qp)?))
        } else {
            Ok(Self::Vepu540(Vepu540::new(open, facts, scratch, qp)?))
        }
    }

    /// Sets the GOP length (`0` or `1` = intra-only; `> 1` = IDR + P-frames).
    #[must_use]
    pub fn with_gop(self, gop: u32) -> Self {
        match self {
            Self::Vepu540(e) => Self::Vepu540(e.with_gop(gop)),
            Self::Vepu580(e) => Self::Vepu580(e.with_gop(gop)),
        }
    }

    /// Enables Phase 1 host rate control fed from `BS_LGTH`.
    #[must_use]
    pub fn with_rate_control(self, target: RateTarget) -> Self {
        match self {
            Self::Vepu540(e) => Self::Vepu540(e.with_rate_control(target)),
            Self::Vepu580(e) => Self::Vepu580(e.with_rate_control(target)),
        }
    }

    /// Enables Phase 2 hardware CTU rate-control registers.
    #[must_use]
    pub fn with_hw_rc(self, cfg: HwRcConfig) -> Self {
        match self {
            Self::Vepu540(e) => Self::Vepu540(e.with_hw_rc(cfg)),
            Self::Vepu580(e) => Self::Vepu580(e.with_hw_rc(cfg)),
        }
    }

    /// Whether the block session is open.
    pub fn is_open(&self) -> bool {
        match self {
            Self::Vepu540(e) => e.is_open(),
            Self::Vepu580(e) => e.is_open(),
        }
    }

    /// Returns the VEPU540/VEPU541 register set (backward-compatible helper).
    ///
    /// # Panics
    ///
    /// Panics if called on [`Self::Vepu580`]; prefer [`Self::vepu540_registers`] or
    /// [`Self::vepu580_registers`] when handling both variants.
    pub fn registers(&self) -> &RegisterSet {
        match self {
            Self::Vepu540(e) => e.registers(),
            Self::Vepu580(_) => panic!("registers() called on Vepu580; use vepu580_registers()"),
        }
    }

    /// VEPU540 register set when this instance is [`Self::Vepu540`].
    pub fn vepu540_registers(&self) -> Option<&RegisterSet> {
        match self {
            Self::Vepu540(e) => Some(e.registers()),
            Self::Vepu580(_) => None,
        }
    }

    /// VEPU580 register set when this instance is [`Self::Vepu580`].
    pub fn vepu580_registers(&self) -> Option<&lemnos_driver_rkvenc::vepu580_h264::RegisterSet> {
        match self {
            Self::Vepu540(_) => None,
            Self::Vepu580(e) => Some(e.registers()),
        }
    }

    /// Borrows the inner [`Vepu540`] if present.
    pub fn as_vepu540(&self) -> Option<&Vepu540> {
        match self {
            Self::Vepu540(e) => Some(e),
            Self::Vepu580(_) => None,
        }
    }

    /// Borrows the inner [`Vepu580`] if present.
    pub fn as_vepu580(&self) -> Option<&Vepu580> {
        match self {
            Self::Vepu540(_) => None,
            Self::Vepu580(e) => Some(e),
        }
    }

    /// QP used on the most recent frame.
    pub fn last_qp(&self) -> u8 {
        match self {
            Self::Vepu540(e) => e.last_qp(),
            Self::Vepu580(e) => e.last_qp(),
        }
    }

    /// Whether the most recent frame was an IDR.
    pub fn last_frame_is_idr(&self) -> bool {
        match self {
            Self::Vepu540(e) => e.last_frame_is_idr(),
            Self::Vepu580(e) => e.last_frame_is_idr(),
        }
    }
}

impl<M> Codec<M> for RkvencH264 {
    fn descriptor(&self) -> &CodecDescriptor {
        match self {
            Self::Vepu540(e) => Codec::<M>::descriptor(e),
            Self::Vepu580(e) => Codec::<M>::descriptor(e),
        }
    }
}

impl<M> Encoder<M> for RkvencH264 {
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        match self {
            Self::Vepu540(e) => e.encode(input, output),
            Self::Vepu580(e) => e.encode(input, output),
        }
    }
}

/// The encoder's descriptor: NV12 pictures in, H.264 out, on the native backend.
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Encoder,
        input: FourCc::NV12,
        output: FourCc::H264,
        backend: Backend::Native,
        name: NAME,
    }
}

/// The encoder as a registry candidate, built with [`vepu540_facts`].
pub fn candidate<M: 'static>(
    open: impl Fn() -> Result<Box<dyn Session>, CodecError> + Send + Sync + Clone + 'static,
    scratch: (u32, u32),
    qp: u8,
) -> Candidate<M> {
    Candidate::new(descriptor(), move || {
        let facts = vepu540_facts()?;
        Ok(Implementation::Encoder(Box::new(RkvencH264::new(
            open.clone(),
            facts,
            scratch,
            qp,
        )?)))
    })
}

/// The VEPU580 encoder as a registry candidate.
pub fn candidate_vepu580<M: 'static>(
    open: impl Fn() -> Result<Box<dyn Session>, CodecError> + Send + Sync + Clone + 'static,
    scratch: (u32, u32),
    qp: u8,
) -> Candidate<M> {
    Candidate::new(descriptor(), move || {
        Ok(Implementation::Encoder(Box::new(RkvencH264::Vepu580(
            Vepu580::new(open.clone(), scratch, qp)?,
        ))))
    })
}
