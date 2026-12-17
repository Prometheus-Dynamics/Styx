//! Reproducible performance benchmark harness for Styx's hot streaming, SIMD, JPEG, ISP, and
//! control-plane paths. Run in release mode:
//!
//! ```text
//! cargo run --release --locked -p styx-measure --example perf_bench
//! ```

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use styx_controls::{FrameMetadata, WIRE_BYTES};
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FramePool, Layouts, PlaneLayout};
use styx_jpeg::{JpegEncoder, PlanarInput};
use styx_preview::{Preview, PreviewConfig};
use styx_socket::{Limits, Producer, ProducerConfig, Reader};

struct Stats {
    avg_ns: f64,
    p50_ns: u64,
    p90_ns: u64,
    p99_ns: u64,
    max_ns: u64,
    samples: usize,
}

fn summarize(samples: &mut [u64]) -> Stats {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let sum: u128 = samples.iter().map(|&x| u128::from(x)).sum();
    let n = samples.len();
    let pct = |p: usize| samples[((n - 1) * p) / 100];
    Stats {
        avg_ns: sum as f64 / n as f64,
        p50_ns: pct(50),
        p90_ns: pct(90),
        p99_ns: pct(99),
        max_ns: samples[n - 1],
        samples: n,
    }
}

fn print_row(name: &str, s: &Stats, unit: &str, extra: &str) {
    let div = match unit {
        "us" => 1_000.0,
        "ms" => 1_000_000.0,
        _ => 1.0,
    };
    println!(
        "{name:<34} | {avg:>8.2} | {p50:>8.2} | {p90:>8.2} | {p99:>8.2} | {max:>8.2} {unit:<2} | n={n:<4} {extra}",
        avg = s.avg_ns / div,
        p50 = s.p50_ns as f64 / div,
        p90 = s.p90_ns as f64 / div,
        p99 = s.p99_ns as f64 / div,
        max = s.max_ns as f64 / div,
        n = s.samples,
    );
}

fn attach_pair(producer: &mut Producer, limits: Limits) -> Reader {
    let (a, b) = UnixStream::pair().expect("unix pair");
    let plan = producer.handshake_plan().expect("plan");
    let h = thread::spawn(move || plan.run(a, limits, Duration::from_secs(5)).expect("run"));
    let reader = Reader::connect(b).expect("connect");
    let accepted = h.join().expect("join");
    producer.attach(accepted).expect("attach");
    reader
}

/// Bench 1: Producer multi-subscriber fan-out (`begin + publish_with + reclaim + stats`) with 3
/// concurrent readers (fast CV reader, medium ML reader, slow preview-like reader).
fn bench_socket_fanout() {
    let w = 1280usize;
    let h = 800usize;
    let y_len = w * h;
    let uv_len = w * h / 2;
    let payload = y_len + uv_len;
    let mut producer = Producer::new(ProducerConfig {
        payload,
        buffers: 8,
        history: 8,
    })
    .expect("producer");
    producer.set_reserve(2);
    producer.set_keep(4);

    let mut r_fast = attach_pair(&mut producer, Limits::default());
    let mut r_med = attach_pair(&mut producer, Limits::default());
    let mut r_slow = attach_pair(&mut producer, Limits::default());

    let stop = Arc::new(AtomicBool::new(false));
    let fast_delivered = Arc::new(AtomicU64::new(0));
    let med_delivered = Arc::new(AtomicU64::new(0));
    let slow_delivered = Arc::new(AtomicU64::new(0));

    let s1 = Arc::clone(&stop);
    let c1 = Arc::clone(&fast_delivered);
    let t_fast = thread::spawn(move || {
        while !s1.load(Ordering::Relaxed) {
            match r_fast.next_frame() {
                Ok(Some(frame)) => {
                    c1.fetch_add(1, Ordering::Relaxed);
                    drop(frame);
                }
                Ok(None) => {
                    let _ = r_fast.wait(Some(Duration::from_millis(2)));
                }
                Err(_) => break,
            }
        }
    });

    let s2 = Arc::clone(&stop);
    let c2 = Arc::clone(&med_delivered);
    let t_med = thread::spawn(move || {
        while !s2.load(Ordering::Relaxed) {
            match r_med.latest() {
                Ok(Some(frame)) => {
                    c2.fetch_add(1, Ordering::Relaxed);
                    drop(frame);
                }
                Ok(None) => {
                    let _ = r_med.wait(Some(Duration::from_millis(2)));
                }
                Err(_) => break,
            }
        }
    });

    let s3 = Arc::clone(&stop);
    let c3 = Arc::clone(&slow_delivered);
    let t_slow = thread::spawn(move || {
        while !s3.load(Ordering::Relaxed) {
            match r_slow.latest() {
                Ok(Some(frame)) => {
                    c3.fetch_add(1, Ordering::Relaxed);
                    // Simulate a slow secondary consumer that holds a frame briefly (1 ms) before releasing.
                    thread::sleep(Duration::from_micros(500));
                    drop(frame);
                }
                Ok(None) => {
                    let _ = r_slow.wait(Some(Duration::from_millis(2)));
                }
                Err(_) => break,
            }
        }
    });

    let media = MediaFormat::new(
        FourCc::NV12,
        Resolution::new(w as u32, h as u32).unwrap(),
        ColorSpace::Bt709,
        ColorRange::Limited,
    );
    let layouts = Layouts::new(&[
        PlaneLayout::new(0, w, y_len),
        PlaneLayout::new(y_len, w, uv_len),
    ])
    .unwrap();
    let meta = FrameMetadata::default();
    let mut blob = [0u8; WIRE_BYTES];
    let blob_len = meta.to_bytes(&mut blob);

    let warmup = 100usize;
    let iters = 2000usize;
    let mut times = Vec::with_capacity(iters);
    let mut drops = 0u64;
    for i in 0..(warmup + iters) {
        let t0 = Instant::now();
        let entry = FrameEntry::new(i as u64, styx_socket::clock_ns(), media, layouts);
        match producer.begin(entry) {
            Ok(lease) => {
                let _ = producer.publish_with(lease, &blob[..blob_len]);
                producer.reclaim();
                let _ = producer.stats();
            }
            Err(_) => {
                drops += 1;
                producer.reclaim();
            }
        }
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= warmup {
            times.push(dt);
        }
    }

    stop.store(true, Ordering::Relaxed);
    producer.close();
    t_fast.join().unwrap();
    t_med.join().unwrap();
    t_slow.join().unwrap();

    let s = summarize(&mut times);
    print_row(
        "socket_fanout_3_readers",
        &s,
        "ns",
        &format!(
            "drops={drops} fast={} med={} slow={}",
            fast_delivered.load(Ordering::Relaxed),
            med_delivered.load(Ordering::Relaxed),
            slow_delivered.load(Ordering::Relaxed),
        ),
    );
}

/// Bench 2: `Preview::offer` producer-side latency at 120 Hz timestamps with an active 15 fps
/// preview worker encoding NV12 1280x800 -> 640x400 JPEG concurrently.
fn bench_preview_offer_120hz() {
    let (w, h) = (1280usize, 800usize);
    let y_len = w * h;
    let uv_len = w * h / 2;
    let pool = FramePool::<()>::host(4, BufferSize::new(y_len + uv_len, 0)).expect("pool");
    let media = MediaFormat::new(
        FourCc::NV12,
        Resolution::new(w as u32, h as u32).unwrap(),
        ColorSpace::Bt601,
        ColorRange::Full,
    );
    let layouts = Layouts::new(&[
        PlaneLayout::new(0, w, y_len),
        PlaneLayout::new(y_len, w, uv_len),
    ])
    .unwrap();
    let mut frame = pool
        .acquire_at(0, FrameEntry::new(1, 0, media, layouts))
        .expect("lease");
    {
        let mut wr = frame.write().unwrap();
        let y = wr.plane(0).unwrap().data;
        for (i, b) in y.iter_mut().enumerate() {
            *b = ((i * 7 + (i >> 8) * 13) & 0xFF) as u8;
        }
        let uv = wr.plane(1).unwrap().data;
        for (i, b) in uv.iter_mut().enumerate() {
            *b = (128u8).wrapping_add((i & 0x3F) as u8);
        }
    }

    let preview = Preview::<()>::new(
        PreviewConfig::new(w as u32, h as u32)
            .max_fps(15.0)
            .quality(70)
            .scale_width(640),
    )
    .expect("preview");
    let (a, b) = UnixStream::pair().expect("pair");
    preview.attach(a);
    let mut reader = Reader::connect(b).expect("reader");
    let stop = Arc::new(AtomicBool::new(false));
    let s1 = Arc::clone(&stop);
    let drain = thread::spawn(move || {
        while !s1.load(Ordering::Relaxed) {
            match reader.latest() {
                Ok(Some(f)) => drop(f),
                Ok(None) => {
                    let _ = reader.wait(Some(Duration::from_millis(5)));
                }
                Err(_) => break,
            }
        }
    });

    // Offer 1200 frames spaced by 8.333ms timestamps while the preview thread encodes at 15 fps.
    let warmup = 60usize;
    let iters = 1200usize;
    let mut times = Vec::with_capacity(iters);
    let mut ts = 1_000_000_000u64;
    for i in 0..(warmup + iters) {
        let mut lease = pool
            .acquire_at((i % 2) + 1, FrameEntry::new(i as u64, ts, media, layouts))
            .unwrap_or_else(|_| frame.share());
        if lease.buffer_index() != 0 {
            // Re-stamp frame 0 by acquiring another share if busy; just use frame 0 for zero-copy offer.
            drop(lease);
            lease = frame.share();
        }
        // Create distinct timestamp leases via pool slots 1..3 when free, else reuse slot 0 with updated ts.
        let offer_lease = if let Ok(l) =
            pool.acquire_at(1 + (i % 3), FrameEntry::new(i as u64, ts, media, layouts))
        {
            l
        } else {
            lease
        };
        let t0 = Instant::now();
        let _ = preview.offer(&offer_lease);
        let dt = t0.elapsed().as_nanos() as u64;
        drop(offer_lease);
        if i >= warmup {
            times.push(dt);
        }
        ts += 8_333_333;
        // Pace slightly so worker thread runs concurrently during the benchmark.
        if i % 8 == 0 {
            thread::sleep(Duration::from_micros(200));
        }
    }

    stop.store(true, Ordering::Relaxed);
    let pstats = preview.stats();
    drop(preview);
    drain.join().unwrap();

    let s = summarize(&mut times);
    print_row(
        "preview_offer_120hz",
        &s,
        "ns",
        &format!(
            "pub={} cap={} rep={}",
            pstats.published, pstats.rate_capped, pstats.replaced
        ),
    );
}

/// Bench 3: SIMD box2 downscale (1280x800 NV12 -> 640x400 NV12) and JPEG encode (NV12 640x400 &
/// 1280x800) + YUYV 1280x800 -> 640x400 preview JPEG encode.
fn bench_simd_and_jpeg() {
    let (w, h) = (1280usize, 800usize);
    let mut y = vec![0u8; w * h];
    let mut uv = vec![0u8; w * h / 2];
    for (i, b) in y.iter_mut().enumerate() {
        let x = i % w;
        let row = i / w;
        *b = ((x.wrapping_mul(3) ^ row.wrapping_mul(5)).wrapping_add((x >> 2) + (row >> 2))) as u8;
    }
    for (i, b) in uv.iter_mut().enumerate() {
        *b = (112u8).wrapping_add(((i * 5) & 0x3F) as u8);
    }

    // 3a: NV12 1280x800 -> 640x400 box2 downscale via styx-simd
    let (dw, dh) = (w / 2, h / 2);
    let mut dy = vec![0u8; dw * dh];
    let mut duv = vec![0u8; dw * dh / 2];
    let mut times = Vec::with_capacity(300);
    let mut backend = styx_simd::SimdBackend::Scalar;
    for i in 0..320 {
        let t0 = Instant::now();
        for oy in 0..dh {
            backend = styx_simd::box2_row(
                &y[(oy * 2) * w..],
                &y[(oy * 2 + 1) * w..],
                &mut dy[oy * dw..(oy + 1) * dw],
                dw,
            );
        }
        for oy in 0..(dh / 2) {
            styx_simd::box2_uv_row(
                &uv[(oy * 2) * w..],
                &uv[(oy * 2 + 1) * w..],
                &mut duv[oy * dw..(oy + 1) * dw],
                dw / 2,
            );
        }
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row(
        "simd_box2_nv12_1280x800",
        &s,
        "us",
        &format!("backend={}", backend.label()),
    );

    // 3b: JPEG encode NV12 640x400 (typical live preview size)
    let mut enc = JpegEncoder::new(70);
    let mut out = vec![0u8; 512 * 1024];
    let input_640 = PlanarInput::Nv12 {
        y: &dy,
        uv: &duv,
        width: dw,
        height: dh,
        y_stride: dw,
        uv_stride: dw,
    };
    let mut jpeg_len = 0usize;
    times.clear();
    for i in 0..320 {
        let t0 = Instant::now();
        jpeg_len = enc.encode_fixed(&input_640, &mut out).expect("jpeg 640");
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row(
        "jpeg_encode_nv12_640x400",
        &s,
        "us",
        &format!("bytes={jpeg_len} backend={}", enc.backend().label()),
    );

    // 3c: JPEG encode NV12 1280x800 (full sensor preview size)
    let input_1280 = PlanarInput::Nv12 {
        y: &y,
        uv: &uv,
        width: w,
        height: h,
        y_stride: w,
        uv_stride: w,
    };
    times.clear();
    for i in 0..170 {
        let t0 = Instant::now();
        jpeg_len = enc.encode_fixed(&input_1280, &mut out).expect("jpeg 1280");
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row(
        "jpeg_encode_nv12_1280x800",
        &s,
        "us",
        &format!("bytes={jpeg_len} backend={}", enc.backend().label()),
    );

    // 3d: Full preview pipeline on YUYV 1280x800 -> 640x400 JPEG (measures YUYV box2-to-I420 + JPEG)
    let yuyv_len = w * h * 2;
    let yuyv_pool = FramePool::<()>::host(2, BufferSize::new(yuyv_len, 0)).expect("yuyv pool");
    let yuyv_media = MediaFormat::new(
        FourCc::YUYV,
        Resolution::new(w as u32, h as u32).unwrap(),
        ColorSpace::Bt601,
        ColorRange::Full,
    );
    let yuyv_layouts = Layouts::new(&[PlaneLayout::new(0, w * 2, yuyv_len)]).unwrap();
    let mut yuyv_frame = yuyv_pool
        .acquire_at(0, FrameEntry::new(1, 0, yuyv_media, yuyv_layouts))
        .expect("yuyv lease");
    {
        let mut wr = yuyv_frame.write().unwrap();
        let data = wr.plane(0).unwrap().data;
        for (i, b) in data.iter_mut().enumerate() {
            *b = ((i * 7 + (i >> 7) * 11) & 0xFF) as u8;
        }
    }
    let preview = Preview::<()>::new(
        PreviewConfig::new(w as u32, h as u32)
            .max_fps(1000.0)
            .quality(70)
            .scale_width(640),
    )
    .expect("yuyv preview");
    let (a, b) = UnixStream::pair().expect("pair");
    preview.attach(a);
    let mut reader = Reader::connect(b).expect("reader");
    times.clear();
    let mut ts = 1_000_000_000u64;
    for i in 0..80 {
        let l = yuyv_pool
            .acquire_at(1, FrameEntry::new(i as u64, ts, yuyv_media, yuyv_layouts))
            .unwrap_or_else(|_| yuyv_frame.share());
        if l.buffer_index() == 1 {
            // copy pattern once isn't needed for timing; use frame 0 directly after first warmup
            drop(l);
        }
        // Offer frame 0 with monotonic timestamps via a fresh lease on slot 0? Since slot 0 is
        // borrowed by `yuyv_frame`, let's just drop `yuyv_frame` and re-acquire slot 0 per iter!
        drop(yuyv_frame);
        let l0 = yuyv_pool
            .acquire_at(0, FrameEntry::new(i as u64, ts, yuyv_media, yuyv_layouts))
            .expect("slot 0");
        let t0 = Instant::now();
        let _ = preview.offer(&l0);
        drop(l0);
        loop {
            match reader.next_frame().expect("read") {
                Some(f) => {
                    let dt = t0.elapsed().as_nanos() as u64;
                    drop(f);
                    if i >= 10 {
                        times.push(dt);
                    }
                    break;
                }
                None => {
                    let _ = reader.wait(Some(Duration::from_millis(50)));
                }
            }
        }
        // Wait briefly until preview worker releases slot 0.
        loop {
            if let Ok(re) =
                yuyv_pool.acquire_at(0, FrameEntry::new(i as u64, ts, yuyv_media, yuyv_layouts))
            {
                yuyv_frame = re;
                break;
            }
            thread::yield_now();
        }
        ts += 10_000_000;
    }
    let s = summarize(&mut times);
    print_row(
        "preview_yuyv_1280x800_to_640",
        &s,
        "us",
        &format!("pub={}", preview.stats().published),
    );
}

/// Bench 4: Control socket `list` polling latency under live simulated 120 Hz camera streaming +
/// concurrent frame delivery jitter.
fn bench_control_list_under_stream() {
    use lemnos_camera_sim::synth::SynthSensor;
    use lemnos_camera_sim::{Memory, Pace, Sim};
    use styx_native_run::Clock;
    use styx_select::listing::{LibcameraLister, ListError, Listed, V4l2Lister};
    use styx_service::{Config, Daemon, Deps, Discard, Listers, Service, camera_socket};

    struct FastClock;
    impl Clock for FastClock {
        fn now(&self) -> Duration {
            Duration::ZERO
        }
        fn wait(&self, _for: Duration, _cancel: &AtomicBool) {
            thread::sleep(Duration::from_millis(2));
        }
    }
    #[derive(Debug)]
    struct NoLister;
    impl V4l2Lister for NoLister {
        fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
            Ok(Vec::new())
        }
    }
    impl LibcameraLister for NoLister {
        fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
            Ok(Vec::new())
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(SynthSensor::default())
        .start()
        .expect("sim");
    let camera = "lemnos:cam0-sensor";
    let text = format!(
        "socket_dir = \"{}\"\nlemnos_socket = \"{}\"\nscan_ms = 100\n\
         [camera.\"{camera}\"]\nwidth = 320\nheight = 40\nfps_milli = 120000\nexposure_us = 4000\n",
        dir.path().display(),
        sim.socket().display()
    );
    let cfg = Config::parse(&text).expect("config");
    let deps = Deps {
        clock: Arc::new(FastClock),
        listers: Listers {
            native: Arc::new(Daemon::new(sim.socket().to_path_buf())),
            libcamera: Arc::new(NoLister),
            v4l2: Arc::new(NoLister),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(cfg, deps).expect("service");
    let control_path = service.control_socket().to_path_buf();
    let cam_sock = camera_socket(dir.path(), camera);

    // Wait until the simulated camera publishes frames on its socket.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let lines = styx_measure::control::ask(&control_path, "list").unwrap_or_default();
        if lines
            .iter()
            .any(|l| l.contains("state=streaming") && l.contains("publish=publishing"))
            && cam_sock.exists()
        {
            break;
        }
        assert!(Instant::now() < deadline, "camera did not publish");
        thread::sleep(Duration::from_millis(20));
    }

    let stream = UnixStream::connect(&cam_sock).expect("connect cam");
    let mut reader = Reader::connect(stream).expect("reader");
    let stop = Arc::new(AtomicBool::new(false));
    let frames_seen = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let s1 = Arc::clone(&stop);
    let f1 = Arc::clone(&frames_seen);
    let reader_thread = thread::spawn(move || {
        let mut gaps = Vec::with_capacity(512);
        let mut last: Option<Instant> = None;
        while !s1.load(Ordering::Relaxed) {
            match reader.next_frame() {
                Ok(Some(f)) => {
                    let now = Instant::now();
                    if let Some(prev) = last {
                        gaps.push(now.duration_since(prev).as_nanos() as u64);
                        f1.fetch_add(1, Ordering::Relaxed);
                    }
                    last = Some(now);
                    drop(f);
                }
                Ok(None) => {
                    let _ = reader.wait(Some(Duration::from_millis(5)));
                }
                Err(_) => break,
            }
        }
        gaps
    });

    // Wait until a few frames flow.
    thread::sleep(Duration::from_millis(150));

    // Issue 200 sequential `list` queries (new connection per request, matching ControlClient),
    // then keep polling `list` until at least 200 inter-frame gaps are recorded at 120 Hz so the
    // inter-frame P99/MAX has high statistical confidence even when `list` is sub-100 us.
    let mut list_times = Vec::with_capacity(200);
    let mut i = 0usize;
    let poll_deadline = Instant::now() + Duration::from_secs(5);
    while i < 220 || (frames_seen.load(Ordering::Relaxed) < 200 && Instant::now() < poll_deadline) {
        let t0 = Instant::now();
        let mut sock = UnixStream::connect(&control_path).expect("connect control");
        writeln!(sock, "list").expect("write");
        sock.flush().expect("flush");
        let mut br = BufReader::new(sock);
        let mut line = String::new();
        loop {
            line.clear();
            let n = br.read_line(&mut line).expect("read");
            if n == 0 || line == "ok\n" || line.starts_with("err ") {
                break;
            }
        }
        let dt = t0.elapsed().as_nanos() as u64;
        if (20..220).contains(&i) {
            list_times.push(dt);
        }
        i += 1;
    }

    stop.store(true, Ordering::Relaxed);
    let mut gaps = reader_thread.join().expect("reader join");
    service.shutdown();
    drop(sim);

    let sl = summarize(&mut list_times);
    print_row("control_list_new_conn", &sl, "us", "");
    if !gaps.is_empty() {
        let sg = summarize(&mut gaps);
        print_row(
            "sim_120hz_interframe_gap",
            &sg,
            "us",
            &format!("list_polls={i}"),
        );
    }
}

/// Bench 5: `Preview::offer` when 0 watchers/readers are attached (must skip capture/encode/copy).
fn bench_preview_idle_0_watchers() {
    let (w, h) = (1280usize, 800usize);
    let y_len = w * h;
    let uv_len = w * h / 2;
    let pool = FramePool::<()>::host(4, BufferSize::new(y_len + uv_len, 0)).expect("pool");
    let media = MediaFormat::new(
        FourCc::NV12,
        Resolution::new(w as u32, h as u32).unwrap(),
        ColorSpace::Bt601,
        ColorRange::Full,
    );
    let layouts = Layouts::new(&[
        PlaneLayout::new(0, w, y_len),
        PlaneLayout::new(y_len, w, uv_len),
    ])
    .unwrap();
    let mut frame = pool
        .acquire_at(0, FrameEntry::new(1, 0, media, layouts))
        .expect("lease");
    {
        let mut wr = frame.write().unwrap();
        wr.plane(0).unwrap().data.fill(128);
        wr.plane(1).unwrap().data.fill(128);
    }

    let preview = Preview::<()>::new(
        PreviewConfig::new(w as u32, h as u32)
            .max_fps(15.0)
            .quality(70)
            .scale_width(640),
    )
    .expect("preview");

    let warmup = 60usize;
    let iters = 1200usize;
    let mut times = Vec::with_capacity(iters);
    let mut ts = 1_000_000_000u64;
    for i in 0..(warmup + iters) {
        let offer_lease = pool
            .acquire_at(1 + (i % 3), FrameEntry::new(i as u64, ts, media, layouts))
            .unwrap_or_else(|_| frame.share());
        let t0 = Instant::now();
        let _ = preview.offer(&offer_lease);
        let dt = t0.elapsed().as_nanos() as u64;
        drop(offer_lease);
        if i >= warmup {
            times.push(dt);
        }
        ts += 8_333_333;
    }
    thread::sleep(Duration::from_millis(20));
    let stats = preview.stats();
    let s = summarize(&mut times);
    print_row(
        "preview_idle_0_watchers",
        &s,
        "ns",
        &format!(
            "pub={} off={} cap={} rep={}",
            stats.published, stats.offered, stats.rate_capped, stats.replaced
        ),
    );
}

/// Bench 6: `styx-aaa` raw Bayer stats accumulation + Bayesian AWB / adaptive ALSC pipeline step.
fn bench_aaa() {
    use styx_aaa::tuning::{AlscCalibration, AlscTuning, AwbMode, AwbPrior, AwbTuning};
    use styx_aaa::{
        BayerStats, BayerStatsConfig, CameraConfig, Cfa, FrameMetadata, Pipeline, Pwl, Statistics,
        Tuning,
    };

    let (w, h) = (1280usize, 800usize);
    let mut bayer = BayerStats::new(BayerStatsConfig::new(w as u32, h as u32, Cfa::Rggb, 8), 16);
    let mut frame = vec![0u8; w * h];
    for y in 0..h {
        let row = &mut frame[y * w..(y + 1) * w];
        for (x, px) in row.iter_mut().enumerate() {
            let v = 24u32 + (((x * 3 + y * 5) ^ (x >> 2)) & 0x7F) as u32;
            *px = v as u8;
        }
    }
    let mut stats = Statistics::default();
    let mut times = Vec::with_capacity(200);
    for i in 0..220 {
        let t0 = Instant::now();
        bayer.reset();
        for y in 0..h {
            if bayer.wants(y) {
                bayer.add_row_u8(y, &frame[y * w..(y + 1) * w]);
            }
        }
        bayer.finish_into(&mut stats);
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row(
        "aaa_bayer_stats_1280x800",
        &s,
        "us",
        &format!("quads={}", bayer.quads()),
    );

    // Prepare Bayesian AWB + 32x32 adaptive ALSC pipeline (forced every frame via startup_frames).
    let mut modes = std::collections::BTreeMap::new();
    modes.insert("auto".into(), AwbMode { lo: 2500.0, hi: 8000.0 });
    let awb = AwbTuning {
        bayes: true,
        ct_curve: vec![
            [2860.0, 0.9514, 0.4156],
            [3603.0, 0.8305, 0.5251],
            [4650.0, 0.6756, 0.6433],
            [5858.0, 0.6193, 0.6807],
            [7580.0, 0.5019, 0.7495],
        ],
        priors: vec![
            AwbPrior {
                lux: 0.0,
                prior: Pwl::new(vec![(2000.0, 1.0), (3000.0, 0.0), (13000.0, 0.0)]).unwrap(),
            },
            AwbPrior {
                lux: 800.0,
                prior: Pwl::new(vec![(2000.0, 0.0), (6000.0, 2.0), (13000.0, 2.0)]).unwrap(),
            },
        ],
        modes,
        default_mode: "auto".into(),
        frame_period: 1,
        startup_frames: 500,
        ..AwbTuning::default()
    };
    let ones = vec![1.0; 32 * 32];
    let alsc = AlscTuning {
        grid: (32, 32),
        calibrations_cr: vec![
            AlscCalibration { ct: 3000.0, table: ones.clone() },
            AlscCalibration { ct: 6500.0, table: ones.clone() },
        ],
        calibrations_cb: vec![
            AlscCalibration { ct: 3000.0, table: ones.clone() },
            AlscCalibration { ct: 6500.0, table: ones },
        ],
        frame_period: 1,
        startup_frames: 500,
        n_iter: Some(80),
        threshold: 1e-12,
        ..AlscTuning::default()
    };
    let tuning = Tuning {
        awb: Some(awb),
        alsc: Some(alsc),
        ..Tuning::default()
    };
    let mut pipeline = Pipeline::from_tuning(&tuning).expect("pipeline");
    pipeline.prepare(&CameraConfig::default()).expect("prepare");
    let mut meta = FrameMetadata::new(
        1,
        Duration::from_millis(10),
        2.0,
        Duration::from_micros(8333),
    );
    meta.lux = Some(300.0);

    times.clear();
    for i in 0..220 {
        meta.frame = i as u64 + 1;
        let t0 = Instant::now();
        let params = pipeline.process(&stats, &meta);
        std::hint::black_box(params.colour_gains);
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row("aaa_awb_alsc_step", &s, "us", "grid=32x32 n_iter=80");
}

/// Bench 7: `styx_simd::mcu` NV12 90° and 180° rotations at 1280x800 (`Y` R8 + `UV` RGB565).
fn bench_simd_rotation() {
    let (w, h) = (1280usize, 800usize);
    let src_y = vec![0x5Au8; w * h];
    let src_uv = vec![0x80u8; (w / 2) * (h / 2) * 2];
    let mut dst_y = vec![0u8; w * h];
    let mut dst_uv = vec![0u8; (w / 2) * (h / 2) * 2];

    let mut times = Vec::with_capacity(200);
    for i in 0..220 {
        let t0 = Instant::now();
        styx_simd::mcu::rotate90_cw_r8(&src_y, w, h, w, &mut dst_y, h);
        styx_simd::mcu::rotate90_cw_rgb565(&src_uv, w / 2, h / 2, w, &mut dst_uv, h);
        std::hint::black_box(dst_y[0]);
        std::hint::black_box(dst_uv[0]);
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row("simd_rotate90_nv12_1280x800", &s, "us", "r8+rgb565");

    times.clear();
    for i in 0..220 {
        let t0 = Instant::now();
        styx_simd::mcu::rotate180_r8(&src_y, w, &mut dst_y, w, w, h);
        styx_simd::mcu::rotate180_rgb565(&src_uv, w, &mut dst_uv, w, w / 2, h / 2);
        std::hint::black_box(dst_y[0]);
        std::hint::black_box(dst_uv[0]);
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row("simd_rotate180_nv12_1280x800", &s, "us", "r8+rgb565");
}

/// Bench 8: `styx_soft::SoftIsp` RAW10 1280x800 -> half NV12 + mono U8 stats pass.
fn bench_soft_isp() {
    use styx_soft::{CfaPattern, IspParams, OutputBuffers, RawFormat, RawPacking, Scale, SoftIsp};

    let (w, h) = (1280u32, 800u32);
    let fmt = RawFormat::new(w, h, CfaPattern::Rggb, RawPacking::Csi2Raw10);
    let stride = fmt.min_stride();
    let raw = vec![0x55u8; stride * h as usize];
    let (ow, oh) = (w as usize / 2, h as usize / 2);
    let mut y_out = vec![0u8; ow * oh];
    let mut uv_out = vec![0u8; ow * oh / 2];

    let mut isp = SoftIsp::new(fmt, IspParams::default()).expect("soft isp");
    let mut times = Vec::with_capacity(150);
    for i in 0..170 {
        let t0 = Instant::now();
        let stats = isp
            .process(
                &raw,
                stride,
                Scale::Half,
                OutputBuffers::Nv12 {
                    y: &mut y_out,
                    y_stride: ow,
                    uv: &mut uv_out,
                    uv_stride: ow,
                },
            )
            .expect("soft process");
        if let Some(st) = stats {
            isp.recycle_stats(st);
        }
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row("soft_isp_raw10_nv12_half", &s, "us", "1280x800->640x400");

    let mono_fmt = RawFormat::mono(w, h, RawPacking::U8);
    let mono_stride = mono_fmt.min_stride();
    let mono_raw = vec![0x66u8; mono_stride * h as usize];
    let mut y_full = vec![0u8; w as usize * h as usize];
    let mut mono_isp = SoftIsp::new(mono_fmt, IspParams::default()).expect("mono isp");
    times.clear();
    for i in 0..170 {
        let t0 = Instant::now();
        let stats = mono_isp
            .process(
                &mono_raw,
                mono_stride,
                Scale::Full,
                OutputBuffers::Luma {
                    data: &mut y_full,
                    stride: w as usize,
                },
            )
            .expect("mono process");
        if let Some(st) = stats {
            mono_isp.recycle_stats(st);
        }
        let dt = t0.elapsed().as_nanos() as u64;
        if i >= 20 {
            times.push(dt);
        }
    }
    let s = summarize(&mut times);
    print_row("soft_isp_mono_u8_luma_1280x800", &s, "us", "full+stats");
}

fn main() {
    println!(
        "{:<34} | {:>8} | {:>8} | {:>8} | {:>8} | {:>11} | notes",
        "benchmark", "AVG", "P50", "P90", "P99", "MAX"
    );
    println!("{}", "-".repeat(108));
    bench_socket_fanout();
    bench_preview_offer_120hz();
    bench_preview_idle_0_watchers();
    bench_simd_and_jpeg();
    bench_aaa();
    bench_simd_rotation();
    bench_soft_isp();
    bench_control_list_under_stream();
}
