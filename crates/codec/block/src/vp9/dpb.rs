//! VP9 8-slot reference frame pool and 4 persisted frame contexts (`NUM_FRAME_CTX = 4`).

use crate::vp9::controls::{CompressedHdr, MvProbs, NUM_FRAME_CTX, reset_frame_ctx};

/// Number of reference slots in VP9 (`NUM_REF_FRAMES`).
pub const NUM_REF_FRAMES: usize = 8;

/// Default loop filter `ref_deltas` (VP9 spec 7.2.2).
pub const DEFAULT_REF_DELTAS: [i8; 4] = [1, 0, -1, -1];
/// Default loop filter `mode_deltas` (VP9 spec 7.2.2).
pub const DEFAULT_MODE_DELTAS: [i8; 2] = [0, 0];

/// Default VP9 probability context (VP9 spec 10.6).
///
/// NOTE for `Wave4C`/`Wave4E2`: non-coefficient probability tables (`skip`, `is_inter`,
/// `inter_mode`, `tx*`, `interp_filter`, `comp_mode`, `single_ref`, `comp_ref`, `mv`, `y_mode`,
/// `uv_mode`, `partition`) are populated with standard VP9 initial values. `coef` currently
/// defaults to uniform `128` and must be populated with the exact VP9 spec 10.6
/// `default_coef_probs_*` tables before Hantro G2 silicon conformance validation (`rkvdec`
/// parses compressed headers in hardware and does not require `CID_COMPRESSED_HDR`).
pub fn default_frame_context() -> CompressedHdr {
    let mut ctx = CompressedHdr::default();
    ctx.tx8 = [[100], [66]];
    ctx.tx16 = [[20, 152], [15, 101]];
    ctx.tx32 = [[3, 136, 37], [5, 52, 13]];
    // Neutral uniform default until VP9 spec 10.6 coef tables are embedded for Hantro G2.
    ctx.coef = [[[[[[128; 3]; 6]; 6]; 2]; 2]; 4];
    ctx.skip = [192, 128, 64];
    ctx.inter_mode = [
        [2, 173, 34],
        [7, 145, 85],
        [7, 166, 63],
        [7, 94, 66],
        [8, 64, 46],
        [17, 81, 31],
        [25, 29, 30],
    ];
    ctx.interp_filter = [[235, 162], [36, 255], [34, 3], [149, 144]];
    ctx.is_inter = [9, 102, 187, 225];
    ctx.comp_mode = [239, 183, 119, 96, 41];
    ctx.single_ref = [[33, 9], [75, 9], [65, 9], [66, 9], [123, 9]];
    ctx.comp_ref = [50, 126, 123, 221, 226];
    ctx.y_mode = [
        [65, 32, 18, 144, 162, 194, 41, 51, 98],
        [132, 68, 18, 165, 217, 196, 45, 40, 78],
        [173, 80, 19, 176, 240, 193, 64, 35, 46],
        [221, 135, 38, 194, 248, 121, 96, 85, 29],
    ];
    ctx.uv_mode = [
        [120, 7, 76, 176, 208, 126, 28, 54, 103],
        [48, 12, 154, 155, 139, 90, 34, 117, 119],
        [67, 6, 25, 204, 243, 158, 13, 21, 96],
        [97, 5, 44, 131, 176, 139, 48, 68, 97],
        [83, 5, 42, 156, 111, 152, 26, 49, 152],
        [80, 5, 58, 178, 74, 83, 33, 62, 145],
        [86, 5, 32, 154, 192, 168, 14, 22, 163],
        [85, 5, 32, 156, 216, 148, 19, 29, 73],
        [77, 7, 64, 116, 132, 122, 37, 126, 120],
        [101, 21, 107, 181, 192, 103, 19, 67, 125],
    ];
    ctx.partition = [
        [199, 122, 141],
        [147, 63, 159],
        [148, 133, 118],
        [121, 104, 114],
        [174, 73, 87],
        [92, 41, 83],
        [82, 99, 50],
        [53, 39, 39],
        [177, 58, 59],
        [68, 26, 63],
        [52, 79, 25],
        [17, 14, 12],
        [222, 34, 30],
        [72, 16, 44],
        [58, 32, 12],
        [10, 7, 6],
    ];
    ctx.mv = MvProbs {
        joint: [32, 64, 96],
        sign: [128, 128],
        classes: [
            [224, 144, 192, 168, 192, 176, 192, 198, 198, 245],
            [216, 128, 176, 160, 176, 176, 192, 198, 198, 208],
        ],
        class0_bit: [216, 208],
        bits: [
            [136, 140, 148, 160, 176, 192, 224, 234, 234, 240],
            [136, 140, 148, 160, 176, 192, 224, 234, 234, 240],
        ],
        class0_fr: [
            [[128, 128, 64], [96, 112, 64]],
            [[128, 128, 64], [96, 112, 64]],
        ],
        fr: [[64, 96, 64], [64, 96, 64]],
        class0_hp: [160, 160],
        hp: [128, 128],
    };
    ctx
}

/// One of the 8 reference frame slots in VP9.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefSlot {
    pub valid: bool,
    pub stamp_ns: u64,
    pub width: u16,
    pub height: u16,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub bit_depth: u8,
}

/// VP9 8-slot reference pool + 4 persisted frame contexts + loop filter delta persistence.
#[derive(Clone, Debug)]
pub struct Dpb {
    pub slots: [RefSlot; NUM_REF_FRAMES],
    pub frame_contexts: [CompressedHdr; NUM_FRAME_CTX],
    pub lf_ref_deltas: [i8; 4],
    pub lf_mode_deltas: [i8; 2],
    pub last_shown_stamp_ns: Option<u64>,
}

impl Default for Dpb {
    fn default() -> Self {
        Self::new()
    }
}

impl Dpb {
    /// Creates an empty 8-slot reference pool with 4 default frame contexts.
    pub fn new() -> Self {
        let def = default_frame_context();
        Self {
            slots: [RefSlot::default(); NUM_REF_FRAMES],
            frame_contexts: [def; NUM_FRAME_CTX],
            lf_ref_deltas: DEFAULT_REF_DELTAS,
            lf_mode_deltas: DEFAULT_MODE_DELTAS,
            last_shown_stamp_ns: None,
        }
    }

    /// Resets loop filter deltas to VP9 defaults (7.2.2).
    pub fn reset_lf_deltas(&mut self) {
        self.lf_ref_deltas = DEFAULT_REF_DELTAS;
        self.lf_mode_deltas = DEFAULT_MODE_DELTAS;
    }

    /// Returns a reference slot if valid.
    pub fn slot(&self, idx: usize) -> Option<&RefSlot> {
        self.slots.get(idx).filter(|s| s.valid)
    }

    /// Returns the persisted frame context at `idx & 3`.
    pub fn context(&self, idx: u8) -> &CompressedHdr {
        &self.frame_contexts[usize::from(idx) & 3]
    }

    /// Applies `reset_frame_context` per VP9 spec 6.2.1.
    pub fn apply_context_reset(&mut self, mode: u8, active_ctx_idx: u8) {
        match mode {
            reset_frame_ctx::SPEC => {
                self.frame_contexts[usize::from(active_ctx_idx) & 3] = default_frame_context();
            }
            reset_frame_ctx::ALL => {
                let def = default_frame_context();
                self.frame_contexts = [def; NUM_FRAME_CTX];
            }
            _ => {}
        }
    }

    /// Updates the persisted frame context at `idx & 3`.
    pub fn store_context(&mut self, idx: u8, ctx: CompressedHdr) {
        self.frame_contexts[usize::from(idx) & 3] = ctx;
    }

    /// Refreshes all slots set in `refresh_frame_flags`.
    pub fn refresh(&mut self, refresh_frame_flags: u8, entry: RefSlot) {
        for i in 0..NUM_REF_FRAMES {
            if (refresh_frame_flags & (1u8 << i)) != 0 {
                self.slots[i] = entry;
            }
        }
    }

    /// Handles `show_existing_frame` zero-decode re-display.
    pub fn show_existing(&mut self, idx: u8) -> Option<RefSlot> {
        let slot = *self.slots.get(usize::from(idx)).filter(|s| s.valid)?;
        self.last_shown_stamp_ns = Some(slot.stamp_ns);
        Some(slot)
    }
}
