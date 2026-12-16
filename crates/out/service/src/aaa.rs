//! A camera's 3A loop: auto exposure, auto white balance and flicker avoidance for a native
//! camera's processed stream (`aaa = true` beside `isp`), with every part on, off or manual at run
//! time.
//!
//! - **Where it runs.** On the camera's ISP thread, after the frame it has statistics for is
//!   published: the picture goes out first, then [`styx_controller::Controller::process`] runs on
//!   the frame's statistics. Its ISP settings are for the next frame, and its exposure and gain for
//!   the frame its request names. Nothing waits for it on the publish path.
//! - **Statistics.** Taken inside a pass that already reads every pixel, never a copy of the frame:
//!   on the back end, the raw rows the input pass unpacks ([`styx_pisp::LiveIsp::count_statistics`],
//!   every other quad of every other quad row); on the soft ISP, its own statistics. A frame the
//!   ISP did not make has none, and the loop skips it.
//! - **Sensor requests.** The loop's exposure and gain, each for the frame its request names, are
//!   left on the [`Link`] (the newest replaces an older one not yet taken). The capture thread
//!   takes them between frames and posts them with `Capture::set_controls`, which lands each on its
//!   frame by the sensor's delays. The frame rate is never posted: AE runs within the rate in force.
//! - **Metering against what was applied.** Each frame's exposure and gain are the ones its
//!   metadata reports in force (the sensor's report), so a request still on its way is not taken
//!   for one that has landed. The first [`UNSETTLED`] frames of a stream are not metered.
//! - **Manual wins.** A manual exposure or gain set for frame `F` is posted for `F` as before, and
//!   from then on every request of the loop that lands on `F` or later carries the manual value
//!   (the capture thread replaces it before posting), so no automatic value lands after a manual
//!   one. The loop is told too, and moves only what is left automatic. `ae off` holds both where
//!   they are; `auto` gives a control back to the loop, and `ae on` gives both back.
//! - **Start.** Frames are never withheld: the first frames carry the configured exposure and gain
//!   (or the tuning's start values) and the ISP's neutral settings until the loop's first step;
//!   the status says `ae_state=converging` until AE reports a lock.
//! - **Settings on the soft ISP** are applied between frames, never inside one, and only when they
//!   moved by more than [`SETTLE`] (a settled loop applies none, so its frames allocate nothing).
//!   The back end takes them with each job's own configuration.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use styx_aaa::{
    CameraConfig, ControlDelays, Controls, Flicker, FrameMetadata, Statistics, Tuning, WarmStart,
};
use styx_controller::Controller;
use styx_controls::{Control, ControlValue, Update};
use styx_format::{MAX_TONE_KNOTS, ToneCurve};
use styx_select::SensorTiming;
use styx_settings::IspSettings;

/// Frames at a stream's start that are not metered (the sensor settling after its start).
pub(crate) const UNSETTLED: u32 = 2;
/// Frames from the frame statistics came from to the frame start where the capture thread posts:
/// the hand-off to the ISP thread and the wait for the next frame.
const ISSUE_LATENCY: u32 = 2;
/// Frames ahead the loop's requests are for, before it has made one: the issue latency and a
/// sensor's usual exposure delay.
const LEAD: u64 = ISSUE_LATENCY as u64 + 2;
/// How far a soft-ISP setting must move to be applied again (relative for gains, absolute for the
/// matrix, curve and tables).
pub(crate) const SETTLE: f64 = 1.0 / 512.0;

/// The names of the controls the 3A loop exposes, as `set` and `controls` take them.
/// The most frames a manual exposure or gain is posted for at once ([`Link::take_manual`]): more
/// than any control delay the loop asks ahead by.
const MANUAL_AHEAD: u64 = 6;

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

/// Tuning-backed mode menus and sensor colour capability learned when the 3A tuning loads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct TuningModes {
    monochrome: bool,
    exposure_modes: Vec<String>,
    default_exposure_mode: String,
    metering_modes: Vec<String>,
    default_metering_mode: String,
    constraint_modes: Vec<String>,
    default_constraint_mode: String,
    awb_modes: Vec<String>,
    default_awb_mode: String,
}

/// Complete schema + live value of one 3A/ISP control reported by `controls <id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AaaControlSpec {
    pub name: &'static str,
    pub unit: &'static str,
    pub range: String,
    pub step: String,
    pub default: String,
    pub effective: String,
    pub auto: bool,
    /// The value in force.
    pub value: String,
    /// The value set, when it is not the one in force.
    pub asked: Option<String>,
}

/// What the status says the loop is doing (`isp_3a`, `ae_state`, `awb_gains`, ...).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AaaStatus {
    /// The loop runs on this camera's processed stream.
    pub running: bool,
    /// AE moves the exposure or the gain (on, and not both manual).
    pub ae: bool,
    /// AWB picks the white balance.
    pub awb: bool,
    /// Flicker avoidance (`off`, `50`, `60`, `auto`).
    pub flicker: &'static str,
    /// AE has locked on its target (`None` while AE is off).
    pub ae_settled: Option<bool>,
    /// The red and blue gains in force, in thousandths of green's.
    pub wb_milli: Option<(u32, u32)>,
    /// The colour temperature AWB estimates or the one set, in kelvin.
    pub colour_temperature: Option<u32>,
    /// The zones' mean R/G and B/G in thousandths, while AWB finds the scene outside the
    /// tuning's colour range and takes the curve's nearest point (`styx_aaa::AwbStatus::outside`).
    pub awb_outside_milli: Option<(u32, u32)>,
    /// The statistics are taken on one frame in this many and counted on one quad row in this
    /// many (`aaa_stats_every`, `aaa_stats_rows` as they run: fewer rows on a short frame).
    pub stats_every: u32,
    pub stats_rows: u32,
    /// The tuning in use, or why the loop does not run.
    pub tuning: Option<String>,
    pub reason: Option<String>,
    /// The loop started from what it had settled on before a run-time mode switch (`mode`).
    pub seeded: bool,
}

/// The loop's controls and its requests, shared by the control socket, the capture thread and the
/// ISP thread. Every method holds the lock briefly and allocates nothing in steady state.
#[derive(Debug, Default)]
pub(crate) struct Link {
    state: Mutex<LinkState>,
}

#[derive(Debug)]
struct LinkState {
    /// The application's controls, and a count that moves on each change.
    controls: Controls,
    /// ISP sharpening strength multiplier (`0.0..=4.0`, default `1.0`).
    sharpness: f64,
    /// Active tuning's available mode menus and monochrome flag.
    modes: TuningModes,
    seq: u64,
    /// Manual exposure (us) and gain (thousandths), each with the frame it applies from.
    manual_exposure: Option<(u32, u64)>,
    manual_gain: Option<(u32, u64)>,
    /// The loop's newest request not yet posted: exposure and gain.
    pending: Option<[Update; 2]>,
    /// The sensor's ranges and delays, from the capture thread.
    timing: Option<SensorTiming>,
    /// Active sensor flip flags `(h_flip, v_flip)`, for lens shading orientation.
    flips: (bool, bool),
    /// Whether the capture thread has posted the manual exposure and gain for their own frames
    /// (see [`Link::take_manual`]).
    posted_exposure: bool,
    posted_gain: bool,
    /// The newest frame a posted request of the loop is for (its values may be queued up to it).
    newest_target: u64,
    /// What the loop had settled on when its ISP thread last ended, for a mode switch's next
    /// attempt to start from (see `mode`). The worker drops it before any other attempt.
    warm: Option<WarmStart>,
    /// The red and blue gains in force on the loop's last step, as multiples of green's: AWB's
    /// when it runs, the colour temperature's when that is set. A manual `red_gain` or
    /// `blue_gain` keeps the other one at this value.
    wb_in_force: Option<(f64, f64)>,
}

impl Default for LinkState {
    fn default() -> Self {
        Self {
            controls: Controls::default(),
            sharpness: 1.0,
            modes: TuningModes::default(),
            seq: 0,
            manual_exposure: None,
            manual_gain: None,
            pending: None,
            timing: None,
            flips: (false, false),
            posted_exposure: false,
            posted_gain: false,
            newest_target: 0,
            warm: None,
            wb_in_force: None,
        }
    }
}

fn lock(m: &Mutex<LinkState>) -> std::sync::MutexGuard<'_, LinkState> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Why a 3A control's value was refused.
fn bad(name: &str, what: &str) -> String {
    format!("{name} takes {what}")
}

/// A picture control's value (brightness, contrast, saturation, sharpness): a number in `range`.
/// These have no auto (the controls list says `auto=false`), so `auto` is refused, not taken as
/// the default.
fn picture(
    name: &str,
    value: &str,
    range: std::ops::RangeInclusive<f64>,
    what: &str,
) -> Result<f64, String> {
    if value == "auto" {
        return Err(format!("{name} has no auto: it takes {what}"));
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && range.contains(v))
        .ok_or_else(|| bad(name, what))
}

fn milli(text: &str, name: &str) -> Result<u32, String> {
    text.parse::<u32>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| bad(name, "a positive whole number or auto"))
}

impl Link {
    /// Records the mode menus and colour capability of the active tuning so `controls <id>`
    /// advertises only modes the tuning actually defines.
    pub(crate) fn set_tuning_modes(&self, tuning: &Tuning, monochrome: bool) {
        let mono = monochrome || tuning.monochrome;
        let default_agc = styx_aaa::tuning::AgcTuning::default();
        let agc = tuning.agc.as_ref().unwrap_or(&default_agc);
        let exposure_modes: Vec<String> = agc.exposure_modes.keys().cloned().collect();
        let metering_modes: Vec<String> = if agc.metering_modes.is_empty() {
            // AGC builds in centre-weighted, matrix and spot when a tuning omits custom tables.
            vec![
                styx_aaa::metering::CENTRE_WEIGHTED.to_string(),
                styx_aaa::metering::AVERAGE.to_string(),
                styx_aaa::metering::SPOT.to_string(),
            ]
        } else {
            agc.metering_modes.keys().cloned().collect()
        };
        let constraint_modes: Vec<String> = agc.constraint_modes.keys().cloned().collect();
        let (awb_modes, default_awb_mode) = if mono {
            (Vec::new(), String::new())
        } else if let Some(awb) = tuning.awb.as_ref() {
            (
                awb.modes.keys().cloned().collect(),
                awb.default_mode.clone(),
            )
        } else {
            (Vec::new(), String::new())
        };
        let mut s = lock(&self.state);
        s.modes = TuningModes {
            monochrome: mono,
            exposure_modes,
            default_exposure_mode: agc.default_exposure_mode.clone(),
            metering_modes,
            default_metering_mode: agc.default_metering_mode.clone(),
            constraint_modes,
            default_constraint_mode: agc.default_constraint_mode.clone(),
            awb_modes,
            default_awb_mode,
        };
    }

    /// Sets one of the loop's own controls ([`NAMES`]) from its text. From the next frame the loop
    /// processes.
    pub(crate) fn set(&self, name: &str, value: &str) -> Result<(), String> {
        let mut s = lock(&self.state);
        if s.modes.monochrome
            && matches!(
                name,
                "awb" | "awb_mode" | "red_gain" | "blue_gain" | "colour_temperature" | "saturation"
            )
        {
            return Err(format!("{name} is not supported on a monochrome camera"));
        }
        match name {
            "ae" => {
                s.controls.ae_enable = match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(bad(name, "on or off")),
                };
                // `ae on` gives exposure and gain back to the loop, as `awb on` gives the colour
                // gains back: a manual value set before it (by any client) no longer goes out.
                if s.controls.ae_enable {
                    (s.manual_exposure, s.manual_gain) = (None, None);
                    (s.posted_exposure, s.posted_gain) = (false, false);
                }
            }
            "ev" => {
                let ev = value
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite() && v.abs() <= 8.0)
                    .ok_or_else(|| bad(name, "stops from -8 to 8"))?;
                s.controls.ev = ev;
            }
            "ae_exposure_max_us" => {
                s.controls.exposure_max = match value {
                    "auto" => None,
                    v => Some(Duration::from_micros(u64::from(milli(v, name)?))),
                };
            }
            "ae_gain_max" => {
                s.controls.gain_max = match value {
                    "auto" => None,
                    v => Some(f64::from(milli(v, name)?) / 1000.0),
                };
            }
            "exposure_mode" => {
                if s.modes.exposure_modes.is_empty() {
                    return Err("the camera tuning defines no exposure modes".to_string());
                }
                if s.modes.exposure_modes.iter().any(|m| m == value) {
                    s.controls.exposure_mode = Some(value.to_string());
                } else {
                    return Err(bad(name, &s.modes.exposure_modes.join(", ")));
                }
            }
            "metering_mode" => {
                if s.modes.metering_modes.is_empty() {
                    return Err("the camera tuning defines no metering modes".to_string());
                }
                if s.modes.metering_modes.iter().any(|m| m == value) {
                    s.controls.metering_mode = Some(value.to_string());
                } else {
                    return Err(bad(name, &s.modes.metering_modes.join(", ")));
                }
            }
            "constraint_mode" => {
                if s.modes.constraint_modes.is_empty() {
                    return Err("the camera tuning defines no constraint modes".to_string());
                }
                if s.modes.constraint_modes.iter().any(|m| m == value) {
                    s.controls.constraint_mode = Some(value.to_string());
                } else {
                    return Err(bad(name, &s.modes.constraint_modes.join(", ")));
                }
            }
            "awb" => {
                s.controls.awb_enable = match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(bad(name, "on or off")),
                };
                if s.controls.awb_enable {
                    (s.controls.colour_gains, s.controls.colour_temperature) = (None, None);
                }
            }
            "awb_mode" => {
                if s.modes.awb_modes.is_empty() {
                    return Err("the camera tuning defines no AWB modes".to_string());
                }
                if s.modes.awb_modes.iter().any(|m| m == value) {
                    s.controls.awb_mode = Some(value.to_string());
                    s.controls.awb_enable = true;
                    s.controls.colour_gains = None;
                    s.controls.colour_temperature = None;
                } else {
                    return Err(bad(name, &s.modes.awb_modes.join(", ")));
                }
            }
            "red_gain" | "blue_gain" => match value {
                "auto" => {
                    s.controls.colour_gains = None;
                    s.controls.awb_enable = s.controls.colour_temperature.is_none();
                }
                v => {
                    let raw = v
                        .parse::<u32>()
                        .ok()
                        .filter(|g| (250..=8000).contains(g))
                        .ok_or_else(|| bad(name, "milli-gain from 250 to 8000, or auto"))?;
                    let g = f64::from(raw) / 1000.0;
                    // The other gain stays as it is in force: the last manual one, else AWB's
                    // (or the set colour temperature's) on the loop's last step.
                    let (r, b) = s
                        .controls
                        .colour_gains
                        .or(s.wb_in_force)
                        .unwrap_or((1.0, 1.0));
                    s.controls.colour_gains =
                        Some(if name == "red_gain" { (g, b) } else { (r, g) });
                    s.controls.awb_enable = false;
                }
            },
            "colour_temperature" => match value {
                "auto" => {
                    s.controls.colour_temperature = None;
                    s.controls.awb_enable = s.controls.colour_gains.is_none();
                }
                v => {
                    let k = v
                        .parse::<u32>()
                        .ok()
                        .filter(|k| (1000..=20000).contains(k))
                        .ok_or_else(|| bad(name, "kelvin from 1000 to 20000, or auto"))?;
                    s.controls.colour_temperature = Some(f64::from(k));
                    s.controls.colour_gains = None;
                    s.controls.awb_enable = false;
                }
            },
            "flicker" => {
                s.controls.flicker = match value {
                    "off" => Flicker::Off,
                    "50" => Flicker::Mains50,
                    "60" => Flicker::Mains60,
                    "auto" => Flicker::Auto,
                    _ => return Err(bad(name, "off, 50, 60 or auto")),
                };
            }
            "brightness" => {
                s.controls.brightness = picture(name, value, -1.0..=1.0, "a value from -1 to 1")?;
            }
            "contrast" => {
                s.controls.contrast = picture(name, value, 0.0..=4.0, "a value from 0 to 4")?;
            }
            "saturation" => {
                s.controls.saturation = picture(name, value, 0.0..=4.0, "a value from 0 to 4")?;
            }
            "sharpness" => {
                s.sharpness = picture(name, value, 0.0..=4.0, "a value from 0 to 4")?;
            }
            _ => return Err(format!("no control named {name}")),
        }
        s.seq += 1;
        Ok(())
    }

    /// A `set` of exposure or gain on a camera with the loop. A number is manual from `frame`
    /// (the caller posts it); `auto` gives it back to the loop. Returns whether there is a value
    /// to post.
    pub(crate) fn manual(
        &self,
        control: Control,
        value: ControlValue,
        frame: u64,
    ) -> Result<bool, String> {
        let mut s = lock(&self.state);
        let manual = match value {
            ControlValue::Manual(v) => Some(v),
            ControlValue::Auto => None,
            _ => return Err(format!("{} takes a number or auto", control.name())),
        };
        match control {
            // The loop takes it as fixed only for the frames it asks for from `frame` (see
            // `Aaa::step`): its requests for earlier frames stay its own.
            Control::Exposure => {
                s.manual_exposure = manual.map(|v| (v, frame));
                s.posted_exposure = false;
            }
            Control::Gain => {
                s.manual_gain = manual.map(|v| (v, frame));
                s.posted_gain = false;
            }
            other => return Err(format!("{} is not the loop's", other.name())),
        }
        s.seq += 1;
        Ok(manual.is_some())
    }

    /// The complete list of real 3A/ISP controls active for this camera's sensor and tuning,
    /// with accurate ranges, steps, defaults, effective bounds, and current values.
    pub(crate) fn control_specs(&self) -> Vec<AaaControlSpec> {
        let s = lock(&self.state);
        let c = &s.controls;
        let m = &s.modes;
        let on = |b: bool| if b { "on" } else { "off" }.to_string();
        let opt = |v: Option<u64>| v.map_or_else(|| "auto".to_string(), |v| v.to_string());
        let (exp_range, exp_eff) = match s.timing {
            Some(t) => (
                format!("{}..{}", t.exposure_us.0, t.exposure_us.1),
                format!("{}..{}", t.exposure_us.0, t.exposure_effective_max_us),
            ),
            None => ("unknown".to_string(), "unknown".to_string()),
        };
        let (gain_range, gain_eff) = match s.timing.and_then(|t| t.gain_milli) {
            Some((lo, hi)) => (format!("{lo}..{hi}"), format!("{lo}..{hi}")),
            None => ("unknown".to_string(), "unknown".to_string()),
        };
        // A limit above what the frame allows now is that: the loop asks for no more.
        let asked = c.exposure_max.map(|d| d.as_micros() as u64);
        let ceiling = s.timing.map(|t| u64::from(t.exposure_effective_max_us));
        let exposure_max = match (asked, ceiling) {
            (Some(asked), Some(ceiling)) if asked > ceiling => (Some(ceiling), Some(asked)),
            _ => (asked, None),
        };
        let mut out = Vec::with_capacity(NAMES.len());
        out.push(AaaControlSpec {
            name: "ae",
            unit: "-",
            range: "flag".to_string(),
            step: "unknown".to_string(),
            default: "on".to_string(),
            effective: "unknown".to_string(),
            auto: false,
            value: on(c.ae_enable),
            asked: None,
        });
        out.push(AaaControlSpec {
            name: "ev",
            unit: "stops",
            range: "-8..8".to_string(),
            step: "unknown".to_string(),
            default: "0.00".to_string(),
            effective: "unknown".to_string(),
            auto: false,
            value: format!("{:.2}", c.ev),
            asked: None,
        });
        out.push(AaaControlSpec {
            name: "ae_exposure_max_us",
            unit: "us",
            range: exp_range,
            step: "unknown".to_string(),
            default: "auto".to_string(),
            effective: exp_eff,
            auto: true,
            value: opt(exposure_max.0),
            asked: exposure_max.1.map(|v| v.to_string()),
        });
        out.push(AaaControlSpec {
            name: "ae_gain_max",
            unit: "milli",
            range: gain_range,
            step: "unknown".to_string(),
            default: "auto".to_string(),
            effective: gain_eff,
            auto: true,
            value: opt(c.gain_max.map(|g| (g * 1000.0).round() as u64)),
            asked: None,
        });
        if !m.exposure_modes.is_empty() {
            let def = if m.default_exposure_mode.is_empty() {
                m.exposure_modes[0].clone()
            } else {
                m.default_exposure_mode.clone()
            };
            let val = c.exposure_mode.clone().unwrap_or_else(|| def.clone());
            out.push(AaaControlSpec {
                name: "exposure_mode",
                unit: "-",
                range: m.exposure_modes.join("|"),
                step: "unknown".to_string(),
                default: def,
                effective: "unknown".to_string(),
                auto: false,
                value: val,
                asked: None,
            });
        }
        if !m.metering_modes.is_empty() {
            let def = if m.default_metering_mode.is_empty() {
                m.metering_modes[0].clone()
            } else {
                m.default_metering_mode.clone()
            };
            let val = c.metering_mode.clone().unwrap_or_else(|| def.clone());
            out.push(AaaControlSpec {
                name: "metering_mode",
                unit: "-",
                range: m.metering_modes.join("|"),
                step: "unknown".to_string(),
                default: def,
                effective: "unknown".to_string(),
                auto: false,
                value: val,
                asked: None,
            });
        }
        if !m.constraint_modes.is_empty() {
            let def = if m.default_constraint_mode.is_empty() {
                m.constraint_modes[0].clone()
            } else {
                m.default_constraint_mode.clone()
            };
            let val = c.constraint_mode.clone().unwrap_or_else(|| def.clone());
            out.push(AaaControlSpec {
                name: "constraint_mode",
                unit: "-",
                range: m.constraint_modes.join("|"),
                step: "unknown".to_string(),
                default: def,
                effective: "unknown".to_string(),
                auto: false,
                value: val,
                asked: None,
            });
        }
        if !m.monochrome {
            out.push(AaaControlSpec {
                name: "awb",
                unit: "-",
                range: "flag".to_string(),
                step: "unknown".to_string(),
                default: "on".to_string(),
                effective: "unknown".to_string(),
                auto: false,
                value: on(c.awb_enable),
                asked: None,
            });
            if !m.awb_modes.is_empty() {
                let def = if m.default_awb_mode.is_empty() {
                    m.awb_modes[0].clone()
                } else {
                    m.default_awb_mode.clone()
                };
                let val = c.awb_mode.clone().unwrap_or_else(|| def.clone());
                out.push(AaaControlSpec {
                    name: "awb_mode",
                    unit: "-",
                    range: m.awb_modes.join("|"),
                    step: "unknown".to_string(),
                    default: def,
                    effective: "unknown".to_string(),
                    auto: false,
                    value: val,
                    asked: None,
                });
            }
            out.push(AaaControlSpec {
                name: "red_gain",
                unit: "milli",
                range: "250..8000".to_string(),
                step: "10".to_string(),
                default: "auto".to_string(),
                effective: "250..8000".to_string(),
                auto: true,
                value: opt(c.colour_gains.map(|g| (g.0 * 1000.0).round() as u64)),
                asked: None,
            });
            out.push(AaaControlSpec {
                name: "blue_gain",
                unit: "milli",
                range: "250..8000".to_string(),
                step: "10".to_string(),
                default: "auto".to_string(),
                effective: "250..8000".to_string(),
                auto: true,
                value: opt(c.colour_gains.map(|g| (g.1 * 1000.0).round() as u64)),
                asked: None,
            });
            out.push(AaaControlSpec {
                name: "colour_temperature",
                unit: "K",
                range: "1000..20000".to_string(),
                step: "50".to_string(),
                default: "auto".to_string(),
                effective: "1000..20000".to_string(),
                auto: true,
                value: opt(c.colour_temperature.map(|k| k.round() as u64)),
                asked: None,
            });
        }
        out.push(AaaControlSpec {
            name: "flicker",
            unit: "-",
            range: "off|50|60|auto".to_string(),
            step: "unknown".to_string(),
            default: "off".to_string(),
            effective: "unknown".to_string(),
            auto: true,
            value: flicker_name(c.flicker).to_string(),
            asked: None,
        });
        out.push(AaaControlSpec {
            name: "brightness",
            unit: "-",
            range: "-1..1".to_string(),
            step: "unknown".to_string(),
            default: "0.00".to_string(),
            effective: "unknown".to_string(),
            auto: false,
            value: format!("{:.2}", c.brightness),
            asked: None,
        });
        out.push(AaaControlSpec {
            name: "contrast",
            unit: "-",
            range: "0..4".to_string(),
            step: "unknown".to_string(),
            default: "1.00".to_string(),
            effective: "unknown".to_string(),
            auto: false,
            value: format!("{:.2}", c.contrast),
            asked: None,
        });
        if !m.monochrome {
            out.push(AaaControlSpec {
                name: "saturation",
                unit: "-",
                range: "0..4".to_string(),
                step: "unknown".to_string(),
                default: "1.00".to_string(),
                effective: "unknown".to_string(),
                auto: false,
                value: format!("{:.2}", c.saturation),
                asked: None,
            });
        }
        out.push(AaaControlSpec {
            name: "sharpness",
            unit: "-",
            range: "0..4".to_string(),
            step: "unknown".to_string(),
            default: "1.00".to_string(),
            effective: "unknown".to_string(),
            auto: false,
            value: format!("{:.2}", s.sharpness),
            asked: None,
        });
        out
    }

    #[cfg(test)]
    pub(crate) fn shown(&self, name: &str) -> String {
        self.control_specs()
            .into_iter()
            .find(|c| c.name == name)
            .map_or_else(|| "-".to_string(), |c| c.value)
    }

    /// Whether exposure (or gain) is left to the loop now.
    pub(crate) fn is_auto(&self, control: Control) -> bool {
        let s = lock(&self.state);
        match control {
            Control::Exposure => s.manual_exposure.is_none(),
            Control::Gain => s.manual_gain.is_none(),
            _ => false,
        }
    }

    /// The capture thread: the sensor's ranges and delays, when they change.
    /// Keeps what the loop settled on, as its ISP thread ends.
    pub(crate) fn keep_warm(&self, warm: Option<WarmStart>) {
        lock(&self.state).warm = warm;
    }

    /// Whether a client has set any of the loop's controls, or the exposure or gain by hand.
    pub(crate) fn is_changed(&self) -> bool {
        let s = lock(&self.state);
        s.controls != Controls::default()
            || s.sharpness != LinkState::default().sharpness
            || s.manual_exposure.is_some()
            || s.manual_gain.is_some()
    }

    /// The loop as a service starts it: no control set, nothing settled on. What the tuning and
    /// the sensor gave stays.
    pub(crate) fn forget_changes(&self) {
        let mut s = lock(&self.state);
        *s = LinkState {
            modes: std::mem::take(&mut s.modes),
            seq: s.seq + 1,
            timing: s.timing,
            flips: (false, false),
            ..LinkState::default()
        };
    }

    /// Whether the loop has kept what it settled on.
    pub(crate) fn has_warm(&self) -> bool {
        lock(&self.state).warm.is_some()
    }

    /// What the loop settled on before, once: a mode switch's attempt starts from it.
    pub(crate) fn take_warm(&self) -> Option<WarmStart> {
        lock(&self.state).warm.take()
    }

    /// Reads the kept warm start without consuming it, so the capture side can seed the new mode's
    /// initial sensor exposure and gain before the ISP thread opens.
    pub(crate) fn peek_warm(&self) -> Option<WarmStart> {
        lock(&self.state).warm
    }

    /// Manual exposure (us) and gain (milli) currently fixed on the loop, if any.
    pub(crate) fn manual_values(&self) -> (Option<u32>, Option<u32>) {
        let s = lock(&self.state);
        (
            s.manual_exposure.map(|(v, _)| v),
            s.manual_gain.map(|(v, _)| v),
        )
    }

    /// Resets per-stream scheduling state at the start of a new capture attempt (mode switch or
    /// reconnect), before frame 0 reaches the ISP thread:
    /// - installs the new mode's `timing` and `flips` so frame 0 builds the controller once for
    ///   the right limits;
    /// - drops any stale sensor request (`pending`) and resets `newest_target` (new streams start
    ///   at frame 0);
    /// - rebases active manual exposure/gain to frame 0 so manual overrides hold immediately on
    ///   the new stream instead of waiting for the previous stream's high frame number.
    pub(crate) fn begin_stream(
        &self,
        timing: Option<SensorTiming>,
        flips: (bool, bool),
        initial_applied: bool,
    ) {
        let mut s = lock(&self.state);
        s.timing = timing;
        s.flips = flips;
        s.pending = None;
        s.newest_target = 0;
        if let Some((v, _)) = s.manual_exposure {
            s.manual_exposure = Some((v, 0));
        }
        if let Some((v, _)) = s.manual_gain {
            s.manual_gain = Some((v, 0));
        }
        s.posted_exposure = initial_applied && s.manual_exposure.is_some();
        s.posted_gain = initial_applied && s.manual_gain.is_some();
    }

    /// Updates the active sensor flip flags so lens shading matches the flipped frame.
    pub(crate) fn set_flips(&self, flips: (bool, bool)) {
        let mut s = lock(&self.state);
        if s.flips != flips {
            s.flips = flips;
            s.seq += 1;
        }
    }

    /// Updates the sensor's timing; returns `true` when it changed.
    pub(crate) fn set_timing(&self, timing: Option<SensorTiming>) -> bool {
        let mut s = lock(&self.state);
        if s.timing != timing {
            s.timing = timing;
            return true;
        }
        false
    }

    /// The capture thread: the loop's newest request, with a manual value in place of the loop's
    /// for every frame from the one it was set for. `None` when there is none.
    pub(crate) fn take_request(&self) -> Option<[Update; 2]> {
        let mut s = lock(&self.state);
        let mut updates = s.pending.take()?;
        for u in &mut updates {
            let manual = match u.control {
                Control::Exposure => s.manual_exposure,
                Control::Gain => s.manual_gain,
                _ => None,
            };
            if let Some((v, from)) = manual
                && u.frame >= from
            {
                u.value = ControlValue::Manual(v);
            }
            s.newest_target = s.newest_target.max(u.frame);
        }
        Some(updates)
    }

    /// The capture thread, at frame `at`: the manual exposure and gain to post for their own
    /// frames, once each, into `out` (one update per frame, cleared first). A manual value is
    /// posted for its frame F and for every frame after it a loop request already went out for,
    /// so no loop value queued before the set lands on or after F. It does not wait for a loop
    /// request that names F: the loop asks only on frames its ISP made, and when frames go
    /// without (a slow soft ISP, statistics every Nth frame) no request may name F, which put
    /// the manual value on F+1 on the board. Requests after this carry the manual value
    /// ([`Self::take_request`]). It is posted as soon as it is set: the controls' schedule holds
    /// it for its frame (a sensor with frame-addressed posts writes it in time itself).
    ///
    /// Only frames from `at` (the newest frame read) on: a frame before it has begun, and a value
    /// posted for it changes nothing. A set names frame 0 for "from the next frame", and the loop's
    /// newest request may be thousands of frames past it: posting each of those, one request of
    /// sensor calls apiece, on the thread that reads the frames, stopped the frames for 31 s on
    /// Raze #2 (2026-12-10 05:54:58). The loop asks only a few frames ahead (its control delays),
    /// so at most [`MANUAL_AHEAD`] go out, the newest kept.
    pub(crate) fn take_manual(&self, out: &mut Vec<Update>, at: u64) {
        out.clear();
        let mut s = lock(&self.state);
        let newest = s.newest_target;
        let mut due = |manual: Option<(u32, u64)>, posted: &mut bool, control| {
            let Some((value, from)) = manual else { return };
            if *posted {
                return;
            }
            *posted = true;
            let start = from.max(at);
            let end = newest.max(start);
            let start = start.max(end.saturating_sub(MANUAL_AHEAD - 1));
            for frame in start..=end {
                out.push(Update {
                    control,
                    value: ControlValue::Manual(value),
                    frame,
                });
            }
        };
        let LinkState {
            manual_exposure,
            manual_gain,
            posted_exposure,
            posted_gain,
            ..
        } = &mut *s;
        due(*manual_exposure, posted_exposure, Control::Exposure);
        due(*manual_gain, posted_gain, Control::Gain);
    }

    /// Current sequence counter of the link's controls (increments on every `set` or `manual`).
    fn seq(&self) -> u64 {
        lock(&self.state).seq
    }

    /// The ISP thread: the controls, copied into `into` when they changed since `seen`; the
    /// sensor's timing and flips; and the manual exposure and gain with the frame each is manual
    /// from.
    fn read(&self, seen: &mut u64, into: &mut Controls) -> Read {
        let s = lock(&self.state);
        if s.seq != *seen {
            *seen = s.seq;
            into.clone_from(&s.controls);
        }
        Read {
            timing: s.timing,
            flips: s.flips,
            exposure: s.manual_exposure,
            gain: s.manual_gain,
            sharpness: s.sharpness,
        }
    }

    /// The ISP thread: leaves a request for the capture thread (replacing one not yet taken).
    fn request(&self, updates: [Update; 2]) {
        lock(&self.state).pending = Some(updates);
    }

    /// The ISP thread: the red and blue gains in force on this step, as multiples of green's.
    fn in_force(&self, gains: (f64, f64)) {
        lock(&self.state).wb_in_force = Some(gains);
    }
}

/// What the ISP thread reads from the link each frame.
struct Read {
    timing: Option<SensorTiming>,
    flips: (bool, bool),
    exposure: Option<(u32, u64)>,
    gain: Option<(u32, u64)>,
    sharpness: f64,
}

fn flicker_name(f: Flicker) -> &'static str {
    match f {
        Flicker::Off => "off",
        Flicker::Mains50 => "50",
        Flicker::Mains60 => "60",
        Flicker::Period(_) => "period",
        Flicker::Auto => "auto",
    }
}

/// The camera configuration the loop runs against: the sensor's limits at the rate in force (the
/// rate is fixed: AE never lengthens a frame), its delays, flip orientation, and the frames it
/// leaves unmetered.
fn camera_config(
    timing: &SensorTiming,
    fps_milli: u32,
    monochrome: bool,
    flips: (bool, bool),
    temporal: bool,
) -> Option<CameraConfig> {
    if fps_milli == 0 {
        return None;
    }
    let frame = Duration::from_nanos(1_000_000_000_000 / u64::from(fps_milli));
    let (min_us, _) = timing.exposure_us;
    let max_us = timing.exposure_effective_max_us.max(min_us);
    let (gain_lo, gain_hi) = timing.gain_milli.unwrap_or((1000, 16_000));
    let (exposure, gain, frame_length) = timing.delays;
    let config = CameraConfig {
        exposure_limits: (
            Duration::from_micros(u64::from(min_us.max(1))),
            Duration::from_micros(u64::from(max_us.max(1))),
        ),
        exposure_margin: Duration::ZERO,
        frame_duration_limits: (frame, frame),
        analogue_gain_limits: (
            f64::from(gain_lo.max(1)) / 1000.0,
            f64::from(gain_hi.max(gain_lo.max(1))) / 1000.0,
        ),
        delays: ControlDelays {
            exposure,
            analogue_gain: gain,
            frame_duration: frame_length,
            issue_latency: ISSUE_LATENCY,
        },
        unsettled_frames: UNSETTLED,
        hflip: flips.0,
        vflip: flips.1,
        monochrome,
        temporal_denoise: temporal,
        ..CameraConfig::default()
    };
    config.validate().ok().map(|()| config)
}

/// Applies the user sharpness multiplier (`0.0` off, `1.0` as tuned, otherwise scaled) to `settings`.
fn apply_sharpness(settings: &mut IspSettings, sharpness: f64) {
    if sharpness == 0.0 {
        settings.sharpen = None;
    } else if (sharpness - 1.0).abs() > 1e-6 {
        match settings.sharpen.as_mut() {
            Some(sh) => sh.strength *= sharpness,
            None => {
                settings.sharpen = Some(styx_aaa::SharpenParams {
                    threshold: 1.0,
                    strength: sharpness,
                    limit: 1.0,
                });
            }
        }
    }
}

/// Whether a sensor's actual exposure/gain is already close enough to a start request (accounting
/// for whole-line exposure and fractional analogue-gain quantization).
fn sensor_close(asked: u32, actual: u32, abs_tol: u32) -> bool {
    let diff = asked.abs_diff(actual);
    diff <= abs_tol || u64::from(diff) * 50 <= u64::from(asked.max(actual))
}

/// When `Controller::start()` produced a sensor request that differs from what the sensor is
/// already running on `raw`, posts it on `link` for `id + lead`. `Controller::process()` suppresses
/// requests that repeat `start()`'s `last_request`, so posting here guarantees a warm-started or
/// AE-off stream actually moves the sensor instead of leaving it at a mismatched exposure/gain with
/// permanent digital gain compensation.
fn maybe_post_start(
    start: &styx_controller::Start,
    raw: &styx_controls::FrameMetadata,
    id: u64,
    lead: u64,
    link: &Link,
) {
    let Some(u) = start.updates else {
        return;
    };
    let (ControlValue::Manual(exp_us), ControlValue::Manual(gain_milli)) =
        (u.exposure.value, u.gain.value)
    else {
        return;
    };
    if sensor_close(exp_us, raw.exposure_us, 20)
        && sensor_close(gain_milli, raw.analogue_gain_milli, 65)
    {
        return;
    }
    let mut exposure = u.exposure;
    let mut gain = u.gain;
    exposure.frame = id + lead;
    gain.frame = id + lead;
    link.request([exposure, gain]);
}

/// The loop on the ISP thread: the controller, the frame's statistics and what it was built for.
pub(crate) struct Aaa {
    tuning: Tuning,
    monochrome: bool,
    /// The back end's temporal denoise runs on the frames: spatial denoise takes its tuned "with
    /// TDN" values and the settings carry the temporal ones (see [`Self::set_temporal`]).
    temporal: bool,
    controller: Option<Controller>,
    /// What the controller was built for: the sensor's timing, the rate, the active flips and
    /// whether temporal denoise runs.
    built_for: Option<(SensorTiming, u32, (bool, bool), bool)>,
    /// The statistics of the frame being processed, filled by the ISP that made it.
    pub(crate) stats: Statistics,
    /// The soft ISP filled [`Self::stats`] for the frame just made.
    pub(crate) soft_counted: bool,
    /// Statistics on one frame in this many; frames made since the last ones.
    every: u32,
    since: u32,
    meta: FrameMetadata,
    seen: u64,
    /// The first frame id of this stream (the loop counts frames from it).
    first: Option<u64>,
    /// How many frames past the one processed the loop's requests are for (its last request's).
    lead: u64,
    status: AaaStatus,
    /// Where the first controller starts from: what the loop settled on before a mode switch.
    seed: Option<WarmStart>,
}

impl Aaa {
    /// A loop with `tuning`, built once the capture thread has said the sensor's timing.
    /// `every` and `rows`: the statistics' sampling as it runs (see [`AaaStatus::stats_every`]).
    /// `seed`: what the loop settled on before a mode switch, for the first controller to start
    /// from (converted to the new mode by the controller's warm start).
    pub(crate) fn new(
        tuning: Tuning,
        monochrome: bool,
        described: String,
        every: u32,
        rows: u32,
        seed: Option<WarmStart>,
    ) -> Self {
        Self {
            tuning,
            monochrome,
            temporal: false,
            controller: None,
            built_for: None,
            stats: Statistics::new(
                styx_aaa::ZoneGrid::new(0, 0),
                None,
                styx_aaa::Histogram::default(),
                None,
            ),
            soft_counted: false,
            every: every.max(1),
            // The first frame made takes them.
            since: u32::MAX,
            meta: FrameMetadata::new(0, Duration::ZERO, 1.0, Duration::ZERO),
            seen: u64::MAX,
            first: None,
            lead: LEAD,
            status: AaaStatus {
                running: true,
                stats_every: every.max(1),
                stats_rows: rows,
                tuning: Some(described),
                seeded: seed.is_some(),
                ..AaaStatus::default()
            },
            seed,
        }
    }

    /// The brightness and contrast the loop applies now: with the tuning, they decide
    /// [`Aaa::tone_curve`].
    pub(crate) fn picture(&self) -> (f64, f64) {
        (self.meta.controls.brightness, self.meta.controls.contrast)
    }

    /// The curve the ISP's pictures are made with, short of the per-frame contrast stretch: the
    /// tuning's gamma curve (the contrast algorithm's default without one) with the brightness and
    /// contrast controls in force, as the contrast algorithm composes them. `None` when it does
    /// not fit a [`ToneCurve`] (more than its knots). The stretch, when the tuning turns it on,
    /// moves the curve by a small affine part per frame that is not in it.
    pub(crate) fn tone_curve(&self) -> Option<ToneCurve> {
        let default;
        let gamma = match &self.tuning.contrast {
            Some(contrast) => &contrast.gamma_curve,
            None => {
                default = styx_aaa::tuning::ContrastTuning::default().gamma_curve;
                &default
            }
        };
        let (b, c) = self.picture();
        let points = gamma.points();
        if points.len() > MAX_TONE_KNOTS {
            return None;
        }
        let mut knots = [(0.0, 0.0); MAX_TONE_KNOTS];
        for (knot, &(x, y)) in knots.iter_mut().zip(points) {
            let y = if b != 0.0 || c != 1.0 {
                ((y - 0.5) * c + 0.5 + b).clamp(0.0, 1.0)
            } else {
                y
            };
            *knot = (x, y);
        }
        ToneCurve::from_unit_points(&knots[..points.len()])
    }

    /// Whether the back end's temporal denoise runs on the frames. A change builds the controller
    /// again on the next step, from what it had settled on (its warm start), so spatial and colour
    /// denoise move to the values tuned for it and the settings carry the temporal ones or none.
    pub(crate) fn set_temporal(&mut self, on: bool) {
        self.temporal = on;
    }

    /// The frame about to be made takes the statistics: one in [`Self::new`]'s `every`, counted
    /// from the last frame that took them (a frame that should have and was not made leaves the
    /// next one due).
    pub(crate) fn due(&self) -> bool {
        self.since.saturating_add(1) >= self.every
    }

    /// A frame was made: with the statistics (`counted`), or without.
    pub(crate) fn made(&mut self, counted: bool) {
        self.since = if counted {
            0
        } else {
            self.since.saturating_add(1)
        };
    }

    /// Whether any control on `link` changed since the last [`Self::step`].
    pub(crate) fn has_control_changes(&self, link: &Link) -> bool {
        link.seq() != self.seen
    }

    /// The status as the loop has it now.
    pub(crate) fn status(&self) -> &AaaStatus {
        &self.status
    }

    /// Seeds `settings` (black level, warm-started white balance, lens shading, CCM, gamma,
    /// sharpness) before frame 0 is processed and before `be_stats` chooses its black level. Also
    /// starts the controller once for the new mode's timing so frame 0 does not render with neutral
    /// `black_level = 0` or rebuild a second time on the next metered frame.
    pub(crate) fn initial_settings(
        &mut self,
        link: &Link,
        id: u64,
        raw: &styx_controls::FrameMetadata,
        fps_milli: u32,
        settings: &mut IspSettings,
    ) {
        let read = link.read(&mut self.seen, &mut self.meta.controls);
        let fps = if raw.achieved_fps_milli != 0 {
            raw.achieved_fps_milli
        } else {
            fps_milli
        };
        if let Some(timing) = read.timing
            && let Some(config) =
                camera_config(&timing, fps, self.monochrome, read.flips, self.temporal)
            && let Ok(mut c) = Controller::new(&self.tuning, config)
        {
            c.set_warm_start(self.seed.take());
            if let Ok(start) = c.start() {
                maybe_post_start(&start, raw, id, self.lead, link);
                settings.clone_from(&start.isp);
                apply_sharpness(settings, read.sharpness);
                if !self.monochrome
                    && !self.meta.controls.awb_enable
                    && let Some((r, b)) = self.meta.controls.colour_gains
                {
                    settings.wb = [r, 1.0, b];
                }
                self.controller = Some(c);
                self.built_for = Some((timing, fps, read.flips, self.temporal));
                self.first = Some(id);
                return;
            }
        }
        // Fallback when sensor timing is not yet known: still apply the tuning's black level so
        // frame 0 and its raw statistics do not start at black = 0.
        if let Some(bl) = &self.tuning.black_level {
            let min = bl.r.min(bl.g).min(bl.b);
            settings.black_level = min;
            if (bl.r - min).abs() > 1e-9 || (bl.g - min).abs() > 1e-9 || (bl.b - min).abs() > 1e-9 {
                settings.black_channels = Some([bl.r, bl.g, bl.g, bl.b]);
            }
        }
        apply_sharpness(settings, read.sharpness);
    }

    /// One frame's step: `raw` is the frame [`Self::stats`] were taken from (id and metadata). The
    /// controller runs, its request is left on `link`, and `settings` takes the settings for the
    /// next frame. Returns whether it ran.
    pub(crate) fn step(
        &mut self,
        link: &Link,
        id: u64,
        raw: &styx_controls::FrameMetadata,
        fps_milli: u32,
        settings: &mut IspSettings,
    ) -> bool {
        let read = link.read(&mut self.seen, &mut self.meta.controls);
        // A manual value is fixed for the loop once its requests are for frames from the one it
        // was set for; until then the loop's own values go on (the capture thread puts the manual
        // value in its requests for those frames, `Link::take_request`).
        let from = |m: Option<(u32, u64)>| m.filter(|&(_, f)| id + self.lead >= f).map(|(v, _)| v);
        self.meta.controls.exposure =
            from(read.exposure).map(|us| Duration::from_micros(u64::from(us)));
        self.meta.controls.analogue_gain = from(read.gain).map(|m| f64::from(m) / 1000.0);
        let timing = read.timing;
        let fps = if raw.achieved_fps_milli != 0 {
            raw.achieved_fps_milli
        } else {
            fps_milli
        };
        let Some(timing) = timing else {
            self.note("waiting for the sensor's ranges");
            return false;
        };
        let built = (timing, fps, read.flips, self.temporal);
        if self.built_for != Some(built) || self.controller.is_none() {
            // A new rate, flip orientation or mode: the loop starts again from what it had settled on.
            let warm = self
                .controller
                .as_ref()
                .and_then(Controller::warm_state)
                .or_else(|| self.seed.take());
            let Some(config) =
                camera_config(&timing, fps, self.monochrome, read.flips, self.temporal)
            else {
                self.note("the sensor's ranges give no exposure for the rate");
                return false;
            };
            match Controller::new(&self.tuning, config) {
                Ok(mut c) => {
                    c.set_warm_start(warm);
                    match c.start() {
                        Ok(start) => {
                            maybe_post_start(&start, raw, id, self.lead, link);
                            self.controller = Some(c);
                            self.built_for = Some(built);
                            self.first = Some(id);
                        }
                        Err(e) => {
                            self.note(&format!("the tuning does not start: {e}"));
                            self.controller = None;
                            return false;
                        }
                    }
                }
                Err(e) => {
                    self.note(&format!("the tuning does not run: {e}"));
                    self.controller = None;
                    return false;
                }
            }
        }
        let Some(controller) = self.controller.as_mut() else {
            return false;
        };
        let first = *self.first.get_or_insert(id);
        if id < first {
            // The stream started again: count from here.
            self.first = Some(id);
        }
        let first = self.first.unwrap_or(first);
        self.meta.frame = id - first;
        self.meta.exposure = Duration::from_micros(u64::from(raw.exposure_us));
        self.meta.analogue_gain = f64::from(raw.analogue_gain_milli.max(1)) / 1000.0;
        self.meta.digital_gain = 1.0;
        self.meta.frame_duration = Duration::from_nanos(1_000_000_000_000 / u64::from(fps.max(1)));
        let step = match controller.process(&self.stats, &self.meta) {
            Ok(step) => step,
            Err(e) => {
                let why = format!("the loop stopped on a frame: {e}");
                self.note(&why);
                return false;
            }
        };
        if let Some(u) = step.updates {
            let mut exposure = u.exposure;
            let mut gain = u.gain;
            exposure.frame += first;
            gain.frame += first;
            self.lead = exposure.frame.saturating_sub(id);
            link.request([exposure, gain]);
        }
        settings.clone_from(step.isp);
        apply_sharpness(settings, read.sharpness);
        let c = &self.meta.controls;
        let p = step.params;
        let s = &mut self.status;
        s.reason = None;
        s.ae = c.ae_enable && !(c.exposure.is_some() && c.analogue_gain.is_some());
        s.awb = c.awb_enable;
        s.flicker = flicker_name(c.flicker);
        s.ae_settled = s.ae.then_some(p.ae.locked);
        let g = p.colour_gains[1].max(1e-6);
        if !self.monochrome {
            link.in_force((p.colour_gains[0] / g, p.colour_gains[2] / g));
        }
        s.wb_milli = Some((
            (p.colour_gains[0] / g * 1000.0).round() as u32,
            (p.colour_gains[2] / g * 1000.0).round() as u32,
        ));
        s.colour_temperature = Some(p.colour_temperature.round() as u32);
        s.awb_outside_milli = p
            .awb
            .outside
            .map(|(r, b)| ((r * 1000.0).round() as u32, (b * 1000.0).round() as u32));
        true
    }

    /// What the loop has settled on, for a later attempt to start from.
    pub(crate) fn warm(&self) -> Option<WarmStart> {
        self.controller
            .as_ref()
            .and_then(Controller::warm_state)
            .or(self.seed)
    }

    fn note(&mut self, why: &str) {
        if self.status.reason.as_deref() != Some(why) {
            self.status.reason = Some(why.to_string());
        }
    }
}

/// Whether `next` moved from `applied` by more than [`SETTLE`]: the soft ISP applies settings only
/// then.
pub(crate) fn moved(applied: &IspSettings, next: &IspSettings) -> bool {
    let rel = |a: f64, b: f64| (a - b).abs() > SETTLE * a.abs().max(b.abs()).max(1e-9);
    let abs = |a: f64, b: f64| (a - b).abs() > SETTLE;
    let slices =
        |a: &[f64], b: &[f64]| a.len() != b.len() || a.iter().zip(b).any(|(x, y)| abs(*x, *y));
    if applied.wb.iter().zip(&next.wb).any(|(a, b)| rel(*a, *b))
        || rel(applied.digital_gain, next.digital_gain)
        || abs(applied.black_level, next.black_level)
        || applied.black_channels != next.black_channels
        || applied.ccm.iter().zip(&next.ccm).any(|(a, b)| abs(*a, *b))
        || applied.denoise != next.denoise
        || applied.sharpen != next.sharpen
    {
        return true;
    }
    let gamma = match (&applied.gamma, &next.gamma) {
        (None, None) => false,
        (Some(a), Some(b)) => {
            let (a, b) = (a.points(), b.points());
            a.len() != b.len() || a.iter().zip(b).any(|(p, q)| abs(p.0, q.0) || abs(p.1, q.1))
        }
        _ => true,
    };
    let shading = match (&applied.lens_shading, &next.lens_shading) {
        (None, None) => false,
        (Some(a), Some(b)) => {
            (a.width, a.height) != (b.width, b.height)
                || slices(&a.r, &b.r)
                || slices(&a.g, &b.g)
                || slices(&a.b, &b.b)
        }
        _ => true,
    };
    gamma || shading
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The board's case (3A proof 1, M.2): the loop asks only on the frames its ISP made, every
    /// other one, for `id + 4`; a manual exposure is set for frame F, which no request names. The
    /// camera's schedule is modelled as the native one: values queued by frame, the one in force
    /// on a frame the newest queued at or before it. Frame F has the manual value, every frame
    /// after it too, and none before it.
    #[test]
    fn the_statistics_are_due_on_one_frame_in_every_and_a_missed_one_leaves_the_next_due() {
        let mut aaa = Aaa::new(Tuning::default(), false, "defaults".into(), 4, 4, None);
        assert_eq!((aaa.status().stats_every, aaa.status().stats_rows), (4, 4));
        // The first frame made takes them; then one in 4.
        let mut taken = Vec::new();
        for frame in 0..12 {
            let due = aaa.due();
            if due {
                taken.push(frame);
            }
            aaa.made(due);
        }
        assert_eq!(taken, [0, 4, 8]);
        // Due on frame 12 but not counted (the frame was made without them): 13 is due.
        assert!(aaa.due());
        aaa.made(false);
        assert!(aaa.due());
        aaa.made(true);
        assert!(!aaa.due());
        // Every frame.
        let mut every = Aaa::new(Tuning::default(), false, "defaults".into(), 1, 2, None);
        for _ in 0..3 {
            assert!(every.due());
            every.made(true);
        }
    }

    #[test]
    fn a_manual_exposure_lands_on_its_frame_when_the_loop_skips_frames() {
        let link = Link::default();
        link.set_timing(Some(SensorTiming {
            exposure_us: (10, 10_000),
            exposure_effective_max_us: 10_000,
            gain_milli: Some((1000, 16_000)),
            frame_rate_milli: None,
            delays: (2, 2, 2),
        }));
        let from = 40;
        let mut queued = std::collections::BTreeMap::new();
        let mut manual: Vec<Update> = Vec::new();
        for at in 1..80u64 {
            if at == 10 {
                link.manual(Control::Exposure, ControlValue::Manual(4000), from)
                    .unwrap();
            }
            // The ISP made only odd frames: only they ask.
            if at % 2 == 1 {
                link.request([
                    update(Control::Exposure, 5000 + at as u32, at + 4),
                    update(Control::Gain, 1000, at + 4),
                ]);
            }
            if let Some(posted) = link.take_request() {
                for u in posted {
                    if u.control == Control::Exposure {
                        queued.insert(u.frame, u.value);
                    }
                }
            }
            link.take_manual(&mut manual, at);
            for u in &manual {
                queued.insert(u.frame, u.value);
            }
        }
        let in_force = |frame: u64| *queued.range(..=frame).next_back().unwrap().1;
        for frame in 20..from {
            assert_ne!(in_force(frame), ControlValue::Manual(4000), "frame {frame}");
        }
        for frame in from..80 {
            assert_eq!(in_force(frame), ControlValue::Manual(4000), "frame {frame}");
        }
    }

    fn update(control: Control, value: u32, frame: u64) -> Update {
        Update {
            control,
            value: ControlValue::Manual(value),
            frame,
        }
    }

    #[test]
    fn a_manual_value_replaces_the_loops_from_its_frame_on_and_not_before() {
        let link = Link::default();
        assert_eq!(
            link.manual(Control::Exposure, ControlValue::Manual(5000), 100),
            Ok(true)
        );
        for (frame, want) in [(99, 9000), (100, 5000), (140, 5000)] {
            link.request([
                update(Control::Exposure, 9000, frame),
                update(Control::Gain, 2000, frame),
            ]);
            let got = link.take_request().expect("a request");
            assert_eq!(got[0].value, ControlValue::Manual(want), "frame {frame}");
            assert_eq!(
                got[1].value,
                ControlValue::Manual(2000),
                "gain stays the loop's"
            );
        }
        assert_eq!(link.take_request(), None, "taken once");
        // Back to the loop: its value goes out again.
        assert_eq!(
            link.manual(Control::Exposure, ControlValue::Auto, 150),
            Ok(false)
        );
        link.request([
            update(Control::Exposure, 9000, 160),
            update(Control::Gain, 2000, 160),
        ]);
        assert_eq!(
            link.take_request().expect("a request")[0].value,
            ControlValue::Manual(9000)
        );
    }

    /// `ae on` gives exposure and gain back to the loop, as `awb on` gives the colour gains
    /// back: a manual value set before it, by this client or another, no longer goes out, whether
    /// AE was off or on when it was set. A manual write after it fixes that one control again,
    /// and the other stays the loop's.
    #[test]
    fn ae_on_gives_a_manual_exposure_and_gain_back_to_the_loop_and_a_later_write_fixes_one_again() {
        for ae_off_first in [true, false] {
            let link = Link::default();
            if ae_off_first {
                link.set("ae", "off").expect("ae off");
            }
            // Manual, then auto on.
            assert_eq!(
                link.manual(Control::Exposure, ControlValue::Manual(5000), 100),
                Ok(true)
            );
            assert_eq!(
                link.manual(Control::Gain, ControlValue::Manual(3000), 100),
                Ok(true)
            );
            assert_eq!(link.manual_values(), (Some(5000), Some(3000)));
            link.set("ae", "on").expect("ae on");
            assert_eq!(
                link.manual_values(),
                (None, None),
                "ae off first: {ae_off_first}"
            );
            assert!(link.is_auto(Control::Exposure) && link.is_auto(Control::Gain));
            let mut posts = Vec::new();
            link.take_manual(&mut posts, 0);
            assert!(posts.is_empty(), "no manual value left to post: {posts:?}");
            link.request([
                update(Control::Exposure, 9000, 120),
                update(Control::Gain, 2000, 120),
            ]);
            let got = link.take_request().expect("a request");
            assert_eq!(
                (got[0].value, got[1].value),
                (ControlValue::Manual(9000), ControlValue::Manual(2000)),
                "the loop's own values go out"
            );

            // Auto, then a manual write: that control is fixed, the other stays the loop's.
            assert_eq!(
                link.manual(Control::Exposure, ControlValue::Manual(4000), 130),
                Ok(true)
            );
            assert!(!link.is_auto(Control::Exposure) && link.is_auto(Control::Gain));
            link.request([
                update(Control::Exposure, 9000, 140),
                update(Control::Gain, 2000, 140),
            ]);
            let got = link.take_request().expect("a request");
            assert_eq!(
                (got[0].value, got[1].value),
                (ControlValue::Manual(4000), ControlValue::Manual(2000))
            );
        }
    }

    #[test]
    fn the_loops_controls_take_their_values_and_refuse_others_by_name() {
        let link = Link::default();
        for (name, value) in [
            ("ae", "off"),
            ("ev", "-1.5"),
            ("ae_exposure_max_us", "8000"),
            ("ae_gain_max", "4000"),
            ("red_gain", "1800"),
            ("blue_gain", "1500"),
            ("flicker", "50"),
            ("brightness", "-0.5"),
            ("contrast", "1.5"),
            ("saturation", "1.25"),
        ] {
            link.set(name, value).expect(name);
            assert_eq!(
                link.shown(name),
                match name {
                    "ev" => "-1.50",
                    "brightness" => "-0.50",
                    "contrast" => "1.50",
                    "saturation" => "1.25",
                    _ => value,
                },
                "{name}"
            );
        }
        // The picture controls have no auto: the list says so, and an auto set is refused
        // without changing the value.
        for name in ["brightness", "contrast", "saturation", "sharpness"] {
            let spec = link
                .control_specs()
                .into_iter()
                .find(|c| c.name == name)
                .expect(name);
            assert!(!spec.auto, "{name} lists auto=false");
            let before = link.shown(name);
            let refused = link.set(name, "auto").expect_err(name);
            assert!(
                refused.starts_with(&format!("{name} has no auto: it takes a value from ")),
                "{refused}"
            );
            assert_eq!(link.shown(name), before, "{name} unchanged");
        }
        link.set("brightness", "0.5").expect("brightness +0.5");
        assert_eq!(link.shown("brightness"), "0.50");
        link.set("brightness", "0").expect("brightness 0");
        assert_eq!(link.shown("brightness"), "0.00");
        link.set("brightness", "-0.25").expect("brightness -0.25");
        assert_eq!(link.shown("brightness"), "-0.25");
        assert_eq!(link.shown("awb"), "off", "manual gains turn AWB off");
        link.set("colour_temperature", "auto").expect("auto");
        link.set("red_gain", "auto").expect("auto");
        assert_eq!(link.shown("awb"), "on", "both back to auto: AWB on");
        link.set("colour_temperature", "4000").expect("ct");
        assert_eq!(
            (link.shown("awb").as_str(), link.shown("red_gain").as_str()),
            ("off", "auto")
        );
        for (name, value) in [
            ("ae", "maybe"),
            ("ev", "9"),
            ("ev", "nan"),
            ("ae_gain_max", "0"),
            ("flicker", "55"),
            ("colour_temperature", "100"),
            ("brightness", "-1.5"),
            ("brightness", "1.5"),
            ("brightness", "nan"),
            ("brightness", "inf"),
            ("contrast", "-0.1"),
            ("contrast", "4.5"),
            ("contrast", "nan"),
            ("saturation", "-0.1"),
            ("saturation", "4.5"),
            ("saturation", "inf"),
            ("nope", "1"),
        ] {
            assert!(link.set(name, value).is_err(), "{name} {value}");
        }
    }

    fn timing() -> SensorTiming {
        SensorTiming {
            exposure_us: (10, 66_000),
            exposure_effective_max_us: 8_000,
            gain_milli: Some((1000, 15_500)),
            frame_rate_milli: Some((15_000, 120_000)),
            delays: (2, 2, 2),
        }
    }

    #[test]
    fn the_loop_runs_within_the_rate_in_force_and_the_sensors_delays() {
        let c = camera_config(&timing(), 120_000, false, (false, false), false).expect("a config");
        assert_eq!(c.exposure_limits.1, Duration::from_micros(8_000));
        assert_eq!(c.frame_duration_limits.0, c.frame_duration_limits.1);
        assert_eq!(c.frame_duration_limits.0, Duration::from_nanos(8_333_333));
        assert_eq!((c.delays.exposure, c.delays.analogue_gain), (2, 2));
        assert_eq!(c.analogue_gain_limits, (1.0, 15.5));
        assert!(!c.monochrome);
        assert!(!c.hflip && !c.vflip);
        let flipped =
            camera_config(&timing(), 120_000, true, (true, true), false).expect("mono+flipped");
        assert!(flipped.monochrome);
        assert!(flipped.hflip && flipped.vflip);
        assert!(camera_config(&timing(), 0, false, (false, false), false).is_none());
        assert!(!c.temporal_denoise);
        let temporal =
            camera_config(&timing(), 120_000, false, (false, false), true).expect("temporal");
        assert!(temporal.temporal_denoise);
    }

    #[test]
    fn a_dark_frame_raises_exposure_and_the_request_names_a_frame_after_the_delays() {
        let link = Link::default();
        link.set_timing(Some(timing()));
        let mut aaa = Aaa::new(Tuning::default(), false, "defaults".into(), 1, 2, None);
        let mut settings = IspSettings::neutral(0.0);
        // A dark, grey frame: every zone at 2% of full scale.
        let mut acc = styx_aaa::StatsAccumulator::new(4, 4, 64, 0.99);
        for zy in 0..4 {
            for zx in 0..4 {
                acc.add(zx, zy, 0.02, 0.02, 0.02);
            }
        }
        aaa.stats = acc.finish();
        let raw = styx_controls::FrameMetadata {
            exposure_us: 1000,
            analogue_gain_milli: 1000,
            ..styx_controls::FrameMetadata::default()
        };
        let mut asked = None;
        for id in 1000..1012 {
            assert!(aaa.step(&link, id, &raw, 120_000, &mut settings));
            if let Some(r) = link.take_request() {
                asked = Some(r);
                assert!(
                    r[0].frame >= id + 2,
                    "lands after the delays: {} at {id}",
                    r[0].frame
                );
            }
        }
        let r = asked.expect("AE asked for something");
        let ControlValue::Manual(us) = r[0].value else {
            panic!("a value")
        };
        let ControlValue::Manual(gain) = r[1].value else {
            panic!("a value")
        };
        assert!(us > 1000 || gain > 1000, "brighter: {us} us, {gain} gain");
        assert!(us <= 8000, "within the frame: {us}");
        // AE runs (a scene this dark pins it at its limits, which counts as settled).
        assert!(aaa.status().ae && aaa.status().ae_settled.is_some());
    }

    #[test]
    fn a_manual_red_or_blue_gain_keeps_the_other_at_the_gain_in_force() {
        let link = Link::default();
        link.set_timing(Some(timing()));
        // A colour tuning with an AWB curve (the bundled one), so AWB's gains are not 1.
        let bundled = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../data/tuning");
        let found = styx_tuning::TuningSearch::new([bundled], None).find(Some("ov9782.toml"));
        assert!(!found.is_fallback(), "{}", found.describe());
        let mut aaa = Aaa::new(found.tuning, false, "ov9782".into(), 1, 2, None);
        let mut settings = IspSettings::neutral(0.0);
        // A warm scene: AWB settles on gains other than 1.
        let mut acc = styx_aaa::StatsAccumulator::new(4, 4, 64, 0.99);
        for zy in 0..4 {
            for zx in 0..4 {
                acc.add(zx, zy, 0.30, 0.20, 0.10);
            }
        }
        aaa.stats = acc.finish();
        let raw = styx_controls::FrameMetadata {
            exposure_us: 1000,
            analogue_gain_milli: 1000,
            ..styx_controls::FrameMetadata::default()
        };
        for id in 1000..1012 {
            assert!(aaa.step(&link, id, &raw, 120_000, &mut settings));
        }
        assert!(aaa.status().awb, "AWB on");
        let (_, b) = aaa.status().wb_milli.expect("AWB's gains");
        assert_ne!(
            b, 1000,
            "AWB's blue gain is not 1: the test means something"
        );
        assert_eq!(link.shown("red_gain"), "auto");

        // Red alone: blue stays at AWB's gain in force, not 1.0.
        link.set("red_gain", "2000").expect("red");
        assert_eq!(link.shown("blue_gain"), b.to_string(), "blue kept at AWB's");
        assert_eq!(link.shown("red_gain"), "2000");
        assert_eq!(link.shown("awb"), "off");
        // The loop applies both: red as set, blue as it was.
        aaa.step(&link, 1012, &raw, 120_000, &mut settings);
        let wb = |v: f64| (v / settings.wb[1] * 1000.0).round() as u32;
        assert_eq!((wb(settings.wb[0]), wb(settings.wb[2])), (2000, b));

        // Blue alone next: red stays at its last manual value.
        link.set("blue_gain", "1500").expect("blue");
        assert_eq!(
            (link.shown("red_gain"), link.shown("blue_gain")),
            ("2000".to_string(), "1500".to_string())
        );

        // Back to AWB, then blue alone: red stays at AWB's.
        link.set("awb", "on").expect("awb on");
        aaa.step(&link, 1013, &raw, 120_000, &mut settings);
        let (r_now, _) = aaa.status().wb_milli.expect("AWB's gains");
        link.set("blue_gain", "900").expect("blue");
        assert_eq!(
            link.shown("red_gain"),
            r_now.to_string(),
            "red kept at AWB's"
        );
    }

    #[test]
    fn the_sent_curve_is_the_loops_gamma_and_moves_with_brightness_and_contrast() {
        let link = Link::default();
        link.set_timing(Some(timing()));
        // The per-frame contrast stretch is left out of the sent curve (an affine part of at most
        // `lo_max` / `hi_max` at the ends): off here, the sent curve is the one made, to rounding.
        let tuning = Tuning {
            contrast: Some(styx_aaa::tuning::ContrastTuning {
                ce_enable: false,
                ..styx_aaa::tuning::ContrastTuning::default()
            }),
            ..Tuning::default()
        };
        let mut aaa = Aaa::new(tuning, false, "defaults".into(), 1, 2, None);
        let mut acc = styx_aaa::StatsAccumulator::new(4, 4, 64, 0.99);
        for zy in 0..4 {
            for zx in 0..4 {
                acc.add(zx, zy, 0.25, 0.25, 0.25);
            }
        }
        aaa.stats = acc.finish();
        let raw = styx_controls::FrameMetadata {
            exposure_us: 4000,
            analogue_gain_milli: 1000,
            ..styx_controls::FrameMetadata::default()
        };
        let mut settings = IspSettings::neutral(0.0);
        let mut last = None;
        for (frame, (name, value)) in [
            ("brightness", "0"),
            ("brightness", "0.2"),
            ("contrast", "1.5"),
            ("brightness", "-0.3"),
        ]
        .into_iter()
        .enumerate()
        {
            link.set(name, value).expect(value);
            assert!(aaa.step(&link, frame as u64 + 1, &raw, 120_000, &mut settings));
            let curve = aaa.tone_curve().expect("the default gamma fits");
            let gamma = settings.gamma.as_ref().expect("gamma");
            for x in [0.01, 0.05, 0.18, 0.5, 0.9] {
                let (sent, made) = (curve.encode(x), gamma.eval(x));
                assert!(
                    (sent - made).abs() < 1e-4,
                    "{name}={value}: at {x} sent {sent}, made with {made}"
                );
            }
            assert_ne!(Some(curve), last, "{name}={value} moves the curve");
            last = Some(curve);
        }
    }

    #[test]
    fn brightness_shifts_the_gamma_curve_through_the_loop_even_with_ae_off() {
        let link = Link::default();
        link.set_timing(Some(timing()));
        link.set("ae", "off").expect("ae off");
        let mut aaa = Aaa::new(Tuning::default(), false, "defaults".into(), 1, 2, None);
        let mut acc = styx_aaa::StatsAccumulator::new(4, 4, 64, 0.99);
        for zy in 0..4 {
            for zx in 0..4 {
                acc.add(zx, zy, 0.25, 0.25, 0.25);
            }
        }
        aaa.stats = acc.finish();
        let raw = styx_controls::FrameMetadata {
            exposure_us: 4000,
            analogue_gain_milli: 1000,
            ..styx_controls::FrameMetadata::default()
        };

        let mut neutral = IspSettings::neutral(0.0);
        assert!(aaa.has_control_changes(&link));
        assert!(aaa.step(&link, 1, &raw, 120_000, &mut neutral));
        assert!(!aaa.has_control_changes(&link));
        let y0 = neutral.gamma.as_ref().expect("gamma").eval(0.18);

        link.set("brightness", "0.25").expect("brightness +0.25");
        assert!(aaa.has_control_changes(&link));
        let mut brighter = neutral.clone();
        assert!(aaa.step(&link, 2, &raw, 120_000, &mut brighter));
        assert!(!aaa.has_control_changes(&link));
        let y_hi = brighter.gamma.as_ref().expect("gamma").eval(0.18);
        assert!(moved(&neutral, &brighter), "gamma shift marks ISP dirty");
        assert!(
            ((y_hi - y0) - 0.25).abs() < 0.01,
            "expected +0.25 gamma shift: {y0} -> {y_hi}"
        );

        link.set("brightness", "-0.25").expect("brightness -0.25");
        let mut darker = brighter.clone();
        assert!(aaa.step(&link, 3, &raw, 120_000, &mut darker));
        let y_lo = darker.gamma.as_ref().expect("gamma").eval(0.18);
        assert!(moved(&brighter, &darker), "gamma shift marks ISP dirty");
        assert!(
            ((y0 - y_lo) - 0.25).abs() < 0.01,
            "expected -0.25 gamma shift: {y0} -> {y_lo}"
        );

        // Extreme -1.0 and +1.0 step cleanly and mark changes for recovery.
        for (frame, val) in [(4, "-1.0"), (5, "1.0"), (6, "0.0")] {
            link.set("brightness", val).expect(val);
            assert!(aaa.has_control_changes(&link));
            let mut next = darker.clone();
            assert!(aaa.step(&link, frame, &raw, 120_000, &mut next));
            assert!(!aaa.has_control_changes(&link));
            darker = next;
        }
    }

    #[test]
    fn tuning_modes_and_sharpness_only_expose_what_the_camera_and_tuning_support() {
        let link = Link::default();
        link.set_timing(Some(SensorTiming {
            exposure_us: (10, 50_000),
            exposure_effective_max_us: 8_200,
            gain_milli: Some((1000, 15_500)),
            frame_rate_milli: Some((1000, 120_000)),
            delays: (2, 2, 2),
        }));

        // 1) Colour tuning with explicit AWB modes and AGC modes (mirrors real sensor tunings).
        let mut tuning = Tuning::default();
        let mut awb = styx_aaa::tuning::AwbTuning::default();
        awb.modes.insert(
            "auto".into(),
            styx_aaa::tuning::AwbMode {
                lo: 1700.0,
                hi: 7700.0,
            },
        );
        awb.modes.insert(
            "daylight".into(),
            styx_aaa::tuning::AwbMode {
                lo: 5500.0,
                hi: 6500.0,
            },
        );
        tuning.awb = Some(awb);
        link.set_tuning_modes(&tuning, false);

        let specs = link.control_specs();
        let find = |n: &str| specs.iter().find(|s| s.name == n);
        assert_eq!(find("ae_exposure_max_us").unwrap().range, "10..50000");
        assert_eq!(find("ae_exposure_max_us").unwrap().effective, "10..8200");
        assert_eq!(find("ae_gain_max").unwrap().range, "1000..15500");
        // A limit above what the frame allows now: the one in force, and the one asked beside it.
        for (set, value, asked) in [
            ("50000", "8200", Some("50000")),
            ("8200", "8200", None),
            ("auto", "auto", None),
        ] {
            link.set("ae_exposure_max_us", set).expect(set);
            let specs = link.control_specs();
            let max = specs.iter().find(|s| s.name == "ae_exposure_max_us");
            let max = max.expect("the limit");
            assert_eq!((max.value.as_str(), max.asked.as_deref()), (value, asked));
        }
        assert_eq!(find("red_gain").unwrap().range, "250..8000");
        assert_eq!(find("red_gain").unwrap().step, "10");
        assert_eq!(find("blue_gain").unwrap().range, "250..8000");
        assert_eq!(find("colour_temperature").unwrap().range, "1000..20000");
        assert_eq!(find("colour_temperature").unwrap().step, "50");
        assert_eq!(find("awb_mode").unwrap().range, "auto|daylight");
        assert_eq!(find("exposure_mode").unwrap().range, "long|normal|short");
        assert_eq!(
            find("metering_mode").unwrap().range,
            "centre-weighted|matrix|spot"
        );
        assert_eq!(
            find("constraint_mode").unwrap().range,
            "highlight|normal|shadows"
        );
        assert_eq!(find("sharpness").unwrap().range, "0..4");
        assert_eq!(find("sharpness").unwrap().value, "1.00");

        link.set("awb_mode", "daylight").expect("valid awb_mode");
        assert_eq!(link.shown("awb_mode"), "daylight");
        assert!(link.set("awb_mode", "bogus").is_err());
        link.set("exposure_mode", "short")
            .expect("valid exposure_mode");
        assert_eq!(link.shown("exposure_mode"), "short");
        link.set("metering_mode", "spot")
            .expect("valid metering_mode");
        assert_eq!(link.shown("metering_mode"), "spot");
        link.set("constraint_mode", "shadows")
            .expect("valid constraint_mode");
        assert_eq!(link.shown("constraint_mode"), "shadows");
        link.set("sharpness", "2.5").expect("valid sharpness");
        assert_eq!(link.shown("sharpness"), "2.50");
        assert!(link.set("sharpness", "5.0").is_err());
        assert!(link.set("red_gain", "100").is_err(), "below 250 refused");
        assert!(link.set("red_gain", "9000").is_err(), "above 8000 refused");

        // Sharpness actually drives IspSettings::sharpen through Aaa::step.
        let mut aaa = Aaa::new(Tuning::default(), false, "defaults".into(), 1, 2, None);
        let raw = styx_controls::FrameMetadata {
            exposure_us: 1000,
            analogue_gain_milli: 1000,
            achieved_fps_milli: 120_000,
            ..styx_controls::FrameMetadata::default()
        };
        let mut isp = IspSettings::neutral(0.0);
        assert!(aaa.step(&link, 1, &raw, 120_000, &mut isp));
        assert_eq!(isp.sharpen.expect("sharpen enabled").strength, 2.5);
        link.set("sharpness", "0").expect("sharpness 0");
        assert!(aaa.step(&link, 2, &raw, 120_000, &mut isp));
        assert!(isp.sharpen.is_none(), "sharpness 0 disables sharpening");

        // 2) Default tuning with no [awb.modes] must NOT invent awb_mode.
        link.set_tuning_modes(&Tuning::default(), false);
        assert!(link.control_specs().iter().all(|s| s.name != "awb_mode"));
        assert!(link.set("awb_mode", "daylight").is_err());

        // 3) Monochrome sensor must NOT expose colour-only controls.
        link.set_tuning_modes(&tuning, true);
        let mono_names: Vec<&str> = link.control_specs().iter().map(|s| s.name).collect();
        for colour_only in [
            "awb",
            "awb_mode",
            "red_gain",
            "blue_gain",
            "colour_temperature",
            "saturation",
        ] {
            assert!(
                !mono_names.contains(&colour_only),
                "monochrome camera must not advertise {colour_only}: {mono_names:?}"
            );
            assert!(link.set(colour_only, "auto").is_err());
        }
    }

    #[test]
    fn begin_stream_clears_stale_pending_resets_newest_target_and_rebases_manual() {
        let link = Link::default();
        link.set_timing(Some(timing()));
        // Simulate an active stream at frame 5000 with an in-flight loop request and manual override.
        link.request([
            Update {
                control: Control::Exposure,
                value: ControlValue::Manual(7_000),
                frame: 5_004,
            },
            Update {
                control: Control::Gain,
                value: ControlValue::Manual(1_200),
                frame: 5_004,
            },
        ]);
        let _ = link.take_request(); // advances newest_target to 5004
        link.request([
            Update {
                control: Control::Exposure,
                value: ControlValue::Manual(7_500),
                frame: 5_008,
            },
            Update {
                control: Control::Gain,
                value: ControlValue::Manual(1_300),
                frame: 5_008,
            },
        ]);
        link.manual(Control::Exposure, ControlValue::Manual(3_000), 4_990)
            .expect("manual exposure");
        let mut out = Vec::new();
        link.take_manual(&mut out, 4_990);
        assert!(!out.is_empty());

        // Switch to a new mode whose frame IDs restart at 0 and whose max exposure is shorter.
        let fast_timing = SensorTiming {
            exposure_us: (10, 40_000),
            exposure_effective_max_us: 4_200,
            gain_milli: Some((1000, 15_500)),
            frame_rate_milli: Some((15_000, 213_000)),
            delays: (2, 2, 2),
        };
        link.begin_stream(Some(fast_timing), (true, false), false);

        // Stale pending request from frame 5008 must be cleared.
        assert!(link.take_request().is_none());
        // Manual value is preserved, rebased to frame 0, and newest_target was reset (only 1 update).
        assert_eq!(link.manual_values(), (Some(3_000), None));
        link.take_manual(&mut out, 0);
        assert_eq!(out.len(), 1, "must not spam frames 0..=5004: {out:?}");
        assert_eq!(out[0].frame, 0);
        assert_eq!(out[0].value, ControlValue::Manual(3_000));

        // A subsequent manual set must clear `posted_exposure` so it fires again.
        link.manual(Control::Exposure, ControlValue::Manual(2_500), 12)
            .expect("second manual exposure");
        link.take_manual(&mut out, 0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].frame, 12);
        assert_eq!(out[0].value, ControlValue::Manual(2_500));
    }

    /// The C2 stall on Raze #2: a manual exposure from frame 0 (a set's "from the next frame")
    /// while the loop's newest request is thousands of frames on. Only frames from the newest read
    /// go out, at most `MANUAL_AHEAD` of them, the newest kept; and once.
    #[test]
    fn a_manual_value_from_frame_0_goes_out_for_the_frames_ahead_not_every_frame_since() {
        let link = Link::default();
        link.request([
            update(Control::Exposure, 5000, 11_829),
            update(Control::Gain, 1000, 11_829),
        ]);
        let _ = link.take_request();
        link.manual(Control::Exposure, ControlValue::Manual(157_709), 0)
            .expect("manual exposure");
        let mut out = Vec::new();
        link.take_manual(&mut out, 11_826);
        let frames: Vec<u64> = out.iter().map(|u| u.frame).collect();
        assert_eq!(frames, (11_826..=11_829).collect::<Vec<_>>(), "{out:?}");
        link.take_manual(&mut out, 11_827);
        assert!(out.is_empty(), "posted once: {out:?}");
        // A loop far ahead of the frames read: the newest MANUAL_AHEAD frames.
        link.manual(Control::Exposure, ControlValue::Manual(9_000), 0)
            .expect("manual exposure");
        link.take_manual(&mut out, 100);
        assert_eq!(out.len() as u64, MANUAL_AHEAD, "{out:?}");
        assert_eq!(out.last().map(|u| u.frame), Some(11_829));
    }

    /// A stream up for days: the loop's newest frame in the tens of millions (a day at 120 fps is
    /// 10,368,000 frames), a set from frame 0. The work is the same few updates, made at once.
    /// The frame left out of a set (every board caller: Atlas, the Orion bridge) arrives as 0, as
    /// `set <id> exposure <value> 0` does: from the newest frame read on, never a frame already
    /// read.
    #[test]
    fn a_manual_value_with_the_frame_left_out_goes_out_from_the_newest_frame_read() {
        let link = Link::default();
        link.request([
            update(Control::Exposure, 5000, 5_002),
            update(Control::Gain, 1000, 5_002),
        ]);
        let _ = link.take_request();
        link.manual(Control::Exposure, ControlValue::Manual(157_709), 0)
            .expect("manual exposure with no frame");
        let mut out = Vec::new();
        link.take_manual(&mut out, 5_000);
        let frames: Vec<u64> = out.iter().map(|u| u.frame).collect();
        assert_eq!(frames, vec![5_000, 5_001, 5_002], "{out:?}");
        assert!(
            out.iter().all(|u| u.frame >= 5_000),
            "no frame already read"
        );
    }

    #[test]
    fn a_manual_value_on_a_stream_up_for_days_is_the_same_few_updates() {
        for newest in [10_368_000u64, 41_472_000, u64::MAX / 2] {
            let link = Link::default();
            link.request([
                update(Control::Exposure, 5000, newest),
                update(Control::Gain, 1000, newest),
            ]);
            let _ = link.take_request();
            link.manual(Control::Exposure, ControlValue::Manual(157_709), 0)
                .expect("manual exposure");
            link.manual(Control::Gain, ControlValue::Manual(8_000), 0)
                .expect("manual gain");
            let mut out = Vec::new();
            let started = std::time::Instant::now();
            link.take_manual(&mut out, newest - 3);
            let took = started.elapsed();
            let frames: Vec<(Control, u64)> = out.iter().map(|u| (u.control, u.frame)).collect();
            let want: Vec<(Control, u64)> = [Control::Exposure, Control::Gain]
                .into_iter()
                .flat_map(|c| (newest - 3..=newest).map(move |f| (c, f)))
                .collect();
            assert_eq!(frames, want, "newest {newest}");
            assert!(
                out.capacity() < 64,
                "newest {newest}: {} kept",
                out.capacity()
            );
            assert!(
                took < std::time::Duration::from_millis(10),
                "newest {newest}: {took:?}"
            );
            // The frames read far behind the loop: still at most MANUAL_AHEAD a control.
            link.manual(Control::Exposure, ControlValue::Manual(9_000), 0)
                .expect("manual exposure");
            link.take_manual(&mut out, 0);
            assert_eq!(out.len() as u64, MANUAL_AHEAD, "newest {newest}");
        }
    }

    #[test]
    fn initial_settings_seeds_black_level_warm_wb_and_posts_mismatched_start_request() {
        let mut tuning = Tuning::default();
        tuning.black_level = Some(styx_aaa::tuning::BlackLevelTuning {
            r: 0.0625,
            g: 0.0625,
            b: 0.0625,
            ..Default::default()
        });
        let warm = WarmStart {
            total_exposure: 0.008, // e.g. 8 ms @ 1.0x in a slower mode
            sensitivity: 1.0,
            exposure: Duration::from_micros(8_000),
            analogue_gain: 1.0,
            ae_locked: true,
            colour_gains: [1.85, 1.0, 1.35],
            colour_temperature: 4200.0,
            awb_converged: true,
            lux: 150.0,
            flicker_detected: None,
        };
        let fast_timing = SensorTiming {
            exposure_us: (10, 40_000),
            exposure_effective_max_us: 4_200,
            gain_milli: Some((1000, 15_500)),
            frame_rate_milli: Some((15_000, 213_000)),
            delays: (2, 2, 2),
        };
        let link = Link::default();
        link.set("ae", "off").expect("ae off");
        link.begin_stream(Some(fast_timing), (false, false), true);

        let mut aaa = Aaa::new(tuning, false, "test".into(), 1, 2, Some(warm));
        let mut settings = IspSettings::neutral(0.0);
        // Sensor arrives at 4200 us, 1.0x gain (not yet bumped to ~1.9x for the shorter frame).
        let raw = styx_controls::FrameMetadata {
            exposure_us: 4_200,
            analogue_gain_milli: 1_000,
            achieved_fps_milli: 213_000,
            ..styx_controls::FrameMetadata::default()
        };
        aaa.initial_settings(&link, 0, &raw, 213_000, &mut settings);

        assert!(
            (settings.black_level - 0.0625).abs() < 1e-6,
            "frame 0 must carry the tuning's black level, not 0: {}",
            settings.black_level
        );
        assert!(
            settings.wb[0] > 1.5 && settings.wb[2] > 1.2,
            "frame 0 must carry warm-started WB gains: {:?}",
            settings.wb
        );
        // Because Controller::start() re-split 0.008 s into (<= 4200 us, ~1.9x) while the sensor
        // reported 1.0x, the start request MUST be posted so AE-off does not stay stuck at 1.0x.
        let posted = link
            .take_request()
            .expect("warm start request must be posted when sensor differs");
        let ControlValue::Manual(gain_milli) = posted[1].value else {
            panic!("gain update");
        };
        assert!(
            gain_milli >= 1_700,
            "expected raised analogue gain to match warm total exposure, got {gain_milli}"
        );
    }
}
