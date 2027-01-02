//! ABI-exact V4L2 stateless VP9 control definitions and zero-`unsafe` serializers matching
//! `Lemnos/backends/linux-sys/src/v4l2/vp9.rs` (`linux/v4l2-controls.h`).

use core::mem::{align_of, offset_of, size_of};

/// `V4L2_CID_STATELESS_VP9_FRAME`.
pub const CID_FRAME: u32 = 0x00a4_0a2c;
/// `V4L2_CID_STATELESS_VP9_COMPRESSED_HDR`.
pub const CID_COMPRESSED_HDR: u32 = 0x00a4_0a2d;

/// `V4L2_PIX_FMT_VP9_FRAME` (`VP9F`).
pub const PIX_FMT_VP9_FRAME: u32 = u32::from_le_bytes(*b"VP9F");

pub const PROFILE_MAX: u8 = 3;
pub const NUM_FRAME_CTX: usize = 4;

pub const FRAME_BYTES: usize = 168;
pub const COMPRESSED_HDR_BYTES: usize = 2040;

/// `V4L2_VP9_SEGMENTATION_FLAG_*`.
pub mod segmentation_flags {
    pub const ENABLED: u8 = 0x01;
    pub const UPDATE_MAP: u8 = 0x02;
    pub const TEMPORAL_UPDATE: u8 = 0x04;
    pub const UPDATE_DATA: u8 = 0x08;
    pub const ABS_OR_DELTA_UPDATE: u8 = 0x10;
}

/// `V4L2_VP9_LOOP_FILTER_FLAG_*`.
pub mod loop_filter_flags {
    pub const DELTA_ENABLED: u8 = 0x01;
    pub const DELTA_UPDATE: u8 = 0x02;
}

/// `V4L2_VP9_SEG_LVL_*`.
pub mod seg_lvl {
    pub const ALT_Q: usize = 0;
    pub const ALT_L: usize = 1;
    pub const REF_FRAME: usize = 2;
    pub const SKIP: usize = 3;
    pub const MAX: usize = 4;
}

/// `V4L2_VP9_FRAME_FLAG_*`.
pub mod frame_flags {
    pub const KEY_FRAME: u32 = 0x001;
    pub const SHOW_FRAME: u32 = 0x002;
    pub const ERROR_RESILIENT: u32 = 0x004;
    pub const INTRA_ONLY: u32 = 0x008;
    pub const ALLOW_HIGH_PREC_MV: u32 = 0x010;
    pub const REFRESH_FRAME_CTX: u32 = 0x020;
    pub const PARALLEL_DEC_MODE: u32 = 0x040;
    pub const X_SUBSAMPLING: u32 = 0x080;
    pub const Y_SUBSAMPLING: u32 = 0x100;
    pub const COLOR_RANGE_FULL_SWING: u32 = 0x200;
}

/// `V4L2_VP9_SIGN_BIAS_*`.
pub mod sign_bias {
    pub const LAST: u8 = 0x1;
    pub const GOLDEN: u8 = 0x2;
    pub const ALT: u8 = 0x4;
}

/// `V4L2_VP9_RESET_FRAME_CTX_*`.
pub mod reset_frame_ctx {
    pub const NONE: u8 = 0;
    pub const SPEC: u8 = 1;
    pub const ALL: u8 = 2;
}

/// `V4L2_VP9_INTERP_FILTER_*`.
pub mod interp_filter {
    pub const EIGHTTAP: u8 = 0;
    pub const EIGHTTAP_SMOOTH: u8 = 1;
    pub const EIGHTTAP_SHARP: u8 = 2;
    pub const BILINEAR: u8 = 3;
    pub const SWITCHABLE: u8 = 4;
}

/// `V4L2_VP9_REFERENCE_MODE_*`.
pub mod reference_mode {
    pub const SINGLE_REFERENCE: u8 = 0;
    pub const COMPOUND_REFERENCE: u8 = 1;
    pub const SELECT: u8 = 2;
}

/// `V4L2_VP9_TX_MODE_*`.
pub mod tx_mode {
    pub const ONLY_4X4: u8 = 0;
    pub const ALLOW_8X8: u8 = 1;
    pub const ALLOW_16X16: u8 = 2;
    pub const ALLOW_32X32: u8 = 3;
    pub const SELECT: u8 = 4;
}

#[inline]
fn put_u8(out: &mut [u8], off: &mut usize, v: u8) {
    out[*off] = v;
    *off += 1;
}

#[inline]
fn put_i8(out: &mut [u8], off: &mut usize, v: i8) {
    out[*off] = v as u8;
    *off += 1;
}

#[inline]
fn put_u8s(out: &mut [u8], off: &mut usize, v: &[u8]) {
    out[*off..*off + v.len()].copy_from_slice(v);
    *off += v.len();
}

#[inline]
fn put_u16(out: &mut [u8], off: &mut usize, v: u16) {
    out[*off..*off + 2].copy_from_slice(&v.to_le_bytes());
    *off += 2;
}

#[inline]
fn put_i16(out: &mut [u8], off: &mut usize, v: i16) {
    out[*off..*off + 2].copy_from_slice(&v.to_le_bytes());
    *off += 2;
}

#[inline]
fn put_u32(out: &mut [u8], off: &mut usize, v: u32) {
    out[*off..*off + 4].copy_from_slice(&v.to_le_bytes());
    *off += 4;
}

#[inline]
fn put_u64(out: &mut [u8], off: &mut usize, v: u64) {
    out[*off..*off + 8].copy_from_slice(&v.to_le_bytes());
    *off += 8;
}

/// `struct v4l2_vp9_loop_filter`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopFilter {
    pub ref_deltas: [i8; 4],
    pub mode_deltas: [i8; 2],
    pub level: u8,
    pub sharpness: u8,
    pub flags: u8,
    pub reserved: [u8; 7],
}

impl LoopFilter {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        for &v in &self.ref_deltas {
            put_i8(out, off, v);
        }
        for &v in &self.mode_deltas {
            put_i8(out, off, v);
        }
        put_u8(out, off, self.level);
        put_u8(out, off, self.sharpness);
        put_u8(out, off, self.flags);
        put_u8s(out, off, &self.reserved);
    }
}

/// `struct v4l2_vp9_quantization`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quantization {
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_uv_dc: i8,
    pub delta_q_uv_ac: i8,
    pub reserved: [u8; 4],
}

impl Quantization {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8(out, off, self.base_q_idx);
        put_i8(out, off, self.delta_q_y_dc);
        put_i8(out, off, self.delta_q_uv_dc);
        put_i8(out, off, self.delta_q_uv_ac);
        put_u8s(out, off, &self.reserved);
    }
}

/// `struct v4l2_vp9_segmentation`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segmentation {
    pub feature_data: [[i16; 4]; 8],
    pub feature_enabled: [u8; 8],
    pub tree_probs: [u8; 7],
    pub pred_probs: [u8; 3],
    pub flags: u8,
    pub reserved: [u8; 5],
}

impl Segmentation {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        for row in &self.feature_data {
            for &v in row {
                put_i16(out, off, v);
            }
        }
        put_u8s(out, off, &self.feature_enabled);
        put_u8s(out, off, &self.tree_probs);
        put_u8s(out, off, &self.pred_probs);
        put_u8(out, off, self.flags);
        put_u8s(out, off, &self.reserved);
    }
}

/// `struct v4l2_ctrl_vp9_frame`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    pub lf: LoopFilter,
    pub quant: Quantization,
    pub seg: Segmentation,
    pub flags: u32,
    pub compressed_header_size: u16,
    pub uncompressed_header_size: u16,
    pub frame_width_minus_1: u16,
    pub frame_height_minus_1: u16,
    pub render_width_minus_1: u16,
    pub render_height_minus_1: u16,
    pub last_frame_ts: u64,
    pub golden_frame_ts: u64,
    pub alt_frame_ts: u64,
    pub ref_frame_sign_bias: u8,
    pub reset_frame_context: u8,
    pub frame_context_idx: u8,
    pub profile: u8,
    pub bit_depth: u8,
    pub interpolation_filter: u8,
    pub tile_cols_log2: u8,
    pub tile_rows_log2: u8,
    pub reference_mode: u8,
    pub reserved: [u8; 7],
}

impl Frame {
    pub fn to_bytes(&self) -> [u8; FRAME_BYTES] {
        let mut out = [0u8; FRAME_BYTES];
        let mut off = 0;
        self.lf.write_to(&mut out, &mut off);
        self.quant.write_to(&mut out, &mut off);
        self.seg.write_to(&mut out, &mut off);
        put_u32(&mut out, &mut off, self.flags);
        put_u16(&mut out, &mut off, self.compressed_header_size);
        put_u16(&mut out, &mut off, self.uncompressed_header_size);
        put_u16(&mut out, &mut off, self.frame_width_minus_1);
        put_u16(&mut out, &mut off, self.frame_height_minus_1);
        put_u16(&mut out, &mut off, self.render_width_minus_1);
        put_u16(&mut out, &mut off, self.render_height_minus_1);
        put_u64(&mut out, &mut off, self.last_frame_ts);
        put_u64(&mut out, &mut off, self.golden_frame_ts);
        put_u64(&mut out, &mut off, self.alt_frame_ts);
        put_u8(&mut out, &mut off, self.ref_frame_sign_bias);
        put_u8(&mut out, &mut off, self.reset_frame_context);
        put_u8(&mut out, &mut off, self.frame_context_idx);
        put_u8(&mut out, &mut off, self.profile);
        put_u8(&mut out, &mut off, self.bit_depth);
        put_u8(&mut out, &mut off, self.interpolation_filter);
        put_u8(&mut out, &mut off, self.tile_cols_log2);
        put_u8(&mut out, &mut off, self.tile_rows_log2);
        put_u8(&mut out, &mut off, self.reference_mode);
        put_u8s(&mut out, &mut off, &self.reserved);
        debug_assert_eq!(off, FRAME_BYTES);
        out
    }
}

/// `struct v4l2_vp9_mv_probs`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MvProbs {
    pub joint: [u8; 3],
    pub sign: [u8; 2],
    pub classes: [[u8; 10]; 2],
    pub class0_bit: [u8; 2],
    pub bits: [[u8; 10]; 2],
    pub class0_fr: [[[u8; 3]; 2]; 2],
    pub fr: [[u8; 3]; 2],
    pub class0_hp: [u8; 2],
    pub hp: [u8; 2],
}

impl MvProbs {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8s(out, off, &self.joint);
        put_u8s(out, off, &self.sign);
        for row in &self.classes {
            put_u8s(out, off, row);
        }
        put_u8s(out, off, &self.class0_bit);
        for row in &self.bits {
            put_u8s(out, off, row);
        }
        for mat in &self.class0_fr {
            for row in mat {
                put_u8s(out, off, row);
            }
        }
        for row in &self.fr {
            put_u8s(out, off, row);
        }
        put_u8s(out, off, &self.class0_hp);
        put_u8s(out, off, &self.hp);
    }
}

/// `struct v4l2_ctrl_vp9_compressed_hdr`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompressedHdr {
    pub tx_mode: u8,
    pub tx8: [[u8; 1]; 2],
    pub tx16: [[u8; 2]; 2],
    pub tx32: [[u8; 3]; 2],
    pub coef: [[[[[[u8; 3]; 6]; 6]; 2]; 2]; 4],
    pub skip: [u8; 3],
    pub inter_mode: [[u8; 3]; 7],
    pub interp_filter: [[u8; 2]; 4],
    pub is_inter: [u8; 4],
    pub comp_mode: [u8; 5],
    pub single_ref: [[u8; 2]; 5],
    pub comp_ref: [u8; 5],
    pub y_mode: [[u8; 9]; 4],
    pub uv_mode: [[u8; 9]; 10],
    pub partition: [[u8; 3]; 16],
    pub mv: MvProbs,
}

impl Default for CompressedHdr {
    fn default() -> Self {
        Self {
            tx_mode: 0,
            tx8: [[0; 1]; 2],
            tx16: [[0; 2]; 2],
            tx32: [[0; 3]; 2],
            coef: [[[[[[0; 3]; 6]; 6]; 2]; 2]; 4],
            skip: [0; 3],
            inter_mode: [[0; 3]; 7],
            interp_filter: [[0; 2]; 4],
            is_inter: [0; 4],
            comp_mode: [0; 5],
            single_ref: [[0; 2]; 5],
            comp_ref: [0; 5],
            y_mode: [[0; 9]; 4],
            uv_mode: [[0; 9]; 10],
            partition: [[0; 3]; 16],
            mv: MvProbs::default(),
        }
    }
}

impl CompressedHdr {
    pub fn write_bytes(&self, out: &mut [u8; COMPRESSED_HDR_BYTES]) {
        let mut off = 0;
        put_u8(out, &mut off, self.tx_mode);
        for row in &self.tx8 {
            put_u8s(out, &mut off, row);
        }
        for row in &self.tx16 {
            put_u8s(out, &mut off, row);
        }
        for row in &self.tx32 {
            put_u8s(out, &mut off, row);
        }
        for a in &self.coef {
            for b in a {
                for c in b {
                    for d in c {
                        for e in d {
                            put_u8s(out, &mut off, e);
                        }
                    }
                }
            }
        }
        put_u8s(out, &mut off, &self.skip);
        for row in &self.inter_mode {
            put_u8s(out, &mut off, row);
        }
        for row in &self.interp_filter {
            put_u8s(out, &mut off, row);
        }
        put_u8s(out, &mut off, &self.is_inter);
        put_u8s(out, &mut off, &self.comp_mode);
        for row in &self.single_ref {
            put_u8s(out, &mut off, row);
        }
        put_u8s(out, &mut off, &self.comp_ref);
        for row in &self.y_mode {
            put_u8s(out, &mut off, row);
        }
        for row in &self.uv_mode {
            put_u8s(out, &mut off, row);
        }
        for row in &self.partition {
            put_u8s(out, &mut off, row);
        }
        self.mv.write_to(out, &mut off);
        debug_assert_eq!(off, COMPRESSED_HDR_BYTES);
    }

    pub fn to_bytes(&self) -> Box<[u8; COMPRESSED_HDR_BYTES]> {
        let mut out = Box::new([0u8; COMPRESSED_HDR_BYTES]);
        self.write_bytes(&mut out);
        out
    }
}

// Compile-time ABI assertions matching `Lemnos/backends/linux-sys/src/v4l2/vp9.rs`.
const _: () = {
    assert!(size_of::<LoopFilter>() == 16);
    assert!(size_of::<Quantization>() == 8);
    assert!(size_of::<Segmentation>() == 88);

    assert!(size_of::<Frame>() == FRAME_BYTES);
    assert!(align_of::<Frame>() == 8);
    assert!(offset_of!(Frame, quant) == 16);
    assert!(offset_of!(Frame, seg) == 24);
    assert!(offset_of!(Frame, flags) == 112);
    assert!(offset_of!(Frame, compressed_header_size) == 116);
    assert!(offset_of!(Frame, uncompressed_header_size) == 118);
    assert!(offset_of!(Frame, frame_width_minus_1) == 120);
    assert!(offset_of!(Frame, frame_height_minus_1) == 122);
    assert!(offset_of!(Frame, render_width_minus_1) == 124);
    assert!(offset_of!(Frame, render_height_minus_1) == 126);
    assert!(offset_of!(Frame, last_frame_ts) == 128);
    assert!(offset_of!(Frame, golden_frame_ts) == 136);
    assert!(offset_of!(Frame, alt_frame_ts) == 144);
    assert!(offset_of!(Frame, ref_frame_sign_bias) == 152);
    assert!(offset_of!(Frame, reset_frame_context) == 153);
    assert!(offset_of!(Frame, frame_context_idx) == 154);
    assert!(offset_of!(Frame, profile) == 155);
    assert!(offset_of!(Frame, bit_depth) == 156);
    assert!(offset_of!(Frame, interpolation_filter) == 157);
    assert!(offset_of!(Frame, tile_cols_log2) == 158);
    assert!(offset_of!(Frame, tile_rows_log2) == 159);
    assert!(offset_of!(Frame, reference_mode) == 160);

    assert!(size_of::<MvProbs>() == 69);
    assert!(size_of::<CompressedHdr>() == COMPRESSED_HDR_BYTES);
    assert!(offset_of!(CompressedHdr, coef) == 13);
    assert!(offset_of!(CompressedHdr, skip) == 1741);
    assert!(offset_of!(CompressedHdr, y_mode) == 1797);
    assert!(offset_of!(CompressedHdr, uv_mode) == 1833);
    assert!(offset_of!(CompressedHdr, partition) == 1923);
    assert!(offset_of!(CompressedHdr, mv) == 1971);
};
