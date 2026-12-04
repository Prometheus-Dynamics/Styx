//! The timed proof: a preview at 15 fps beside a main reader of the same source ring at full
//! rate. The main reader must get every frame, and its timing must be what it is without the
//! preview.
//!
//! Run it alone, on an otherwise idle machine:
//! `cargo test -p styx-preview --release --test proof -- --ignored --nocapture`
//!
//! Setup: a source ring of NV12 640x400 at 60 fps for four seconds (240 frames, paced to an
//! absolute schedule on the source thread), 8 buffers. The main reader connects, reads each
//! frame's planes and records its delivery age (`Frame::age_ns`, now minus the frame's stamp) and
//! the gap between consecutive deliveries. With the preview, a second reader of the same ring
//! offers each frame to a `Preview` (15 fps, quality 70, 640x400), and a viewer reads the
//! preview's JPEG ring.

use crate::common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use styx_preview::{Offer, Preview, PreviewConfig, PreviewStats};
use styx_socket::{Frame, Reader, ReaderStats};

use common::{connect, is_jpeg, now_ns, publish, source};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 400;
const SOURCE_FPS_NS: u64 = 16_666_667;
const FRAMES: u64 = 240;

#[derive(Debug, Default)]
struct Main {
    delivered: u64,
    gaps_in_seq: u64,
    ages_ns: Vec<u64>,
    gaps_ns: Vec<u64>,
    reader: Option<ReaderStats>,
}

#[derive(Debug, Default)]
struct Viewer {
    frames: u64,
    jpeg: u64,
    bytes: u64,
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[index]
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1e6
}

fn run(with_preview: bool) -> (Main, u64, Option<(PreviewStats, Viewer, f64)>) {
    let mut ring = source(WIDTH, HEIGHT, 8);
    let main_reader = connect(&mut ring);
    let done = Arc::new(AtomicBool::new(false));

    let main = thread::spawn({
        let done = Arc::clone(&done);
        move || {
            let mut reader = main_reader;
            let mut out = Main::default();
            let mut last_seq = None;
            let mut last_at: Option<Instant> = None;
            loop {
                match reader.next_frame().expect("main reader") {
                    Some(frame) => {
                        let at = Instant::now();
                        if let Some(prev) = last_at {
                            out.gaps_ns.push((at - prev).as_nanos() as u64);
                        }
                        last_at = Some(at);
                        if let Some(prev) = last_seq {
                            out.gaps_in_seq += frame.seq().saturating_sub(prev + 1);
                        }
                        last_seq = Some(frame.seq());
                        out.ages_ns.push(frame.age_ns());
                        // What a vision consumer does with a frame: read its planes.
                        let read = frame.lease().read().expect("readable");
                        std::hint::black_box(read.plane(0).expect("plane").data[0]);
                        out.delivered += 1;
                    }
                    None if done.load(Ordering::Acquire) => break,
                    None => thread::sleep(Duration::from_micros(100)),
                }
            }
            out.reader = Some(reader.stats());
            out.ages_ns.sort_unstable();
            out.gaps_ns.sort_unstable();
            out
        }
    });

    let preview_side = with_preview.then(|| {
        let preview =
            Preview::<(), Frame>::new(PreviewConfig::new(WIDTH, HEIGHT)).expect("preview");
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("pair");
        preview.attach(ours);
        let viewer = thread::spawn({
            let done = Arc::clone(&done);
            move || {
                let mut reader = Reader::connect(theirs).expect("viewer");
                let mut out = Viewer::default();
                loop {
                    match reader.next_frame().expect("viewer reader") {
                        Some(frame) => {
                            let lease = frame.lease();
                            let read = lease.read().expect("readable");
                            let plane = read.plane(0).expect("plane");
                            out.frames += 1;
                            out.bytes += plane.data.len() as u64;
                            out.jpeg += u64::from(is_jpeg(plane.data));
                        }
                        None if done.load(Ordering::Acquire) => break,
                        None => thread::sleep(Duration::from_micros(200)),
                    }
                }
                out
            }
        });
        let feeder_reader = connect(&mut ring);
        let feeder = thread::spawn({
            let done = Arc::clone(&done);
            move || {
                let mut reader = feeder_reader;
                loop {
                    match reader.next_frame().expect("preview reader") {
                        Some(frame) => {
                            let share = frame.lease().share();
                            if preview.offer_held(frame, &share) == Offer::Refused {
                                panic!("a 640x400 NV12 frame is refused");
                            }
                        }
                        None if done.load(Ordering::Acquire) => break,
                        None => thread::sleep(Duration::from_micros(100)),
                    }
                }
                // The worker still encodes what it holds: give it time, then count.
                thread::sleep(Duration::from_millis(200));
                preview.stats()
            }
        });
        (feeder, viewer)
    });

    // The source: FRAMES frames at 60 fps on an absolute schedule.
    let start = Instant::now();
    let mut published = 0_u64;
    for i in 0..FRAMES {
        let due = start + Duration::from_nanos(i * SOURCE_FPS_NS);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            thread::sleep(wait);
        }
        if publish(&mut ring, WIDTH, HEIGHT, i, now_ns()) {
            published += 1;
        }
    }
    let source_elapsed = start.elapsed();
    thread::sleep(Duration::from_millis(300));
    done.store(true, Ordering::Release);

    let main_out = main.join().expect("main reader thread");
    let preview_out = preview_side.map(|(feeder, viewer)| {
        let stats = feeder.join().expect("feeder");
        let viewed = viewer.join().expect("viewer");
        (stats, viewed, source_elapsed.as_secs_f64())
    });
    let _ = published;
    (main_out, published, preview_out)
}

fn report(label: &str, main: &Main, published: u64) {
    let stats = main.reader.expect("reader stats");
    println!(
        "{label}: source published {published}/{FRAMES}; main delivered {} skipped {} (seq gaps {}); \
         age p50 {:.3} ms p99 {:.3} ms max {:.3} ms; gap p50 {:.3} ms p99 {:.3} ms max {:.3} ms",
        main.delivered,
        stats.skipped,
        main.gaps_in_seq,
        ms(percentile(&main.ages_ns, 0.50)),
        ms(percentile(&main.ages_ns, 0.99)),
        ms(*main.ages_ns.last().unwrap_or(&0)),
        ms(percentile(&main.gaps_ns, 0.50)),
        ms(percentile(&main.gaps_ns, 0.99)),
        ms(*main.gaps_ns.last().unwrap_or(&0)),
    );
}

#[test]
#[ignore = "timed: run alone with --release --ignored --nocapture on an idle machine"]
fn preview_at_fifteen_leaves_the_main_reader_alone() {
    let (base, base_published, _) = run(false);
    report("baseline (no preview)", &base, base_published);
    assert_eq!(base.delivered, base_published, "baseline dropped frames");
    assert_eq!(base.gaps_in_seq, 0);

    let (with, published, preview) = run(true);
    report("with preview at 15 fps", &with, published);
    assert_eq!(with.delivered, published, "main reader missed frames");
    assert_eq!(with.gaps_in_seq, 0, "main reader saw a sequence gap");
    assert_eq!(with.reader.expect("stats").skipped, 0);

    let (stats, viewed, seconds) = preview.expect("preview ran");
    let fps = stats.published as f64 / seconds;
    println!(
        "preview: offered {} rate-capped {} queued-then-replaced {} published {} no-buffer {} failed {} \
         readers {}; viewer got {} frames ({} JPEG, avg {} bytes); preview fps over the run {:.2} (source {:.2} s); \
         encode mean {:.3} ms",
        stats.offered,
        stats.rate_capped,
        stats.replaced,
        stats.published,
        stats.no_buffer,
        stats.failed,
        stats.readers,
        viewed.frames,
        viewed.jpeg,
        viewed.bytes.checked_div(viewed.frames.max(1)).unwrap_or(0),
        fps,
        seconds,
        ms(stats.encode_ns.checked_div(stats.published).unwrap_or(0)),
    );
    assert!(viewed.jpeg > 0 && viewed.jpeg == viewed.frames);
    assert!((13.0..=16.0).contains(&fps), "preview fps {fps}");
}

#[cfg(feature = "orion")]
fn summarize_ns(label: &str, samples: &mut [u64]) {
    samples.sort_unstable();
    let n = samples.len().max(1) as u64;
    let avg = samples.iter().copied().sum::<u64>() / n;
    let p50 = percentile(samples, 0.50);
    let p90 = percentile(samples, 0.90);
    let p99 = percentile(samples, 0.99);
    let max = *samples.last().unwrap_or(&0);
    let fps_cap = if avg > 0 { 1e9 / avg as f64 } else { 0.0 };
    println!(
        "{label}: n={} avg={:.3}ms p50={:.3}ms p90={:.3}ms p99={:.3}ms max={:.3}ms (cap={:.1} fps)",
        samples.len(),
        ms(avg),
        ms(p50),
        ms(p90),
        ms(p99),
        ms(max),
        fps_cap,
    );
}

#[cfg(feature = "orion")]
fn fill_textured_nv12(y: &mut [u8], uv: &mut [u8], width: usize, height: usize, seed: u8) {
    // Realistic natural-scene-like gradients + soft blocks (encodes to ~20 KB at 640x400 and
    // ~55 KB at 1280x800 at quality 60, well within MAX_JPEG_BYTES).
    for row in 0..height {
        let base = row * width;
        let ry = (row * 220 / height.max(1)) as i32;
        let band = if ((row >> 5) & 1) == 0 { 12 } else { -12 };
        for col in 0..width {
            let rx = (col * 180 / width.max(1)) as i32;
            let checker = if (((col >> 5) ^ (row >> 5)) & 1) == 0 {
                16
            } else {
                -16
            };
            let ripple = (((col >> 3) + (row >> 3)) & 7) as i32 * 2;
            let v = (32 + (rx + ry) / 2 + band + checker + ripple + i32::from(seed & 15))
                .clamp(16, 235) as u8;
            y[base + col] = v;
        }
    }
    let cw = width / 2;
    let ch = height / 2;
    for row in 0..ch {
        let base = row * width;
        for col in 0..cw {
            uv[base + col * 2] = (104 + ((col * 48) / cw.max(1))) as u8;
            uv[base + col * 2 + 1] = (104 + ((row * 48) / ch.max(1))) as u8;
        }
    }
}

#[cfg(feature = "orion")]
#[test]
#[ignore = "timed: run alone with --release --all-features --test all -- proof::preview_at_120_fps_throughput_audit --ignored --nocapture"]
fn preview_at_120_fps_throughput_audit() {
    use orion::topics::FieldId;
    use orion::{Address, Orion};
    use styx_format::{FourCc, MediaFormat, Resolution};
    use styx_frame::{FrameEntry, packed_layouts};
    use styx_jpeg::{JpegEncoder, PlanarInput};
    use styx_preview::{MAX_JPEG_BYTES, OrionTarget, PreviewHeader};

    // 1) Pure JPEG encode benchmark (realistic textured NV12, quality 60).
    for (w, h) in [(640usize, 400usize), (1280, 800)] {
        let mut y = vec![0u8; w * h];
        let mut uv = vec![0u8; w * h / 2];
        fill_textured_nv12(&mut y, &mut uv, w, h, 17);
        let mut encoder = JpegEncoder::new(60);
        let mut out = vec![0u8; 512 * 1024];
        let input = PlanarInput::Nv12 {
            y: &y,
            uv: &uv,
            width: w,
            height: h,
            y_stride: w,
            uv_stride: w,
        };
        // Warmup.
        let mut jpeg_len = 0usize;
        for _ in 0..10 {
            jpeg_len = encoder.encode_fixed(&input, &mut out).expect("encode");
        }
        let mut times = Vec::with_capacity(300);
        for _ in 0..300 {
            let t0 = Instant::now();
            jpeg_len = encoder.encode_fixed(&input, &mut out).expect("encode");
            times.push(t0.elapsed().as_nanos() as u64);
        }
        summarize_ns(
            &format!(
                "jpeg_encode NV12 {w}x{h} q=60 ({jpeg_len} B, backend={:?})",
                encoder.backend()
            ),
            &mut times,
        );
    }

    // 2) Full Preview::orion end-to-end throughput at 120 FPS (1280x800 NV12 source).
    for (label, scale_w) in [("1280x800->640x400", 640u32), ("1280x800 native", 1280u32)] {
        let dir = tempfile::tempdir().expect("dir");
        let socket = dir.path().join("orion.sock");
        let (started, _stop) = common::orion::comm_core(socket.clone());
        started.recv().expect("comm core");

        let (sw, sh) = (1280u32, 800u32);
        let mut producer = source(sw, sh, 8);
        let mut reader = connect(&mut producer);
        let config = PreviewConfig::new(sw, sh)
            .max_fps(120.0)
            .quality(60)
            .scale_width(scale_w);
        let preview = Preview::<(), Frame>::orion(
            config,
            OrionTarget {
                address: Address::Local(socket.clone()),
                program: "bench".into(),
                topic: "cam0.preview".into(),
                max_bytes: MAX_JPEG_BYTES,
            },
        )
        .expect("preview");

        let viewer = Orion::connect(&Address::Local(socket.clone()), "viewer").expect("viewer");
        let mut sub = viewer.subscribe("cam0.preview").expect("sub");

        // Pre-fill textured frame payload once.
        let mut y_pat = vec![0u8; (sw * sh) as usize];
        let mut uv_pat = vec![0u8; (sw * sh / 2) as usize];
        fill_textured_nv12(&mut y_pat, &mut uv_pat, sw as usize, sh as usize, 31);
        let format =
            MediaFormat::with_defaults(FourCc::NV12, Resolution::new(sw, sh).expect("res"));
        let layouts = packed_layouts(FourCc::NV12, sw, sh, None, None).expect("layouts");

        // Wait until subscriber is live and has received its first sample.
        let mut seq = 0u64;
        common::orion::wait_until("first sample", || {
            seq += 1;
            if let Ok(mut lease) = producer.begin(FrameEntry::new(seq, now_ns(), format, layouts)) {
                {
                    let mut w = lease.write().expect("write");
                    let bytes = w.bytes();
                    let y_len = y_pat.len();
                    bytes[..y_len].copy_from_slice(&y_pat);
                    bytes[y_len..y_len + uv_pat.len()].copy_from_slice(&uv_pat);
                }
                producer.publish(lease).expect("publish");
                let frame = common::next_frame(&mut reader);
                let share = frame.lease().share();
                preview.offer_held_meta(frame, &share, common::orion::META);
            }
            let _ = sub.wait(Duration::from_millis(5));
            sub.latest(FieldId(0)).is_some()
        });

        let before = preview.stats();
        let total_frames = 240u64; // 2.0 seconds at 120 FPS
        let interval_ns = 8_333_333u64;
        let run_start = Instant::now();
        let mut prev_pub = before.published;
        let mut prev_enc = before.encode_ns;
        let mut enc_samples = Vec::with_capacity(total_frames as usize);

        for i in 0..total_frames {
            let due = run_start + Duration::from_nanos(i * interval_ns);
            while Instant::now() < due {
                let rem = due.saturating_duration_since(Instant::now());
                if rem > Duration::from_micros(300) {
                    thread::sleep(rem - Duration::from_micros(200));
                } else {
                    std::hint::spin_loop();
                }
            }
            seq += 1;
            if let Ok(mut lease) = producer.begin(FrameEntry::new(seq, now_ns(), format, layouts)) {
                {
                    let mut w = lease.write().expect("write");
                    let bytes = w.bytes();
                    let y_len = y_pat.len();
                    bytes[..y_len].copy_from_slice(&y_pat);
                    bytes[y_len..y_len + uv_pat.len()].copy_from_slice(&uv_pat);
                }
                producer.publish(lease).expect("publish");
                let frame = common::next_frame(&mut reader);
                let share = frame.lease().share();
                preview.offer_held_meta(frame, &share, common::orion::META);
            }
            let _ = viewer.pump(Duration::ZERO);
            let s = preview.stats();
            if s.published > prev_pub {
                let dp = s.published - prev_pub;
                let de = s.encode_ns - prev_enc;
                enc_samples.push(de / dp);
                prev_pub = s.published;
                prev_enc = s.encode_ns;
            }
        }
        let elapsed = run_start.elapsed();
        thread::sleep(Duration::from_millis(50));
        let _ = viewer.pump(Duration::ZERO);
        let after = preview.stats();
        let delta_pub = after.published - before.published;
        let delta_off = after.offered - before.offered;
        let delta_rep = after.replaced - before.replaced;
        let delta_cap = after.rate_capped - before.rate_capped;
        let delta_bytes = after.jpeg_bytes - before.jpeg_bytes;
        let achieved_fps = delta_pub as f64 / elapsed.as_secs_f64();
        let avg_frame_b = delta_bytes.checked_div(delta_pub).unwrap_or(0);
        let mbps = (delta_bytes as f64 * 8.0) / elapsed.as_secs_f64() / 1_000_000.0;
        let latest = sub.latest(FieldId(0)).expect("latest");
        let (hdr, _) = PreviewHeader::read(latest.payload).expect("hdr");
        println!(
            "orion_preview {label} ({}x{}): offered={delta_off} published={delta_pub} replaced={delta_rep} \
             rate_capped={delta_cap} too_big={} achieved_fps={achieved_fps:.2} avg_jpeg={}B bw={mbps:.2}Mbps",
            hdr.width,
            hdr.height,
            after.too_big - before.too_big,
            avg_frame_b,
        );
        summarize_ns(&format!("orion_preview_emit {label}"), &mut enc_samples);
    }
}
