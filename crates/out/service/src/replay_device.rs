//! The camera a recording stands in for (`[camera.<id>.replay_device]`): the modes and controls a
//! `replay` camera declares, so a client can be tested against a camera with no hardware.
//!
//! The declaration answers `modes` and `controls` as a device's own report would. A set is checked
//! against it, kept, and carried in the metadata of the frames after it; it changes no picture,
//! except that the frame rate paces the frames. What was set lasts until the service ends, through
//! a stop, a failure and a mode switch, as a device keeps its controls.

#[cfg(feature = "replay")]
use std::sync::{Arc, Mutex};

use std::path::PathBuf;

use serde::Deserialize;
use styx_controls::{Control, ControlValue, DeviceKind, Range};
#[cfg(feature = "replay")]
use styx_controls::{FrameMetadata, Update};
#[cfg(feature = "replay")]
use styx_select::CaptureError;
use styx_select::{Access, ControlsInfo, DeviceInfo, MenuEntry, Span, StandardInfo};

/// `[camera.<id>.replay_device]`: what the camera of a `replay` says it is.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayDevice {
    /// The modes besides the `replay` recording's own, which is mode 0.
    #[serde(default, rename = "mode")]
    pub modes: Vec<ReplayMode>,
    /// The standard controls, by name (`exposure`, `gain`, `white_balance`, ...).
    #[serde(default, rename = "control")]
    pub controls: Vec<ReplayControl>,
    /// The device's own controls, by id.
    #[serde(default, rename = "device_control")]
    pub device_controls: Vec<ReplayDeviceControl>,
}

/// One more mode: another recording (or folder of images), of another size or format.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayMode {
    /// The recording, as the camera's `replay`.
    pub replay: PathBuf,
    /// The mode's frame rate, in thousandths of a frame per second: the rate it runs at, and the
    /// fastest a switch to it may ask. Absent: the recording's own rate (a folder: 30 a second).
    #[serde(default)]
    pub fps_milli: Option<u32>,
}

/// A standard control of the camera, in styx-controls units.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayControl {
    /// The control's name, as `controls` shows it.
    pub control: String,
    /// The range. Needed, except for a flip.
    #[serde(default)]
    pub min: Option<u32>,
    #[serde(default)]
    pub max: Option<u32>,
    #[serde(default)]
    pub step: Option<u32>,
    /// The value it starts at: a number, `true` or `false` for a flip, or `"auto"`. Absent:
    /// automatic where `auto` is set, else the minimum (a flip: off).
    #[serde(default)]
    pub default: Option<Setting>,
    /// Whether it has an automatic mode.
    #[serde(default)]
    pub auto: bool,
    /// As `controls` names it: `read_write` (the default), `read_only`, `inactive`, `grabbed` or
    /// `disabled`.
    #[serde(default)]
    pub access: Option<String>,
}

/// A value in the config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    Flag(bool),
    Number(u32),
    Word(String),
}

impl<'de> Deserialize<'de> for Setting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SettingVisitor;
        impl<'de> serde::de::Visitor<'de> for SettingVisitor {
            type Value = Setting;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a boolean, u32 integer, or string")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Setting, E> {
                Ok(Setting::Flag(v))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Setting, E> {
                u32::try_from(v)
                    .map(Setting::Number)
                    .map_err(|_| E::custom("setting out of u32 range"))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Setting, E> {
                u32::try_from(v)
                    .map(Setting::Number)
                    .map_err(|_| E::custom("setting out of u32 range"))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Setting, E> {
                Ok(Setting::Word(v.to_owned()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Setting, E> {
                Ok(Setting::Word(v))
            }
        }
        deserializer.deserialize_any(SettingVisitor)
    }
}

/// A control of the device's own, in its own units.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayDeviceControl {
    /// Its id, as `getd` and `setd` take it (a V4L2 camera's are `0x0098...`).
    pub id: u32,
    pub name: String,
    /// `integer`, `integer64`, `boolean`, `menu`, `bitmask` or `button`.
    pub kind: String,
    /// The range of a number. A menu's is its entries'.
    #[serde(default)]
    pub min: Option<i64>,
    #[serde(default)]
    pub max: Option<i64>,
    #[serde(default)]
    pub step: Option<u64>,
    /// The value it starts at. Absent: the minimum.
    #[serde(default)]
    pub default: Option<i64>,
    /// The standard control it is, by name: setting either moves both, the two ranges end to end.
    #[serde(default)]
    pub standard: Option<String>,
    #[serde(default)]
    pub access: Option<String>,
    /// A menu's entries.
    #[serde(default)]
    pub entries: Vec<ReplayEntry>,
}

/// An entry of a menu.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayEntry {
    pub value: i64,
    pub label: String,
}

fn control_named(name: &str) -> Result<Control, String> {
    Control::ALL
        .into_iter()
        .find(|c| c.name() == name)
        .ok_or_else(|| {
            let names: Vec<&str> = Control::ALL.iter().map(|c| c.name()).collect();
            format!("no control {name:?}; controls: {}", names.join(", "))
        })
}

fn access_named(name: Option<&str>) -> Result<Access, String> {
    name.map_or(Ok(Access::ReadWrite), |name| {
        Access::from_name(name).ok_or_else(|| format!("no access {name:?}"))
    })
}

impl ReplayDevice {
    /// The camera's controls at the start, or why the declaration cannot be used.
    pub fn controls_info(&self) -> Result<ControlsInfo, String> {
        let mut info = ControlsInfo::default();
        for declared in &self.controls {
            let standard = declared.info()?;
            if info.standard(standard.control).is_some() {
                return Err(format!("control {} is declared twice", declared.control));
            }
            info.standard.push(standard);
        }
        for declared in &self.device_controls {
            let device = declared.info(&info)?;
            if info.device(device.id).is_some() {
                return Err(format!("device control {:#x} is declared twice", device.id));
            }
            info.device.push(device);
        }
        Ok(info)
    }
}

impl ReplayControl {
    fn info(&self) -> Result<StandardInfo, String> {
        let control = control_named(&self.control)?;
        let name = &self.control;
        let spec = control.spec();
        let range = match (spec.range, self.min, self.max) {
            (Range::Rect, ..) => {
                return Err(format!("control {name}: a recording has no crop"));
            }
            (Range::Flag, None, None) if self.step.is_none() => Span::Flag,
            (Range::Flag, ..) => {
                return Err(format!("control {name} is on or off: it has no range"));
            }
            (
                Range::Manual {
                    min: lowest,
                    max: highest,
                },
                Some(min),
                Some(max),
            ) => {
                if min > max || min < lowest || max > highest {
                    return Err(format!(
                        "control {name}: {min}..{max} is not a range within {lowest}..{highest}"
                    ));
                }
                Span::Manual { min, max }
            }
            (Range::Manual { .. }, ..) => {
                return Err(format!("control {name} needs min and max"));
            }
        };
        if self.auto && !spec.auto {
            return Err(format!("control {name} has no automatic mode"));
        }
        let default = match (&self.default, range) {
            (Some(Setting::Flag(on)), _) => ControlValue::Flag(*on),
            (Some(Setting::Number(value)), _) => ControlValue::Manual(*value),
            (Some(Setting::Word(word)), _) if word == "auto" => ControlValue::Auto,
            (Some(Setting::Word(word)), _) => {
                return Err(format!("control {name}: no value {word:?}"));
            }
            (None, _) if self.auto => ControlValue::Auto,
            (None, Span::Manual { min, .. }) => ControlValue::Manual(min),
            (None, Span::Flag | Span::Rect) => ControlValue::Flag(false),
        };
        let mut info = StandardInfo {
            control,
            range: Some(range),
            step: self.step.filter(|step| *step > 0),
            default: Some(default),
            effective: match range {
                Span::Manual { min, max } => Some((min, max)),
                Span::Flag | Span::Rect => None,
            },
            auto: Some(self.auto),
            access: Access::ReadWrite,
        };
        info.check(default)
            .map_err(|why| format!("control {name}: its default: {why}"))?;
        info.access =
            access_named(self.access.as_deref()).map_err(|why| format!("control {name}: {why}"))?;
        Ok(info)
    }
}

impl ReplayDeviceControl {
    /// The control, `declared` being the camera's standard ones.
    fn info(&self, declared: &ControlsInfo) -> Result<DeviceInfo, String> {
        let at = |why: &str| format!("device control {:#x} ({}): {why}", self.id, self.name);
        let kind = match styx_control_proto::kind_named(&self.kind) {
            Some(kind)
                if !matches!(
                    kind,
                    DeviceKind::Other | DeviceKind::Float | DeviceKind::Rect
                ) =>
            {
                kind
            }
            _ => return Err(at(&format!("no kind {:?}", self.kind))),
        };
        if self.name.trim().is_empty() {
            return Err(at("it needs a name"));
        }
        if (kind == DeviceKind::Menu) == self.entries.is_empty() {
            return Err(at("a menu has entries, and only a menu"));
        }
        let bounds = match kind {
            DeviceKind::Button => None,
            DeviceKind::Boolean => Some((0, 1)),
            DeviceKind::Menu => self
                .entries
                .iter()
                .map(|e| e.value)
                .min()
                .zip(self.entries.iter().map(|e| e.value).max()),
            _ => match (self.min, self.max) {
                (Some(min), Some(max)) if min <= max => Some((min, max)),
                _ => return Err(at("it needs min and max, the smaller first")),
            },
        };
        let standard = self
            .standard
            .as_deref()
            .map(control_named)
            .transpose()
            .map_err(|why| at(&why))?;
        if let Some(control) = standard {
            let flag = match declared.standard(control).map(|s| s.range) {
                None => return Err(at(&format!("control {} is not declared", control.name()))),
                Some(range) => range == Some(Span::Flag),
            };
            if flag != (kind == DeviceKind::Boolean)
                || matches!(kind, DeviceKind::Button | DeviceKind::Bitmask)
            {
                return Err(at(&format!(
                    "a {} control is not {}",
                    self.kind,
                    control.name()
                )));
            }
        }
        let default = bounds.map(|(min, _)| self.default.unwrap_or(min));
        let mut info = DeviceInfo {
            id: self.id,
            name: self.name.clone(),
            kind,
            min: bounds.map(|b| b.0),
            max: bounds.map(|b| b.1),
            step: bounds.map(|_| self.step.unwrap_or(1).max(1)),
            default,
            effective: bounds,
            value: default,
            standard,
            access: Access::ReadWrite,
            menu: self
                .entries
                .iter()
                .map(|e| MenuEntry {
                    value: e.value,
                    label: Some(e.label.clone()),
                })
                .collect(),
            real: None,
            rect: None,
        };
        if let Some(default) = default {
            info.check(default)
                .map_err(|why| at(&format!("its default: {why}")))?;
        }
        info.access = access_named(self.access.as_deref()).map_err(|why| at(&why))?;
        Ok(info)
    }
}

/// The declared camera as it stands: what has been set. The slot holds it, so it outlasts each
/// opening of the recording.
#[cfg(feature = "replay")]
pub(crate) type Shared = Arc<Mutex<Device>>;

#[cfg(feature = "replay")]
#[derive(Debug)]
pub(crate) struct Device {
    info: ControlsInfo,
    /// The value in force of each declared standard control.
    values: Vec<(Control, ControlValue)>,
    /// Moves whenever a device control's value does.
    generation: u64,
}

/// `value` of `from`'s range at the same place in `to`'s, to the nearest whole number.
#[cfg(feature = "replay")]
fn rescale(value: i64, from: (i64, i64), to: (i64, i64)) -> i64 {
    let (from_span, to_span) = (
        i128::from(from.1) - i128::from(from.0),
        i128::from(to.1) - i128::from(to.0),
    );
    if from_span <= 0 {
        return to.0;
    }
    let along = (i128::from(value) - i128::from(from.0)).clamp(0, from_span);
    let at = i128::from(to.0) + (along * to_span + from_span / 2) / from_span;
    i64::try_from(at).unwrap_or(to.1)
}

#[cfg(feature = "replay")]
impl Device {
    /// The camera `declared` at its defaults.
    pub(crate) fn new(declared: &ReplayDevice) -> Result<Self, String> {
        let info = declared.controls_info()?;
        let mut device = Self {
            values: info
                .standard
                .iter()
                .map(|s| (s.control, s.default.unwrap_or_default()))
                .collect(),
            info,
            generation: 0,
        };
        // The device's own controls start where the standard ones they are do.
        for (control, value) in device.values.clone() {
            device.mirror(control, value);
        }
        Ok(device)
    }

    /// The device at its defaults again.
    pub(crate) fn start_again(&mut self, declared: &ReplayDevice) {
        if let Ok(device) = Self::new(declared) {
            let generation = self.generation + 1;
            *self = Self {
                generation,
                ..device
            };
        }
    }

    pub(crate) fn info(&self) -> &ControlsInfo {
        &self.info
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    fn put(&mut self, control: Control, value: ControlValue) -> bool {
        match self.values.iter_mut().find(|(c, _)| *c == control) {
            Some((_, held)) => {
                *held = value;
                true
            }
            None => false,
        }
    }

    /// The range of standard control `control`, for a device control that is it.
    fn range_of(&self, control: Control) -> Option<(i64, i64)> {
        match self.info.standard(control)?.range? {
            Span::Manual { min, max } => Some((i64::from(min), i64::from(max))),
            Span::Flag | Span::Rect => None,
        }
    }

    /// Moves the device controls that are `control` to its new value. An automatic one leaves
    /// them where they were.
    fn mirror(&mut self, control: Control, value: ControlValue) {
        let range = self.range_of(control);
        for device in &mut self.info.device {
            if device.standard != Some(control) {
                continue;
            }
            let own = device.min.zip(device.max);
            let moved = match (value, range, own) {
                (ControlValue::Flag(on), ..) => i64::from(on),
                (ControlValue::Manual(v), _, _) if device.kind == DeviceKind::Menu => i64::from(v),
                (ControlValue::Manual(v), Some(range), Some(own)) => {
                    rescale(i64::from(v), range, own)
                }
                _ => continue,
            };
            if device.value != Some(moved) {
                device.value = Some(moved);
                self.generation += 1;
            }
        }
    }

    /// Takes `updates`, and gives the frame rate set by them, if one was.
    pub(crate) fn set(&mut self, updates: &[Update]) -> Result<Option<u32>, CaptureError> {
        let mut rate = None;
        for update in updates {
            if !self.put(update.control, update.value) {
                return Err(CaptureError::Failed(format!(
                    "the camera has no control {}",
                    update.control.name()
                )));
            }
            self.mirror(update.control, update.value);
            if let (Control::FrameRate, ControlValue::Manual(milli)) =
                (update.control, update.value)
            {
                rate = Some(milli);
            }
        }
        Ok(rate)
    }

    /// Sets device control `id`, and the standard control it is; gives the frame rate set, if it
    /// was that one.
    pub(crate) fn set_device(&mut self, id: u32, value: i64) -> Result<Option<u32>, CaptureError> {
        let Some(device) = self.info.device.iter_mut().find(|d| d.id == id) else {
            return Err(CaptureError::Failed(format!("no device control {id:#x}")));
        };
        if device.kind == DeviceKind::Button {
            return Ok(None);
        }
        device.value = Some(value);
        let (kind, standard, own) = (device.kind, device.standard, device.min.zip(device.max));
        self.generation += 1;
        let Some(control) = standard else {
            return Ok(None);
        };
        let value = match (kind, self.range_of(control), own) {
            (DeviceKind::Boolean, ..) => ControlValue::Flag(value != 0),
            (DeviceKind::Menu, Some((min, max)), _) => {
                ControlValue::Manual(value.clamp(min, max) as u32)
            }
            (_, Some(range), Some(own)) => ControlValue::Manual(rescale(value, own, range) as u32),
            _ => return Ok(None),
        };
        self.put(control, value);
        Ok(match (control, value) {
            (Control::FrameRate, ControlValue::Manual(milli)) => Some(milli),
            _ => None,
        })
    }

    /// The rate the camera now runs at, which its frame rate control shows.
    pub(crate) fn runs_at(&mut self, milli: u32) {
        if self.put(Control::FrameRate, ControlValue::Manual(milli)) {
            self.mirror(Control::FrameRate, ControlValue::Manual(milli));
        }
    }

    /// The controls in force, on a frame's metadata. A control left automatic keeps what the
    /// recording says was used.
    pub(crate) fn stamp(&self, meta: &mut FrameMetadata) {
        for &(control, value) in &self.values {
            meta.controls[control.index()] = value;
            let ControlValue::Manual(v) = value else {
                continue;
            };
            match control {
                Control::Exposure => meta.exposure_us = v,
                Control::Gain => meta.analogue_gain_milli = v,
                Control::WhiteBalance => meta.colour_temperature_k = Some(v),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exposure() -> ReplayControl {
        ReplayControl {
            control: "exposure".to_string(),
            min: Some(100),
            max: Some(30_000),
            step: Some(100),
            default: None,
            auto: true,
            access: None,
        }
    }

    fn refused(device: &ReplayDevice) -> String {
        device.controls_info().expect_err("refused")
    }

    #[test]
    fn a_declaration_that_no_camera_could_have_is_refused_by_name() {
        let with = |control| ReplayDevice {
            controls: vec![control],
            ..ReplayDevice::default()
        };
        assert!(with(exposure()).controls_info().is_ok());
        assert!(
            refused(&with(ReplayControl {
                control: "shutter".to_string(),
                ..exposure()
            }))
            .contains("no control \"shutter\"")
        );
        assert!(
            refused(&with(ReplayControl {
                max: None,
                ..exposure()
            }))
            .contains("needs min and max")
        );
        assert!(
            refused(&with(ReplayControl {
                default: Some(Setting::Number(150)),
                ..exposure()
            }))
            .contains("its default: NotStep")
        );
        assert!(
            refused(&with(ReplayControl {
                control: "brightness".to_string(),
                max: Some(1_000),
                ..exposure()
            }))
            .contains("no automatic mode")
        );
        let menu = ReplayDeviceControl {
            id: 1,
            name: "Pattern".to_string(),
            kind: "menu".to_string(),
            min: None,
            max: None,
            step: None,
            default: None,
            standard: None,
            access: None,
            entries: Vec::new(),
        };
        let device = |control| ReplayDevice {
            device_controls: vec![control],
            ..ReplayDevice::default()
        };
        assert!(refused(&device(menu.clone())).contains("a menu has entries"));
        assert!(
            refused(&device(ReplayDeviceControl {
                kind: "integer".to_string(),
                min: Some(0),
                max: Some(9),
                standard: Some("gain".to_string()),
                ..menu
            }))
            .contains("control gain is not declared")
        );
    }

    #[cfg(feature = "replay")]
    #[test]
    fn a_device_control_and_the_standard_one_it_is_move_together() {
        let mut device = Device::new(&ReplayDevice {
            controls: vec![ReplayControl {
                control: "brightness".to_string(),
                min: Some(0),
                max: Some(1_000),
                step: None,
                default: Some(Setting::Number(500)),
                auto: false,
                access: None,
            }],
            device_controls: vec![ReplayDeviceControl {
                id: 0x0098_0900,
                name: "Brightness".to_string(),
                kind: "integer".to_string(),
                min: Some(-64),
                max: Some(64),
                step: None,
                default: None,
                standard: Some("brightness".to_string()),
                access: None,
                entries: Vec::new(),
            }],
            ..ReplayDevice::default()
        })
        .expect("declared");
        let own = |device: &Device| device.info().device(0x0098_0900).and_then(|d| d.value);
        assert_eq!(own(&device), Some(0), "starts where the standard one does");
        let before = device.generation();
        device
            .set(&[Update {
                control: Control::Brightness,
                value: ControlValue::Manual(1_000),
                frame: 0,
            }])
            .expect("set");
        assert_eq!(own(&device), Some(64));
        assert!(device.generation() > before);
        device.set_device(0x0098_0900, -64).expect("set");
        let mut meta = FrameMetadata::default();
        device.stamp(&mut meta);
        assert_eq!(meta.control(Control::Brightness), ControlValue::Manual(0));
    }
}
