//! The command line: `styx-measure read ...` and `styx-measure status ...`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::clock::{cpu_of, memory_of, monotonic_ns, own_cpu_ns};
use crate::control::{CameraLine, ask, camera_for_socket};
use crate::decode::{BenchArgs, DecodeRunner, Engine};
use crate::isp::{IspRunner, SoftIspArg};
use crate::report::{CopySite, Process, Report, ServiceCamera};
use crate::session::{Roi, Session, SessionError, Stop};
use styx_socket::Start;
use styx_soft::params::Paths;

pub const USAGE: &str = "\
usage:
  styx-measure read --socket <camera frame socket> (--frames N | --seconds S)
                    [--control <service control socket>] [--service-pid PID]
                    [--asked-fps FPS] [--soft-isp <FOURCC>[:WxH]] [--isp-variant <name>]
                    [--decode zune|turbojpeg]
                    [--report <file.json>] [--trace <file.csv>] [--trace-frames N] [--roi x,y,w,h] [--start newest|next-new] [--hold N | --keep N | --stall-after N]
  styx-measure status --control <service control socket>
  styx-measure sync --socket <camera frame socket> --socket <another> [--socket ...] --seconds S
                    [--csv <file.csv>]
  styx-measure grid --socket <camera frame socket> --period-ns P --seconds S [--settle S]
                    [--lock on|off --control <service control socket> --camera <id>] [--csv <file.csv>]
  styx-measure decode <JPEG files or folders...> [--decoder zune|turbojpeg] [--rounds N]

sync reads two or more cameras' frame sockets at once and pairs each frame of the first with the
nearest of each other camera (within half a frame period), reporting their offset, p50, p99 and
worst of its size, and each camera's frames and skipped ids. Both sync and grid count matching
exposure middles (mid_exposure) and receiver stamps (sensor_stamp). A native camera needs
[timing] in its installed tuning to stamp exposure middles.
grid measures one camera's frames against a grid in shared time (the wall clock Orion's time
sync keeps the same on every board): each frame's time plus the wall-less-monotonic offset, less
the nearest whole multiple of P ns; p50, p99 and worst, and the frame period's jitter. --lock on
first puts the camera on that grid (the service's `phase` request), --lock off takes it off;
--settle S (default 3) is read and dropped first.
read attaches to a camera's frame socket as a reader in this process and measures what it takes
(see the crate's docs/board-run.md). status prints the service's `list` answer as it is.

--asked-fps: an override for the rate the camera was asked for (for example 120.00). Without it
the requested rate is read from the service's status (`requested=`, the config's fps_milli or the
last frame-rate control accepted).
Report: requested, achieved (backend), achieved (metadata), measured (service and reader) and the
service's reason when they differ, read from the status and the frame metadata.
--soft-isp: run the software ISP on each raw frame into an output picture of FOURCC (NV12, I420,
RGB3, GREY) at full size, or at WxH (full or half of the raw size).
--isp-variant: which equivalent row paths the software ISP takes: `current` (the default), `legacy`
(the paths they replace), or a list such as `current,-direct-u8` (see styx_soft::params::Paths).
The paths in effect are printed to stderr at the first frame.
--decode: decode each MJPG frame into an RGB24 picture, as a consumer that needs pixels would, with
zune-jpeg or turbojpeg (a styx-measure built with its `turbojpeg` feature, the library found).
decode: decode the JPEG images (a folder's .jpg and .jpeg in name order) --rounds times (default 10)
one after another on this thread, with no camera, and print the time and CPU of one decode.
--hold N: keep the first N frames read and never release them. The frame being read is in hand
too, so N + 1 count against the camera's hold bound (buffers - hardware_reserve - 1, shared by
all readers): N = bound - 1 is never cut; N = bound is cut whenever this reader lags one frame.
--keep N: keep the newest N frames read and let the older go (a reader that works on the last N):
between frames it holds N; while it takes the next it has N + 1 in hand (N older + the newest).
--stall-after N: read N frames, keep them, then read nothing more and stay attached until --seconds
runs out (a stalled reader). It needs --seconds; a cut-off is reported as for --hold.
";

/// What `read` was asked to do.
#[derive(Debug, Clone)]
pub struct ReadArgs {
    pub socket: PathBuf,
    pub control: Option<PathBuf>,
    pub frames: Option<u64>,
    pub seconds: Option<f64>,
    pub soft_isp: Option<SoftIspArg>,
    pub isp_variant: Option<Paths>,
    /// The MJPEG decoder to run on each frame (`--decode`).
    pub decode: Option<Engine>,
    /// Where the reader starts: the newest kept frame at once (the default), or the next new one.
    pub start: Start,
    /// Frames to keep and never release (the first N read). 0: release every frame at once.
    pub hold: usize,
    /// The newest frames to keep, letting older ones go. 0: none.
    pub keep: usize,
    /// Frames to read and keep before the reader stops reading (stays attached).
    pub stall_after: Option<usize>,
    pub report: Option<PathBuf>,
    /// Where to write the first frames one by one (`id,capture_ns,reader_ns,sensor_ns,
    /// exposure_us,roi_mean_milli`), if asked.
    pub trace: Option<PathBuf>,
    /// The region whose mean byte each traced frame records (`--roi x,y,w,h`), if asked.
    pub roi: Option<Roi>,
    /// How many frames the trace keeps.
    pub trace_frames: usize,
    pub service_pid: Option<u32>,
    pub asked_fps_milli: Option<u32>,
}

#[derive(Debug, Clone)]
pub enum Command {
    Read(Box<ReadArgs>),
    Status(PathBuf),
    Decode(BenchArgs),
    Sync(crate::sync::SyncArgs),
    Grid(crate::sync::GridArgs),
    Help,
}

/// Parses the arguments after the program name.
pub fn parse(args: &[String]) -> Result<Command, String> {
    let Some((verb, rest)) = args.split_first() else {
        return Ok(Command::Help);
    };
    match verb.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "read" => parse_read(rest).map(|args| Command::Read(Box::new(args))),
        "decode" => parse_decode(rest).map(Command::Decode),
        "grid" => {
            let (mut socket, mut period, mut seconds, mut settle, mut csv) =
                (None, None, None, 3.0, None);
            let (mut lock, mut control, mut camera) = (None, None, None);
            let number = |it: &mut std::slice::Iter<'_, String>, flag: &str| {
                text(it, flag)?
                    .parse::<f64>()
                    .ok()
                    .filter(|s| *s >= 0.0)
                    .ok_or(format!("grid: {flag} is a number"))
            };
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                match flag.as_str() {
                    "--socket" => socket = Some(value(&mut it, flag)?),
                    "--period-ns" => {
                        period = Some(
                            text(&mut it, flag)?
                                .parse::<u64>()
                                .ok()
                                .filter(|p| *p > 0)
                                .ok_or("grid: --period-ns is a number above 0")?,
                        );
                    }
                    "--seconds" => seconds = Some(number(&mut it, flag)?),
                    "--settle" => settle = number(&mut it, flag)?,
                    "--csv" => csv = Some(value(&mut it, flag)?),
                    "--control" => control = Some(value(&mut it, flag)?),
                    "--camera" => camera = Some(text(&mut it, flag)?),
                    "--lock" => {
                        lock = Some(match text(&mut it, flag)?.as_str() {
                            "on" => true,
                            "off" => false,
                            _ => return Err("grid: --lock on|off".to_string()),
                        });
                    }
                    other => return Err(format!("grid: unknown argument {other}")),
                }
            }
            let lock = match (lock, control, camera) {
                (None, _, _) => None,
                (Some(on), Some(control), Some(camera)) => Some((control, camera, on)),
                _ => return Err("grid: --lock needs --control and --camera".to_string()),
            };
            Ok(Command::Grid(crate::sync::GridArgs {
                socket: socket.ok_or("grid: --socket is required")?,
                period_ns: period.ok_or("grid: --period-ns is required")?,
                seconds: seconds
                    .filter(|s| *s > 0.0)
                    .ok_or("grid: --seconds S is required")?,
                settle,
                lock,
                csv,
            }))
        }
        "sync" => {
            let (mut sockets, mut seconds, mut csv) = (Vec::new(), None, None);
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                match flag.as_str() {
                    "--socket" => sockets.push(value(&mut it, flag)?),
                    "--seconds" => {
                        seconds = Some(
                            text(&mut it, flag)?
                                .parse::<f64>()
                                .ok()
                                .filter(|s| *s > 0.0)
                                .ok_or("sync: --seconds is a number above 0")?,
                        );
                    }
                    "--csv" => csv = Some(value(&mut it, flag)?),
                    other => return Err(format!("sync: unknown argument {other}")),
                }
            }
            if sockets.len() < 2 {
                return Err("sync: two or more --socket".to_string());
            }
            let seconds = seconds.ok_or("sync: --seconds S is required")?;
            Ok(Command::Sync(crate::sync::SyncArgs {
                sockets,
                seconds,
                csv,
            }))
        }
        "status" => {
            let mut control = None;
            let mut it = rest.iter();
            while let Some(flag) = it.next() {
                match flag.as_str() {
                    "--control" => control = Some(value(&mut it, flag)?),
                    other => return Err(format!("status: unknown argument {other}")),
                }
            }
            let control = control.ok_or("status: --control <socket> is required")?;
            Ok(Command::Status(control))
        }
        other => Err(format!("unknown command {other}")),
    }
}

fn value(it: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<PathBuf, String> {
    it.next()
        .map(PathBuf::from)
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn text(it: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, String> {
    it.next()
        .cloned()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn parse_decode(rest: &[String]) -> Result<BenchArgs, String> {
    let mut inputs = Vec::new();
    let mut engine = Engine::Zune;
    let mut rounds = 10u32;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--decoder" => engine = text(&mut it, arg)?.parse()?,
            "--rounds" => {
                rounds = text(&mut it, arg)?
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("--rounds: a count above zero")?;
            }
            flag if flag.starts_with("--") => {
                return Err(format!("decode: unknown argument {flag}"));
            }
            path => inputs.push(PathBuf::from(path)),
        }
    }
    if inputs.is_empty() {
        return Err("decode: give JPEG files or a folder of them".into());
    }
    Ok(BenchArgs {
        inputs,
        engine,
        rounds,
    })
}

fn parse_read(rest: &[String]) -> Result<ReadArgs, String> {
    let mut socket = None;
    let mut control = None;
    let mut frames = None;
    let mut seconds = None;
    let mut soft_isp = None;
    let mut isp_variant = None;
    let mut decode = None;
    let mut start = Start::default();
    let mut hold = 0usize;
    let mut keep = 0usize;
    let mut stall_after = None;
    let mut report = None;
    let mut trace = None;
    let mut trace_frames = 20_000usize;
    let mut roi = None;
    let mut service_pid = None;
    let mut asked_fps_milli = None;
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--socket" => socket = Some(value(&mut it, flag)?),
            "--control" => control = Some(value(&mut it, flag)?),
            "--frames" => {
                let n: u64 = text(&mut it, flag)?
                    .parse()
                    .map_err(|_| "--frames: a count".to_string())?;
                if n == 0 {
                    return Err("--frames must be above zero".into());
                }
                frames = Some(n);
            }
            "--seconds" => {
                let s: f64 = text(&mut it, flag)?
                    .parse()
                    .map_err(|_| "--seconds: a number".to_string())?;
                if !(s.is_finite() && s > 0.0) {
                    return Err("--seconds must be above zero".into());
                }
                seconds = Some(s);
            }
            "--soft-isp" => soft_isp = Some(text(&mut it, flag)?.parse::<SoftIspArg>()?),
            "--hold" => {
                hold = text(&mut it, flag)?.parse().map_err(|_| {
                    "--hold: a count of frames to keep and never release".to_string()
                })?;
            }
            "--keep" => {
                keep = text(&mut it, flag)?
                    .parse()
                    .map_err(|_| "--keep: a count of the newest frames to keep".to_string())?;
            }
            "--stall-after" => {
                let n: usize = text(&mut it, flag)?
                    .parse()
                    .map_err(|_| "--stall-after: a count of frames".to_string())?;
                if n == 0 {
                    return Err("--stall-after must be above zero".into());
                }
                stall_after = Some(n);
            }
            "--start" => {
                start = match text(&mut it, flag)?.as_str() {
                    "newest" => Start::Newest,
                    "next-new" => Start::NextNew,
                    other => return Err(format!("--start {other}: newest or next-new")),
                }
            }
            "--isp-variant" => isp_variant = Some(Paths::parse(&text(&mut it, flag)?)?),
            "--decode" => decode = Some(text(&mut it, flag)?.parse::<Engine>()?),
            "--roi" => roi = Some(text(&mut it, flag)?.parse::<Roi>()?),
            "--report" => report = Some(value(&mut it, flag)?),
            "--trace" => trace = Some(value(&mut it, flag)?),
            "--trace-frames" => {
                trace_frames = text(&mut it, flag)?
                    .parse()
                    .map_err(|_| "--trace-frames: a count".to_string())?;
            }
            "--service-pid" => {
                service_pid = Some(
                    text(&mut it, flag)?
                        .parse::<u32>()
                        .map_err(|_| "--service-pid: a process id".to_string())?,
                )
            }
            "--asked-fps" => asked_fps_milli = Some(parse_fps_milli(&text(&mut it, flag)?)?),
            other => return Err(format!("read: unknown argument {other}")),
        }
    }
    let socket = socket.ok_or("read: --socket <camera frame socket> is required")?;
    if isp_variant.is_some() && soft_isp.is_none() {
        return Err("read: --isp-variant needs --soft-isp".into());
    }
    if frames.is_none() && seconds.is_none() {
        return Err("read: give --frames N or --seconds S".into());
    }
    if roi.is_some() && trace.is_none() {
        return Err("read: --roi needs --trace (the region's mean is a trace column)".into());
    }
    if [hold > 0, keep > 0, stall_after.is_some()]
        .iter()
        .filter(|on| **on)
        .count()
        > 1
    {
        return Err("read: --hold, --keep and --stall-after are one each".into());
    }
    if stall_after.is_some() && seconds.is_none() {
        return Err(
            "read: --stall-after needs --seconds (a stalled reader reads no more frames)".into(),
        );
    }
    Ok(ReadArgs {
        socket,
        control,
        frames,
        seconds,
        soft_isp,
        isp_variant,
        decode,
        start,
        hold,
        keep,
        stall_after,
        report,
        trace,
        roi,
        trace_frames,
        service_pid,
        asked_fps_milli,
    })
}

/// A decimal rate (`120.00`) as thousandths, exactly. More than three decimals is an error.
pub fn parse_fps_milli(text: &str) -> Result<u32, String> {
    let bad = || format!("--asked-fps {text}: expected a rate such as 120.00");
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty() && frac.is_empty() {
        return Err(bad());
    }
    if frac.len() > 3
        || !frac.bytes().all(|b| b.is_ascii_digit())
        || !whole.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(bad());
    }
    let whole: u32 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| bad())?
    };
    let frac: u32 = format!("{frac:0<3}").parse().map_err(|_| bad())?;
    whole
        .checked_mul(1000)
        .and_then(|m| m.checked_add(frac))
        .filter(|&m| m > 0)
        .ok_or_else(bad)
}

/// Runs the command. Output goes to `out` (the table, the status lines); errors to `err`.
pub fn run(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    match parse(args) {
        Ok(Command::Help) => {
            let _ = write!(out, "{USAGE}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            let _ = writeln!(err, "styx-measure: {why}\n{USAGE}");
            ExitCode::from(2)
        }
        Ok(Command::Status(control)) => match ask(&control, "list") {
            Ok(lines) => {
                for line in &lines {
                    let _ = writeln!(out, "{line}");
                }
                if lines.last().is_some_and(|l| l == "ok") {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(e) => {
                let _ = writeln!(err, "styx-measure: control {}: {e}", control.display());
                ExitCode::FAILURE
            }
        },
        Ok(Command::Grid(grid)) => match crate::sync::grid_run(&grid) {
            Ok(run) => {
                let _ = write!(out, "{}", crate::sync::grid_table(&run, grid.period_ns));
                if let Some(path) = &grid.csv {
                    if let Err(e) = std::fs::write(path, crate::sync::grid_csv(&run)) {
                        let _ = writeln!(err, "styx-measure: writing {}: {e}", path.display());
                        return ExitCode::FAILURE;
                    }
                    let _ = writeln!(out, "csv: {}", path.display());
                }
                ExitCode::SUCCESS
            }
            Err(why) => {
                let _ = writeln!(err, "styx-measure: grid: {why}");
                ExitCode::FAILURE
            }
        },
        Ok(Command::Sync(sync)) => match crate::sync::run(&sync) {
            Ok((cameras, offsets)) => {
                let _ = write!(out, "{}", crate::sync::table(&cameras, &offsets));
                if let Some(path) = &sync.csv {
                    if let Err(e) = std::fs::write(path, crate::sync::csv(&cameras)) {
                        let _ = writeln!(err, "styx-measure: writing {}: {e}", path.display());
                        return ExitCode::FAILURE;
                    }
                    let _ = writeln!(out, "csv: {}", path.display());
                }
                ExitCode::SUCCESS
            }
            Err(why) => {
                let _ = writeln!(err, "styx-measure: sync: {why}");
                ExitCode::FAILURE
            }
        },
        Ok(Command::Decode(bench)) => match crate::decode::bench(&bench) {
            Ok(report) => {
                let _ = write!(out, "{}", report.table());
                if report.stats.errors > 0 {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            }
            Err(why) => {
                let _ = writeln!(err, "styx-measure: decode: {why}");
                ExitCode::FAILURE
            }
        },
        Ok(Command::Read(read)) => match read_run(&read) {
            Ok(report) => {
                let _ = write!(out, "{}", report.table());
                if let Some(path) = &read.trace {
                    let mut csv = String::from(
                        "id,capture_ns,reader_ns,sensor_ns,exposure_us,roi_mean_milli\n",
                    );
                    for row in &report.frames.trace {
                        let roi = row
                            .roi_mean_milli
                            .map(|m| m.to_string())
                            .unwrap_or_default();
                        csv.push_str(&format!(
                            "{},{},{},{},{},{roi}\n",
                            row.id, row.capture_ns, row.reader_ns, row.sensor_ns, row.exposure_us
                        ));
                    }
                    if let Err(e) = std::fs::write(path, csv) {
                        let _ = writeln!(err, "styx-measure: writing {}: {e}", path.display());
                        return ExitCode::FAILURE;
                    }
                    let _ = writeln!(out, "trace: {}", path.display());
                }
                if let Some(path) = &read.report {
                    let json = report.to_json().render();
                    if let Err(e) = std::fs::write(path, format!("{json}\n")) {
                        let _ = writeln!(err, "styx-measure: writing {}: {e}", path.display());
                        return ExitCode::FAILURE;
                    }
                    let _ = writeln!(out, "report: {}", path.display());
                }
                ExitCode::SUCCESS
            }
            Err(why) => {
                let _ = writeln!(err, "styx-measure: {why}");
                ExitCode::FAILURE
            }
        },
    }
}

/// The camera's status line now, if a control socket was given and the service lists the camera.
/// The control socket's answer for one camera: the control socket's name, the camera's line, and
/// the service's copy counters.
/// The control socket, the camera line for the socket (or why there is none), and the service's
/// copy sites.
type StatusOf = (
    Option<String>,
    Option<CameraLine>,
    Option<String>,
    Vec<CopySite>,
);

fn status_of(control: Option<&Path>, socket: &Path) -> Result<StatusOf, String> {
    let Some(control) = control else {
        return Ok((None, None, None, Vec::new()));
    };
    let lines = ask(control, "list").map_err(|e| format!("control {}: {e}", control.display()))?;
    if lines.last().map(String::as_str) != Some("ok") {
        return Err(format!(
            "control {}: {}",
            control.display(),
            lines.last().cloned().unwrap_or_default()
        ));
    }
    let cam = camera_for_socket(&lines, socket);
    let why = cam
        .is_none()
        .then(|| crate::control::unmatched(&lines, socket));
    let copies = copy_sites(&lines);
    Ok((Some(control.display().to_string()), cam, why, copies))
}

/// The service's copy-site lines (`copy copies=.. bytes=.. [bytes_read=..] site=..`) of a `list`
/// answer.
fn copy_sites(lines: &[String]) -> Vec<CopySite> {
    lines
        .iter()
        .filter_map(|line| {
            // `copy copies=N bytes=N site=<free text>`: the site is everything after ` site=`.
            let rest = line.strip_prefix("copy ")?;
            let (head, site) = rest.split_once(" site=")?;
            let (mut copies, mut bytes, mut bytes_read) = (None, None, None);
            for word in head.split_ascii_whitespace() {
                match word.split_once('=')? {
                    ("copies", v) => copies = v.parse().ok(),
                    ("bytes", v) => bytes = v.parse().ok(),
                    ("bytes_read", v) => bytes_read = v.parse().ok(),
                    _ => {}
                }
            }
            Some(CopySite {
                site: site.to_string(),
                copies: copies?,
                bytes: bytes?,
                bytes_read,
            })
        })
        .collect()
}

fn service_camera(cam: &CameraLine) -> ServiceCamera {
    // `none` and `unknown` are words, not numbers: they read as absent.
    let reason = cam
        .get("rate_reason")
        .filter(|r| *r != "-")
        .map(|r| r.replace('_', " "));
    ServiceCamera {
        id: cam.id.clone(),
        state: cam.get("state").unwrap_or("-").to_string(),
        frames: cam.number("frames"),
        skipped: cam.number("skipped"),
        lemnos_skipped: cam.number("lemnos_skipped"),
        lemnos_at_limit: cam.number("lemnos_at_limit"),
        last_id: cam.number("last_id"),
        publish: cam.get("publish").unwrap_or("-").to_string(),
        readers: cam.number("readers"),
        published: cam.number("published"),
        publish_dropped: cam.number("publish_dropped"),
        health: cam.get("health").unwrap_or("-").to_string(),
        requested_milli: cam.number("requested"),
        achieved_milli: cam.number("achieved"),
        achieved_meta_milli: cam.number("achieved_meta"),
        measured_milli: cam.number("measured"),
        rate_clamped: cam.get("rate_clamped").map(|v| v == "true"),
        rate_reason: reason,
        keep: cam.number("keep"),
        buffers: cam.number("buffers"),
        hardware_reserve: cam.number("reserve"),
        reclaimed: cam.number("reclaimed"),
        reserve_cuts: cam.number("reserve_cuts"),
        raw: cam.raw.clone(),
    }
}

/// Does the run's stop condition hold after one more frame?
fn wanted(frames: Option<u64>) -> impl FnMut(&crate::stats::FrameStats) -> bool {
    move |s| frames.is_some_and(|n| s.delivered >= n)
}

/// The read command, end to end.
pub fn read_run(args: &ReadArgs) -> Result<Report, String> {
    let (control, start_line, start_why, _) = status_of(args.control.as_deref(), &args.socket)?;
    let service_start = start_line.as_ref().map(service_camera);

    let own_cpu0 = own_cpu_ns();
    let own_mem0 = memory_of("self");
    let svc_cpu0 = match args.service_pid {
        Some(pid) => {
            Some(cpu_of(pid).ok_or_else(|| format!("service pid {pid}: no /proc/{pid}/stat"))?)
        }
        None => None,
    };
    let svc_mem0 = args.service_pid.and_then(|pid| memory_of(&pid.to_string()));

    let paths = args.isp_variant.unwrap_or_default();
    let isp = args
        .soft_isp
        .clone()
        .map(|arg| IspRunner::new(arg).with_paths(paths));
    let mut session = Session::connect_with(&args.socket, isp, args.start)
        .map_err(|e: SessionError| e.to_string())?;
    if let Some(engine) = args.decode {
        session.decode_with(DecodeRunner::new(engine));
    }
    if args.trace.is_some() {
        session.stats.keep_trace(args.trace_frames);
    }
    if let Some(roi) = args.roi {
        session.trace_roi(roi);
    }
    if args.hold > 0 {
        session.hold_first(args.hold);
    }
    if args.keep > 0 {
        session.keep_newest(args.keep);
    }
    if let Some(n) = args.stall_after {
        session.stall_after(n);
    }
    let reader0 = session.reader_start();

    let started = monotonic_ns();
    let time = args.seconds.map(Duration::from_secs_f64);
    let stop = session.run(time, wanted(args.frames)).map_err(|e| {
        // A reader cut off for holding frames: say how far it got and how many frames it held
        // (`--hold`'s or `--keep`'s or `--stall-after`'s frames; the frame in hand is released
        // before the end is read).
        format!(
            "{e} (after {} frames delivered; frames held at the cut: {})",
            session.stats.delivered,
            session.held()
        )
    })?;
    let wall_s = monotonic_ns().saturating_sub(started) as f64 / 1e9;

    let own_cpu1 = own_cpu_ns();
    let own_mem1 = memory_of("self");
    let svc_cpu1 = args.service_pid.and_then(cpu_of);
    let svc_mem1 = args.service_pid.and_then(|pid| memory_of(&pid.to_string()));
    let (_, end_line, end_why, service_copies) = status_of(args.control.as_deref(), &args.socket)?;
    let service_end = end_line.as_ref().map(service_camera);
    let reader1 = session.reader_stats();

    let copies = styx_frame::copy_counters()
        .iter()
        .copied()
        .chain(styx_v4l2::copy_counters().iter().copied())
        .map(|c| CopySite {
            site: c.site().to_string(),
            copies: c.copies(),
            bytes: c.bytes(),
            bytes_read: None,
        })
        .collect();

    let stop_name = match stop {
        Stop::Frames => "frames",
        Stop::Time => "time",
        Stop::Idle => "idle: no frame for 30 s",
    };
    Ok(Report {
        socket: args.socket.display().to_string(),
        control,
        service_pid: args.service_pid,
        stop: stop_name.to_string(),
        wall_s,
        asked_frames: args.frames,
        asked_seconds: args.seconds,
        asked_fps_milli: args.asked_fps_milli,
        requested_source: match (
            args.asked_fps_milli,
            service_end.as_ref().or(service_start.as_ref()),
        ) {
            (Some(_), _) => "--asked-fps",
            (None, Some(c)) if c.requested_milli.is_some() => "status",
            _ => "none",
        },
        achieved_metadata_milli: session
            .metadata
            .map(|m| m.achieved_fps_milli)
            .filter(|m| *m != 0),
        service_copies,
        frames: session.stats.clone(),
        skipped: reader1.skipped.saturating_sub(reader0.skipped),
        stalls: session.stalls,
        resumes: session.resumes,
        lost_resumes: session.lost_resumes,
        stall_ns_total: session.stall_ns_total,
        superseded: reader1.superseded.saturating_sub(reader0.superseded),
        limited: reader1.limited.saturating_sub(reader0.limited),
        malformed: reader1.malformed.saturating_sub(reader0.malformed),
        dma_sync_errors: reader1
            .dma_sync_errors
            .saturating_sub(reader0.dma_sync_errors),
        held_at_end: reader1.held,
        service_start,
        service_note: end_why.or(start_why),
        service_end,
        copies,
        own: Process {
            cpu_ns: Some(own_cpu1.saturating_sub(own_cpu0)),
            memory_start: own_mem0,
            memory_end: own_mem1,
        },
        service: Process {
            cpu_ns: svc_cpu0.zip(svc_cpu1).map(|(a, b)| b.saturating_sub(a)),
            memory_start: svc_mem0,
            memory_end: svc_mem1,
        },
        isp: session.isp_stats(),
        decode: session.decode_stats(),
        last_metadata: session.metadata.map(|m| format!("{m:?}")),
    })
}

#[cfg(test)]
mod copy_site_tests {
    use super::copy_sites;

    #[test]
    fn a_copy_line_reads_with_and_without_bytes_read() {
        let lines = [
            "copy copies=60 bytes=1536000 bytes_read=960000 site=pisp-be-input".to_string(),
            "copy copies=2 bytes=10 site=some site with spaces".to_string(),
        ];
        let sites = copy_sites(&lines);
        assert_eq!(sites.len(), 2);
        assert_eq!(sites[0].site, "pisp-be-input");
        assert_eq!(
            (sites[0].copies, sites[0].bytes, sites[0].bytes_read),
            (60, 1_536_000, Some(960_000))
        );
        assert_eq!(sites[1].site, "some site with spaces");
        assert_eq!(sites[1].bytes_read, None);
    }
}
