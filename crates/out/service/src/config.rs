//! The config file: what to serve, how, where its sockets live, and the failure policy.
//!
//! The file is TOML. Every key is optional except `socket_dir`. Unknown keys are errors.
//!
//! ```toml
//! # Where the control socket lives (the default is `<socket_dir>/control.sock`).
//! socket_dir = "/run/styx"
//! # control_socket = "/run/styx/control.sock"
//!
//! # Who may connect. Every socket (control and per-camera) gets this group and mode, whatever the
//! # umask. Default: group = the service's own group, mode = "660" (owner and group only). The
//! # directories holding the sockets get the traversal bits that mode needs (750 by default). A
//! # group name is looked up in /etc/group; a number is used as given. The service's user must be
//! # in the group, or starting fails naming the key.
//! # socket_group = "styx"
//! # socket_mode = "660"
//!
//! # The accounts that may change cameras over the control socket (names in /etc/passwd, or uids),
//! # besides root; the rest may only read. Absent: whoever may connect. See "Who may change a
//! # camera" in docs/guide/ways-out.md.
//! # control_users = ["styx"]
//!
//! # The Lemnos daemon that holds the native cameras. Without it no native camera is listed.
//! lemnos_socket = "/run/lemnos/lemnosd.sock"
//!
//! # Cameras to serve, by name (for example "lemnos:sensor0", "usb:0000:00:14.0-2",
//! # "libcamera:...", "sysfs:/sys/devices/...", "/dev/video2"). Empty means every camera found.
//! # A camera is served under the name it has here or in `[camera.<name>]`, and under its most
//! # stable one when neither names it. A node path is the least stable: after a reboot or a replug
//! # it can be another camera's.
//! cameras = []
//!
//! # Force every camera to one backend. A camera the backend does not list makes the scan fail
//! # (the error is in the status). A `[camera.<id>]` `force` wins over this.
//! # force = "native"
//!
//! # The backends whose cameras are listed on each scan. A backend not named is never asked: the
//! # V4L2 lister opens every /dev/video* node, which on a Lemnos board belong to the daemon.
//! # Absent: the `force` backend when `force` is set, else only "native" when `lemnos_socket` is
//! # set, else all three. A `[camera.<id>]` `force` adds its backend in either case.
//! # backends = ["native"]
//!
//! # Virtual V4L2 nodes (loopback, fed by another program) are used only when named here.
//! # virtual_nodes = ["/dev/video9"]
//!
//! # Directories of tuning files for the 3A loop (`aaa`), searched in order first; then
//! # STYX_TUNING_PATH, /etc/styx/tuning and the bundled /usr/share/styx/tuning.
//! tuning_dirs = ["/opt/board/tuning"]
//!
//! # Where a record is kept of each camera that went silent, before it is reopened: one text file
//! # each, at most 64 files and 8 MiB, the oldest removed first. Absent: the journal alone.
//! # diagnostics_dir = "/data/diagnostics/styx"
//!
//! # How often the cameras are listed again, in milliseconds.
//! scan_ms = 2000
//!
//! # The retry backoff: the first wait, then doubling, capped. The cap must be 5 to 10 seconds.
//! backoff_first_ms = 250
//! backoff_cap_ms = 5000
//!
//! # Configured policy only: turn a camera off after this many failures in a row. Absent means
//! # never: a camera that drops is served again. A turned-off camera waits for a manual `start`.
//! # auto_off_after = 50
//!
//! # Close a camera nobody reads: its sensor, ISP and replay decode stop this many milliseconds
//! # after the last of its readers (raw or processed socket), preview viewers and in-process
//! # outlets leaves, and open again when one comes. The list shows it `idle` meanwhile. Absent:
//! # every camera runs from the start, read or not. 500 through 3600000; a `[camera.<id>]`
//! # `close_unread_after_ms` wins over this one, and 0 there keeps that camera running.
//! # close_unread_after_ms = 5000
//!
//! # Per camera. The key is the camera's id. Sizes and rates are passed to the backend as given.
//! [camera."lemnos:sensor0"]
//! width = 1280
//! height = 800
//! format = "pRAA"        # native: optional; the frame format the mode must have (pRAA is 10-bit
//!                        # RGGB packed, RGGB is 8-bit). Asking for a format no mode has is an error.
//! bit_depth = 10         # native: optional; the bit depth the mode must have
//! fps_milli = 60000      # thousandths of a frame per second (native: absent is the mode's own rate)
//! exposure_us = 10000    # native: the sensor's initial exposure (clamped to what the frame allows)
//! gain_milli = 1000      # native: the sensor's initial analogue gain (1000 is 1.0x)
//! # force = "native"
//!
//! [camera."/dev/video2"]
//! width = 640
//! height = 480
//! format = "YUYV"        # V4L2 and libcamera: the pixel format's four-character code
//! fps_milli = 30000
//! buffers = 8            # V4L2 and libcamera: buffers requested (V4L2 default: 8)
//! hardware_reserve = 4   # optional: pool buffers the camera keeps to stream (default: half, min 2);
//!                        # all readers together may hold buffers - hardware_reserve - 1 frames older than the newest
//!
//! # reopen_when_silent = false # a camera that may send no frame for seconds by design (an
//!                        # external trigger): it is not reopened for it
//!
//! # A processed stream beside the raw one (see `isp`). Absent or "none": raw only.
//! [camera."lemnos:sensor1"]
//! isp = "auto"           # auto | pisp | gpu | soft | none
//! isp_format = "NV12"    # output 0's format (default NV12)
//! isp_size = "1280x800"  # output 0's size (default: the raw frame's)
//! isp_second = "NV12:640x0"     # output 1, published too (default: none published): <fmt>:<W>x<H>,
//!                               # <fmt>:<W>x0 (fit width <= W keeping raw aspect, even-rounded,
//!                               # never upscaling), or <fmt>:half (exact half of raw); the outputs
//!                               # of one ISP job share the entry id (the raw frame's): pair by it.
//!                               # Output 1 is published before output 0 so paired consumers never
//!                               # wait. isp_second on the soft route delays isp0 by output 1's
//!                               # time; it is for consumers that want a second stream, not for
//!                               # pyramids.
//! isp_rotation = 0       # the processed pictures turned clockwise: 0, 90, 180 or 270 (default 0);
//!                               # a turn is one counted pass per picture, NV12, I420 or GREY
//! isp_temporal_denoise = true   # the back end's temporal denoise, when the tuning has
//!                               # [denoise.tdn] and the camera has the back end to itself
//!                               # (default true)
//! isp_refusals = 3       # auto: back-end refusals in a row that switch to the soft ISP
//! isp_retry_start_ms = 250      # auto: the first wait before the back end is tried again
//! isp_retry_cap_ms = 5000       # auto: the longest wait between tries (at most 10000)
//! aaa = true             # the 3A loop on the processed stream (default false; needs isp)
//! tuning = "<sensor>.toml"      # the tuning file it asks for (default: the generic one)
//! aaa_stats_every = 4    # the loop's statistics on one frame in this many (1..=30, default 4)
//! aaa_stats_rows = 4     # ... counted on one quad row in this many (1..=8, default 4)
//! phase_lock = true      # `phase` may put the frames on a time grid (default false; native)
//! ```
//!
//! Native cameras: `width` and `height` are the smallest mode that is acceptable, and `format` and
//! `bit_depth` pick the mode when they are set (only modes with that format or depth are
//! candidates). With neither set, the highest bit depth that reaches `fps_milli` is taken, and a
//! lower depth only when the rate needs it. A rate above the chosen mode's ceiling (its shortest
//! frame) is answered with the ceiling. The status line says which mode, and why (`mode_reason`).
//! An exposure the chosen mode's frame cannot hold (its shortest frame less the sensor's margin) is
//! moved to that ceiling by the sensor, which reports it, and the status says so (`exposure_clamp`);
//! the frame rate keeps its priority, so a frame is never lengthened for an exposure. A control request past the limit is
//! answered `ok` with the value applied (see `frame` and `list`), not refused.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use serde::Deserialize;
#[cfg(not(feature = "aaa"))]
#[path = "../../../algo/tuning/src/toml_lite.rs"]
mod toml_lite;
#[cfg(feature = "aaa")]
use styx_tuning::toml_lite;
use styx_native_run::{Backoff, BackoffError};
use styx_select::{Backend, Selected};

pub use crate::replay_device::ReplayDevice;

/// The backend a camera may be forced to, as the config names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Force {
    Native,
    Libcamera,
    V4l2,
}

impl Force {
    /// The backend this names.
    pub const fn backend(self) -> Backend {
        match self {
            Force::Native => Backend::Native,
            Force::Libcamera => Backend::Libcamera,
            Force::V4l2 => Backend::V4l2,
        }
    }
}

/// Which backends' listers a scan runs ([`Config::listed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ListedBackends {
    pub native: bool,
    pub libcamera: bool,
    pub v4l2: bool,
}

impl ListedBackends {
    fn add(&mut self, backend: Force) {
        match backend {
            Force::Native => self.native = true,
            Force::Libcamera => self.libcamera = true,
            Force::V4l2 => self.v4l2 = true,
        }
    }
}

/// The longest `label`, in bytes.
pub const LABEL_MAX: usize = 64;

/// One camera's requested settings. Every field is optional.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraConfig {
    /// Forces this camera's backend. Wins over the global `force`.
    #[serde(default)]
    pub force: Option<Force>,
    /// Requested width in pixels. Native: the mode must be at least this wide (0 accepts any).
    #[serde(default)]
    pub width: Option<u32>,
    /// Requested height in pixels. Native: the mode must be at least this tall (0 accepts any).
    #[serde(default)]
    pub height: Option<u32>,
    /// Requested pixel format's four-character code. V4L2 and libcamera: the format. Native: the
    /// format the sensor mode must have (`pRAA` for 10-bit RGGB, `RGGB` for 8-bit).
    #[serde(default)]
    pub format: Option<String>,
    /// Native: the bit depth the sensor mode must have. Absent: the choice rule decides.
    #[serde(default)]
    pub bit_depth: Option<u8>,
    /// Requested frame rate in thousandths of a frame per second, passed as given.
    #[serde(default)]
    pub fps_milli: Option<u32>,
    /// Native: the sensor's initial exposure in microseconds.
    #[serde(default)]
    pub exposure_us: Option<u32>,
    /// Native: the sensor's initial analogue gain in thousandths (1000 is 1.0x).
    #[serde(default)]
    pub gain_milli: Option<u32>,
    /// V4L2 and libcamera: buffers requested from the driver.
    #[serde(default)]
    pub buffers: Option<u32>,
    /// Buffers of the camera's pool the camera keeps for itself to stream (default: half the pool's
    /// buffers, at least 2, at most the pool's size). Frames the ring holds, in its window and held
    /// by readers, never take more than `buffers - hardware_reserve` of the pool, so the camera
    /// always has this many free. In plain words: all readers TOGETHER may hold up to `buffers -
    /// hardware_reserve - 1` frames older than the newest (a frame another reader has in hand counts
    /// too); past that the reader holding the oldest frame is cut off with a consumer fault. A lone
    /// reader may hold all of them. The ring's window of recent frames for late readers shrinks to
    /// make room and grows back when the holds are released.
    #[serde(default)]
    pub hardware_reserve: Option<u32>,
    /// Whether a camera that streams and sends no frame for 3 seconds (or ten frame periods) is
    /// opened again (default true). False for one that is silent by design: an external trigger.
    #[serde(default)]
    pub reopen_when_silent: Option<bool>,
    /// Which ISP makes a processed stream beside the raw one: `auto` (the PiSP back end when the
    /// camera's chain has one that takes the geometry, else the GPU compute ISP when built with
    /// `gpu-isp` and a hardware Vulkan device is available, else the soft ISP; refusals switch to
    /// the soft ISP and the back end is tried again), `pisp` (the back end or no processed stream),
    /// `gpu` (the Vulkan compute ISP via `styx-gpu`, falling back to the soft ISP if unavailable),
    /// `soft`, or `none` (the default: raw only).
    #[serde(default)]
    pub isp: Option<IspMode>,
    /// Output 0's format (default `NV12`).
    #[serde(default)]
    pub isp_format: Option<String>,
    /// Output 0's size, `<width>x<height>` (default: the raw frame's).
    #[serde(default)]
    pub isp_size: Option<String>,
    /// Output 1, `<format>:<width>x<height>`, `<format>:<width>x0`, or `<format>:half`, published
    /// on its own socket before output 0 for each frame (so paired consumers never wait). Default:
    /// none.
    ///
    /// isp_second on the soft route delays isp0 by output 1's time; it is for consumers that want
    /// a second stream, not for pyramids.
    #[serde(default)]
    pub isp_second: Option<String>,
    /// The processed pictures turned clockwise, in degrees: 0, 90, 180 or 270 (default 0). Every
    /// processed socket and the preview carry the turned picture; a quarter turn swaps width and
    /// height. A turn is one pass per picture, counted (`styx-service: rotate`), for NV12, I420
    /// and GREY outputs. Changed at run time by the `rotation` control.
    #[serde(default)]
    pub isp_rotation: Option<u32>,
    /// The PiSP back end's temporal denoise (default true): each frame's noise averaged with the
    /// frames before it, scaled by their exposure ratio, which cuts the grain of a high gain. It
    /// runs when the tuning has `[denoise.tdn]`, the back end makes the frames and no other camera
    /// shares that back end (one average would mix them); otherwise `isp_left_out` says why. The
    /// 3A loop sets spatial denoise to match. The soft ISP has none.
    #[serde(default)]
    pub isp_temporal_denoise: Option<bool>,
    /// `auto`: back-end refusals in a row that switch the camera to the soft ISP (default 3).
    #[serde(default)]
    pub isp_refusals: Option<u32>,
    /// `auto`: the first wait before the back end is tried again, in ms (default 250).
    #[serde(default)]
    pub isp_retry_start_ms: Option<u64>,
    /// `auto`: the longest wait between tries, in ms (default 5000, at most 10000).
    #[serde(default)]
    pub isp_retry_cap_ms: Option<u64>,
    /// Runs the 3A loop on the processed stream (needs `isp`; a native camera): auto exposure,
    /// auto white balance and flicker avoidance, each on, off or manual at run time (default
    /// false: exposure and gain stay as set, and the ISP runs neutral settings).
    #[serde(default)]
    pub aaa: Option<bool>,
    /// The tuning file the 3A loop asks for, by file name (a `.json` name looks for the `.toml` of
    /// the same stem first). Searched in `tuning_dirs`, then the system's directories (see
    /// `tuning_dirs`); absent or not found, the generic tuning, then styx-aaa's defaults.
    #[serde(default)]
    pub tuning: Option<String>,
    /// The 3A loop's statistics are taken on one frame in this many, and the loop steps on
    /// those frames (1..=30, default [`StatsSampling::DEFAULT_EVERY`]). The tunings' speeds are
    /// per step, as made for about 30 steps a second.
    #[serde(default)]
    pub aaa_stats_every: Option<u32>,
    /// The statistics are counted on one quad row in this many (1..=8, default
    /// [`StatsSampling::DEFAULT_ROWS`]; fewer where the frame has too few rows for every zone).
    #[serde(default)]
    pub aaa_stats_rows: Option<u32>,
    /// Lets the control socket's `phase` put this camera's frames on a time grid (two boards'
    /// stereo): single frames are lengthened or shortened by whole lines until each frame's
    /// exposure middle falls on the grid. A native camera only. Default false: `phase` is refused
    /// and the camera runs at its own phase.
    #[serde(default)]
    pub phase_lock: Option<bool>,
    /// A recording (`.styxrec`) served as this camera instead of a device: its frames, paced to
    /// their recorded spacing and stamped on the readers' `CLOCK_MONOTONIC` from when it opens,
    /// with ids from 0. A folder of JPEG images is an MJPEG camera, each image one `MJPG` frame;
    /// any other folder is a folder of PNG images (the `replay-png` feature). Either gives one
    /// frame each in file-name order at `fps_milli` (30 a second without it). Controls are refused
    /// unless `replay_device` declares them. The end of the recording stops the camera (a manual
    /// `start` plays it again), or with `replay_repeat` it plays again at once, its ids and times
    /// carrying on: pass `k` of a recording of `N` ids starts at id `k·N` (`list` gives `N` as
    /// `replay_frames`, see `crate::replay`). A path that does not exist on disk is omitted from
    /// `list` until it appears on disk, unless the camera is explicitly listed in `cameras`. A
    /// present file or explicitly listed path that cannot be read is a failure like any camera's:
    /// retried with the backoff. Needs the `replay` feature; without it the config is refused.
    #[serde(default)]
    pub replay: Option<PathBuf>,
    /// With `replay`: play the recording again at its end, without a gap (default false).
    #[serde(default)]
    pub replay_repeat: Option<bool>,
    /// A name for people, shown as `label` in `list` (e.g. "replay: mapping walk-through", so a
    /// client shows a recording as one). At most [`LABEL_MAX`] bytes, without `=` or control
    /// characters. Any camera may have one.
    #[serde(default)]
    pub label: Option<String>,
    /// This camera's `close_unread_after_ms`, over the service's: 0 keeps it running unread.
    #[serde(default)]
    pub close_unread_after_ms: Option<u64>,
    /// With `replay`: the device the recording stands in for (`[camera.<id>.replay_device]`, see
    /// [`ReplayDevice`]): the modes and controls it answers with. Absent: it has neither, and a
    /// set or a switch is refused.
    #[serde(default)]
    pub replay_device: Option<ReplayDevice>,
    /// A small JPEG preview of the camera's stream as an Orion topic, for a viewer on the board or
    /// a PC (`[camera.<id>.preview]`, see [`PreviewSettings`]). Shows the processed ISP output when
    /// `isp` is set, or the raw stream (`YUYV`, `NV12`, `I420`, `GREY`, `MJPG`) when `isp` is
    /// absent or `"none"`. Needs the `preview` feature; without the feature it is refused by name.
    #[serde(default)]
    pub preview: Option<PreviewSettings>,
}

/// `[camera.<id>.preview]` or `[default_preview]`: the camera's frames, scaled down and encoded as
/// baseline JPEG (or wrapped directly when already `MJPG`) at a capped rate, one per sample of an
/// Orion topic (a header with the frame's size, time, sequence, dropped count, delivered rate,
/// exposure and gain, then the JPEG). Nothing is encoded while the topic has no subscribers. Every
/// key is optional.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewSettings {
    /// Set to `false` on a per-camera `[camera.<id>.preview]` to opt that camera out of
    /// `[default_preview]`. Default `true`.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Previews per second at most, in thousandths (1..=120000, default 2000).
    #[serde(default)]
    pub fps_milli: Option<u32>,
    /// The JPEG's width at most: a wider frame is averaged down by a whole factor (16..=1920,
    /// default 640).
    #[serde(default)]
    pub max_width: Option<u32>,
    /// JPEG quality (1..=100, default 60). A JPEG over `max_bytes` lowers it by 10 for the next,
    /// down to 20.
    #[serde(default)]
    pub quality: Option<u8>,
    /// The largest JPEG in bytes (1024..=98304, default 65536): an off-board viewer's queue is
    /// 128 KiB.
    #[serde(default)]
    pub max_bytes: Option<u32>,
    /// The processed output shown, 0 or 1 (default 0). Its format must be NV12, I420 or GREY.
    #[serde(default)]
    pub output: Option<u8>,
    /// The topic's name (default `styx.<camera id>.preview`): 1 to 63 of `A-Z a-z 0-9 . _ - :`.
    #[serde(default)]
    pub topic: Option<String>,
    /// The comm core's address (default Orion's own: `/run/orion/orion.sock`): a socket path,
    /// `unix:<path>` or `orion+tcp://host[:port]`.
    #[serde(default)]
    pub orion: Option<String>,
}

/// A camera's preview, its defaults filled in and its ranges checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewPlan {
    pub fps_milli: u32,
    pub max_width: u32,
    pub quality: u8,
    pub max_bytes: u32,
    pub output: usize,
    pub topic: String,
    pub orion: Option<String>,
}

impl PreviewPlan {
    pub const DEFAULT_FPS_MILLI: u32 = 2_000;
    pub const MAX_FPS_MILLI: u32 = 120_000;
    pub const MIN_WIDTH: u32 = 16;
    pub const DEFAULT_WIDTH: u32 = 640;
    pub const MAX_WIDTH: u32 = 1920;
    pub const MIN_QUALITY: u8 = 1;
    pub const DEFAULT_QUALITY: u8 = 60;
    pub const MAX_QUALITY: u8 = 100;
    pub const DEFAULT_BYTES: u32 = 65_536;
    pub const MAX_BYTES: u32 = 98_304;
}

/// How often and how densely the 3A loop's statistics are counted (`aaa_stats_every`,
/// `aaa_stats_rows`): their cost against how soon the loop follows the light.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatsSampling {
    /// One frame in this many.
    pub every: u32,
    /// One quad row in this many.
    pub rows: u32,
}

impl StatsSampling {
    /// At 120 frames a second, 30 statistics a second: the rate the tunings' speeds are made for.
    pub const DEFAULT_EVERY: u32 = 4;
    /// Every 4th quad row (every other quad of it on the back end's route): about 31 quads in
    /// each of 32x32 zones at 1280x800, above the tunings' 16 a zone needs.
    pub const DEFAULT_ROWS: u32 = 4;
}

impl Default for StatsSampling {
    fn default() -> Self {
        Self {
            every: Self::DEFAULT_EVERY,
            rows: Self::DEFAULT_ROWS,
        }
    }
}

/// Which ISP makes a camera's processed stream (`isp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IspMode {
    /// Raw only.
    #[default]
    None,
    /// The PiSP back end when the chain has one, else the GPU compute ISP (with `gpu-isp` and a
    /// suitable hardware Vulkan device), else the soft ISP; see [`CameraConfig::isp`].
    Auto,
    /// The PiSP back end or nothing.
    Pisp,
    /// Rockchip inline hardware ISP (`styx-rkisp`, feature `rkisp`).
    Rkisp,
    /// Canaan K230 inline hardware ISP8000 (`styx-k230`, feature `k230`).
    K230,
    /// The Vulkan compute ISP (`styx-gpu`, feature `gpu-isp`), falling back automatically to the
    /// NEON soft ISP if unavailable at runtime or disabled in this build.
    Gpu,
    /// The soft ISP.
    Soft,
}

impl IspMode {
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Auto => "auto",
            Self::Pisp => "pisp",
            Self::Rkisp => "rkisp",
            Self::K230 => "k230",
            Self::Gpu => "gpu",
            Self::Soft => "soft",
        }
    }
}

/// One ISP output as the config names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IspOutputSpec {
    pub code: styx_format::FourCc,
    /// For output 0, `None` means the raw frame's size. For output 1, `None` means exact half of
    /// the raw frame (`<fmt>:half`), and `Some((w, 0))` fits width `<= w` preserving aspect ratio
    /// with even rounding and no upscaling (`<fmt>:<W>x0`).
    pub size: Option<(u32, u32)>,
}

impl IspOutputSpec {
    /// Formats this spec as output 1 (`<fmt>:half` when `size` is `None`, `<fmt>:<W>x<H>` or
    /// `<fmt>:<W>x0` otherwise).
    pub(crate) fn display_second(&self) -> String {
        match self.size {
            Some((w, h)) => format!("{}:{w}x{h}", self.code),
            None => format!("{}:half", self.code),
        }
    }
}

/// A camera's processed outputs: output 0, and output 1 when it is published. The config's
/// (`isp_format`, `isp_size`, `isp_second`), or the ones set at run time (`isp` on the control
/// socket).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IspOutputs {
    pub output0: IspOutputSpec,
    pub output1: Option<IspOutputSpec>,
    /// The pictures turned clockwise (see [`CameraConfig::isp_rotation`]).
    pub rotation: crate::turn::Rotation,
}

impl std::fmt::Display for IspOutputSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.size {
            Some((w, h)) => write!(f, "{}:{w}x{h}", self.code),
            None => write!(f, "{}:raw", self.code),
        }
    }
}

impl std::fmt::Display for IspOutputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "output0={}", self.output0)?;
        match self.output1 {
            Some(o) => write!(f, " output1={}", o.display_second())?,
            None => f.write_str(" output1=off")?,
        }
        match self.rotation {
            crate::turn::Rotation::R0 => Ok(()),
            r => write!(f, " rotation={r}"),
        }
    }
}

impl IspPlan {
    /// The outputs this plan makes.
    pub fn outputs(&self) -> IspOutputs {
        IspOutputs {
            output0: self.output0,
            output1: self.output1,
            rotation: self.rotation,
        }
    }

    /// This plan with `outputs` in place of its own.
    #[must_use]
    pub fn with_outputs(self, outputs: IspOutputs) -> Self {
        Self {
            output0: outputs.output0,
            output1: outputs.output1,
            rotation: outputs.rotation,
            ..self
        }
    }
}

/// A camera's processed stream, checked: the outputs and the switch policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IspPlan {
    pub mode: IspMode,
    pub output0: IspOutputSpec,
    pub output1: Option<IspOutputSpec>,
    /// The pictures turned clockwise.
    pub rotation: crate::turn::Rotation,
    pub policy: crate::isp_switch::SwitchPolicy,
    /// The 3A loop's statistics.
    pub stats: StatsSampling,
}

fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// Parses output 1's size part: `"half"` (`None`), `"<W>x0"` with `W >= 2` (width-capped
/// aspect-preserving, no upscaling), or `"<W>x<H>"` with `W > 0 && H > 0`.
pub(crate) fn parse_second_size(text: &str) -> Option<Option<(u32, u32)>> {
    let text = text.trim();
    if text == "half" {
        return Some(None);
    }
    let (w, h) = text.split_once('x')?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    if w > 0 && h > 0 {
        Some(Some((w, h)))
    } else if w >= 2 && h == 0 {
        Some(Some((w, 0)))
    } else {
        None
    }
}

impl CameraConfig {
    /// Why this camera's `label` cannot be used, if it cannot: empty, too long, or holding `=`
    /// or a control character (it is written into `list` as it is).
    pub fn check_label(&self) -> Result<(), String> {
        let Some(label) = &self.label else {
            return Ok(());
        };
        if label.trim().is_empty() {
            return Err("label is empty".to_string());
        }
        if label.len() > LABEL_MAX {
            return Err(format!(
                "label is {} bytes, at most {LABEL_MAX}",
                label.len()
            ));
        }
        if label.contains('=') || label.chars().any(char::is_control) {
            return Err("label holds `=` or a control character".to_string());
        }
        Ok(())
    }

    /// Why this camera's `replay` keys cannot be used, if they cannot: `replay_repeat` without
    /// `replay`, a `replay_device` without it or that no camera could be, `replay` with `force` (a recording has no backend), or `replay` in a build
    /// without the `replay` feature.
    pub fn check_replay(&self) -> Result<(), String> {
        match (&self.replay, self.replay_repeat) {
            (None, Some(_)) => Err("replay_repeat needs replay".to_string()),
            (None, None) if self.replay_device.is_some() => {
                Err("replay_device needs replay".to_string())
            }
            (None, None) => Ok(()),
            (Some(_), _) if self.force.is_some() => {
                Err("replay serves a recording, not a backend's camera: drop force".to_string())
            }
            (Some(_), _) if !cfg!(feature = "replay") => {
                Err("replay needs a styx-service built with its `replay` feature".to_string())
            }
            (Some(_), _) => self
                .replay_device
                .as_ref()
                .map_or(Ok(()), |device| device.controls_info().map(drop))
                .map_err(|why| format!("replay_device: {why}")),
        }
    }

    /// The preview camera `camera` asks for, `None` for none, or why its keys cannot be used (by
    /// key name).
    pub fn preview_plan(&self, camera: &str) -> Result<Option<PreviewPlan>, String> {
        let Some(p) = &self.preview else {
            return Ok(None);
        };
        if p.enabled == Some(false) {
            return Ok(None);
        }
        if !cfg!(feature = "preview") {
            return Err(
                "preview needs a styx-service built with its `preview` feature".to_string(),
            );
        }
        let ranged =
            |key: &str, value: Option<u32>, default: u32, range: std::ops::RangeInclusive<u32>| {
                let value = value.unwrap_or(default);
                if range.contains(&value) {
                    Ok(value)
                } else {
                    Err(format!(
                        "preview.{key} = {value}: must be {} to {}",
                        range.start(),
                        range.end()
                    ))
                }
            };
        let fps_milli = ranged(
            "fps_milli",
            p.fps_milli,
            PreviewPlan::DEFAULT_FPS_MILLI,
            1..=PreviewPlan::MAX_FPS_MILLI,
        )?;
        let max_width = ranged(
            "max_width",
            p.max_width,
            PreviewPlan::DEFAULT_WIDTH,
            PreviewPlan::MIN_WIDTH..=PreviewPlan::MAX_WIDTH,
        )?;
        let quality = ranged(
            "quality",
            p.quality.map(u32::from),
            u32::from(PreviewPlan::DEFAULT_QUALITY),
            u32::from(PreviewPlan::MIN_QUALITY)..=u32::from(PreviewPlan::MAX_QUALITY),
        )? as u8;
        let max_bytes = ranged(
            "max_bytes",
            p.max_bytes,
            PreviewPlan::DEFAULT_BYTES,
            1024..=PreviewPlan::MAX_BYTES,
        )?;
        let output = ranged("output", p.output.map(u32::from), 0, 0..=1)? as usize;
        if output == 1
            && (self.isp.unwrap_or_default() == IspMode::None || self.isp_second.is_none())
        {
            return Err("preview.output = 1: the camera has no isp_second".to_string());
        }
        let topic = p
            .topic
            .clone()
            .unwrap_or_else(|| format!("styx.{camera}.preview"));
        let name_ok = is_valid_preview_topic(&topic);
        if !name_ok {
            return Err(format!(
                "preview.topic {topic:?}: 1 to 63 of A-Z a-z 0-9 . _ - : (set preview.topic when the camera's id has other characters)"
            ));
        }
        #[cfg(feature = "preview")]
        if let Some(address) = &p.orion {
            match address.parse::<styx_preview::OrionAddress>() {
                Err(why) => return Err(format!("preview.orion {address:?}: {why}")),
                Ok(styx_preview::OrionAddress::Serial { .. }) => {
                    return Err(format!(
                        "preview.orion {address:?}: a serial link carries 8192 bytes a frame at \
                         most; use the comm core's socket or orion+tcp"
                    ));
                }
                Ok(_) => {}
            }
        }
        Ok(Some(PreviewPlan {
            fps_milli,
            max_width,
            quality,
            max_bytes,
            output,
            topic,
            orion: p.orion.clone(),
        }))
    }

    /// The processed stream this camera asks for, `None` for raw only, or why the keys cannot be
    /// used (by key name).
    pub fn isp_plan(&self) -> Result<Option<IspPlan>, String> {
        let mode = self.isp.unwrap_or_default();
        if mode == IspMode::None {
            if self.aaa == Some(true) {
                return Err("aaa: the 3A loop runs on a processed stream; set isp".to_string());
            }
            return Ok(None);
        }
        let code = |text: &str, key: &str| {
            text.parse::<styx_format::FourCc>()
                .map_err(|_| format!("{key}: {text:?} is not a four-character code"))
        };
        let output0 = IspOutputSpec {
            code: code(self.isp_format.as_deref().unwrap_or("NV12"), "isp_format")?,
            size: match &self.isp_size {
                Some(text) => Some(
                    parse_size(text)
                        .ok_or_else(|| format!("isp_size: {text:?} is not <width>x<height>"))?,
                ),
                None => None,
            },
        };
        let output1 = match &self.isp_second {
            Some(text) => {
                let bad_second = || {
                    format!(
                        "isp_second: {text:?} is not <format>:<width>x<height>, <format>:<width>x0 or <format>:half"
                    )
                };
                let (fmt, size) = text.split_once(':').ok_or_else(bad_second)?;
                Some(IspOutputSpec {
                    code: code(fmt, "isp_second")?,
                    size: parse_second_size(size).ok_or_else(bad_second)?,
                })
            }
            None => None,
        };
        let rotation = match self.isp_rotation {
            None => crate::turn::Rotation::R0,
            Some(d) => crate::turn::Rotation::from_degrees(d)
                .ok_or_else(|| format!("isp_rotation: {d} is not 0, 90, 180 or 270"))?,
        };
        let defaults = crate::isp_switch::SwitchPolicy::default();
        let ms = std::time::Duration::from_millis;
        let policy = crate::isp_switch::SwitchPolicy::new(
            self.isp_refusals.unwrap_or(defaults.refusals),
            self.isp_retry_start_ms.map_or(defaults.retry_start, ms),
            self.isp_retry_cap_ms.map_or(defaults.retry_cap, ms),
        )?;
        let within = |v: Option<u32>, default: u32, max: u32, key: &str| match v {
            None => Ok(default),
            Some(v) if (1..=max).contains(&v) => Ok(v),
            Some(v) => Err(format!("{key}: {v} is not within 1..={max}")),
        };
        let stats = StatsSampling {
            every: within(
                self.aaa_stats_every,
                StatsSampling::DEFAULT_EVERY,
                30,
                "aaa_stats_every",
            )?,
            rows: within(
                self.aaa_stats_rows,
                StatsSampling::DEFAULT_ROWS,
                8,
                "aaa_stats_rows",
            )?,
        };
        Ok(Some(IspPlan {
            mode,
            output0,
            output1,
            rotation,
            policy,
            stats,
        }))
    }
}

fn deserialize_id_or_name<'de, D, T>(
    deserializer: D,
    id: fn(u32) -> T,
    name: fn(String) -> T,
) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct IdOrName<T>(fn(u32) -> T, fn(String) -> T);
    impl<'de, T> serde::de::Visitor<'de> for IdOrName<T> {
        type Value = T;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a u32 id or name string")
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<T, E> {
            u32::try_from(v).map(self.0).map_err(|_| E::custom("id out of u32 range"))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<T, E> {
            u32::try_from(v).map(self.0).map_err(|_| E::custom("id out of u32 range"))
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<T, E> {
            Ok((self.1)(v.to_owned()))
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<T, E> {
            Ok((self.1)(v))
        }
    }
    deserializer.deserialize_any(IdOrName(id, name))
}

/// An account as the config names it: a uid, or a name looked up in `/etc/passwd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserSpec {
    Uid(u32),
    Name(String),
}

impl<'de> Deserialize<'de> for UserSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_id_or_name(deserializer, Self::Uid, Self::Name)
    }
}

/// A socket group as the config names it: a number (`socket_group = 1001`), or a name looked up
/// in `/etc/group` (`socket_group = "styx"`). A string of digits is a number too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupSpec {
    Gid(u32),
    Name(String),
}

impl<'de> Deserialize<'de> for GroupSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_id_or_name(deserializer, Self::Gid, Self::Name)
    }
}

/// Sorted map of camera id -> [`CameraConfig`] backed by `Vec`, avoiding
/// `BTreeMap<String, CameraConfig>` codegen bloat.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CameraMap(Vec<(String, CameraConfig)>);

impl CameraMap {
    /// Creates an empty map.
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    fn position(&self, key: &str) -> Result<usize, usize> {
        let mut i = 0;
        while i < self.0.len() {
            match self.0[i].0.as_str().cmp(key) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Equal => return Ok(i),
                std::cmp::Ordering::Greater => return Err(i),
            }
        }
        Err(i)
    }

    /// Returns the config for `key`.
    pub fn get(&self, key: &str) -> Option<&CameraConfig> {
        self.position(key).ok().map(|i| &self.0[i].1)
    }

    /// Inserts `key` -> `value`, replacing any previous entry.
    pub fn insert(&mut self, key: String, value: CameraConfig) -> Option<CameraConfig> {
        match self.position(&key) {
            Ok(i) => Some(std::mem::replace(&mut self.0[i].1, value)),
            Err(i) => {
                self.0.insert(i, (key, value));
                None
            }
        }
    }

    /// Iterates over `(&String, &CameraConfig)` in sorted key order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &CameraConfig)> + Clone {
        self.0.iter().map(|(k, v)| (k, v))
    }

    /// Iterates over camera ids in sorted order.
    pub fn keys(&self) -> impl Iterator<Item = &String> + Clone {
        self.0.iter().map(|(k, _)| k)
    }

    /// Iterates over configs in sorted key order.
    pub fn values(&self) -> impl Iterator<Item = &CameraConfig> + Clone {
        self.0.iter().map(|(_, v)| v)
    }
}

impl std::ops::Index<&str> for CameraMap {
    type Output = CameraConfig;

    fn index(&self, key: &str) -> &Self::Output {
        self.get(key).expect("no camera config for key")
    }
}

impl<'a> IntoIterator for &'a CameraMap {
    type Item = (&'a String, &'a CameraConfig);
    type IntoIter = std::iter::Map<
        std::slice::Iter<'a, (String, CameraConfig)>,
        fn(&'a (String, CameraConfig)) -> (&'a String, &'a CameraConfig),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter().map(|(k, v)| (k, v))
    }
}

impl<'de> Deserialize<'de> for CameraMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = CameraMap;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a camera map")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut map = CameraMap::new();
                while let Some((k, v)) = access.next_entry::<String, CameraConfig>()? {
                    map.insert(k, v);
                }
                Ok(map)
            }
        }

        deserializer.deserialize_map(Visitor)
    }
}

/// The whole config file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the sockets live.
    pub socket_dir: PathBuf,
    /// The control socket. The default is `<socket_dir>/control.sock`.
    #[serde(default)]
    pub control_socket: Option<PathBuf>,
    /// The group of every socket: a group name, or a numeric gid. Default: the service's own.
    #[serde(default)]
    pub socket_group: Option<GroupSpec>,
    /// The mode of every socket, in octal (for example "660"). Default: "660".
    #[serde(default)]
    pub socket_mode: Option<String>,
    /// The accounts that may change cameras over the control socket, besides root. Absent: whoever
    /// may connect.
    #[serde(default)]
    pub control_users: Option<Vec<UserSpec>>,
    /// The Lemnos daemon for native cameras.
    #[serde(default)]
    pub lemnos_socket: Option<PathBuf>,
    /// Forces every camera to one backend.
    #[serde(default)]
    pub force: Option<Force>,
    /// The backends whose cameras are listed (see [`Config::listed`]). Absent: chosen from
    /// `force` and `lemnos_socket`.
    #[serde(default)]
    pub backends: Option<Vec<Force>>,
    /// Virtual V4L2 nodes to use, by any of their names.
    #[serde(default)]
    pub virtual_nodes: Vec<String>,
    /// The cameras to serve, by any of their names. Empty serves every camera found.
    #[serde(default)]
    pub cameras: Vec<String>,
    /// Directories of tuning files for the 3A loop, searched in order before `STYX_TUNING_PATH`,
    /// `/etc/styx/tuning` and the bundled `/usr/share/styx/tuning`.
    #[serde(default)]
    pub tuning_dirs: Vec<PathBuf>,
    /// Where a record is kept of each camera that went silent, before it is reopened: one text
    /// file each, at most 64 files and 8 MiB in all, the oldest removed first. Absent: the
    /// journal alone.
    #[serde(default)]
    pub diagnostics_dir: Option<PathBuf>,
    /// How often the cameras are listed again, in milliseconds.
    #[serde(default = "default_scan_ms")]
    pub scan_ms: u64,
    /// The first retry wait, in milliseconds.
    #[serde(default = "default_backoff_first_ms")]
    pub backoff_first_ms: u64,
    /// The retry wait's cap, in milliseconds. Must be 5000 through 10000.
    #[serde(default = "default_backoff_cap_ms")]
    pub backoff_cap_ms: u64,
    /// Failures in a row after which a camera turns itself off. Absent: never.
    #[serde(default)]
    pub auto_off_after: Option<NonZeroU32>,
    /// Closes a camera nobody reads this many milliseconds after its last reader leaves, and opens
    /// it again when one comes (see [`Config::close_unread`]). Absent: cameras run unread.
    #[serde(default)]
    pub close_unread_after_ms: Option<u64>,
    /// Default Orion preview applied to every camera (including dynamically discovered USB/V4L2
    /// cameras) that does not configure its own `[camera.<id>.preview]`. Set `enabled = false` in
    /// a camera's own `[camera.<id>.preview]` to opt that camera out.
    #[serde(default)]
    pub default_preview: Option<PreviewSettings>,
    /// Per-camera settings, by camera id.
    #[serde(default)]
    pub camera: CameraMap,
}

fn is_valid_preview_topic(topic: &str) -> bool {
    !topic.is_empty()
        && topic.len() <= 63
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Builds a valid Orion preview topic `styx.<camera>.preview` for a dynamically discovered camera
/// inheriting `[default_preview]`, replacing any disallowed characters with `_` and truncating
/// with a short FNV-1a suffix if the result would exceed 63 bytes.
fn default_preview_topic(camera: &str) -> String {
    let direct = format!("styx.{camera}.preview");
    if is_valid_preview_topic(&direct) {
        return direct;
    }
    let clean: String = camera
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':') {
                b as char
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = clean.trim_matches('_');
    let base = if trimmed.is_empty() { "cam" } else { trimmed };
    let candidate = format!("styx.{base}.preview");
    if candidate.len() <= 63 {
        return candidate;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in camera.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    // "styx." (5) + prefix (41) + "-" (1) + 8 hex (8) + ".preview" (8) = 63 bytes.
    let prefix = &base[..base.len().min(41)];
    format!("styx.{prefix}-{:08x}.preview", hash as u32)
}

/// The shortest `close_unread_after_ms`: a reader that connects while the camera opens has at
/// least this long to attach before it is closed again.
pub const CLOSE_UNREAD_MIN_MS: u64 = 500;
/// The longest `close_unread_after_ms` (an hour).
pub const CLOSE_UNREAD_MAX_MS: u64 = 3_600_000;

fn default_scan_ms() -> u64 {
    2_000
}

fn default_backoff_first_ms() -> u64 {
    250
}

fn default_backoff_cap_ms() -> u64 {
    5_000
}

/// Why a config file could not be used.
#[derive(Debug)]
pub enum ConfigError {
    /// The file could not be read.
    Read(std::io::Error),
    /// The file is not valid TOML for this config, or names an unknown key.
    Parse(String),
    /// The backoff is not 5 to 10 seconds at the cap, or the first wait is zero.
    Backoff(BackoffError),
    /// A camera's format is not a four-character code.
    Format { camera: String, format: String },
    /// A socket setting (`socket_group`, `socket_mode` or `control_users`) cannot be used.
    Socket { key: &'static str, message: String },
    /// A camera's `isp` keys cannot be used.
    Isp { camera: String, message: String },
    /// A camera's `replay` keys cannot be used.
    Replay { camera: String, message: String },
    /// A camera's `label` cannot be shown.
    Label { camera: String, message: String },
    /// A camera's `preview` keys cannot be used.
    Preview { camera: String, message: String },
    /// A `close_unread_after_ms` is out of range (`camera` is `*` for the service's own).
    CloseUnread { camera: String, ms: u64 },
    /// `backends` names no backend.
    NoBackends,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Read(e) => write!(f, "reading the config: {e}"),
            ConfigError::Parse(e) => write!(f, "config: {e}"),
            ConfigError::Backoff(e) => write!(f, "config backoff: {e}"),
            ConfigError::Format { camera, format } => write!(
                f,
                "camera {camera}: format {format:?} is not a four-character code"
            ),
            ConfigError::Socket { key, message } => write!(f, "config {key}: {message}"),
            ConfigError::NoBackends => {
                write!(
                    f,
                    "config backends: names no backend, so no camera would be listed"
                )
            }
            ConfigError::CloseUnread { camera, ms } => write!(
                f,
                "camera {camera}: close_unread_after_ms = {ms}: must be {CLOSE_UNREAD_MIN_MS} \
                 through {CLOSE_UNREAD_MAX_MS}{}",
                if camera == "*" {
                    ""
                } else {
                    ", or 0 to keep it running"
                }
            ),
            ConfigError::Isp { camera, message }
            | ConfigError::Replay { camera, message }
            | ConfigError::Label { camera, message }
            | ConfigError::Preview { camera, message } => {
                write!(f, "camera {camera}: {message}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Reads and checks the config at `path`.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(ConfigError::Read)?;
        Self::parse(&text)
    }

    /// Parses and checks config text.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let json = toml_lite::toml_to_json(text).map_err(ConfigError::Parse)?;
        let config: Config =
            serde_json::from_str(&json).map_err(|e| ConfigError::Parse(e.to_string()))?;
        config.check()?;
        Ok(config)
    }

    /// Checks what parsing cannot: the backoff, the format codes, and the socket mode's syntax.
    /// The group is looked up when the service starts (see `access`).
    pub fn check(&self) -> Result<(), ConfigError> {
        self.backoff().map_err(ConfigError::Backoff)?;
        if let Some(ms) = self.close_unread_after_ms
            && !(CLOSE_UNREAD_MIN_MS..=CLOSE_UNREAD_MAX_MS).contains(&ms)
        {
            return Err(ConfigError::CloseUnread {
                camera: "*".to_string(),
                ms,
            });
        }
        for (camera, settings) in &self.camera {
            if let Some(ms) = settings.close_unread_after_ms
                && ms != 0
                && !(CLOSE_UNREAD_MIN_MS..=CLOSE_UNREAD_MAX_MS).contains(&ms)
            {
                return Err(ConfigError::CloseUnread {
                    camera: camera.clone(),
                    ms,
                });
            }
        }
        if self.backends.as_ref().is_some_and(Vec::is_empty) {
            return Err(ConfigError::NoBackends);
        }
        if let Some(mode) = &self.socket_mode {
            crate::access::parse_mode(mode).map_err(|message| ConfigError::Socket {
                key: "socket_mode",
                message,
            })?;
        }
        if let Some(default_preview) = &self.default_preview {
            if default_preview.topic.is_some() {
                return Err(ConfigError::Preview {
                    camera: "*".to_string(),
                    message: "default_preview.topic cannot be set: each camera needs its own topic"
                        .to_string(),
                });
            }
            let probe = CameraConfig {
                preview: Some(default_preview.clone()),
                ..CameraConfig::default()
            };
            probe
                .preview_plan("default")
                .map_err(|message| ConfigError::Preview {
                    camera: "*".to_string(),
                    message,
                })?;
        }
        for (camera, settings) in &self.camera {
            if let Some(format) = &settings.format
                && format.parse::<styx_format::FourCc>().is_err()
            {
                return Err(ConfigError::Format {
                    camera: camera.clone(),
                    format: format.clone(),
                });
            }
            settings.isp_plan().map_err(|message| ConfigError::Isp {
                camera: camera.clone(),
                message,
            })?;
            settings
                .check_replay()
                .map_err(|message| ConfigError::Replay {
                    camera: camera.clone(),
                    message,
                })?;
            settings
                .check_label()
                .map_err(|message| ConfigError::Label {
                    camera: camera.clone(),
                    message,
                })?;
            settings
                .preview_plan(camera)
                .map_err(|message| ConfigError::Preview {
                    camera: camera.clone(),
                    message,
                })?;
        }
        Ok(())
    }

    /// How long camera `settings` may go unread before it is closed: its own
    /// `close_unread_after_ms`, else the service's. `None` keeps it running unread.
    pub fn close_unread(&self, settings: &CameraConfig) -> Option<std::time::Duration> {
        settings
            .close_unread_after_ms
            .or(self.close_unread_after_ms)
            .filter(|&ms| ms > 0)
            .map(std::time::Duration::from_millis)
    }

    /// Effective per-camera settings for `id`: `[camera.<id>]` when present (otherwise defaults),
    /// inheriting `[default_preview]` (with an auto-sanitized topic name) when the camera does not
    /// define its own `[camera.<id>.preview]`.
    pub fn camera_settings(&self, id: &str) -> CameraConfig {
        let mut settings = self.camera.get(id).cloned().unwrap_or_default();
        if settings.preview.is_none()
            && let Some(default_preview) = &self.default_preview
            && default_preview.enabled != Some(false)
        {
            let mut inherited = default_preview.clone();
            inherited.topic = Some(default_preview_topic(id));
            settings.preview = Some(inherited);
        }
        settings
    }

    /// The name `camera` is served under: the one the config uses (its id first, then `cameras`,
    /// then a `[camera.<name>]`), or its id when the config does not name it.
    pub(crate) fn served_as<'a>(&'a self, camera: &'a Selected) -> &'a str {
        let mut names = self.cameras.iter().chain(self.camera.keys());
        if names.clone().any(|name| *name == camera.id) {
            return &camera.id;
        }
        names
            .find(|name| camera.is_named(name))
            .unwrap_or(&camera.id)
    }

    /// The backends whose listers run on a scan. `backends` when set; else the global `force`'s
    /// backend when set, else only native when `lemnos_socket` is set, else all three. A
    /// per-camera `force` adds its backend unless `backends` is set.
    pub fn listed(&self) -> ListedBackends {
        let mut listed = ListedBackends::default();
        if let Some(backends) = &self.backends {
            for &b in backends {
                listed.add(b);
            }
            return listed;
        }
        match (self.force, &self.lemnos_socket) {
            (Some(force), _) => listed.add(force),
            (None, Some(_)) => listed.add(Force::Native),
            (None, None) => {
                for b in [Force::Native, Force::Libcamera, Force::V4l2] {
                    listed.add(b);
                }
            }
        }
        for camera in self.camera.values() {
            if let Some(force) = camera.force {
                listed.add(force);
            }
        }
        listed
    }

    /// The retry backoff the config names.
    pub fn backoff(&self) -> Result<Backoff, BackoffError> {
        Backoff::new(
            std::time::Duration::from_millis(self.backoff_first_ms),
            std::time::Duration::from_millis(self.backoff_cap_ms),
        )
    }

    /// The control socket's path.
    pub fn control_socket(&self) -> PathBuf {
        self.control_socket
            .clone()
            .unwrap_or_else(|| self.socket_dir.join("control.sock"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listed_backends_follow_backends_then_force_then_the_lemnos_socket() {
        let parse = |text: &str| Config::parse(&format!("socket_dir = \"/run/styx\"\n{text}"));
        let listed = |text: &str| parse(text).expect("config").listed();
        let all = ListedBackends {
            native: true,
            libcamera: true,
            v4l2: true,
        };
        let native = ListedBackends {
            native: true,
            ..ListedBackends::default()
        };
        assert_eq!(listed(""), all);
        assert_eq!(listed("lemnos_socket = \"/run/lemnos.sock\"\n"), native);
        assert_eq!(listed("force = \"native\"\n"), native);
        assert_eq!(
            listed("lemnos_socket = \"/run/l.sock\"\nforce = \"v4l2\"\n"),
            ListedBackends {
                v4l2: true,
                ..ListedBackends::default()
            }
        );
        // A camera forced elsewhere adds its backend.
        assert_eq!(
            listed("lemnos_socket = \"/run/l.sock\"\n[camera.\"/dev/video2\"]\nforce = \"v4l2\"\n"),
            ListedBackends {
                native: true,
                v4l2: true,
                ..ListedBackends::default()
            }
        );
        // `backends` is exactly what is listed.
        assert_eq!(
            listed(
                "lemnos_socket = \"/run/l.sock\"\nbackends = [\"libcamera\"]\n[camera.x]\nforce = \"v4l2\"\n"
            ),
            ListedBackends {
                libcamera: true,
                ..ListedBackends::default()
            }
        );
        assert!(matches!(
            parse("backends = []\n"),
            Err(ConfigError::NoBackends)
        ));
    }

    #[test]
    fn a_minimal_config_takes_the_defaults() {
        let config = Config::parse("socket_dir = \"/tmp/x\"\n").expect("parses");
        assert_eq!(config.scan_ms, 2_000);
        assert_eq!(config.backoff_cap_ms, 5_000);
        assert_eq!(config.auto_off_after, None);
        assert_eq!(
            config.control_socket(),
            PathBuf::from("/tmp/x/control.sock")
        );
    }

    #[test]
    fn unknown_keys_and_bad_backoffs_are_refused() {
        assert!(Config::parse("socket_dir = \"/x\"\nbogus = 1\n").is_err());
        assert!(matches!(
            Config::parse("socket_dir = \"/x\"\nbackoff_cap_ms = 4000\n"),
            Err(ConfigError::Backoff(_))
        ));
        assert!(matches!(
            Config::parse("socket_dir = \"/x\"\n[camera.\"a\"]\nformat = \"TOOLONG\"\n"),
            Err(ConfigError::Format { .. })
        ));
    }

    #[test]
    fn preview_keys_are_checked_by_name() {
        let base = "socket_dir = \"/x\"\n[camera.c]\nisp = \"soft\"\n[camera.c.preview]\n";
        let parse = |keys: &str| Config::parse(&format!("{base}{keys}"));
        let refused = |keys: &str, needle: &str| {
            let result = parse(keys);
            assert!(
                matches!(&result, Err(ConfigError::Preview { message, .. }) if message.contains(needle)),
                "{keys:?}: {result:?}"
            );
        };
        if !cfg!(feature = "preview") {
            refused("", "feature");
            return;
        }
        let config = parse("").expect("the defaults");
        assert_eq!(
            config.camera["c"].preview_plan("c"),
            Ok(Some(PreviewPlan {
                fps_milli: 2_000,
                max_width: 640,
                quality: 60,
                max_bytes: 65_536,
                output: 0,
                topic: "styx.c.preview".to_string(),
                orion: None,
            }))
        );
        refused("fps_milli = 120001\n", "preview.fps_milli");
        refused("fps_milli = 0\n", "preview.fps_milli");
        refused("max_bytes = 98305\n", "preview.max_bytes");
        refused("quality = 0\n", "preview.quality");
        refused("max_width = 8\n", "preview.max_width");
        refused("output = 1\n", "isp_second");
        refused("topic = \"a/b\"\n", "preview.topic");
        refused("orion = \"nope://x\"\n", "preview.orion");
        refused("orion = \"serial:/dev/ttyACM0\"\n", "serial");
        assert!(parse("orion = \"orion+tcp://10.0.0.2\"\nfps_milli = 120000\n").is_ok());
        // A preview without isp previews the raw stream (e.g. V4L2 YUYV/MJPG); output = 1 still
        // needs isp_second.
        let raw = Config::parse("socket_dir = \"/x\"\n[camera.c]\n[camera.c.preview]\n")
            .expect("raw preview parses without isp");
        assert_eq!(
            raw.camera["c"]
                .preview_plan("c")
                .expect("plan")
                .expect("some")
                .topic,
            "styx.c.preview"
        );
        let raw_out1 =
            Config::parse("socket_dir = \"/x\"\n[camera.c]\n[camera.c.preview]\noutput = 1\n");
        assert!(
            matches!(&raw_out1, Err(ConfigError::Preview { message, .. }) if message.contains("isp_second")),
            "{raw_out1:?}"
        );
        // [default_preview] applies to dynamic cameras and sanitizes non-topic characters, while
        // per-camera `enabled = false` opts out and explicit `default_preview.topic` is refused.
        let def = Config::parse(
            "socket_dir = \"/x\"\n\
             [default_preview]\n\
             fps_milli = 15000\n\
             max_width = 640\n\
             [camera.off.preview]\n\
             enabled = false\n",
        )
        .expect("default_preview parses");
        let usb_plan = def
            .camera_settings("usb:xhci-hcd.0-1")
            .preview_plan("usb:xhci-hcd.0-1")
            .expect("usb plan")
            .expect("inherited");
        assert_eq!(usb_plan.topic, "styx.usb:xhci-hcd.0-1.preview");
        assert_eq!(usb_plan.fps_milli, 15_000);
        let dev_plan = def
            .camera_settings("/dev/video2")
            .preview_plan("/dev/video2")
            .expect("dev plan")
            .expect("inherited");
        assert_eq!(dev_plan.topic, "styx.dev_video2.preview");
        assert_eq!(def.camera_settings("off").preview_plan("off"), Ok(None));
        let bad_def = Config::parse(
            "socket_dir = \"/x\"\n[default_preview]\ntopic = \"styx.shared.preview\"\n",
        );
        assert!(
            matches!(&bad_def, Err(ConfigError::Preview { .. })),
            "{bad_def:?}"
        );
        // A camera id with characters a topic cannot have needs its own topic name.
        let odd = Config::parse(
            "socket_dir = \"/x\"\n[camera.\"cam 0\"]\nisp = \"soft\"\n[camera.\"cam 0\".preview]\n",
        );
        assert!(matches!(&odd, Err(ConfigError::Preview { .. })), "{odd:?}");
    }

    #[test]
    fn replay_keys_are_checked() {
        let replay = Config::parse("socket_dir = \"/x\"\n[camera.r]\nreplay = \"/x/r.styxrec\"\n");
        if cfg!(feature = "replay") {
            let config = replay.expect("parses with the feature");
            assert_eq!(
                config.camera["r"].replay.as_deref(),
                Some(Path::new("/x/r.styxrec"))
            );
        } else {
            assert!(
                matches!(&replay, Err(ConfigError::Replay { message, .. }) if message.contains("feature")),
                "{replay:?}"
            );
        }
        assert!(matches!(
            Config::parse("socket_dir = \"/x\"\n[camera.r]\nreplay_repeat = true\n"),
            Err(ConfigError::Replay { .. })
        ));
        assert!(matches!(
            Config::parse(
                "socket_dir = \"/x\"\n[camera.r]\nreplay = \"/x/r.styxrec\"\nforce = \"v4l2\"\n"
            ),
            Err(ConfigError::Replay { .. })
        ));
    }

    #[test]
    fn a_label_is_a_short_line_of_text() {
        let config = Config::parse("socket_dir = \"/x\"\n[camera.r]\nlabel = \"replay: a walk\"\n")
            .expect("a label parses");
        assert_eq!(config.camera["r"].label.as_deref(), Some("replay: a walk"));
        let too_long = format!(
            "socket_dir = \"/x\"\n[camera.r]\nlabel = \"{}\"\n",
            "a".repeat(65)
        );
        for bad in [
            "socket_dir = \"/x\"\n[camera.r]\nlabel = \"a=b\"\n",
            "socket_dir = \"/x\"\n[camera.r]\nlabel = \"two\\nlines\"\n",
            "socket_dir = \"/x\"\n[camera.r]\nlabel = \" \"\n",
            too_long.as_str(),
        ] {
            assert!(
                matches!(Config::parse(bad), Err(ConfigError::Label { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_camera_closes_unread_after_the_services_time_or_its_own() {
        use std::time::Duration;
        let config = Config::parse(
            "socket_dir = \"/x\"\nclose_unread_after_ms = 5000\n[camera.a]\n\
             [camera.b]\nclose_unread_after_ms = 0\n[camera.c]\nclose_unread_after_ms = 800\n",
        )
        .expect("parses");
        let after = |id: &str| config.close_unread(&config.camera_settings(id));
        assert_eq!(after("a"), Some(Duration::from_millis(5000)));
        assert_eq!(after("b"), None, "0 keeps it running");
        assert_eq!(after("c"), Some(Duration::from_millis(800)));
        assert_eq!(after("unnamed"), Some(Duration::from_millis(5000)));
        let plain = Config::parse("socket_dir = \"/x\"\n").expect("parses");
        assert_eq!(plain.close_unread(&plain.camera_settings("a")), None);
        for bad in [
            "socket_dir = \"/x\"\nclose_unread_after_ms = 0\n",
            "socket_dir = \"/x\"\nclose_unread_after_ms = 499\n",
            "socket_dir = \"/x\"\nclose_unread_after_ms = 3600001\n",
            "socket_dir = \"/x\"\n[camera.a]\nclose_unread_after_ms = 100\n",
        ] {
            assert!(
                matches!(Config::parse(bad), Err(ConfigError::CloseUnread { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn per_camera_settings_parse() {
        let config = Config::parse(
            "socket_dir = \"/x\"\nforce = \"v4l2\"\n[camera.\"lemnos:cam0\"]\nforce = \"native\"\nwidth = 320\nfps_milli = 60000\n",
        )
        .expect("parses");
        let cam = &config.camera["lemnos:cam0"];
        assert_eq!(cam.force, Some(Force::Native));
        assert_eq!(cam.width, Some(320));
        assert_eq!(cam.fps_milli, Some(60_000));
        assert_eq!(config.force, Some(Force::V4l2));
    }

    #[test]
    fn isp_keys_parse_to_a_plan_and_bad_ones_are_refused_by_name() {
        let config = Config::parse(
            "socket_dir = \"/x\"\n[camera.\"a\"]\nisp = \"auto\"\nisp_size = \"320x40\"\nisp_second = \"RGB3:160x20\"\nisp_refusals = 2\nisp_retry_start_ms = 50\nisp_retry_cap_ms = 400\n",
        )
        .expect("parses");
        let plan = config.camera["a"]
            .isp_plan()
            .expect("valid")
            .expect("a plan");
        assert_eq!(plan.mode, IspMode::Auto);
        assert_eq!(plan.output0.code, styx_format::FourCc::NV12);
        assert_eq!(plan.output0.size, Some((320, 40)));
        assert_eq!(
            plan.output1,
            Some(IspOutputSpec {
                code: styx_format::FourCc::RGB3,
                size: Some((160, 20))
            })
        );
        assert_eq!(plan.policy.refusals, 2);
        assert_eq!(
            plan.stats,
            StatsSampling { every: 4, rows: 4 },
            "the default sampling"
        );
        let sampled = Config::parse(
            "socket_dir = \"/x\"\n[camera.\"a\"]\nisp = \"soft\"\naaa_stats_every = 1\naaa_stats_rows = 8\n",
        )
        .expect("parses");
        assert_eq!(
            sampled.camera["a"]
                .isp_plan()
                .expect("valid")
                .expect("a plan")
                .stats,
            StatsSampling { every: 1, rows: 8 }
        );
        assert_eq!(
            Config::parse("socket_dir = \"/x\"\n[camera.\"a\"]\n")
                .expect("parses")
                .camera["a"]
                .isp_plan(),
            Ok(None),
            "absent is none: raw only"
        );
        for (keys, named) in [
            ("isp = \"auto\"\nisp_size = \"320\"\n", "isp_size"),
            ("isp = \"soft\"\nisp_second = \"NV12\"\n", "isp_second"),
            (
                "isp = \"auto\"\nisp_second = \"NV12:0x400\"\n",
                "isp_second",
            ),
            ("isp = \"auto\"\nisp_second = \"NV12:0x0\"\n", "isp_second"),
            ("isp = \"auto\"\nisp_second = \"NV12:1x0\"\n", "isp_second"),
            (
                "isp = \"auto\"\nisp_retry_cap_ms = 20000\n",
                "isp_retry_cap_ms",
            ),
            ("isp = \"auto\"\nisp_refusals = 0\n", "isp_refusals"),
            ("isp = \"soft\"\naaa_stats_every = 0\n", "aaa_stats_every"),
            ("isp = \"soft\"\naaa_stats_every = 31\n", "aaa_stats_every"),
            ("isp = \"soft\"\naaa_stats_rows = 9\n", "aaa_stats_rows"),
        ] {
            let err = Config::parse(&format!("socket_dir = \"/x\"\n[camera.\"a\"]\n{keys}"))
                .expect_err(keys);
            assert!(err.to_string().contains(named), "{err}");
        }
        let gpu = Config::parse("socket_dir = \"/x\"\n[camera.\"a\"]\nisp = \"gpu\"\n")
            .expect("gpu parses");
        assert_eq!(
            gpu.camera["a"].isp_plan().expect("valid").expect("plan").mode,
            IspMode::Gpu
        );
        for (raw, want) in [("rkisp", IspMode::Rkisp), ("k230", IspMode::K230)] {
            let parsed = Config::parse(&format!(
                "socket_dir = \"/x\"\n[camera.\"a\"]\nisp = \"{raw}\"\n"
            ))
            .expect("inline isp mode parses");
            assert_eq!(
                parsed.camera["a"].isp_plan().expect("valid").expect("plan").mode,
                want
            );
            assert_eq!(want.name(), raw);
        }
        assert!(Config::parse("socket_dir = \"/x\"\n[camera.\"a\"]\nisp = \"bogus\"\n").is_err());

        // Aspect-preserving isp_second forms: `<fmt>:half` and `<fmt>:<W>x0`.
        let half = Config::parse(
            "socket_dir = \"/x\"\n[camera.\"a\"]\nisp = \"auto\"\nisp_second = \"NV12:half\"\n",
        )
        .expect("half parses");
        let half_plan = half.camera["a"].isp_plan().expect("valid").expect("plan");
        assert_eq!(
            half_plan.output1,
            Some(IspOutputSpec {
                code: styx_format::FourCc::NV12,
                size: None,
            })
        );
        assert_eq!(
            half_plan.outputs().to_string(),
            "output0=NV12:raw output1=NV12:half"
        );

        let fit = Config::parse(
            "socket_dir = \"/x\"\n[camera.\"a\"]\nisp = \"auto\"\nisp_second = \"NV12:640x0\"\n",
        )
        .expect("fit parses");
        let fit_plan = fit.camera["a"].isp_plan().expect("valid").expect("plan");
        assert_eq!(
            fit_plan.output1,
            Some(IspOutputSpec {
                code: styx_format::FourCc::NV12,
                size: Some((640, 0)),
            })
        );
        assert_eq!(
            fit_plan.outputs().to_string(),
            "output0=NV12:raw output1=NV12:640x0"
        );
    }
}
