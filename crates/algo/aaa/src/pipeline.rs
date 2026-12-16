//! The [`Algorithm`] trait and the [`Pipeline`] that runs an ordered set of them.

use alloc::{boxed::Box, vec::Vec};

#[cfg(feature = "af")]
use crate::algos::Af;
#[cfg(feature = "alsc")]
use crate::algos::Alsc;
#[cfg(feature = "denoise")]
use crate::algos::Denoise;
#[cfg(feature = "lux")]
use crate::algos::Lux;
use crate::algos::{Agc, Awb, BlackLevel, Ccm, Contrast};
use crate::config::CameraConfig;
use crate::error::Result;
use crate::frame::FrameMetadata;
use crate::params::Params;
use crate::stats::Statistics;
use crate::tuning::Tuning;
use crate::warm::WarmStart;

/// A control algorithm.
///
/// Implementations must be deterministic: the same `prepare` followed by the same sequence of
/// `process` inputs gives the same outputs (no clocks, threads, randomness or hash-order
/// iteration). All state lives in the value itself and `prepare` resets it.
pub trait Algorithm: Send {
    /// A short name, e.g. `"agc"`.
    fn name(&self) -> &'static str;

    /// Configure for a camera mode and reset all per-stream state.
    fn prepare(&mut self, config: &CameraConfig) -> Result<()>;

    /// Start from settled values of an earlier session (called after `prepare`, before
    /// `initial`). The default ignores them.
    fn warm_start(&mut self, _warm: &WarmStart) {}

    /// Write start-up values (before the first frame), e.g. the initial exposure.
    fn initial(&self, _params: &mut Params) {}

    /// Process one frame's statistics. Read what earlier algorithms wrote to `params`, write
    /// this algorithm's outputs.
    fn process(&mut self, stats: &Statistics, meta: &FrameMetadata, params: &mut Params);
}

/// An ordered set of algorithms sharing one [`Params`].
pub struct Pipeline {
    algorithms: Vec<Box<dyn Algorithm>>,
    params: Params,
    sensitivity: f64,
    monochrome: bool,
}

impl Default for Pipeline {
    fn default() -> Self {
        Self {
            algorithms: Vec::new(),
            params: Params::default(),
            sensitivity: 1.0,
            monochrome: false,
        }
    }
}

impl core::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Pipeline")
            .field("algorithms", &self.names())
            .finish_non_exhaustive()
    }
}

impl Pipeline {
    /// An empty pipeline.
    pub fn new() -> Self {
        Self::default()
    }

    /// The standard pipeline for a tuning, in this order: black level, lux (if tuned), AWB,
    /// AGC, ALSC (if tuned), CCM, contrast, denoise (if tuned), AF (does nothing without a
    /// lens). Sections missing from the tuning use defaults, so an empty tuning gives a working
    /// grey-world, centre-weighted pipeline. Without `std`, lux, ALSC, denoise and AF are in
    /// only with their features (`lux`, `alsc`, `denoise`, `af`); a section for one left out is
    /// ignored.
    pub fn from_tuning(tuning: &Tuning) -> Result<Self> {
        tuning.validate()?;
        let mut p = Self::new();
        p.monochrome = tuning.monochrome;
        p.push(BlackLevel::new(tuning.black_level.clone()));
        #[cfg(feature = "lux")]
        if let Some(lux) = &tuning.lux {
            p.push(Lux::new(*lux));
        }
        p.push(Awb::new(tuning.awb.clone().unwrap_or_default())?);
        p.push(Agc::new(tuning.agc.clone().unwrap_or_default())?);
        #[cfg(feature = "alsc")]
        if let Some(alsc) = &tuning.alsc {
            p.push(Alsc::new(alsc.clone())?);
        }
        p.push(Ccm::new(tuning.ccm.clone().unwrap_or_default())?);
        p.push(Contrast::new(tuning.contrast.clone().unwrap_or_default()));
        #[cfg(feature = "denoise")]
        if let Some(d) = &tuning.denoise {
            p.push(Denoise::new(d.clone())?);
        }
        // Inert without a lens (`CameraConfig::lens`); the generic defaults without a section.
        #[cfg(feature = "af")]
        p.push(Af::new(tuning.af.clone().unwrap_or_default())?);
        Ok(p)
    }

    /// Append an algorithm.
    pub fn push(&mut self, algorithm: impl Algorithm + 'static) {
        self.algorithms.push(Box::new(algorithm));
    }

    /// Append a boxed algorithm.
    pub fn push_boxed(&mut self, algorithm: Box<dyn Algorithm>) {
        self.algorithms.push(algorithm);
    }

    /// Algorithm names in run order.
    pub fn names(&self) -> Vec<&'static str> {
        self.algorithms.iter().map(|a| a.name()).collect()
    }

    /// Prepare every algorithm for a camera mode, reset the parameters and fill in start-up
    /// values. Returns the parameters to apply before streaming.
    pub fn prepare(&mut self, config: &CameraConfig) -> Result<&Params> {
        self.prepare_warm(config, None)
    }

    /// [`Self::prepare`], starting from an earlier session's settled values when given (see
    /// [`WarmStart`]; invalid values are ignored).
    pub fn prepare_warm(
        &mut self,
        config: &CameraConfig,
        warm: Option<&WarmStart>,
    ) -> Result<&Params> {
        config.validate()?;
        self.params = Params::default();
        self.sensitivity = config.sensitivity;
        let mut effective = config.clone();
        if self.monochrome {
            effective.monochrome = true;
        }
        for a in &mut self.algorithms {
            a.prepare(&effective)?;
        }
        if let Some(w) = warm.filter(|w| w.is_valid()) {
            self.params.lux = w.lux;
            for a in &mut self.algorithms {
                a.warm_start(w);
            }
        }
        for a in &self.algorithms {
            a.initial(&mut self.params);
        }
        Ok(&self.params)
    }

    /// Run every algorithm on one frame. Parameters not changed this frame keep their values.
    pub fn process(&mut self, stats: &Statistics, meta: &FrameMetadata) -> &Params {
        for a in &mut self.algorithms {
            a.process(stats, meta, &mut self.params);
        }
        &self.params
    }

    /// The latest parameters.
    pub fn params(&self) -> &Params {
        &self.params
    }

    /// What the algorithms have settled on, to start a later session from (`None` before AE
    /// produced a request).
    pub fn warm_state(&self) -> Option<WarmStart> {
        WarmStart::from_params(&self.params, self.sensitivity)
    }
}

#[cfg(test)]
mod mono_tests {
    use core::time::Duration;

    use super::*;
    use crate::params::IDENTITY;
    use crate::raw_stats::{BayerStats, BayerStatsConfig, Cfa};
    use crate::stats::ZoneGrid;
    use crate::tuning::{
        CcmTuning, CdnTuning, CtCcm, DenoiseTuning, GeqTuning, SdnTuning, SharpenTuning,
    };

    #[test]
    fn monochrome_pipeline_locks_wb_ccm_suppresses_colour_denoise_and_converges_ae() {
        let tuning = Tuning {
            monochrome: true,
            ccm: Some(CcmTuning {
                ccms: alloc::vec![CtCcm {
                    ct: 4000.0,
                    ccm: [1.5, -0.3, -0.2, -0.2, 1.4, -0.2, -0.1, -0.3, 1.4],
                }],
                saturation: None,
            }),
            denoise: Some(DenoiseTuning {
                sdn: Some(SdnTuning::default()),
                cdn: Some(CdnTuning::default()),
                geq: Some(GeqTuning {
                    offset: 200.0,
                    slope: 0.01,
                    strength: None,
                }),
                dpc: 1,
                sharpen: Some(SharpenTuning::default()),
                ..DenoiseTuning::default()
            }),
            ..Tuning::default()
        };
        let mut pipeline = Pipeline::from_tuning(&tuning).expect("mono tuning builds");
        let config = CameraConfig::default();
        let initial = pipeline.prepare(&config).expect("prepare").clone();
        assert_eq!(initial.colour_gains, [1.0, 1.0, 1.0]);
        assert_eq!(initial.ccm, IDENTITY);

        // Even with biased RGB stats (simulating noise), AWB and CCM stay neutral/identity
        // while AE adjusts exposure toward target luma.
        let mut bayer = BayerStats::new(BayerStatsConfig::new(64, 64, Cfa::Mono, 10), 64);
        let row = alloc::vec![64 + 80; 64];
        for y in 0..64 {
            bayer.add_row(y, &row);
        }
        let mut stats = Statistics::new(ZoneGrid::new(0, 0), None, Default::default(), None);
        bayer.finish_into(&mut stats);
        let mut meta =
            FrameMetadata::new(1, Duration::from_millis(1), 1.0, Duration::from_millis(10));
        meta.controls.saturation = 1.8;
        meta.controls.colour_gains = Some((2.1, 1.7));
        let p = pipeline.process(&stats, &meta);
        assert_eq!(p.colour_gains, [1.0, 1.0, 1.0]);
        assert!(!p.awb.auto);
        assert!(p.awb.converged);
        assert_eq!(p.awb.mode, "mono");
        assert_eq!(p.ccm, IDENTITY);
        #[cfg(feature = "denoise")]
        {
            assert!(p.denoise.sdn.is_some());
            assert!(p.denoise.cdn.is_none());
            assert!(p.denoise.geq.is_none());
            assert_eq!(p.denoise.dpc, 1);
            assert!(p.sharpen.is_some());
        }
        let req = p.sensor.expect("AE produces an exposure request");
        assert!(
            req.exposure > Duration::from_millis(1),
            "dark mono frame raises exposure: {req:?}"
        );
    }
}
