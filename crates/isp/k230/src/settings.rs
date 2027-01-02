//! The neutral settings ([`styx_settings::IspSettings`]) as the K230D's ISP writes: [`params`],
//! and the statistics the ISP measured for them as the 3A's input ([`statistics`]).
//!
//! The blocks these settings drive: black level (BLS), white balance and digital gain (AWB
//! gains), the colour matrix and the output gamma. Lens shading is not written (see the crate
//! docs). The frame path (the ISP's input and output buffers) is not here: it is the sensor
//! and receiver's, as Lemnos runs them.

use styx_aaa::Statistics;
use styx_lemnos::k230isp::lens::Bank;
use styx_lemnos::k230isp::regs::AE_GRID;
use styx_lemnos::k230isp::stats::Raw;
use styx_settings::IspSettings;
use styx_soft::{CfaPattern, ToneCurve};

use crate::params::Params;
use crate::stats;

/// Tracks dual-bank lens shading uploads so the 634-write table is only emitted on init or when
/// the shading table's generation/dimensions or frame size changes, alternating `Bank::Zero` and
/// `Bank::One` on each upload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LscState {
    next_bank: Option<Bank>,
    last_key: Option<(u64, u32, u32, u32, u32)>,
}

impl LscState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            next_bank: None,
            last_key: None,
        }
    }

    /// Returns `Some(bank)` when `settings.lens_shading` should be uploaded for a `width x height`
    /// frame, flipping between `Bank::Zero` and `Bank::One`. Returns `None` if no table is set or
    /// the previously uploaded table is unchanged.
    pub fn next_upload(
        &mut self,
        settings: &IspSettings,
        width: u32,
        height: u32,
    ) -> Option<Bank> {
        let ls = settings.lens_shading.as_ref()?;
        let key = (ls.generation, ls.width, ls.height, width, height);
        if self.last_key == Some(key) {
            return None;
        }
        let bank = match self.next_bank {
            None | Some(Bank::Zero) => Bank::Zero,
            Some(Bank::One) => Bank::One,
        };
        self.next_bank = Some(match bank {
            Bank::Zero => Bank::One,
            Bank::One => Bank::Zero,
        });
        self.last_key = Some(key);
        Some(bank)
    }

    /// The bank that will be written on the next upload (before flipping).
    #[must_use]
    pub const fn upcoming_bank(&self) -> Bank {
        match self.next_bank {
            None | Some(Bank::Zero) => Bank::Zero,
            Some(Bank::One) => Bank::One,
        }
    }
}

/// As [`params`], additionally emitting the 634-write dual-bank lens shading sequence when
/// `lsc_state.next_upload` indicates init or a table/geometry change.
#[must_use]
pub fn params_with_lsc(
    p: Params,
    settings: &IspSettings,
    cfa: CfaPattern,
    (width, height): (u32, u32),
    lsc_state: &mut LscState,
) -> Params {
    let p = params(p, settings, cfa, (width, height));
    if let (Some(ls), Some(bank)) = (
        settings.lens_shading.as_ref(),
        lsc_state.next_upload(settings, width, height),
    ) {
        p.lens_shading(ls, width, height, bank, true)
    } else {
        p
    }
}

/// The 12-bit scale the ISP's black levels are on (`BLS_MAX` is 4095).
const LEVEL12: f64 = 4096.0;

/// The register writes for one frame with `settings`, measuring the statistics over a
/// `width` x `height` raw frame of mosaic `cfa`, built into `p` (reset first: one value reused
/// frame to frame, no allocation once its list has grown).
#[must_use]
pub fn params(
    p: Params,
    settings: &IspSettings,
    cfa: CfaPattern,
    (width, height): (u32, u32),
) -> Params {
    let level = |v: f64| (v * LEVEL12).round().clamp(0.0, LEVEL12 - 1.0) as u16;
    // The ISP's levels go by mosaic position (top-left, top-right, bottom-left, bottom-right),
    // the settings' by channel.
    let channels = settings.black_cfa();
    let black = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(x, y)| level(channels[cfa.cell_at(x, y)]));
    let gain = settings.digital_gain;
    let wb = settings.wb.map(|g| (g * gain) as f32);
    let m = settings.ccm.map(|c| c as f32);
    let ccm = [[m[0], m[1], m[2]], [m[3], m[4], m[5]], [m[6], m[7], m[8]]];
    let curve = &settings.gamma;
    p.reset()
        .measure(width, height)
        .black_level(black)
        .white_balance(wb)
        .colour_matrix(ccm, [0.0; 3])
        .gamma(|x| match curve {
            Some(c) if c.points().len() >= 2 => c.eval_clamped(f64::from(x)) as f32,
            _ => ToneCurve::Srgb.eval(x),
        })
}

/// The pixels in one AE block of a `width` x `height` frame, as [`params`] measures them
/// (`len / 5`, rounded down to even).
#[must_use]
pub fn pixels_per_block(width: u32, height: u32) -> u32 {
    let block = |len: u32| (len / AE_GRID) & !1;
    block(width) * block(height)
}

/// The ISP's statistics of a `width` x `height` raw frame (measured by [`params`]) into `out`.
pub fn statistics(raw: &Raw, width: u32, height: u32, out: &mut Statistics) {
    stats::statistics(raw, pixels_per_block(width, height), out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> IspSettings {
        IspSettings {
            wb: [2.0, 1.0, 1.5],
            digital_gain: 1.25,
            ..IspSettings::neutral(64.0 / 1024.0)
        }
    }

    #[test]
    fn rebuilding_gives_the_same_writes() {
        let first = params(Params::new(), &settings(), CfaPattern::Rggb, (1280, 800));
        assert!(!first.writes().is_empty());
        let again = params(first.clone(), &settings(), CfaPattern::Rggb, (1280, 800));
        assert_eq!(again, first, "reset, then the same writes");
        assert_ne!(first.ctrl_bits(), 0, "the gamma turns its block on");
    }

    #[test]
    fn rebuilding_does_not_grow_the_list() {
        let p = params(Params::new(), &settings(), CfaPattern::Rggb, (1280, 800));
        let n = p.writes().len();
        let p = params(p, &settings(), CfaPattern::Rggb, (1280, 800));
        assert_eq!(p.writes().len(), n);
    }

    #[test]
    fn black_levels_follow_the_mosaic() {
        let s = IspSettings {
            black_channels: Some([0.25, 0.5, 0.5, 0.75]),
            ..settings()
        };
        let rggb = params(Params::new(), &s, CfaPattern::Rggb, (1280, 800));
        let bggr = params(Params::new(), &s, CfaPattern::Bggr, (1280, 800));
        let bls = |p: &Params| -> Vec<u32> {
            let r =
                styx_lemnos::k230isp::regs::BLS_A_FIXED..=styx_lemnos::k230isp::regs::BLS_D_FIXED;
            p.writes()
                .iter()
                .filter(|w| r.contains(&w.addr))
                .map(|w| w.value)
                .collect()
        };
        assert_eq!(bls(&rggb), [1024, 2048, 2048, 3072]);
        assert_eq!(bls(&bggr), [3072, 2048, 2048, 1024]);
    }

    #[test]
    fn blocks_are_a_fifth_rounded_down_to_even() {
        assert_eq!(pixels_per_block(1280, 800), 256 * 160);
        assert_eq!(pixels_per_block(1282, 806), 256 * 160);
        assert_eq!(pixels_per_block(1290, 810), 258 * 162);
    }

    #[test]
    fn lens_shading_resamples_17x17_flips_banks_and_passes_lemnos_check() {
        let mut s = settings();
        s.lens_shading = Some(styx_aaa::LensShading {
            width: 4,
            height: 4,
            r: vec![1.25; 16],
            g: vec![1.0; 16],
            b: vec![1.5; 16],
            generation: 1,
        });
        let mut lsc = LscState::new();
        let p0 = params_with_lsc(Params::new(), &s, CfaPattern::Rggb, (1280, 800), &mut lsc);
        // Should contain the 634 LSC writes and pass Lemnos config::check.
        assert!(p0.writes().len() > styx_lemnos::k230isp::lens::LENS_WRITES);
        let mut buf = vec![0u8; p0.encoded_len().expect("fits MAX_WRITES")];
        let n = p0.encode(&mut buf).expect("encodes");
        let checked = styx_lemnos::k230isp::config::check(&buf[..n]).expect("lemnos admits LSC");
        let sel0 = checked
            .filter(|(addr, _)| *addr == styx_lemnos::k230isp::regs::LSC_TABLE_SEL)
            .map(|(_, val)| val)
            .collect::<Vec<_>>();
        assert_eq!(sel0, vec![0], "first upload targets Bank::Zero");

        // Unchanged generation must NOT re-emit LSC writes.
        let p_same = params_with_lsc(Params::new(), &s, CfaPattern::Rggb, (1280, 800), &mut lsc);
        assert_eq!(
            p_same.writes().len(),
            params(Params::new(), &s, CfaPattern::Rggb, (1280, 800))
                .writes()
                .len()
        );

        // Changed generation flips to Bank::One.
        s.lens_shading.as_mut().unwrap().generation = 2;
        let p1 = params_with_lsc(Params::new(), &s, CfaPattern::Rggb, (1280, 800), &mut lsc);
        let mut buf1 = vec![0u8; p1.encoded_len().expect("fits MAX_WRITES")];
        let n1 = p1.encode(&mut buf1).expect("encodes");
        let sel1 = styx_lemnos::k230isp::config::check(&buf1[..n1])
            .expect("lemnos admits Bank::One LSC")
            .filter(|(addr, _)| *addr == styx_lemnos::k230isp::regs::LSC_TABLE_SEL)
            .map(|(_, val)| val)
            .collect::<Vec<_>>();
        assert_eq!(sel1, vec![1], "second upload flips to Bank::One");
    }
}
