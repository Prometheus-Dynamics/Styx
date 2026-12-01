//! The outputs changed on the open back end (`LiveIsp::set_outputs`): the service's run-time output
//! change keeps the ISP's session and streams. Jobs after the change make the new outputs; a change
//! the streams cannot hold, or of the input, is refused and the outputs before run on.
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
use styx_pisp::{Geometry, IspSettings, LiveIsp, LiveJob, Output};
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
        name: "styx-pisp-outputs".to_string(),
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

fn one_job(live: &mut LiveIsp, pool: &FramePool<()>, identity: u64, what: &str) -> LiveJob {
    let (settings, exposure) = settings();
    let raw = raw_frame(pool, identity);
    live.post(identity, &settings, exposure, &raw)
        .unwrap_or_else(|e| panic!("{what}: post {identity}: {e}"));
    let job = live
        .wait()
        .unwrap_or_else(|e| panic!("{what}: job {identity}: {e}"))
        .unwrap_or_else(|| panic!("{what}: job {identity} did not complete"));
    assert_eq!(job.identity, identity, "{what}");
    job
}

fn sizes(job: &LiveJob) -> [(FourCc, u32, u32); 2] {
    job.outputs.each_ref().map(|lease| {
        let f = lease.format();
        (f.code, f.resolution.width.get(), f.resolution.height.get())
    })
}

fn with_outputs(o0: (FourCc, u32, u32), o1: (FourCc, u32, u32)) -> Geometry {
    let mut g = geometry();
    for (out, (code, w, h)) in g.outputs.iter_mut().zip([o0, o1]) {
        let color = if code == FourCc::RGB3 {
            ColorSpace::Srgb
        } else {
            ColorSpace::Bt601
        };
        out.media = MediaFormat::new(
            code,
            Resolution::new(w, h).expect("non-empty"),
            color,
            ColorRange::Full,
        );
    }
    g
}

#[test]
fn the_outputs_change_on_the_open_isp_and_a_change_it_cannot_hold_leaves_them() {
    let (_dir, _service, socket) = start();
    let client = Client::connect(&socket, "styx-pisp-outputs").expect("connect");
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
    let first = one_job(&mut live, &pool, 0, "before");
    assert_eq!(
        sizes(&first),
        [(FourCc::NV12, WIDTH, HEIGHT), (FourCc::RGB3, 640, 400)]
    );
    drop(first);

    // A job in flight and an output still held (a reader's frame) when the outputs change.
    let held = one_job(&mut live, &pool, 1, "held");
    let (settings, exposure) = settings();
    live.post(2, &settings, exposure, &raw_frame(&pool, 2))
        .expect("post 2");
    let half = with_outputs((FourCc::NV12, 640, 400), (FourCc::RGB3, 640, 400));
    live.set_outputs(&half).expect("half-size outputs");
    assert_eq!(live.in_flight(), 0, "the job in flight was waited for");
    for identity in 3..8 {
        let job = one_job(&mut live, &pool, identity, "after");
        assert_eq!(
            sizes(&job),
            [(FourCc::NV12, 640, 400), (FourCc::RGB3, 640, 400)]
        );
    }
    drop(held);

    // Larger than the streams' buffers: refused before anything stops.
    let too_big = with_outputs((FourCc::RGB3, 4096, 4096), (FourCc::RGB3, 640, 400));
    let refused = live
        .set_outputs(&too_big)
        .expect_err("larger than the stream's buffers");
    assert!(refused.to_string().contains("output 0 needs"), "{refused}");
    // Another input: refused.
    let mut other = half;
    other.input.width = 640;
    other.input.stride = 0;
    compute_stride_align(&mut other.input, 16);
    assert!(live.set_outputs(&other).is_err());
    let job = one_job(&mut live, &pool, 8, "after the refusals");
    assert_eq!(
        sizes(&job),
        [(FourCc::NV12, 640, 400), (FourCc::RGB3, 640, 400)],
        "the outputs before run on"
    );
    drop(job);
    live.stop().expect("stop");
}
