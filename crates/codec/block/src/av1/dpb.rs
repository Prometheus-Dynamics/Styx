//! AV1 8-slot Decoded Picture Buffer (DPB) tracker.
//!
//! Tracks `reference_frame_ts[8]`, `order_hints[8]`, `ref_frame_idx[7]`, saved frame parameters
//! (`primary_ref_frame`, global motion, loop filter deltas, segmentation, film grain),
//! non-shown altref frames, and `show_existing_frame` zero-decode re-display.

use crate::av1::controls::{
    FilmGrain, MAX_SEGMENTS, REFS_PER_FRAME, SEG_LVL_MAX, TOTAL_REFS_PER_FRAME, frame_type,
};

/// Default loop filter `ref_deltas` (AV1 spec 5.9.11).
pub const DEFAULT_REF_DELTAS: [i8; TOTAL_REFS_PER_FRAME] = [1, 0, 0, 0, -1, 0, -1, -1];
/// Default loop filter `mode_deltas` (AV1 spec 5.9.11).
pub const DEFAULT_MODE_DELTAS: [i8; 2] = [0, 0];

/// Returns identity global motion parameters (`mat[2] = mat[5] = 1 << 16`).
pub const fn identity_gm_params() -> [[i32; 6]; TOTAL_REFS_PER_FRAME] {
    [[0, 0, 1 << 16, 0, 0, 1 << 16]; TOTAL_REFS_PER_FRAME]
}

/// Computes `get_relative_dist(a, b)` per AV1 spec 7.8.
#[inline]
pub fn get_relative_dist(a: u32, b: u32, order_hint_bits: u8) -> i32 {
    if order_hint_bits == 0 {
        return 0;
    }
    let mut diff = a.wrapping_sub(b) as i32;
    let m = 1i32 << (order_hint_bits - 1);
    diff = (diff & (m - 1)) - (diff & m);
    diff
}

/// One of the 8 reference frame slots in the AV1 DPB.
#[derive(Clone, Copy, Debug)]
pub struct DpbSlot {
    pub valid: bool,
    pub stamp_ns: u64,
    pub order_hint: u32,
    pub current_frame_id: u32,
    pub frame_type: u32,
    pub upscaled_width: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub mi_cols: u32,
    pub mi_rows: u32,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub bit_depth: u8,
    pub showable_frame: bool,
    pub saved_gm_params: [[i32; 6]; TOTAL_REFS_PER_FRAME],
    pub saved_ref_deltas: [i8; TOTAL_REFS_PER_FRAME],
    pub saved_mode_deltas: [i8; 2],
    pub saved_feature_enabled: [u8; MAX_SEGMENTS],
    pub saved_feature_data: [[i16; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub saved_film_grain: Option<FilmGrain>,
}

impl Default for DpbSlot {
    fn default() -> Self {
        Self {
            valid: false,
            stamp_ns: 0,
            order_hint: 0,
            current_frame_id: 0,
            frame_type: frame_type::KEY_FRAME,
            upscaled_width: 0,
            frame_width: 0,
            frame_height: 0,
            render_width: 0,
            render_height: 0,
            mi_cols: 0,
            mi_rows: 0,
            subsampling_x: true,
            subsampling_y: true,
            bit_depth: 8,
            showable_frame: false,
            saved_gm_params: identity_gm_params(),
            saved_ref_deltas: DEFAULT_REF_DELTAS,
            saved_mode_deltas: DEFAULT_MODE_DELTAS,
            saved_feature_enabled: [0; MAX_SEGMENTS],
            saved_feature_data: [[0; SEG_LVL_MAX]; MAX_SEGMENTS],
            saved_film_grain: None,
        }
    }
}

/// 8-slot AV1 Decoded Picture Buffer.
#[derive(Clone, Debug)]
pub struct Dpb {
    pub slots: [DpbSlot; TOTAL_REFS_PER_FRAME],
    pub seen_frame_header: bool,
    pub last_shown_stamp_ns: Option<u64>,
}

impl Default for Dpb {
    fn default() -> Self {
        Self::new()
    }
}

impl Dpb {
    /// Creates an empty 8-slot DPB.
    pub fn new() -> Self {
        Self {
            slots: [DpbSlot::default(); TOTAL_REFS_PER_FRAME],
            seen_frame_header: false,
            last_shown_stamp_ns: None,
        }
    }

    /// Clears all slots (e.g. on sequence change).
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Returns `reference_frame_ts[0..8]` indexed by DPB slot index `0..7`.
    pub fn reference_frame_ts(&self) -> [u64; TOTAL_REFS_PER_FRAME] {
        let mut ts = [0u64; TOTAL_REFS_PER_FRAME];
        for (dst, slot) in ts.iter_mut().zip(&self.slots) {
            if slot.valid {
                *dst = slot.stamp_ns;
            }
        }
        ts
    }

    /// Returns `order_hints[0..8]` indexed by V4L2 reference frame type (`INTRA=0` is 0;
    /// `LAST..=ALTREF` are `1..=7`), per AV1 spec 5.9.2 / Linux V4L2 `v4l2_ctrl_av1_frame`.
    pub fn order_hints(&self, ref_frame_idx: &[i8; REFS_PER_FRAME]) -> [u32; TOTAL_REFS_PER_FRAME] {
        let mut hints = [0u32; TOTAL_REFS_PER_FRAME];
        for (i, &slot_idx) in ref_frame_idx.iter().enumerate() {
            if slot_idx >= 0 {
                if let Some(slot) = self.slots.get(slot_idx as usize) {
                    if slot.valid {
                        hints[i + 1] = slot.order_hint;
                    }
                }
            }
        }
        hints
    }

    /// Returns the slot at `idx` if valid.
    pub fn slot(&self, idx: usize) -> Option<&DpbSlot> {
        self.slots.get(idx).filter(|s| s.valid)
    }

    /// Refreshes all DPB slots indicated by `refresh_frame_flags` bitmask with `entry`.
    pub fn refresh(&mut self, refresh_frame_flags: u8, entry: DpbSlot) {
        for i in 0..TOTAL_REFS_PER_FRAME {
            if (refresh_frame_flags & (1u8 << i)) != 0 {
                self.slots[i] = entry;
            }
        }
        self.seen_frame_header = true;
    }

    /// Marks `slot_idx` as displayed via `show_existing_frame` (zero-decode re-display).
    ///
    /// Returns the slot snapshot if valid. If the referenced frame is a `KEY_FRAME`, it refreshes
    /// all 8 slots per AV1 spec 5.9.2 (`refresh_frame_flags = 0xFF`).
    pub fn show_existing(&mut self, slot_idx: u8) -> Option<DpbSlot> {
        let idx = usize::from(slot_idx);
        let slot = *self.slots.get(idx).filter(|s| s.valid)?;
        self.last_shown_stamp_ns = Some(slot.stamp_ns);
        if slot.frame_type == frame_type::KEY_FRAME {
            self.refresh(0xff, slot);
        } else {
            self.slots[idx].showable_frame = false;
        }
        Some(slot)
    }

    /// Derives `ref_frame_idx[0..7]` for `frame_refs_short_signaling` (AV1 spec 7.8).
    pub fn set_frame_refs(
        &self,
        order_hint: u32,
        order_hint_bits: u8,
        last_frame_idx: u8,
        gold_frame_idx: u8,
    ) -> [i8; REFS_PER_FRAME] {
        let mut ref_idx = [-1i8; REFS_PER_FRAME];
        let mut used = [false; TOTAL_REFS_PER_FRAME];

        let last = usize::from(last_frame_idx & 7);
        let gold = usize::from(gold_frame_idx & 7);
        ref_idx[0] = last as i8; // LAST_FRAME
        used[last] = true;
        ref_idx[3] = gold as i8; // GOLDEN_FRAME
        used[gold] = true;

        let mut shifted_order_hints = [0i32; TOTAL_REFS_PER_FRAME];
        let cur_hint = order_hint as i32;
        for (i, slot) in self.slots.iter().enumerate() {
            shifted_order_hints[i] =
                cur_hint + get_relative_dist(slot.order_hint, order_hint, order_hint_bits);
        }
        let last_hint = shifted_order_hints[last];
        let gold_hint = shifted_order_hints[gold];

        let find_latest_backward = |used: &[bool; TOTAL_REFS_PER_FRAME]| -> Option<usize> {
            let mut best: Option<usize> = None;
            let mut latest = i32::MIN;
            for i in 0..TOTAL_REFS_PER_FRAME {
                let h = shifted_order_hints[i];
                if !used[i] && h >= cur_hint && (best.is_none() || h >= latest) {
                    best = Some(i);
                    latest = h;
                }
            }
            best
        };
        let find_earliest_backward = |used: &[bool; TOTAL_REFS_PER_FRAME]| -> Option<usize> {
            let mut best: Option<usize> = None;
            let mut earliest = i32::MAX;
            for i in 0..TOTAL_REFS_PER_FRAME {
                let h = shifted_order_hints[i];
                if !used[i] && h >= cur_hint && (best.is_none() || h < earliest) {
                    best = Some(i);
                    earliest = h;
                }
            }
            best
        };
        let find_latest_forward =
            |used: &[bool; TOTAL_REFS_PER_FRAME], max_hint: i32| -> Option<usize> {
                let mut best: Option<usize> = None;
                let mut latest = i32::MIN;
                for i in 0..TOTAL_REFS_PER_FRAME {
                    let h = shifted_order_hints[i];
                    if !used[i] && h < max_hint && (best.is_none() || h >= latest) {
                        best = Some(i);
                        latest = h;
                    }
                }
                best
            };

        // ALTREF_FRAME (index 6 in ref_idx)
        if let Some(alt) = find_latest_backward(&used) {
            ref_idx[6] = alt as i8;
            used[alt] = true;
        }
        // BWDREF_FRAME (index 4 in ref_idx)
        if let Some(bwd) = find_earliest_backward(&used) {
            ref_idx[4] = bwd as i8;
            used[bwd] = true;
        }
        // ALTREF2_FRAME (index 5 in ref_idx)
        if let Some(alt2) = find_earliest_backward(&used) {
            ref_idx[5] = alt2 as i8;
            used[alt2] = true;
        }
        // LAST2_FRAME (index 1) and LAST3_FRAME (index 2)
        if let Some(l2) = find_latest_forward(&used, cur_hint) {
            ref_idx[1] = l2 as i8;
            used[l2] = true;
        }
        if let Some(l3) = find_latest_forward(&used, cur_hint) {
            ref_idx[2] = l3 as i8;
        }

        // Fill any remaining unassigned slots with the earliest available reference.
        let mut fallback = last as i8;
        let mut min_hint = last_hint.min(gold_hint);
        for (i, &h) in shifted_order_hints.iter().enumerate() {
            if self.slots[i].valid && h < min_hint {
                min_hint = h;
                fallback = i as i8;
            }
        }
        for slot in &mut ref_idx {
            if *slot < 0 {
                *slot = fallback;
            }
        }
        ref_idx
    }
}
