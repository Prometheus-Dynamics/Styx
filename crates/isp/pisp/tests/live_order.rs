//! A job's output buffer is given back to Lemnos by its completion, and the next job immediately
//! names that same buffer again on the real `pisp-be` driver (`lemnos-camera-sim`).

use std::path::PathBuf;
use std::time::Duration;

use lemnos_camera_sim::{Memory, Pace, Sim};
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FrameLease, FramePool, packed_layouts};
use styx_lemnos::Client;
use styx_pisp::pisp::format::{compute_stride_align, formats};
use styx_pisp::pisp::uapi::{BayerOrder, ImageFormatConfig};
use styx_pisp::{Geometry, IspSettings, LiveIsp, Output};

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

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

fn settings() -> (IspSettings, f64) {
    use std::io::Read as _;
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../algo/controller/tests/data/dev-expected.jsonl.gz");
    let file = std::fs::File::open(path).expect("the controller recording");
    let mut text = String::new();
    flate2::read::GzDecoder::new(file)
        .read_to_string(&mut text)
        .expect("valid gzip");
    let first: serde_json::Value = text
        .lines()
        .nth(1)
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .expect("a frame");
    let isp: IspSettings = serde_json::from_value(first["isp"].clone()).expect("settings");
    (isp, 0.01)
}

#[test]
fn a_job_naming_a_buffer_returned_right_before_it_still_completes() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .pisp()
        .start()
        .expect("start simulated PiSP");
    let client = Client::connect(sim.socket(), "styx-pisp-order").expect("connect");
    let device = client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "cam0-isp")
        .expect("the simulated PiSP back end");
    let mut live =
        LiveIsp::open(&client, &device, &geometry(), Duration::from_secs(5)).expect("open");
    let pool: FramePool<()> =
        FramePool::host(4, BufferSize::new(input_len(), 0)).expect("raw pool");
    let (settings, exposure) = settings();

    for identity in 0..32u64 {
        live.post(identity, &settings, exposure, &raw_frame(&pool, identity))
            .unwrap_or_else(|e| panic!("post job {identity}: {e}"));
        let job = live
            .wait()
            .unwrap_or_else(|e| panic!("wait job {identity}: {e}"))
            .unwrap_or_else(|| panic!("job {identity} did not complete"));
        assert_eq!(job.identity, identity);
        drop(job);
    }

    live.stop().expect("stop the ISP");
    drop(client);
    drop(sim);
}
