//! Sensor modes at run time: `modes <id>` lists them, `mode <id> <W>x<H>[@fps] [format]` switches.
//!
//! - **The list** is the sensor's own, read through the Lemnos sensor contract each time a native
//!   camera opens: each mode's size, bit depth, frame format and the rates its shortest and
//!   longest frames give (frame length over line time, never a nominal rate). A V4L2 size has the
//!   rates its driver lists.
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

use lemnos_contract_camera_sensor::{Mode, fps_milli_of, frame_length_for_fps_milli};
use styx_control_proto::Rates;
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
    /// The rate of its longest, in milli-fps; `None` when the sensor gives no longest.
    pub min_fps_milli: Option<u32>,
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
            min_fps_milli: (mode.frame_length_max > 0)
                .then(|| {
                    let longest = mode.frame_length_max.max(mode.frame_length_min);
                    fps_milli_of(mode.line_time_ps, mode.frame_offset_ps, longest)
                })
                .flatten(),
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
        let rates = match self.min_fps_milli {
            Some(min) => Rates::Range {
                min,
                max: self.max_fps_milli,
            },
            None => Rates::Unknown,
        };
        format!(
            "mode {} {}x{} max_fps={} bits={} format={} rates={rates}{}",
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

/// One of a V4L2 node's frame sizes, or a range of them, as `modes` lists it: a `mode` line for a
/// size the driver lists (`VIDIOC_ENUM_FRAMESIZES` discrete), a `range` line for a stepwise or
/// continuous range (not expanded into each step; continuous is a step of 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeLine {
    pub index: u16,
    pub format: FourCc,
    /// The size, or a range's smallest.
    pub min: (u32, u32),
    /// A range's largest (`min` for a listed size).
    pub max: (u32, u32),
    /// A range's step; `None` for a listed size.
    pub step: Option<(u32, u32)>,
    /// The rates of the intervals the driver gives (at a range's smallest size).
    pub rates: Rates,
    /// Significant bits per sample, as Styx knows the format; `None` for a compressed format or
    /// one Styx has no table entry for.
    pub bits: Option<u8>,
}

impl SizeLine {
    /// The lines of a probed node: every format, in the driver's order, and each of its sizes.
    #[cfg(feature = "v4l2")]
    pub(crate) fn of(device: &styx_v4l2::Device) -> Vec<Self> {
        let mut out = Vec::new();
        for format in &device.formats {
            let bits = format.code.info().map(|i| i.sample_bits).filter(|&b| b > 0);
            let mut push = |min, max, step, intervals| {
                let index = u16::try_from(out.len()).unwrap_or(u16::MAX);
                out.push(Self {
                    index,
                    format: format.code,
                    min,
                    max,
                    step,
                    rates: rates_of(intervals),
                    bits,
                });
            };
            match &format.sizes {
                styx_v4l2::Sizes::Discrete(sizes) => {
                    for size in sizes {
                        let at = (size.width, size.height);
                        push(at, at, None, &size.intervals);
                    }
                }
                styx_v4l2::Sizes::Stepwise(range) => push(
                    range.min,
                    range.max,
                    Some((range.step.0.max(1), range.step.1.max(1))),
                    &range.intervals_at_min,
                ),
                styx_v4l2::Sizes::Continuous(range) => {
                    push(range.min, range.max, Some((1, 1)), &range.intervals_at_min)
                }
            }
        }
        out
    }

    /// The fastest of its rates, in milli-fps; `None` when the driver gives none.
    pub(crate) fn max_fps_milli(&self) -> Option<u32> {
        match &self.rates {
            Rates::Unknown => None,
            Rates::Listed(rates) => rates.iter().copied().max(),
            Rates::Range { max, .. } => Some(*max),
        }
    }

    /// Whether this line has `format` at `width`x`height`: the listed size, or a size inside the
    /// range on its step grid.
    pub(crate) fn holds(&self, format: FourCc, width: u32, height: u32) -> bool {
        if format != self.format {
            return false;
        }
        let on = |v: u32, min: u32, max: u32, step: u32| {
            (min..=max).contains(&v) && (v - min).is_multiple_of(step.max(1))
        };
        match self.step {
            None => (width, height) == self.min,
            Some((sw, sh)) => {
                on(width, self.min.0, self.max.0, sw) && on(height, self.min.1, self.max.1, sh)
            }
        }
    }

    /// The line `modes` answers with; `current` when the camera runs `format` at that size.
    pub(crate) fn line(&self, running: Option<(FourCc, u32, u32)>) -> String {
        let fps = self
            .max_fps_milli()
            .map_or_else(|| "-".to_string(), fps_text);
        let bits = self.bits.map_or_else(|| "-".to_string(), |b| b.to_string());
        let current = running.is_some_and(|(f, w, h)| self.holds(f, w, h));
        let tail = format!(
            "max_fps={fps} bits={bits} format={} rates={}{}",
            self.format,
            self.rates,
            if current { " current" } else { "" }
        );
        match self.step {
            None => format!("mode {} {}x{} {tail}", self.index, self.min.0, self.min.1),
            Some((sw, sh)) => format!(
                "range {} {}x{} {}x{} step={sw}x{sh} {tail}",
                self.index, self.min.0, self.min.1, self.max.0, self.max.1
            ),
        }
    }
}

/// The rates of a driver's intervals, fastest first.
#[cfg(feature = "v4l2")]
fn rates_of(intervals: &styx_v4l2::Intervals) -> Rates {
    if let styx_v4l2::Intervals::Discrete(list) = intervals {
        let mut rates: Vec<u32> = list.iter().filter_map(styx_v4l2::rate_milli).collect();
        for i in 1..rates.len() {
            let mut j = i;
            while j > 0 && rates[j] > rates[j - 1] {
                rates.swap(j, j - 1);
                j -= 1;
            }
        }
        rates.dedup();
        return if rates.is_empty() {
            Rates::Unknown
        } else {
            Rates::Listed(rates)
        };
    }
    match styx_v4l2::rate_range_milli(intervals) {
        Some((min, max)) => Rates::Range { min, max },
        None => Rates::Unknown,
    }
}

/// Whether `ask` names one of a V4L2 node's sizes: a listed size, or a size on a range's step
/// grid, in the format asked (or `running`, the one in force, when it names none), at a rate no
/// faster than the size's shortest interval where the driver gives one. The refusal says why in
/// words.
pub(crate) fn check_sizes(
    sizes: &[SizeLine],
    ask: &ModeAsk,
    running: Option<FourCc>,
) -> Result<(), String> {
    let Some(format) = ask.format.or(running) else {
        return Err(format!("{ask}: name a format; the camera's is not known"));
    };
    let in_format: Vec<&SizeLine> = sizes.iter().filter(|s| s.format == format).collect();
    if in_format.is_empty() {
        let formats: Vec<String> = sizes.iter().fold(Vec::new(), |mut out, s| {
            let f = s.format.to_string();
            if !out.contains(&f) {
                out.push(f);
            }
            out
        });
        return Err(format!(
            "the node has no format {format}; formats: {}",
            formats.join(", ")
        ));
    }
    let Some(line) = in_format
        .iter()
        .find(|s| s.holds(format, ask.width, ask.height))
    else {
        // Inside a range but off its grid: said as such.
        if let Some(r) = in_format.iter().find(|s| {
            s.step.is_some()
                && (s.min.0..=s.max.0).contains(&ask.width)
                && (s.min.1..=s.max.1).contains(&ask.height)
        }) {
            let (sw, sh) = r.step.unwrap_or((1, 1));
            return Err(format!(
                "{}x{} is inside {format}'s range {}x{} to {}x{} but not on its step of {sw}x{sh}",
                ask.width, ask.height, r.min.0, r.min.1, r.max.0, r.max.1
            ));
        }
        let list: Vec<String> = in_format
            .iter()
            .map(|s| match s.step {
                None => format!("{}x{}", s.min.0, s.min.1),
                Some((sw, sh)) => format!(
                    "{}x{} to {}x{} step {sw}x{sh}",
                    s.min.0, s.min.1, s.max.0, s.max.1
                ),
            })
            .collect();
        return Err(format!(
            "no size {}x{} in {format}; sizes: {}",
            ask.width,
            ask.height,
            list.join(", ")
        ));
    };
    // The rate: a listed size's fastest interval bounds it. A range gives its intervals at its
    // smallest size only, so a rate there is the driver's to take or round.
    if let (Some(fps), None, Some(max)) = (ask.fps_milli, line.step, line.max_fps_milli())
        && fps > max
    {
        return Err(format!(
            "{}x{} {format} runs at most {} fps",
            ask.width,
            ask.height,
            fps_text(max)
        ));
    }
    Ok(())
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

    #[cfg(feature = "v4l2")]
    fn node(formats: Vec<styx_v4l2::Format>) -> styx_v4l2::Device {
        styx_v4l2::Device {
            path: "/dev/video9".into(),
            card: "test".into(),
            driver: "test".into(),
            bus_info: String::new(),
            queue: styx_v4l2::Queue::Single,
            input: None,
            formats,
            controls: Vec::new(),
            raw_controls: Vec::new(),
            virtual_node: false,
            errors: Vec::new(),
        }
    }

    #[cfg(feature = "v4l2")]
    fn per(fps: u32) -> styx_format::Interval {
        styx_format::Interval::new(1, fps).unwrap()
    }

    #[test]
    fn a_v4l2_switch_names_a_listed_size_or_one_on_a_ranges_grid() {
        let mjpg = FourCc::new(*b"MJPG");
        let sizes = [
            SizeLine {
                index: 0,
                format: FourCc::YUYV,
                min: (640, 480),
                max: (640, 480),
                step: None,
                rates: Rates::Listed(vec![30_000]),
                bits: Some(8),
            },
            SizeLine {
                index: 1,
                format: mjpg,
                min: (16, 16),
                max: (1920, 1080),
                step: Some((16, 8)),
                rates: Rates::Range {
                    min: 1_000,
                    max: 60_000,
                },
                bits: None,
            },
        ];
        let ask = |size: &str, format: Option<&str>| ModeAsk::parse(size, format).unwrap();
        let yuyv = Some(FourCc::YUYV);
        assert_eq!(check_sizes(&sizes, &ask("640x480", None), yuyv), Ok(()));
        assert_eq!(check_sizes(&sizes, &ask("640x480@30", None), yuyv), Ok(()));
        assert_eq!(
            check_sizes(&sizes, &ask("640x480@60", None), yuyv),
            Err("640x480 YUYV runs at most 30.000 fps".to_string())
        );
        assert_eq!(
            check_sizes(&sizes, &ask("320x240", None), yuyv),
            Err("no size 320x240 in YUYV; sizes: 640x480".to_string())
        );
        assert_eq!(
            check_sizes(&sizes, &ask("1280x720", Some("MJPG")), yuyv),
            Ok(())
        );
        assert_eq!(
            check_sizes(&sizes, &ask("1281x720", Some("MJPG")), yuyv),
            Err(
                "1281x720 is inside MJPG's range 16x16 to 1920x1080 but not on its step of 16x8"
                    .to_string()
            )
        );
        assert_eq!(
            check_sizes(&sizes, &ask("640x480", Some("NV12")), yuyv),
            Err("the node has no format NV12; formats: YUYV, MJPG".to_string())
        );
    }

    #[cfg(feature = "v4l2")]
    #[test]
    fn a_v4l2_node_lists_each_size_and_each_range_as_one_line() {
        let yuyv = styx_v4l2::Format {
            code: FourCc::YUYV,
            description: "YUYV 4:2:2".into(),
            sizes: styx_v4l2::Sizes::Discrete(vec![
                styx_v4l2::Size {
                    width: 640,
                    height: 480,
                    intervals: styx_v4l2::Intervals::Discrete(vec![per(15), per(30)]),
                },
                styx_v4l2::Size {
                    width: 1280,
                    height: 720,
                    intervals: styx_v4l2::Intervals::Unknown,
                },
            ]),
        };
        let mjpg = styx_v4l2::Format {
            code: FourCc::new(*b"MJPG"),
            description: "Motion-JPEG".into(),
            sizes: styx_v4l2::Sizes::Stepwise(styx_v4l2::SizeRange {
                min: (16, 16),
                max: (1920, 1080),
                step: (16, 8),
                intervals_at_min: styx_v4l2::Intervals::Continuous {
                    min: per(60),
                    max: per(1),
                },
            }),
        };
        let lines = SizeLine::of(&node(vec![yuyv, mjpg]));
        let running = Some((FourCc::YUYV, 640, 480));
        let text: Vec<String> = lines.iter().map(|l| l.line(running)).collect();
        assert_eq!(
            text,
            [
                "mode 0 640x480 max_fps=30.000 bits=8 format=YUYV rates=30.000,15.000 current",
                "mode 1 1280x720 max_fps=- bits=8 format=YUYV rates=-",
                "range 2 16x16 1920x1080 step=16x8 max_fps=60.000 bits=- format=MJPG rates=1.000..60.000",
            ]
        );
        // The range holds a size on its grid only, in its own format.
        let range = &lines[2];
        assert!(range.holds(FourCc::new(*b"MJPG"), 1280, 720));
        assert!(!range.holds(FourCc::new(*b"MJPG"), 1281, 720));
        assert!(!range.holds(FourCc::new(*b"MJPG"), 1280, 2000));
        assert!(!range.holds(FourCc::YUYV, 1280, 720));
        assert!(
            range
                .line(Some((FourCc::new(*b"MJPG"), 640, 360)))
                .ends_with(" current")
        );
    }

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
            min_fps_milli: fps_milli_of(9_100_000, 0, 52_000),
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
