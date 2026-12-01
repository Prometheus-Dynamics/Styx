//! Sensor modes at run time: `modes <id>` lists them, `mode <id> <W>x<H>[@fps] [format]` switches.
//!
//! - **The list** is the sensor's own, read through the Lemnos sensor contract each time a native
//!   camera opens: each mode's size, bit depth, frame format and the fastest rate its shortest
//!   frame gives (frame length over line time, never a nominal rate).
//! - **A switch** names a listed size exactly, and optionally a rate and a format. A size no mode
//!   has, a format no mode of that size has, or a rate above the mode's fastest is refused, and
//!   nothing changes. On a camera that streams, the switch ends the camera's frame sockets with
//!   [`styx_socket::StreamEnd::Reconfigured`] and opens it again in the new mode; readers connect
//!   again on the same socket paths. The answer comes with the new mode's first published frame.
//! - **A switch that does not start** (the start refused, or no first frame within [`START_BOUND`]
//!   plus the mode's frame period) goes back to the mode before, and says so. The camera streams
//!   on in the old mode.
//! - **One at a time.** A switch asked while one is in progress is refused (`is switching`).
//! - **Kept until restart.** The mode asked holds through failures and returns; the config file is
//!   never written, so a service restart runs the config's mode again.
//! - **3A** keeps the controls asked (manual values, the loop's settings) and starts its loop again
//!   from what it had settled on, converted to the new mode's limits (see `aaa`).

use std::fmt;
use std::sync::mpsc::Sender;
use std::time::Duration;

use lemnos_contract_camera_sensor::{Mode, frame_length_for_fps_milli};
use styx_format::FourCc;

/// How long a switch waits for the new mode's first published frame, before the mode's frame
/// period is added.
pub(crate) const START_BOUND: Duration = Duration::from_secs(2);

/// A mode asked for at run time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeAsk {
    pub width: u32,
    pub height: u32,
    /// The rate asked, in milli-fps; `None` runs the mode at its fastest.
    pub fps_milli: Option<u32>,
    pub format: Option<FourCc>,
}

impl ModeAsk {
    /// Parses `<W>x<H>[@fps]` and an optional format.
    pub(crate) fn parse(size: &str, format: Option<&str>) -> Result<Self, String> {
        let (dims, fps) = match size.split_once('@') {
            Some((dims, fps)) => (dims, Some(fps)),
            None => (size, None),
        };
        let (w, h) = dims
            .split_once('x')
            .ok_or_else(|| "a mode is <W>x<H>[@fps] [format]".to_string())?;
        let number = |t: &str| t.parse::<u32>().ok().filter(|v| *v > 0);
        let (Some(width), Some(height)) = (number(w), number(h)) else {
            return Err("a mode's width and height are positive whole numbers".to_string());
        };
        let fps_milli = fps.map(parse_fps).transpose()?;
        let format = format
            .map(|t| {
                t.parse::<FourCc>()
                    .map_err(|_| format!("format {t:?} is not a four-character code"))
            })
            .transpose()?;
        Ok(Self {
            width,
            height,
            fps_milli,
            format,
        })
    }
}

/// A rate as text (`60`, `59.94`) in milli-fps.
fn parse_fps(text: &str) -> Result<u32, String> {
    let bad = || format!("rate {text:?} is not a positive number of frames a second");
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    if frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let whole: u32 = whole.parse().map_err(|_| bad())?;
    let frac: u32 = if frac.is_empty() {
        0
    } else {
        format!("{frac:0<3}").parse().map_err(|_| bad())?
    };
    whole
        .checked_mul(1000)
        .and_then(|w| w.checked_add(frac))
        .filter(|v| *v > 0)
        .ok_or_else(bad)
}

/// `a.bbb` from milli-fps.
pub(crate) fn fps_text(milli: u32) -> String {
    format!("{}.{:03}", milli / 1000, milli % 1000)
}

impl fmt::Display for ModeAsk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.width, self.height)?;
        if let Some(fps) = self.fps_milli {
            write!(f, "@{}", fps_text(fps))?;
        }
        if let Some(format) = self.format {
            write!(f, " {format}")?;
        }
        Ok(())
    }
}

/// One of the sensor's modes, as `modes` lists it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeLine {
    pub index: u16,
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    /// `None` when the mode's colour order and depth have no frame format here.
    pub format: Option<FourCc>,
    /// The rate of the mode's shortest frame, in milli-fps.
    pub max_fps_milli: u32,
    /// The mode's line time, frame offset and shortest frame (in lines): a rate asked is reached
    /// when the whole-line frame nearest to it is no shorter.
    pub line_time_ps: u32,
    pub frame_offset_ps: u64,
    pub frame_length_min: u32,
}

impl ModeLine {
    pub(crate) fn of(index: u16, mode: &Mode) -> Self {
        Self {
            index,
            width: mode.link.width,
            height: mode.link.height,
            bit_depth: mode.link.bit_depth,
            format: styx_native_run::fourcc_for(mode).ok(),
            max_fps_milli: styx_native_run::fastest_fps_milli(mode),
            line_time_ps: mode.line_time_ps,
            frame_offset_ps: mode.frame_offset_ps,
            frame_length_min: mode.frame_length_min,
        }
    }

    /// Whether the mode runs at `fps_milli`: the whole-line frame nearest to that rate is no
    /// shorter than the mode's shortest. A frame is whole lines, so a mode whose shortest frame
    /// gives 59.984 runs `60` (its nearest frame is that one); `61` it does not.
    pub(crate) fn reaches(&self, fps_milli: u32) -> bool {
        frame_length_for_fps_milli(
            self.line_time_ps,
            self.frame_offset_ps,
            1,
            u32::MAX,
            fps_milli,
        )
        .is_some_and(|(lines, _)| lines >= self.frame_length_min)
    }

    /// The line `modes` answers with.
    pub(crate) fn line(&self, current: bool) -> String {
        let format = self
            .format
            .map_or_else(|| "none".to_string(), |f| f.to_string());
        format!(
            "mode {} {}x{} max_fps={} bits={} format={}{}",
            self.index,
            self.width,
            self.height,
            fps_text(self.max_fps_milli),
            self.bit_depth,
            format,
            if current { " current" } else { "" }
        )
    }
}

/// Whether `ask` names one of `modes`: the size exactly, the format if asked, and a rate one of
/// the modes that match reaches ([`ModeLine::reaches`]). The refusal lists the modes.
pub(crate) fn check(modes: &[ModeLine], ask: &ModeAsk) -> Result<(), String> {
    let matching: Vec<&ModeLine> = modes
        .iter()
        .filter(|m| m.width == ask.width && m.height == ask.height)
        .filter(|m| ask.format.is_none() || m.format == ask.format)
        .collect();
    let list = || {
        modes
            .iter()
            .map(|m| {
                let format = m
                    .format
                    .map_or_else(|| "none".to_string(), |f| f.to_string());
                format!(
                    "{}x{}@{} {format}",
                    m.width,
                    m.height,
                    fps_text(m.max_fps_milli)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    if matching.is_empty() {
        return Err(format!("no mode {ask}; modes: {}", list()));
    }
    let fastest = matching.iter().map(|m| m.max_fps_milli).max().unwrap_or(0);
    if let Some(fps) = ask.fps_milli
        && !matching.iter().any(|m| m.reaches(fps))
    {
        return Err(format!(
            "no mode {ask}: the fastest {}x{} runs at {}; modes: {}",
            ask.width,
            ask.height,
            fps_text(fastest),
            list()
        ));
    }
    Ok(())
}

/// The rate a switch's new mode runs at, for its start bound: the rate asked, or the fastest of
/// the listed modes of its size (0 when neither is known).
pub(crate) fn period(modes: &[ModeLine], ask: &ModeAsk) -> Duration {
    let fps = ask.fps_milli.unwrap_or_else(|| {
        modes
            .iter()
            .filter(|m| m.width == ask.width && m.height == ask.height)
            .filter(|m| ask.format.is_none() || m.format == ask.format)
            .map(|m| m.max_fps_milli)
            .max()
            .unwrap_or(0)
    });
    if fps == 0 {
        Duration::ZERO
    } else {
        Duration::from_nanos(1_000_000_000_000 / u64::from(fps))
    }
}

/// The answer to a switch: the text after `ok `, or the refusal.
pub(crate) type SwitchReply = Sender<Result<String, String>>;

/// A switch in progress: what it asks, the run-time mode before it (`None`: the config's), and
/// who is waiting for the answer (none for a switch stored while the camera was not streaming).
#[derive(Debug)]
pub struct Switch {
    pub(crate) ask: ModeAsk,
    pub(crate) previous: Option<ModeAsk>,
    pub(crate) reply: Option<SwitchReply>,
    /// The 3A loop has what it settled on before, to start the new mode from (set by the worker
    /// as the attempt starts).
    pub(crate) seeded: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_contract_camera_sensor::fps_milli_of;

    /// A mode at a 9.1 us line whose shortest frame is the whole-line frame nearest `fps`.
    fn line(index: u16, w: u32, h: u32, fps: u32, format: &str) -> ModeLine {
        let (min, _) = frame_length_for_fps_milli(9_100_000, 0, 1, u32::MAX, fps).unwrap();
        ModeLine {
            index,
            width: w,
            height: h,
            bit_depth: 10,
            format: Some(format.parse().unwrap()),
            max_fps_milli: fps_milli_of(9_100_000, 0, min).unwrap(),
            line_time_ps: 9_100_000,
            frame_offset_ps: 0,
            frame_length_min: min,
        }
    }

    #[test]
    fn an_ask_parses_with_and_without_a_rate_and_format() {
        let ask = ModeAsk::parse("1280x800@59.94", Some("pRAA")).unwrap();
        assert_eq!(
            (ask.width, ask.height, ask.fps_milli),
            (1280, 800, Some(59_940))
        );
        assert_eq!(ask.to_string(), "1280x800@59.940 pRAA");
        let ask = ModeAsk::parse("640x400", None).unwrap();
        assert_eq!(ask.fps_milli, None);
        assert_eq!(ask.to_string(), "640x400");
        assert_eq!(
            ModeAsk::parse("640x400@120", None).unwrap().fps_milli,
            Some(120_000)
        );
        for bad in [
            "640",
            "0x400",
            "640x400@",
            "640x400@0",
            "640x400@1.2345",
            "axb",
        ] {
            assert!(ModeAsk::parse(bad, None).is_err(), "{bad}");
        }
        assert!(ModeAsk::parse("640x400", Some("toolong")).is_err());
    }

    #[test]
    fn a_switch_names_a_listed_size_format_and_a_rate_it_reaches() {
        let modes = [
            line(0, 1280, 800, 114_800, "pRAA"),
            line(1, 1280, 800, 144_900, "RGGB"),
            line(2, 640, 400, 60_000, "pRAA"),
        ];
        // The whole-line frame nearest 60 fps gives 59.984: `60` is that frame, `61` is not.
        assert_eq!(modes[2].max_fps_milli, 59_984);
        let ok = |t: &str, f: Option<&str>| check(&modes, &ModeAsk::parse(t, f).unwrap());
        assert!(ok("1280x800", None).is_ok());
        assert!(ok("1280x800@144.9", None).is_ok());
        assert!(ok("1280x800@120", Some("pRAA")).is_err());
        assert!(ok("640x400@60", Some("pRAA")).is_ok());
        assert!(ok("640x400@59.984", None).is_ok());
        let why = ok("320x200", None).unwrap_err();
        assert!(
            why.starts_with("no mode 320x200; modes: 1280x800@"),
            "{why}"
        );
        let why = ok("640x400@61", None).unwrap_err();
        assert!(why.contains("the fastest 640x400 runs at 59.984"), "{why}");
        assert!(ok("640x400", Some("RGGB")).is_err());
    }
}
