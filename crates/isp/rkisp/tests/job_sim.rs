//! The job path on Lemnos's simulated backend: `lemnos-camera-sim` runs `lemnosd` in this process
//! with the real `rkisp` driver over a simulated Rockchip ISP block (ISP21), and `styx_rkisp::Isp`
//! writes each frame's parameters into a configuration buffer it maps writable, posts the job, and
//! reads the statistics that come back for it.
//!
//! The path runs twice: on streams of shared memory (`Memory::Memfd`), then of dma-bufs
//! (`Memory::DmaHeap`). The second needs a dma-heap this user may allocate from (see
//! `styx_frame::dma_case` for a host without one).

use std::time::Duration;

use lemnos_camera_sim::{Memory, RkispGeneration, Sim, SimBuffers};
use lemnos_contract_camera_isp::{
    BayerOrder, CameraIsp, IspInput, IspOutput, MAX_OUTPUTS, NO_BUFFER,
};
use styx_aaa::Statistics;
use styx_lemnos::Client;
use styx_rkisp::{Generation, Isp, Params};
use styx_settings::IspSettings;

const JOBS: u64 = 12;
const WIDTH: u32 = 640;
const HEIGHT: u32 = 480;
const GENERATION: Generation = Generation::Isp21;
const NV12: u32 = u32::from_le_bytes(*b"NV12");

fn dma_buf_case(case: &str) -> bool {
    if SimBuffers::dma_heap().is_some() {
        true
    } else {
        styx_frame::dma_case::unavailable(case, "this host has no usable dma-heap");
        false
    }
}

/// Frame `n`'s settings: the white balance moves, so every job's parameters differ.
fn settings(n: u64) -> IspSettings {
    IspSettings {
        wb: [1.0 + n as f64 / 8.0, 1.0, 2.0 - n as f64 / 16.0],
        ..IspSettings::neutral(0.0)
    }
}

fn job_path(memory: Memory) {
    let sim = Sim::builder()
        .rkisp(RkispGeneration::Isp21)
        .memory(memory)
        .start()
        .expect("start simulated rkisp");
    let client = Client::connect(sim.socket(), "styx-rkisp-test").expect("connect");
    let device = client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "cam0-isp")
        .expect("the simulated rkisp");
    let mut ctl = client
        .open::<dyn CameraIsp>(&device.name)
        .expect("open cam0-isp");
    ctl.set_input(IspInput {
        width: WIDTH,
        height: HEIGHT,
        bayer: BayerOrder::Rggb,
        bit_depth: 10,
    })
    .expect("set_input");
    ctl.set_output(
        0,
        IspOutput {
            width: WIDTH,
            height: HEIGHT,
            fourcc: NV12,
            pad_bytes: 0,
        },
    )
    .expect("set_output(0)");
    let mut isp = Isp::open(&client, &device).expect("open");
    assert_eq!(isp.generation(), GENERATION);
    ctl.start().expect("start cam0-isp");

    let mut posted = Vec::new();
    let mut params = Params::new(GENERATION);
    let mut stats = Statistics::default();
    for n in 0..JOBS {
        params
            .apply(&settings(n), n as u32, WIDTH, HEIGHT)
            .expect("ISP21 parameters");
        let identity = isp
            .post(&params, [NO_BUFFER; MAX_OUTPUTS])
            .expect("post")
            .expect("a free config buffer: the previous job's statistics were taken");
        posted.push((identity, params.as_bytes().to_vec()));
        let got = isp
            .statistics(Duration::from_secs(5), 1, &mut stats)
            .expect("statistics")
            .expect("statistics in time");
        assert_eq!(got, identity, "{memory:?}: the statistics are the job's");
        assert!(!stats.colour.zones.is_empty(), "{memory:?}: decoded");
    }

    // What the real `rkisp` driver queued to the simulated block: each job's parameters, as the
    // session wrote them in its buffer, accepted by ISP21's module bitmasks.
    let seen = sim.rkisp_jobs();
    assert_eq!(seen.len(), JOBS as usize, "{memory:?}: every job read once");
    for (job, (identity, bytes)) in seen.iter().zip(&posted) {
        assert!(
            job.accepted,
            "{memory:?}: job {identity} module masks accepted by ISP21"
        );
        assert_eq!(
            job.params, *bytes,
            "{memory:?}: job {identity} read the parameters the session wrote"
        );
    }
    println!(
        "rkisp job path ({memory:?}): {JOBS} jobs, {} parameter bytes each written in place and read back",
        posted[0].1.len()
    );
    ctl.stop().expect("stop cam0-isp");
    drop((isp, ctl, client));
    drop(sim);
}

#[test]
fn parameters_written_in_place_reach_the_simulated_isp_on_shared_memory_and_dma_bufs() {
    job_path(Memory::Memfd);
    if dma_buf_case("rkisp ISP jobs") {
        job_path(Memory::DmaHeap);
    }
}
