//! HEVC decoded picture buffer, reference picture set derivation, and reference picture list
//! construction (ITU-T H.265 8.3.2 and 8.3.4).

use lemnos_linux_sys::v4l2::hevc as sys;

use crate::hevc::bits::{Error, Result};
use crate::hevc::ps::Sps;
use crate::hevc::slice::{SLICE_B, SLICE_P, SliceHeader, is_idr, is_irap};

/// Maximum HEVC DPB slots (`V4L2_HEVC_DPB_ENTRIES_NUM_MAX`).
pub const DPB_SIZE: usize = 16;
/// Sentinel indicating no reference picture in a slot/list.
pub const NONE: u8 = u8::MAX;

/// Local copies of `V4L2_HEVC_DPB_ENTRY_*` flags from Lemnos `889e1e8`
/// (`backends/linux-sys/src/v4l2/hevc.rs`).
pub mod dpb_flags {
    /// `V4L2_HEVC_DPB_ENTRY_LONG_TERM_REFERENCE`.
    pub const LONG_TERM_REFERENCE: u8 = 0x01;
    /// Legacy/draft `V4L2_HEVC_DPB_ENTRY_BUMPING` flag.
    pub const BUMPING: u8 = 0x02;
}

/// One picture held in the HEVC DPB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpbPic {
    /// `PicOrderCntVal`.
    pub poc: i32,
    /// `pic_order_cnt_lsb` (masked to `MaxPicOrderCntLsb - 1`).
    pub poc_lsb: u16,
    /// Unique microsecond-aligned nanosecond timestamp passed to the stateless decoder.
    pub stamp_ns: u64,
    /// Whether this picture is currently marked as a long-term reference.
    pub long_term: bool,
    /// Whether this picture is currently marked as "used for reference" by the active RPS.
    pub used_for_ref: bool,
    /// Whether this picture is still waiting to be output (for DPB bumping).
    pub needed_for_output: bool,
    /// Whether this picture was flagged for bumping on the current frame.
    pub bumping: bool,
}

/// The five reference picture sets derived by ITU-T H.265 8.3.2, storing DPB slot indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RpsSets {
    pub st_curr_before: [u8; DPB_SIZE],
    pub num_st_curr_before: usize,
    pub st_curr_after: [u8; DPB_SIZE],
    pub num_st_curr_after: usize,
    pub st_foll: [u8; DPB_SIZE],
    pub num_st_foll: usize,
    pub lt_curr: [u8; DPB_SIZE],
    pub num_lt_curr: usize,
    pub lt_foll: [u8; DPB_SIZE],
    pub num_lt_foll: usize,
}

impl Default for RpsSets {
    fn default() -> Self {
        Self {
            st_curr_before: [NONE; DPB_SIZE],
            num_st_curr_before: 0,
            st_curr_after: [NONE; DPB_SIZE],
            num_st_curr_after: 0,
            st_foll: [NONE; DPB_SIZE],
            num_st_foll: 0,
            lt_curr: [NONE; DPB_SIZE],
            num_lt_curr: 0,
            lt_foll: [NONE; DPB_SIZE],
            num_lt_foll: 0,
        }
    }
}

impl RpsSets {
    /// `NumPicTotalCurr = num_st_curr_before + num_st_curr_after + num_lt_curr`.
    pub const fn num_pic_total_curr(&self) -> usize {
        self.num_st_curr_before + self.num_st_curr_after + self.num_lt_curr
    }
}

/// Reference lists and compacted `DecodeParams` ready for `SliceParams` / `DecodeParams`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceRefs {
    /// `SliceParams::ref_idx_l0` (indices into `decode.dpb`).
    pub ref_idx_l0: [u8; DPB_SIZE],
    /// `SliceParams::ref_idx_l1` (indices into `decode.dpb`).
    pub ref_idx_l1: [u8; DPB_SIZE],
    /// Compacted `DecodeParams` with `dpb[0..num_active_dpb_entries]`.
    pub decode: sys::DecodeParams,
    /// Raw derived RPS sets (slot indices into [`Dpb`]).
    pub rps: RpsSets,
}

/// 16-slot HEVC DPB manager (H.265 8.3.2 & 8.3.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dpb {
    slots: [Option<DpbPic>; DPB_SIZE],
}

impl Default for Dpb {
    fn default() -> Self {
        Self::new()
    }
}

impl Dpb {
    /// Creates an empty 16-slot DPB.
    pub const fn new() -> Self {
        Self {
            slots: [None; DPB_SIZE],
        }
    }

    /// Clears all DPB entries.
    pub fn clear(&mut self) {
        self.slots = [None; DPB_SIZE];
    }

    /// Returns the picture in `slot`, if occupied.
    pub fn get(&self, slot: usize) -> Option<&DpbPic> {
        self.slots.get(slot)?.as_ref()
    }

    /// Iterates occupied `(slot, pic)` pairs.
    pub fn pics(&self) -> impl Iterator<Item = (u8, DpbPic)> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.map(|p| (i as u8, p)))
    }

    /// Returns the number of occupied slots.
    pub fn len(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    /// Returns whether the DPB is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Finds a DPB slot matching an exact `PicOrderCntVal`.
    fn find_by_poc(&self, poc: i32) -> Option<u8> {
        self.pics().find(|(_, p)| p.poc == poc).map(|(s, _)| s)
    }

    /// Finds a DPB slot matching `pic_order_cnt_lsb` (for long-term refs without MSB cycle).
    fn find_by_lsb(&self, poc_lsb: u16) -> Option<u8> {
        self.pics()
            .find(|(_, p)| p.poc_lsb == poc_lsb)
            .map(|(s, _)| s)
    }

    /// Applies H.265 8.3.2 RPS derivation and 8.3.4 reference picture list construction for the
    /// current picture, returning compacted `DecodeParams` and `ref_idx_l0/l1[16]`.
    pub fn prepare_slice(
        &mut self,
        header: &SliceHeader,
        unit_type: u8,
        curr_poc: i32,
        no_rasl_output: bool,
        sps: &Sps,
    ) -> Result<SliceRefs> {
        let irap = is_irap(unit_type);
        let idr = is_idr(unit_type);

        // H.265 C.5.2.2: on IRAP with NoRaslOutputFlag, prior pics are dropped or bumped.
        if irap && no_rasl_output {
            if header.no_output_of_prior_pics {
                self.clear();
            } else {
                for slot in &mut self.slots {
                    if let Some(p) = slot {
                        p.used_for_ref = false;
                        if !p.needed_for_output {
                            *slot = None;
                        } else {
                            p.bumping = true;
                        }
                    }
                }
            }
        }

        // Reset per-picture marking flags before deriving the 5 RPS sets.
        let mut is_ref = [false; DPB_SIZE];
        let mut is_lt = [false; DPB_SIZE];
        let mut rps = RpsSets::default();

        if !idr {
            let st_rps = header.active_st_rps(sps);
            if let Some(st) = st_rps {
                for i in 0..usize::from(st.num_negative) {
                    let target_poc = curr_poc.wrapping_add(st.delta_poc_s0[i]);
                    if let Some(slot) = self.find_by_poc(target_poc) {
                        is_ref[usize::from(slot)] = true;
                        if st.used_s0[i] {
                            if rps.num_st_curr_before < DPB_SIZE {
                                rps.st_curr_before[rps.num_st_curr_before] = slot;
                                rps.num_st_curr_before += 1;
                            }
                        } else if rps.num_st_foll < DPB_SIZE {
                            rps.st_foll[rps.num_st_foll] = slot;
                            rps.num_st_foll += 1;
                        }
                    }
                }
                for i in 0..usize::from(st.num_positive) {
                    let target_poc = curr_poc.wrapping_add(st.delta_poc_s1[i]);
                    if let Some(slot) = self.find_by_poc(target_poc) {
                        is_ref[usize::from(slot)] = true;
                        if st.used_s1[i] {
                            if rps.num_st_curr_after < DPB_SIZE {
                                rps.st_curr_after[rps.num_st_curr_after] = slot;
                                rps.num_st_curr_after += 1;
                            }
                        } else if rps.num_st_foll < DPB_SIZE {
                            rps.st_foll[rps.num_st_foll] = slot;
                            rps.num_st_foll += 1;
                        }
                    }
                }
            }

            let max_poc_lsb = 1i32 << (u32::from(sps.log2_max_poc_lsb_minus4) + 4);
            let mask = max_poc_lsb - 1;
            let lt_count = usize::from(header.num_long_term_sps) + usize::from(header.num_long_term_pics);
            for i in 0..lt_count.min(DPB_SIZE) {
                let slot = if header.delta_poc_msb_present_lt[i] {
                    let target_poc = curr_poc
                        .wrapping_sub(
                            (header.delta_poc_msb_cycle_lt[i] as i32).wrapping_mul(max_poc_lsb),
                        )
                        .wrapping_sub(curr_poc & mask)
                        .wrapping_add(i32::from(header.poc_lsb_lt[i]));
                    self.find_by_poc(target_poc)
                } else {
                    self.find_by_lsb(header.poc_lsb_lt[i])
                };
                if let Some(slot) = slot {
                    is_ref[usize::from(slot)] = true;
                    is_lt[usize::from(slot)] = true;
                    if header.used_by_curr_pic_lt[i] {
                        if rps.num_lt_curr < DPB_SIZE {
                            rps.lt_curr[rps.num_lt_curr] = slot;
                            rps.num_lt_curr += 1;
                        }
                    } else if rps.num_lt_foll < DPB_SIZE {
                        rps.lt_foll[rps.num_lt_foll] = slot;
                        rps.num_lt_foll += 1;
                    }
                }
            }
        }

        // Apply marking and evict pictures that are neither referenced nor needed for output.
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if let Some(p) = slot {
                p.used_for_ref = is_ref[idx];
                p.long_term = is_ref[idx] && is_lt[idx];
                if !p.used_for_ref && !p.needed_for_output {
                    *slot = None;
                }
            }
        }

        // Compact active DPB entries into `decode.dpb[0..num_active]`, keeping a slot->dpb_idx map.
        let mut slot_to_dpb = [NONE; DPB_SIZE];
        let mut decode = sys::DecodeParams {
            pic_order_cnt_val: curr_poc,
            short_term_ref_pic_set_size: header.short_term_ref_pic_set_size,
            long_term_ref_pic_set_size: header.long_term_ref_pic_set_size,
            num_delta_pocs_of_ref_rps_idx: header.num_delta_pocs_of_ref_rps_idx,
            ..sys::DecodeParams::default()
        };
        let mut active = 0usize;
        for (slot_idx, slot) in self.slots.iter().enumerate() {
            if let Some(p) = slot
                && (p.used_for_ref || p.bumping)
            {
                let mut flags = 0u8;
                if p.long_term {
                    flags |= dpb_flags::LONG_TERM_REFERENCE;
                }
                if p.bumping {
                    flags |= dpb_flags::BUMPING;
                }
                decode.dpb[active] = sys::DpbEntry {
                    timestamp: p.stamp_ns,
                    flags,
                    field_pic: 0,
                    reserved: 0,
                    pic_order_cnt_val: p.poc,
                };
                slot_to_dpb[slot_idx] = active as u8;
                active += 1;
            }
        }
        decode.num_active_dpb_entries = active as u8;

        for i in 0..rps.num_st_curr_before {
            decode.poc_st_curr_before[i] = slot_to_dpb[usize::from(rps.st_curr_before[i])];
        }
        decode.num_poc_st_curr_before = rps.num_st_curr_before as u8;

        for i in 0..rps.num_st_curr_after {
            decode.poc_st_curr_after[i] = slot_to_dpb[usize::from(rps.st_curr_after[i])];
        }
        decode.num_poc_st_curr_after = rps.num_st_curr_after as u8;

        for i in 0..rps.num_lt_curr {
            decode.poc_lt_curr[i] = slot_to_dpb[usize::from(rps.lt_curr[i])];
        }
        decode.num_poc_lt_curr = rps.num_lt_curr as u8;

        let mut decode_flags = 0u64;
        if irap {
            decode_flags |= sys::decode_flags::IRAP_PIC;
        }
        if idr {
            decode_flags |= sys::decode_flags::IDR_PIC;
        }
        if header.no_output_of_prior_pics {
            decode_flags |= sys::decode_flags::NO_OUTPUT_OF_PRIOR;
        }
        decode.flags = decode_flags;

        // Build RefPicListTemp0/1 and apply ref_pic_lists_modification (H.265 8.3.4).
        let mut ref_idx_l0 = [0u8; DPB_SIZE];
        let mut ref_idx_l1 = [0u8; DPB_SIZE];

        if header.slice_type == SLICE_P || header.slice_type == SLICE_B {
            let num_total = rps.num_pic_total_curr();
            let n0 = usize::from(header.num_ref_idx_l0_active).min(DPB_SIZE);
            let temp0_len = n0.max(num_total).min(DPB_SIZE);
            if num_total == 0 {
                return Err(Error::Invalid("inter slice has no active reference pictures"));
            }
            let mut temp0 = [0u8; DPB_SIZE];
            let mut k = 0usize;
            while k < temp0_len {
                for &s in &rps.st_curr_before[..rps.num_st_curr_before] {
                    if k < temp0_len {
                        temp0[k] = slot_to_dpb[usize::from(s)];
                        k += 1;
                    }
                }
                for &s in &rps.st_curr_after[..rps.num_st_curr_after] {
                    if k < temp0_len {
                        temp0[k] = slot_to_dpb[usize::from(s)];
                        k += 1;
                    }
                }
                for &s in &rps.lt_curr[..rps.num_lt_curr] {
                    if k < temp0_len {
                        temp0[k] = slot_to_dpb[usize::from(s)];
                        k += 1;
                    }
                }
            }
            for i in 0..n0 {
                if header.ref_pic_list_modification_flag_l0 {
                    let entry = usize::from(header.list_entry_l0[i]);
                    if entry >= num_total || entry >= temp0_len {
                        return Err(Error::Invalid("list_entry_l0 out of range"));
                    }
                    ref_idx_l0[i] = temp0[entry];
                } else {
                    ref_idx_l0[i] = temp0[i];
                }
            }

            if header.slice_type == SLICE_B {
                let n1 = usize::from(header.num_ref_idx_l1_active).min(DPB_SIZE);
                let temp1_len = n1.max(num_total).min(DPB_SIZE);
                let mut temp1 = [0u8; DPB_SIZE];
                let mut k = 0usize;
                while k < temp1_len {
                    for &s in &rps.st_curr_after[..rps.num_st_curr_after] {
                        if k < temp1_len {
                            temp1[k] = slot_to_dpb[usize::from(s)];
                            k += 1;
                        }
                    }
                    for &s in &rps.st_curr_before[..rps.num_st_curr_before] {
                        if k < temp1_len {
                            temp1[k] = slot_to_dpb[usize::from(s)];
                            k += 1;
                        }
                    }
                    for &s in &rps.lt_curr[..rps.num_lt_curr] {
                        if k < temp1_len {
                            temp1[k] = slot_to_dpb[usize::from(s)];
                            k += 1;
                        }
                    }
                }
                for i in 0..n1 {
                    if header.ref_pic_list_modification_flag_l1 {
                        let entry = usize::from(header.list_entry_l1[i]);
                        if entry >= num_total || entry >= temp1_len {
                            return Err(Error::Invalid("list_entry_l1 out of range"));
                        }
                        ref_idx_l1[i] = temp1[entry];
                    } else {
                        ref_idx_l1[i] = temp1[i];
                    }
                }
            }
        }

        Ok(SliceRefs {
            ref_idx_l0,
            ref_idx_l1,
            decode,
            rps,
        })
    }

    /// Inserts a newly decoded picture into the DPB, bumping the lowest-POC picture waiting for
    /// output when the DPB reaches `max_dec_pic_buffering_minus1 + 1` or [`DPB_SIZE`].
    ///
    /// Returns any bumped picture's timestamp in `Option<u64>` so callers tracking display order
    /// can emit it.
    pub fn insert(
        &mut self,
        poc: i32,
        poc_lsb: u16,
        stamp_ns: u64,
        pic_output: bool,
        max_dec_pic_buffering_minus1: u8,
    ) -> Result<Option<u64>> {
        // Evict any previously-unreferenced pictures that were already bumped.
        for slot in &mut self.slots {
            if let Some(p) = slot
                && !p.used_for_ref
                && !p.needed_for_output
            {
                *slot = None;
            }
        }

        let limit = (usize::from(max_dec_pic_buffering_minus1) + 1).clamp(1, DPB_SIZE);
        let mut bumped = None;
        if self.len() >= limit {
            bumped = self.bump_lowest_poc();
        }
        let slot_idx = match self.slots.iter().position(Option::is_none) {
            Some(free) => free,
            None => {
                // Fall back to evicting any unused slot.
                let unused = self
                    .slots
                    .iter()
                    .position(|s| s.is_some_and(|p| !p.used_for_ref));
                match unused {
                    Some(idx) => {
                        bumped = bumped.or_else(|| self.slots[idx].map(|p| p.stamp_ns));
                        idx
                    }
                    None => return Err(Error::Invalid("DPB is full")),
                }
            }
        };

        self.slots[slot_idx] = Some(DpbPic {
            poc,
            poc_lsb,
            stamp_ns,
            long_term: false,
            used_for_ref: true,
            needed_for_output: pic_output,
            bumping: false,
        });
        Ok(bumped)
    }

    /// Bumps the picture with the lowest `PicOrderCntVal` that has `needed_for_output == true`.
    /// Removes it immediately if it is no longer used for reference.
    pub fn bump_lowest_poc(&mut self) -> Option<u64> {
        let victim = self
            .pics()
            .filter(|(_, p)| p.needed_for_output)
            .min_by_key(|(_, p)| p.poc)
            .map(|(s, _)| s)?;
        let idx = usize::from(victim);
        let pic = self.slots[idx].as_mut()?;
        pic.needed_for_output = false;
        pic.bumping = true;
        let stamp = pic.stamp_ns;
        if !pic.used_for_ref {
            self.slots[idx] = None;
        }
        Some(stamp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hevc::ps::StRps;
    use crate::hevc::slice::{IDR_W_RADL, TRAIL_R};

    fn base_sps() -> Sps {
        Sps {
            log2_max_poc_lsb_minus4: 0, // MaxPicOrderCntLsb = 16
            max_dec_pic_buffering_minus1: 3,
            ..Sps::default()
        }
    }

    #[test]
    fn rps_and_ref_pic_lists_build_for_p_and_b_slices() {
        let mut sps = base_sps();
        // RPS 0: neg={-2, -4}, pos={+2}
        let mut rps0 = StRps {
            num_negative: 2,
            num_positive: 1,
            ..StRps::default()
        };
        rps0.delta_poc_s0[0] = -2;
        rps0.used_s0[0] = true;
        rps0.delta_poc_s0[1] = -4;
        rps0.used_s0[1] = true;
        rps0.delta_poc_s1[0] = 2;
        rps0.used_s1[0] = true;
        sps.st_rps.push(rps0);
        sps.num_short_term_ref_pic_sets = 1;

        let mut dpb = Dpb::new();
        dpb.insert(0, 0, 1_000, true, 3).unwrap();
        dpb.insert(2, 2, 2_000, true, 3).unwrap();
        dpb.insert(6, 6, 3_000, true, 3).unwrap();

        let h = SliceHeader {
            slice_type: SLICE_B,
            short_term_ref_pic_set_sps: true,
            short_term_ref_pic_set_idx: 0,
            num_ref_idx_l0_active: 2,
            num_ref_idx_l1_active: 2,
            ..SliceHeader::default()
        };
        let refs = dpb.prepare_slice(&h, TRAIL_R, 4, false, &sps).unwrap();
        assert_eq!(refs.decode.num_active_dpb_entries, 3);
        assert_eq!(refs.decode.num_poc_st_curr_before, 2);
        assert_eq!(refs.decode.num_poc_st_curr_after, 1);
        assert_eq!(refs.decode.num_poc_lt_curr, 0);

        // L0 = [StCurrBefore (-2 -> POC 2), StCurrBefore (-4 -> POC 0)]
        assert_eq!(refs.decode.dpb[refs.ref_idx_l0[0] as usize].timestamp, 2_000);
        assert_eq!(refs.decode.dpb[refs.ref_idx_l0[1] as usize].timestamp, 1_000);
        // L1 = [StCurrAfter (+2 -> POC 6), StCurrBefore (-2 -> POC 2)]
        assert_eq!(refs.decode.dpb[refs.ref_idx_l1[0] as usize].timestamp, 3_000);
        assert_eq!(refs.decode.dpb[refs.ref_idx_l1[1] as usize].timestamp, 2_000);

        // Ref pic list modification swaps L0 order.
        let mut h_mod = h.clone();
        h_mod.ref_pic_list_modification_flag_l0 = true;
        h_mod.list_entry_l0[0] = 2; // Lt/StAfter: POC 6
        h_mod.list_entry_l0[1] = 1; // POC 0
        let refs_mod = dpb.prepare_slice(&h_mod, TRAIL_R, 4, false, &sps).unwrap();
        assert_eq!(
            refs_mod.decode.dpb[refs_mod.ref_idx_l0[0] as usize].timestamp,
            3_000
        );
        assert_eq!(
            refs_mod.decode.dpb[refs_mod.ref_idx_l0[1] as usize].timestamp,
            1_000
        );

        // IDR with no_output_of_prior_pics clears the DPB.
        let idr_h = SliceHeader {
            no_output_of_prior_pics: true,
            ..SliceHeader::default()
        };
        let idr_refs = dpb
            .prepare_slice(&idr_h, IDR_W_RADL, 0, true, &sps)
            .unwrap();
        assert_eq!(idr_refs.decode.num_active_dpb_entries, 0);
        assert!(dpb.is_empty());
    }

    #[test]
    fn long_term_ref_matching_and_bumping_eviction() {
        let mut sps = base_sps();
        sps.long_term_ref_pics_present = true;
        let mut dpb = Dpb::new();
        for i in 0..4u32 {
            dpb.insert(i as i32 * 2, (i * 2) as u16, (i as u64 + 1) * 1_000, true, 3)
                .unwrap();
        }
        // 5th insert bumps lowest POC (POC 0, timestamp 1_000).
        let bumped = dpb.insert(8, 8, 5_000, true, 3).unwrap();
        assert_eq!(bumped, Some(1_000));

        // Reference POC 2 as long-term by LSB.
        let mut h = SliceHeader {
            slice_type: SLICE_P,
            num_long_term_pics: 1,
            num_ref_idx_l0_active: 1,
            ..SliceHeader::default()
        };
        h.poc_lsb_lt[0] = 2;
        h.used_by_curr_pic_lt[0] = true;
        let refs = dpb.prepare_slice(&h, TRAIL_R, 10, false, &sps).unwrap();
        assert_eq!(refs.decode.num_poc_lt_curr, 1);
        let lt_entry = refs.decode.dpb[refs.ref_idx_l0[0] as usize];
        assert_eq!(lt_entry.timestamp, 2_000);
        assert_ne!(lt_entry.flags & dpb_flags::LONG_TERM_REFERENCE, 0);
    }

    #[test]
    fn dpb_full_of_active_refs_returns_error() {
        let mut dpb = Dpb::new();
        for i in 0..DPB_SIZE {
            dpb.insert(i as i32, i as u16, (i as u64 + 1) * 1_000, false, 15)
                .unwrap();
        }
        assert!(dpb.insert(100, 4, 99_000, false, 15).is_err());
    }
}
