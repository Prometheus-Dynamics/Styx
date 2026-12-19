//! Request, reply and snapshot wire types for the `styx.*` Orion control bridge.
//!
//! All action arguments and outputs are UTF-8 JSON so any Orion caller (Rust, Python, CLI, UI)
//! can drive `styx-service` controls, mode switches, ISP outputs and recordings without a
//! Styx-specific binary codec.

use serde::{Deserialize, Serialize};
use styx_control_client::{Error as ControlError, ErrorKind, IspAsk, ModeListing, PreviewAsk};
use styx_control_proto::{
    Access, CameraLine, ControlLine, ControlsAnswer, CopyLine, CutReader, DeviceLine, IspAnswer,
    Listing, ModeEntry, PreviewAnswer, RangeEntry, Rates, Shown, Span, SwitchAnswer,
};
use styx_controls::{ControlValue, DeviceKind};

/// Resource kind for a mirrored Styx camera.
pub const RESOURCE_KIND: &str = "styx.camera";
/// Resource prefix for every mirrored Styx camera (`styx.<camera>`).
pub const RESOURCE_PREFIX: &str = "styx.";
/// Topic carrying the full camera listing snapshot and its generation counter.
pub const TOPIC_CAMERAS: &str = "styx.cameras";

/// Action name: list all cameras and copy counters.
pub const ACTION_LIST: &str = "styx.list";
/// Action name: list sensor modes and V4L2 size ranges for a camera.
pub const ACTION_MODES: &str = "styx.modes";
/// Action name: switch a camera's sensor mode at run time.
pub const ACTION_SWITCH_MODE: &str = "styx.switch_mode";
/// Action name: list a camera's standard and device controls.
pub const ACTION_CONTROLS: &str = "styx.controls";
/// Action name: set a standard, 3A/ISP named, or device control.
pub const ACTION_SET_CONTROL: &str = "styx.set_control";
/// Action name: configure a camera's processed ISP outputs.
pub const ACTION_SET_ISP_OUTPUTS: &str = "styx.set_isp_outputs";
/// Action name: tune a camera's runtime preview pacing, width, and/or JPEG quality.
pub const ACTION_SET_PREVIEW: &str = "styx.set_preview";
/// Action name: put a camera's frames on a time grid, or take it away (`phase`).
pub const ACTION_SET_PHASE: &str = "styx.set_phase";
/// Action name: start a camera manually.
pub const ACTION_START: &str = "styx.start";
/// Action name: stop a camera manually.
pub const ACTION_STOP: &str = "styx.stop";
/// Action name: start recording a camera's frame stream to `.styxrec`.
pub const ACTION_RECORD_START: &str = "styx.record.start";
/// Action name: stop an active recording and finalize its `.styxrec` file.
pub const ACTION_RECORD_STOP: &str = "styx.record.stop";
/// Action name: query active and completed recording status.
pub const ACTION_RECORD_STATUS: &str = "styx.record.status";

/// Maximum Orion action reply payload (leaves headroom inside Orion's 64 KiB frame limit).
pub const MAX_REPLY_BYTES: usize = 60 * 1024;

/// Action status codes returned in Orion `ActionResult::code` so callers can branch without
/// parsing prose. Zero means success or unclassified failure.
pub mod code {
    /// Camera, control, mode or recording was not found.
    pub const NOT_FOUND: u32 = 1;
    /// Value outside range, off step or missing menu entry.
    pub const RANGE: u32 = 2;
    /// Control is read-only, grabbed or disabled.
    pub const ACCESS: u32 = 3;
    /// Malformed request or wrong argument type.
    pub const INVALID: u32 = 4;
    /// Backend or camera does not support the operation.
    pub const UNSUPPORTED: u32 = 5;
    /// Camera is stopped or not streaming.
    pub const STOPPED: u32 = 6;
    /// `styx-service` control socket could not be reached.
    pub const UNREACHABLE: u32 = 7;
    /// Request timed out (`ETIMEDOUT`).
    pub const TIMEOUT: u32 = 110;
    /// Resource already busy (e.g. recording already running on this camera).
    pub const BUSY: u32 = 16;
    /// Underlying I/O, recording or service error.
    pub const SERVICE: u32 = 8;
}

/// Which frame socket of a camera to record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// Raw camera socket (`CameraLine::socket`).
    #[default]
    Raw,
    /// Processed ISP output 0 socket (`CameraLine::isp_sockets[0]`).
    Isp0,
    /// Processed ISP output 1 socket (`CameraLine::isp_sockets[1]`).
    Isp1,
}

impl StreamKind {
    /// Canonical lowercase label for logs and status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Isp0 => "isp0",
            Self::Isp1 => "isp1",
        }
    }
}

/// Arguments naming one camera.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraAsk {
    /// Camera id as listed by `styx-service`. Optional when targeting a per-camera resource action
    /// (`styx.<camera>.<verb>`), where the resource's camera id is filled in automatically.
    #[serde(default)]
    pub camera: String,
}

/// Arguments for [`ACTION_SWITCH_MODE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchModeAsk {
    #[serde(default)]
    pub camera: String,
    pub width: u32,
    pub height: u32,
    /// Target frame rate in milli-fps; 0 picks the mode's fastest rate.
    #[serde(default)]
    pub fps_milli: u32,
    /// Optional four-character pixel format code (e.g. `RG10`, `YUYV`, `MJPG`).
    #[serde(default)]
    pub format: Option<String>,
}

/// Which control to set in [`SetControlAsk`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SetControlTarget {
    /// Standard or 3A/ISP control by name (e.g. `exposure`, `gain`, `ae`, `ev`, `awb`,
    /// `red_gain`, `blue_gain`, `colour_temperature`, `flicker`, `brightness`).
    /// `value` is a number, `"auto"`, `"on"`, or `"off"`.
    Named { name: String, value: String },
    /// Integer/boolean/menu device control by backend id (`setd`).
    Device { id: u32, value: i64 },
    /// Floating-point device control by backend id (`setd`).
    DeviceReal { id: u32, value: f32 },
}

/// Arguments for [`ACTION_SET_CONTROL`]. Three forms are taken:
///
/// - tagged: `{"camera", "kind": "named", "name", "value": "<text>"}`, `{"camera", "kind":
///   "device", "id", "value": <int>}` or `{"camera", "kind": "device_real", "id", "value":
///   <float>}`;
/// - by name: `{"camera", "name", "value": {"kind": "bool"|"int"|"float"|"text"|"auto", "value"}}`
///   or with a bare value (`true`, `12`, `1.5`, `"mono"`);
/// - by device id: `{"camera", "id", "value": ...}` the same way.
///
/// A bool is `on` or `off`, a number its decimal text, `auto` the word. `frame` is optional
/// everywhere: left out, it is [`FROM_NEWEST`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "SetControlWire")]
pub struct SetControlAsk {
    #[serde(default)]
    pub camera: String,
    #[serde(flatten)]
    pub target: SetControlTarget,
    /// The frame the update applies from. Left out (what every caller on a board sends) or 0, it
    /// is [`FROM_NEWEST`]: from the newest frame read on, never a frame already read. A frame
    /// already read means the same.
    #[serde(default)]
    pub frame: u64,
}

/// A set's frame when none is given, or 0: from the newest frame the camera read on, to the first
/// frame the sensor can still take. Never one update per frame since frame 0: a manual exposure or
/// gain under the 3A loop goes out for the frames from the newest read to the newest the loop
/// asked for, at most 6 (the service's `aaa` `MANUAL_AHEAD`), once.
pub const FROM_NEWEST: u64 = 0;

/// What [`SetControlAsk`] is read from.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SetControlWire {
    Tagged {
        #[serde(default)]
        camera: String,
        #[serde(flatten)]
        target: SetControlTarget,
        #[serde(default)]
        frame: u64,
    },
    Named {
        #[serde(default)]
        camera: String,
        name: String,
        value: ValueWire,
        #[serde(default)]
        frame: u64,
    },
    Device {
        #[serde(default)]
        camera: String,
        id: u32,
        value: ValueWire,
        #[serde(default)]
        frame: u64,
    },
}

/// A control's value: tagged (`{"kind", "value"}`) or bare.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ValueWire {
    Tagged(TaggedValue),
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
enum TaggedValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Auto,
}

impl ValueWire {
    /// The value as `set` takes it: `on`/`off`, a number, a word, or `auto`.
    fn text(self) -> String {
        match self {
            Self::Tagged(TaggedValue::Bool(b)) | Self::Bool(b) => {
                if b { "on" } else { "off" }.to_string()
            }
            Self::Tagged(TaggedValue::Int(n)) | Self::Int(n) => n.to_string(),
            Self::Tagged(TaggedValue::Float(x)) | Self::Float(x) => x.to_string(),
            Self::Tagged(TaggedValue::Text(t)) | Self::Text(t) => t,
            Self::Tagged(TaggedValue::Auto) => "auto".to_string(),
        }
    }
}

impl TryFrom<SetControlWire> for SetControlAsk {
    type Error = String;

    fn try_from(wire: SetControlWire) -> Result<Self, String> {
        Ok(match wire {
            SetControlWire::Tagged {
                camera,
                target,
                frame,
            } => Self {
                camera,
                target,
                frame,
            },
            SetControlWire::Named {
                camera,
                name,
                value,
                frame,
            } => Self {
                camera,
                target: SetControlTarget::Named {
                    name,
                    value: value.text(),
                },
                frame,
            },
            SetControlWire::Device {
                camera,
                id,
                value,
                frame,
            } => {
                let target = match value {
                    ValueWire::Tagged(TaggedValue::Float(x)) | ValueWire::Float(x) => {
                        SetControlTarget::DeviceReal {
                            id,
                            value: x as f32,
                        }
                    }
                    ValueWire::Tagged(TaggedValue::Bool(b)) | ValueWire::Bool(b) => {
                        SetControlTarget::Device {
                            id,
                            value: i64::from(b),
                        }
                    }
                    ValueWire::Tagged(TaggedValue::Int(n)) | ValueWire::Int(n) => {
                        SetControlTarget::Device { id, value: n }
                    }
                    ValueWire::Tagged(TaggedValue::Text(t)) | ValueWire::Text(t) => {
                        let value = t
                            .trim()
                            .parse::<i64>()
                            .map_err(|_| format!("device control {id}: {t:?} is not a number"))?;
                        SetControlTarget::Device { id, value }
                    }
                    ValueWire::Tagged(TaggedValue::Auto) => {
                        return Err(format!("device control {id} takes a number, not auto"));
                    }
                };
                Self {
                    camera,
                    target,
                    frame,
                }
            }
        })
    }
}

/// Output 0 size choice for [`SetIspOutputsAsk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IspSizeAsk {
    /// Match the sensor's raw dimensions (`size=raw`).
    Raw,
    /// Explicit processed output dimensions (`size=<w>x<h>`).
    Explicit { width: u32, height: u32 },
}

/// Output 1 configuration for [`SetIspOutputsAsk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IspSecondAsk {
    /// Turn output 1 off (`second=off`).
    Off,
    /// Enable output 1 with a fourcc and explicit size (`second=<format>:<w>x<h>`).
    Enabled {
        format: String,
        width: u32,
        height: u32,
    },
}

/// Arguments for [`ACTION_SET_ISP_OUTPUTS`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetIspOutputsAsk {
    #[serde(default)]
    pub camera: String,
    /// Output 0 fourcc (e.g. `NV12`, `RGB3`); `None` keeps current.
    #[serde(default)]
    pub format: Option<String>,
    /// Output 0 size; `None` keeps current.
    #[serde(default)]
    pub size: Option<IspSizeAsk>,
    /// Output 1 configuration; `None` keeps current.
    #[serde(default)]
    pub second: Option<IspSecondAsk>,
}

impl SetIspOutputsAsk {
    /// Converts into `styx_control_client::IspAsk`.
    #[must_use]
    pub fn as_isp_ask(&self) -> IspAsk<'_> {
        IspAsk {
            format: self.format.as_deref(),
            size: self.size.map(|s| match s {
                IspSizeAsk::Raw => None,
                IspSizeAsk::Explicit { width, height } => Some((width, height)),
            }),
            second: self.second.as_ref().map(|s| match s {
                IspSecondAsk::Off => None,
                IspSecondAsk::Enabled {
                    format,
                    width,
                    height,
                } => Some((format.as_str(), *width, *height)),
            }),
        }
    }
}

/// Arguments for [`ACTION_RECORD_START`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordStartAsk {
    #[serde(default)]
    pub camera: String,
    /// Which camera stream socket to record (`raw`, `isp0`, `isp1`). Defaults to `raw`.
    #[serde(default)]
    pub stream: StreamKind,
    /// Destination `.styxrec` file path.
    pub path: String,
    /// Optional bounded write-behind queue size in bytes (defaults to 16 MiB).
    #[serde(default)]
    pub queue_bytes: Option<usize>,
    /// Stop by itself once this many seconds of the camera's time are recorded (from the first
    /// frame's timestamp). `None` or 0: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seconds: Option<u64>,
    /// Stop by itself before the frames' bytes would pass this many (the file adds a few dozen
    /// bytes a frame). `None` or 0: no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
}

/// Arguments for [`ACTION_RECORD_STATUS`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordStatusAsk {
    /// Camera id, or empty/`None` for all recordings.
    #[serde(default)]
    pub camera: Option<String>,
}

/// Arguments for [`ACTION_SET_PHASE`]: the grid `reference_ns + k × period_ns` in the camera's
/// board's `CLOCK_MONOTONIC`, or both absent to let the camera run at its own phase. Refused
/// ([`code::UNSUPPORTED`]) unless the camera's config has `phase_lock = true`. The reply is an
/// [`AckReply`]; the lock's state is on the camera's status topic (`phase`, `phase_err_us`,
/// `phase_nudges`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPhaseAsk {
    #[serde(default)]
    pub camera: String,
    #[serde(default)]
    pub reference_ns: Option<u64>,
    #[serde(default)]
    pub period_ns: Option<u64>,
}

/// Simple acknowledgment reply (`start`, `stop`, `set_control`, `set_phase`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckReply {
    pub ok: bool,
}

/// `set_control`'s reply: `ok`, and when the value was outside what the mode allows now
/// (`effective`), the value applied at its nearest bound. A reader of [`AckReply`] reads it too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetControlReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<AppliedReply>,
}

/// A value applied at the nearest bound of what the mode allows now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedReply {
    /// The value applied, in the control's unit (exposure: microseconds).
    pub value: u32,
    /// The value asked for.
    pub asked: u32,
    /// `ceiling` or `floor`.
    pub clamp: String,
    /// What the mode allows now, `[lo, hi]`.
    pub effective: [u32; 2],
}

impl From<styx_control_client::Applied> for AppliedReply {
    fn from(a: styx_control_client::Applied) -> Self {
        Self {
            value: a.value,
            asked: a.asked,
            clamp: a.clamp,
            effective: [a.effective.0, a.effective.1],
        }
    }
}

/// Summary of one camera in [`ListReply`] and the `styx.cameras` topic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CameraSummary {
    pub id: String,
    pub resource: String,
    pub state: Option<String>,
    /// Who the camera is claimed for: only that account may change it.
    #[serde(default)]
    pub claimed_by: Option<String>,
    pub owner: Option<String>,
    pub health: Option<String>,
    pub socket: Option<String>,
    pub isp0_socket: Option<String>,
    pub isp1_socket: Option<String>,
    pub frames: Option<u64>,
    pub last_id: Option<u64>,
    pub controls_seq: Option<u64>,
    pub requested_milli: Option<u32>,
    pub achieved_milli: Option<u32>,
    pub measured_milli: Option<u32>,
    pub mode_asked: Option<String>,
    pub switches: Option<u64>,
    pub isp: Option<String>,
    pub isp_out0: Option<String>,
    pub isp_out1: Option<String>,
    pub isp_changes: Option<u64>,
    pub isp_3a: Option<String>,
    pub ae_state: Option<String>,
    pub wb_gains: Option<(u64, u64)>,
    pub colour_temperature: Option<u32>,
    pub flicker: Option<String>,
    pub gain_requested: Option<u32>,
    pub gain_applied: Option<u32>,
    /// The exposure asked for last and the one the sensor reports in force, in microseconds
    /// (absent until it reports, and for a camera without exposure).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_requested: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_applied: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_viewers: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_encode_us: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_bytes_per_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_mbps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_avg_frame_bytes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_achieved_fps: Option<f64>,
    /// The config's name for people (`label`), absent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// A repeating replay's ids per pass: pass `k` starts at id `k·N` (absent while unknown and
    /// for a camera that is no replay).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_frames: Option<u64>,
    /// The phase lock (`off`, `slewing`, `locked`), absent on a camera whose config has none; its
    /// last error in microseconds and the steps it took.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_err_us: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_nudges: Option<u64>,
    pub last_error: Option<String>,
    pub recording: bool,
    /// The raw ring: buffers, the reserve the camera keeps, frames given back from the keep
    /// window, and readers cut off for the reserve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffers: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reclaimed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_cuts: Option<u64>,
    /// The last reader cut off for the reserve, of any of the camera's rings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_reader: Option<CutReaderSummary>,
    /// The mode in force: its index (none for a V4L2 format with no index), format, bits, why it
    /// was picked and its text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_text: Option<String>,
    /// Each processed output's ring while it is up: buffers, reserve, readers cut off for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isp0_buffers: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isp0_reserve: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isp0_reserve_cuts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isp1_buffers: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isp1_reserve: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isp1_reserve_cuts: Option<u64>,
}

impl CameraSummary {
    /// Builds a summary from a `styx-service` [`CameraLine`] and current recording flag.
    #[must_use]
    pub fn from_line(line: &CameraLine, recording: bool) -> Self {
        let has_preview = line.preview.is_some();
        let preview_bytes_per_sec = has_preview.then(|| line.preview_bytes_per_sec.unwrap_or(0));
        let preview_mbps = preview_bytes_per_sec.map(|bps| bps as f64 * 8.0 / 1_000_000.0);
        let preview_avg_frame_bytes =
            has_preview.then(|| line.preview_avg_frame_bytes.unwrap_or(0));
        let preview_achieved_fps =
            has_preview.then(|| f64::from(line.preview_achieved_fps_milli.unwrap_or(0)) / 1000.0);
        Self {
            id: line.id.clone(),
            resource: camera_resource_name(&line.id),
            state: line.state.clone(),
            claimed_by: line.claimed_by.clone(),
            owner: line.owner.clone(),
            health: line.health.clone(),
            socket: line.socket.as_ref().map(|p| p.display().to_string()),
            isp0_socket: line.isp_sockets[0]
                .as_ref()
                .map(|p| p.display().to_string()),
            isp1_socket: line.isp_sockets[1]
                .as_ref()
                .map(|p| p.display().to_string()),
            frames: line.frames,
            last_id: line.last_id,
            controls_seq: line.controls_seq,
            requested_milli: line.requested_milli,
            achieved_milli: line.achieved_milli,
            measured_milli: line.measured_milli,
            mode_asked: line.mode_asked.clone(),
            switches: line.switches,
            isp: line.isp.clone(),
            isp_out0: line.isp_outputs[0].clone(),
            isp_out1: line.isp_outputs[1].clone(),
            isp_changes: line.isp_changes,
            isp_3a: line.isp_3a.clone(),
            ae_state: line.ae_state.clone(),
            wb_gains: line.wb_gains,
            colour_temperature: line.colour_temperature,
            flicker: line.flicker.clone(),
            gain_requested: line.gain_requested,
            gain_applied: line.gain_applied,
            exposure_requested: line.exposure_requested,
            exposure_applied: line.exposure_applied,
            preview_topic: line.preview.clone(),
            preview_viewers: has_preview.then(|| line.preview_viewers.unwrap_or(0)),
            preview_encode_us: has_preview.then_some(line.preview_encode_us).flatten(),
            preview_bytes_per_sec,
            preview_mbps,
            preview_avg_frame_bytes,
            preview_achieved_fps,
            label: line.label.clone(),
            replay_frames: line.replay_frames,
            phase: line.phase.clone(),
            phase_err_us: line.phase_err_us,
            phase_nudges: line.phase_nudges,
            last_error: line.last_error.clone(),
            recording,
            buffers: line.buffers,
            reserve: line.reserve,
            reclaimed: line.reclaimed,
            reserve_cuts: line.reserve_cuts,
            cut_reader: line.cut_reader.as_ref().map(CutReaderSummary::from),
            mode: line.mode,
            format: line.format.clone(),
            bits: line.bits,
            mode_reason: line.mode_reason.clone(),
            mode_text: line.mode_text.clone(),
            isp0_buffers: line.isp_buffers[0],
            isp0_reserve: line.isp_reserve[0],
            isp0_reserve_cuts: line.isp_reserve_cuts[0],
            isp1_buffers: line.isp_buffers[1],
            isp1_reserve: line.isp_reserve[1],
            isp1_reserve_cuts: line.isp_reserve_cuts[1],
        }
    }

    /// Returns `true` if `self` already matches `line` and `recording`, without allocating.
    #[must_use]
    pub fn matches_line(&self, line: &CameraLine, recording: bool) -> bool {
        let has_preview = line.preview.is_some();
        let preview_bytes_per_sec = has_preview.then(|| line.preview_bytes_per_sec.unwrap_or(0));
        let preview_mbps = preview_bytes_per_sec.map(|bps| bps as f64 * 8.0 / 1_000_000.0);
        let preview_avg_frame_bytes =
            has_preview.then(|| line.preview_avg_frame_bytes.unwrap_or(0));
        let preview_achieved_fps =
            has_preview.then(|| f64::from(line.preview_achieved_fps_milli.unwrap_or(0)) / 1000.0);
        self.id == line.id
            && resource_name_matches(&self.resource, &line.id)
            && self.state == line.state
            && self.claimed_by == line.claimed_by
            && self.owner == line.owner
            && self.health == line.health
            && opt_path_matches(&self.socket, line.socket.as_deref())
            && opt_path_matches(&self.isp0_socket, line.isp_sockets[0].as_deref())
            && opt_path_matches(&self.isp1_socket, line.isp_sockets[1].as_deref())
            && self.frames == line.frames
            && self.last_id == line.last_id
            && self.controls_seq == line.controls_seq
            && self.requested_milli == line.requested_milli
            && self.achieved_milli == line.achieved_milli
            && self.measured_milli == line.measured_milli
            && self.mode_asked == line.mode_asked
            && self.switches == line.switches
            && self.isp == line.isp
            && self.isp_out0 == line.isp_outputs[0]
            && self.isp_out1 == line.isp_outputs[1]
            && self.isp_changes == line.isp_changes
            && self.isp_3a == line.isp_3a
            && self.ae_state == line.ae_state
            && self.wb_gains == line.wb_gains
            && self.colour_temperature == line.colour_temperature
            && self.flicker == line.flicker
            && self.gain_requested == line.gain_requested
            && self.gain_applied == line.gain_applied
            && self.exposure_requested == line.exposure_requested
            && self.exposure_applied == line.exposure_applied
            && self.preview_topic == line.preview
            && self.preview_viewers == has_preview.then(|| line.preview_viewers.unwrap_or(0))
            && self.preview_encode_us == has_preview.then_some(line.preview_encode_us).flatten()
            && self.preview_bytes_per_sec == preview_bytes_per_sec
            && self.preview_mbps == preview_mbps
            && self.preview_avg_frame_bytes == preview_avg_frame_bytes
            && self.preview_achieved_fps == preview_achieved_fps
            && self.label == line.label
            && self.replay_frames == line.replay_frames
            && self.phase == line.phase
            && self.phase_err_us == line.phase_err_us
            && self.phase_nudges == line.phase_nudges
            && self.last_error == line.last_error
            && self.recording == recording
            && self.buffers == line.buffers
            && self.reserve == line.reserve
            && self.reclaimed == line.reclaimed
            && self.reserve_cuts == line.reserve_cuts
            && match (&self.cut_reader, &line.cut_reader) {
                (None, None) => true,
                (Some(a), Some(b)) => a.matches(b),
                _ => false,
            }
            && self.mode == line.mode
            && self.format == line.format
            && self.bits == line.bits
            && self.mode_reason == line.mode_reason
            && self.mode_text == line.mode_text
            && self.isp0_buffers == line.isp_buffers[0]
            && self.isp0_reserve == line.isp_reserve[0]
            && self.isp0_reserve_cuts == line.isp_reserve_cuts[0]
            && self.isp1_buffers == line.isp_buffers[1]
            && self.isp1_reserve == line.isp_reserve[1]
            && self.isp1_reserve_cuts == line.isp_reserve_cuts[1]
    }
}

fn opt_path_matches(text: &Option<String>, path: Option<&std::path::Path>) -> bool {
    match (text, path) {
        (None, None) => true,
        (Some(s), Some(p)) => match p.to_str() {
            Some(p_str) => s == p_str,
            None => s.as_str() == p.display().to_string(),
        },
        _ => false,
    }
}

fn resource_name_matches(resource: &str, camera_id: &str) -> bool {
    const MAX_SUFFIX: usize = 42;
    let Some(rest) = resource.strip_prefix(RESOURCE_PREFIX) else {
        return false;
    };
    let mut rest_bytes = rest.bytes();
    let mut len = 0usize;
    for ch in camera_id.chars() {
        if len >= MAX_SUFFIX {
            break;
        }
        let b = if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':') {
            ch as u8
        } else {
            b'_'
        };
        if rest_bytes.next() != Some(b) {
            return false;
        }
        len += 1;
    }
    rest_bytes.next().is_none()
}

/// A reader the camera cut off, in [`CameraSummary`]: it held frames while the camera needed their
/// buffers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutReaderSummary {
    /// The ring it read: `raw`, `isp0` or `isp1`.
    pub ring: String,
    /// Its process's name (empty when it had gone) and number.
    pub name: String,
    pub pid: Option<i32>,
    /// How many frames older than the newest it held, and how many of those the ring's readers
    /// together may hold.
    pub held: u64,
    pub room: u64,
}

impl CutReaderSummary {
    fn matches(&self, cut: &CutReader) -> bool {
        self.ring == cut.ring
            && self.name == cut.name
            && self.pid == cut.pid
            && self.held == cut.held
            && self.room == cut.room
    }
}

impl From<&CutReader> for CutReaderSummary {
    fn from(cut: &CutReader) -> Self {
        Self {
            ring: cut.ring.clone(),
            name: cut.name.clone(),
            pid: cut.pid,
            held: cut.held,
            room: cut.room,
        }
    }
}

/// Summary of one copy site in [`ListReply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopySummary {
    pub site: String,
    pub copies: u64,
    pub bytes: u64,
    pub bytes_read: Option<u64>,
}

impl From<&CopyLine> for CopySummary {
    fn from(line: &CopyLine) -> Self {
        Self {
            site: line.site.clone(),
            copies: line.copies,
            bytes: line.bytes,
            bytes_read: line.bytes_read,
        }
    }
}

/// Reply for [`ACTION_LIST`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ListReply {
    pub cameras: Vec<CameraSummary>,
    pub copies: Vec<CopySummary>,
}

impl ListReply {
    #[must_use]
    pub fn from_listing(listing: &Listing, is_recording: impl Fn(&str) -> bool) -> Self {
        Self {
            cameras: listing
                .cameras
                .iter()
                .map(|cam| CameraSummary::from_line(cam, is_recording(&cam.id)))
                .collect(),
            copies: listing.copies.iter().map(CopySummary::from).collect(),
        }
    }
}

/// Summary of one sensor mode in [`ModesReply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeSummary {
    pub index: u16,
    pub width: u32,
    pub height: u32,
    pub max_fps_milli: u32,
    pub bits: u8,
    pub format: Option<String>,
    /// The rates it runs at, fastest first, in milli-fps: a mode switch takes any of them. Empty
    /// when it runs at any in `rate_range_milli`, or when the driver gives none.
    #[serde(default)]
    pub rates_milli: Vec<u32>,
    /// The slowest and fastest of its rates, every one between them one it runs at.
    #[serde(default)]
    pub rate_range_milli: Option<(u32, u32)>,
    pub current: bool,
}

impl From<&ModeEntry> for ModeSummary {
    fn from(entry: &ModeEntry) -> Self {
        Self {
            index: entry.index,
            width: entry.width,
            height: entry.height,
            max_fps_milli: entry.max_fps_milli,
            bits: entry.bits,
            format: entry.format.clone(),
            rates_milli: match &entry.rates {
                Rates::Listed(rates) => rates.clone(),
                Rates::Range { .. } | Rates::Unknown => Vec::new(),
            },
            rate_range_milli: match entry.rates {
                Rates::Range { min, max } => Some((min, max)),
                Rates::Listed(_) | Rates::Unknown => None,
            },
            current: entry.current,
        }
    }
}

/// Summary of one V4L2 size range in [`ModesReply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeSummary {
    pub index: u16,
    pub min: (u32, u32),
    pub max: (u32, u32),
    pub step: (u32, u32),
    pub max_fps_milli: u32,
    pub bits: u8,
    pub format: Option<String>,
    /// The rates it runs at, fastest first, in milli-fps: a mode switch takes any of them. Empty
    /// when it runs at any in `rate_range_milli`, or when the driver gives none.
    #[serde(default)]
    pub rates_milli: Vec<u32>,
    /// The slowest and fastest of its rates, every one between them one it runs at.
    #[serde(default)]
    pub rate_range_milli: Option<(u32, u32)>,
    pub current: bool,
}

impl From<&RangeEntry> for RangeSummary {
    fn from(entry: &RangeEntry) -> Self {
        Self {
            index: entry.index,
            min: entry.min,
            max: entry.max,
            step: entry.step,
            max_fps_milli: entry.max_fps_milli,
            bits: entry.bits,
            format: entry.format.clone(),
            rates_milli: match &entry.rates {
                Rates::Listed(rates) => rates.clone(),
                Rates::Range { .. } | Rates::Unknown => Vec::new(),
            },
            rate_range_milli: match entry.rates {
                Rates::Range { min, max } => Some((min, max)),
                Rates::Listed(_) | Rates::Unknown => None,
            },
            current: entry.current,
        }
    }
}

/// Reply for [`ACTION_MODES`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModesReply {
    pub modes: Vec<ModeSummary>,
    pub ranges: Vec<RangeSummary>,
}

impl From<&ModeListing> for ModesReply {
    fn from(listing: &ModeListing) -> Self {
        Self {
            modes: listing.modes.iter().map(ModeSummary::from).collect(),
            ranges: listing.ranges.iter().map(RangeSummary::from).collect(),
        }
    }
}

/// Reply for [`ACTION_SWITCH_MODE`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchModeReply {
    pub pending: bool,
    pub mode: Option<u16>,
    pub width: u32,
    pub height: u32,
    pub fps_milli: Option<u32>,
    pub format: Option<String>,
    pub generation: Option<u64>,
    pub aaa: Option<String>,
}

impl From<SwitchAnswer> for SwitchModeReply {
    fn from(answer: SwitchAnswer) -> Self {
        Self {
            pending: answer.pending,
            mode: answer.mode,
            width: answer.width,
            height: answer.height,
            fps_milli: answer.fps_milli,
            format: answer.format,
            generation: answer.generation,
            aaa: answer.aaa,
        }
    }
}

/// Reply for [`ACTION_SET_ISP_OUTPUTS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetIspOutputsReply {
    pub state: String,
    pub output0: String,
    pub output1: Option<String>,
    pub generations: Vec<u64>,
    pub aaa: Option<String>,
}

impl From<IspAnswer> for SetIspOutputsReply {
    fn from(answer: IspAnswer) -> Self {
        Self {
            state: answer.state,
            output0: answer.output0,
            output1: answer.output1,
            generations: answer.generations,
            aaa: answer.aaa,
        }
    }
}

/// Arguments for [`ACTION_SET_PREVIEW`]; omitted fields keep the current preview setting.
/// Omitting all optional fields returns the active preview settings unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPreviewAsk {
    #[serde(default)]
    pub camera: String,
    /// Preview frame-rate cap in milli-fps (`1..=120000`).
    #[serde(default)]
    pub fps_milli: Option<u32>,
    /// Maximum preview width in pixels (`16..=1920`).
    #[serde(default)]
    pub max_width: Option<u32>,
    /// JPEG quality (`1..=100`).
    #[serde(default)]
    pub quality: Option<u8>,
}

impl SetPreviewAsk {
    /// Converts to [`PreviewAsk`] for `styx-control-client`.
    #[must_use]
    pub const fn to_client_ask(&self) -> PreviewAsk {
        PreviewAsk {
            fps_milli: self.fps_milli,
            max_width: self.max_width,
            quality: self.quality,
        }
    }
}

/// Reply for [`ACTION_SET_PREVIEW`]: the active preview topic and settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetPreviewReply {
    pub topic: String,
    pub fps_milli: u32,
    pub max_width: u32,
    pub quality: u8,
}

impl From<PreviewAnswer> for SetPreviewReply {
    fn from(answer: PreviewAnswer) -> Self {
        Self {
            topic: answer.topic,
            fps_milli: answer.fps_milli,
            max_width: answer.max_width,
            quality: answer.quality,
        }
    }
}

/// Serialized control value for [`StandardControlSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlValueSummary {
    NoFrame,
    Auto,
    Manual { value: u32 },
    Flag { value: bool },
    Rect,
    Text { value: String },
}

impl From<&Shown> for ControlValueSummary {
    fn from(shown: &Shown) -> Self {
        match shown {
            Shown::NoFrame => Self::NoFrame,
            Shown::Rect => Self::Rect,
            Shown::Value(ControlValue::Auto) => Self::Auto,
            Shown::Value(ControlValue::Manual(value)) => Self::Manual { value: *value },
            Shown::Value(ControlValue::Flag(value)) => Self::Flag { value: *value },
            Shown::Value(ControlValue::Crop(_)) => Self::Rect,
            Shown::Text(value) => Self::Text {
                value: value.clone(),
            },
        }
    }
}

/// Serialized range span for [`StandardControlSummary`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpanSummary {
    Range { min: u32, max: u32 },
    FloatRange { min: f64, max: f64 },
    Enum { options: Vec<String> },
    Flag,
    Rect,
}

impl From<Span> for SpanSummary {
    fn from(span: Span) -> Self {
        match span {
            Span::Manual { min, max } => Self::Range { min, max },
            Span::Flag => Self::Flag,
            Span::Rect => Self::Rect,
        }
    }
}

fn is_float_shown(shown: &Shown) -> bool {
    matches!(shown, Shown::Text(text) if text.contains('.') && text.parse::<f64>().is_ok_and(f64::is_finite))
}

fn span_summary(line: &ControlLine) -> Option<SpanSummary> {
    if let Some(text) = line.range_text.as_deref() {
        if text.contains('|') {
            let options = text.split('|').map(str::to_owned).collect::<Vec<_>>();
            if !options.is_empty() {
                return Some(SpanSummary::Enum { options });
            }
        }
        if let Some((min_s, max_s)) = text.split_once("..") {
            let float_control = line.range.is_none()
                || is_float_shown(&line.value)
                || line.default.as_ref().is_some_and(is_float_shown);
            if float_control
                && let (Ok(min), Ok(max)) = (min_s.parse::<f64>(), max_s.parse::<f64>())
                && min.is_finite()
                && max.is_finite()
                && min <= max
            {
                return Some(SpanSummary::FloatRange { min, max });
            }
        }
    }
    line.range.map(SpanSummary::from)
}

/// Summary of one standard control in [`ControlsReply`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StandardControlSummary {
    pub name: String,
    /// The value in force.
    pub value: ControlValueSummary,
    /// The value asked for, when it is not the one in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<ControlValueSummary>,
    pub unit: Option<String>,
    pub range: Option<SpanSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_text: Option<String>,
    pub step: Option<u32>,
    pub default: Option<ControlValueSummary>,
    pub effective: Option<(u32, u32)>,
    pub auto: Option<bool>,
    pub access: String,
}

impl From<&ControlLine> for StandardControlSummary {
    fn from(line: &ControlLine) -> Self {
        Self {
            name: line.name.clone(),
            value: ControlValueSummary::from(&line.value),
            asked: line.asked.as_ref().map(ControlValueSummary::from),
            unit: line.unit.clone(),
            range: span_summary(line),
            range_text: line.range_text.clone(),
            step: line.step,
            default: line.default.as_ref().map(ControlValueSummary::from),
            effective: line.effective,
            auto: line.auto,
            access: access_name(line.access).to_owned(),
        }
    }
}

/// Menu entry for a device control in [`DeviceControlSummary`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuEntrySummary {
    pub value: i64,
    pub label: Option<String>,
}

/// Summary of one device control in [`ControlsReply`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceControlSummary {
    pub id: u32,
    pub name: String,
    pub kind: String,
    pub access: String,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub step: Option<u64>,
    pub default: Option<i64>,
    pub effective: Option<(i64, i64)>,
    pub value: Option<i64>,
    pub real_min: Option<f32>,
    pub real_max: Option<f32>,
    pub real_default: Option<f32>,
    pub real_value: Option<f32>,
    pub standard: Option<String>,
    pub menu: Vec<MenuEntrySummary>,
}

impl From<&DeviceLine> for DeviceControlSummary {
    fn from(line: &DeviceLine) -> Self {
        let (real_min, real_max, real_default, real_value) = match line.real {
            Some(real) => (
                real.min.map(|r| r.0),
                real.max.map(|r| r.0),
                real.default.map(|r| r.0),
                real.value.map(|r| r.0),
            ),
            None => (None, None, None, None),
        };
        Self {
            id: line.id,
            name: line.name.clone(),
            kind: device_kind_name(line.kind).to_owned(),
            access: access_name(line.access).to_owned(),
            min: line.min,
            max: line.max,
            step: line.step,
            default: line.default,
            effective: line.effective,
            value: line.value,
            real_min,
            real_max,
            real_default,
            real_value,
            standard: line.standard.clone(),
            menu: line
                .menu
                .iter()
                .map(|entry| MenuEntrySummary {
                    value: entry.value,
                    label: entry.label.clone(),
                })
                .collect(),
        }
    }
}

/// Reply for [`ACTION_CONTROLS`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ControlsReply {
    pub seq: Option<u64>,
    pub standard: Vec<StandardControlSummary>,
    pub device: Vec<DeviceControlSummary>,
}

impl From<&ControlsAnswer> for ControlsReply {
    fn from(answer: &ControlsAnswer) -> Self {
        Self {
            seq: answer.seq,
            standard: answer
                .standard
                .iter()
                .map(StandardControlSummary::from)
                .collect(),
            device: answer
                .device
                .iter()
                .map(DeviceControlSummary::from)
                .collect(),
        }
    }
}

/// Status of one camera's recording, returned by [`ACTION_RECORD_START`], [`ACTION_RECORD_STOP`]
/// and inside [`RecordStatusListReply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordStatusReply {
    pub camera: String,
    pub stream: StreamKind,
    pub path: String,
    pub active: bool,
    pub frames: u64,
    pub frames_dropped: u64,
    pub written_bytes: u64,
    pub error: Option<String>,
    /// Why the recording ended by itself (`max_seconds` or `max_bytes`); absent while it runs
    /// and when it was stopped or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
}

/// Reply for [`ACTION_RECORD_STATUS`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordStatusListReply {
    pub recordings: Vec<RecordStatusReply>,
}

/// Maps a `styx-service` camera id to a valid Orion resource name (`styx.<sanitized>`), leaving
/// room for `.status` and per-camera action suffixes inside Orion's 63-byte name limit.
#[must_use]
pub fn camera_resource_name(camera_id: &str) -> String {
    // Longest suffix we append to a camera resource is `.set_isp_outputs` (16 bytes).
    // 63 - 16 = 47 bytes max for the resource name; prefix `styx.` is 5 bytes -> 42 bytes max.
    const MAX_SUFFIX: usize = 42;
    let mut out = String::with_capacity(RESOURCE_PREFIX.len() + camera_id.len().min(MAX_SUFFIX));
    out.push_str(RESOURCE_PREFIX);
    for ch in camera_id.chars() {
        if out.len() >= RESOURCE_PREFIX.len() + MAX_SUFFIX {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.len() == RESOURCE_PREFIX.len() {
        out.push_str("camera");
    }
    out
}

/// Maps a [`styx_control_client::Error`] to an Orion `(Outcome, code, detail)`.
#[must_use]
pub fn map_control_error(err: &ControlError) -> (orion::actions::Outcome, u32, String) {
    use orion::actions::Outcome;
    let (outcome, status) = match err.kind {
        ErrorKind::NotFound => (Outcome::Rejected, code::NOT_FOUND),
        ErrorKind::Range => (Outcome::Rejected, code::RANGE),
        ErrorKind::Access => (Outcome::Rejected, code::ACCESS),
        ErrorKind::Invalid => (Outcome::Rejected, code::INVALID),
        ErrorKind::Unsupported => (Outcome::Rejected, code::UNSUPPORTED),
        ErrorKind::Timeout => (Outcome::TimedOut, code::TIMEOUT),
        ErrorKind::Stopped => (Outcome::Failed, code::STOPPED),
        ErrorKind::Unreachable => (Outcome::Failed, code::UNREACHABLE),
        ErrorKind::Io | ErrorKind::Protocol | ErrorKind::Service => {
            (Outcome::Failed, code::SERVICE)
        }
    };
    (outcome, status, err.message.clone())
}

const fn access_name(access: Access) -> &'static str {
    match access {
        Access::ReadWrite => "read_write",
        Access::ReadOnly => "read_only",
        Access::Inactive => "inactive",
        Access::Grabbed => "grabbed",
        Access::Disabled => "disabled",
    }
}

const fn device_kind_name(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Integer => "integer",
        DeviceKind::Integer64 => "integer64",
        DeviceKind::Boolean => "boolean",
        DeviceKind::Menu => "menu",
        DeviceKind::Bitmask => "bitmask",
        DeviceKind::Button => "button",
        DeviceKind::Float => "float",
        DeviceKind::Rect => "rect",
        DeviceKind::Other => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(json: &str) -> SetControlAsk {
        serde_json::from_str(json).unwrap_or_else(|e| panic!("{json}: {e}"))
    }

    fn named(json: &str) -> (String, String) {
        match ask(json).target {
            SetControlTarget::Named { name, value } => (name, value),
            other => panic!("{json}: {other:?}"),
        }
    }

    /// Every board caller (Atlas's Cameras page, the bridge's own `set_named`) sends no frame:
    /// in every shape that is [`FROM_NEWEST`], from the newest frame read on.
    #[test]
    fn a_set_with_the_frame_left_out_is_from_the_newest_frame() {
        for json in [
            r#"{"camera":"c","name":"exposure","value":157709}"#,
            r#"{"camera":"c","name":"exposure","value":{"kind":"int","value":157709}}"#,
            r#"{"camera":"c","id":10094850,"value":157709}"#,
            r#"{"camera":"c","kind":"named","name":"exposure","value":"157709"}"#,
        ] {
            assert_eq!(ask(json).frame, FROM_NEWEST, "{json}");
        }
        assert_eq!(FROM_NEWEST, 0, "0 and a frame left out are one case");
    }

    #[test]
    fn the_cameras_page_shape_is_read_by_name() {
        let pairs = [
            (
                r#"{"camera":"c","name":"rotation","value":{"kind":"int","value":90}}"#,
                ("rotation", "90"),
            ),
            (
                r#"{"camera":"c","name":"colour","value":{"kind":"text","value":"mono"}}"#,
                ("colour", "mono"),
            ),
            (
                r#"{"camera":"c","name":"h_flip","value":{"kind":"bool","value":true}}"#,
                ("h_flip", "on"),
            ),
            (
                r#"{"camera":"c","name":"ev","value":{"kind":"float","value":-0.5}}"#,
                ("ev", "-0.5"),
            ),
            (
                r#"{"camera":"c","name":"exposure","value":{"kind":"auto"}}"#,
                ("exposure", "auto"),
            ),
            (
                r#"{"camera":"c","name":"exposure","value":"auto"}"#,
                ("exposure", "auto"),
            ),
            (r#"{"camera":"c","name":"gain","value":4}"#, ("gain", "4")),
        ];
        for (json, (name, value)) in pairs {
            assert_eq!(named(json), (name.to_string(), value.to_string()), "{json}");
            assert_eq!(ask(json).camera, "c");
        }
    }

    #[test]
    fn the_tagged_shape_still_reads() {
        let a =
            ask(r#"{"camera":"c","kind":"named","name":"saturation","value":"1.25","frame":7}"#);
        assert_eq!(a.frame, 7);
        assert_eq!(
            a.target,
            SetControlTarget::Named {
                name: "saturation".to_string(),
                value: "1.25".to_string()
            }
        );
        let d = ask(r#"{"camera":"c","kind":"device","id":9963776,"value":3}"#);
        assert_eq!(
            d.target,
            SetControlTarget::Device {
                id: 9_963_776,
                value: 3
            }
        );
    }

    #[test]
    fn device_controls_are_read_by_id() {
        let int = ask(r#"{"camera":"c","id":12,"value":{"kind":"int","value":5}}"#);
        assert_eq!(int.target, SetControlTarget::Device { id: 12, value: 5 });
        let flag = ask(r#"{"camera":"c","id":12,"value":{"kind":"bool","value":true}}"#);
        assert_eq!(flag.target, SetControlTarget::Device { id: 12, value: 1 });
        let real = ask(r#"{"camera":"c","id":12,"value":{"kind":"float","value":0.5}}"#);
        assert_eq!(
            real.target,
            SetControlTarget::DeviceReal { id: 12, value: 0.5 }
        );
        assert!(
            serde_json::from_str::<SetControlAsk>(
                r#"{"camera":"c","id":12,"value":{"kind":"auto"}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn standard_control_summary_exposes_enum_and_float_ranges() {
        let answer = styx_control_proto::parse_controls_answer(&[
            "seq 1".to_string(),
            "control flicker unit=- range=off|50|60|auto step=unknown default=off effective=unknown auto=true access=read_write value=off".to_string(),
            "control exposure_mode unit=- range=normal|short|long step=unknown default=normal effective=unknown auto=false access=read_write value=normal".to_string(),
            "control metering_mode unit=- range=centre-weighted|matrix|spot step=unknown default=centre-weighted effective=unknown auto=false access=read_write value=matrix".to_string(),
            "control constraint_mode unit=- range=normal|highlight step=unknown default=normal effective=unknown auto=false access=read_write value=normal".to_string(),
            "control awb_mode unit=- range=auto|daylight|cloudy step=unknown default=auto effective=unknown auto=false access=read_write value=auto".to_string(),
            "control colour unit=- range=colour|mono step=unknown default=colour effective=unknown auto=false access=read_write value=colour".to_string(),
            "control rotation unit=deg range=0|90|180|270 step=unknown default=0 effective=unknown auto=false access=read_write value=0".to_string(),
            "control ev unit=stops range=-8..8 step=unknown default=0.00 effective=unknown auto=false access=read_write value=0.00".to_string(),
            "control brightness unit=- range=-1..1 step=unknown default=0.00 effective=unknown auto=false access=read_write value=0.00".to_string(),
            "control contrast unit=- range=0..4 step=unknown default=1.00 effective=unknown auto=false access=read_write value=1.00".to_string(),
            "control exposure unit=us range=9..33333 step=1 default=auto effective=9..8099 auto=true access=read_write value=5000".to_string(),
            "control ae unit=- range=flag step=unknown default=on effective=unknown auto=false access=read_write value=on".to_string(),
        ]);
        let reply = ControlsReply::from(&answer);
        let by_name = |name: &str| {
            reply
                .standard
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
        };

        let flicker = by_name("flicker");
        assert_eq!(
            flicker.value,
            ControlValueSummary::Text {
                value: "off".to_owned()
            }
        );
        assert_eq!(
            flicker.default,
            Some(ControlValueSummary::Text {
                value: "off".to_owned()
            })
        );
        assert_eq!(flicker.auto, Some(true));
        assert_eq!(
            flicker.range,
            Some(SpanSummary::Enum {
                options: vec!["off".into(), "50".into(), "60".into(), "auto".into()],
            })
        );
        assert_eq!(flicker.range_text.as_deref(), Some("off|50|60|auto"));

        for (name, expected_opts, expected_val) in [
            ("exposure_mode", &["normal", "short", "long"][..], "normal"),
            (
                "metering_mode",
                &["centre-weighted", "matrix", "spot"][..],
                "matrix",
            ),
            ("constraint_mode", &["normal", "highlight"][..], "normal"),
            ("awb_mode", &["auto", "daylight", "cloudy"][..], "auto"),
            ("colour", &["colour", "mono"][..], "colour"),
            ("rotation", &["0", "90", "180", "270"][..], "0"),
        ] {
            let ctrl = by_name(name);
            assert_eq!(
                ctrl.value,
                ControlValueSummary::Text {
                    value: expected_val.to_owned()
                },
                "{name}"
            );
            assert_eq!(
                ctrl.range,
                Some(SpanSummary::Enum {
                    options: expected_opts.iter().map(|s| (*s).to_owned()).collect(),
                }),
                "{name}"
            );
        }

        assert_eq!(
            by_name("ev").range,
            Some(SpanSummary::FloatRange {
                min: -8.0,
                max: 8.0
            })
        );
        assert_eq!(
            by_name("brightness").range,
            Some(SpanSummary::FloatRange {
                min: -1.0,
                max: 1.0
            })
        );
        assert_eq!(
            by_name("contrast").range,
            Some(SpanSummary::FloatRange { min: 0.0, max: 4.0 })
        );
        assert_eq!(
            by_name("exposure").range,
            Some(SpanSummary::Range { min: 9, max: 33333 })
        );
        assert_eq!(by_name("ae").range, Some(SpanSummary::Flag));
        assert_eq!(
            by_name("ae").value,
            ControlValueSummary::Flag { value: true }
        );

        // Verify JSON wire shape round-trips cleanly.
        let json = serde_json::to_string(&reply).expect("serialize");
        let back: ControlsReply = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, reply);
    }
}
