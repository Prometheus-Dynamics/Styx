//! Stub 3A types when `styx-service` is built without the `aaa` feature.
#![allow(dead_code)]

use styx_controls::{Control, ControlValue, Update};
use styx_select::SensorTiming;

pub const NAMES: [&str; 17] = [
    "ae",
    "ev",
    "ae_exposure_max_us",
    "ae_gain_max",
    "exposure_mode",
    "metering_mode",
    "constraint_mode",
    "awb",
    "awb_mode",
    "red_gain",
    "blue_gain",
    "colour_temperature",
    "flicker",
    "brightness",
    "contrast",
    "saturation",
    "sharpness",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AaaControlSpec {
    pub name: &'static str,
    pub unit: &'static str,
    pub range: String,
    pub step: String,
    pub default: String,
    pub effective: String,
    pub auto: bool,
    pub value: String,
    pub asked: Option<String>,
}

/// What the status says the 3A loop is doing (`isp_3a`, `ae_state`, `awb_gains`, ...).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AaaStatus {
    pub running: bool,
    pub ae: bool,
    pub awb: bool,
    pub flicker: &'static str,
    pub ae_settled: Option<bool>,
    pub wb_milli: Option<(u32, u32)>,
    pub colour_temperature: Option<u32>,
    pub awb_outside_milli: Option<(u32, u32)>,
    pub stats_every: u32,
    pub stats_rows: u32,
    pub tuning: Option<String>,
    pub reason: Option<String>,
    pub seeded: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Link;

impl Link {
    pub(crate) fn set(&self, name: &str, _value: &str) -> Result<(), String> {
        Err(format!("{name}: 3A loop not enabled in this build"))
    }

    pub(crate) fn manual(
        &self,
        _control: Control,
        _value: ControlValue,
        _frame: u64,
    ) -> Result<bool, String> {
        Ok(false)
    }

    pub(crate) fn control_specs(&self) -> Vec<AaaControlSpec> {
        Vec::new()
    }

    pub(crate) fn shown(&self, _name: &str) -> String {
        "-".to_string()
    }

    pub(crate) fn is_auto(&self, _control: Control) -> bool {
        false
    }

    pub(crate) fn is_changed(&self) -> bool {
        false
    }

    pub(crate) fn forget_changes(&self) {}

    pub(crate) fn has_warm(&self) -> bool {
        false
    }

    pub(crate) fn take_warm(&self) -> Option<()> {
        None
    }

    pub(crate) fn manual_values(&self) -> (Option<u32>, Option<u32>) {
        (None, None)
    }

    pub(crate) fn begin_stream(
        &self,
        _timing: Option<SensorTiming>,
        _flips: (bool, bool),
        _initial_applied: bool,
    ) {
    }

    pub(crate) fn set_flips(&self, _flips: (bool, bool)) {}

    pub(crate) fn set_timing(&self, _timing: Option<SensorTiming>) -> bool {
        false
    }

    pub(crate) fn take_request(&self) -> Option<[Update; 2]> {
        None
    }

    pub(crate) fn take_manual(&self, out: &mut Vec<Update>, _at: u64) {
        out.clear();
    }
}
