//! The hardware converter on Lemnos's simulated `image.scaler/1` block (`lemnos-camera-sim`),
//! through the real socket.
//!
//! `lemnos-camera-sim` runs `lemnosd` in this process with its simulated `scaler0` device. The
//! converter opens its job stream, writes the input image, posts the job and takes the completion;
//! every output is compared with the software path's scalar reference.

use crate::support;

use lemnos_camera_sim::scaler::SCALER_FORMATS;
use lemnos_camera_sim::{Memory, Sim, SimBuffers};
use styx_codec_api::{CodecKind, Converter, Implementation, Registry, Request, Verdict};
use styx_format::FourCc;
use styx_scale::{Lemnos, Path, Software, reason, register_lemnos, register_software};

const CLIENT: &str = "styx-scale-test";

fn dma_buf_case(case: &str) -> bool {
    if SimBuffers::dma_heap().is_some() {
        true
    } else {
        styx_frame::dma_case::unavailable(case, "this host has no usable dma-heap");
        false
    }
}

fn start_on(memory: Memory) -> Sim {
    Sim::builder()
        .memory(memory)
        .scaler()
        .start()
        .expect("start simulated scaler")
}

/// Converts one frame on the software path (scalar reference) and returns its visible bytes.
fn reference(input: &styx_frame::FrameLease<()>, code: FourCc, w: u32, h: u32) -> Vec<u8> {
    let pool = support::pool(2);
    let mut out = support::blank(&pool, code, w, h);
    Software::new(code, code, Path::Scalar)
        .convert(input, &mut out)
        .expect("reference convert");
    support::visible(&out)
}

#[test]
fn hardware_output_equals_the_scalar_reference_for_every_format_and_size() {
    every_format_and_size(Memory::Memfd);
}

/// The same jobs on a job stream of dma-bufs (`Memory::DmaHeap`), which the session maps
/// writable and writes each input into. Needs a dma-heap this user may allocate from (see
/// `styx_frame::dma_case` for a host without one).
#[test]
fn on_a_dma_buf_job_stream_hardware_output_equals_the_scalar_reference() {
    if dma_buf_case("scaler jobs") {
        every_format_and_size(Memory::DmaHeap);
    }
}

#[test]
fn zero_copy_dma_buf_pool_skips_all_copies_and_equals_scalar_reference() {
    if !dma_buf_case("scaler zero-copy") {
        return;
    }
    let sim = start_on(Memory::DmaHeap);
    let mut hw = Lemnos::open(sim.socket(), CLIENT, FourCc::NV12).expect("open the scaler");
    assert!(hw.buffers_are_dma_bufs());
    assert!(hw.buffer_count() >= 2);
    let zc_pool = hw.zero_copy_pool::<()>().expect("zero-copy pool");

    let (iw, ih, ow, oh) = (64u32, 48u32, 32u32, 24u32);
    let src_pool = support::pool(1);
    let ref_in = support::frame(&src_pool, FourCc::NV12, iw, ih, 42);
    let in_layouts =
        styx_frame::packed_layouts(FourCc::NV12, iw, ih, None, None).expect("in layouts");
    let out_layouts =
        styx_frame::packed_layouts(FourCc::NV12, ow, oh, None, None).expect("out layouts");
    let fmt = |w, h| {
        styx_format::MediaFormat::with_defaults(
            FourCc::NV12,
            styx_format::Resolution::new(w, h).expect("res"),
        )
    };
    let mut zc_in = zc_pool
        .acquire_at(0, styx_frame::FrameEntry::new(1, 0, fmt(iw, ih), in_layouts))
        .expect("acquire buf 0");
    {
        let r = ref_in.read().expect("read ref");
        let mut w = zc_in.write().expect("write zc_in");
        for p in 0..2 {
            let sp = r.plane(p).expect("src plane");
            let dp = w.plane(p).expect("dst plane");
            let len = sp.data.len();
            dp.data[..len].copy_from_slice(sp.data);
        }
    }
    let mut zc_out = zc_pool
        .acquire_at(1, styx_frame::FrameEntry::new(2, 0, fmt(ow, oh), out_layouts))
        .expect("acquire buf 1");
    hw.convert(&zc_in, &mut zc_out).expect("zero-copy convert");
    assert_eq!(support::visible(&zc_out), reference(&ref_in, FourCc::NV12, ow, oh));
    let stats = hw.stats();
    assert_eq!(stats.jobs, 1);
    assert_eq!(stats.staged_bytes, 0);
    assert_eq!(stats.copied_bytes, 0);
    assert_eq!(stats.zero_copy_in_jobs, 1);
    assert_eq!(stats.zero_copy_out_jobs, 1);
}

fn every_format_and_size(memory: Memory) {
    let sim = start_on(memory);
    let pool = support::pool(4);
    let cases = [
        ((64u32, 48u32), (32u32, 24u32)),
        ((16, 12), (40, 30)),
        ((32, 16), (32, 16)),
    ];
    let mut total = 0u64;
    for &raw_code in SCALER_FORMATS.iter() {
        let code = FourCc::new(raw_code.to_le_bytes());
        let mut hw = Lemnos::open(sim.socket(), CLIENT, code).expect("open the scaler");
        for &((iw, ih), (ow, oh)) in &cases {
            let input = support::frame(&pool, code, iw, ih, 11 + iw + oh);
            let mut out = support::blank(&pool, code, ow, oh);
            hw.convert(&input, &mut out)
                .unwrap_or_else(|e| panic!("{code} {iw}x{ih} to {ow}x{oh}: {e}"));
            assert_eq!(
                support::visible(&out),
                reference(&input, code, ow, oh),
                "{code} {iw}x{ih} to {ow}x{oh}"
            );
            total += 1;
        }
        let stats = hw.stats();
        assert_eq!(stats.jobs, cases.len() as u64, "{code}");
    }
    assert_eq!(total, (SCALER_FORMATS.len() * cases.len()) as u64);
    println!(
        "hardware equals the scalar reference in {total} jobs on the simulated scaler ({memory:?})"
    );
    drop(sim);
}

#[test]
fn a_format_the_scaler_does_not_take_is_unavailable() {
    let sim = start_on(Memory::Memfd);
    let err = Lemnos::open(sim.socket(), CLIENT, FourCc::R8).expect_err("R8 is not taken");
    assert!(err.to_string().contains("does not take"), "{err}");
    drop(sim);
}

#[test]
fn the_registry_prefers_the_hardware_and_gives_the_reason() {
    let sim = start_on(Memory::Memfd);
    let mut registry: Registry<()> = Registry::new();
    register_lemnos(&mut registry, sim.socket(), CLIENT);
    register_software(&mut registry, Path::Fast);
    let selection = registry
        .select(Request::new(
            CodecKind::Converter,
            FourCc::NV12,
            FourCc::NV12,
        ))
        .expect("selected");
    assert_eq!(
        selection.implementation().descriptor().name,
        "lemnos-image-scaler"
    );
    let text = reason(&selection);
    assert!(
        text.starts_with("lemnos-image-scaler chosen on hardware"),
        "{text}"
    );

    let pool = support::pool(4);
    let input = support::frame(&pool, FourCc::NV12, 64, 48, 5);
    let mut out = support::blank(&pool, FourCc::NV12, 32, 24);
    let Implementation::Converter(mut converter) = selection.into_implementation() else {
        panic!("a converter");
    };
    converter
        .convert(&input, &mut out)
        .expect("convert on hardware");
    assert_eq!(
        support::visible(&out),
        reference(&input, FourCc::NV12, 32, 24)
    );
    drop(sim);
}

#[test]
fn without_a_scaler_the_registry_says_why_and_takes_the_software() {
    let root = tempfile::Builder::new()
        .prefix("styx-scale-")
        .tempdir()
        .expect("a scratch folder");
    let dir = root.path().join("absent");
    std::fs::create_dir_all(&dir).unwrap();
    let missing = dir.join("no-service");
    let mut registry: Registry<()> = Registry::new();
    register_lemnos(&mut registry, &missing, CLIENT);
    register_software(&mut registry, Path::Fast);
    let selection = registry
        .select(Request::new(
            CodecKind::Converter,
            FourCc::NV12,
            FourCc::NV12,
        ))
        .expect("selected");
    assert_eq!(
        selection.implementation().descriptor().name,
        "styx-scale-software"
    );
    let hardware = selection
        .decisions()
        .iter()
        .find(|d| d.descriptor.name == "lemnos-image-scaler" && d.descriptor.input == FourCc::NV12)
        .expect("the NV12 hardware candidate was considered");
    match &hardware.verdict {
        Verdict::Skipped(why) => assert!(why.starts_with("unavailable"), "{why}"),
        other => panic!("hardware should be skipped, got {other:?}"),
    }
    assert!(reason(&selection).starts_with("styx-scale-software chosen on software"));
}
