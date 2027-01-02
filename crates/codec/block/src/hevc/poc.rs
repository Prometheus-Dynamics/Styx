//! HEVC picture order count derivation (ITU-T H.265 8.3.1).
//!
//! Tracks `prevTid0Pic` (`PicOrderCntLsb` and `PicOrderCntMsb`), resets on IRAP pictures with
//! `NoRaslOutputFlag == 1`, and handles `±MaxPicOrderCntLsb / 2` wraparound.

use crate::hevc::ps::Sps;
use crate::hevc::slice::{is_bla, is_cra, is_idr, is_irap, is_radl, is_rasl, is_sub_layer_non_ref};

/// Computed picture order count for one decoded picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PocResult {
    /// `PicOrderCntVal = poc_msb + poc_lsb`.
    pub poc: i32,
    /// `PicOrderCntMsb`.
    pub msb: i32,
    /// `pic_order_cnt_lsb` (0 for IDR pictures).
    pub lsb: i32,
    /// Whether `NoRaslOutputFlag` was set for this picture.
    pub no_rasl_output: bool,
}

/// Persistent POC state across HEVC pictures in decoding order (H.265 8.3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PocState {
    prev_tid0_pic_poc_lsb: i32,
    prev_tid0_pic_poc_msb: i32,
    first_pic: bool,
}

impl Default for PocState {
    fn default() -> Self {
        Self::new()
    }
}

impl PocState {
    /// Creates an initial POC state (expecting the first picture in the bitstream / CVS).
    pub const fn new() -> Self {
        Self {
            prev_tid0_pic_poc_lsb: 0,
            prev_tid0_pic_poc_msb: 0,
            first_pic: true,
        }
    }

    /// Resets the state as at the start of a new coded video sequence.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Previous `TemporalId == 0` non-RASL/RADL/sub-layer-non-ref picture's `PicOrderCntLsb`.
    pub const fn prev_tid0_pic_poc_lsb(&self) -> i32 {
        self.prev_tid0_pic_poc_lsb
    }

    /// Previous `TemporalId == 0` non-RASL/RADL/sub-layer-non-ref picture's `PicOrderCntMsb`.
    pub const fn prev_tid0_pic_poc_msb(&self) -> i32 {
        self.prev_tid0_pic_poc_msb
    }

    /// Computes `PicOrderCntVal` for the current picture without mutating state.
    pub fn compute(
        &self,
        unit_type: u8,
        poc_lsb: u32,
        sps: &Sps,
        force_no_rasl_output: bool,
    ) -> PocResult {
        let irap = is_irap(unit_type);
        let idr = is_idr(unit_type);
        let no_rasl_output =
            irap && (idr || is_bla(unit_type) || force_no_rasl_output || (is_cra(unit_type) && self.first_pic));

        if irap && no_rasl_output {
            let lsb = if idr { 0 } else { poc_lsb as i32 };
            return PocResult {
                poc: lsb,
                msb: 0,
                lsb,
                no_rasl_output: true,
            };
        }

        let max_poc_lsb = 1i32 << (u32::from(sps.log2_max_poc_lsb_minus4) + 4);
        let half = max_poc_lsb / 2;
        let lsb = poc_lsb as i32;
        let prev_lsb = self.prev_tid0_pic_poc_lsb;
        let prev_msb = self.prev_tid0_pic_poc_msb;

        let msb = if lsb < prev_lsb && (prev_lsb - lsb) >= half {
            prev_msb.wrapping_add(max_poc_lsb)
        } else if lsb > prev_lsb && (lsb - prev_lsb) > half {
            prev_msb.wrapping_sub(max_poc_lsb)
        } else {
            prev_msb
        };

        PocResult {
            poc: msb.wrapping_add(lsb),
            msb,
            lsb,
            no_rasl_output,
        }
    }

    /// Updates `prevTid0Pic` state after committing a decoded picture (H.265 8.3.1).
    pub fn commit(&mut self, unit_type: u8, temporal_id: u8, result: PocResult) {
        self.first_pic = false;
        if temporal_id == 0
            && !is_rasl(unit_type)
            && !is_radl(unit_type)
            && !is_sub_layer_non_ref(unit_type)
        {
            self.prev_tid0_pic_poc_lsb = result.lsb;
            self.prev_tid0_pic_poc_msb = result.msb;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hevc::slice::{CRA_NUT, IDR_W_RADL, RADL_R, RASL_R, TRAIL_N, TRAIL_R};

    fn sps_with_lsb_bits(bits: u8) -> Sps {
        Sps {
            log2_max_poc_lsb_minus4: bits - 4,
            ..Sps::default()
        }
    }

    #[test]
    fn irap_resets_poc_and_wraparound_advances_msb() {
        let sps = sps_with_lsb_bits(4); // MaxPicOrderCntLsb = 16, half = 8
        let mut st = PocState::new();

        let p0 = st.compute(IDR_W_RADL, 0, &sps, false);
        assert_eq!((p0.poc, p0.msb, p0.lsb, p0.no_rasl_output), (0, 0, 0, true));
        st.commit(IDR_W_RADL, 0, p0);

        let p1 = st.compute(TRAIL_R, 6, &sps, false);
        assert_eq!((p1.poc, p1.msb), (6, 0));
        st.commit(TRAIL_R, 0, p1);

        let p1b = st.compute(TRAIL_R, 10, &sps, false);
        assert_eq!((p1b.poc, p1b.msb), (10, 0));
        st.commit(TRAIL_R, 0, p1b);

        // Wrap forward: prev_lsb=10, lsb=2 -> prev_lsb - lsb = 8 >= 8 -> msb += 16.
        let p2 = st.compute(TRAIL_R, 2, &sps, false);
        assert_eq!((p2.poc, p2.msb), (18, 16));
        st.commit(TRAIL_R, 0, p2);

        // Reordered B picture behind prev_lsb=2: lsb=15 -> lsb - prev_lsb = 13 > 8 -> msb -= 16.
        let b = st.compute(TRAIL_N, 15, &sps, false);
        assert_eq!((b.poc, b.msb), (15, 0));
        // Sub-layer non-ref picture must not disturb prevTid0Pic.
        st.commit(TRAIL_N, 0, b);
        assert_eq!(st.prev_tid0_pic_poc_lsb(), 2);
        assert_eq!(st.prev_tid0_pic_poc_msb(), 16);

        // RASL/RADL and temporal_id > 0 also must not update prevTid0Pic.
        let rasl = st.compute(RASL_R, 14, &sps, false);
        st.commit(RASL_R, 0, rasl);
        let radl = st.compute(RADL_R, 13, &sps, false);
        st.commit(RADL_R, 0, radl);
        let tid1 = st.compute(TRAIL_R, 6, &sps, false);
        st.commit(TRAIL_R, 1, tid1);
        assert_eq!(st.prev_tid0_pic_poc_lsb(), 2);
        assert_eq!(st.prev_tid0_pic_poc_msb(), 16);

        // CRA mid-stream without force_no_rasl_output preserves MSB chain.
        let cra = st.compute(CRA_NUT, 4, &sps, false);
        assert!(!cra.no_rasl_output);
        assert_eq!((cra.poc, cra.msb), (20, 16));

        // CRA as first pic resets.
        let st_fresh = PocState::new();
        let cra0 = st_fresh.compute(CRA_NUT, 5, &sps, false);
        assert!(cra0.no_rasl_output);
        assert_eq!((cra0.poc, cra0.msb), (5, 0));

        // IDR always resets to 0.
        let idr = st.compute(IDR_W_RADL, 7, &sps, false);
        assert_eq!((idr.poc, idr.msb, idr.lsb, idr.no_rasl_output), (0, 0, 0, true));
    }
}
