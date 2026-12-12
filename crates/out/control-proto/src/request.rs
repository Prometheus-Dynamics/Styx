//! Writing requests: each function gives one request line, without its newline.
//!
//! An id, name or value that could add a word or a request of its own (white space, a control
//! character) is refused before anything is sent.

use std::fmt::{self, Write as _};

use styx_controls::ControlValue;

use crate::info::real_text;
use crate::{MAX_ID, MAX_LINE};

/// The camera list.
pub const LIST: &str = "list";
/// The service's versions.
pub const VERSION: &str = "version";

/// Why a request cannot be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsendable {
    /// A word of it is not one, or the whole is longer than the service takes.
    Malformed(String),
    /// The control socket does not carry it.
    Unsupported(&'static str),
}

impl fmt::Display for Unsendable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unsendable::Malformed(why) => f.write_str(why),
            Unsendable::Unsupported(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for Unsendable {}

/// The processed outputs asked of [`crate::request::isp`]; a `None` field keeps the
/// output in force.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IspAsk<'a> {
    /// Output 0's four-character code.
    pub format: Option<&'a str>,
    /// Output 0's size: `Some(None)` is the sensor's size (`size=raw`).
    pub size: Option<Option<(u32, u32)>>,
    /// Output 1: `Some(None)` turns it off; `Some(Some((fourcc, w, h)))` sets it.
    pub second: Option<Option<(&'a str, u32, u32)>>,
}

/// Runtime preview settings asked of [`crate::request::set_preview`]; `None` fields keep the
/// current setting. Passing all `None` queries the active settings without changing them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PreviewAsk {
    /// Preview frame-rate cap in milli-fps (`1..=120000`).
    pub fps_milli: Option<u32>,
    /// Maximum preview width in pixels (`16..=1920`).
    pub max_width: Option<u32>,
    /// JPEG quality (`1..=100`).
    pub quality: Option<u8>,
}

/// A word that goes into a request: no white space or control character, and no longer than the
/// service takes an id.
pub fn word<'a>(text: &'a str, what: &str) -> Result<&'a str, Unsendable> {
    if text.is_empty()
        || text.len() > MAX_ID
        || text.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Unsendable::Malformed(format!(
            "{what} {text:?} cannot be sent: one word of at most {MAX_ID} bytes"
        )));
    }
    Ok(text)
}

/// `line`, if the service takes it: one line, no longer than [`MAX_LINE`].
pub fn checked(line: &str) -> Result<&str, Unsendable> {
    if line.len() > MAX_LINE || line.contains(['\n', '\r']) {
        return Err(Unsendable::Malformed(format!(
            "a request is one line of at most {MAX_LINE} bytes"
        )));
    }
    Ok(line)
}

/// A verb on one camera.
fn of(verb: &str, id: &str) -> Result<String, Unsendable> {
    Ok(format!("{verb} {}", word(id, "camera id")?))
}

/// The camera's controls.
pub fn controls(id: &str) -> Result<String, Unsendable> {
    of("controls", id)
}

/// The camera's last frame.
pub fn frame(id: &str) -> Result<String, Unsendable> {
    of("frame", id)
}

/// The camera's modes.
pub fn modes(id: &str) -> Result<String, Unsendable> {
    of("modes", id)
}

/// Starts the camera by hand.
pub fn start(id: &str) -> Result<String, Unsendable> {
    of("start", id)
}

/// Stops the camera by hand.
pub fn stop(id: &str) -> Result<String, Unsendable> {
    of("stop", id)
}

/// Puts the camera's frames on the grid `reference_ns + k × period_ns` (the service's
/// `CLOCK_MONOTONIC`), or lets them run at their own phase (`None`). The camera's config must have
/// `phase_lock = true`.
pub fn phase(id: &str, grid: Option<(u64, u64)>) -> Result<String, Unsendable> {
    let id = word(id, "camera id")?;
    Ok(match grid {
        Some((reference_ns, period_ns)) => format!("phase {id} {reference_ns} {period_ns}"),
        None => format!("phase {id} off"),
    })
}

/// Sets the control `name` (a standard one's name, or one of the 3A loop's) from frame `frame`
/// on. `value` is as [`value_text`] writes it.
pub fn set(id: &str, name: &str, value: &str, frame: u64) -> Result<String, Unsendable> {
    Ok(format!(
        "set {} {} {} {frame}",
        word(id, "camera id")?,
        word(name, "control name")?,
        word(value, "value")?
    ))
}

/// Reads device control `device`.
pub fn getd(id: &str, device: u32) -> Result<String, Unsendable> {
    Ok(format!("{} {device:#x}", of("getd", id)?))
}

/// Sets device control `device` to `value`, in the device's units.
pub fn setd(id: &str, device: u32, value: i64) -> Result<String, Unsendable> {
    Ok(format!("{} {device:#x} {value}", of("setd", id)?))
}

/// Sets a float device control. `value` is finite.
pub fn setd_real(id: &str, device: u32, value: f32) -> Result<String, Unsendable> {
    if !value.is_finite() {
        return Err(Unsendable::Malformed(format!(
            "{value} is not a number to set"
        )));
    }
    Ok(format!(
        "{} {device:#x} {}",
        of("setd", id)?,
        real_text(value)
    ))
}

/// Switches the camera's mode. `fps_milli` 0 runs the mode at its fastest, and a format left out
/// keeps the one in force.
pub fn mode(
    id: &str,
    width: u32,
    height: u32,
    fps_milli: u32,
    format: Option<&str>,
) -> Result<String, Unsendable> {
    let mut line = format!("{} {width}x{height}", of("mode", id)?);
    if fps_milli != 0 {
        let _ = write!(line, "@{}.{:03}", fps_milli / 1000, fps_milli % 1000);
    }
    if let Some(format) = format {
        let _ = write!(line, " {}", word(format, "format")?);
    }
    Ok(line)
}

/// Changes the processed outputs. At least one field of `ask` is set.
pub fn isp(id: &str, ask: &IspAsk<'_>) -> Result<String, Unsendable> {
    let mut line = of("isp", id)?;
    if *ask == IspAsk::default() {
        return Err(Unsendable::Malformed(
            "isp needs at least one of format, size and second".to_string(),
        ));
    }
    if let Some(format) = ask.format {
        let _ = write!(line, " format={}", word(format, "format")?);
    }
    match ask.size {
        Some(Some((w, h))) => {
            let _ = write!(line, " size={w}x{h}");
        }
        Some(None) => line.push_str(" size=raw"),
        None => {}
    }
    match ask.second {
        Some(Some((format, w, h))) => {
            let _ = write!(line, " second={}:{w}x{h}", word(format, "format")?);
        }
        Some(None) => line.push_str(" second=off"),
        None => {}
    }
    Ok(line)
}

/// Tunes the preview, or with an empty `ask` reads its settings.
pub fn set_preview(id: &str, ask: &PreviewAsk) -> Result<String, Unsendable> {
    let mut line = of("set_preview", id)?;
    if let Some(fps) = ask.fps_milli {
        let _ = write!(line, " fps_milli={fps}");
    }
    if let Some(width) = ask.max_width {
        let _ = write!(line, " max_width={width}");
    }
    if let Some(quality) = ask.quality {
        let _ = write!(line, " quality={quality}");
    }
    Ok(line)
}

/// The text of a control value, as `set` takes it. A crop is not set by text.
pub fn value_text(value: ControlValue) -> Result<String, Unsendable> {
    match value {
        ControlValue::Auto => Ok("auto".to_string()),
        ControlValue::Manual(v) => Ok(v.to_string()),
        ControlValue::Flag(true) => Ok("on".to_string()),
        ControlValue::Flag(false) => Ok("off".to_string()),
        ControlValue::Crop(_) => Err(Unsendable::Unsupported(
            "a crop is not set through the control socket",
        )),
    }
}

/// The value [`value_text`] wrote.
pub fn parse_value(text: &str) -> Option<ControlValue> {
    match text {
        "auto" => Some(ControlValue::Auto),
        "on" => Some(ControlValue::Flag(true)),
        "off" => Some(ControlValue::Flag(false)),
        number => number.parse::<u32>().ok().map(ControlValue::Manual),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_request_is_the_line_the_service_takes() {
        assert_eq!(controls("cam0").as_deref(), Ok("controls cam0"));
        assert_eq!(
            set("cam0", "exposure", "5000", 7).as_deref(),
            Ok("set cam0 exposure 5000 7")
        );
        assert_eq!(
            setd("c", 0x98_0918, -2).as_deref(),
            Ok("setd c 0x980918 -2")
        );
        assert_eq!(setd_real("c", 5, 1.0).as_deref(), Ok("setd c 0x5 1.0"));
        assert_eq!(
            mode("c", 640, 480, 59_940, Some("YUYV")).as_deref(),
            Ok("mode c 640x480@59.940 YUYV")
        );
        assert_eq!(
            mode("c", 640, 480, 0, None).as_deref(),
            Ok("mode c 640x480")
        );
        let ask = IspAsk {
            format: Some("NV12"),
            size: Some(None),
            second: Some(Some(("NV12", 640, 0))),
        };
        assert_eq!(
            isp("c", &ask).as_deref(),
            Ok("isp c format=NV12 size=raw second=NV12:640x0")
        );
        let ask = PreviewAsk {
            quality: Some(70),
            ..PreviewAsk::default()
        };
        assert_eq!(
            set_preview("c", &ask).as_deref(),
            Ok("set_preview c quality=70")
        );
    }

    #[test]
    fn a_word_that_would_add_a_request_of_its_own_is_refused() {
        for id in ["", "a b", "a\nstop b", &"x".repeat(MAX_ID + 1)] {
            assert!(
                matches!(start(id), Err(Unsendable::Malformed(_))),
                "{id:?} was taken"
            );
        }
        assert!(set("c", "exposure", "1 2", 0).is_err());
        assert!(mode("c", 1, 1, 0, Some("a b")).is_err());
        assert!(isp("c", &IspAsk::default()).is_err());
        assert!(setd_real("c", 1, f32::NAN).is_err());
        assert!(checked("list\nstop c").is_err());
        assert_eq!(checked(LIST), Ok("list"));
    }
}
