//! Register-job builder and H.264 encoder for the Allwinner A733 second video engine (`cedar-ve2`
//! H.264 encoder, `LEMNOS_REGJOB_PROFILE_A733_VE`) through Lemnos's `codec.block/1` contract
//! (`a733-video` with `route = "module"`).
//!
//! Register offsets, plain-write bitmasks, buffer slot order, 256-byte alignment, and buffer reach
//! formulas are taken verbatim from Lemnos `kernel/rs/regjob_ve.rs` and `drivers/a733-video/src/module.rs`.
//!
//! # Hardware / ABI status
//!
//! Every register allowed by `LEMNOS_REGJOB_PROFILE_A733_VE` is modelled below, and the work item
//! encoding (`TAG_WRITES = 2`, `TAG_START = 3`, `TAG_READ_OFFSETS = 4`) matches Lemnos
//! `a733-video/src/module.rs` (`6827a3b`), reading back **both** `VE_AVC_STATUS` (`0xb1c`) and
//! `VE_AVC_VLE_LENGTH` (`0xb90`) in a single job.
//!
//! What remains untested on board (see [`MISSING`]):
//! - The `VE_AVC_PARAM` / `VE_AVC_MOTION_EST` sub-field encodings and `PUT_BITS` slice-header bit
//!   packing remain untested on board (tracked in Lemnos `testing/board-runs/H8a.md`).
//!
//! No `unsafe` code.

use lemnos_contract_codec_block::BufferRef;
use lemnos_contract_codec_block::work::Builder;
use styx_codec_api::{
    Backend, Codec, CodecDescriptor, CodecError, CodecKind, Encoder,
};
use styx_format::{FourCc, MediaFormat};
use styx_frame::{FrameEntry, FrameLease, Layouts, PlaneLayout};
use styx_h264::{ParameterSets, RateTarget, StyxH264, StyxH264Input};

use crate::decoder::Session;
use crate::link::Link;
use crate::rkvenc::RateControl;

/// Name under which the A733 VE2 encoder registers in `styx-codec-api`.
pub const NAME: &str = "h264-a733-ve2";

/// Block name reported by `a733-video` under `codec.block/1`.
pub const BLOCK: &str = "cedar-ve2";

/// `codec.block/1` work item tag for reading back consecutive registers `(first_reg: u32, count: u32)`.
pub const TAG_READ: u32 = 1;
/// `codec.block/1` work item tag for writing register pairs `(offset: u32, value: u32)...`.
pub const TAG_WRITES: u32 = 2;
/// `codec.block/1` work item tag for starting a job `(trigger_value: u32, timeout_ms: u32)`.
pub const TAG_START: u32 = 3;
/// `codec.block/1` work item tag for reading back arbitrary non-contiguous register offsets
/// (`u32` LE each), mutually exclusive with [`TAG_READ`].
pub const TAG_READ_OFFSETS: u32 = 4;

/// Maximum job timeout permitted by Lemnos `a733-video/src/module.rs`, in milliseconds.
pub const MAX_TIMEOUT_MS: u32 = 1000;

/// Register window size (4 KiB).
pub const VE_WINDOW: u32 = 0x1000;

/// Required alignment for every buffer address passed to `LEMNOS_REGJOB_PROFILE_A733_VE`.
pub const VE_ALIGN: u32 = 256;

// Register offsets (verbatim from Lemnos `kernel/rs/regjob_ve.rs`).
pub const VE_ENC_TOP_MODE: u32 = 0x800;
pub const VE_ENC_TOP_RESET: u32 = 0x804;

pub const VE_ISP_INPUT_SIZE: u32 = 0xa00;
pub const VE_ISP_INPUT_STRIDE: u32 = 0xa04;
pub const VE_ISP_CTRL: u32 = 0xa08;
pub const VE_ISP_INPUT_LUMA: u32 = 0xa78;
pub const VE_ISP_INPUT_CHROMA: u32 = 0xa7c;

pub const VE_AVC_PARAM: u32 = 0xb04;
pub const VE_AVC_QP: u32 = 0xb08;
pub const VE_AVC_MOTION_EST: u32 = 0xb10;
pub const VE_AVC_CTRL: u32 = 0xb14;
pub const VE_AVC_TRIGGER: u32 = 0xb18;
pub const VE_AVC_STATUS: u32 = 0xb1c;
pub const VE_AVC_BASIC_BITS: u32 = 0xb20;
pub const VE_AVC_UNK_BUF: u32 = 0xb60;
pub const VE_AVC_VLE_ADDR: u32 = 0xb80;
pub const VE_AVC_VLE_END: u32 = 0xb84;
pub const VE_AVC_VLE_OFFSET: u32 = 0xb88;
pub const VE_AVC_VLE_MAX: u32 = 0xb8c;
/// Encoded bitstream length in bits (read-only; readable via [`TAG_READ_OFFSETS`] since Lemnos `6827a3b`).
pub const VE_AVC_VLE_LENGTH: u32 = 0xb90;
pub const VE_AVC_REF_LUMA: u32 = 0xba0;
pub const VE_AVC_REF_CHROMA: u32 = 0xba4;
pub const VE_AVC_REC_LUMA: u32 = 0xbb0;
pub const VE_AVC_REC_CHROMA: u32 = 0xbb4;
pub const VE_AVC_REF_SLUMA: u32 = 0xbb8;
pub const VE_AVC_REC_SLUMA: u32 = 0xbbc;
pub const VE_AVC_MB_INFO: u32 = 0xbc0;

// Allowed bitfields / masks (verbatim from Lemnos `kernel/rs/regjob_ve.rs`).
pub const VE_MODE_ENC: u32 = 1 << 7;
pub const VE_MODE_ISP: u32 = 1 << 6;
pub const VE_MODE_MASK: u32 = VE_MODE_ENC | VE_MODE_ISP;
pub const VE_TRIGGER_ENCODE: u32 = 0x8;
pub const VE_TRIGGER_PUT_BITS_MASK: u32 = 0x1f01;
pub const VE_FMT_SHIFT: u32 = 29;
pub const VE_FMT_NV12: u32 = 0;
pub const VE_FMT_NV16: u32 = 1;
pub const VE_MB_MASK: u32 = 0x3ff;

pub const MASK_AVC_PARAM: u32 = 0x8000_0110;
pub const MASK_AVC_QP: u32 = 0x00ff_3f3f;
pub const MASK_AVC_MOTION_EST: u32 = 0x0000_0104;

/// `VE_AVC_PARAM` bit 31: disable emulation-prevention byte insertion (used while emitting the
/// Annex-B start code `00 00 00 01` via `PUT_BITS`).
pub const VE_AVC_PARAM_NO_EPB: u32 = 1 << 31;
/// `VE_AVC_PARAM` bit 4: encode a P-slice instead of an intra (I/IDR) slice.
pub const VE_AVC_PARAM_P_SLICE: u32 = 1 << 4;
/// Default `VE_AVC_MOTION_EST` value matching Cedrus `h264enc.c` and Lemnos `regjob_ve.rs`.
pub const VE_MOTION_EST_DEFAULT: u32 = 0x0000_0104;
/// H.264 IDR NAL header byte: `forbidden_zero_bit=0`, `nal_ref_idc=3`, `nal_unit_type=5`.
pub const IDR_NAL_HEADER: u8 = (3 << 5) | 5;
/// H.264 non-IDR reference P-slice NAL header byte: `nal_ref_idc=2`, `nal_unit_type=1`.
pub const P_NAL_HEADER: u8 = (2 << 5) | 1;

// Compile-time guard: `idr_slice_header_put_bits` assumes Styx's fixed parameter-set shape.
const _: () = {
    assert!(styx_h264::SHAPE.profile_idc == 66);
    assert!(styx_h264::SHAPE.log2_max_frame_num == 4);
    assert!(styx_h264::SHAPE.pic_order_cnt_type == 2);
    assert!(!styx_h264::SHAPE.cabac);
    assert!(styx_h264::SHAPE.pic_init_qp == 26);
    assert!(styx_h264::SHAPE.deblocking_filter_control_present);
    assert!(styx_h264::SHAPE.ids == 0);
};

/// One `VE_AVC_BASIC_BITS` (`0xb20`) + `VE_AVC_TRIGGER` (`0xb18`, `PUT_BITS`) command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PutBits {
    pub value: u32,
    pub nbits: u32,
}

impl PutBits {
    /// Encodes the `VE_AVC_TRIGGER` (`0xb18`) register word: `(nbits << 8) | 0x1`.
    #[must_use]
    pub const fn trigger_word(self) -> u32 {
        ((self.nbits & 0x1f) << 8) | 0x1
    }
}

const fn put_ue(v: u32) -> PutBits {
    let x = v + 1;
    let len = 32 - x.leading_zeros();
    PutBits {
        value: x,
        nbits: 2 * len - 1,
    }
}

const fn put_se(v: i32) -> PutBits {
    let k = if v > 0 {
        2 * v.unsigned_abs() - 1
    } else {
        2 * v.unsigned_abs()
    };
    put_ue(k)
}

/// Builds the exact `PUT_BITS` sequence for a Constrained Baseline IDR `slice_header()` matching
/// [`styx_h264::SHAPE`] (`profile_idc=66`, `log2_max_frame_num=4`, `pic_order_cnt_type=2`,
/// `cabac=false`, `pic_init_qp=26`, `deblocking_filter_control_present=true`, `ids=0`).
///
/// Every entry satisfies `1 <= nbits <= 31`, matching `VE_TRIGGER_PUT_BITS_MASK` (`0x1f01`).
pub fn idr_slice_header_put_bits(qp: u8, idr_pic_id: u32) -> Result<[PutBits; 9], CodecError> {
    if qp > 51 {
        return Err(rejected(format!("QP {qp} exceeds 51")));
    }
    if idr_pic_id > 0xfffe {
        return Err(rejected(format!(
            "idr_pic_id {idr_pic_id} exceeds 31-bit PUT_BITS ue(v) range"
        )));
    }
    let shape = styx_h264::SHAPE;
    let fields = [
        put_ue(0),                                                    // first_mb_in_slice = 0
        put_ue(7),                                                    // slice_type = I (all I)
        put_ue(shape.ids),                                            // pic_parameter_set_id = 0
        PutBits {
            value: 0,
            nbits: shape.log2_max_frame_num,
        },                                                            // frame_num = 0 (u(4))
        put_ue(idr_pic_id),                                           // idr_pic_id
        PutBits { value: 0, nbits: 1 },                               // no_output_of_prior_pics_flag
        PutBits { value: 0, nbits: 1 },                               // long_term_reference_flag
        put_se(i32::from(qp) - i32::from(shape.pic_init_qp)),         // slice_qp_delta
        put_ue(1),                                                    // disable_deblocking_filter_idc = 1 (off)
    ];
    for f in fields {
        if f.nbits == 0 || f.nbits > 31 {
            return Err(rejected(format!(
                "PUT_BITS field width {} out of range 1..=31",
                f.nbits
            )));
        }
    }
    Ok(fields)
}

/// Builds the exact `PUT_BITS` sequence for a Constrained Baseline reference P-slice
/// `slice_header()` matching [`styx_h264::SHAPE`] (`profile_idc=66`, `log2_max_frame_num=4`,
/// `pic_order_cnt_type=2`, `cabac=false`, `pic_init_qp=26`, `deblocking_filter_control_present=true`,
/// `ids=0`).
///
/// Every entry satisfies `1 <= nbits <= 31`, matching `VE_TRIGGER_PUT_BITS_MASK` (`0x1f01`).
pub fn p_slice_header_put_bits(qp: u8, frame_num: u32) -> Result<[PutBits; 9], CodecError> {
    if qp > 51 {
        return Err(rejected(format!("QP {qp} exceeds 51")));
    }
    let shape = styx_h264::SHAPE;
    let max_frame_num = 1u32 << shape.log2_max_frame_num;
    let fields = [
        put_ue(0),                                                    // first_mb_in_slice = 0
        put_ue(5),                                                    // slice_type = P (all P)
        put_ue(shape.ids),                                            // pic_parameter_set_id = 0
        PutBits {
            value: frame_num & (max_frame_num - 1),
            nbits: shape.log2_max_frame_num,
        },                                                            // frame_num (u(4))
        PutBits { value: 0, nbits: 1 },                               // num_ref_idx_active_override_flag
        PutBits { value: 0, nbits: 1 },                               // ref_pic_list_modification_flag_l0
        PutBits { value: 0, nbits: 1 },                               // adaptive_ref_pic_marking_mode_flag
        put_se(i32::from(qp) - i32::from(shape.pic_init_qp)),         // slice_qp_delta
        put_ue(1),                                                    // disable_deblocking_filter_idc = 1 (off)
    ];
    for f in fields {
        if f.nbits == 0 || f.nbits > 31 {
            return Err(rejected(format!(
                "PUT_BITS field width {} out of range 1..=31",
                f.nbits
            )));
        }
    }
    Ok(fields)
}

/// Exact number of register writes emitted by [`build_h264_work`]:
/// 7 config writes + start code (1 param + 4 PUT_BITS) + NAL header (1 param + 2 PUT_BITS)
/// + IDR slice header (9 * 2 PUT_BITS).
pub const H264_WORK_WRITE_COUNT: usize = 7 + 5 + 3 + 18;

/// Exact ordered address-register slots required by `LEMNOS_REGJOB_PROFILE_A733_VE`.
pub const VE_SLOTS: [u32; 11] = [
    VE_ISP_INPUT_LUMA,
    VE_ISP_INPUT_CHROMA,
    VE_AVC_VLE_ADDR,
    VE_AVC_REF_LUMA,
    VE_AVC_REF_CHROMA,
    VE_AVC_REF_SLUMA,
    VE_AVC_REC_LUMA,
    VE_AVC_REC_CHROMA,
    VE_AVC_REC_SLUMA,
    VE_AVC_MB_INFO,
    VE_AVC_UNK_BUF,
];

/// Remaining hardware verification items tracked in Lemnos `testing/board-runs/H8a.md`.
///
/// `VE_AVC_VLE_LENGTH` (`0xb90`) read-back is now supported via [`TAG_READ_OFFSETS`] (`4`) in
/// Lemnos `6827a3b`.
pub const MISSING: [&str; 1] = [
    "VE_AVC_PARAM / VE_AVC_MOTION_EST sub-fields and PUT_BITS slice-header packing are untested on board (Lemnos H8a.md)",
];

/// Input chroma packing supported by `LEMNOS_REGJOB_PROFILE_A733_VE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VeInputFormat {
    Nv12,
    Nv16,
}

impl VeInputFormat {
    #[must_use]
    pub const fn ctrl_word(self) -> u32 {
        match self {
            Self::Nv12 => VE_FMT_NV12 << VE_FMT_SHIFT,
            Self::Nv16 => VE_FMT_NV16 << VE_FMT_SHIFT,
        }
    }
}

/// One buffer region inside the job stream (`buffer`, byte `offset`, byte `length`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VeBuffer {
    pub buffer: u32,
    pub offset: u32,
    pub length: u32,
}

/// Byte offset and size of one internal encoder scratch region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub offset: u32,
    pub bytes: u32,
}

/// 256-byte-aligned layout of all eight internal scratch buffers carved from one scratch buffer,
/// matching `check()` in Lemnos `kernel/rs/regjob_ve.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScratchLayout {
    pub ref_luma: Region,
    pub ref_chroma: Region,
    pub ref_sluma: Region,
    pub rec_luma: Region,
    pub rec_chroma: Region,
    pub rec_sluma: Region,
    pub mb_info: Region,
    pub unk_buf: Region,
    /// Total bytes required in the scratch buffer.
    pub total_bytes: u32,
}

const fn align_up_u64(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

/// Computes the exact 256-byte-aligned scratch buffer layout for a `width` × `height` picture.
/// Returns `None` if dimensions are zero, exceed `VE_MB_MASK` macroblocks, or overflow `u32`.
#[must_use]
pub fn scratch_layout(width: u32, height: u32) -> Option<ScratchLayout> {
    if width == 0 || height == 0 {
        return None;
    }
    let mb_w = u64::from(width.div_ceil(16));
    let mb_h = u64::from(height.div_ceil(16));
    if mb_w == 0 || mb_h == 0 || mb_w > u64::from(VE_MB_MASK) || mb_h > u64::from(VE_MB_MASK) {
        return None;
    }
    let w32 = align_up_u64(mb_w * 16, 32);
    let luma = w32 * align_up_u64(mb_h * 16, 32);
    let chroma = w32 * align_up_u64(mb_h * 8, 32);
    let sluma = luma / 4;
    let mb_info = mb_w * 32;
    let unk_buf = align_up_u64(mb_w, 4) * mb_h * 8;

    let mut cursor = 0u64;
    let mut alloc = |bytes: u64| -> Option<Region> {
        let offset = u32::try_from(cursor).ok()?;
        let len = u32::try_from(bytes).ok()?;
        cursor = align_up_u64(cursor.checked_add(bytes)?, u64::from(VE_ALIGN));
        Some(Region { offset, bytes: len })
    };

    let ref_luma = alloc(luma)?;
    let ref_chroma = alloc(chroma)?;
    let ref_sluma = alloc(sluma)?;
    let rec_luma = alloc(luma)?;
    let rec_chroma = alloc(chroma)?;
    let rec_sluma = alloc(sluma)?;
    let mb_info = alloc(mb_info)?;
    let unk_buf = alloc(unk_buf)?;
    let total_bytes = u32::try_from(cursor).ok()?;

    Some(ScratchLayout {
        ref_luma,
        ref_chroma,
        ref_sluma,
        rec_luma,
        rec_chroma,
        rec_sluma,
        mb_info,
        unk_buf,
        total_bytes,
    })
}

/// Parameters for one A733 VE2 H.264 encode register job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VeJobSpec {
    pub width: u32,
    pub height: u32,
    /// Luma row stride in pixels (must be a multiple of 16 and `>= mb_w * 16`).
    pub stride_pixels: u32,
    pub format: VeInputFormat,
    /// Quantization parameter (0..=51).
    pub qp: u8,
    /// Masked with [`MASK_AVC_PARAM`].
    pub avc_param: u32,
    /// Masked with [`MASK_AVC_MOTION_EST`].
    pub avc_motion_est: u32,
    pub basic_bits: u32,
    /// Starting bit offset inside the bitstream buffer (`vle`).
    pub vle_offset_bits: u32,
    /// `idr_pic_id` emitted in the IDR slice header (toggle `0`/`1` across consecutive IDRs per
    /// H.264 7.4.1.2.4).
    pub idr_pic_id: u32,
    /// Input luma plane buffer.
    pub input_luma: VeBuffer,
    /// Input chroma plane buffer.
    pub input_chroma: VeBuffer,
    /// Output bitstream buffer (`VE_AVC_VLE_ADDR`).
    pub vle: VeBuffer,
    /// Stream buffer holding the 256-byte-aligned [`ScratchLayout`] regions.
    pub scratch: VeBuffer,
    /// Job timeout in milliseconds (`1..=MAX_TIMEOUT_MS`).
    pub timeout_ms: u32,
}

fn rejected(msg: impl std::fmt::Display) -> CodecError {
    CodecError::Rejected(format!("{BLOCK}: {msg}"))
}

fn check_buf(name: &str, buf: VeBuffer, min_bytes: u32) -> Result<(), CodecError> {
    if !buf.offset.is_multiple_of(VE_ALIGN) {
        return Err(rejected(format!(
            "{name} offset {} is not {VE_ALIGN}-byte aligned",
            buf.offset
        )));
    }
    if buf.length == 0 || buf.length < min_bytes {
        return Err(rejected(format!(
            "{name} length {} is below required {min_bytes}",
            buf.length
        )));
    }
    Ok(())
}

/// Encodes one A733 VE2 H.264 IDR `codec.block/1` work payload into `out`, returning the encoded length.
///
/// Validates every invariant enforced by Lemnos `kernel/rs/regjob_ve.rs` and
/// `drivers/a733-video/src/module.rs` before writing.
pub fn build_h264_work(spec: &VeJobSpec, out: &mut [u8]) -> Result<usize, CodecError> {
    build_h264_frame_work(spec, false, 0, false, out)
}

/// Encodes one A733 VE2 H.264 IDR or P-frame `codec.block/1` work payload into `out`, returning
/// the encoded length.
///
/// When `swap_ref_rec` is `true`, slots `3..=5` (`REF_*`) point to `scratch.rec_*` and slots
/// `6..=8` (`REC_*`) point to `scratch.ref_*`, implementing zero-copy 2-slot ping-pong reference
/// alternation strictly within `VE_SLOTS[0..11]`.
pub fn build_h264_frame_work(
    spec: &VeJobSpec,
    is_p_frame: bool,
    frame_num: u32,
    swap_ref_rec: bool,
    out: &mut [u8],
) -> Result<usize, CodecError> {
    if spec.qp > 51 {
        return Err(rejected(format!("QP {} exceeds 51", spec.qp)));
    }
    if spec.timeout_ms == 0 || spec.timeout_ms > MAX_TIMEOUT_MS {
        return Err(rejected(format!(
            "timeout {} ms out of range 1..={MAX_TIMEOUT_MS}",
            spec.timeout_ms
        )));
    }
    if !spec.stride_pixels.is_multiple_of(16) {
        return Err(rejected(format!(
            "stride {} is not a multiple of 16",
            spec.stride_pixels
        )));
    }
    let mb_w = spec.width.div_ceil(16);
    let mb_h = spec.height.div_ceil(16);
    let mb_stride = spec.stride_pixels / 16;
    if mb_w == 0 || mb_h == 0 || mb_w > VE_MB_MASK || mb_h > VE_MB_MASK || mb_stride < mb_w {
        return Err(rejected(format!(
            "invalid macroblock geometry {mb_w}x{mb_h} stride {mb_stride}"
        )));
    }
    let scratch = scratch_layout(spec.width, spec.height)
        .ok_or_else(|| rejected("scratch layout overflow"))?;

    let in_luma_need = mb_stride
        .checked_mul(16)
        .and_then(|v| v.checked_mul(mb_h * 16))
        .ok_or_else(|| rejected("input luma size overflow"))?;
    let in_chroma_need = match spec.format {
        VeInputFormat::Nv12 => in_luma_need / 2,
        VeInputFormat::Nv16 => in_luma_need,
    };

    check_buf("input_luma", spec.input_luma, in_luma_need)?;
    check_buf("input_chroma", spec.input_chroma, in_chroma_need)?;
    check_buf("vle", spec.vle, 1)?;
    check_buf("scratch", spec.scratch, scratch.total_bytes)?;

    let vle_bits = u64::from(spec.vle.length) * 8;
    if vle_bits > u64::from(u32::MAX) || u64::from(spec.vle_offset_bits) >= vle_bits {
        return Err(rejected(format!(
            "vle_offset_bits {} out of range for {vle_bits} bits",
            spec.vle_offset_bits
        )));
    }

    let full = || rejected("work buffer too small");
    let mut builder = Builder::new(out).ok_or_else(full)?;

    let scratch_ref = |slot: u32, r: Region| -> Result<BufferRef, CodecError> {
        let offset = spec
            .scratch
            .offset
            .checked_add(r.offset)
            .ok_or_else(|| rejected("scratch region offset overflow"))?;
        Ok(BufferRef {
            slot,
            buffer: spec.scratch.buffer,
            offset,
            length: r.bytes,
        })
    };

    let (ref_luma, ref_chroma, ref_sluma, rec_luma, rec_chroma, rec_sluma) = if swap_ref_rec {
        (
            scratch.rec_luma,
            scratch.rec_chroma,
            scratch.rec_sluma,
            scratch.ref_luma,
            scratch.ref_chroma,
            scratch.ref_sluma,
        )
    } else {
        (
            scratch.ref_luma,
            scratch.ref_chroma,
            scratch.ref_sluma,
            scratch.rec_luma,
            scratch.rec_chroma,
            scratch.rec_sluma,
        )
    };

    let refs = [
        BufferRef {
            slot: VE_ISP_INPUT_LUMA,
            buffer: spec.input_luma.buffer,
            offset: spec.input_luma.offset,
            length: in_luma_need,
        },
        BufferRef {
            slot: VE_ISP_INPUT_CHROMA,
            buffer: spec.input_chroma.buffer,
            offset: spec.input_chroma.offset,
            length: in_chroma_need,
        },
        BufferRef {
            slot: VE_AVC_VLE_ADDR,
            buffer: spec.vle.buffer,
            offset: spec.vle.offset,
            length: spec.vle.length,
        },
        scratch_ref(VE_AVC_REF_LUMA, ref_luma)?,
        scratch_ref(VE_AVC_REF_CHROMA, ref_chroma)?,
        scratch_ref(VE_AVC_REF_SLUMA, ref_sluma)?,
        scratch_ref(VE_AVC_REC_LUMA, rec_luma)?,
        scratch_ref(VE_AVC_REC_CHROMA, rec_chroma)?,
        scratch_ref(VE_AVC_REC_SLUMA, rec_sluma)?,
        scratch_ref(VE_AVC_MB_INFO, scratch.mb_info)?,
        scratch_ref(VE_AVC_UNK_BUF, scratch.unk_buf)?,
    ];
    for r in refs {
        builder.reference(r).ok_or_else(full)?;
    }

    let qp = u32::from(spec.qp);
    let qp_word = (qp | (qp << 8)) & MASK_AVC_QP;
    let base_param = if is_p_frame {
        (spec.avc_param & MASK_AVC_PARAM & !VE_AVC_PARAM_NO_EPB) | VE_AVC_PARAM_P_SLICE
    } else {
        spec.avc_param & MASK_AVC_PARAM & !(VE_AVC_PARAM_NO_EPB | VE_AVC_PARAM_P_SLICE)
    };
    let (nal_header, header_bits) = if is_p_frame {
        (P_NAL_HEADER, p_slice_header_put_bits(spec.qp, frame_num)?)
    } else {
        (
            IDR_NAL_HEADER,
            idr_slice_header_put_bits(spec.qp, spec.idr_pic_id)?,
        )
    };

    let mut writes = [(0u32, 0u32); H264_WORK_WRITE_COUNT];
    let mut wi = 0usize;
    let push = |writes: &mut [(u32, u32); H264_WORK_WRITE_COUNT], wi: &mut usize, off: u32, val: u32| {
        writes[*wi] = (off, val);
        *wi += 1;
    };
    let push_bits = |writes: &mut [(u32, u32); H264_WORK_WRITE_COUNT], wi: &mut usize, pb: PutBits| {
        push(writes, wi, VE_AVC_BASIC_BITS, pb.value);
        push(writes, wi, VE_AVC_TRIGGER, pb.trigger_word());
    };

    push(&mut writes, &mut wi, VE_ENC_TOP_MODE, VE_MODE_ENC | VE_MODE_ISP);
    push(&mut writes, &mut wi, VE_ISP_INPUT_SIZE, (mb_w << 16) | mb_h);
    push(&mut writes, &mut wi, VE_ISP_INPUT_STRIDE, mb_stride << 16);
    push(&mut writes, &mut wi, VE_ISP_CTRL, spec.format.ctrl_word());
    push(&mut writes, &mut wi, VE_AVC_QP, qp_word);
    push(
        &mut writes,
        &mut wi,
        VE_AVC_MOTION_EST,
        spec.avc_motion_est & MASK_AVC_MOTION_EST,
    );
    push(&mut writes, &mut wi, VE_AVC_VLE_OFFSET, spec.vle_offset_bits);

    // Emit Annex-B start code `00 00 00 01` with emulation prevention disabled (bit 31 = 1).
    push(
        &mut writes,
        &mut wi,
        VE_AVC_PARAM,
        base_param | VE_AVC_PARAM_NO_EPB,
    );
    push_bits(
        &mut writes,
        &mut wi,
        PutBits {
            value: 0x0000,
            nbits: 16,
        },
    );
    push_bits(
        &mut writes,
        &mut wi,
        PutBits {
            value: 0x0001,
            nbits: 16,
        },
    );

    // Re-enable emulation prevention (bit 31 = 0) before NAL header (`0x65` or `0x41`) and slice_header().
    push(&mut writes, &mut wi, VE_AVC_PARAM, base_param);
    push_bits(
        &mut writes,
        &mut wi,
        PutBits {
            value: u32::from(nal_header),
            nbits: 8,
        },
    );
    for pb in header_bits {
        push_bits(&mut writes, &mut wi, pb);
    }
    debug_assert_eq!(wi, H264_WORK_WRITE_COUNT);

    let mut write_bytes = [0u8; H264_WORK_WRITE_COUNT * 8];
    for (i, &(off, val)) in writes.iter().enumerate() {
        write_bytes[i * 8..i * 8 + 4].copy_from_slice(&off.to_le_bytes());
        write_bytes[i * 8 + 4..i * 8 + 8].copy_from_slice(&val.to_le_bytes());
    }
    builder.item(TAG_WRITES, &write_bytes).ok_or_else(full)?;

    let mut start = [0u8; 8];
    start[..4].copy_from_slice(&VE_TRIGGER_ENCODE.to_le_bytes());
    start[4..8].copy_from_slice(&spec.timeout_ms.to_le_bytes());
    builder.item(TAG_START, &start).ok_or_else(full)?;

    let mut read = [0u8; 8];
    read[..4].copy_from_slice(&VE_AVC_STATUS.to_le_bytes());
    read[4..8].copy_from_slice(&VE_AVC_VLE_LENGTH.to_le_bytes());
    builder.item(TAG_READ_OFFSETS, &read).ok_or_else(full)?;

    Ok(builder.finish())
}

/// Parsed H.264 SPS fields verified against [`styx_h264::SHAPE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedSps {
    pub profile_idc: u8,
    pub sps_id: u32,
    pub log2_max_frame_num: u32,
    pub pic_order_cnt_type: u32,
}

/// Parsed H.264 PPS fields verified against [`styx_h264::SHAPE`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedPps {
    pub pps_id: u32,
    pub sps_id: u32,
    pub cabac: bool,
    pub pic_init_qp: i32,
    pub deblocking_filter_control_present: bool,
}

/// Parsed H.264 Constrained Baseline IDR `slice_header()` fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedIdrSliceHeader {
    pub first_mb_in_slice: u32,
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub no_output_of_prior_pics: bool,
    pub long_term_reference: bool,
    pub slice_qp_delta: i32,
    pub disable_deblocking_filter_idc: u32,
}

/// Parsed H.264 Constrained Baseline reference P-slice `slice_header()` fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParsedPSliceHeader {
    pub first_mb_in_slice: u32,
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: u32,
    pub num_ref_idx_active_override: bool,
    pub ref_pic_list_modification_l0: bool,
    pub adaptive_ref_pic_marking_mode: bool,
    pub slice_qp_delta: i32,
    pub disable_deblocking_filter_idc: u32,
}

/// Summary of a validated Annex-B IDR access unit (SPS + PPS + IDR).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedIdrAnnexb {
    pub nal_headers: Vec<u8>,
    pub sps: ParsedSps,
    pub pps: ParsedPps,
    pub idr: ParsedIdrSliceHeader,
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bits(&mut self, n: u32) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut out = 0u32;
        for _ in 0..n {
            let byte_idx = self.bit_pos / 8;
            let shift = 7 - (self.bit_pos % 8);
            let b = *self.bytes.get(byte_idx)?;
            out = (out << 1) | u32::from((b >> shift) & 1);
            self.bit_pos += 1;
        }
        Some(out)
    }

    fn read_flag(&mut self) -> Option<bool> {
        self.read_bits(1).map(|v| v != 0)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while !self.read_flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let tail = self.read_bits(zeros)?;
        ((1u32 << zeros).checked_sub(1))?.checked_add(tail)
    }

    fn read_se(&mut self) -> Option<i32> {
        let k = self.read_ue()?;
        if k == 0 {
            return Some(0);
        }
        let mag = i32::try_from(k.div_ceil(2)).ok()?;
        Some(if k & 1 == 1 { mag } else { -mag })
    }
}

fn unescape_rbsp(payload: &[u8]) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0usize;
    for &b in payload {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        if zeros >= 2 && b < 3 {
            return Err(rejected(format!(
                "unescaped start-code emulation byte 0x{b:02x} inside NAL RBSP"
            )));
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    Ok(out)
}

fn split_annexb_nals(data: &[u8]) -> Result<Vec<&[u8]>, CodecError> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else if i + 4 <= data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            starts.push((i, i + 4));
            i += 4;
        } else {
            i += 1;
        }
    }
    let Some(&(first_sc, _)) = starts.first() else {
        return Err(rejected("no Annex-B start code found"));
    };
    if first_sc != 0 {
        return Err(rejected(format!(
            "Annex-B stream has {first_sc} leading bytes before first start code"
        )));
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (idx, &(_, payload_start)) in starts.iter().enumerate() {
        let payload_end = starts.get(idx + 1).map_or(data.len(), |&(sc, _)| sc);
        let nal = &data[payload_start..payload_end];
        if nal.is_empty() {
            return Err(rejected("empty Annex-B NAL unit"));
        }
        nals.push(nal);
    }
    Ok(nals)
}

fn parse_sps_rbsp(rbsp: &[u8]) -> Result<ParsedSps, CodecError> {
    let mut br = BitReader::new(rbsp);
    let profile_idc = br.read_bits(8).ok_or_else(|| rejected("truncated SPS profile_idc"))? as u8;
    let _constraints = br.read_bits(8).ok_or_else(|| rejected("truncated SPS constraints"))?;
    let _level_idc = br.read_bits(8).ok_or_else(|| rejected("truncated SPS level_idc"))?;
    let sps_id = br.read_ue().ok_or_else(|| rejected("truncated SPS id"))?;
    let log2_max_frame_num = br
        .read_ue()
        .and_then(|v| v.checked_add(4))
        .ok_or_else(|| rejected("truncated SPS log2_max_frame_num_minus4"))?;
    let pic_order_cnt_type = br
        .read_ue()
        .ok_or_else(|| rejected("truncated SPS pic_order_cnt_type"))?;
    Ok(ParsedSps {
        profile_idc,
        sps_id,
        log2_max_frame_num,
        pic_order_cnt_type,
    })
}

fn parse_pps_rbsp(rbsp: &[u8]) -> Result<ParsedPps, CodecError> {
    let mut br = BitReader::new(rbsp);
    let pps_id = br.read_ue().ok_or_else(|| rejected("truncated PPS id"))?;
    let sps_id = br.read_ue().ok_or_else(|| rejected("truncated PPS sps_id"))?;
    let cabac = br.read_flag().ok_or_else(|| rejected("truncated PPS entropy_coding_mode_flag"))?;
    let _bottom_poc = br.read_flag().ok_or_else(|| rejected("truncated PPS bottom_field_pic_order"))?;
    let num_slice_groups_minus1 = br
        .read_ue()
        .ok_or_else(|| rejected("truncated PPS num_slice_groups_minus1"))?;
    if num_slice_groups_minus1 != 0 {
        return Err(rejected("unsupported PPS num_slice_groups_minus1 != 0"));
    }
    let _ref_l0 = br.read_ue().ok_or_else(|| rejected("truncated PPS num_ref_idx_l0"))?;
    let _ref_l1 = br.read_ue().ok_or_else(|| rejected("truncated PPS num_ref_idx_l1"))?;
    let _weighted_pred = br.read_flag().ok_or_else(|| rejected("truncated PPS weighted_pred_flag"))?;
    let _weighted_bipred = br.read_bits(2).ok_or_else(|| rejected("truncated PPS weighted_bipred_idc"))?;
    let pic_init_qp = br
        .read_se()
        .and_then(|v| v.checked_add(26))
        .ok_or_else(|| rejected("truncated PPS pic_init_qp_minus26"))?;
    let _pic_init_qs = br.read_se().ok_or_else(|| rejected("truncated PPS pic_init_qs_minus26"))?;
    let _chroma_qp_off = br.read_se().ok_or_else(|| rejected("truncated PPS chroma_qp_index_offset"))?;
    let deblocking_filter_control_present = br
        .read_flag()
        .ok_or_else(|| rejected("truncated PPS deblocking_filter_control_present_flag"))?;
    Ok(ParsedPps {
        pps_id,
        sps_id,
        cabac,
        pic_init_qp,
        deblocking_filter_control_present,
    })
}

fn parse_idr_slice_rbsp(rbsp: &[u8]) -> Result<ParsedIdrSliceHeader, CodecError> {
    let shape = styx_h264::SHAPE;
    let mut br = BitReader::new(rbsp);
    let first_mb_in_slice = br
        .read_ue()
        .ok_or_else(|| rejected("truncated IDR first_mb_in_slice"))?;
    let slice_type = br
        .read_ue()
        .ok_or_else(|| rejected("truncated IDR slice_type"))?;
    if slice_type != 2 && slice_type != 7 {
        return Err(rejected(format!(
            "IDR slice_type {slice_type} is not an I slice (expected 2 or 7)"
        )));
    }
    let pps_id = br
        .read_ue()
        .ok_or_else(|| rejected("truncated IDR pic_parameter_set_id"))?;
    let frame_num = br
        .read_bits(shape.log2_max_frame_num)
        .ok_or_else(|| rejected("truncated IDR frame_num"))?;
    let idr_pic_id = br
        .read_ue()
        .ok_or_else(|| rejected("truncated IDR idr_pic_id"))?;
    let no_output_of_prior_pics = br
        .read_flag()
        .ok_or_else(|| rejected("truncated IDR no_output_of_prior_pics_flag"))?;
    let long_term_reference = br
        .read_flag()
        .ok_or_else(|| rejected("truncated IDR long_term_reference_flag"))?;
    let slice_qp_delta = br
        .read_se()
        .ok_or_else(|| rejected("truncated IDR slice_qp_delta"))?;
    let disable_deblocking_filter_idc = br
        .read_ue()
        .ok_or_else(|| rejected("truncated IDR disable_deblocking_filter_idc"))?;
    Ok(ParsedIdrSliceHeader {
        first_mb_in_slice,
        slice_type,
        pps_id,
        frame_num,
        idr_pic_id,
        no_output_of_prior_pics,
        long_term_reference,
        slice_qp_delta,
        disable_deblocking_filter_idc,
    })
}

/// Parses a single Annex-B IDR NAL unit (`00 00 00 01 65 ...` or `00 00 01 65 ...`) against
/// [`styx_h264::SHAPE`].
pub fn parse_idr_slice_header(nal_bytes: &[u8]) -> Result<ParsedIdrSliceHeader, CodecError> {
    let nals = split_annexb_nals(nal_bytes)?;
    let nal = nals[0];
    if nal[0] != IDR_NAL_HEADER {
        return Err(rejected(format!(
            "expected IDR NAL header 0x{IDR_NAL_HEADER:02x}, got 0x{:02x}",
            nal[0]
        )));
    }
    let rbsp = unescape_rbsp(&nal[1..])?;
    parse_idr_slice_rbsp(&rbsp)
}

/// Parses a single Annex-B reference P-slice NAL unit (`00 00 00 01 41 ...` or `00 00 01 41 ...`)
/// against [`styx_h264::SHAPE`].
pub fn parse_p_slice_header(nal_bytes: &[u8]) -> Result<ParsedPSliceHeader, CodecError> {
    let nals = split_annexb_nals(nal_bytes)?;
    let nal = nals[0];
    if nal[0] != P_NAL_HEADER {
        return Err(rejected(format!(
            "expected P-slice NAL header 0x{P_NAL_HEADER:02x}, got 0x{:02x}",
            nal[0]
        )));
    }
    let rbsp = unescape_rbsp(&nal[1..])?;
    let shape = styx_h264::SHAPE;
    let mut br = BitReader::new(&rbsp);
    let first_mb_in_slice = br
        .read_ue()
        .ok_or_else(|| rejected("truncated P first_mb_in_slice"))?;
    let slice_type = br
        .read_ue()
        .ok_or_else(|| rejected("truncated P slice_type"))?;
    if slice_type != 0 && slice_type != 5 {
        return Err(rejected(format!(
            "P slice_type {slice_type} is not a P slice (expected 0 or 5)"
        )));
    }
    let pps_id = br
        .read_ue()
        .ok_or_else(|| rejected("truncated P pic_parameter_set_id"))?;
    let frame_num = br
        .read_bits(shape.log2_max_frame_num)
        .ok_or_else(|| rejected("truncated P frame_num"))?;
    let num_ref_idx_active_override = br
        .read_flag()
        .ok_or_else(|| rejected("truncated P num_ref_idx_active_override_flag"))?;
    let ref_pic_list_modification_l0 = br
        .read_flag()
        .ok_or_else(|| rejected("truncated P ref_pic_list_modification_flag_l0"))?;
    let adaptive_ref_pic_marking_mode = br
        .read_flag()
        .ok_or_else(|| rejected("truncated P adaptive_ref_pic_marking_mode_flag"))?;
    let slice_qp_delta = br
        .read_se()
        .ok_or_else(|| rejected("truncated P slice_qp_delta"))?;
    let disable_deblocking_filter_idc = br
        .read_ue()
        .ok_or_else(|| rejected("truncated P disable_deblocking_filter_idc"))?;
    Ok(ParsedPSliceHeader {
        first_mb_in_slice,
        slice_type,
        pps_id,
        frame_num,
        num_ref_idx_active_override,
        ref_pic_list_modification_l0,
        adaptive_ref_pic_marking_mode,
        slice_qp_delta,
        disable_deblocking_filter_idc,
    })
}

/// Validates an Annex-B IDR access unit containing SPS (`0x67`), PPS (`0x68`), and IDR (`0x65`)
/// NAL units in order, with clean start-code structure and parseable headers matching
/// [`styx_h264::SHAPE`].
pub fn validate_idr_annexb(annexb: &[u8]) -> Result<ParsedIdrAnnexb, CodecError> {
    let nals = split_annexb_nals(annexb)?;
    let nal_headers: Vec<u8> = nals.iter().map(|n| n[0]).collect();

    let sps_idx = nal_headers
        .iter()
        .position(|&h| h == 0x67)
        .ok_or_else(|| rejected("Annex-B stream missing SPS (0x67)"))?;
    let pps_idx = nal_headers
        .iter()
        .position(|&h| h == 0x68)
        .ok_or_else(|| rejected("Annex-B stream missing PPS (0x68)"))?;
    let idr_idx = nal_headers
        .iter()
        .position(|&h| h == IDR_NAL_HEADER)
        .ok_or_else(|| rejected("Annex-B stream missing IDR (0x65)"))?;
    if !(sps_idx < pps_idx && pps_idx < idr_idx) {
        return Err(rejected(format!(
            "Annex-B NAL order invalid (expected SPS < PPS < IDR, got {nal_headers:02x?})"
        )));
    }

    let shape = styx_h264::SHAPE;
    let sps = parse_sps_rbsp(&unescape_rbsp(&nals[sps_idx][1..])?)?;
    if sps.profile_idc != shape.profile_idc
        || sps.sps_id != shape.ids
        || sps.log2_max_frame_num != shape.log2_max_frame_num
        || sps.pic_order_cnt_type != shape.pic_order_cnt_type
    {
        return Err(rejected(format!("SPS does not match ParameterSets::SHAPE: {sps:?}")));
    }

    let pps = parse_pps_rbsp(&unescape_rbsp(&nals[pps_idx][1..])?)?;
    if pps.pps_id != shape.ids
        || pps.sps_id != shape.ids
        || pps.cabac != shape.cabac
        || pps.pic_init_qp != i32::from(shape.pic_init_qp)
        || pps.deblocking_filter_control_present != shape.deblocking_filter_control_present
    {
        return Err(rejected(format!("PPS does not match ParameterSets::SHAPE: {pps:?}")));
    }

    let idr = parse_idr_slice_rbsp(&unescape_rbsp(&nals[idr_idx][1..])?)?;
    if idr.pps_id != shape.ids {
        return Err(rejected(format!(
            "IDR pic_parameter_set_id {} != {}",
            idr.pps_id, shape.ids
        )));
    }

    Ok(ParsedIdrAnnexb {
        nal_headers,
        sps,
        pps,
        idr,
    })
}

/// Decodes the read-back payload produced by `a733-video/src/module.rs` for a [`build_h264_work`]
/// job using [`TAG_READ_OFFSETS`]: `(irq_status, avc_status, vle_length_bits)`.
pub fn parse_read_back(read_back: &[u8]) -> Result<(u32, u32, u32), CodecError> {
    if read_back.len() < 12 {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: read-back of {} bytes too short (need >= 12 for irq, avc_status, vle_length)",
            read_back.len()
        )));
    }
    let irq = u32::from_le_bytes(read_back[0..4].try_into().expect("4 bytes"));
    let st = u32::from_le_bytes(read_back[4..8].try_into().expect("4 bytes"));
    let vle_bits = u32::from_le_bytes(read_back[8..12].try_into().expect("4 bytes"));
    Ok((irq, st, vle_bits))
}

/// Result of a single A733 `cedar-ve2` hardware encode job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct A733HwResult {
    pub irq_status: u32,
    pub avc_status: u32,
    pub vle_length_bits: u32,
    /// Annex-B SPS/PPS followed by the hardware-coded slice bytes.
    pub annexb: Vec<u8>,
}

/// Descriptor for the A733 `cedar-ve2` H.264 encoder (`NV12` -> `H264`).
#[must_use]
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Encoder,
        input: FourCc::NV12,
        output: FourCc::H264,
        backend: Backend::Native,
        name: NAME,
    }
}

/// Aligns `v` up to `VE_ALIGN` (256 bytes).
#[must_use]
pub const fn align_ve(v: usize) -> usize {
    (v + VE_ALIGN as usize - 1) & !(VE_ALIGN as usize - 1)
}

/// Runs a single A733 `cedar-ve2` hardware H.264 IDR job on a [`crate::LiveSession`]'s job-stream
/// pool, staging NV12 input into the pool with 256-byte alignment and returning the parsed
/// `(irq_status, avc_status, vle_length_bits)` and Annex-B output (SPS/PPS + slice) or the exact
/// hardware error.
#[allow(clippy::too_many_arguments)]
pub fn encode_live_idr(
    session: &mut crate::LiveSession,
    y: &[u8],
    uv: &[u8],
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    qp: u8,
    timeout_ms: u32,
) -> Result<A733HwResult, CodecError> {
    let mut sets = ParameterSets::new();
    let mut annexb = Vec::new();
    let (irq_status, avc_status, vle_length_bits) = encode_live_idr_into(
        session,
        y,
        uv,
        width,
        height,
        y_stride,
        uv_stride,
        qp,
        timeout_ms,
        &mut sets,
        &mut annexb,
    )?;
    Ok(A733HwResult {
        irq_status,
        avc_status,
        vle_length_bits,
        annexb,
    })
}

/// Same as [`encode_live_idr`], but reuses caller-owned `sets` and `annexb` across frames to
/// avoid per-frame `ParameterSets` setup and output `Vec` allocations.
///
/// Returns `(irq_status, avc_status, vle_length_bits)` on success with `annexb` populated.
#[allow(clippy::too_many_arguments)]
pub fn encode_live_idr_into(
    session: &mut crate::LiveSession,
    y: &[u8],
    uv: &[u8],
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    qp: u8,
    timeout_ms: u32,
    sets: &mut ParameterSets,
    annexb: &mut Vec<u8>,
) -> Result<(u32, u32, u32), CodecError> {
    encode_live_idr_into_with_id(
        session, y, uv, width, height, y_stride, uv_stride, qp, 0, timeout_ms, sets, annexb,
    )
}

/// Same as [`encode_live_idr_into`], with an explicit `idr_pic_id` (callers should toggle `0`/`1`
/// across consecutive IDRs per H.264 7.4.1.2.4).
#[allow(clippy::too_many_arguments)]
pub fn encode_live_idr_into_with_id(
    session: &mut crate::LiveSession,
    y: &[u8],
    uv: &[u8],
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    qp: u8,
    idr_pic_id: u32,
    timeout_ms: u32,
    sets: &mut ParameterSets,
    annexb: &mut Vec<u8>,
) -> Result<(u32, u32, u32), CodecError> {
    let mb_w = width.div_ceil(16);
    let mb_h = height.div_ceil(16);
    let stride_px = mb_w * 16;
    let in_luma_bytes = (stride_px * mb_h * 16) as usize;
    let in_chroma_bytes = in_luma_bytes / 2;
    let scratch = scratch_layout(width, height)
        .ok_or_else(|| rejected("invalid picture dimensions for scratch layout"))?;
    let vle_cap = ((width as usize) * (height as usize)).max(64 * 1024);

    let pool = session.pool();
    let count = pool.buffers();
    if count < 5 {
        return Err(CodecError::Unavailable(format!(
            "{BLOCK}: job stream has {count} buffers (need >= 5: input, vle, scratch, work, result)"
        )));
    }
    let fmt = MediaFormat::with_defaults(
        FourCc::NV12,
        styx_format::Resolution::new(width, height)
            .ok_or_else(|| rejected("zero resolution"))?,
    );

    let chroma_off = align_ve(in_luma_bytes);
    let in_total = chroma_off + in_chroma_bytes;
    let in_layout = Layouts::new(&[PlaneLayout::new(0, in_total, in_total)])
        .ok_or_else(|| rejected("invalid input reservation layout"))?;
    let vle_layout = Layouts::new(&[PlaneLayout::new(0, vle_cap, vle_cap)])
        .ok_or_else(|| rejected("invalid vle reservation layout"))?;
    let scratch_layout_res =
        Layouts::new(&[PlaneLayout::new(0, scratch.total_bytes as usize, scratch.total_bytes as usize)])
            .ok_or_else(|| rejected("invalid scratch reservation layout"))?;

    let mut in_lease = pool
        .acquire_at(0, FrameEntry::new(1, 0, fmt, in_layout))
        .map_err(|e| CodecError::Failed(format!("{BLOCK}: acquire input buf 0: {e:?}")))?;
    {
        let mut w = in_lease
            .write()
            .ok_or_else(|| CodecError::Failed(format!("{BLOCK}: input buf 0 not writable")))?;
        let dst = w.bytes();
        if dst.len() < in_total {
            return Err(CodecError::Failed(format!(
                "{BLOCK}: input buf 0 too small ({} < {in_total})",
                dst.len()
            )));
        }
        let rows_y = (height as usize).min(mb_h as usize * 16);
        let copy_w = (width as usize).min(stride_px as usize);
        if y.len() < y_stride * rows_y.saturating_sub(1) + copy_w {
            return Err(CodecError::Rejected("Y plane too short".into()));
        }
        for r in 0..rows_y {
            dst[r * stride_px as usize..r * stride_px as usize + copy_w]
                .copy_from_slice(&y[r * y_stride..r * y_stride + copy_w]);
        }
        let rows_uv = (height as usize / 2).min(mb_h as usize * 8);
        if uv.len() < uv_stride * rows_uv.saturating_sub(1) + copy_w {
            return Err(CodecError::Rejected("UV plane too short".into()));
        }
        for r in 0..rows_uv {
            let d = chroma_off + r * stride_px as usize;
            dst[d..d + copy_w].copy_from_slice(&uv[r * uv_stride..r * uv_stride + copy_w]);
        }
    }

    let vle_lease = pool
        .acquire_at(1, FrameEntry::new(2, 0, fmt, vle_layout))
        .map_err(|e| CodecError::Failed(format!("{BLOCK}: acquire vle buf 1: {e:?}")))?;
    let _scratch_lease = pool
        .acquire_at(2, FrameEntry::new(3, 0, fmt, scratch_layout_res))
        .map_err(|e| CodecError::Failed(format!("{BLOCK}: acquire scratch buf 2: {e:?}")))?;

    let spec = VeJobSpec {
        width,
        height,
        stride_pixels: stride_px,
        format: VeInputFormat::Nv12,
        qp,
        avc_param: 0,
        avc_motion_est: VE_MOTION_EST_DEFAULT,
        basic_bits: 0,
        vle_offset_bits: 0,
        idr_pic_id,
        input_luma: VeBuffer {
            buffer: 0,
            offset: 0,
            length: in_luma_bytes as u32,
        },
        input_chroma: VeBuffer {
            buffer: 0,
            offset: chroma_off as u32,
            length: in_chroma_bytes as u32,
        },
        vle: VeBuffer {
            buffer: 1,
            offset: 0,
            length: vle_cap as u32,
        },
        scratch: VeBuffer {
            buffer: 2,
            offset: 0,
            length: scratch.total_bytes,
        },
        timeout_ms,
    };

    let mut work = [0u8; 2048];
    let used = build_h264_work(&spec, &mut work)?;
    let mut read_back = [0u8; 16];
    let count = session.run_reading(&work[..used], &mut read_back)?;
    let (irq_status, avc_status, vle_length_bits) =
        parse_read_back(&read_back[..count as usize])?;
    let slice_bytes = (vle_length_bits as usize).div_ceil(8);
    if slice_bytes == 0 || slice_bytes > vle_cap {
        return Err(CodecError::Failed(format!(
            "{BLOCK}: invalid VLE length {vle_length_bits} bits (irq=0x{irq_status:x}, avc=0x{avc_status:x}, cap={vle_cap})"
        )));
    }

    let header = sets.write(width as usize, height as usize)?;
    annexb.clear();
    annexb.reserve(header.len() + slice_bytes);
    annexb.extend_from_slice(header);
    {
        let read = vle_lease
            .read()
            .ok_or_else(|| CodecError::Failed(format!("{BLOCK}: vle buf 1 not readable")))?;
        let data = read.bytes().get(..slice_bytes).ok_or_else(|| {
            CodecError::Failed(format!(
                "{BLOCK}: vle buf 1 shorter than {slice_bytes} slice bytes"
            ))
        })?;
        annexb.extend_from_slice(data);
    }

    Ok((irq_status, avc_status, vle_length_bits))
}

/// Allwinner A733 `cedar-ve2` H.264 encoder implementing [`styx_codec_api::Encoder`].
///
/// Emits Annex-B SPS/PPS + hardware IDR slice via a [`Session`] (typically [`crate::LiveSession`])
/// using [`TAG_READ_OFFSETS`] to read back `VE_AVC_STATUS` (`0xb1c`) and `VE_AVC_VLE_LENGTH`
/// (`0xb90`), with optional transparent fallback to software [`StyxH264`] if the hardware session
/// or job fails.
pub struct A733VeH264Encoder {
    descriptor: CodecDescriptor,
    link: Link,
    scratch: Option<(u32, u32)>,
    qp: u8,
    gop: u32,
    timeout_ms: u32,
    fallback_sw: bool,
    sw_h264: Option<StyxH264>,
    sets: ParameterSets,
    next_idr_pic_id: u32,
    frame_index: u64,
    frame_num: u32,
    swap_ref_rec: bool,
    rate_control: Option<RateControl>,
    last_qp: u8,
    last_frame_is_idr: bool,
    work: Vec<u8>,
    read_back: [u8; 16],
    last_status: Option<(u32, u32, u32)>,
    last_fallback: Option<String>,
    hw_frames: u64,
    sw_frames: u64,
}

impl std::fmt::Debug for A733VeH264Encoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("A733VeH264Encoder")
            .field("qp", &self.qp)
            .field("gop", &self.gop)
            .field("scratch", &self.scratch)
            .field("timeout_ms", &self.timeout_ms)
            .field("fallback_sw", &self.fallback_sw)
            .field("frame_index", &self.frame_index)
            .field("swap_ref_rec", &self.swap_ref_rec)
            .field("last_qp", &self.last_qp)
            .field("last_status", &self.last_status)
            .field("hw_frames", &self.hw_frames)
            .field("sw_frames", &self.sw_frames)
            .finish_non_exhaustive()
    }
}

impl A733VeH264Encoder {
    /// Creates a new A733 VE2 H.264 encoder backed by `open` (`Session` factory).
    ///
    /// Defaults to intra-only (`gop = 1`). Use [`Self::with_gop`] to enable P-frames with 2-slot
    /// ping-pong `REF` ↔ `REC` swapping, and [`Self::with_rate_control`] for host QP adjustment
    /// fed from `VE_AVC_VLE_LENGTH`.
    ///
    /// When `fallback_sw` is `true`, hardware session/job errors transparently fall back to pure
    /// Rust [`StyxH264`].
    pub fn new(
        open: impl FnMut() -> Result<Box<dyn Session>, CodecError> + Send + 'static,
        scratch: Option<(u32, u32)>,
        qp: u8,
        timeout_ms: u32,
        fallback_sw: bool,
    ) -> Result<Self, CodecError> {
        if qp > 51 {
            return Err(rejected(format!("QP {qp} exceeds 51")));
        }
        if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
            return Err(rejected(format!(
                "timeout {timeout_ms} ms out of range 1..={MAX_TIMEOUT_MS}"
            )));
        }
        Ok(Self {
            descriptor: descriptor(),
            link: Link::new(Box::new(open)),
            scratch,
            qp,
            gop: 1,
            timeout_ms,
            fallback_sw,
            sw_h264: None,
            sets: ParameterSets::new(),
            next_idr_pic_id: 0,
            frame_index: 0,
            frame_num: 0,
            swap_ref_rec: false,
            rate_control: None,
            last_qp: qp,
            last_frame_is_idr: true,
            work: vec![0u8; 2048],
            read_back: [0u8; 16],
            last_status: None,
            last_fallback: None,
            hw_frames: 0,
            sw_frames: 0,
        })
    }

    /// Sets the GOP length (`0` or `1` = all-IDR; `> 1` = periodic IDR with SPS/PPS followed by
    /// P-frames swapping scratch slots `3..=5` ↔ `6..=8`).
    #[must_use]
    pub fn with_gop(mut self, gop: u32) -> Self {
        self.gop = gop.max(1);
        self
    }

    /// Updates the GOP length at runtime.
    pub fn set_gop(&mut self, gop: u32) {
        self.gop = gop.max(1);
    }

    /// Enables host rate control fed from `VE_AVC_VLE_LENGTH`.
    #[must_use]
    pub fn with_rate_control(mut self, target: RateTarget) -> Self {
        self.rate_control = Some(RateControl::new(target));
        self
    }

    /// Updates host rate control at runtime.
    pub fn set_rate_control(&mut self, target: Option<RateTarget>) {
        self.rate_control = target.map(RateControl::new);
    }

    /// Last hardware `(irq_status, avc_status, vle_length_bits)` returned by `cedar-ve2`.
    #[must_use]
    pub fn last_status(&self) -> Option<(u32, u32, u32)> {
        self.last_status
    }

    /// QP used on the most recent frame.
    #[must_use]
    pub fn last_qp(&self) -> u8 {
        self.last_qp
    }

    /// Whether the most recent frame was an IDR.
    #[must_use]
    pub fn last_frame_is_idr(&self) -> bool {
        self.last_frame_is_idr
    }

    /// Current ping-pong swap flag (`false`: `3..=5` use `ref_*`; `true`: `3..=5` use `rec_*`).
    #[must_use]
    pub fn swap_ref_rec(&self) -> bool {
        self.swap_ref_rec
    }

    /// Active host rate controller, if enabled.
    #[must_use]
    pub fn rate_control(&self) -> Option<&RateControl> {
        self.rate_control.as_ref()
    }

    /// Reason the last frame fell back to software `styx-h264`, if any.
    #[must_use]
    pub fn last_fallback(&self) -> Option<&str> {
        self.last_fallback.as_deref()
    }

    /// `(hw_frames, sw_frames)` encoded since construction.
    #[must_use]
    pub fn counts(&self) -> (u64, u64) {
        (self.hw_frames, self.sw_frames)
    }

    fn try_hw_encode<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<usize, CodecError> {
        let (scratch_buf, scratch_len) = self
            .scratch
            .ok_or_else(|| CodecError::Unavailable(format!("{BLOCK}: no scratch buffer configured")))?;
        let format = *input.format();
        let (width, height) = (
            format.resolution.width.get(),
            format.resolution.height.get(),
        );
        let planes = &input.entry().layouts;
        let (Some(&luma), Some(&chroma)) = (planes.first(), planes.get(1)) else {
            return Err(rejected("an NV12 input has two planes"));
        };
        let stride_pixels = u32::try_from(luma.stride).map_err(|_| rejected("stride overflow"))?;
        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| rejected("the output has no plane"))?;

        let input_buf =
            u32::try_from(input.buffer_index()).map_err(|_| rejected("input buffer index"))?;
        let output_buf =
            u32::try_from(output.buffer_index()).map_err(|_| rejected("output buffer index"))?;
        let room_offset = u32::try_from(room.offset).map_err(|_| rejected("output offset"))?;
        let room_len =
            u32::try_from(room.len).map_err(|_| rejected("output length"))? & !(VE_ALIGN - 1);
        if room_len == 0 {
            return Err(rejected(format!(
                "output length {} rounds down to 0 at {VE_ALIGN}-byte alignment",
                room.len
            )));
        }
        let luma_offset = u32::try_from(luma.offset).map_err(|_| rejected("luma offset"))?;
        let luma_len = u32::try_from(luma.len).map_err(|_| rejected("luma length"))?;
        let chroma_offset = u32::try_from(chroma.offset).map_err(|_| rejected("chroma offset"))?;
        let chroma_len = u32::try_from(chroma.len).map_err(|_| rejected("chroma length"))?;

        let is_idr = self.gop <= 1 || self.frame_index.is_multiple_of(u64::from(self.gop));
        let qp = self
            .rate_control
            .map_or(self.qp, |rc| rc.qp(is_idr, self.qp));

        // Always encode with `vle_offset_bits = 0` so `VE_AVC_VLE_LENGTH` counts only the
        // hardware-written slice NAL and DMA cannot clobber prepended SPS/PPS bytes.
        let spec = VeJobSpec {
            width,
            height,
            stride_pixels,
            format: VeInputFormat::Nv12,
            qp,
            avc_param: 0,
            avc_motion_est: VE_MOTION_EST_DEFAULT,
            basic_bits: 0,
            vle_offset_bits: 0,
            idr_pic_id: self.next_idr_pic_id & 1,
            input_luma: VeBuffer {
                buffer: input_buf,
                offset: luma_offset,
                length: luma_len,
            },
            input_chroma: VeBuffer {
                buffer: input_buf,
                offset: chroma_offset,
                length: chroma_len,
            },
            vle: VeBuffer {
                buffer: output_buf,
                offset: room_offset,
                length: room_len,
            },
            scratch: VeBuffer {
                buffer: scratch_buf,
                offset: 0,
                length: scratch_len,
            },
            timeout_ms: self.timeout_ms,
        };

        let len = build_h264_frame_work(
            &spec,
            !is_idr,
            self.frame_num,
            self.swap_ref_rec,
            &mut self.work,
        )?;
        let work = std::mem::take(&mut self.work);
        let mut rb = self.read_back;
        let ran = self.link.run_reading(&work[..len], &mut rb);
        self.work = work;
        self.read_back = rb;
        let count = ran?;
        let (irq, st, vle_bits) = parse_read_back(&self.read_back[..count as usize])?;
        let slice_bytes = (vle_bits as usize).div_ceil(8);
        if slice_bytes == 0 {
            return Err(CodecError::Failed(format!(
                "{BLOCK}: zero-length bitstream (irq=0x{irq:x}, avc=0x{st:x})"
            )));
        }
        let total = if is_idr {
            let header = self.sets.write(width as usize, height as usize)?;
            let header_len = header.len();
            let total = header_len
                .checked_add(slice_bytes)
                .ok_or_else(|| CodecError::Failed(format!("{BLOCK}: output size overflow")))?;
            if total > room.len {
                return Err(CodecError::Failed(format!(
                    "{BLOCK}: output ({total} bytes) exceeds room ({} bytes)",
                    room.len
                )));
            }
            let mut w = output
                .write()
                .ok_or_else(|| rejected("the output is not writable"))?;
            let plane = w
                .plane(0)
                .ok_or_else(|| rejected("the output has no plane"))?;
            let data = plane
                .data
                .get_mut(..total)
                .ok_or_else(|| rejected("the output is smaller than SPS/PPS + slice"))?;
            data.copy_within(0..slice_bytes, header_len);
            data[..header_len].copy_from_slice(header);
            total
        } else {
            if slice_bytes > room.len {
                return Err(CodecError::Failed(format!(
                    "{BLOCK}: P-slice ({slice_bytes} bytes) exceeds room ({} bytes)",
                    room.len
                )));
            }
            slice_bytes
        };

        if let Some(rc) = &mut self.rate_control {
            rc.coded(is_idr, qp, vle_bits as usize);
        }
        self.last_status = Some((irq, st, vle_bits));
        self.last_qp = qp;
        self.last_frame_is_idr = is_idr;
        let max_frame_num = 1u32 << styx_h264::SHAPE.log2_max_frame_num;
        if is_idr {
            self.next_idr_pic_id ^= 1;
            self.frame_num = 1 % max_frame_num;
        } else {
            self.frame_num = (self.frame_num + 1) % max_frame_num;
        }
        if self.gop > 1 {
            self.swap_ref_rec = !self.swap_ref_rec;
        }
        self.frame_index += 1;
        self.last_fallback = None;
        self.hw_frames += 1;
        Ok(total)
    }

    fn sw_fallback_encode<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
        reason: String,
    ) -> Result<usize, CodecError> {
        self.last_fallback = Some(reason);
        let enc = self.sw_h264.get_or_insert_with(|| StyxH264::new(self.qp, 30));
        let read = input
            .read()
            .ok_or_else(|| CodecError::Failed("input frame is not readable".into()))?;
        let y = read
            .plane(0)
            .ok_or_else(|| rejected("missing Y plane"))?;
        let uv = read
            .plane(1)
            .ok_or_else(|| rejected("missing UV plane"))?;
        let res = input.format().resolution;
        let mut tmp = Vec::new();
        enc.encode(
            &StyxH264Input::Nv12 {
                y: y.data,
                uv: uv.data,
                width: res.width.get() as usize,
                height: res.height.get() as usize,
                y_stride: y.stride,
                uv_stride: uv.stride,
            },
            &mut tmp,
        )
        .map_err(|e| CodecError::Failed(format!("sw-h264 fallback: {e}")))?;
        drop(read);
        let mut write = output
            .write()
            .ok_or_else(|| CodecError::Failed("output frame is not writable".into()))?;
        let plane = write
            .plane(0)
            .ok_or_else(|| rejected("output has no plane"))?;
        let room_len = plane.data.len();
        let dst = plane.data.get_mut(..tmp.len()).ok_or_else(|| {
            CodecError::Failed(format!(
                "sw-h264 fallback ({} bytes) exceeds output room ({room_len} bytes)",
                tmp.len()
            ))
        })?;
        dst.copy_from_slice(&tmp);
        self.sw_frames += 1;
        Ok(tmp.len())
    }
}

impl<M> Codec<M> for A733VeH264Encoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for A733VeH264Encoder {
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let format = *input.format();
        if format.code != FourCc::NV12 {
            return Err(rejected(format!("encodes NV12, not {}", format.code)));
        }
        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| rejected("the output has no plane"))?;
        let total = match self.try_hw_encode(input, output) {
            Ok(n) => n,
            Err(err) if self.fallback_sw => {
                self.sw_fallback_encode(input, output, err.to_string())?
            }
            Err(err) => return Err(err),
        };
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
            .map_err(|e| rejected(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_contract_codec_block::work::Work;

    #[test]
    fn builds_valid_regjob_ve_work_matching_lemnos_profile() {
        let scratch = scratch_layout(640, 480).expect("layout");
        assert!(scratch.total_bytes > 0);
        assert_eq!(scratch.total_bytes % VE_ALIGN, 0);

        let spec = VeJobSpec {
            width: 640,
            height: 480,
            stride_pixels: 640,
            format: VeInputFormat::Nv12,
            qp: 26,
            avc_param: 0xffff_ffff,
            avc_motion_est: 0xffff_ffff,
            basic_bits: 0,
            vle_offset_bits: 0,
            idr_pic_id: 0,
            input_luma: VeBuffer {
                buffer: 0,
                offset: 0,
                length: 640 * 480,
            },
            input_chroma: VeBuffer {
                buffer: 0,
                offset: ((640 * 480) + 255) & !255,
                length: 640 * 240,
            },
            vle: VeBuffer {
                buffer: 1,
                offset: 0,
                length: 65536,
            },
            scratch: VeBuffer {
                buffer: 2,
                offset: 0,
                length: scratch.total_bytes,
            },
            timeout_ms: 500,
        };
        let mut buf = [0u8; 2048];
        let used = build_h264_work(&spec, &mut buf).expect("build work");
        let parsed = Work::parse(&buf[..used]).expect("parse work");
        let refs: Vec<_> = parsed.refs().collect();
        assert_eq!(refs.len(), VE_SLOTS.len());
        for (r, &slot) in refs.iter().zip(&VE_SLOTS) {
            assert_eq!(r.slot, slot);
            assert_eq!(r.offset % VE_ALIGN, 0);
            assert!(r.length > 0);
        }
        let items: Vec<_> = parsed.items().collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0, TAG_WRITES);
        assert_eq!(items[0].1.len(), H264_WORK_WRITE_COUNT * 8);
        assert_eq!(items[1].0, TAG_START);
        assert_eq!(u32::from_le_bytes(items[1].1[0..4].try_into().unwrap()), VE_TRIGGER_ENCODE);
        assert_eq!(u32::from_le_bytes(items[1].1[4..8].try_into().unwrap()), 500);
        assert_eq!(items[2].0, TAG_READ_OFFSETS);
        assert_eq!(items[2].1.len(), 8);
        assert_eq!(
            u32::from_le_bytes(items[2].1[0..4].try_into().unwrap()),
            VE_AVC_STATUS
        );
        assert_eq!(
            u32::from_le_bytes(items[2].1[4..8].try_into().unwrap()),
            VE_AVC_VLE_LENGTH
        );

        // Verify every register write satisfies Lemnos `kernel/rs/regjob_ve.rs` plain masks.
        let allowed_mask = |reg: u32| -> Option<u32> {
            match reg {
                VE_ENC_TOP_MODE => Some(VE_MODE_ENC | VE_MODE_ISP),
                VE_ISP_INPUT_SIZE => Some((VE_MB_MASK << 16) | VE_MB_MASK),
                VE_ISP_INPUT_STRIDE => Some(VE_MB_MASK << 16),
                VE_ISP_CTRL => Some(0x7 << VE_FMT_SHIFT),
                VE_AVC_PARAM => Some(0x8000_0110),
                VE_AVC_QP => Some(0x00ff_3f3f),
                VE_AVC_MOTION_EST => Some(0x0000_0104),
                VE_AVC_TRIGGER => Some(0x1f01),
                VE_AVC_BASIC_BITS => Some(0xffff_ffff),
                VE_AVC_VLE_OFFSET => Some(0xffff_ffff),
                _ => None,
            }
        };
        let mut saw_mode = None;
        let mut saw_motion_est = None;
        let mut saw_vle_offset = None;
        for chunk in items[0].1.chunks_exact(8) {
            let reg = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let val = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            let mask = allowed_mask(reg).unwrap_or_else(|| panic!("unexpected reg 0x{reg:x}"));
            assert_eq!(
                val & !mask,
                0,
                "reg 0x{reg:x} value 0x{val:08x} exceeds mask 0x{mask:08x}"
            );
            if reg == VE_ENC_TOP_MODE {
                saw_mode = Some(val);
            }
            if reg == VE_AVC_MOTION_EST {
                saw_motion_est = Some(val);
            }
            if reg == VE_AVC_VLE_OFFSET {
                saw_vle_offset = Some(val);
            }
        }
        assert_eq!(saw_mode, Some(VE_MODE_ENC | VE_MODE_ISP));
        assert_eq!(saw_motion_est, Some(VE_MOTION_EST_DEFAULT));
        assert_eq!(saw_vle_offset, Some(0));

        // Verify 3-word read-back parser: (irq_status, avc_status, vle_length_bits).
        let mut rb = [0u8; 12];
        rb[0..4].copy_from_slice(&0x1u32.to_le_bytes());
        rb[4..8].copy_from_slice(&0x3u32.to_le_bytes());
        rb[8..12].copy_from_slice(&1280u32.to_le_bytes());
        assert_eq!(parse_read_back(&rb).unwrap(), (1, 3, 1280));
        assert!(parse_read_back(&rb[..8]).is_err());

        // Unaligned offset rejected.
        let bad = VeJobSpec {
            vle: VeBuffer {
                buffer: 1,
                offset: 16,
                length: 4096,
            },
            ..spec
        };
        assert!(build_h264_work(&bad, &mut buf).is_err());

        // Verify every `PUT_BITS` stream across representative QPs emits an exact Annex-B IDR
        // start code (bit 31 = 1), NAL header `0x65` (bit 31 = 0), and slice_header() matching
        // `styx_h264::SHAPE` AND the software encoder's exact IDR prefix bits.
        fn replay_put_bits(writes: &[(u32, u32)]) -> (Vec<u8>, usize, Vec<(bool, u32, u32)>) {
            let mut param = 0u32;
            let mut basic = 0u32;
            let mut out = Vec::new();
            let mut acc = 0u8;
            let mut fill = 0u32;
            let mut zeros = 0usize;
            let mut emitted_bits = 0usize;
            let mut events = Vec::new();
            let mut push_byte = |b: u8, no_epb: bool| {
                if !no_epb && zeros >= 2 && b <= 3 {
                    out.push(3);
                    zeros = 0;
                }
                out.push(b);
                zeros = if b == 0 { zeros + 1 } else { 0 };
            };
            for &(reg, val) in writes {
                match reg {
                    VE_AVC_PARAM => param = val,
                    VE_AVC_BASIC_BITS => basic = val,
                    VE_AVC_TRIGGER => {
                        let nbits = (val >> 8) & 0x1f;
                        let no_epb = (param & VE_AVC_PARAM_NO_EPB) != 0;
                        events.push((no_epb, basic, nbits));
                        for i in (0..nbits).rev() {
                            let bit = ((basic >> i) & 1) as u8;
                            acc = (acc << 1) | bit;
                            fill += 1;
                            emitted_bits += 1;
                            if fill == 8 {
                                push_byte(acc, no_epb);
                                acc = 0;
                                fill = 0;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if fill != 0 {
                acc <<= 8 - fill;
                push_byte(acc, (param & VE_AVC_PARAM_NO_EPB) != 0);
            }
            (out, emitted_bits, events)
        }

        for qp in [0u8, 26, 28, 51] {
            let s = VeJobSpec { qp, ..spec };
            let used = build_h264_work(&s, &mut buf).expect("build work for qp");
            let parsed = Work::parse(&buf[..used]).expect("parse");
            let (_, wbytes) = parsed.items().next().expect("writes");
            let writes: Vec<(u32, u32)> = wbytes
                .chunks_exact(8)
                .map(|c| {
                    (
                        u32::from_le_bytes(c[0..4].try_into().unwrap()),
                        u32::from_le_bytes(c[4..8].try_into().unwrap()),
                    )
                })
                .collect();
            let (idr_bytes, emitted_bits, events) = replay_put_bits(&writes);
            // First 2 PUT_BITS calls emit 00 00 00 01 with NO_EPB = true.
            assert_eq!(&idr_bytes[..5], &[0, 0, 0, 1, IDR_NAL_HEADER]);
            assert!(events[0].0 && events[1].0, "start code must set bit 31 = 1");
            assert!(!events[2].0, "NAL header 0x65 must clear bit 31 = 0");
            assert_eq!((events[2].1, events[2].2), (u32::from(IDR_NAL_HEADER), 8));

            let idr_hdr = parse_idr_slice_header(&idr_bytes).expect("parse IDR slice header");
            assert_eq!(idr_hdr.first_mb_in_slice, 0);
            assert_eq!(idr_hdr.slice_type, 7);
            assert_eq!(idr_hdr.pps_id, 0);
            assert_eq!(idr_hdr.frame_num, 0);
            assert_eq!(idr_hdr.idr_pic_id, 0);
            assert!(!idr_hdr.no_output_of_prior_pics);
            assert!(!idr_hdr.long_term_reference);
            assert_eq!(idr_hdr.slice_qp_delta, i32::from(qp) - 26);
            assert_eq!(idr_hdr.disable_deblocking_filter_idc, 1);

            // Compare bit-for-bit against `styx_h264::StyxH264`'s real IDR output prefix.
            let mut sets = ParameterSets::new();
            let sps_pps = sets.write(64, 48).expect("sps/pps");
            let mut full = Vec::with_capacity(sps_pps.len() + idr_bytes.len());
            full.extend_from_slice(sps_pps);
            full.extend_from_slice(&idr_bytes);
            let validated = validate_idr_annexb(&full).expect("validate full annexb");
            assert_eq!(validated.nal_headers, vec![0x67, 0x68, 0x65]);
            assert_eq!(validated.idr, idr_hdr);

            // Cross-check the generated SPS/PPS/IDR bytes with `crate::h264`'s full ITU-T parser.
            let nals: Vec<_> = crate::h264::nal_units(&full).collect();
            assert_eq!(nals.len(), 3);
            let sps_rbsp = unescape_rbsp(nals[0].raw).expect("sps rbsp");
            let pps_rbsp = unescape_rbsp(nals[1].raw).expect("pps rbsp");
            let idr_rbsp = unescape_rbsp(nals[2].raw).expect("idr rbsp");
            let full_sps = crate::h264::parse_sps(&sps_rbsp).expect("h264::parse_sps");
            let full_pps = crate::h264::parse_pps(&pps_rbsp, |_| Some(full_sps.chroma_format_idc))
                .expect("h264::parse_pps");
            let full_hdr = crate::h264::parse_slice_header(
                &idr_rbsp,
                nals[2].unit_type,
                nals[2].nal_ref_idc,
                &full_sps,
                &full_pps,
            )
            .expect("h264::parse_slice_header");
            assert!(full_hdr.is_idr());
            assert_eq!(full_hdr.kind, crate::h264::SliceKind::I);
            assert_eq!(full_hdr.frame_num, 0);
            assert_eq!(full_hdr.idr_pic_id, 0);
            assert_eq!(full_hdr.pps_id, 0);
            assert_eq!(full_hdr.qp_delta, i32::from(qp) - 26);
            assert_eq!(full_hdr.disable_deblocking_filter_idc, 1);
            assert_eq!(full_hdr.data_bit_offset, emitted_bits - 32);

            let mut sw = StyxH264::new(qp, 30);
            let y = vec![128u8; 64 * 48];
            let uv = vec![128u8; 64 * 24];
            let mut sw_out = Vec::new();
            sw.encode(
                &StyxH264Input::Nv12 {
                    y: &y,
                    uv: &uv,
                    width: 64,
                    height: 48,
                    y_stride: 64,
                    uv_stride: 64,
                },
                &mut sw_out,
            )
            .expect("sw encode");
            let sw_idr_at = sw_out
                .windows(5)
                .position(|w| w == [0, 0, 0, 1, IDR_NAL_HEADER])
                .expect("sw IDR");
            let sw_idr = &sw_out[sw_idr_at..];
            let full_bytes = emitted_bits / 8;
            assert_eq!(
                &idr_bytes[..full_bytes],
                &sw_idr[..full_bytes],
                "qp={qp} whole bytes mismatch vs styx-h264"
            );
            let rem = emitted_bits % 8;
            if rem != 0 {
                let mask = 0xffu8 << (8 - rem);
                assert_eq!(
                    idr_bytes[full_bytes] & mask,
                    sw_idr[full_bytes] & mask,
                    "qp={qp} trailing {rem} bits mismatch vs styx-h264"
                );
            }
        }

        // Verify `validate_idr_annexb` rejects missing SPS/PPS/IDR or malformed framing.
        assert!(validate_idr_annexb(&[0, 0, 0, 1, 0x65, 0x88]).is_err());
        assert!(validate_idr_annexb(&[1, 2, 3, 4]).is_err());

        // Remaining board verification items explicitly documented.
        assert!(!MISSING.is_empty());
    }

    struct MockVeSession {
        fail: bool,
        vle_bits: u32,
        seen_read_offsets: Option<(u32, u32)>,
        seen_vle_offset: Option<u32>,
        seen_motion_est: Option<u32>,
    }

    impl Session for MockVeSession {
        fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
            Err(CodecError::Rejected("expected run_reading".into()))
        }

        fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
            if self.fail {
                return Err(CodecError::Failed("simulated VE timeout".into()));
            }
            let parsed = Work::parse(work).expect("valid work");
            for (tag, bytes) in parsed.items() {
                if tag == TAG_WRITES {
                    for c in bytes.chunks_exact(8) {
                        let reg = u32::from_le_bytes(c[0..4].try_into().unwrap());
                        let val = u32::from_le_bytes(c[4..8].try_into().unwrap());
                        if reg == VE_AVC_VLE_OFFSET {
                            self.seen_vle_offset = Some(val);
                        }
                        if reg == VE_AVC_MOTION_EST {
                            self.seen_motion_est = Some(val);
                        }
                    }
                }
                if tag == TAG_READ_OFFSETS && bytes.len() == 8 {
                    let a = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
                    let b = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
                    self.seen_read_offsets = Some((a, b));
                }
            }
            assert_eq!(self.seen_vle_offset, Some(0), "must use vle_offset_bits = 0");
            assert_eq!(self.seen_motion_est, Some(VE_MOTION_EST_DEFAULT));
            assert_eq!(self.seen_read_offsets, Some((VE_AVC_STATUS, VE_AVC_VLE_LENGTH)));
            read_back[0..4].copy_from_slice(&1u32.to_le_bytes());
            read_back[4..8].copy_from_slice(&1u32.to_le_bytes());
            read_back[8..12].copy_from_slice(&self.vle_bits.to_le_bytes());
            Ok(12)
        }
    }

    #[test]
    fn encoder_emits_sps_pps_plus_hw_slice_and_falls_back_on_error() {
        use styx_frame::{BufferSize, FramePool, packed_layouts};

        let (w, h) = (64u32, 48u32);
        let scratch = scratch_layout(w, h).expect("scratch");
        let in_luma = (w * h) as usize;
        let chroma_off = align_ve(in_luma);
        let in_chroma = (w * h / 2) as usize;
        let in_layouts = Layouts::new(&[
            PlaneLayout::new(0, w as usize, in_luma),
            PlaneLayout::new(chroma_off, w as usize, in_chroma),
        ])
        .expect("aligned nv12 layouts");
        let out_room = 16 * 1024usize;
        let pool: FramePool<()> =
            FramePool::host(2, BufferSize::new((chroma_off + in_chroma).max(out_room), 0))
                .expect("pool");
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            styx_format::Resolution::new(w, h).expect("res"),
        );
        let in_lease = pool
            .acquire_at(0, FrameEntry::new(1, 0, fmt, in_layouts))
            .expect("in lease");
        let out_layouts = Layouts::new(&[PlaneLayout::new(0, out_room, out_room)]).expect("out");
        let mut out_lease = pool
            .acquire_at(1, FrameEntry::new(2, 0, fmt, out_layouts))
            .expect("out lease");

        // Pre-seed VLE buffer offset 0 with a valid 15-byte IDR NAL (simulating HW DMA output).
        let fake_idr: [u8; 15] = [
            0, 0, 0, 1, IDR_NAL_HEADER, 0x88, 0x84, 0x21, 0xa0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
        ];
        out_lease.write().expect("write").plane(0).expect("p0").data[..fake_idr.len()]
            .copy_from_slice(&fake_idr);

        // 1. Hardware success path.
        let mut enc = A733VeH264Encoder::new(
            || {
                Ok(Box::new(MockVeSession {
                    fail: false,
                    vle_bits: 120,
                    seen_read_offsets: None,
                    seen_vle_offset: None,
                    seen_motion_est: None,
                }))
            },
            Some((2, scratch.total_bytes)),
            28,
            500,
            true,
        )
        .expect("encoder");
        enc.encode(&in_lease, &mut out_lease).expect("hw encode");
        assert_eq!(enc.counts(), (1, 0));
        assert_eq!(enc.last_status(), Some((1, 1, 120)));
        assert!(enc.last_fallback().is_none());
        let out_bytes = out_lease.read().expect("read").plane(0).expect("p0").data.to_vec();
        let mut sets = ParameterSets::new();
        let hdr_len = sets.write(w as usize, h as usize).unwrap().len();
        assert_eq!(out_lease.entry().layouts[0].len, hdr_len + fake_idr.len());
        assert_eq!(&out_bytes[..5], &[0, 0, 0, 1, 0x67]); // SPS
        assert!(out_bytes.windows(5).any(|w| w == [0, 0, 0, 1, 0x68])); // PPS
        assert_eq!(&out_bytes[hdr_len..hdr_len + fake_idr.len()], &fake_idr);
        let parsed_au =
            validate_idr_annexb(&out_bytes[..hdr_len + fake_idr.len()]).expect("valid IDR AU");
        assert_eq!(parsed_au.nal_headers, vec![0x67, 0x68, 0x65]);

        // 2. Hardware failure path transparently falls back to styx-h264.
        let packed = packed_layouts(FourCc::NV12, w, h, None, None).expect("packed");
        drop(in_lease);
        drop(out_lease);
        let in_lease = pool
            .acquire_at(0, FrameEntry::new(3, 0, fmt, packed))
            .expect("in lease 2");
        let mut out_lease = pool
            .acquire_at(1, FrameEntry::new(4, 0, fmt, out_layouts))
            .expect("out lease 2");
        let mut enc_fb = A733VeH264Encoder::new(
            || {
                Ok(Box::new(MockVeSession {
                    fail: true,
                    vle_bits: 0,
                    seen_read_offsets: None,
                    seen_vle_offset: None,
                    seen_motion_est: None,
                }))
            },
            Some((2, scratch.total_bytes)),
            28,
            500,
            true,
        )
        .expect("encoder fb");
        enc_fb
            .encode(&in_lease, &mut out_lease)
            .expect("sw fallback encode");
        assert_eq!(enc_fb.counts(), (0, 1));
        assert!(enc_fb.last_fallback().is_some());
        let fb_bytes = out_lease.read().expect("read").plane(0).expect("p0").data.to_vec();
        let fb_len = out_lease.entry().layouts[0].len;
        let parsed_fb = validate_idr_annexb(&fb_bytes[..fb_len]).expect("valid fallback IDR AU");
        assert_eq!(parsed_fb.nal_headers, vec![0x67, 0x68, 0x65]);
        assert!(fb_bytes.len() > hdr_len);

        // 3. Hardware failure with fallback_sw = false returns the exact error.
        let mut enc_strict = A733VeH264Encoder::new(
            || {
                Ok(Box::new(MockVeSession {
                    fail: true,
                    vle_bits: 0,
                    seen_read_offsets: None,
                    seen_vle_offset: None,
                    seen_motion_est: None,
                }))
            },
            Some((2, scratch.total_bytes)),
            28,
            500,
            false,
        )
        .expect("strict encoder");
        assert!(enc_strict.encode(&in_lease, &mut out_lease).is_err());
    }

    #[test]
    fn consecutive_idrs_toggle_idr_pic_id_zero_and_one() {
        use std::sync::{Arc, Mutex};
        use styx_frame::{BufferSize, FramePool};

        fn replay_idr_pic_id(work: &[u8]) -> u32 {
            let parsed = Work::parse(work).expect("valid work");
            let (_, wbytes) = parsed
                .items()
                .find(|(tag, _)| *tag == TAG_WRITES)
                .expect("writes");
            let mut param = 0u32;
            let mut basic = 0u32;
            let mut out = Vec::new();
            let mut acc = 0u8;
            let mut fill = 0u32;
            let mut zeros = 0usize;
            for c in wbytes.chunks_exact(8) {
                let reg = u32::from_le_bytes(c[0..4].try_into().unwrap());
                let val = u32::from_le_bytes(c[4..8].try_into().unwrap());
                match reg {
                    VE_AVC_PARAM => param = val,
                    VE_AVC_BASIC_BITS => basic = val,
                    VE_AVC_TRIGGER if (val & 0xf) == 1 => {
                        let no_epb = (param & VE_AVC_PARAM_NO_EPB) != 0;
                        let nbits = (val >> 8) & 0x1f;
                        for shift in (0..nbits).rev() {
                            let bit = ((basic >> shift) & 1) as u8;
                            acc = (acc << 1) | bit;
                            fill += 1;
                            if fill == 8 {
                                if !no_epb && zeros >= 2 && acc <= 3 {
                                    out.push(3);
                                    zeros = 0;
                                }
                                out.push(acc);
                                zeros = if acc == 0 { zeros + 1 } else { 0 };
                                acc = 0;
                                fill = 0;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if fill > 0 {
                out.push(acc << (8 - fill));
            }
            parse_idr_slice_header(&out)
                .expect("parse IDR slice header")
                .idr_pic_id
        }

        struct RecordingSession {
            seen: Arc<Mutex<Vec<u32>>>,
            vle_bits: u32,
        }

        impl Session for RecordingSession {
            fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
                Err(CodecError::Rejected("expected run_reading".into()))
            }

            fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
                self.seen.lock().unwrap().push(replay_idr_pic_id(work));
                read_back[0..4].copy_from_slice(&1u32.to_le_bytes());
                read_back[4..8].copy_from_slice(&1u32.to_le_bytes());
                read_back[8..12].copy_from_slice(&self.vle_bits.to_le_bytes());
                Ok(12)
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let (w, h) = (64u32, 48u32);
        let scratch = scratch_layout(w, h).expect("scratch");
        let in_luma = (w * h) as usize;
        let chroma_off = align_ve(in_luma);
        let in_chroma = (w * h / 2) as usize;
        let out_room = 16 * 1024usize;
        let pool: FramePool<()> =
            FramePool::host(2, BufferSize::new((chroma_off + in_chroma).max(out_room), 0))
                .expect("pool");
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            styx_format::Resolution::new(w, h).expect("res"),
        );
        let in_layouts = Layouts::new(&[
            PlaneLayout::new(0, w as usize, in_luma),
            PlaneLayout::new(chroma_off, w as usize, in_chroma),
        ])
        .expect("in layouts");
        let out_layouts = Layouts::new(&[PlaneLayout::new(0, out_room, out_room)]).expect("out");
        let in_lease = pool
            .acquire_at(0, FrameEntry::new(1, 0, fmt, in_layouts))
            .expect("in lease");
        let fake_idr: [u8; 15] = [
            0, 0, 0, 1, IDR_NAL_HEADER, 0x88, 0x84, 0x21, 0xa0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
        ];
        let mut enc = A733VeH264Encoder::new(
            move || {
                Ok(Box::new(RecordingSession {
                    seen: seen_clone.clone(),
                    vle_bits: 120,
                }))
            },
            Some((2, scratch.total_bytes)),
            28,
            500,
            false,
        )
        .expect("encoder");
        for i in 0..3u64 {
            let mut out_lease = pool
                .acquire_at(1, FrameEntry::new(2 + i, 0, fmt, out_layouts))
                .expect("out lease");
            out_lease.write().expect("write").plane(0).expect("p0").data[..fake_idr.len()]
                .copy_from_slice(&fake_idr);
            enc.encode(&in_lease, &mut out_lease).expect("hw encode");
        }
        assert_eq!(*seen.lock().unwrap(), vec![0, 1, 0]);
    }

    #[test]
    fn p_slice_header_put_bits_ping_pong_swap_and_rate_control() {
        use std::sync::{Arc, Mutex};
        use styx_frame::{BufferSize, FramePool};

        fn replay_nal(work: &[u8]) -> (Vec<u8>, u32) {
            let parsed = Work::parse(work).expect("valid work");
            let (_, wbytes) = parsed
                .items()
                .find(|(tag, _)| *tag == TAG_WRITES)
                .expect("writes");
            let mut param = 0u32;
            let mut basic = 0u32;
            let mut final_param = 0u32;
            let mut out = Vec::new();
            let mut acc = 0u8;
            let mut fill = 0u32;
            let mut zeros = 0usize;
            for c in wbytes.chunks_exact(8) {
                let reg = u32::from_le_bytes(c[0..4].try_into().unwrap());
                let val = u32::from_le_bytes(c[4..8].try_into().unwrap());
                match reg {
                    VE_AVC_PARAM => {
                        param = val;
                        final_param = val;
                    }
                    VE_AVC_BASIC_BITS => basic = val,
                    VE_AVC_TRIGGER if (val & 0xf) == 1 => {
                        let no_epb = (param & VE_AVC_PARAM_NO_EPB) != 0;
                        let nbits = (val >> 8) & 0x1f;
                        for shift in (0..nbits).rev() {
                            let bit = ((basic >> shift) & 1) as u8;
                            acc = (acc << 1) | bit;
                            fill += 1;
                            if fill == 8 {
                                if !no_epb && zeros >= 2 && acc <= 3 {
                                    out.push(3);
                                    zeros = 0;
                                }
                                out.push(acc);
                                zeros = if acc == 0 { zeros + 1 } else { 0 };
                                acc = 0;
                                fill = 0;
                            }
                        }
                    }
                    _ => {}
                }
            }
            if fill > 0 {
                out.push(acc << (8 - fill));
            }
            (out, final_param)
        }

        #[derive(Default)]
        struct SeenJob {
            ref_luma: u32,
            rec_luma: u32,
            avc_param: u32,
            nal: Vec<u8>,
        }
        struct RecordingSession {
            log: Arc<Mutex<Vec<SeenJob>>>,
            vle_bits: u32,
        }
        impl Session for RecordingSession {
            fn run(&mut self, _work: &[u8]) -> Result<u32, CodecError> {
                Err(CodecError::Rejected("expected run_reading".into()))
            }
            fn run_reading(&mut self, work: &[u8], read_back: &mut [u8]) -> Result<u32, CodecError> {
                let parsed = Work::parse(work).expect("parse");
                let refs: Vec<_> = parsed.refs().collect();
                let (nal, avc_param) = replay_nal(work);
                self.log.lock().unwrap().push(SeenJob {
                    ref_luma: refs[3].offset,
                    rec_luma: refs[6].offset,
                    avc_param,
                    nal,
                });
                read_back[0..4].copy_from_slice(&1u32.to_le_bytes());
                read_back[4..8].copy_from_slice(&1u32.to_le_bytes());
                read_back[8..12].copy_from_slice(&self.vle_bits.to_le_bytes());
                Ok(12)
            }
        }

        let (w, h) = (64u32, 48u32);
        let scratch = scratch_layout(w, h).expect("scratch");
        let in_luma = (w * h) as usize;
        let chroma_off = align_ve(in_luma);
        let in_chroma = (w * h / 2) as usize;
        let out_room = 16 * 1024usize;
        let pool: FramePool<()> =
            FramePool::host(2, BufferSize::new((chroma_off + in_chroma).max(out_room), 0))
                .expect("pool");
        let fmt = MediaFormat::with_defaults(
            FourCc::NV12,
            styx_format::Resolution::new(w, h).expect("res"),
        );
        let in_layouts = Layouts::new(&[
            PlaneLayout::new(0, w as usize, in_luma),
            PlaneLayout::new(chroma_off, w as usize, in_chroma),
        ])
        .expect("in layouts");
        let out_layouts = Layouts::new(&[PlaneLayout::new(0, out_room, out_room)]).expect("out");
        let in_lease = pool
            .acquire_at(0, FrameEntry::new(1, 0, fmt, in_layouts))
            .expect("in lease");

        let log = Arc::new(Mutex::new(Vec::new()));
        let log_clone = log.clone();
        let target = RateTarget {
            bits_per_second: 120_000, // 4000 bits/frame @ 30 fps
            fps: 30.0,
        };
        let mut enc = A733VeH264Encoder::new(
            move || {
                Ok(Box::new(RecordingSession {
                    log: log_clone.clone(),
                    vle_bits: 16_000, // intentionally oversized to push QP up
                }))
            },
            Some((2, scratch.total_bytes)),
            26,
            500,
            false,
        )
        .expect("encoder")
        .with_gop(3)
        .with_rate_control(target);

        let fake_nal: [u8; 10] = [0, 0, 0, 1, P_NAL_HEADER, 0x9a, 0x22, 0x33, 0x44, 0x55];
        let mut qps = Vec::new();
        for i in 0..4u64 {
            let mut out_lease = pool
                .acquire_at(1, FrameEntry::new(2 + i, 0, fmt, out_layouts))
                .expect("out lease");
            out_lease.write().unwrap().plane(0).unwrap().data[..fake_nal.len()]
                .copy_from_slice(&fake_nal);
            enc.encode(&in_lease, &mut out_lease).expect("encode");
            qps.push(enc.last_qp());
            assert_eq!(enc.last_frame_is_idr(), i % 3 == 0);
        }

        let jobs = log.lock().unwrap();
        assert_eq!(jobs.len(), 4);
        // Frame 0 (IDR): normal slots (3=ref, 6=rec), P_SLICE bit clear.
        assert_eq!(jobs[0].ref_luma, scratch.ref_luma.offset);
        assert_eq!(jobs[0].rec_luma, scratch.rec_luma.offset);
        assert_eq!(jobs[0].avc_param & VE_AVC_PARAM_P_SLICE, 0);
        assert_eq!(jobs[0].nal[4], IDR_NAL_HEADER);
        // Frame 1 (P): swapped slots (3=rec, 6=ref), P_SLICE bit set, frame_num=1.
        assert_eq!(jobs[1].ref_luma, scratch.rec_luma.offset);
        assert_eq!(jobs[1].rec_luma, scratch.ref_luma.offset);
        assert_ne!(jobs[1].avc_param & VE_AVC_PARAM_P_SLICE, 0);
        assert_eq!(jobs[1].nal[4], P_NAL_HEADER);
        let p1 = parse_p_slice_header(&jobs[1].nal).expect("parse P1");
        assert_eq!(p1.slice_type, 5);
        assert_eq!(p1.frame_num, 1);
        assert_eq!(p1.disable_deblocking_filter_idc, 1);
        assert_eq!(p1.slice_qp_delta, i32::from(qps[1]) - 26);
        // Frame 2 (P): swapped back (3=ref, 6=rec), frame_num=2.
        assert_eq!(jobs[2].ref_luma, scratch.ref_luma.offset);
        assert_eq!(jobs[2].rec_luma, scratch.rec_luma.offset);
        let p2 = parse_p_slice_header(&jobs[2].nal).expect("parse P2");
        assert_eq!(p2.frame_num, 2);
        // Frame 3 (IDR): swapped (3=rec, 6=ref), idr_pic_id=1.
        assert_eq!(jobs[3].ref_luma, scratch.rec_luma.offset);
        assert_eq!(jobs[3].rec_luma, scratch.ref_luma.offset);
        assert_eq!(jobs[3].avc_param & VE_AVC_PARAM_P_SLICE, 0);
        let idr3 = parse_idr_slice_header(&jobs[3].nal).expect("parse IDR3");
        assert_eq!(idr3.idr_pic_id, 1);
        // Oversized frames push RateControl QP higher.
        assert!(qps[3] > qps[0], "expected RC QP increase, got {qps:?}");
        assert!(enc.rate_control().unwrap().excess_bits() > 0.0);

        // Cross-check P-slice header against `crate::h264::parse_slice_header`.
        let mut sets = ParameterSets::new();
        let sps_pps = sets.write(w as usize, h as usize).unwrap();
        let mut full = Vec::new();
        full.extend_from_slice(sps_pps);
        full.extend_from_slice(&jobs[1].nal);
        let nals: Vec<_> = crate::h264::nal_units(&full).collect();
        let sps = crate::h264::parse_sps(&unescape_rbsp(nals[0].raw).unwrap()).unwrap();
        let pps = crate::h264::parse_pps(&unescape_rbsp(nals[1].raw).unwrap(), |_| {
            Some(sps.chroma_format_idc)
        })
        .unwrap();
        let hdr = crate::h264::parse_slice_header(
            &unescape_rbsp(nals[2].raw).unwrap(),
            nals[2].unit_type,
            nals[2].nal_ref_idc,
            &sps,
            &pps,
        )
        .expect("h264::parse_slice_header P");
        assert!(!hdr.is_idr());
        assert_eq!(hdr.kind, crate::h264::SliceKind::P);
        assert_eq!(hdr.frame_num, 1);
        assert_eq!(hdr.pps_id, 0);
        assert_eq!(hdr.qp_delta, i32::from(qps[1]) - 26);
        assert_eq!(hdr.disable_deblocking_filter_idc, 1);
    }
}
