//! ABI-exact V4L2 stateless AV1 control definitions and zero-`unsafe` serializers matching
//! `Lemnos/backends/linux-sys/src/v4l2/av1.rs` (`linux/v4l2-controls.h`).

use core::mem::{align_of, offset_of, size_of};

/// `V4L2_CID_STATELESS_AV1_SEQUENCE`.
pub const CID_SEQUENCE: u32 = 0x00a4_0af4;
/// `V4L2_CID_STATELESS_AV1_TILE_GROUP_ENTRY`.
pub const CID_TILE_GROUP_ENTRY: u32 = 0x00a4_0af5;
/// `V4L2_CID_STATELESS_AV1_FRAME`.
pub const CID_FRAME: u32 = 0x00a4_0af6;
/// `V4L2_CID_STATELESS_AV1_FILM_GRAIN`.
pub const CID_FILM_GRAIN: u32 = 0x00a4_0af9;

/// `V4L2_PIX_FMT_AV1_FRAME` (`AV1F`).
pub const PIX_FMT_AV1_FRAME: u32 = u32::from_le_bytes(*b"AV1F");

pub const TOTAL_REFS_PER_FRAME: usize = 8;
pub const CDEF_MAX: usize = 8;
pub const NUM_PLANES_MAX: usize = 3;
pub const MAX_SEGMENTS: usize = 8;
pub const MAX_OPERATING_POINTS: usize = 1 << 5;
pub const REFS_PER_FRAME: usize = 7;
pub const MAX_NUM_Y_POINTS: usize = 1 << 4;
pub const MAX_NUM_CB_POINTS: usize = 1 << 4;
pub const MAX_NUM_CR_POINTS: usize = 1 << 4;
pub const AR_COEFFS_SIZE: usize = 25;
pub const MAX_TILE_COLS: usize = 64;
pub const MAX_TILE_ROWS: usize = 64;
pub const MAX_TILE_COUNT: usize = 512;
pub const SEG_LVL_MAX: usize = 8;

pub const SEQUENCE_BYTES: usize = 12;
pub const TILE_GROUP_ENTRY_BYTES: usize = 16;
pub const FRAME_BYTES: usize = 1784;
pub const FILM_GRAIN_BYTES: usize = 194;

/// `V4L2_AV1_SEQUENCE_FLAG_*`.
pub mod sequence_flags {
    pub const STILL_PICTURE: u32 = 0x0000_0001;
    pub const USE_128X128_SUPERBLOCK: u32 = 0x0000_0002;
    pub const ENABLE_FILTER_INTRA: u32 = 0x0000_0004;
    pub const ENABLE_INTRA_EDGE_FILTER: u32 = 0x0000_0008;
    pub const ENABLE_INTERINTRA_COMPOUND: u32 = 0x0000_0010;
    pub const ENABLE_MASKED_COMPOUND: u32 = 0x0000_0020;
    pub const ENABLE_WARPED_MOTION: u32 = 0x0000_0040;
    pub const ENABLE_DUAL_FILTER: u32 = 0x0000_0080;
    pub const ENABLE_ORDER_HINT: u32 = 0x0000_0100;
    pub const ENABLE_JNT_COMP: u32 = 0x0000_0200;
    pub const ENABLE_REF_FRAME_MVS: u32 = 0x0000_0400;
    pub const ENABLE_SUPERRES: u32 = 0x0000_0800;
    pub const ENABLE_CDEF: u32 = 0x0000_1000;
    pub const ENABLE_RESTORATION: u32 = 0x0000_2000;
    pub const MONO_CHROME: u32 = 0x0000_4000;
    pub const COLOR_RANGE: u32 = 0x0000_8000;
    pub const SUBSAMPLING_X: u32 = 0x0001_0000;
    pub const SUBSAMPLING_Y: u32 = 0x0002_0000;
    pub const FILM_GRAIN_PARAMS_PRESENT: u32 = 0x0004_0000;
    pub const SEPARATE_UV_DELTA_Q: u32 = 0x0008_0000;
}

/// `V4L2_AV1_GLOBAL_MOTION_FLAG_*`.
pub mod global_motion_flags {
    pub const IS_GLOBAL: u8 = 0x1;
    pub const IS_ROT_ZOOM: u8 = 0x2;
    pub const IS_TRANSLATION: u8 = 0x4;
}

/// `V4L2_AV1_LOOP_RESTORATION_FLAG_*`.
pub mod loop_restoration_flags {
    pub const USES_LR: u8 = 0x1;
    pub const USES_CHROMA_LR: u8 = 0x2;
}

/// `V4L2_AV1_SEGMENTATION_FLAG_*`.
pub mod segmentation_flags {
    pub const ENABLED: u8 = 0x1;
    pub const UPDATE_MAP: u8 = 0x2;
    pub const TEMPORAL_UPDATE: u8 = 0x4;
    pub const UPDATE_DATA: u8 = 0x8;
    pub const SEG_ID_PRE_SKIP: u8 = 0x10;
}

/// `V4L2_AV1_LOOP_FILTER_FLAG_*`.
pub mod loop_filter_flags {
    pub const DELTA_ENABLED: u8 = 0x1;
    pub const DELTA_UPDATE: u8 = 0x2;
    pub const DELTA_LF_PRESENT: u8 = 0x4;
    pub const DELTA_LF_MULTI: u8 = 0x8;
}

/// `V4L2_AV1_QUANTIZATION_FLAG_*`.
pub mod quantization_flags {
    pub const DIFF_UV_DELTA: u8 = 0x1;
    pub const USING_QMATRIX: u8 = 0x2;
    pub const DELTA_Q_PRESENT: u8 = 0x4;
}

/// `V4L2_AV1_TILE_INFO_FLAG_*`.
pub mod tile_info_flags {
    pub const UNIFORM_TILE_SPACING: u8 = 0x1;
}

/// `V4L2_AV1_FRAME_FLAG_*`.
pub mod frame_flags {
    pub const SHOW_FRAME: u32 = 0x0000_0001;
    pub const SHOWABLE_FRAME: u32 = 0x0000_0002;
    pub const ERROR_RESILIENT_MODE: u32 = 0x0000_0004;
    pub const DISABLE_CDF_UPDATE: u32 = 0x0000_0008;
    pub const ALLOW_SCREEN_CONTENT_TOOLS: u32 = 0x0000_0010;
    pub const FORCE_INTEGER_MV: u32 = 0x0000_0020;
    pub const ALLOW_INTRABC: u32 = 0x0000_0040;
    pub const USE_SUPERRES: u32 = 0x0000_0080;
    pub const ALLOW_HIGH_PRECISION_MV: u32 = 0x0000_0100;
    pub const IS_MOTION_MODE_SWITCHABLE: u32 = 0x0000_0200;
    pub const USE_REF_FRAME_MVS: u32 = 0x0000_0400;
    pub const DISABLE_FRAME_END_UPDATE_CDF: u32 = 0x0000_0800;
    pub const ALLOW_WARPED_MOTION: u32 = 0x0000_1000;
    pub const REFERENCE_SELECT: u32 = 0x0000_2000;
    pub const REDUCED_TX_SET: u32 = 0x0000_4000;
    pub const SKIP_MODE_ALLOWED: u32 = 0x0000_8000;
    pub const SKIP_MODE_PRESENT: u32 = 0x0001_0000;
    pub const FRAME_SIZE_OVERRIDE: u32 = 0x0002_0000;
    pub const BUFFER_REMOVAL_TIME_PRESENT: u32 = 0x0004_0000;
    pub const FRAME_REFS_SHORT_SIGNALING: u32 = 0x0008_0000;
}

/// `V4L2_AV1_FILM_GRAIN_FLAG_*`.
pub mod film_grain_flags {
    pub const APPLY_GRAIN: u8 = 0x1;
    pub const UPDATE_GRAIN: u8 = 0x2;
    pub const CHROMA_SCALING_FROM_LUMA: u8 = 0x4;
    pub const OVERLAP: u8 = 0x8;
    pub const CLIP_TO_RESTRICTED_RANGE: u8 = 0x10;
}

/// `enum v4l2_av1_warp_model`.
pub mod warp_model {
    pub const IDENTITY: u32 = 0;
    pub const TRANSLATION: u32 = 1;
    pub const ROTZOOM: u32 = 2;
    pub const AFFINE: u32 = 3;
}

/// `enum v4l2_av1_reference_frame`.
pub mod reference_frame {
    pub const INTRA_FRAME: u32 = 0;
    pub const LAST_FRAME: u32 = 1;
    pub const LAST2_FRAME: u32 = 2;
    pub const LAST3_FRAME: u32 = 3;
    pub const GOLDEN_FRAME: u32 = 4;
    pub const BWDREF_FRAME: u32 = 5;
    pub const ALTREF2_FRAME: u32 = 6;
    pub const ALTREF_FRAME: u32 = 7;
}

/// `enum v4l2_av1_frame_restoration_type`.
pub mod restoration_type {
    pub const NONE: u32 = 0;
    pub const WIENER: u32 = 1;
    pub const SGRPROJ: u32 = 2;
    pub const SWITCHABLE: u32 = 3;
}

/// `enum v4l2_av1_frame_type`.
pub mod frame_type {
    pub const KEY_FRAME: u32 = 0;
    pub const INTER_FRAME: u32 = 1;
    pub const INTRA_ONLY_FRAME: u32 = 2;
    pub const SWITCH_FRAME: u32 = 3;
}

/// `enum v4l2_av1_interpolation_filter`.
pub mod interpolation_filter {
    pub const EIGHTTAP: u32 = 0;
    pub const EIGHTTAP_SMOOTH: u32 = 1;
    pub const EIGHTTAP_SHARP: u32 = 2;
    pub const BILINEAR: u32 = 3;
    pub const SWITCHABLE: u32 = 4;
}

/// `enum v4l2_av1_tx_mode`.
pub mod tx_mode {
    pub const ONLY_4X4: u32 = 0;
    pub const LARGEST: u32 = 1;
    pub const SELECT: u32 = 2;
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
fn put_i32(out: &mut [u8], off: &mut usize, v: i32) {
    out[*off..*off + 4].copy_from_slice(&v.to_le_bytes());
    *off += 4;
}

#[inline]
fn put_u64(out: &mut [u8], off: &mut usize, v: u64) {
    out[*off..*off + 8].copy_from_slice(&v.to_le_bytes());
    *off += 8;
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

/// `struct v4l2_ctrl_av1_sequence`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sequence {
    pub flags: u32,
    pub seq_profile: u8,
    pub order_hint_bits: u8,
    pub bit_depth: u8,
    pub reserved: u8,
    pub max_frame_width_minus_1: u16,
    pub max_frame_height_minus_1: u16,
}

impl Sequence {
    pub fn to_bytes(self) -> [u8; SEQUENCE_BYTES] {
        let mut out = [0u8; SEQUENCE_BYTES];
        let mut off = 0;
        put_u32(&mut out, &mut off, self.flags);
        put_u8(&mut out, &mut off, self.seq_profile);
        put_u8(&mut out, &mut off, self.order_hint_bits);
        put_u8(&mut out, &mut off, self.bit_depth);
        put_u8(&mut out, &mut off, self.reserved);
        put_u16(&mut out, &mut off, self.max_frame_width_minus_1);
        put_u16(&mut out, &mut off, self.max_frame_height_minus_1);
        debug_assert_eq!(off, SEQUENCE_BYTES);
        out
    }
}

/// `struct v4l2_ctrl_av1_tile_group_entry`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileGroupEntry {
    pub tile_offset: u32,
    pub tile_size: u32,
    pub tile_row: u32,
    pub tile_col: u32,
}

impl TileGroupEntry {
    pub fn to_bytes(self) -> [u8; TILE_GROUP_ENTRY_BYTES] {
        let mut out = [0u8; TILE_GROUP_ENTRY_BYTES];
        let mut off = 0;
        put_u32(&mut out, &mut off, self.tile_offset);
        put_u32(&mut out, &mut off, self.tile_size);
        put_u32(&mut out, &mut off, self.tile_row);
        put_u32(&mut out, &mut off, self.tile_col);
        debug_assert_eq!(off, TILE_GROUP_ENTRY_BYTES);
        out
    }
}

/// `struct v4l2_av1_global_motion`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlobalMotion {
    pub flags: [u8; TOTAL_REFS_PER_FRAME],
    pub r#type: [u32; TOTAL_REFS_PER_FRAME],
    pub params: [[i32; 6]; TOTAL_REFS_PER_FRAME],
    pub invalid: u8,
    pub reserved: [u8; 3],
}

impl GlobalMotion {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8s(out, off, &self.flags);
        for &t in &self.r#type {
            put_u32(out, off, t);
        }
        for row in &self.params {
            for &p in row {
                put_i32(out, off, p);
            }
        }
        put_u8(out, off, self.invalid);
        put_u8s(out, off, &self.reserved);
    }
}

/// `struct v4l2_av1_loop_restoration`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopRestoration {
    pub flags: u8,
    pub lr_unit_shift: u8,
    pub lr_uv_shift: u8,
    pub reserved: u8,
    pub frame_restoration_type: [u32; NUM_PLANES_MAX],
    pub loop_restoration_size: [u32; NUM_PLANES_MAX],
}

impl LoopRestoration {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8(out, off, self.flags);
        put_u8(out, off, self.lr_unit_shift);
        put_u8(out, off, self.lr_uv_shift);
        put_u8(out, off, self.reserved);
        for &v in &self.frame_restoration_type {
            put_u32(out, off, v);
        }
        for &v in &self.loop_restoration_size {
            put_u32(out, off, v);
        }
    }
}

/// `struct v4l2_av1_cdef`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cdef {
    pub damping_minus_3: u8,
    pub bits: u8,
    pub y_pri_strength: [u8; CDEF_MAX],
    pub y_sec_strength: [u8; CDEF_MAX],
    pub uv_pri_strength: [u8; CDEF_MAX],
    pub uv_sec_strength: [u8; CDEF_MAX],
}

impl Cdef {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8(out, off, self.damping_minus_3);
        put_u8(out, off, self.bits);
        put_u8s(out, off, &self.y_pri_strength);
        put_u8s(out, off, &self.y_sec_strength);
        put_u8s(out, off, &self.uv_pri_strength);
        put_u8s(out, off, &self.uv_sec_strength);
    }
}

/// `struct v4l2_av1_segmentation`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Segmentation {
    pub flags: u8,
    pub last_active_seg_id: u8,
    pub feature_enabled: [u8; MAX_SEGMENTS],
    pub feature_data: [[i16; SEG_LVL_MAX]; MAX_SEGMENTS],
}

impl Segmentation {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8(out, off, self.flags);
        put_u8(out, off, self.last_active_seg_id);
        put_u8s(out, off, &self.feature_enabled);
        for row in &self.feature_data {
            for &v in row {
                put_i16(out, off, v);
            }
        }
    }
}

/// `struct v4l2_av1_loop_filter`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopFilter {
    pub flags: u8,
    pub level: [u8; 4],
    pub sharpness: u8,
    pub ref_deltas: [i8; TOTAL_REFS_PER_FRAME],
    pub mode_deltas: [i8; 2],
    pub delta_lf_res: u8,
}

impl LoopFilter {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8(out, off, self.flags);
        put_u8s(out, off, &self.level);
        put_u8(out, off, self.sharpness);
        for &v in &self.ref_deltas {
            put_i8(out, off, v);
        }
        for &v in &self.mode_deltas {
            put_i8(out, off, v);
        }
        put_u8(out, off, self.delta_lf_res);
    }
}

/// `struct v4l2_av1_quantization`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Quantization {
    pub flags: u8,
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_u_dc: i8,
    pub delta_q_u_ac: i8,
    pub delta_q_v_dc: i8,
    pub delta_q_v_ac: i8,
    pub qm_y: u8,
    pub qm_u: u8,
    pub qm_v: u8,
    pub delta_q_res: u8,
}

impl Quantization {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8(out, off, self.flags);
        put_u8(out, off, self.base_q_idx);
        put_i8(out, off, self.delta_q_y_dc);
        put_i8(out, off, self.delta_q_u_dc);
        put_i8(out, off, self.delta_q_u_ac);
        put_i8(out, off, self.delta_q_v_dc);
        put_i8(out, off, self.delta_q_v_ac);
        put_u8(out, off, self.qm_y);
        put_u8(out, off, self.qm_u);
        put_u8(out, off, self.qm_v);
        put_u8(out, off, self.delta_q_res);
    }
}

/// `struct v4l2_av1_tile_info`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileInfo {
    pub flags: u8,
    pub context_update_tile_id: u8,
    pub tile_cols: u8,
    pub tile_rows: u8,
    pub mi_col_starts: [u32; MAX_TILE_COLS + 1],
    pub mi_row_starts: [u32; MAX_TILE_ROWS + 1],
    pub width_in_sbs_minus_1: [u32; MAX_TILE_COLS],
    pub height_in_sbs_minus_1: [u32; MAX_TILE_ROWS],
    pub tile_size_bytes: u8,
    pub reserved: [u8; 3],
}

impl Default for TileInfo {
    fn default() -> Self {
        Self {
            flags: 0,
            context_update_tile_id: 0,
            tile_cols: 0,
            tile_rows: 0,
            mi_col_starts: [0; MAX_TILE_COLS + 1],
            mi_row_starts: [0; MAX_TILE_ROWS + 1],
            width_in_sbs_minus_1: [0; MAX_TILE_COLS],
            height_in_sbs_minus_1: [0; MAX_TILE_ROWS],
            tile_size_bytes: 0,
            reserved: [0; 3],
        }
    }
}

impl TileInfo {
    fn write_to(&self, out: &mut [u8], off: &mut usize) {
        put_u8(out, off, self.flags);
        put_u8(out, off, self.context_update_tile_id);
        put_u8(out, off, self.tile_cols);
        put_u8(out, off, self.tile_rows);
        for &v in &self.mi_col_starts {
            put_u32(out, off, v);
        }
        for &v in &self.mi_row_starts {
            put_u32(out, off, v);
        }
        for &v in &self.width_in_sbs_minus_1 {
            put_u32(out, off, v);
        }
        for &v in &self.height_in_sbs_minus_1 {
            put_u32(out, off, v);
        }
        put_u8(out, off, self.tile_size_bytes);
        put_u8s(out, off, &self.reserved);
    }
}

/// `struct v4l2_ctrl_av1_frame`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    pub tile_info: TileInfo,
    pub quantization: Quantization,
    pub superres_denom: u8,
    pub segmentation: Segmentation,
    pub loop_filter: LoopFilter,
    pub cdef: Cdef,
    pub skip_mode_frame: [u8; 2],
    pub primary_ref_frame: u8,
    pub loop_restoration: LoopRestoration,
    pub global_motion: GlobalMotion,
    pub flags: u32,
    pub frame_type: u32,
    pub order_hint: u32,
    pub upscaled_width: u32,
    pub interpolation_filter: u32,
    pub tx_mode: u32,
    pub frame_width_minus_1: u32,
    pub frame_height_minus_1: u32,
    pub render_width_minus_1: u16,
    pub render_height_minus_1: u16,
    pub current_frame_id: u32,
    pub buffer_removal_time: [u32; MAX_OPERATING_POINTS],
    pub reserved: [u8; 4],
    pub order_hints: [u32; TOTAL_REFS_PER_FRAME],
    pub reference_frame_ts: [u64; TOTAL_REFS_PER_FRAME],
    pub ref_frame_idx: [i8; REFS_PER_FRAME],
    pub refresh_frame_flags: u8,
}

impl Frame {
    pub fn write_bytes(&self, out: &mut [u8; FRAME_BYTES]) {
        let mut off = 0;
        self.tile_info.write_to(out, &mut off);
        self.quantization.write_to(out, &mut off);
        put_u8(out, &mut off, self.superres_denom);
        self.segmentation.write_to(out, &mut off);
        self.loop_filter.write_to(out, &mut off);
        self.cdef.write_to(out, &mut off);
        put_u8s(out, &mut off, &self.skip_mode_frame);
        put_u8(out, &mut off, self.primary_ref_frame);
        self.loop_restoration.write_to(out, &mut off);
        self.global_motion.write_to(out, &mut off);
        put_u32(out, &mut off, self.flags);
        put_u32(out, &mut off, self.frame_type);
        put_u32(out, &mut off, self.order_hint);
        put_u32(out, &mut off, self.upscaled_width);
        put_u32(out, &mut off, self.interpolation_filter);
        put_u32(out, &mut off, self.tx_mode);
        put_u32(out, &mut off, self.frame_width_minus_1);
        put_u32(out, &mut off, self.frame_height_minus_1);
        put_u16(out, &mut off, self.render_width_minus_1);
        put_u16(out, &mut off, self.render_height_minus_1);
        put_u32(out, &mut off, self.current_frame_id);
        for &v in &self.buffer_removal_time {
            put_u32(out, &mut off, v);
        }
        put_u8s(out, &mut off, &self.reserved);
        for &v in &self.order_hints {
            put_u32(out, &mut off, v);
        }
        for &v in &self.reference_frame_ts {
            put_u64(out, &mut off, v);
        }
        for &v in &self.ref_frame_idx {
            put_i8(out, &mut off, v);
        }
        put_u8(out, &mut off, self.refresh_frame_flags);
        debug_assert_eq!(off, FRAME_BYTES);
    }

    pub fn to_bytes(&self) -> Box<[u8; FRAME_BYTES]> {
        let mut out = Box::new([0u8; FRAME_BYTES]);
        self.write_bytes(&mut out);
        out
    }
}

/// `struct v4l2_ctrl_av1_film_grain`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilmGrain {
    pub flags: u8,
    pub cr_mult: u8,
    pub grain_seed: u16,
    pub film_grain_params_ref_idx: u8,
    pub num_y_points: u8,
    pub point_y_value: [u8; MAX_NUM_Y_POINTS],
    pub point_y_scaling: [u8; MAX_NUM_Y_POINTS],
    pub num_cb_points: u8,
    pub point_cb_value: [u8; MAX_NUM_CB_POINTS],
    pub point_cb_scaling: [u8; MAX_NUM_CB_POINTS],
    pub num_cr_points: u8,
    pub point_cr_value: [u8; MAX_NUM_CR_POINTS],
    pub point_cr_scaling: [u8; MAX_NUM_CR_POINTS],
    pub grain_scaling_minus_8: u8,
    pub ar_coeff_lag: u8,
    pub ar_coeffs_y_plus_128: [u8; AR_COEFFS_SIZE],
    pub ar_coeffs_cb_plus_128: [u8; AR_COEFFS_SIZE],
    pub ar_coeffs_cr_plus_128: [u8; AR_COEFFS_SIZE],
    pub ar_coeff_shift_minus_6: u8,
    pub grain_scale_shift: u8,
    pub cb_mult: u8,
    pub cb_luma_mult: u8,
    pub cr_luma_mult: u8,
    pub cb_offset: u16,
    pub cr_offset: u16,
    pub reserved: [u8; 4],
}

impl FilmGrain {
    pub fn to_bytes(&self) -> [u8; FILM_GRAIN_BYTES] {
        let mut out = [0u8; FILM_GRAIN_BYTES];
        let mut off = 0;
        put_u8(&mut out, &mut off, self.flags);
        put_u8(&mut out, &mut off, self.cr_mult);
        put_u16(&mut out, &mut off, self.grain_seed);
        put_u8(&mut out, &mut off, self.film_grain_params_ref_idx);
        put_u8(&mut out, &mut off, self.num_y_points);
        put_u8s(&mut out, &mut off, &self.point_y_value);
        put_u8s(&mut out, &mut off, &self.point_y_scaling);
        put_u8(&mut out, &mut off, self.num_cb_points);
        put_u8s(&mut out, &mut off, &self.point_cb_value);
        put_u8s(&mut out, &mut off, &self.point_cb_scaling);
        put_u8(&mut out, &mut off, self.num_cr_points);
        put_u8s(&mut out, &mut off, &self.point_cr_value);
        put_u8s(&mut out, &mut off, &self.point_cr_scaling);
        put_u8(&mut out, &mut off, self.grain_scaling_minus_8);
        put_u8(&mut out, &mut off, self.ar_coeff_lag);
        put_u8s(&mut out, &mut off, &self.ar_coeffs_y_plus_128);
        put_u8s(&mut out, &mut off, &self.ar_coeffs_cb_plus_128);
        put_u8s(&mut out, &mut off, &self.ar_coeffs_cr_plus_128);
        put_u8(&mut out, &mut off, self.ar_coeff_shift_minus_6);
        put_u8(&mut out, &mut off, self.grain_scale_shift);
        put_u8(&mut out, &mut off, self.cb_mult);
        put_u8(&mut out, &mut off, self.cb_luma_mult);
        put_u8(&mut out, &mut off, self.cr_luma_mult);
        put_u16(&mut out, &mut off, self.cb_offset);
        put_u16(&mut out, &mut off, self.cr_offset);
        put_u8s(&mut out, &mut off, &self.reserved);
        debug_assert_eq!(off, FILM_GRAIN_BYTES);
        out
    }
}

/// Builds `V4L2_CID_STATELESS_AV1_SEQUENCE` from a parsed [`crate::av1::SequenceHeader`].
pub fn sequence_control(s: &crate::av1::SequenceHeader) -> Sequence {
    use sequence_flags as f;
    let mut flags = 0u32;
    let mut set = |on: bool, bit: u32| {
        if on {
            flags |= bit;
        }
    };
    set(s.still_picture, f::STILL_PICTURE);
    set(s.use_128x128_superblock, f::USE_128X128_SUPERBLOCK);
    set(s.enable_filter_intra, f::ENABLE_FILTER_INTRA);
    set(s.enable_intra_edge_filter, f::ENABLE_INTRA_EDGE_FILTER);
    set(s.enable_interintra_compound, f::ENABLE_INTERINTRA_COMPOUND);
    set(s.enable_masked_compound, f::ENABLE_MASKED_COMPOUND);
    set(s.enable_warped_motion, f::ENABLE_WARPED_MOTION);
    set(s.enable_dual_filter, f::ENABLE_DUAL_FILTER);
    set(s.enable_order_hint, f::ENABLE_ORDER_HINT);
    set(s.enable_jnt_comp, f::ENABLE_JNT_COMP);
    set(s.enable_ref_frame_mvs, f::ENABLE_REF_FRAME_MVS);
    set(s.enable_superres, f::ENABLE_SUPERRES);
    set(s.enable_cdef, f::ENABLE_CDEF);
    set(s.enable_restoration, f::ENABLE_RESTORATION);
    set(s.mono_chrome, f::MONO_CHROME);
    set(s.color_range, f::COLOR_RANGE);
    set(s.subsampling_x, f::SUBSAMPLING_X);
    set(s.subsampling_y, f::SUBSAMPLING_Y);
    set(s.film_grain_params_present, f::FILM_GRAIN_PARAMS_PRESENT);
    set(s.separate_uv_delta_q, f::SEPARATE_UV_DELTA_Q);

    Sequence {
        flags,
        seq_profile: s.seq_profile,
        order_hint_bits: s.order_hint_bits,
        bit_depth: s.bit_depth,
        reserved: 0,
        max_frame_width_minus_1: s.max_frame_width_minus_1,
        max_frame_height_minus_1: s.max_frame_height_minus_1,
    }
}

/// Serializes up to [`MAX_TILE_COUNT`] tile group entries into a contiguous little-endian byte buffer.
pub fn tile_group_entries_bytes(entries: &[TileGroupEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len() * TILE_GROUP_ENTRY_BYTES);
    for entry in entries {
        out.extend_from_slice(&entry.to_bytes());
    }
    out
}

// Compile-time ABI assertions matching `Lemnos/backends/linux-sys/src/v4l2/av1.rs`.
const _: () = {
    assert!(size_of::<Sequence>() == SEQUENCE_BYTES);
    assert!(align_of::<Sequence>() == 4);
    assert!(offset_of!(Sequence, max_frame_width_minus_1) == 8);
    assert!(offset_of!(Sequence, max_frame_height_minus_1) == 10);

    assert!(size_of::<TileGroupEntry>() == TILE_GROUP_ENTRY_BYTES);
    assert!(align_of::<TileGroupEntry>() == 4);

    assert!(size_of::<GlobalMotion>() == 236);
    assert!(offset_of!(GlobalMotion, r#type) == 8);
    assert!(offset_of!(GlobalMotion, params) == 40);
    assert!(offset_of!(GlobalMotion, invalid) == 232);

    assert!(size_of::<LoopRestoration>() == 28);
    assert!(offset_of!(LoopRestoration, frame_restoration_type) == 4);
    assert!(offset_of!(LoopRestoration, loop_restoration_size) == 16);

    assert!(size_of::<Cdef>() == 34);
    assert!(size_of::<Segmentation>() == 138);
    assert!(offset_of!(Segmentation, feature_data) == 10);
    assert!(size_of::<LoopFilter>() == 17);
    assert!(size_of::<Quantization>() == 11);

    assert!(size_of::<TileInfo>() == 1040);
    assert!(offset_of!(TileInfo, mi_col_starts) == 4);
    assert!(offset_of!(TileInfo, mi_row_starts) == 264);
    assert!(offset_of!(TileInfo, width_in_sbs_minus_1) == 524);
    assert!(offset_of!(TileInfo, height_in_sbs_minus_1) == 780);
    assert!(offset_of!(TileInfo, tile_size_bytes) == 1036);

    assert!(size_of::<Frame>() == FRAME_BYTES);
    assert!(align_of::<Frame>() == 8);
    assert!(offset_of!(Frame, quantization) == 1040);
    assert!(offset_of!(Frame, superres_denom) == 1051);
    assert!(offset_of!(Frame, segmentation) == 1052);
    assert!(offset_of!(Frame, loop_filter) == 1190);
    assert!(offset_of!(Frame, cdef) == 1207);
    assert!(offset_of!(Frame, skip_mode_frame) == 1241);
    assert!(offset_of!(Frame, primary_ref_frame) == 1243);
    assert!(offset_of!(Frame, loop_restoration) == 1244);
    assert!(offset_of!(Frame, global_motion) == 1272);
    assert!(offset_of!(Frame, flags) == 1508);
    assert!(offset_of!(Frame, frame_type) == 1512);
    assert!(offset_of!(Frame, order_hint) == 1516);
    assert!(offset_of!(Frame, upscaled_width) == 1520);
    assert!(offset_of!(Frame, interpolation_filter) == 1524);
    assert!(offset_of!(Frame, tx_mode) == 1528);
    assert!(offset_of!(Frame, frame_width_minus_1) == 1532);
    assert!(offset_of!(Frame, frame_height_minus_1) == 1536);
    assert!(offset_of!(Frame, render_width_minus_1) == 1540);
    assert!(offset_of!(Frame, render_height_minus_1) == 1542);
    assert!(offset_of!(Frame, current_frame_id) == 1544);
    assert!(offset_of!(Frame, buffer_removal_time) == 1548);
    assert!(offset_of!(Frame, order_hints) == 1680);
    assert!(offset_of!(Frame, reference_frame_ts) == 1712);
    assert!(offset_of!(Frame, ref_frame_idx) == 1776);
    assert!(offset_of!(Frame, refresh_frame_flags) == 1783);

    assert!(size_of::<FilmGrain>() == FILM_GRAIN_BYTES);
    assert!(align_of::<FilmGrain>() == 2);
    assert!(offset_of!(FilmGrain, grain_seed) == 2);
    assert!(offset_of!(FilmGrain, num_y_points) == 5);
    assert!(offset_of!(FilmGrain, num_cb_points) == 38);
    assert!(offset_of!(FilmGrain, num_cr_points) == 71);
    assert!(offset_of!(FilmGrain, ar_coeffs_y_plus_128) == 106);
    assert!(offset_of!(FilmGrain, ar_coeffs_cb_plus_128) == 131);
    assert!(offset_of!(FilmGrain, ar_coeffs_cr_plus_128) == 156);
    assert!(offset_of!(FilmGrain, cb_offset) == 186);
    assert!(offset_of!(FilmGrain, cr_offset) == 188);
};
