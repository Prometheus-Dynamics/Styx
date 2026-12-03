//! The job path on Lemnos's simulated backend: `lemnos-camera-sim` runs `lemnosd` in this process
//! with the real `k230isp` driver over a simulated ISP8000 block, and `styx_k230::Isp` encodes
//! each frame's register writes into a configuration buffer it maps writable, posts the job, and
//! decodes the statistics that come back for it.
//!
//! The path runs twice: on streams of shared memory (`Memory::Memfd`), then of dma-bufs
//! (`Memory::DmaHeap`). The second needs a dma-heap this user may allocate from (see
//! `styx_frame::dma_case` for a host without one).

use std::time::Duration;

use lemnos_camera_sim::{Memory, Sim, SimBuffers};
use lemnos_contract_camera_isp::CameraIsp;
use styx_aaa::Statistics;
use styx_k230::{Isp, Params, params};
use styx_lemnos::Client;
use styx_settings::IspSettings;
use styx_soft::CfaPattern;

const JOBS: u64 = 12;
const FRAME: (u32, u32) = (640, 480);

fn dma_buf_case(case: &str) -> bool {
    if SimBuffers::dma_heap().is_some() {
        true
    } else {
        styx_frame::dma_case::unavailable(case, "this host has no usable dma-heap");
        false
    }
}

/// Decodes the encoded register-write list (`count`, then `(addr, value)` pairs) for comparison
/// against the writes the real `k230isp` driver applied to the simulated block.
fn decode_writes(bytes: &[u8]) -> Vec<(u32, u32)> {
    let count = u32::from_le_bytes(bytes[..4].try_into().expect("header")) as usize;
    assert_eq!(bytes.len(), 4 + count * 8);
    (0..count)
        .map(|i| {
            let at = 4 + i * 8;
            let addr = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            let val = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap());
            (addr, val)
        })
        .collect()
}

/// Frame `n`'s settings: the white balance moves, so every job's writes differ.
fn settings(n: u64) -> IspSettings {
    IspSettings {
        wb: [1.0 + n as f64 / 8.0, 1.0, 2.0 - n as f64 / 16.0],
        ..IspSettings::neutral(0.0)
    }
}

fn job_path(memory: Memory) {
    let sim = Sim::builder()
        .k230isp()
        .memory(memory)
        .start()
        .expect("start simulated K230 ISP");
    let client = Client::connect(sim.socket(), "styx-k230-test").expect("connect");
    let device = client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.name == "cam0-isp")
        .expect("the simulated K230 ISP");
    let mut ctl = client
        .open::<dyn CameraIsp>(&device.name)
        .expect("open cam0-isp");
    let mut isp = Isp::open(&client, &device, Duration::from_secs(5)).expect("open");
    ctl.start().expect("start cam0-isp");

    let mut posted = Vec::new();
    let mut p = Params::new();
    let mut stats = Statistics::default();
    for n in 0..JOBS {
        p = params(p, &settings(n), CfaPattern::Rggb, FRAME);
        let identity = isp.post(&p).expect("post");
        let mut bytes = vec![0u8; p.encoded_len().expect("length")];
        p.encode(&mut bytes).expect("encode");
        posted.push((identity, bytes));
        isp.statistics(identity, FRAME, &mut stats)
            .expect("the job's statistics");
        assert!(
            stats.luma.as_ref().is_some_and(|l| !l.zones.is_empty())
                && !stats.colour.zones.is_empty(),
            "{memory:?}: job {identity} statistics decoded"
        );
    }

    // What the real `k230isp` driver committed to the simulated block: each job's register writes,
    // in order, matching what the session encoded into its buffer.
    let seen = sim.k230_jobs();
    assert_eq!(seen.len(), JOBS as usize, "{memory:?}: every job read once");
    for (job, (identity, bytes)) in seen.iter().zip(&posted) {
        let want = decode_writes(bytes);
        assert_eq!(
            job.writes, want,
            "{memory:?}: job {identity} applied the writes the session encoded"
        );
    }
    println!(
        "k230 job path ({memory:?}): {JOBS} jobs, {} bytes of writes each encoded in place and read back",
        posted[0].1.len()
    );
    ctl.stop().expect("stop cam0-isp");
    drop((isp, ctl, client));
    drop(sim);
}

#[test]
fn writes_encoded_in_place_reach_the_simulated_isp_on_shared_memory_and_dma_bufs() {
    job_path(Memory::Memfd);
    if dma_buf_case("K230 ISP jobs") {
        job_path(Memory::DmaHeap);
    }
}
