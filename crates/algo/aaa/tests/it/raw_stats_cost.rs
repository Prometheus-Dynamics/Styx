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

/// Nanoseconds per frame, best of `runs` runs of `frames` frames.
fn per_frame(frame: &[u8], stats: &mut BayerStats, out: &mut Statistics, unpacked: bool) -> f64 {
    let (runs, frames) = (5, 60);
    let mut row = vec![0u16; W];
    let mut best = f64::MAX;
    for _ in 0..runs {
        let start = Instant::now();
        for _ in 0..frames {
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
        }
        best = best.min(start.elapsed().as_nanos() as f64 / f64::from(frames));
    }
    best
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
        let share = |ns: f64| ns / 8_333_333.0 * 100.0;
        println!(
            "raw_stats_cost 1280x800 RAW10 step {rows}x{cols}: counting {:.0} us/frame ({:.2}% of a core at 120 fps); \
             raw-only with unpack {:.0} us/frame ({:.2}% every frame, {:.2}% every 4th)",
            counting / 1e3,
            share(counting),
            raw_only / 1e3,
            share(raw_only),
            share(raw_only) / 4.0,
        );
    }
}

/// Nanoseconds per frame, best of five runs of 60 frames, counting an 8-bit frame: each counted
/// row widened to 16 bits first (`widened`, as the PiSP input pass did before Q2) or read as it
/// is (`add_row_u8`).
fn per_frame_u8(frame: &[u8], stats: &mut BayerStats, out: &mut Statistics, widened: bool) -> f64 {
    let mut row = vec![0u16; W];
    let mut best = f64::MAX;
    for _ in 0..5 {
        let start = Instant::now();
        for _ in 0..60 {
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
        }
        best = best.min(start.elapsed().as_nanos() as f64 / 60.0);
    }
    best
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
        let share = |ns: f64| ns / 8_333_333.0 * 100.0;
        println!(
            "raw8_stats_cost 1280x800 RAW8 step {rows}x{cols}: widened {:.0} us/frame ({:.2}% of a core \
             at 120 fps), as bytes {:.0} us/frame ({:.2}%)",
            widened / 1e3,
            share(widened),
            direct / 1e3,
            share(direct),
        );
    }
}
