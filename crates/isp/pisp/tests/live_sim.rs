//! The live job path on Lemnos's simulated PiSP back end: `lemnos-camera-sim` runs `lemnosd` in
//! this process with the real `pisp-be` driver over its simulated block, and `styx_pisp::LiveIsp`
//! drives it through the real client and streams.
//!
//! Runs twice: on memfd streams, then on dma-buf streams (`Memory::DmaHeap`) when this host has a
//! usable dma-heap.

use std::path::{Path, PathBuf};
use std::time::Duration;

use lemnos_camera_sim::{Memory as SimMemory, Pace, Sim, SimBuffers};
use lemnos_client::RemoteCaller;
use lemnos_contract_camera_isp::{CameraIsp, IspInput};
use lemnos_contract_camera_receiver::BayerOrder as ContractBayer;
use lemnos_core::Bound;
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{
    BufferSize, FrameEntry, FrameLease, FramePool, MemoryKind, copy_counters, packed_layouts,
};
use styx_lemnos::{Client, DeviceEntry};
use styx_pisp::pisp::format::{compute_stride_align, formats};
use styx_pisp::pisp::uapi::{BayerOrder, ImageFormatConfig};
use styx_pisp::{Geometry, IspSettings, LiveIsp, LiveJob, Output, PispError};

fn dma_buf_case(case: &str) -> bool {
    if SimBuffers::dma_heap().is_some() {
        true
    } else {
        styx_frame::dma_case::unavailable(case, "this host has no usable dma-heap");
        false
    }
}

/// Frames the first case posts, and the frames the busy case adds.
const FRAMES: u64 = 12;
const BUSY_FRAMES: u64 = 3;
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;
const COPY_SITE: &str = "styx-frame: FrameLease::copy_into";

/// The input as the front end gives it: 16-bit Bayer at the input's stride.
fn input_image() -> ImageFormatConfig {
    let mut f = ImageFormatConfig {
        width: WIDTH as u16,
        height: HEIGHT as u16,
        format: formats::BAYER16,
        stride: 0,
        stride2: 0,
    };
    compute_stride_align(&mut f, 16);
    f
}

fn input_len() -> usize {
    input_image().stride as usize * HEIGHT as usize
}

fn geometry() -> Geometry {
    let output = |code, w, h, color, align| Output {
        media: MediaFormat::new(
            code,
            Resolution::new(w, h).expect("non-empty"),
            color,
            ColorRange::Full,
        ),
        stride_align: align,
    };
    Geometry {
        input: input_image(),
        bayer: BayerOrder::Rggb,
        outputs: [
            output(FourCc::NV12, WIDTH, HEIGHT, ColorSpace::Bt601, 64),
            output(FourCc::RGB3, 320, 200, ColorSpace::Srgb, 64),
        ],
        tdn: Some(input_image()),
        slice_at: None,
    }
}

/// The recording's settings and exposures, frame by frame, from the recording's first frame on.
fn recorded_frames(n: usize) -> Vec<(IspSettings, f64)> {
    use std::io::Read as _;
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../algo/controller/tests/data/dev-expected.jsonl.gz");
    let file = std::fs::File::open(path).expect("the controller recording");
    let mut text = String::new();
    flate2::read::GzDecoder::new(file)
        .read_to_string(&mut text)
        .expect("valid gzip");
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .collect();
    let exposure = |sensor: &serde_json::Value| {
        let e = &sensor["exposure"];
        (e["secs"].as_f64().unwrap() + e["nanos"].as_f64().unwrap() / 1e9)
            * sensor["analogue_gain"].as_f64().unwrap()
    };
    let mut expo = exposure(&lines[0]["start"]["sensor"]);
    let mut out = Vec::new();
    for line in lines[1..].iter().take(n) {
        if !line["sensor"].is_null() {
            expo = exposure(&line["sensor"]);
        }
        let isp: IspSettings = serde_json::from_value(line["isp"].clone()).expect("settings");
        let e = expo * isp.flicker;
        out.push((isp, e));
    }
    assert_eq!(out.len(), n, "the recording has the frames asked for");
    out
}

/// A raw frame of the input's size, whose high byte of every 16-bit pixel is `luma_for(identity)`.
fn luma_for(identity: u64) -> u8 {
    ((identity * 29 + 17) & 0xff) as u8
}

fn raw_frame(pool: &FramePool<()>, identity: u64) -> FrameLease<()> {
    let format = MediaFormat::with_defaults(
        FourCc::RG16,
        Resolution::new(WIDTH, HEIGHT).expect("non-empty"),
    );
    let layouts = packed_layouts(FourCc::RG16, WIDTH, HEIGHT, Some(16), None).expect("layout");
    let entry = FrameEntry::new(identity, identity * 33_000_000, format, layouts);
    let mut lease = pool.acquire(entry).expect("a free raw buffer");
    let hi = luma_for(identity);
    {
        let mut planes = lease.write().expect("writable");
        for pair in planes.bytes().as_chunks_mut::<2>().0 {
            pair[0] = 0x55;
            pair[1] = hi;
        }
    }
    lease
}

/// Posts `identity` until it is accepted: a refusal waits for a completion, which is checked and
/// given back (its outputs are dropped) and noted in `done`. Returns how many refusals were made.
fn post_frame(
    live: &mut LiveIsp,
    identity: u64,
    settings: &IspSettings,
    exposure: f64,
    raw: &FrameLease<()>,
    done: &mut Vec<u64>,
) -> usize {
    let mut refused = 0;
    loop {
        match live.post(identity, settings, exposure, raw) {
            Ok(()) => return refused,
            Err(PispError::Busy(why)) => {
                assert!(
                    live.in_flight() > 0,
                    "refused with nothing in flight: {why}"
                );
                refused += 1;
                let job = live.wait().expect("wait").expect("a completion in time");
                done.push(check(job));
            }
            Err(e) => panic!("post {identity}: {e}"),
        }
    }
}

/// Checks the completed job's memory kind and that output 0's NV12 luma carries the input's high
/// byte and chroma 128 (what `lemnos-camera-sim`'s `BeBlock` writes).
fn check(job: LiveJob) -> u64 {
    for lease in &job.outputs {
        assert_eq!(
            lease.memory_kind(),
            MemoryKind::Dmabuf,
            "job {}: outputs are the board's declared dma-buf memory",
            job.identity
        );
    }
    let want_y = luma_for(job.identity);
    let read = job.outputs[0].read().expect("output 0 readable");
    let luma = read.plane(0).expect("luma plane");
    let chroma = read.plane(1).expect("chroma plane");
    assert_eq!(
        luma.row_bytes(0, WIDTH as usize).expect("row 0")[0],
        want_y,
        "job {}: output 0 luma matches input high byte",
        job.identity
    );
    assert_eq!(
        chroma.row_bytes(0, WIDTH as usize).expect("chroma row 0")[0],
        128,
        "job {}: output 0 chroma is neutral 128",
        job.identity
    );
    job.identity
}

fn copies() -> (usize, usize) {
    copy_counters()
        .iter()
        .find(|c| c.site() == COPY_SITE)
        .map_or((0, 0), |c| (c.copies(), c.bytes()))
}

/// The client is handed back, as [`stop_or_start_back_end`]'s is.
fn set_back_end_input(
    socket: &Path,
    width: u32,
    height: u32,
) -> (Client, Bound<dyn CameraIsp, RemoteCaller>) {
    let client = Client::connect(socket, "styx-pisp-test-ctl").expect("connect");
    let mut isp = client.open::<dyn CameraIsp>("cam0-isp").expect("cam0-isp");
    isp.stop().expect("stop cam0-isp");
    isp.set_input(IspInput {
        width,
        height,
        bit_depth: 16,
        bayer: ContractBayer::Rggb,
    })
    .expect("set_input");
    isp.start().expect("start cam0-isp");
    (client, isp)
}

/// The client is handed back: the back end stops when the client that started it goes away.
fn stop_or_start_back_end(
    socket: &Path,
    start: bool,
) -> (Client, Bound<dyn CameraIsp, RemoteCaller>) {
    let client = Client::connect(socket, "styx-pisp-test-ctl").expect("connect");
    let mut isp = client.open::<dyn CameraIsp>("cam0-isp").expect("cam0-isp");
    if start {
        isp.start().expect("start cam0-isp");
    } else {
        isp.stop().expect("stop cam0-isp");
    }
    (client, isp)
}

#[test]
fn live_path_on_the_simulated_pisp() {
    live_path(SimMemory::Memfd);
    if dma_buf_case("PiSP live path") {
        live_path(SimMemory::DmaHeap);
    }
}

fn live_path(memory: SimMemory) {
    let name = format!("{memory:?}");
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(memory)
        .pisp()
        .start()
        .expect("start simulated PiSP");
    let client = Client::connect(sim.socket(), "styx-pisp-test").expect("connect");
    let devices: Vec<DeviceEntry> = client.list().expect("list");
    let device = devices
        .iter()
        .find(|d| d.name == "cam0-isp")
        .expect("the simulated PiSP back end")
        .clone();
    let geometry = geometry();
    let mut live =
        LiveIsp::open(&client, &device, &geometry, Duration::from_secs(10)).expect("open");
    // Each post wakes the back end's driver: it does not poll its job ring every 1 ms.
    assert!(
        live.jobs_ring(),
        "{name}: the config stream's posts do not ring the job bell"
    );

    let total = FRAMES + BUSY_FRAMES;
    let frames = recorded_frames(total as usize);
    let pool: FramePool<()> =
        FramePool::host(4, BufferSize::new(input_len(), 0)).expect("raw pool");
    let (copies_before, bytes_before) = copies();

    // Case 1: every frame posted, completions in order, both outputs as leases.
    let mut done: Vec<u64> = Vec::new();
    let mut refusals = 0;
    for (k, (settings, exposure)) in frames.iter().take(FRAMES as usize).enumerate() {
        let identity = k as u64;
        let raw = raw_frame(&pool, identity);
        refusals += post_frame(&mut live, identity, settings, *exposure, &raw, &mut done);
    }
    while (done.len() as u64) < FRAMES {
        let job = live.wait().expect("wait").expect("a completion in time");
        done.push(check(job));
    }
    assert_eq!(live.skipped(), 0, "a job-driven result was replaced");
    assert_eq!(
        live.starved() + live.posts_refused(),
        refusals as u64,
        "refusals counted: starved for a buffer Styx picks, or the job ring refused the post"
    );
    assert_eq!(
        done,
        (0..FRAMES).collect::<Vec<_>>(),
        "completions in order"
    );
    done.clear();

    // Case 2: a frame posted while both config buffers are in flight is refused, nothing is sent
    // and nothing is copied; it goes once the back end runs and completions are taken.
    drop(stop_or_start_back_end(sim.socket(), false));
    let mut busy_frames = Vec::new();
    for (k, (settings, exposure)) in frames.iter().skip(FRAMES as usize).enumerate() {
        let identity = FRAMES + k as u64;
        let raw = raw_frame(&pool, identity);
        busy_frames.push((identity, settings.clone(), *exposure, raw));
    }
    let (id0, s0, e0, r0) = &busy_frames[0];
    let (id1, s1, e1, r1) = &busy_frames[1];
    let (id2, s2, e2, r2) = &busy_frames[2];
    live.post(*id0, s0, *e0, r0).expect("first in flight");
    live.post(*id1, s1, *e1, r1).expect("second in flight");
    assert_eq!(live.in_flight(), 2);
    let copies_mid = copies().0;
    match live.post(*id2, s2, *e2, r2) {
        Err(PispError::Busy(why)) => {
            assert!(why.contains("config"), "refused for the config: {why}")
        }
        other => panic!("a third frame in flight must be refused, got {other:?}"),
    }
    assert_eq!(live.in_flight(), 2, "the refused frame is not in flight");
    assert_eq!(copies().0, copies_mid, "a refused frame copies nothing");
    let _starter = stop_or_start_back_end(sim.socket(), true);
    let mut busy_done = Vec::new();
    while busy_done.len() < 2 {
        let job = live.wait().expect("wait").expect("a completion in time");
        busy_done.push(check(job));
    }
    live.post(*id2, s2, *e2, r2)
        .expect("the refused frame goes once one completed");
    let job = live.wait().expect("wait").expect("completion");
    busy_done.push(check(job));
    assert_eq!(
        busy_done,
        vec![*id0, *id1, *id2],
        "the busy case completes in order"
    );
    drop(busy_frames);

    // Copies: the input write is the only one, and it is one per frame posted.
    let (copies_after, bytes_after) = copies();
    assert_eq!(
        copies_after - copies_before,
        total as usize,
        "one input copy per frame"
    );
    assert_eq!(
        bytes_after - bytes_before,
        total as usize * input_len(),
        "the copied bytes"
    );
    assert_eq!(live.input_copies(), total as usize);
    assert_eq!(live.lent(), 0, "no upstream pool named: nothing lent");

    eprintln!(
        "live path proof ({name}): frames={total}; input copies {} = {} bytes; output copies 0",
        live.input_copies(),
        bytes_after - bytes_before,
    );

    let _restarter =
        lend_and_refusal_cases(&mut live, sim.socket(), &frames[frames.len() - 1], &pool);
    statistics_case(&mut live, &frames[frames.len() - 1]);
    live.stop().expect("stop the ISP");
    drop(client);
    drop(sim);
}

/// Case 6: frames put into the input in one pass count the raw statistics on the frames
/// `count_next` asks for only (the 3A loop's one frame in N), and a frame it leaves out has none.
fn statistics_case(live: &mut LiveIsp, (settings, exposure): &(IspSettings, f64)) {
    let pool: FramePool<()> =
        FramePool::host(2, BufferSize::new(input_len(), 0)).expect("raw pool");
    let form = live
        .set_input_form(raw_frame(&pool, 200).format())
        .expect("16-bit Bayer frames have a form");
    let raw = raw_frame(&pool, 200);
    let config = form.stats_config(raw.format()).expect("stats config");
    drop(raw);
    live.count_statistics(Some(styx_aaa::BayerStats::new(config, 0)));
    let mut counted = Vec::new();
    for identity in 200..206u64 {
        let take = identity % 3 == 0;
        live.count_next(take);
        let raw = raw_frame(&pool, identity);
        live.post(identity, settings, *exposure, &raw)
            .expect("post");
        if live.raw_statistics(identity).is_some() {
            counted.push(identity);
        }
        drop(live.wait().expect("wait").expect("a completion in time"));
    }
    assert_eq!(counted, [201, 204], "counted on the frames asked for only");
    live.count_statistics(None);
}

/// Cases 3 to 5: a lend that Lemnos refuses (`not-lent`) falls back to copying once; a job
/// refused by the real driver (`bad-config`) reaches the caller immediately and leaves the stream
/// usable for the next job. The client that started the back end last is handed back.
fn lend_and_refusal_cases(
    live: &mut LiveIsp,
    socket: &Path,
    (settings, exposure): &(IspSettings, f64),
    upstream: &FramePool<()>,
) -> (Client, Bound<dyn CameraIsp, RemoteCaller>) {
    // Case 3/4: `upstream` is host memory (not a front-end dma-buf), so real `lemnos-driver-pisp`
    // refuses the lend (`not-lent`) and `LiveIsp` falls back to copying once without dropping.
    assert!(live.lend_from(upstream), "the ISP advertises lent input");
    let (copies_before, _) = copies();
    let raw = raw_frame(upstream, 101);
    live.post(101, settings, *exposure, &raw)
        .expect("lent post");
    let job = live
        .wait()
        .expect("wait")
        .expect("the copied frame completes");
    assert_eq!(check(job), 101, "the refused lend's frame is not dropped");
    assert_eq!(copies().0, copies_before + 1, "the fallback copies once");
    assert_eq!((live.lent(), live.lend_fallbacks()), (1, 1));
    assert_eq!(raw.holders(), 1, "the refused lend's lease is given back");
    drop(raw);

    // Case 5: a job the real driver refuses (`bad-config`, because `cam0-isp` was configured for
    // 640x400 while the job names 1280x800) reaches the caller at once with Lemnos's reason;
    // restoring 1280x800 lets the next frame run cleanly.
    let other: FramePool<()> =
        FramePool::host(1, BufferSize::new(input_len(), 0)).expect("another pool");
    let _wrong = set_back_end_input(socket, 640, 400);
    let raw = raw_frame(&other, 102);
    live.post(102, settings, *exposure, &raw).expect("post");
    let started = std::time::Instant::now();
    match live.wait() {
        Err(PispError::JobEnded { identity, reason }) => {
            assert_eq!((identity, reason.as_str()), (102, "bad-config"));
        }
        other => panic!("the refused job must end with its reason, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the end is read at once, not at the wait's timeout"
    );
    assert_eq!(live.in_flight(), 0, "the refused job is not in flight");
    assert_eq!(
        live.lend_fallbacks(),
        1,
        "a copied job's end is not a lend fallback"
    );
    let starter = set_back_end_input(socket, WIDTH, HEIGHT);
    drop(raw);
    let raw = raw_frame(&other, 103);
    live.post(103, settings, *exposure, &raw)
        .expect("post after the refusal");
    let job = live.wait().expect("wait").expect("completion");
    assert_eq!(check(job), 103);
    starter
}
