//! Reading the service's answers.
//!
//! Each `parse_*` takes a line (or the lines) of an answer, with or without its closing `ok`.
//! Unknown line kinds and unknown fields are skipped, so a later addition to the service does not
//! break an older client. A field the line does not carry, or carries as `-`, is `None`.

use std::fmt;
use std::path::PathBuf;

use styx_controls::{ControlValue, DeviceKind, Rect};

use crate::info::{Access, MenuEntry, Real, RealValues, RectValues, Span};

/// A `modes` answer whole: the listed modes (or sizes) and a V4L2 node's size ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModeListing {
    pub modes: Vec<ModeEntry>,
    pub ranges: Vec<RangeEntry>,
}

/// The answer to `frame <id>`: the last frame the camera made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastFrame {
    pub id: u64,
    /// `CLOCK_MONOTONIC` nanoseconds.
    pub timestamp_ns: u64,
    /// The exposure the frame was made with, in microseconds (`None` when the line has none).
    pub exposure_us: Option<u64>,
    /// The analogue gain, in thousandths.
    pub gain_milli: Option<u64>,
}

/// A `set` the service applied at the nearest bound of what the mode allows now, from its
/// `applied <control>=<value> asked=<value> clamp=<ceiling|floor> effective=<lo>..<hi>` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The control's name.
    pub control: String,
    /// The value applied, in the control's unit.
    pub value: u32,
    /// The value asked for.
    pub asked: u32,
    /// `ceiling` or `floor`.
    pub clamp: String,
    /// What the mode allows now.
    pub effective: (u32, u32),
}

impl Applied {
    /// Reads an `applied` line; `None` for any other line.
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.strip_prefix("applied ")?.split(' ');
        let (control, value) = words.next()?.split_once('=')?;
        let mut applied = Applied {
            control: control.to_string(),
            value: value.parse().ok()?,
            asked: 0,
            clamp: String::new(),
            effective: (0, 0),
        };
        for word in words {
            match word.split_once('=')? {
                ("asked", v) => applied.asked = v.parse().ok()?,
                ("clamp", v) => applied.clamp = v.to_string(),
                ("effective", v) => {
                    let (lo, hi) = v.split_once("..")?;
                    applied.effective = (lo.parse().ok()?, hi.parse().ok()?);
                }
                _ => {}
            }
        }
        Some(applied)
    }
}

/// The frame rates a mode runs at, in milli-fps (`rates=` on a `modes` line). A `mode` switch takes
/// any of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Rates {
    /// The driver gives none (`-`).
    #[default]
    Unknown,
    /// Exactly these, fastest first (a USB camera's list: `30.000,15.000`).
    Listed(Vec<u32>),
    /// Every rate from the slowest to the fastest (`1.000..60.000`). A CSI sensor's rates are one
    /// line of its frame apart, and a driver's own step may be coarser than a thousandth: it runs
    /// the nearest it has, and the switch's answer says which.
    Range { min: u32, max: u32 },
}

impl Rates {
    /// Reads a `rates=` value; `None` for one this build does not read.
    pub fn parse(text: &str) -> Option<Self> {
        if text == "-" {
            return Some(Self::Unknown);
        }
        if let Some((min, max)) = text.split_once("..") {
            return Some(Self::Range {
                min: milli_of(min)?,
                max: milli_of(max)?,
            });
        }
        text.split(',')
            .map(milli_of)
            .collect::<Option<_>>()
            .map(Self::Listed)
    }
}

impl fmt::Display for Rates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let one = |f: &mut fmt::Formatter<'_>, milli: u32| {
            write!(f, "{}.{:03}", milli / 1000, milli % 1000)
        };
        match self {
            Self::Unknown => f.write_str("-"),
            Self::Listed(rates) => {
                for (i, rate) in rates.iter().enumerate() {
                    if i > 0 {
                        f.write_str(",")?;
                    }
                    one(f, *rate)?;
                }
                Ok(())
            }
            Self::Range { min, max } => {
                one(f, *min)?;
                f.write_str("..")?;
                one(f, *max)
            }
        }
    }
}

/// One line of a `modes` answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeEntry {
    pub index: u16,
    pub width: u32,
    pub height: u32,
    /// The rate of the mode's shortest frame, in milli-fps; 0 when not known (`-`: a V4L2 size
    /// whose driver gives no interval).
    pub max_fps_milli: u32,
    /// The bit depth; 0 when not known (`-`: a compressed V4L2 format).
    pub bits: u8,
    /// The frame format (`None` when the service writes `none`).
    pub format: Option<String>,
    /// The rates it runs at; [`Rates::Unknown`] also from a service that does not write them.
    pub rates: Rates,
    /// The mode in force.
    pub current: bool,
}

/// Reads a `mode <i> <W>x<H> max_fps=.. bits=.. format=.. rates=..[ current]` line; `None` for another.
pub fn parse_mode_line(line: &str) -> Option<ModeEntry> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "mode" {
        return None;
    }
    let index = words.next()?.parse().ok()?;
    let (w, h) = words.next()?.split_once('x')?;
    let mut entry = ModeEntry {
        index,
        width: w.parse().ok()?,
        height: h.parse().ok()?,
        max_fps_milli: 0,
        bits: 0,
        format: None,
        rates: Rates::Unknown,
        current: false,
    };
    for word in words {
        match word.split_once('=') {
            // `-`: not known (a V4L2 node that gives no interval, a compressed format).
            Some(("max_fps", "-")) | Some(("bits", "-")) => {}
            Some(("max_fps", v)) => entry.max_fps_milli = milli_of(v)?,
            Some(("bits", v)) => entry.bits = v.parse().ok()?,
            Some(("format", v)) => entry.format = (v != "none").then(|| v.to_string()),
            Some(("rates", v)) => entry.rates = Rates::parse(v).unwrap_or_default(),
            None if word == "current" => entry.current = true,
            _ => {}
        }
    }
    Some(entry)
}

/// A `range` line of `modes`: a V4L2 node's stepwise or continuous sizes in one format (a
/// continuous range has a step of 1). A size inside it on its step grid is the node's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeEntry {
    pub index: u16,
    pub min: (u32, u32),
    pub max: (u32, u32),
    pub step: (u32, u32),
    /// The rate of the shortest interval at the smallest size, in milli-fps; 0 when not known.
    pub max_fps_milli: u32,
    /// Significant bits per sample; 0 when not known.
    pub bits: u8,
    pub format: Option<String>,
    /// The rates at the smallest size; [`Rates::Unknown`] also from a service that does not write
    /// them.
    pub rates: Rates,
    /// The size in force is in this range.
    pub current: bool,
}

/// Reads a `range <i> <minW>x<minH> <maxW>x<maxH> step=<sw>x<sh> max_fps=.. bits=.. format=..
/// rates=..[ current]` line; `None` for another.
pub fn parse_range_line(line: &str) -> Option<RangeEntry> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "range" {
        return None;
    }
    let index = words.next()?.parse().ok()?;
    let size = |w: &str| -> Option<(u32, u32)> {
        let (a, b) = w.split_once('x')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    };
    let mut entry = RangeEntry {
        index,
        min: size(words.next()?)?,
        max: size(words.next()?)?,
        step: (1, 1),
        max_fps_milli: 0,
        bits: 0,
        format: None,
        rates: Rates::Unknown,
        current: false,
    };
    for word in words {
        match word.split_once('=') {
            Some(("step", v)) => entry.step = size(v)?,
            Some(("max_fps", "-")) | Some(("bits", "-")) => {}
            Some(("max_fps", v)) => entry.max_fps_milli = milli_of(v)?,
            Some(("bits", v)) => entry.bits = v.parse().ok()?,
            Some(("format", v)) => entry.format = (v != "none").then(|| v.to_string()),
            Some(("rates", v)) => entry.rates = Rates::parse(v).unwrap_or_default(),
            None if word == "current" => entry.current = true,
            _ => {}
        }
    }
    Some(entry)
}

/// `a.bbb` frames a second as milli-fps.
fn milli_of(text: &str) -> Option<u32> {
    let (whole, frac) = text.split_once('.').unwrap_or((text, "0"));
    let frac: u32 = format!("{frac:0<3}").get(..3)?.parse().ok()?;
    whole
        .parse::<u32>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(frac)
}

/// The answer line to a `mode` switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchAnswer {
    /// The camera was not streaming: its next start takes the mode (`pending`).
    pub pending: bool,
    /// The sensor mode chosen (`None` when pending, or when the backend has no mode index).
    pub mode: Option<u16>,
    pub width: u32,
    pub height: u32,
    /// The rate the mode runs at (switched) or the rate asked (pending), in milli-fps.
    pub fps_milli: Option<u32>,
    pub format: Option<String>,
    /// The new producer's generation on the frame socket (`None` when not publishing).
    pub generation: Option<u64>,
    /// The 3A loop's start: `seeded`, `cold` or `off` (`None` when pending).
    pub aaa: Option<String>,
}

/// Reads a `switched ...` or `pending ...` line; `None` for another.
pub fn parse_switch_answer(line: &str) -> Option<SwitchAnswer> {
    let mut words = line.split_ascii_whitespace();
    let pending = match words.next()? {
        "switched" => false,
        "pending" => true,
        _ => return None,
    };
    let mut answer = SwitchAnswer {
        pending,
        mode: None,
        width: 0,
        height: 0,
        fps_milli: None,
        format: None,
        generation: None,
        aaa: None,
    };
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        let text = (value != "-" && value != "none").then(|| value.to_string());
        match key {
            "mode" => answer.mode = value.parse().ok(),
            "size" => {
                let (w, h) = value.split_once('x')?;
                answer.width = w.parse().ok()?;
                answer.height = h.parse().ok()?;
            }
            "fps" => answer.fps_milli = milli_of(value),
            "format" => answer.format = text,
            "generation" => answer.generation = value.parse().ok(),
            "aaa" => answer.aaa = text,
            _ => {}
        }
    }
    Some(answer)
}

/// The answer line to an `isp` output change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IspAnswer {
    /// `changed` (the new outputs run), `unchanged` (nothing differed) or `pending` (the processed
    /// stream was not running; its next start takes them).
    pub state: String,
    /// Output 0: `<fourcc>:<W>x<H>`, or `<fourcc>:raw` for the sensor's size.
    pub output0: String,
    /// Output 1, `None` when off.
    pub output1: Option<String>,
    /// The new producers' generations on the processed sockets, output 0 first (empty unless
    /// changed).
    pub generations: Vec<u64>,
    /// The 3A loop across the change: `kept` or `off` (`None` unless changed).
    pub aaa: Option<String>,
}

/// Reads an `isp-changed ...`, `unchanged ...` or `pending ...` line; `None` for another.
pub fn parse_isp_answer(line: &str) -> Option<IspAnswer> {
    let mut words = line.split_ascii_whitespace();
    let state = match words.next()? {
        "isp-changed" => "changed",
        "unchanged" => "unchanged",
        "pending" => "pending",
        _ => return None,
    };
    let mut answer = IspAnswer {
        state: state.to_string(),
        output0: String::new(),
        output1: None,
        generations: Vec::new(),
        aaa: None,
    };
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        match key {
            "output0" => answer.output0 = value.to_string(),
            "output1" => answer.output1 = (value != "off").then(|| value.to_string()),
            "generation" => {
                answer.generations = value.split(',').filter_map(|g| g.parse().ok()).collect();
            }
            "aaa" => answer.aaa = Some(value.to_string()),
            _ => {}
        }
    }
    (!answer.output0.is_empty()).then_some(answer)
}

/// The answer line to `set_preview`: the active preview topic and tuning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewAnswer {
    pub topic: String,
    pub fps_milli: u32,
    pub max_width: u32,
    pub quality: u8,
}

/// Reads a `preview topic=.. fps_milli=.. max_width=.. quality=..` line; `None` for another.
pub fn parse_preview_answer(line: &str) -> Option<PreviewAnswer> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "preview" {
        return None;
    }
    let (mut topic, mut fps_milli, mut max_width, mut quality) = (None, None, None, None);
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        match key {
            "topic" => topic = Some(value.to_string()),
            "fps_milli" => fps_milli = value.parse().ok(),
            "max_width" => max_width = value.parse().ok(),
            "quality" => quality = value.parse().ok(),
            _ => {}
        }
    }
    Some(PreviewAnswer {
        topic: topic.filter(|t| !t.is_empty())?,
        fps_milli: fps_milli?,
        max_width: max_width?,
        quality: quality?,
    })
}

/// One `camera <id> key=value ...` line of a `list` answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CameraLine {
    pub id: String,
    /// The camera's state word (`streaming`, `backoff`, ...).
    pub state: Option<String>,
    /// The owning backend (`native`, `libcamera`, `v4l2`), `None` before a scan lists it.
    pub owner: Option<String>,
    /// The camera's frame socket, when it is publishing.
    pub socket: Option<PathBuf>,
    pub frames: Option<u64>,
    pub last_id: Option<u64>,
    /// The publish state as one word (`waiting`, `publishing`, `not-publishable_(why)`).
    pub publish: Option<String>,
    /// The health as one word, as the service writes it (spaces are `_`).
    pub health: Option<String>,
    pub readers: Option<u64>,
    pub published: Option<u64>,
    /// The rate asked for, in milli-fps (`None` when nothing asks for one).
    pub requested_milli: Option<u32>,
    /// The backend's reported rate, in milli-fps (`None` when unknown).
    pub achieved_milli: Option<u32>,
    /// The achieved rate in the last frame's metadata, in milli-fps.
    pub achieved_meta_milli: Option<u32>,
    /// The rate measured from the capture timestamps, in milli-fps.
    pub measured_milli: Option<u32>,
    pub rate_clamped: Option<bool>,
    /// Why the rates differ, as the service writes it (one word: spaces are `_`).
    pub rate_reason: Option<String>,
    /// The producer's state as one word: `running`, `retrying:<since_ns>` or `held:<since_ns>`.
    pub producer: Option<String>,
    /// The layout refusal in force, as its values (`layout_refused=<ring|marks>:<found>:<expected>`).
    pub layout_refused: Option<LayoutRefused>,
    /// The fault code of the camera's last failure (the Daedalus fault table's number).
    pub fault: Option<u32>,
    /// The configured keep window (`keep=`), the most the window grows to.
    pub keep: Option<u64>,
    /// The keep window in force now (`kept=`).
    pub kept: Option<u64>,
    /// The raw ring's buffers, the reserve the camera keeps of them, and the frames the producer
    /// gave back from its keep window (`buffers=`, `reserve=`, `reclaimed=`).
    pub buffers: Option<u64>,
    pub reserve: Option<u64>,
    pub reclaimed: Option<u64>,
    /// Readers cut off for the reserve (`reserve_cuts=`).
    pub reserve_cuts: Option<u64>,
    /// The last reader cut off for the reserve, of the raw ring or a processed one's
    /// (`cut_reader=`), since the service started.
    pub cut_reader: Option<CutReader>,
    /// The mode in force: its index (`mode=`, `None` for a V4L2 format with no index), format,
    /// bits, why it was picked (one word) and its text (spaces are `_`).
    pub mode: Option<u16>,
    pub format: Option<String>,
    pub bits: Option<u8>,
    pub mode_reason: Option<String>,
    pub mode_text: Option<String>,
    /// Publishes on which the reserve could not be kept (`bound_unmet=`) even after every holder of
    /// the frame was cut off, adopters included. Zero on a working ring.
    pub bound_unmet: Option<u64>,
    /// Frame-stream discontinuities: each lost resume (the camera was bound again and the sequence
    /// restarts). Not gaps: `skipped` does not count them.
    pub discontinuities: Option<u64>,
    /// The device contract another build's that refuses the camera, by name (`contract_mismatch=`).
    pub contract_mismatch: Option<String>,
    /// The camera's controls count (`controls_seq=`): read `controls` again when it moves.
    pub controls_seq: Option<u64>,
    /// Who the camera is claimed for (`claimed_by=`).
    pub claimed_by: Option<String>,
    /// The mode asked at run time (`mode_asked=`, `<W>x<H>[@fps][_format]`), `None` for the
    /// config's.
    pub mode_asked: Option<String>,
    /// Run-time mode switches that started their new mode (`switches=`).
    pub switches: Option<u64>,
    /// The ISP that made the last processed frame (`isp=`: `pisp`, `soft`, `none`).
    pub isp: Option<String>,
    /// The config's `isp` (`isp_asked=`).
    pub isp_asked: Option<String>,
    /// How raw frames go into the back end's input (`isp_form=`).
    pub isp_form: Option<String>,
    /// Back-end jobs refused (`isp_refused=`).
    pub isp_refused: Option<u64>,
    /// Raw frames the processed stream has no picture for (`isp_skipped=`).
    pub isp_skipped: Option<u64>,
    /// Of those, the ones skipped at an attempt's start, before its ISP made a picture
    /// (`isp_start_skipped=`).
    pub isp_start_skipped: Option<u64>,
    /// Raw frames an ISP made a picture for, and those asked for (`isp_made=<made>/<asked>`).
    pub isp_made: Option<(u64, u64)>,
    /// Why frames go without a picture now (`isp_short=`, one word: spaces are `_`).
    pub isp_short: Option<String>,
    /// Why `isp = "auto"` runs the soft ISP: the back end's refusal (`isp_fallback=`, one word).
    pub isp_fallback: Option<String>,
    /// Settings the ISP in force leaves out, each with why (`isp_left_out=`, one word).
    pub isp_left_out: Option<String>,
    /// Switches to the soft ISP and back (`isp_switches=<to_soft>/<to_pisp>`).
    pub isp_switches: Option<(u64, u64)>,
    /// Frames published on isp0 and isp1 (`isp_published=a/b`).
    pub isp_published: Option<(u64, u64)>,
    /// The preview's Orion topic (`preview=`), `None` without one.
    pub preview: Option<String>,
    /// JPEGs the preview published (`preview_sent=`).
    pub preview_sent: Option<u64>,
    /// Frames dropped unencoded with no subscriber (`preview_idle=`).
    pub preview_idle: Option<u64>,
    /// JPEGs over the size limit, not published (`preview_too_big=`).
    pub preview_too_big: Option<u64>,
    /// Frames refused or that failed to encode or publish (`preview_failed=`).
    pub preview_failed: Option<u64>,
    /// The topic's subscribers (`preview_viewers=`).
    pub preview_viewers: Option<u64>,
    /// The mean encode time per JPEG, µs (`preview_encode_us=`).
    pub preview_encode_us: Option<u64>,
    /// Live windowed preview throughput, bytes per second (`preview_bytes_per_sec=`).
    pub preview_bytes_per_sec: Option<u64>,
    /// Mean published JPEG size over the live window, bytes (`preview_avg_frame_bytes=`).
    pub preview_avg_frame_bytes: Option<u32>,
    /// Live windowed preview publish rate, milli-fps (`preview_achieved_fps=`).
    pub preview_achieved_fps_milli: Option<u32>,
    /// Why the preview could not be made (`preview_reason=`, one word).
    pub preview_reason: Option<String>,
    /// Readers on isp0 and isp1 (`isp_readers=a/b`).
    pub isp_readers: Option<(u64, u64)>,
    /// Each processed output's ring: buffers, reserve and readers cut off for the reserve
    /// (`isp_buffers=a/b`, `isp_reserve=a/b`, `isp_reserve_cuts=a/b`; `None` for an output that
    /// is not up).
    pub isp_buffers: [Option<u64>; 2],
    pub isp_reserve: [Option<u64>; 2],
    pub isp_reserve_cuts: [Option<u64>; 2],
    /// The processed sockets (`isp0_socket=`, `isp1_socket=`).
    pub isp_sockets: [Option<PathBuf>; 2],
    /// The processed outputs in force (`isp_out0=<fourcc>:<W>x<H>|<fourcc>:raw`,
    /// `isp_out1=<fourcc>:<W>x<H>|off`); `None` before the processed stream first opens.
    pub isp_outputs: [Option<String>; 2],
    /// Whether the outputs were asked at run time with `isp` (`isp_out_asked=yes|no`).
    pub isp_outputs_asked: Option<bool>,
    /// Run-time output changes that took effect (`isp_changes=`).
    pub isp_changes: Option<u64>,
    /// The 3A loop on the processed stream (`isp_3a=`): `none` without it, else what it moves
    /// (`ae`, `awb`, `ae,awb`, or `manual` when both are held).
    pub isp_3a: Option<String>,
    /// AE's state (`ae_state=`): `converging`, `settled`, or `-` when AE does not run.
    pub ae_state: Option<String>,
    /// The red and blue gains in force, in thousandths of green's (`wb_gains=<r>/<b>`).
    pub wb_gains: Option<(u64, u64)>,
    /// The colour temperature AWB estimates or the one set, in kelvin (`colour_temperature=`).
    pub colour_temperature: Option<u32>,
    /// The zones' mean R/G and B/G in thousandths while AWB finds the scene outside the
    /// tuning's colour range (`awb_outside=<r/g>/<b/g>`; `-` while inside it).
    pub awb_outside: Option<(u64, u64)>,
    /// The loop's statistics on one frame in this many and one quad row in this many
    /// (`aaa_stats=<every>/<rows>`).
    pub aaa_stats: Option<(u64, u64)>,
    /// Flicker avoidance (`flicker=`: `off`, `50`, `60`, `auto`).
    pub flicker: Option<String>,
    /// The analogue gain asked for last and the one the sensor reports in force, in thousandths
    /// (`gain_requested=`, `gain_applied=`; `unknown` is `None`), and its clamp in a word.
    pub gain_requested: Option<u32>,
    pub gain_applied: Option<u32>,
    pub gain_clamp: Option<String>,
    /// The exposure asked for last and the one the sensor reports in force, in microseconds
    /// (`exposure_requested=`, `exposure_applied=`; `unknown` and `-` are `None`).
    pub exposure_requested: Option<u32>,
    pub exposure_applied: Option<u32>,
    /// The tuning the 3A loop runs (`aaa_tuning=`, one word) and why it does not run, if so
    /// (`aaa_reason=`).
    pub aaa_tuning: Option<String>,
    pub aaa_reason: Option<String>,
    /// When the ISP reason was noted, CLOCK_MONOTONIC ns (`isp_reason_at=`).
    pub isp_reason_at_ns: Option<u64>,
    /// Why the ISP in force is not the one asked for, or the last refusal (`isp_reason=`, one word:
    /// spaces are `_`).
    pub isp_reason: Option<String>,
    /// A repeating replay's ids per pass (`replay_frames=`): pass `k` starts at id `k·N`, so
    /// `id % N == 0` is a pass's first frame. `None` while unknown and for a camera that is no
    /// replay.
    pub replay_frames: Option<u64>,
    /// The phase lock (`phase=`: `off`, `slewing` or `locked`; `None` on a camera whose config has
    /// none), its last error in microseconds (`phase_err_us=`, signed) and the steps taken
    /// (`phase_nudges=`).
    pub phase: Option<String>,
    pub phase_err_us: Option<i64>,
    pub phase_nudges: Option<u64>,
    /// The config's name for people (`label=`, free text without `=`, just before `last_error=`).
    pub label: Option<String>,
    /// The last failure's message: the free text at the end of the line.
    pub last_error: Option<String>,
}

/// One `copy copies=.. bytes=.. site=..` line of a `list` answer: a site where frame bytes were
/// copied, in the service's process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyLine {
    pub copies: u64,
    /// Bytes written by the copies.
    pub bytes: u64,
    /// Bytes read, for a site whose copy changes the form (`bytes_read=`; `None` when the line
    /// does not say: the same as `bytes`).
    pub bytes_read: Option<u64>,
    /// The site's name (free text: it may hold spaces).
    pub site: String,
}

/// The lines of a `list` answer that a client reads. Anything else (the `ok`, an `err`, a kind a
/// later service adds) is skipped.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Listing {
    pub cameras: Vec<CameraLine>,
    pub copies: Vec<CopyLine>,
}

/// Reads a `list` answer (its lines, with or without the closing `ok`).
pub fn parse_list<S: AsRef<str>>(lines: &[S]) -> Listing {
    let mut listing = Listing::default();
    for line in lines {
        let line = line.as_ref();
        if line.starts_with("camera ") {
            listing.cameras.extend(parse_camera_line(line));
        } else if line.starts_with("copy ") {
            listing.copies.extend(parse_copy_line(line));
        }
    }
    listing
}

/// One camera line. The free text `last_error` is everything after its key, and the free text
/// `label` everything from its key to there (a label holds no `=`, so its key is the last one).
#[inline(never)]
pub fn parse_camera_line(line: &str) -> Option<CameraLine> {
    let (head, last_error) = match line.find(" last_error=") {
        Some(at) => (&line[..at], Some(&line[at + " last_error=".len()..])),
        None => (line, None),
    };
    let (head, label) = match head.rfind(" label=") {
        Some(at) => (&head[..at], Some(&head[at + " label=".len()..])),
        None => (head, None),
    };
    let mut words = head.split_ascii_whitespace();
    if words.next()? != "camera" {
        return None;
    }
    let mut camera = CameraLine {
        id: words.next()?.to_string(),
        ..CameraLine::default()
    };
    let mut seen = Vec::new();
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        if let Some(slot) = match key {
            "state" => Some(&mut camera.state),
            "owner" => Some(&mut camera.owner),
            "publish" => Some(&mut camera.publish),
            "health" => Some(&mut camera.health),
            "rate_reason" => Some(&mut camera.rate_reason),
            "producer" => Some(&mut camera.producer),
            "format" => Some(&mut camera.format),
            "mode_reason" => Some(&mut camera.mode_reason),
            "mode_text" => Some(&mut camera.mode_text),
            "contract_mismatch" => Some(&mut camera.contract_mismatch),
            "claimed_by" => Some(&mut camera.claimed_by),
            "mode_asked" => Some(&mut camera.mode_asked),
            "isp" => Some(&mut camera.isp),
            "isp_asked" => Some(&mut camera.isp_asked),
            "isp_form" => Some(&mut camera.isp_form),
            "isp_short" => Some(&mut camera.isp_short),
            "isp_fallback" => Some(&mut camera.isp_fallback),
            "isp_left_out" => Some(&mut camera.isp_left_out),
            "isp_out0" => Some(&mut camera.isp_outputs[0]),
            "isp_out1" => Some(&mut camera.isp_outputs[1]),
            "isp_3a" => Some(&mut camera.isp_3a),
            "ae_state" => Some(&mut camera.ae_state),
            "flicker" => Some(&mut camera.flicker),
            "gain_clamp" => Some(&mut camera.gain_clamp),
            "aaa_tuning" => Some(&mut camera.aaa_tuning),
            "aaa_reason" => Some(&mut camera.aaa_reason),
            "preview" => Some(&mut camera.preview),
            "preview_reason" => Some(&mut camera.preview_reason),
            "isp_reason" => Some(&mut camera.isp_reason),
            "phase" => Some(&mut camera.phase),
            _ => None,
        } {
            *slot = (value != "-").then(|| value.to_string());
        } else if let Some(slot) = match key {
            "frames" => Some(&mut camera.frames),
            "last_id" => Some(&mut camera.last_id),
            "readers" => Some(&mut camera.readers),
            "published" => Some(&mut camera.published),
            "keep" => Some(&mut camera.keep),
            "kept" => Some(&mut camera.kept),
            "buffers" => Some(&mut camera.buffers),
            "reserve" => Some(&mut camera.reserve),
            "reclaimed" => Some(&mut camera.reclaimed),
            "reserve_cuts" => Some(&mut camera.reserve_cuts),
            "bound_unmet" => Some(&mut camera.bound_unmet),
            "discontinuities" => Some(&mut camera.discontinuities),
            "controls_seq" => Some(&mut camera.controls_seq),
            "switches" => Some(&mut camera.switches),
            "isp_refused" => Some(&mut camera.isp_refused),
            "isp_skipped" => Some(&mut camera.isp_skipped),
            "isp_start_skipped" => Some(&mut camera.isp_start_skipped),
            "isp_changes" => Some(&mut camera.isp_changes),
            "preview_sent" => Some(&mut camera.preview_sent),
            "preview_idle" => Some(&mut camera.preview_idle),
            "preview_too_big" => Some(&mut camera.preview_too_big),
            "preview_failed" => Some(&mut camera.preview_failed),
            "preview_viewers" => Some(&mut camera.preview_viewers),
            "preview_encode_us" => Some(&mut camera.preview_encode_us),
            "preview_bytes_per_sec" => Some(&mut camera.preview_bytes_per_sec),
            "isp_reason_at" => Some(&mut camera.isp_reason_at_ns),
            "replay_frames" => Some(&mut camera.replay_frames),
            "phase_nudges" => Some(&mut camera.phase_nudges),
            _ => None,
        } {
            *slot = value.parse::<u64>().ok();
        } else if let Some(slot) = match key {
            "requested" => Some(&mut camera.requested_milli),
            "achieved" => Some(&mut camera.achieved_milli),
            "achieved_meta" => Some(&mut camera.achieved_meta_milli),
            "measured" => Some(&mut camera.measured_milli),
            "fault" => Some(&mut camera.fault),
            "colour_temperature" => Some(&mut camera.colour_temperature),
            "gain_requested" => Some(&mut camera.gain_requested),
            "gain_applied" => Some(&mut camera.gain_applied),
            "exposure_requested" => Some(&mut camera.exposure_requested),
            "exposure_applied" => Some(&mut camera.exposure_applied),
            "preview_avg_frame_bytes" => Some(&mut camera.preview_avg_frame_bytes),
            "preview_achieved_fps" => Some(&mut camera.preview_achieved_fps_milli),
            _ => None,
        } {
            *slot = value.parse::<u32>().ok();
        } else if let Some(slot) = match key {
            "isp_made" => Some(&mut camera.isp_made),
            "isp_switches" => Some(&mut camera.isp_switches),
            "isp_published" => Some(&mut camera.isp_published),
            "isp_readers" => Some(&mut camera.isp_readers),
            "wb_gains" => Some(&mut camera.wb_gains),
            "awb_outside" => Some(&mut camera.awb_outside),
            "aaa_stats" => Some(&mut camera.aaa_stats),
            _ => None,
        } {
            *slot = pair(value);
        } else if let Some(slot) = match key {
            "isp_buffers" => Some(&mut camera.isp_buffers),
            "isp_reserve" => Some(&mut camera.isp_reserve),
            "isp_reserve_cuts" => Some(&mut camera.isp_reserve_cuts),
            _ => None,
        } {
            *slot = per_output(value);
        } else if let Some(slot) = match key {
            "socket" => Some(&mut camera.socket),
            "isp0_socket" => Some(&mut camera.isp_sockets[0]),
            "isp1_socket" => Some(&mut camera.isp_sockets[1]),
            _ => None,
        } {
            *slot = (value != "-").then(|| PathBuf::from(value));
        } else {
            match key {
                "rate_clamped" => camera.rate_clamped = value.parse::<bool>().ok(),
                "layout_refused" => camera.layout_refused = parse_layout(value),
                "cut_reader" => camera.cut_reader = CutReader::parse(value),
                "mode" => camera.mode = value.parse().ok(),
                "bits" => camera.bits = value.parse().ok(),
                "isp_out_asked" => camera.isp_outputs_asked = Some(value == "yes"),
                "phase_err_us" => camera.phase_err_us = value.parse::<i64>().ok(),
                _ => {}
            }
        }
    }
    camera.last_error = last_error.filter(|text| *text != "-").map(str::to_string);
    camera.label = label.filter(|text| *text != "-").map(str::to_string);
    Some(camera)
}

/// `a/b` with `-` for an output with none; `-` alone is neither.
fn per_output(value: &str) -> [Option<u64>; 2] {
    match value.split_once('/') {
        Some((a, b)) => [a.parse().ok(), b.parse().ok()],
        None => [None, None],
    }
}

/// `<a>/<b>` as two numbers.
fn pair(value: &str) -> Option<(u64, u64)> {
    let (a, b) = value.split_once('/')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// `<ring|marks>:<found>:<expected>`; `-` and anything else is `None`.
/// A reader the camera cut off: it held frames while the camera needed their buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutReader {
    /// The ring it read: `raw`, `isp0` or `isp1`.
    pub ring: String,
    /// Its process, when known.
    pub pid: Option<i32>,
    /// How many frames older than the newest it held.
    pub held: u64,
    /// How many of those the ring's readers together may hold.
    pub room: u64,
    /// The process's name; empty when it had gone.
    pub name: String,
}

impl CutReader {
    /// Reads a `cut_reader=` value, `<ring>:<pid>:<held>/<room>:<name>`.
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.splitn(4, ':');
        let ring = parts.next()?.to_string();
        let pid = match parts.next()? {
            "-" => None,
            pid => Some(pid.parse().ok()?),
        };
        let (held, room) = parts.next()?.split_once('/')?;
        Some(Self {
            ring,
            pid,
            held: held.parse().ok()?,
            room: room.parse().ok()?,
            name: parts.next()?.to_string(),
        })
    }
}

impl fmt::Display for CutReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.ring)?;
        match self.pid {
            Some(pid) => write!(f, "{pid}")?,
            None => f.write_str("-")?,
        }
        write!(f, ":{}/{}:{}", self.held, self.room, self.name)
    }
}

fn parse_layout(value: &str) -> Option<LayoutRefused> {
    let mut parts = value.split(':');
    let which = match parts.next()? {
        "ring" => RefusedLayout::Ring,
        "marks" => RefusedLayout::Marks,
        _ => return None,
    };
    let found = parts.next()?.parse().ok()?;
    let expected = parts.next()?.parse().ok()?;
    Some(LayoutRefused {
        which,
        found,
        expected,
    })
}

/// The shared structure whose layout another build refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedLayout {
    /// The frame ring's header.
    Ring,
    /// A reader's marks page.
    Marks,
}

/// A layout refusal: the value in the memory, and the one the reader takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutRefused {
    pub which: RefusedLayout,
    pub found: u64,
    pub expected: u64,
}

/// One copy line: `copy copies=.. bytes=.. site=<free text>`.
pub fn parse_copy_line(line: &str) -> Option<CopyLine> {
    let rest = line.strip_prefix("copy ")?;
    let (head, site) = rest.split_once(" site=")?;
    let (mut copies, mut bytes, mut bytes_read) = (None, None, None);
    for word in head.split_ascii_whitespace() {
        match word.split_once('=') {
            Some(("copies", v)) => copies = v.parse().ok(),
            Some(("bytes", v)) => bytes = v.parse().ok(),
            Some(("bytes_read", v)) => bytes_read = v.parse().ok(),
            _ => {}
        }
    }
    Some(CopyLine {
        copies: copies?,
        bytes: bytes?,
        bytes_read,
        site: site.to_string(),
    })
}

/// One `control` line of a `controls` answer: a standard control as this camera has it. A field
/// shown as `unknown` (the backend cannot say) is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlLine {
    /// The control's name, as `Control::name` gives it.
    pub name: String,
    /// The value in force.
    pub value: Shown,
    /// The value asked for, when it is not the one in force.
    pub asked: Option<Shown>,
    /// The control's documented unit (`-` for none).
    pub unit: Option<String>,
    pub range: Option<Span>,
    /// Raw `range=` token when not `unknown` (preserves signed float ranges such as `-8..8` or
    /// `-1..1` and enum ranges such as `off|50|60|auto` that do not fit [`Span`]).
    pub range_text: Option<String>,
    pub step: Option<u32>,
    pub default: Option<Shown>,
    pub effective: Option<(u32, u32)>,
    pub auto: Option<bool>,
    pub access: Access,
}

/// A control's value as the `controls` answer shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// `-`: no frame has arrived, so there is no value yet.
    NoFrame,
    /// `rect`: a crop, which the answer does not give a number for.
    Rect,
    Value(ControlValue),
    /// A finite non-`u32` numeric value shown by a 3A/ISP control (for example `-0.50` or `1.25`).
    Text(String),
}

/// One `device` line of a `controls` (or `getd`) answer with its `entry` lines: a control the camera
/// has, in the device's own units, by the backend's id. A field shown as `unknown` is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLine {
    pub id: u32,
    pub name: String,
    pub kind: DeviceKind,
    pub access: Access,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub step: Option<u64>,
    pub default: Option<i64>,
    pub effective: Option<(i64, i64)>,
    pub value: Option<i64>,
    /// The standard control's name, when the device control is one.
    pub standard: Option<String>,
    pub menu: Vec<MenuEntry>,
    /// A `kind=float` line's numbers (its integer fields are `None`).
    pub real: Option<RealValues>,
    /// A `kind=rect` line's rectangles (its integer fields are `None`).
    pub rect: Option<RectValues>,
}

/// A whole `controls` answer: its count, the standard controls and the device controls.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ControlsAnswer {
    /// The `seq` line: the camera's `controls_seq` when the answer was made.
    pub seq: Option<u64>,
    pub standard: Vec<ControlLine>,
    pub device: Vec<DeviceLine>,
}

/// Reads a `controls` answer (its lines, with or without the closing `ok`): the `control` lines.
pub fn parse_controls<S: AsRef<str>>(lines: &[S]) -> Vec<ControlLine> {
    parse_controls_answer(lines).standard
}

/// Reads a whole `controls` or `getd` answer. Unknown line kinds and fields are skipped; an `entry`
/// line belongs to the `device` line before it with the same id.
pub fn parse_controls_answer<S: AsRef<str>>(lines: &[S]) -> ControlsAnswer {
    let mut answer = ControlsAnswer::default();
    for line in lines {
        let line = line.as_ref();
        let mut words = line.split_ascii_whitespace();
        match words.next() {
            Some("seq") => answer.seq = words.next().and_then(|n| n.parse().ok()),
            Some("control") => answer.standard.extend(parse_control_line(line)),
            Some("device") => answer.device.extend(parse_device_line(line)),
            Some("entry") => {
                let (Some(id), Some(value)) = (
                    words.next().and_then(parse_device_id),
                    words.next().and_then(|v| v.parse::<i64>().ok()),
                ) else {
                    continue;
                };
                let label = words.collect::<Vec<_>>().join(" ");
                if let Some(device) = answer.device.last_mut().filter(|d| d.id == id) {
                    device.menu.push(MenuEntry {
                        value,
                        label: (!label.is_empty()).then_some(label),
                    });
                }
            }
            _ => {}
        }
    }
    answer
}

fn known<T: std::str::FromStr>(text: &str) -> Option<T> {
    (text != "unknown").then(|| text.parse().ok()).flatten()
}

fn parse_control_line(line: &str) -> Option<ControlLine> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "control" {
        return None;
    }
    let mut parsed = ControlLine {
        name: words.next()?.to_string(),
        value: Shown::NoFrame,
        asked: None,
        unit: None,
        range: None,
        range_text: None,
        step: None,
        default: None,
        effective: None,
        auto: None,
        access: Access::ReadWrite,
    };
    let mut raw_value = None;
    let mut raw_default = None;
    let mut raw_asked = None;
    for word in words {
        let Some((key, text)) = word.split_once('=') else {
            continue;
        };
        match key {
            "value" => raw_value = Some(text),
            "asked" => raw_asked = Some(text),
            "unit" => parsed.unit = (text != "-").then(|| text.to_string()),
            "range" => {
                parsed.range = parse_span(text);
                parsed.range_text = (text != "unknown").then(|| text.to_string());
            }
            "step" => parsed.step = known(text),
            "default" => raw_default = Some(text),
            "effective" => parsed.effective = parse_pair(text),
            "auto" => parsed.auto = known(text),
            "access" => parsed.access = Access::from_name(text).unwrap_or_default(),
            _ => {}
        }
    }
    let in_enum = |text: &str| {
        parsed
            .range_text
            .as_deref()
            .is_some_and(|r| r.contains('|') && r.split('|').any(|opt| opt == text))
    };
    // Check enum membership before `parse_shown` so enum choices like `off`, `auto`, `50`, or `90`
    // stay `Shown::Text` instead of being mis-parsed as flags, `Auto`, or integers.
    let parse_value = |text: &str| {
        if in_enum(text) {
            Some(Shown::Text(text.to_string()))
        } else {
            parse_shown(text)
        }
    };
    parsed.asked = raw_asked.and_then(parse_value);
    parsed.default =
        raw_default.and_then(|text| (text != "unknown").then(|| parse_value(text)).flatten());
    parsed.value = raw_value.and_then(parse_value)?;
    Some(parsed)
}

fn parse_device_line(line: &str) -> Option<DeviceLine> {
    let (head, name) = match line.find(" name=") {
        Some(at) => (&line[..at], line[at + " name=".len()..].to_string()),
        None => (line, String::new()),
    };
    let mut words = head.split_ascii_whitespace();
    if words.next()? != "device" {
        return None;
    }
    let mut parsed = DeviceLine {
        id: parse_device_id(words.next()?)?,
        name,
        kind: DeviceKind::Other,
        access: Access::ReadWrite,
        min: None,
        max: None,
        step: None,
        default: None,
        effective: None,
        value: None,
        standard: None,
        menu: Vec::new(),
        real: None,
        rect: None,
    };
    // The numbers are read once the kind is known: an integer, a real or a rectangle.
    let [mut min, mut max, mut default, mut effective, mut value] = [""; 5];
    for word in words {
        let Some((key, text)) = word.split_once('=') else {
            continue;
        };
        match key {
            "kind" => parsed.kind = kind_named(text).unwrap_or(DeviceKind::Other),
            "access" => parsed.access = Access::from_name(text).unwrap_or_default(),
            "min" => min = text,
            "max" => max = text,
            "step" => parsed.step = known(text),
            "default" => default = text,
            "effective" => effective = text,
            "value" => value = text,
            "standard" => parsed.standard = (text != "-").then(|| text.to_string()),
            _ => {}
        }
    }
    match parsed.kind {
        DeviceKind::Float => {
            let real = |t: &str| known::<f32>(t).filter(|v| v.is_finite()).map(Real);
            parsed.real = Some(RealValues {
                min: real(min),
                max: real(max),
                default: real(default),
                effective: effective
                    .split_once("..")
                    .and_then(|(lo, hi)| real(lo).zip(real(hi))),
                value: real(value),
            });
        }
        DeviceKind::Rect => {
            parsed.rect = Some(RectValues {
                min: parse_rect(min),
                max: parse_rect(max),
                default: parse_rect(default),
                value: parse_rect(value),
            });
        }
        _ => {
            parsed.min = known(min);
            parsed.max = known(max);
            parsed.default = known(default);
            parsed.effective = parse_pair(effective);
            parsed.value = known(value);
        }
    }
    Some(parsed)
}

/// The `value=` word of a `controls` line, as `show` writes it.
fn parse_shown(text: &str) -> Option<Shown> {
    Some(match text {
        "-" => Shown::NoFrame,
        "rect" => Shown::Rect,
        "auto" => Shown::Value(ControlValue::Auto),
        "on" => Shown::Value(ControlValue::Flag(true)),
        "off" => Shown::Value(ControlValue::Flag(false)),
        number => match number.parse::<u32>() {
            Ok(v) => Shown::Value(ControlValue::Manual(v)),
            Err(_) if number.parse::<f64>().is_ok_and(f64::is_finite) => {
                Shown::Text(number.to_string())
            }
            Err(_) => return None,
        },
    })
}

fn parse_span(text: &str) -> Option<Span> {
    match text {
        "flag" => Some(Span::Flag),
        "rect" => Some(Span::Rect),
        _ => {
            let (min, max) = text.split_once("..")?;
            Some(Span::Manual {
                min: min.parse().ok()?,
                max: max.parse().ok()?,
            })
        }
    }
}

fn parse_pair<T: std::str::FromStr>(text: &str) -> Option<(T, T)> {
    let (lo, hi) = text.split_once("..")?;
    Some((lo.parse().ok()?, hi.parse().ok()?))
}

/// The kinds of a device control, as a `device` line names them.
const KINDS: [(DeviceKind, &str); 9] = [
    (DeviceKind::Integer, "integer"),
    (DeviceKind::Integer64, "integer64"),
    (DeviceKind::Boolean, "boolean"),
    (DeviceKind::Menu, "menu"),
    (DeviceKind::Bitmask, "bitmask"),
    (DeviceKind::Button, "button"),
    (DeviceKind::Other, "other"),
    (DeviceKind::Float, "float"),
    (DeviceKind::Rect, "rect"),
];

/// The word a `device` line has for `kind`.
pub fn kind_name(kind: DeviceKind) -> &'static str {
    KINDS
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or("other", |(_, name)| name)
}

/// The kind the word names.
pub fn kind_named(name: &str) -> Option<DeviceKind> {
    KINDS.iter().find(|(_, n)| *n == name).map(|(k, _)| *k)
}

/// A device control id: decimal, or hex with `0x`.
pub fn parse_device_id(text: &str) -> Option<u32> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

fn parse_rect(text: &str) -> Option<Rect> {
    let (x, rest) = text.split_once(',')?;
    let (y, size) = rest.split_once(',')?;
    let (width, height) = size.split_once('x')?;
    Some(Rect {
        x: x.parse().ok()?,
        y: y.parse().ok()?,
        width: width.parse().ok()?,
        height: height.parse().ok()?,
    })
}

/// Reads a `frame id=.. timestamp_ns=..` line; `None` for another.
pub fn parse_frame_line(line: &str) -> Option<LastFrame> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "frame" {
        return None;
    }
    let (mut id, mut timestamp_ns, mut exposure_us, mut gain_milli) = (None, None, None, None);
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            continue;
        };
        let number = value.parse::<u64>().ok();
        match key {
            "id" => id = number,
            "timestamp_ns" => timestamp_ns = number,
            "exposure_us" => exposure_us = number,
            "gain_milli" => gain_milli = number,
            _ => {}
        }
    }
    Some(LastFrame {
        id: id?,
        timestamp_ns: timestamp_ns?,
        exposure_us,
        gain_milli,
    })
}

/// Reads a `version styx-ipc=<major>.<minor> ...` line: the service's `styx-ipc` version.
pub fn parse_version_line(line: &str) -> Option<(u16, u16)> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "version" {
        return None;
    }
    let (major, minor) = words
        .find_map(|word| word.strip_prefix("styx-ipc="))?
        .split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_exposure_in_force_reads_back_and_unknown_is_none() {
        let cam = parse_camera_line(
            "camera c exposure_requested=8000 exposure_applied=unknown gain_applied=4875 last_error=-",
        )
        .expect("a camera line");
        assert_eq!(
            (
                cam.exposure_requested,
                cam.exposure_applied,
                cam.gain_applied
            ),
            (Some(8000), None, Some(4875))
        );
    }

    #[test]
    fn a_label_with_spaces_and_the_ids_per_pass_read_back() {
        let cam = parse_camera_line(
            "camera clip state=streaming replay_frames=240 label=replay: a walk last_error=no frames",
        )
        .expect("a camera line");
        assert_eq!(cam.replay_frames, Some(240));
        assert_eq!(cam.label.as_deref(), Some("replay: a walk"));
        assert_eq!(cam.last_error.as_deref(), Some("no frames"));
        assert_eq!(cam.state.as_deref(), Some("streaming"));
        let cam =
            parse_camera_line("camera c state=streaming replay_frames=- label=- last_error=-")
                .expect("a camera line");
        assert_eq!(
            (cam.replay_frames, cam.label, cam.last_error),
            (None, None, None)
        );
    }

    #[test]
    fn a_shown_value_reads_back_and_a_word_that_is_none_does_not() {
        for (text, value) in [
            ("auto", ControlValue::Auto),
            ("5000", ControlValue::Manual(5000)),
            ("on", ControlValue::Flag(true)),
            ("off", ControlValue::Flag(false)),
        ] {
            assert_eq!(parse_shown(text), Some(Shown::Value(value)));
        }
        assert_eq!(parse_shown("-"), Some(Shown::NoFrame));
        assert_eq!(parse_shown("rect"), Some(Shown::Rect));
        assert_eq!(parse_shown("banana"), None);
    }

    #[test]
    fn enum_control_lines_round_trip_and_unknown_tokens_remain_rejected() {
        let line = "control awb_mode unit=- range=auto|cloudy|daylight|fluorescent step=unknown default=auto effective=unknown auto=false access=read_write value=daylight";
        let parsed = parse_control_line(line).expect("enum control parses");
        assert_eq!(parsed.name, "awb_mode");
        assert_eq!(
            parsed.range_text.as_deref(),
            Some("auto|cloudy|daylight|fluorescent")
        );
        assert_eq!(parsed.default, Some(Shown::Text("auto".into())));
        assert_eq!(parsed.value, Shown::Text("daylight".into()));

        // `flicker` uses `off|50|60|auto`: every option (including `off`, `50`, `auto`) must
        // stay `Shown::Text`, never `Flag(false)` or `Manual(50)`.
        for opt in ["off", "50", "60", "auto"] {
            let flicker = format!(
                "control flicker unit=- range=off|50|60|auto step=unknown default=off effective=unknown auto=true access=read_write value={opt}"
            );
            let parsed_f = parse_control_line(&flicker).expect("flicker parses");
            assert_eq!(parsed_f.default, Some(Shown::Text("off".into())));
            assert_eq!(parsed_f.value, Shown::Text(opt.into()));
            assert_eq!(parsed_f.auto, Some(true));
        }

        // `rotation` uses `0|90|180|270`: numeric menu tokens stay `Shown::Text`.
        let rot = "control rotation unit=deg range=0|90|180|270 step=unknown default=0 effective=unknown auto=false access=read_write value=90";
        let parsed_r = parse_control_line(rot).expect("rotation parses");
        assert_eq!(parsed_r.default, Some(Shown::Text("0".into())));
        assert_eq!(parsed_r.value, Shown::Text("90".into()));

        let metering = "control metering_mode unit=- range=centre-weighted|matrix|spot step=unknown default=centre-weighted effective=unknown auto=false access=read_write value=spot";
        let parsed_m = parse_control_line(metering).expect("metering_mode parses");
        assert_eq!(
            parsed_m.default,
            Some(Shown::Text("centre-weighted".into()))
        );
        assert_eq!(parsed_m.value, Shown::Text("spot".into()));

        // A bogus token not in any enum range is still refused.
        let bogus = "control awb_mode unit=- range=auto|daylight step=unknown default=auto effective=unknown auto=false access=read_write value=banana";
        assert_eq!(parse_control_line(bogus), None);
        assert_eq!(parse_shown("banana"), None);
    }

    #[test]
    fn a_frame_line_is_read_and_others_are_not() {
        assert_eq!(
            parse_frame_line("frame id=7 timestamp_ns=99 exposure_us=5000 gain_milli=2000 later=1"),
            Some(LastFrame {
                id: 7,
                timestamp_ns: 99,
                exposure_us: Some(5000),
                gain_milli: Some(2000)
            })
        );
        assert_eq!(parse_frame_line("frame timestamp_ns=99"), None);
        assert_eq!(parse_frame_line("camera x"), None);
    }

    #[test]
    fn an_applied_line_reads_back_and_other_lines_do_not() {
        assert_eq!(
            Applied::parse("applied exposure=8099 asked=157709 clamp=ceiling effective=9..8099"),
            Some(Applied {
                control: "exposure".to_string(),
                value: 8099,
                asked: 157_709,
                clamp: "ceiling".to_string(),
                effective: (9, 8099),
            })
        );
        assert_eq!(Applied::parse("ok"), None);
        assert_eq!(Applied::parse("applied nonsense"), None);
    }
}
