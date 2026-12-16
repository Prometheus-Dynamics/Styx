//! The native controls of one camera: what is posted, when, and what is in force.

use lemnos_contract_camera_sensor::{
    CLAMP_ANALOGUE_GAIN, CLAMP_EXPOSURE, CLAMP_FRAME_LENGTH, CameraSensor, Controls, FrameValues,
    GainRange, InForce, Mode, fps_milli_of, frame_length_for_fps_milli,
};
use std::collections::VecDeque;

use lemnos_core::Status;
use styx_controls::{Control, ControlValue, FrameHops, FrameMetadata, Update};

use crate::clamp::{Clamp, ClampReason, ExposureReport};
use crate::error::{Error, Limit};
use crate::gain;
use crate::schedule::Lane;
use crate::timing::ExposureTiming;
use crate::units;

/// Lane indices: exposure, analogue gain, frame length (the frame rate's form on the sensor).
const EXPOSURE: usize = 0;
const GAIN: usize = 1;
const FRAME_LENGTH: usize = 2;
const LANES: usize = 3;

/// Digital gain is not posted here; every frame reports unity.
const DIGITAL_GAIN_MILLI: u32 = 1_000;

/// The values the sensor starts with, in styx-controls units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Initial {
    /// Exposure, in microseconds.
    pub exposure_us: u32,
    /// Analogue gain, in thousandths (1000 is 1.0x).
    pub gain_milli: u32,
    /// Frame rate, in millihertz.
    pub frame_rate_milli: u32,
}

/// A frame rate as the sensor takes it: the frame length in lines, and the rate that length gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRate {
    /// The frame length, in whole lines.
    pub lines: u32,
    /// The rate the frame length gives, in millihertz: the rate asked for to the nearest whole
    /// line. Once the driver has reported, the rate its frame length gives.
    pub achieved_milli: u32,
    /// The driver clamped the frame length to its limits, as its report says (`CLAMP_FRAME_LENGTH`).
    /// `false` until a report is read: the limits are the driver's to apply, not Styx's.
    pub clamped: bool,
}

/// Where a value was asked to land, and where it is predicted to land.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Landing {
    /// The control.
    pub control: Control,
    /// The frame the value was asked to apply from.
    pub requested: u64,
    /// The first frame predicted to show it. Equal to `requested` when the request was on time.
    pub frame: u64,
    /// For a frame rate: the rate the frame length asked for gives, in millihertz. The frames run at
    /// what the driver reports in force, which may differ if it clamps. `None` for other controls.
    pub achieved_milli: Option<u32>,
    /// For a frame rate: whether the driver clamped it, as its report says once the value has
    /// landed. Always `false` in the landing itself: the answer to a request does not know it.
    pub clamped: bool,
}

impl Landing {
    /// The request came too late to land on its frame.
    pub fn late(&self) -> bool {
        self.frame > self.requested
    }
}

/// The landings of one request, one per update, in the order given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Landings {
    items: [Option<Landing>; LANES],
    len: usize,
}

impl Landings {
    /// The landings, in the order the updates were given.
    pub fn iter(&self) -> impl Iterator<Item = &Landing> {
        self.items.iter().flatten()
    }

    /// How many landings there are.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True when the request was empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// The controls of one native camera. See the [crate documentation](crate).
#[derive(Debug)]
pub struct NativeControls {
    limits: Limits,
    lanes: [Lane; LANES],
    frame: Option<u64>,
    /// The frame rate: the request's own at first, then as the driver reports it in force.
    rate: FrameRate,
    /// The frame length last asked for, in lines (the start's, then each frame rate request's):
    /// what [`NativeControls::nudge_frame_length`] puts back after its one frame.
    base_lines: u32,
    /// The exposure asked for last, in microseconds.
    exposure_requested_us: u32,
    /// The exposure the driver reports in force, in microseconds. `None` until a report says, and
    /// after a request until the next one.
    exposure_applied_us: Option<u32>,
    /// The clamp of the last exposure request: Styx's own (`exposure_fitted`), or the driver's.
    exposure_clamp: Option<Clamp>,
    /// The last exposure request was past what the frame in force allows, and Styx posted the
    /// nearest value it takes instead ([`NativeControls::request`]): the driver's report then says
    /// nothing was clamped, and the clamp stands until the next exposure request.
    exposure_fitted: bool,
    /// The last frame whose report was read, and the last frame a post went to the sensor in.
    /// The report is read only when something can have changed it (see `report_due`).
    report_read: Option<u64>,
    posted_in: Option<u64>,
    /// The last frame a call met a busy sensor (`BUSY`: its service's lane was busy for the call's
    /// whole deadline, and nothing was applied). The frame's other calls wait for the next frame.
    busy_in: Option<u64>,
    /// The gain asked for last, in thousandths.
    gain_requested_milli: u32,
    /// The clamp the driver reported for gain, if it clamped the last request.
    gain_clamp: Option<Clamp>,
    /// The gain the driver reports in force, in thousandths. `None` until a report says, and after
    /// a request until the next one.
    gain_applied_milli: Option<u32>,
    /// The reports read at the start of recent frames, by frame, for the frames' metadata. Each is
    /// the report as attributed to its frame (see [`attributed`]).
    reports: VecDeque<(u64, InForce)>,
    /// Set when the sensor refused a post's landing (`post_values_at`: `NOT_SUPPORTED`), so its
    /// posts were made without a landing from the sensor. Then no report can be tied to a frame.
    landings_refused: bool,
    /// Whether the sensor takes a post for a frame and writes it in time itself
    /// (`post_values_for`): until it refuses one with `NOT_SUPPORTED`, each request not yet due is
    /// posted ahead as soon as it is made (see [`NativeControls::post_ahead`]).
    frame_posts: bool,
    /// The values the camera started with: its defaults.
    initial: Initial,
    /// Where the sensor's exposure sits against the receiver's stamp, when known: then
    /// [`NativeControls::exposure_offset_ns`] gives each frame's offset.
    timing: Option<ExposureTiming>,
}

/// The ranges this camera's mode gives its controls, in styx-controls units: read off the mode the
/// session selected, never a generic table. `None` where the mode does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ranges {
    /// Exposure, in microseconds: the mode's smallest exposure code, up to the longest frame less
    /// the margin.
    pub exposure_us: (u32, u32),
    /// The longest exposure the frame length in force allows (that frame less the margin). It moves
    /// with the frame rate.
    pub exposure_effective_max_us: u32,
    /// Analogue gain, in thousandths: the mode's lowest and highest codes under its gain law.
    /// `None` when the law gives no gain for a bound code.
    pub gain_milli: Option<(u32, u32)>,
    /// One gain code's step in thousandths, when the law is linear and the step is a whole number of
    /// thousandths. `None` otherwise (the steps are not even in thousandths).
    pub gain_step_milli: Option<u32>,
    /// Frame rate, in millihertz: the longest frame's rate up to the shortest frame's. `None` when the
    /// mode names no frame lengths.
    pub frame_rate_milli: Option<(u32, u32)>,
    /// The values the camera started with.
    pub initial: Initial,
    /// The mode's control delays, in frames from a write to the first frame it shows on:
    /// exposure, analogue gain and frame length.
    pub delays: Delays,
}

/// A mode's control delays, in frames from a write to the first frame it shows on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Delays {
    pub exposure: u32,
    pub gain: u32,
    pub frame_length: u32,
}

/// Frames whose reports are kept for their metadata.
const REPORTS: usize = 256;

/// The longest run of frames a settled camera goes without reading the driver's report.
const REPORT_EVERY: u64 = 64;

/// The sensor's mode, as the controls use it: the line time, the exposure's fraction bits, the gain
/// codes and law, and the frame lengths the mode names (for the error of a zero rate).
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// The mode's line time, as the contract has it (`u32` picoseconds).
    line_time_ps: u32,
    /// The mode's frame offset beyond its lines, in picoseconds (the contract's `frame_offset_ps`):
    /// every rate and frame length is the contract's with this offset, so a frame's period is
    /// `lines × line_time_ps + frame_offset_ps`.
    frame_offset_ps: u64,
    /// The mode's readout span (the contract's `readout_ps`): `active lines × line time`.
    readout_ps: u64,
    fraction_bits: u8,
    /// The analogue gain's codes and law (the contract's `GainRange`).
    gain: GainRange,
    fl_min: u32,
    fl_max: u32,
    /// The smallest exposure code, and the lines a frame keeps beyond the exposure (the contract's
    /// `exposure_min` and `exposure_margin`).
    exposure_min: u32,
    exposure_margin: u32,
}

fn lane_of(control: Control) -> Option<usize> {
    match control {
        Control::Exposure => Some(EXPOSURE),
        Control::Gain => Some(GAIN),
        Control::FrameRate => Some(FRAME_LENGTH),
        _ => None,
    }
}

impl Limits {
    /// The exposure in microseconds for a whole number of lines, as a driver reports it.
    fn exposure_us(&self, code: u32) -> u32 {
        units::exposure_us(
            u64::from(code),
            u64::from(self.line_time_ps),
            self.fraction_bits,
        )
    }

    fn exposure_us_of_lines(&self, lines: u32) -> u32 {
        let code = u64::from(lines) << self.fraction_bits;
        units::exposure_us(code, u64::from(self.line_time_ps), self.fraction_bits)
    }

    /// `code` as the driver applies it in a frame of `lines` lines: at most the frame less the
    /// margin, at least the mode's minimum. Unbounded when the frame length is unknown (0).
    /// `lines` is the frame length as asked; the driver fits it to the mode's lengths first.
    fn fit_exposure(&self, code: u32, lines: u32) -> u32 {
        if lines == 0 {
            return code;
        }
        let lines = if self.fl_min != 0 && self.fl_max >= self.fl_min {
            lines.clamp(self.fl_min, self.fl_max)
        } else {
            lines
        };
        let ceiling = u32::try_from(
            u64::from(lines.saturating_sub(self.exposure_margin)) << self.fraction_bits,
        )
        .unwrap_or(u32::MAX)
        .max(self.exposure_min);
        code.clamp(self.exposure_min, ceiling)
    }

    /// The exposure code for `us`. Not bounded here: the driver clamps it to what its frame allows.
    fn exposure_code(&self, us: u32) -> u32 {
        u32::try_from(units::exposure_code(
            us,
            u64::from(self.line_time_ps),
            self.fraction_bits,
        ))
        .unwrap_or(u32::MAX)
    }

    /// Thousandths of gain for a code. Only called with a code this crate made, under the range's
    /// law that [`NativeControls::new`] has already converted, so the conversion cannot be refused.
    fn gain_milli(&self, code: u32) -> u32 {
        gain::code_to_gain(&self.gain, code).unwrap_or(0)
    }

    /// The gain code for `milli`, by the mode's law. Not bounded here: the driver clamps it to its
    /// codes.
    fn gain_code(&self, milli: u32) -> Result<u32, Error> {
        gain::gain_to_code(&self.gain, milli)
    }

    /// The rate a frame of `lines` lines runs at, in millihertz: the contract's `fps_milli_of`.
    /// Zero lines (no period) is rate 0; a rate too large for `u32` saturates.
    fn rate_of(&self, lines: u32) -> u32 {
        if lines == 0 {
            return 0;
        }
        fps_milli_of(self.line_time_ps, self.frame_offset_ps, lines).unwrap_or(u32::MAX)
    }

    /// The frame length for a frame rate, in whole lines: the contract's
    /// `frame_length_for_fps_milli` over every whole line (`1..=u32::MAX`), so the nearest rate.
    /// Not bounded to the mode's frame lengths: the driver clamps it and reports it. Only a rate of
    /// zero is refused.
    fn frame_rate(&self, mhz: u32) -> Result<FrameRate, Error> {
        let lines =
            frame_length_for_fps_milli(self.line_time_ps, self.frame_offset_ps, 1, u32::MAX, mhz)
                .map(|(lines, _rate)| lines)
                .ok_or_else(|| {
                    Error::Limit(Limit {
                        control: Control::FrameRate,
                        requested: mhz,
                        min: self.rate_of(self.fl_max),
                        max: self.rate_of(self.fl_min),
                        frame_lines: None,
                    })
                })?;
        Ok(FrameRate {
            lines,
            achieved_milli: self.rate_of(lines),
            clamped: false,
        })
    }
}

/// The reason a clamped value was moved: up if the sensor took less than was asked, down if more.
fn reason_of(applied: u32, requested: u32) -> ClampReason {
    if applied < requested {
        ClampReason::Ceiling
    } else {
        ClampReason::Floor
    }
}

/// The clamp for a report: the one already held when it says the same (so a clamp that persists
/// costs nothing per frame), a new one when it differs, and none when the driver did not clamp it or
/// applied what was asked.
fn clamp_report(
    held: Option<Clamp>,
    control: Control,
    requested: u32,
    applied: u32,
    frame_lines: Option<u32>,
    clamped: bool,
) -> Option<Clamp> {
    if !clamped || applied == requested {
        return None;
    }
    let reason = reason_of(applied, requested);
    match held {
        Some(clamp)
            if clamp.requested == requested
                && clamp.applied == applied
                && clamp.frame_lines == frame_lines
                && clamp.reason == reason =>
        {
            Some(clamp)
        }
        _ => Some(Clamp::new(control, requested, applied, frame_lines, reason)),
    }
}

impl NativeControls {
    /// The controls of a sensor in `mode`, starting at `initial`. Gain converts by the mode's own
    /// gain law (the contract's `GainRange::law`). Values are posted as asked: the sensor clamps
    /// what it cannot take, and its report says what it applied ([`NativeControls::observe`]).
    /// Refuses an initial value the controls cannot convert, and a mode with no line time or no
    /// gain unity code.
    pub fn new(mode: &Mode, initial: Initial) -> Result<Self, Error> {
        if mode.line_time_ps == 0 {
            return Err(Error::Mode("line_time_ps is zero"));
        }
        if mode.analogue_gain.unity == 0 {
            return Err(Error::Mode("analogue gain has no unity code"));
        }
        let limits = Limits {
            line_time_ps: mode.line_time_ps,
            frame_offset_ps: mode.frame_offset_ps,
            readout_ps: mode.readout_ps,
            fraction_bits: mode.exposure_fraction_bits,
            gain: mode.analogue_gain,
            fl_min: mode.frame_length_min,
            fl_max: mode.frame_length_max,
            exposure_min: mode.exposure_min,
            exposure_margin: mode.exposure_margin,
        };
        for (control, value) in [
            (Control::Exposure, initial.exposure_us),
            (Control::Gain, initial.gain_milli),
            (Control::FrameRate, initial.frame_rate_milli),
        ] {
            control.validate(ControlValue::Manual(value))?;
        }
        let rate = limits.frame_rate(initial.frame_rate_milli)?;
        let exposure_code = limits.exposure_code(initial.exposure_us);
        let gain_code = limits.gain_code(initial.gain_milli)?;
        Ok(Self {
            lanes: [
                Lane::new(mode.exposure_delay.into(), exposure_code),
                Lane::new(mode.gain_delay.into(), gain_code),
                Lane::new(mode.frame_length_delay.into(), rate.lines),
            ],
            frame: None,
            base_lines: rate.lines,
            rate,
            exposure_requested_us: initial.exposure_us,
            exposure_applied_us: None,
            exposure_clamp: None,
            exposure_fitted: false,
            report_read: None,
            posted_in: None,
            busy_in: None,
            gain_requested_milli: initial.gain_milli,
            gain_clamp: None,
            gain_applied_milli: None,
            reports: VecDeque::with_capacity(REPORTS),
            landings_refused: false,
            frame_posts: true,
            initial,
            limits,
            timing: None,
        })
    }

    /// The ranges this camera's mode gives exposure, gain and frame rate, with the frame length in
    /// force for exposure's effective maximum. Plain numbers: no allocation, so a caller may compare
    /// it every frame.
    pub fn ranges(&self) -> Ranges {
        let l = &self.limits;
        let exposure_max_code = |lines: u32| -> u32 {
            let code = u64::from(lines.saturating_sub(l.exposure_margin)) << l.fraction_bits;
            u32::try_from(code).unwrap_or(u32::MAX).max(l.exposure_min)
        };
        let gain_milli = match (
            gain::code_to_gain(&l.gain, l.gain.min),
            gain::code_to_gain(&l.gain, l.gain.max),
        ) {
            (Ok(min), Ok(max)) if min > 0 && max >= min => Some((min, max)),
            _ => None,
        };
        let gain_step_milli = match l.gain.law {
            lemnos_contract_camera_sensor::GainLaw::Linear
                if l.gain.step != 0
                    && (u64::from(l.gain.step) * 1000) % u64::from(l.gain.unity) == 0 =>
            {
                u32::try_from(u64::from(l.gain.step) * 1000 / u64::from(l.gain.unity)).ok()
            }
            _ => None,
        };
        let frame_rate_milli = (l.fl_min != 0 && l.fl_max >= l.fl_min)
            .then(|| (l.rate_of(l.fl_max), l.rate_of(l.fl_min)));
        Ranges {
            exposure_us: (
                l.exposure_us(l.exposure_min),
                l.exposure_us(exposure_max_code(l.fl_max)),
            ),
            exposure_effective_max_us: l.exposure_us(exposure_max_code(self.rate.lines)),
            gain_milli,
            gain_step_milli,
            frame_rate_milli,
            initial: self.initial,
            delays: Delays {
                exposure: self.lanes[EXPOSURE].delay,
                gain: self.lanes[GAIN].delay,
                frame_length: self.lanes[FRAME_LENGTH].delay,
            },
        }
    }

    /// Exposure as it stands: the value asked for last, the value the driver reports in force (`None`
    /// until it reports), and the clamp it reported for the last request.
    pub fn exposure_report(&self) -> ExposureReport {
        ExposureReport {
            requested_us: self.exposure_requested_us,
            applied_us: self.exposure_applied_us,
            clamp: self.exposure_clamp.clone(),
            gain_requested_milli: self.gain_requested_milli,
            gain_applied_milli: self.gain_applied_milli,
            gain_clamp: self.gain_clamp.clone(),
        }
    }

    /// Whether `report` is exposure as it stands now ([`Self::exposure_report`]), compared in
    /// place: a caller checking every frame for a change clones no clamp text to do it.
    pub fn exposure_report_is(&self, report: &ExposureReport) -> bool {
        report.requested_us == self.exposure_requested_us
            && report.applied_us == self.exposure_applied_us
            && report.clamp.as_ref() == self.exposure_clamp.as_ref()
            && report.gain_requested_milli == self.gain_requested_milli
            && report.gain_applied_milli == self.gain_applied_milli
            && report.gain_clamp.as_ref() == self.gain_clamp.as_ref()
    }

    /// The clamp the driver reported for `control` (exposure or gain) on the last request, if it
    /// clamped it. `None` for the other controls, and when it did not.
    pub fn clamp(&self, control: Control) -> Option<&Clamp> {
        match control {
            Control::Exposure => self.exposure_clamp.as_ref(),
            Control::Gain => self.gain_clamp.as_ref(),
            _ => None,
        }
    }

    /// The frame rate: the frame length and the rate that length gives. Before the driver reports it
    /// is the rate asked for; afterwards the driver's frame length and whether it clamped it.
    pub fn initial_rate(&self) -> FrameRate {
        self.rate
    }

    /// Writes the values in force from frame 0 with `set_controls`, before the sensor starts: the
    /// initial values, or after [`NativeControls::restart`] the values asked for last. Frame 0 shows
    /// them.
    pub fn prepare<S: CameraSensor + ?Sized>(&mut self, sensor: &mut S) -> Result<(), Error> {
        let controls = Controls {
            exposure: Some(self.lanes[EXPOSURE].value_at(0)),
            analogue_gain: Some(self.lanes[GAIN].value_at(0)),
            frame_length: Some(self.lanes[FRAME_LENGTH].value_at(0)),
            digital_gain: None,
        };
        sensor.set_controls(controls).map_err(Error::Sensor)?;
        for lane in &mut self.lanes {
            lane.landed_at_start();
        }
        Ok(())
    }

    /// The device was bound again and the frame sequence restarts at zero (a lost resume). What was
    /// asked for is kept: [`NativeControls::prepare`] posts it again. What the old sequence had in
    /// force, and what the driver reported for it, is forgotten, so no frame's applied values are
    /// known until the posts land on the new sequence.
    pub fn restart(&mut self) {
        self.frame = None;
        self.report_read = None;
        self.posted_in = None;
        self.reports.clear();
        self.exposure_applied_us = None;
        self.exposure_clamp = None;
        self.gain_applied_milli = None;
        self.gain_clamp = None;
        for lane in &mut self.lanes {
            lane.restart();
        }
    }

    /// Takes a report of what is in force: the exposure, gain and frame length the driver holds,
    /// and which of them it clamped on the last request. Styx takes the applied values and the fact
    /// of a clamp from here; the reason (ceiling or floor) is read off the requested and applied
    /// values. Exposure is whole lines in the report, so its applied value is to the line.
    ///
    /// The report must already be attributed to its frame ([`attributed`]): a `None` field is
    /// unknown, and leaves what was known before it as it was.
    pub fn observe(&mut self, in_force: &InForce) {
        if let Some(lines) = in_force.frame_length {
            self.rate = FrameRate {
                lines,
                achieved_milli: self.limits.rate_of(lines),
                clamped: in_force.clamped & CLAMP_FRAME_LENGTH != 0,
            };
        }
        match in_force.exposure_lines {
            Some(lines) => {
                let applied = self.limits.exposure_us_of_lines(lines);
                let clamped = in_force.clamped & CLAMP_EXPOSURE != 0 || self.exposure_fitted;
                self.exposure_applied_us = Some(applied);
                self.exposure_clamp = clamp_report(
                    self.exposure_clamp.take(),
                    Control::Exposure,
                    self.exposure_requested_us,
                    applied,
                    Some(self.rate.lines),
                    clamped,
                );
            }
            None => {
                self.exposure_applied_us = None;
                // A fitted exposure's clamp is Styx's own, known before any report.
                if !self.exposure_fitted {
                    self.exposure_clamp = None;
                }
            }
        }
        match in_force.analogue_gain {
            Some(code) => {
                let applied = self.limits.gain_milli(code);
                let clamped = in_force.clamped & CLAMP_ANALOGUE_GAIN != 0;
                self.gain_applied_milli = Some(applied);
                self.gain_clamp = clamp_report(
                    self.gain_clamp.take(),
                    Control::Gain,
                    self.gain_requested_milli,
                    applied,
                    None,
                    clamped,
                );
            }
            None => {
                self.gain_applied_milli = None;
                self.gain_clamp = None;
            }
        }
    }

    /// Frame `frame` has started (the frame ids of the frame stream). Posts what is due in it: each
    /// value whose frame is `frame + delay`, grouped by frame and delay so one post holds values that
    /// land together. Then reads what the driver holds in force, so a value posted for a delay of
    /// zero is in that report. A driver that answers `NOT_SUPPORTED` to the report says nothing about
    /// what is in force: the applied values are then unknown, and nothing is refused for it.
    pub fn frame_start<S: CameraSensor + ?Sized>(
        &mut self,
        sensor: &mut S,
        frame: u64,
    ) -> Result<(), Error> {
        self.frame = Some(frame);
        self.post_due(sensor, frame)?;
        // A busy sensor's other calls this frame would each wait out the same busy lane.
        if self.busy_in != Some(frame) {
            self.post_ahead(sensor, frame)?;
        }
        if self.busy_in != Some(frame) && self.report_due(frame) {
            self.read_report(sensor, frame)?;
        }
        Ok(())
    }

    /// Whether frame `frame`'s start reads the driver's report. The values in force change only by
    /// Styx's own posts, so the report is read while a post can still change it: a post went out
    /// in this frame or the last, a posted value lands on this frame or later, or nothing has been read
    /// since the start. Otherwise once every [`REPORT_EVERY`] frames, to see a change from
    /// outside (a driver's own reset). Each read is a call to the sensor's service; this keeps a
    /// settled camera from making one per frame.
    fn report_due(&self, frame: u64) -> bool {
        let Some(read) = self.report_read else {
            return true;
        };
        self.posted_in.is_some_and(|p| p + 1 >= frame)
            || self
                .lanes
                .iter()
                .any(|lane| !lane.settled_at(frame.saturating_sub(1)))
            || self.exposure_applied_us.is_none()
            || self.gain_applied_milli.is_none()
            || frame.saturating_sub(read) >= REPORT_EVERY
    }

    /// Posts ahead every pending request whose post frame is still to come, to a sensor that holds
    /// a post for its frame and writes it itself in the frame that lands it (`post_values_for`):
    /// a caller held off the CPU past that frame's start cannot push it late, which a post made in
    /// the post frame itself could (its write ending in the next frame, by the landing rule).
    /// Controls with the same frame and delay go in one post, as `post_due` groups them. A sensor
    /// that answers `NOT_SUPPORTED` is posted to in the post frame from then on; `BUSY` (it holds
    /// all it can) leaves the rest for the next frame; `INVALID_ARGUMENT` (its write frame has
    /// passed) leaves that one to `post_due`.
    fn post_ahead<S: CameraSensor + ?Sized>(
        &mut self,
        sensor: &mut S,
        at: u64,
    ) -> Result<(), Error> {
        if !self.frame_posts {
            return Ok(());
        }
        for i in 0..LANES {
            let delay = self.lanes[i].delay;
            let mut index = 0;
            while let Some((frame, code)) = self.lanes[i].pending_at(index) {
                if frame.saturating_sub(u64::from(delay)) <= at {
                    index += 1;
                    continue;
                }
                let mut picked: [Option<u32>; LANES] = [None; LANES];
                picked[i] = Some(code);
                for (j, lane) in self.lanes.iter().enumerate().skip(i + 1) {
                    if lane.delay == delay {
                        picked[j] = lane.pending_for(frame);
                    }
                }
                let values = FrameValues {
                    identity: frame,
                    controls: Controls {
                        exposure: picked[EXPOSURE],
                        analogue_gain: picked[GAIN],
                        digital_gain: None,
                        frame_length: picked[FRAME_LENGTH],
                    },
                };
                match sensor.post_values_for(frame, values) {
                    Ok(_) => {
                        self.posted_in = Some(at);
                        for (j, lane) in self.lanes.iter_mut().enumerate() {
                            if picked[j].is_some() {
                                lane.sent_ahead(frame);
                            }
                        }
                    }
                    Err(Status::NOT_SUPPORTED) => {
                        self.frame_posts = false;
                        return Ok(());
                    }
                    Err(Status::BUSY) => {
                        self.busy_in = Some(at);
                        return Ok(());
                    }
                    Err(Status::INVALID_ARGUMENT) => index += 1,
                    Err(status) => return Err(Error::Sensor(status)),
                }
            }
        }
        Ok(())
    }

    /// Reads the driver's report of what is in force, for `frame`: it is observed, and kept for the
    /// frame's metadata (replacing an earlier read of the same frame).
    fn read_report<S: CameraSensor + ?Sized>(
        &mut self,
        sensor: &mut S,
        frame: u64,
    ) -> Result<(), Error> {
        self.report_read = Some(frame);
        match sensor.in_force() {
            Ok(in_force) => {
                let in_force = attributed(in_force, self.known_at(frame));
                self.observe(&in_force);
                match self.reports.back_mut() {
                    Some(last) if last.0 == frame => last.1 = in_force,
                    _ => {
                        if self.reports.len() == REPORTS {
                            self.reports.pop_front();
                        }
                        self.reports.push_back((frame, in_force));
                    }
                }
            }
            Err(Status::NOT_SUPPORTED) => {
                self.exposure_applied_us = None;
                self.exposure_clamp = None;
                self.gain_applied_milli = None;
                self.gain_clamp = None;
            }
            // A sensor settling after reset or recovery, or one whose lane was busy, answers BUSY:
            // keep what was known and read again on the next frame.
            Err(Status::BUSY) => {
                self.busy_in = Some(frame);
                self.report_read = None;
            }
            Err(status) => return Err(Error::Sensor(status)),
        }
        Ok(())
    }

    /// Which controls' reports are known for `frame`: the sensor took the posts with a landing, and
    /// every post of the control has landed by `frame`, so the driver's value is the one in force
    /// on `frame`. A value still on its way to its frame is unknown until it lands.
    fn known_at(&self, frame: u64) -> [bool; LANES] {
        let refused = self.landings_refused;
        std::array::from_fn(|lane| !refused && self.lanes[lane].settled_at(frame))
    }

    /// Asks for values from their frames on. Each is posted now if its post frame has come (the
    /// current frame or earlier), and otherwise in the frame that is its delay before it. Returns
    /// where each is predicted to land.
    ///
    /// An exposure past what its frame allows (the frame length asked in the same request, else
    /// the newest one asked for, less the margin) or under the mode's minimum is fitted here: the
    /// nearest value is posted, its landing says `clamped`, and the clamp is reported at once
    /// ([`NativeControls::exposure_report`]), so a value no frame can take never reaches the sensor
    /// and is not posted again on every request that repeats it. A gain past its codes or a frame
    /// length past the mode's is posted as asked: the driver clamps it and its next report says so
    /// ([`NativeControls::observe`]).
    ///
    /// A value the control already holds from its frame on (asked for, sent or in force) is not
    /// posted again: its landing is the frame asked for.
    ///
    /// Refused, with nothing posted: a control with no sensor value here, a value outside the
    /// generic range, an automatic value, a duplicate, and a frame rate of zero.
    pub fn request<S: CameraSensor + ?Sized>(
        &mut self,
        sensor: &mut S,
        updates: &[Update],
    ) -> Result<Landings, Error> {
        let at = self.frame.ok_or(Error::NotStreaming)?;
        let mut asked: [Option<(u64, u32)>; LANES] = [None; LANES];
        let mut exposure_us: Option<u32> = None;
        let mut gain_milli: Option<u32> = None;
        let mut landings = Landings::default();
        // Per lane: the request is posted in this call (its post frame has come).
        let mut now = [false; LANES];
        for update in updates {
            let control = update.control;
            let lane = lane_of(control).ok_or(Error::Unsupported(control))?;
            let mut rate = None;
            if update.value == ControlValue::Auto {
                return Err(Error::Auto(control));
            }
            control.validate(update.value)?;
            if landings.iter().any(|l| l.control == control) {
                return Err(Error::Duplicate(control));
            }
            let ControlValue::Manual(value) = update.value else {
                return Err(Error::Auto(control));
            };
            let frame = update.frame;
            match lane {
                EXPOSURE => {
                    exposure_us = Some(value);
                    asked[EXPOSURE] = Some((frame, self.limits.exposure_code(value)));
                }
                GAIN => {
                    gain_milli = Some(value);
                    asked[GAIN] = Some((frame, self.limits.gain_code(value)?));
                }
                _ => {
                    let frame_rate = self.limits.frame_rate(value)?;
                    asked[FRAME_LENGTH] = Some((frame, frame_rate.lines));
                    self.base_lines = frame_rate.lines;
                    rate = Some(frame_rate);
                }
            }
            // Posted now when its post frame has come; otherwise in the frame `delay` before it.
            let delay = u64::from(self.lanes[lane].delay);
            let posted_now = frame.saturating_sub(delay) <= at;
            now[lane] = posted_now;
            let landing = if posted_now { at + delay } else { frame };
            landings.items[landings.len] = Some(Landing {
                control,
                requested: frame,
                frame: landing,
                achieved_milli: rate.map(|r| r.achieved_milli),
                clamped: false,
            });
            landings.len += 1;
        }

        // The exposure is fitted to the frame it lands in: the frame length asked with it, else the
        // longer of the one in force and the newest asked for (a shorter one on its way clamps it
        // in the driver when it lands), within the mode's.
        let mut fitted: Option<Clamp> = None;
        if let (Some(us), Some((frame, code))) = (exposure_us, asked[EXPOSURE]) {
            let l = &self.limits;
            let lines = match asked[FRAME_LENGTH] {
                Some((_, lines)) => lines,
                None => self
                    .rate
                    .lines
                    .max(self.lanes[FRAME_LENGTH].last_requested()),
            };
            let lines = if l.fl_min != 0 && l.fl_max >= l.fl_min {
                lines.clamp(l.fl_min, l.fl_max)
            } else {
                lines
            };
            let ceiling = u32::try_from(
                u64::from(lines.saturating_sub(l.exposure_margin)) << l.fraction_bits,
            )
            .unwrap_or(u32::MAX)
            .max(l.exposure_min);
            let (fit, reason) = if code > ceiling {
                (ceiling, Some(ClampReason::Ceiling))
            } else if code < l.exposure_min {
                (l.exposure_min, Some(ClampReason::Floor))
            } else {
                (code, None)
            };
            if let Some(reason) = reason {
                asked[EXPOSURE] = Some((frame, fit));
                fitted = Some(Clamp::new(
                    Control::Exposure,
                    us,
                    l.exposure_us(fit),
                    Some(lines),
                    reason,
                ));
                if let Some(landing) = landings
                    .items
                    .iter_mut()
                    .flatten()
                    .find(|l| l.control == Control::Exposure)
                {
                    landing.clamped = true;
                }
            }
        }

        let mut changed = [false; LANES];
        for (lane, asked) in asked.into_iter().enumerate() {
            if let Some((frame, code)) = asked {
                if self.lanes[lane].holds(frame, code) {
                    // Held already: nothing to post, and the answer is its own frame.
                    now[lane] = false;
                    if let Some(landing) = landings
                        .items
                        .iter_mut()
                        .flatten()
                        .find(|l| lane_of(l.control) == Some(lane))
                    {
                        landing.frame = frame;
                    }
                    continue;
                }
                self.lanes[lane].insert(frame, code);
                changed[lane] = true;
            }
        }

        // A request that changes what is asked leaves what the driver reported unknown until its
        // next report; a fitted exposure's clamp is known now. One that repeats what is held
        // changes nothing.
        if let Some(us) = exposure_us {
            let same = us == self.exposure_requested_us && fitted.is_some() == self.exposure_fitted;
            self.exposure_requested_us = us;
            self.exposure_fitted = fitted.is_some();
            if !same {
                self.exposure_clamp = fitted.clone();
            }
        }
        if changed[EXPOSURE] || changed[FRAME_LENGTH] {
            self.exposure_applied_us = None;
            self.exposure_clamp = fitted;
        }
        if let Some(milli) = gain_milli {
            let same = milli == self.gain_requested_milli;
            self.gain_requested_milli = milli;
            if changed[GAIN] || !same {
                self.gain_applied_milli = None;
                self.gain_clamp = None;
            }
        }
        let actual = self.post_due(sensor, at)?;
        self.post_ahead(sensor, at)?;
        // A value posted now lands where the sensor says its launch puts it, which is the answer
        // for it (the frame is a prediction only for a value posted in a later frame).
        for landing in landings.items.iter_mut().flatten() {
            if let Some(lane) = lane_of(landing.control)
                && now[lane]
                && let Some(frame) = actual[lane]
            {
                landing.frame = frame;
            }
        }
        // A value posted now for the current frame (a delay of zero) is in the report of that frame.
        if self.posted_in == Some(at) {
            self.read_report(sensor, at)?;
        }
        Ok(landings)
    }

    /// Lengthens (`delta` > 0) or shortens frame `frame` by `delta` whole lines, and puts the frame
    /// length last asked for back on the frame after it: one step of a phase lock, which moves
    /// every later frame's start by `delta` lines. A shortening is bounded so the exposure asked
    /// for still fits the frame (its lines and the mode's margin), and the length stays within the
    /// mode's. Posted as a request is: now when `frame` is the frame length's delay away or less,
    /// else ahead. Returns the frame the step lands on and the step taken in lines (0 if the bounds
    /// left none or the sensor was busy when the step was due).
    pub fn nudge_frame_length<S: CameraSensor + ?Sized>(
        &mut self,
        sensor: &mut S,
        frame: u64,
        delta: i32,
    ) -> Result<(u64, i32), Error> {
        let at = self.frame.ok_or(Error::NotStreaming)?;
        let l = &self.limits;
        // The driver can clamp both the requested rate and the initial exposure. Measure a
        // step from the frame length the mode can actually run. An exposure filling the frame
        // leaves no room to shorten it, but must never turn a shortening into a lengthening.
        let ceiling = if l.fl_max >= l.fl_min && l.fl_max != 0 {
            l.fl_max
        } else {
            u32::MAX
        };
        let base = self.base_lines.clamp(l.fl_min.max(1), ceiling);
        let unit = 1_u64 << l.fraction_bits;
        let exposure_lines =
            (u64::from(self.lanes[EXPOSURE].last_requested()) + unit - 1) >> l.fraction_bits;
        let floor = (exposure_lines + u64::from(l.exposure_margin)).max(u64::from(l.fl_min));
        let floor = u32::try_from(floor).unwrap_or(base).clamp(1, base);
        let lines = base.saturating_add_signed(delta).clamp(floor, ceiling);
        let applied = i32::try_from(i64::from(lines) - i64::from(base)).unwrap_or(0);
        let due = frame.saturating_sub(u64::from(self.frame_length_delay())) <= at;
        if applied == 0 || (due && self.busy_in == Some(at)) {
            return Ok((frame, 0));
        }
        self.lanes[FRAME_LENGTH].insert(frame, lines);
        let landing = if due {
            let Some(landing) = self.post_due(sensor, at)?[FRAME_LENGTH] else {
                // BUSY puts an ordinary request back in the queue. Discard this transient
                // step instead: the next timestamp gives the lock a fresh error to correct.
                self.lanes[FRAME_LENGTH].take_due(at);
                return Ok((frame, 0));
            };
            landing
        } else {
            frame
        };
        // The receiver can be ahead of the frame just dequeued. Restoring on the requested
        // frame + 1 can overwrite a late step in the very same sensor frame.
        self.lanes[FRAME_LENGTH].insert(landing + 1, base);
        self.post_ahead(sensor, at)?;
        Ok((landing, applied))
    }

    /// The mode's line time, in picoseconds.
    pub fn line_time_ps(&self) -> u32 {
        self.limits.line_time_ps
    }

    /// Frames from a frame length's post to the frame it shows on.
    pub fn frame_length_delay(&self) -> u32 {
        self.lanes[FRAME_LENGTH].delay
    }

    /// Posts what is due in frame `at`: for each control the latest request whose post frame has
    /// come. Controls due in the same frame with the same frame and delay share one post, so they
    /// land together; controls with different delays are posted in their own frames. A sensor that
    /// answers `BUSY` (for example settling after reset, or before its first frame start is
    /// counted) leaves every unposted control pending so the next frame posts it.
    fn post_due<S: CameraSensor + ?Sized>(
        &mut self,
        sensor: &mut S,
        at: u64,
    ) -> Result<[Option<u64>; LANES], Error> {
        let mut actual = [None; LANES];
        let mut due: [Option<(u64, u32)>; LANES] = [None; LANES];
        for (lane, slot) in self.lanes.iter_mut().zip(due.iter_mut()) {
            // Values the sensor holds land on their frames as this frame's posts would.
            lane.land_sent(at);
            *slot = lane.take_due(at);
            // A late request (its post frame has passed) posted now lands on `at + delay`: when a
            // newer value sent ahead lands after its frame and by then, that one is in force and
            // this one is superseded, as a pending one would have been.
            if let Some((frame, _)) = *slot
                && lane.sent_between(frame, at.saturating_add(u64::from(lane.delay)))
            {
                lane.supersede();
                *slot = None;
            }
        }
        let mut sent = [false; LANES];
        let mut recorded = [false; LANES];
        for i in 0..LANES {
            let Some((frame, _)) = due[i] else { continue };
            if sent[i] {
                continue;
            }
            let delay = self.lanes[i].delay;
            let mut picked: [Option<u32>; LANES] = [None; LANES];
            for j in i..LANES {
                if let Some((f, code)) = due[j]
                    && !sent[j]
                    && f == frame
                    && self.lanes[j].delay == delay
                {
                    picked[j] = Some(code);
                    sent[j] = true;
                }
            }
            let controls = Controls {
                exposure: picked[EXPOSURE],
                analogue_gain: picked[GAIN],
                digital_gain: None,
                frame_length: picked[FRAME_LENGTH],
            };
            let values = FrameValues {
                // Opaque to Lemnos: the post frame is kept here as a record, not as the landing.
                identity: frame,
                controls,
            };
            // The sensor says where its group lands: the frame its launch completed in (the
            // receiver's count, which may be past `at`), plus each control's delay. A sensor that
            // cannot say (no link to a frame counter) takes the post without a landing, and then
            // the schedule is Styx's own arithmetic and no report can be tied to a frame.
            // `BUSY` defers this group and every remaining due group back into `pending` so the
            // next frame posts them once the sensor is ready.
            let landed = match sensor.post_values_at(values) {
                Ok(landing) => [
                    landing.exposure,
                    landing.analogue_gain,
                    landing.frame_length,
                ],
                Err(Status::BUSY) => {
                    self.busy_in = Some(at);
                    for (j, item) in due.iter().enumerate() {
                        if !recorded[j]
                            && let Some((f, code)) = *item
                        {
                            self.lanes[j].insert(f, code);
                        }
                    }
                    return Ok(actual);
                }
                Err(Status::NOT_SUPPORTED) => {
                    self.landings_refused = true;
                    match sensor.post_values(values) {
                        Ok(()) => [None; LANES],
                        Err(Status::BUSY) => {
                            self.busy_in = Some(at);
                            for (j, item) in due.iter().enumerate() {
                                if !recorded[j]
                                    && let Some((f, code)) = *item
                                {
                                    self.lanes[j].insert(f, code);
                                }
                            }
                            return Ok(actual);
                        }
                        Err(status) => return Err(Error::Sensor(status)),
                    }
                }
                Err(status) => return Err(Error::Sensor(status)),
            };
            self.posted_in = Some(at);
            for (lane_index, lane) in self.lanes.iter_mut().enumerate() {
                if let Some(code) = picked[lane_index] {
                    let landing = landed[lane_index].unwrap_or(at + u64::from(delay));
                    // A previous step's restore may already have been sent for this landing.
                    // Record it first so it cannot shadow the newer write in frame metadata.
                    if lane_index == FRAME_LENGTH && landing > at + u64::from(delay) {
                        lane.land_sent(landing - u64::from(delay));
                    }
                    lane.record(landing, code);
                    actual[lane_index] = Some(landing);
                    recorded[lane_index] = true;
                }
            }
        }
        Ok(actual)
    }

    /// The controls in force on `frame`, and what the frame measured. Timestamp is the frame's
    /// `CLOCK_MONOTONIC` nanoseconds. For a frame the driver reported at its start, the values are
    /// that report; otherwise (no report, or a frame not yet started) they come from what was posted
    /// and the delays.
    pub fn metadata(&self, frame: u64, sensor_timestamp_ns: u64) -> FrameMetadata {
        self.metadata_and_offset(frame, sensor_timestamp_ns).0
    }

    /// [`NativeControls::metadata`] and [`NativeControls::exposure_offset_ns`] for `frame` at
    /// once, reading the frame's report once.
    pub fn metadata_and_offset(
        &self,
        frame: u64,
        sensor_timestamp_ns: u64,
    ) -> (FrameMetadata, Option<i64>) {
        let (gain_code, fl) = (
            self.lanes[GAIN].value_at(frame),
            self.lanes[FRAME_LENGTH].value_at(frame),
        );
        let report = self.report_at(frame);
        let exposure_code = self.exposure_code_at(frame, report);
        let exposure_us = self.limits.exposure_us(exposure_code);
        let (gain_milli, fl) = match report {
            Some(in_force) => (
                in_force.analogue_gain.map_or_else(
                    || self.limits.gain_milli(gain_code),
                    |code| self.limits.gain_milli(code),
                ),
                in_force.frame_length.unwrap_or(fl),
            ),
            None => (self.limits.gain_milli(gain_code), fl),
        };
        let mut controls = [ControlValue::Auto; Control::COUNT];
        for control in Control::ALL {
            controls[control.index()] = control.spec().default;
        }
        controls[Control::Exposure.index()] = ControlValue::Manual(exposure_us);
        controls[Control::Gain.index()] = ControlValue::Manual(gain_milli);
        controls[Control::FrameRate.index()] = ControlValue::Manual(self.limits.rate_of(fl));
        let meta = FrameMetadata {
            controls,
            sensor_timestamp_ns,
            exposure_us,
            analogue_gain_milli: gain_milli,
            digital_gain_milli: DIGITAL_GAIN_MILLI,
            lux: None,
            colour_temperature_k: None,
            achieved_fps_milli: self.limits.rate_of(fl),
            hops: FrameHops::default(),
        };
        (meta, self.offset_of(exposure_code))
    }

    /// Sets where the sensor's exposure sits against the receiver's stamp (the sensor's
    /// `[timing]` facts), or forgets it (`None`): [`NativeControls::exposure_offset_ns`] answers
    /// only with it.
    pub fn set_exposure_timing(&mut self, timing: Option<ExposureTiming>) {
        self.timing = timing;
    }

    /// How far before the receiver's frame-start stamp the middle of `frame`'s exposure is, in
    /// nanoseconds (negative: after it), from the exposure in force on the frame (as
    /// [`NativeControls::metadata`] reads it, in whole codes, not rounded to microseconds), the
    /// mode's line time and readout, and the sensor's timing facts. `None` without the facts
    /// ([`NativeControls::set_exposure_timing`]). Plain arithmetic: no allocation.
    pub fn exposure_offset_ns(&self, frame: u64) -> Option<i64> {
        self.timing?;
        self.offset_of(self.exposure_code_at(frame, self.report_at(frame)))
    }

    /// The exposure offset for an exposure code in force, with the timing facts.
    fn offset_of(&self, code: u32) -> Option<i64> {
        let timing = self.timing?;
        let l = &self.limits;
        let exposure_ps =
            (u128::from(code) * u128::from(l.line_time_ps)) >> u32::from(l.fraction_bits);
        Some(timing.offset_ns(
            u64::try_from(exposure_ps).unwrap_or(u64::MAX),
            l.line_time_ps,
            l.readout_ps,
        ))
    }

    /// The newest report at or before `frame`, with each field kept only where nothing has landed
    /// on its control since the report was read.
    fn report_at(&self, frame: u64) -> Option<InForce> {
        // The newest report at or before the frame: the report is read only when something can
        // have changed (see `report_due`), so a frame without its own read has the last one, for
        // each control nothing has landed on since.
        self.reports
            .iter()
            .rev()
            .find(|&&(f, _)| f <= frame)
            .map(|&(read, in_force)| {
                let same = |lane: usize| {
                    self.lanes[lane].value_at(read) == self.lanes[lane].value_at(frame)
                };
                InForce {
                    exposure_lines: in_force.exposure_lines.filter(|_| same(EXPOSURE)),
                    analogue_gain: in_force.analogue_gain.filter(|_| same(GAIN)),
                    frame_length: in_force.frame_length.filter(|_| same(FRAME_LENGTH)),
                    clamped: in_force.clamped,
                }
            })
    }

    /// The exposure code in force on `frame` given its `report` ([`NativeControls::report_at`]).
    fn exposure_code_at(&self, frame: u64, report: Option<InForce>) -> u32 {
        let exposure_code = self.lanes[EXPOSURE].value_at(frame);
        let fl = self.lanes[FRAME_LENGTH].value_at(frame);
        // The scheduled exposure is exact. The driver reports whole lines: where its report names the
        // scheduled line, the exact value stands (the line is the same); where it names another, a
        // clamp, the driver's line is the value in force.
        // With no report of it (none read yet, or the exposure still on its way when it was
        // read), the scheduled code as the driver applies it: a start-up value is posted as asked
        // and the driver fits it to the frame, so it never reads longer than the frame holds.
        match report.and_then(|r| r.exposure_lines) {
            Some(lines) if lines != exposure_code >> self.limits.fraction_bits => {
                u32::try_from(u64::from(lines) << self.limits.fraction_bits).unwrap_or(u32::MAX)
            }
            _ => {
                let lines = report.and_then(|r| r.frame_length).unwrap_or(fl);
                self.limits.fit_exposure(exposure_code, lines)
            }
        }
    }

    /// The last frame started.
    pub fn frame(&self) -> Option<u64> {
        self.frame
    }

    /// Requests replaced or superseded by a later one for the same control (not posted).
    pub fn superseded(&self) -> u64 {
        self.lanes.iter().map(Lane::superseded).sum()
    }

    /// Requests dropped because a control had too many waiting.
    pub fn dropped(&self) -> u64 {
        self.lanes.iter().map(Lane::dropped).sum()
    }

    /// Requests waiting for their post frame.
    pub fn pending(&self) -> usize {
        self.lanes.iter().map(Lane::pending).sum()
    }
}

/// The report as it may be used for its frame: a field the driver reported is kept only where the
/// frame's value is known (`known`, per lane). Dropping a field makes it unknown, and so does
/// dropping its clamp bit.
fn attributed(in_force: InForce, known: [bool; LANES]) -> InForce {
    let mut clamped = in_force.clamped;
    let mut keep = |lane: usize, bit: u8| {
        if !known[lane] {
            clamped &= !bit;
        }
        known[lane]
    };
    let exposure_lines = in_force
        .exposure_lines
        .filter(|_| keep(EXPOSURE, CLAMP_EXPOSURE));
    let analogue_gain = in_force
        .analogue_gain
        .filter(|_| keep(GAIN, CLAMP_ANALOGUE_GAIN));
    let frame_length = in_force
        .frame_length
        .filter(|_| keep(FRAME_LENGTH, CLAMP_FRAME_LENGTH));
    InForce {
        exposure_lines,
        analogue_gain,
        frame_length,
        clamped,
    }
}
