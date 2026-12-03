//! The cost of AE statistics on a raw-only stream: [`BayerStats`] over a 1280x800 RAW10 frame
//! (CSI-2 packed), unpacking only the rows it counts, as a raw-only loop would have to (the PiSP
//! route counts them in the input copy it already makes, so it pays only the counting).
//!
//! Run on a board, in release, alone on the machine:
//! `cargo test --release -p styx-aaa --test it raw_stats_cost -- --ignored --nocapture`.

use std::time::Instant;

use styx_aaa::{BayerStats, BayerStatsConfig, Cfa, Statistics};

const W: usize = 1280;
const H: usize = 800;
const STRIDE: usize = W * 5 / 4;

/// One RAW10 row unpacked into `out` (four pixels in five bytes, the low bits last).
fn unpack(row: &[u8], out: &mut [u16]) {
    for (group, px) in row
        .as_chunks::<5>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<4>().0)
    {
        let lo = group[4];
        for (i, p) in px.iter_mut().enumerate() {
            *p = (u16::from(group[i]) << 2) | u16::from((lo >> (2 * i)) & 3);
        }
    }
}

/// Summary statistics over per-frame durations (in ns), omitting min.
struct StatsNs {
    avg: f64,
    p50: f64,
    p90: f64,
    p99: f64,
    max: f64,
}

fn summarize(samples: &mut [u64]) -> StatsNs {
    samples.sort_unstable();
    let n = samples.len();
    let pct = |p: usize| -> f64 {
        let idx = ((n * p).div_ceil(100)).saturating_sub(1).min(n - 1);
        samples[idx] as f64
    };
    let sum: u128 = samples.iter().map(|&v| u128::from(v)).sum();
    StatsNs {
        avg: sum as f64 / n as f64,
        p50: pct(50),
        p90: pct(90),
        p99: pct(99),
        max: samples[n - 1] as f64,
    }
}

/// Per-frame nanoseconds over 300 measured frames (after 30 warmup frames).
fn per_frame(
    frame: &[u8],
    stats: &mut BayerStats,
    out: &mut Statistics,
    unpacked: bool,
) -> StatsNs {
    let (warmup, frames) = (30usize, 300usize);
    let mut row = vec![0u16; W];
    let mut samples = Vec::with_capacity(frames);
    for i in 0..(warmup + frames) {
        let start = Instant::now();
        stats.reset();
        for y in 0..H {
            if !stats.wants(y) {
                continue;
            }
            if unpacked {
                unpack(&frame[y * STRIDE..][..STRIDE], &mut row);
            }
            stats.add_row(y, std::hint::black_box(&row));
        }
        stats.finish_into(out);
        let ns = start.elapsed().as_nanos() as u64;
        if i >= warmup {
            samples.push(ns);
        }
    }
    summarize(&mut samples)
}

#[test]
#[ignore = "a measurement: run in release on the board"]
fn raw_stats_cost() {
    // A frame with some texture, so no branch is always taken.
    let frame: Vec<u8> = (0..STRIDE * H)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let mut out = Statistics::default();
    // 4x2: the service's default (`aaa_stats_rows = 4`, the back end's route's every other quad).
    for (rows, cols) in [(2, 2), (4, 2), (4, 4), (8, 8)] {
        let mut config = BayerStatsConfig::new(W as u32, H as u32, Cfa::Bggr, 10);
        config.row_step = rows;
        config.col_step = cols;
        let mut stats = BayerStats::new(config, 64);
        let counting = per_frame(&frame, &mut stats, &mut out, false);
        let raw_only = per_frame(&frame, &mut stats, &mut out, true);
        // At 120 fps a frame is 8.33 ms; a CPU core's share is cost / 8.33 ms, divided by N when
        // the loop meters every Nth frame.
        let share120 = |ns: f64| ns / 8_333_333.0 * 100.0;
        println!(
            "raw_stats_cost 1280x800 RAW10 step {rows}x{cols}: counting AVG={:.1} P50={:.1} P90={:.1} P99={:.1} MAX={:.1} us ({:.2}% avg @120fps); \
             raw-only+unpack AVG={:.1} P50={:.1} P90={:.1} P99={:.1} MAX={:.1} us ({:.2}% every frame, {:.2}% every 4th)",
            counting.avg / 1e3,
            counting.p50 / 1e3,
            counting.p90 / 1e3,
            counting.p99 / 1e3,
            counting.max / 1e3,
            share120(counting.avg),
            raw_only.avg / 1e3,
            raw_only.p50 / 1e3,
            raw_only.p90 / 1e3,
            raw_only.p99 / 1e3,
            raw_only.max / 1e3,
            share120(raw_only.avg),
            share120(raw_only.avg) / 4.0,
        );
    }
}

/// Per-frame nanoseconds over 300 measured frames (after 30 warmup frames), counting an 8-bit
/// frame: each counted row widened to 16 bits first (`widened`, as the PiSP input pass did
/// before Q2) or read as it is (`add_row_u8`).
fn per_frame_u8(
    frame: &[u8],
    stats: &mut BayerStats,
    out: &mut Statistics,
    widened: bool,
) -> StatsNs {
    let (warmup, frames) = (30usize, 300usize);
    let mut row = vec![0u16; W];
    let mut samples = Vec::with_capacity(frames);
    for i in 0..(warmup + frames) {
        let start = Instant::now();
        stats.reset();
        for y in 0..H {
            if !stats.wants(y) {
                continue;
            }
            let bytes = std::hint::black_box(&frame[y * W..][..W]);
            if widened {
                for (v, &b) in row.iter_mut().zip(bytes) {
                    *v = u16::from(b);
                }
                stats.add_row(y, std::hint::black_box(&row));
            } else {
                stats.add_row_u8(y, bytes);
            }
        }
        stats.finish_into(out);
        let ns = start.elapsed().as_nanos() as u64;
        if i >= warmup {
            samples.push(ns);
        }
    }
    summarize(&mut samples)
}

/// Q2: the PiSP route's statistics on an 8-bit (RAW8) 1280x800 stream, the counted rows widened
/// first against read as they are, at the service's default sampling (every other quad of
/// every fourth quad row) and every quad row.
#[test]
#[ignore = "a measurement: run in release on the board"]
fn raw8_stats_cost() {
    let frame: Vec<u8> = (0..W * H)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let mut out = Statistics::default();
    for (rows, cols) in [(2, 2), (4, 2)] {
        let mut config = BayerStatsConfig::new(W as u32, H as u32, Cfa::Bggr, 8);
        config.row_step = rows;
        config.col_step = cols;
        let mut stats = BayerStats::new(config, 16);
        let widened = per_frame_u8(&frame, &mut stats, &mut out, true);
        let direct = per_frame_u8(&frame, &mut stats, &mut out, false);
        let share120 = |ns: f64| ns / 8_333_333.0 * 100.0;
        let share60 = |ns: f64| ns / 16_666_667.0 * 100.0;
        println!(
            "raw8_stats_cost 1280x800 RAW8 step {rows}x{cols}:\n  \
             widened:  AVG={:.1} P50={:.1} P90={:.1} P99={:.1} MAX={:.1} us/frame ({:.2}% @120fps, {:.2}% @60fps)\n  \
             as bytes: AVG={:.1} P50={:.1} P90={:.1} P99={:.1} MAX={:.1} us/frame ({:.2}% @120fps, {:.2}% @60fps)",
            widened.avg / 1e3,
            widened.p50 / 1e3,
            widened.p90 / 1e3,
            widened.p99 / 1e3,
            widened.max / 1e3,
            share120(widened.avg),
            share60(widened.avg),
            direct.avg / 1e3,
            direct.p50 / 1e3,
            direct.p90 / 1e3,
            direct.p99 / 1e3,
            direct.max / 1e3,
            share120(direct.avg),
            share60(direct.avg),
        );
    }
}
