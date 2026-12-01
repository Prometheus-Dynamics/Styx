//! The back end opened again after a stop, on the same lemnosd: each open must run jobs. Today the
//! jobs after a reopen lose their completions (the driver runs and publishes them, the reopened
//! consumer never gets them), so this is ignored until Lemnos fixes it (TODO D10). Run it with
//! `--ignored` to check.
//!
//! Its own process: the sim ISP's job record and knobs are process-wide.

use std::path::PathBuf;
use std::time::Duration;

use lemnos_host::board::parse;
use lemnos_host::{Options, entry};
use lemnos_sim::SimBoard;
use lemnosd::{Config, Service};
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FrameLease, FramePool, packed_layouts};
use styx_lemnos::Client;
use styx_pisp::pisp::format::{compute_stride_align, formats};
use styx_pisp::pisp::uapi::{BayerOrder, ImageFormatConfig};
use styx_pisp::{Geometry, IspSettings, LiveIsp, Output};
use styx_sim::pisp_be as sim;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

fn start() -> (tempfile::TempDir, Service, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("styx-pisp-")
        .tempdir()
        .expect("a scratch folder");
    let socket = dir.path().join("sock");
    let config = Config {
        socket: socket.clone(),
        name: "styx-pisp-reopen".to_string(),
        board: parse(&sim::board(styx_sim::memory::Memory::Shared)).expect("board"),
        drivers: vec![entry::<sim::SimPisp>()],
        backend: Box::new(SimBoard::new()),
        options: Options {
            call_deadline: Duration::from_millis(500),
            ..Options::default()
        },
    };
    (dir, Service::start(config).expect("start lemnosd"), socket)
}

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
            output(FourCc::RGB3, 640, 400, ColorSpace::Srgb, 64),
        ],
        tdn: Some(input_image()),
        slice_at: None,
    }
}

fn raw_frame(pool: &FramePool<()>, identity: u64) -> FrameLease<()> {
    let format = MediaFormat::with_defaults(
        FourCc::RG16,
        Resolution::new(WIDTH, HEIGHT).expect("non-empty"),
    );
    let layouts = packed_layouts(FourCc::RG16, WIDTH, HEIGHT, Some(16), None).expect("layout");
    let entry = FrameEntry::new(identity, identity * 33_000_000, format, layouts);
    let mut lease = pool.acquire(entry).expect("a free raw buffer");
    {
        let mut planes = lease.write().expect("writable");
        planes.bytes().fill(identity as u8);
    }
    lease
}

/// The first recorded settings of the controller's recording: any valid frame will do here.
fn settings() -> (IspSettings, f64) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../algo/controller/tests/data/dev-expected.jsonl");
    let first: serde_json::Value = std::fs::read_to_string(path)
        .expect("the controller recording")
        .lines()
        .nth(1)
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .expect("a frame");
    let isp: IspSettings = serde_json::from_value(first["isp"].clone()).expect("settings");
    (isp, 0.01)
}

fn one_job(live: &mut LiveIsp, pool: &FramePool<()>, identity: u64, what: &str) {
    let (settings, exposure) = settings();
    let raw = raw_frame(pool, identity);
    live.post(identity, &settings, exposure, &raw)
        .unwrap_or_else(|e| panic!("{what}: post {identity}: {e}"));
    let job = live
        .wait()
        .unwrap_or_else(|e| panic!("{what}: job {identity}: {e}"))
        .unwrap_or_else(|| panic!("{what}: job {identity} did not complete"));
    assert_eq!(job.identity, identity, "{what}");
}

#[test]
#[ignore = "Lemnos: a stream opened again loses the driver's publishes (TODO D10)"]
fn the_back_end_runs_jobs_after_a_stop_and_an_open_on_the_same_client_and_on_a_new_one() {
    let (_dir, _service, socket) = start();
    let client = Client::connect(&socket, "styx-pisp-reopen").expect("connect");
    let device = client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "isp0")
        .expect("the simulated ISP");
    let pool: FramePool<()> =
        FramePool::host(4, BufferSize::new(input_len(), 0)).expect("raw pool");

    let mut live =
        LiveIsp::open(&client, &device, &geometry(), Duration::from_secs(2)).expect("open");
    one_job(&mut live, &pool, 0, "first open");
    live.stop().expect("stop");

    let mut live =
        LiveIsp::open(&client, &device, &geometry(), Duration::from_secs(2)).expect("open again");
    one_job(&mut live, &pool, 1, "open again on the same client");
    live.stop().expect("stop");
    drop(client);

    let client = Client::connect(&socket, "styx-pisp-reopen").expect("connect again");
    let mut live = LiveIsp::open(&client, &device, &geometry(), Duration::from_secs(2))
        .expect("open on a new client");
    one_job(&mut live, &pool, 2, "open on a new client");

    // An output lease still held (a reader's frame) when the ISP stops.
    let (settings, exposure) = settings();
    live.post(3, &settings, exposure, &raw_frame(&pool, 3))
        .expect("post 3");
    let held = live.wait().expect("wait 3").expect("job 3");
    live.stop().expect("stop with an output held");
    let mut live = LiveIsp::open(&client, &device, &geometry(), Duration::from_secs(2))
        .expect("open with an output held");
    one_job(
        &mut live,
        &pool,
        4,
        "open with an output of the last open held",
    );
    drop(held);

    // A job in flight when the ISP stops.
    live.post(5, &settings, exposure, &raw_frame(&pool, 5))
        .expect("post 5");
    live.stop().expect("stop with a job in flight");
    let mut live = LiveIsp::open(&client, &device, &geometry(), Duration::from_secs(2))
        .expect("open after a job in flight");
    one_job(
        &mut live,
        &pool,
        6,
        "open after a stop with a job in flight",
    );
    live.stop().expect("stop");
}
