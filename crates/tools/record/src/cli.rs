//! CLI entry point for `styx-record` (shared by the standalone binary and the multicall `styx`
//! binary).

use std::ffi::OsString;
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::process::ExitCode;

use crate::{
    ExportOptions, Item, McapCompression, RecordError, Replay, SourceClock, export_mcap,
    import_mcap,
};

/// `println!` that returns the write error (a closed pipe ends the command quietly).
macro_rules! out {
    ($($arg:tt)*) => {
        writeln!(std::io::stdout().lock(), $($arg)*)?
    };
}

const USAGE: &str = "usage:
  styx-record info <file.styxrec>
  styx-record export <file.styxrec> <out.mcap> [--uncompressed] [--chunk-size BYTES]
  styx-record import <in.mcap> <out.styxrec>";

fn clock(c: SourceClock) -> &'static str {
    match c {
        SourceClock::Boottime => "boottime",
        _ => "monotonic",
    }
}

/// One line of a losses table.
fn row(label: &str, n: u64) -> std::io::Result<()> {
    out!("  {label:<32} {n}");
    Ok(())
}

fn info(path: &str) -> Result<(), RecordError> {
    let mut replay = Replay::open(path)?;
    let h = replay.header().clone();
    out!("file      {path}");
    out!("version   {}", replay.version());
    out!("device    {}", h.device);
    if !h.keys.is_empty() {
        out!("keys      {}", h.keys.join(", "));
    }
    out!("backend   {}", h.backend);
    out!(
        "format    {} {}x{}",
        h.format.code,
        h.format.resolution.width,
        h.format.resolution.height
    );
    match h.interval {
        Some(i) => out!("interval  {}/{} s", i.numerator, i.denominator),
        None => out!("interval  unknown"),
    }
    out!("payload   {} bytes", h.payload);
    let mut per_channel: Vec<u64> = Vec::new();
    let (mut frames, mut first, mut last, mut gaps) = (0u64, u64::MAX, 0u64, 0u64);
    while let Some(item) = replay.next_item()? {
        let ts = match item {
            Item::Gap(_) => {
                gaps += 1;
                continue;
            }
            Item::Frame(f) => {
                frames += 1;
                f.timestamp_ns()
            }
            Item::Sample(s) => {
                let n = usize::from(s.channel.get());
                if per_channel.len() <= n {
                    per_channel.resize(n + 1, 0);
                }
                per_channel[n] += 1;
                s.timestamp_ns
            }
        };
        first = first.min(ts);
        last = last.max(ts);
    }
    out!("frames    {frames}");
    let d = replay.recorder_dropped();
    out!(
        "dropped   {} frames ({} bytes), {} samples, by the recorder, at {gaps} places",
        d.frames,
        d.frame_bytes,
        d.samples
    );
    if frames + per_channel.iter().sum::<u64>() > 0 {
        out!(
            "span      {:.3} s ({first} .. {last} ns, CLOCK_MONOTONIC)",
            (last - first) as f64 / 1e9
        );
    }
    out!("channels  {}", replay.channels().len());
    for c in replay.channels() {
        let n = per_channel
            .get(usize::from(c.id.get()))
            .copied()
            .unwrap_or(0);
        let s = &c.spec;
        out!(
            "  {:>3} {}  encoding={:?} schema={:?} clock={} samples={n} dropped={} declared mono={} boot={}",
            c.id.get(),
            s.name,
            s.encoding,
            s.schema_name,
            clock(s.clock),
            replay.recorder_dropped_samples_of(c.id),
            c.declared.monotonic_ns,
            c.declared.boottime_ns,
        );
        for (k, v) in &s.metadata {
            out!("        {k}={v}");
        }
    }
    out!("late      {} samples", replay.late_samples());
    let end = if replay.truncated() {
        "truncated: cut inside a record (the replay ends at its last whole record)"
    } else if replay.end_marker() {
        "clean: finished with the end marker"
    } else {
        "not finished: no end marker, but no record was cut"
    };
    out!("end       {end}");
    Ok(())
}

fn export(input: &str, output: &str, options: ExportOptions) -> Result<(), RecordError> {
    let mut replay = Replay::open(input)?;
    let out = BufWriter::with_capacity(1 << 20, File::create(output)?);
    let (stats, mut out) = export_mcap(&mut replay, out, options)?;
    out.flush()?;
    out!(
        "wrote {output}: {} frames, {} channels, {} samples ({} late), {}",
        stats.frames,
        stats.channels,
        stats.samples,
        stats.late_samples,
        if stats.truncated {
            "source truncated"
        } else {
            "source complete"
        }
    );
    let d = stats.recorder_dropped;
    out!(
        "dropped by the recorder (not in the source): {} frames, {} samples",
        d.frames,
        d.samples
    );
    let l = stats.losses;
    out!("not carried into MCAP (frames):");
    row("control values", l.control_values)?;
    row("row/plane padding", l.padding)?;
    row("ids above u32", l.ids)?;
    row("sensor timestamps", l.sensor_timestamps)?;
    row("zero lux or colour temperature", l.zero_lux_or_temperature)?;
    Ok(())
}

fn import(input: &str, output: &str) -> Result<(), RecordError> {
    let mut source = BufReader::with_capacity(1 << 20, File::open(input)?);
    let out = BufWriter::with_capacity(1 << 20, File::create(output)?);
    let stats = import_mcap(&mut source, out)?;
    out!(
        "wrote {output}: {} frames, {} channels, {} samples, {} clock records, {}",
        stats.frames,
        stats.channels,
        stats.samples,
        stats.clock_records,
        if stats.truncated {
            "source truncated"
        } else {
            "source complete"
        }
    );
    let l = stats.losses;
    out!("not carried into styxrec:");
    row("attachments", l.attachments)?;
    row("other metadata records", l.metadata_records)?;
    row("data message sequences", l.data_sequences)?;
    row("data publish times (differed)", l.data_publish_times)?;
    row("pyramid messages", l.pyramid_messages)?;
    row("other /styx/ messages", l.other_styx_messages)?;
    row("samples over 1 MiB", l.samples_too_large)?;
    row("boottime as monotonic (no clock)", l.boottime_assumed_equal)?;
    Ok(())
}

fn export_options(rest: &[String]) -> Option<ExportOptions> {
    let mut options = ExportOptions::default();
    let mut args = rest.iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--uncompressed" => options.compression = McapCompression::None,
            "--chunk-size" => options.chunk_size = args.next()?.parse().ok()?,
            _ => return None,
        }
    }
    Some(options)
}

/// A line on stderr. Unlike `eprintln!` it does not panic when stderr is closed, so the exit
/// status stays the command's.
fn complain(line: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Runs `styx-record` with the arguments after the program/subcommand name.
pub fn run<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    run_args(&mut iter)
}

#[inline(never)]
fn run_args(args: &mut dyn Iterator<Item = OsString>) -> ExitCode {
    let mut args_vec = Vec::new();
    for raw in args {
        match raw.into_string() {
            Ok(s) => args_vec.push(s),
            Err(_) => {
                complain(format_args!("styx-record: arguments must be valid UTF-8"));
                return ExitCode::from(2);
            }
        }
    }
    let result = match args_vec.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["info", path] => info(path),
        ["import", input, output] => import(input, output),
        ["export", input, output, ..] => match export_options(&args_vec[3..]) {
            Some(options) => export(input, output, options),
            None => {
                complain(format_args!("{USAGE}"));
                return ExitCode::from(2);
            }
        },
        _ => {
            complain(format_args!("{USAGE}"));
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // The reader went away (`| head`): not a failure.
        Err(RecordError::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            complain(format_args!("styx-record: {e}"));
            ExitCode::FAILURE
        }
    }
}
