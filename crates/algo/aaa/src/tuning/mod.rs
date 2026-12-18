//! Tuning: typed, per-algorithm parameters.
//!
//! The structs mirror a camera's tuning section by section (absent sections use each
//! algorithm's defaults). Reading tuning files is not here.
//!
//! Units: times in microseconds (`*_us`), levels normalised to full scale 1.0, colour
//! temperatures in kelvin.

use alloc::string::String;
use alloc::vec::Vec;

pub use crate::algos::af::tuning::{AfRangeTuning, AfRanges, AfSpeedTuning, AfSpeeds, AfTuning};
pub use crate::algos::agc::tuning::{AgcTuning, Bound, Constraint, ExposureProfile, MeteringMode};
pub use crate::algos::alsc::{AlscCalibration, AlscTuning};
pub use crate::algos::awb::tuning::{AwbMode, AwbPrior, AwbTuning};
pub use crate::algos::black_level::{BlackLevelTuning, GainBlackLevel};
pub use crate::algos::ccm::{CcmTuning, CtCcm};
pub use crate::algos::contrast::ContrastTuning;
pub use crate::algos::denoise::{
    CdnTuning, DenoiseTuning, GeqTuning, NoiseGain, NoiseTuning, SdnTuning, SharpenTuning,
    TdnTuning,
};
pub use crate::algos::lux::LuxTuning;
use crate::error::{AlgoError, Result};
use crate::raw_stats::Cfa;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

#[cfg(feature = "serde")]
fn is_false(v: &bool) -> bool {
    !*v
}

/// A camera's tuning. Absent sections use each algorithm's defaults (see
/// [`crate::Pipeline::from_tuning`]).
#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields, default))]
pub struct Tuning {
    /// Free-form description (sensor, lens, source of the data).
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub description: Option<String>,
    /// Native colour filter array order (`rggb`, `grbg`, `gbrg`, `bggr`, or `mono`), when declared
    /// by the sensor's tuning profile.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub bayer: Option<Cfa>,
    /// Monochrome sensor (no colour filter array): bypasses AWB, locks neutral colour gains
    /// and identity CCM, and disables colour-only denoise/GEQ/chroma shading.
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "is_false"))]
    pub monochrome: bool,
    /// Human-readable labels for the sensor's test pattern menu entries, indexed by code
    /// (`0` is off / live image, `1..` are the sensor's patterns). Empty when unspecified.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub test_patterns: Vec<String>,
    /// Black level.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub black_level: Option<BlackLevelTuning>,
    /// Lux estimation.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub lux: Option<LuxTuning>,
    /// Automatic exposure.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub agc: Option<AgcTuning>,
    /// Automatic white balance.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub awb: Option<AwbTuning>,
    /// Lens shading.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub alsc: Option<AlscTuning>,
    /// Colour correction.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub ccm: Option<CcmTuning>,
    /// Tone curve.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub contrast: Option<ContrastTuning>,
    /// Noise profile, denoise, green equalisation, defective pixels and sharpening (ISP
    /// blocks only some ISPs have).
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub denoise: Option<DenoiseTuning>,
    /// Autofocus (cameras with a focus lens; the generic defaults without a section).
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub af: Option<AfTuning>,
    /// Where the sensor's exposure sits against the receiver's frame-start stamp: with it a native
    /// camera's frame time is its exposure's middle. Without it the frame time is the stamp.
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub timing: Option<TimingTuning>,
}

/// How the sensor's rows are exposed (the `[timing]` section's `shutter`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "lowercase"))]
pub enum ShutterTuning {
    /// Every row exposed together, then read out line by line.
    Global,
    /// Each row's exposure ends as that row is read.
    Rolling,
}

/// The sensor's timing facts, `[timing]`: chip facts, not taste. A native camera's frame time
/// moves from the receiver's frame-start stamp to the middle of the frame's exposure by
/// `exposure / 2 + exposure_end_lines × line time + stamp_delay_ns` (global shutter) or
/// `exposure / 2 − readout / 2 + stamp_delay_ns` (rolling: the middle row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TimingTuning {
    /// The shutter.
    pub shutter: ShutterTuning,
    /// Global shutter: whole lines from the end of the exposure to the first line's readout.
    #[cfg_attr(feature = "serde", serde(default))]
    pub exposure_end_lines: u32,
    /// How long after the first line's readout began the receiver stamps the frame, in
    /// nanoseconds (the frame-start packet's way and the interrupt).
    #[cfg_attr(feature = "serde", serde(default))]
    pub stamp_delay_ns: u32,
}

impl Tuning {
    /// Check every section.
    pub fn validate(&self) -> Result<()> {
        if self.monochrome && matches!(self.bayer, Some(b) if b != Cfa::Mono) {
            return Err(AlgoError::tuning(
                "monochrome tuning cannot declare a colour Bayer pattern",
            ));
        }
        if !self.monochrome && self.bayer == Some(Cfa::Mono) {
            return Err(AlgoError::tuning(
                "bayer = \"mono\" requires monochrome = true",
            ));
        }
        if let Some(b) = &self.black_level {
            b.validate()?;
        }
        if let Some(l) = &self.lux {
            l.validate()?;
        }
        if let Some(a) = &self.agc {
            a.validate()?;
        }
        if let Some(a) = &self.awb {
            a.validate()?;
        }
        if let Some(a) = &self.alsc {
            a.validate()?;
        }
        if let Some(c) = &self.ccm {
            c.validate()?;
        }
        if let Some(c) = &self.contrast {
            c.validate()?;
        }
        if let Some(d) = &self.denoise {
            d.validate()?;
        }
        if let Some(a) = &self.af {
            a.validate()?;
        }
        Ok(())
    }
}
