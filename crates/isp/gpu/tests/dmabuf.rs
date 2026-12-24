//! A raw frame in a dma-buf from the system heap is imported (once per buffer) and read in place
//! by the GPU ISP, and the picture equals the software ISP's on the same frame. Does not run,
//! with the reason recorded, without a Vulkan device or a system dma-heap.
#![cfg(feature = "vulkan")]

use crate::common;

use std::fs::File;
use std::os::fd::AsFd;

use common::*;
use styx_format::FourCc;
use styx_frame::{BufferMemory, BufferSize, FdMemory, FramePool};
use styx_gpu::{DeviceSelect, GpuContext, GpuIspStage};
use styx_soft::SoftIspStage;
use styx_soft::params::{Demosaic, YuvMatrix};

const LEN: usize = 4096;

fn rgb_bytes(lease: &styx_frame::FrameLease<()>) -> Vec<u8> {
    let read = lease.read().unwrap();
    let plane = read.plane(0).unwrap();
    (0..H as usize)
        .flat_map(|row| plane.row_bytes(row, W as usize * 3).unwrap().to_vec())
        .collect()
}

#[test]
fn dmabuf_raw_is_read_in_place_and_equals_soft() {
    if styx_gpu::devices().is_empty() {
        styx_frame::not_run::not_run(
            "gpu",
            "dma-buf read in place equals soft",
            "no suitable Vulkan device on this host",
        );
        return;
    }
    let Ok(ctx) = GpuContext::open(DeviceSelect::Auto) else {
        styx_frame::not_run::not_run(
            "gpu",
            "dma-buf read in place equals soft",
            "the Vulkan device did not open",
        );
        return;
    };
    let heap = match File::open("/dev/dma_heap/system") {
        Ok(heap) => heap,
        Err(e) => {
            let why = format!("/dev/dma_heap/system is not openable here: {e}");
            styx_frame::dma_case::unavailable("styx-gpu dma-buf raw", &why);
            return;
        }
    };
    let fd = match lemnos_linux_sys::dma_heap::allocate(heap.as_fd(), LEN as u64) {
        Ok(fd) => fd,
        Err(e) => {
            let why = format!("dma-heap allocation failed: {e}");
            styx_frame::dma_case::unavailable("styx-gpu dma-buf raw", &why);
            return;
        }
    };
    let memory = FdMemory::dmabuf(fd, LEN, true).expect("map the dma-buf");
    assert_eq!(memory.kind(), styx_frame::MemoryKind::Dmabuf);
    let dma_pool = FramePool::new(
        BufferSize::new(LEN, 0),
        vec![Box::new(memory) as Box<dyn BufferMemory>],
    )
    .expect("pool over the dma-buf");

    let settings = settings(true, true);
    let options = || styx_soft::Options {
        demosaic: Demosaic::Bilinear,
        yuv: YuvMatrix::Bt709Limited,
        arithmetic: styx_soft::params::Arithmetic::Auto,
        stats: None,
    };
    let host_pool = picture_pool(RAW, W, H, 1);
    let host_raw = raw_lease(&host_pool, 1);
    let mut cpu = SoftIspStage::new(RAW, W, H, &settings, options()).unwrap();
    let mut gpu = GpuIspStage::with_context(Some(&ctx), RAW, W, H, &settings, options()).unwrap();

    let out_pool = picture_pool(FourCc::RGB3, W, H, 2);
    let mut cpu_out = picture(&out_pool, FourCc::RGB3, W, H, 2);
    cpu.process(&host_raw, &mut cpu_out, None).unwrap();
    let want = rgb_bytes(&cpu_out);

    // The raw bytes go into the dma-buf (through its CPU mapping, bracketed by the sync calls).
    let dma_raw = raw_lease(&dma_pool, 1);
    assert_eq!(dma_raw.memory_kind(), styx_frame::MemoryKind::Dmabuf);
    for id in 2..4u64 {
        let mut gpu_out = picture(&out_pool, FourCc::RGB3, W, H, 2 + id);
        gpu.process(&dma_raw, &mut gpu_out, None).unwrap();
        assert!(
            rgb_bytes(&gpu_out) == want,
            "frame {id}: dma-buf GPU picture differs from soft"
        );
    }
    eprintln!("dmabuf: GPU picture from the dma-buf equals soft (2 frames, one import)");
}

#[test]
fn dmabuf_export_zero_copy_equals_soft() {
    if styx_gpu::devices().is_empty() {
        styx_frame::not_run::not_run(
            "gpu",
            "dma-buf export zero-copy equals soft",
            "no suitable Vulkan device on this host",
        );
        return;
    }
    let Ok(ctx) = GpuContext::open(DeviceSelect::Auto) else {
        styx_frame::not_run::not_run(
            "gpu",
            "dma-buf export zero-copy equals soft",
            "the Vulkan device did not open",
        );
        return;
    };
    if !ctx.info().dmabuf {
        styx_frame::dma_case::unavailable(
            "styx-gpu dma-buf export",
            "VK_EXT_external_memory_dma_buf not supported on this device",
        );
        return;
    }
    let settings = settings(true, true);
    let options = || styx_soft::Options {
        demosaic: Demosaic::Bilinear,
        yuv: YuvMatrix::Bt709Limited,
        arithmetic: styx_soft::params::Arithmetic::Auto,
        stats: None,
    };
    let host_pool = picture_pool(RAW, W, H, 1);
    let host_raw = raw_lease(&host_pool, 1);
    let mut cpu = SoftIspStage::new(RAW, W, H, &settings, options()).unwrap();
    let mut gpu = GpuIspStage::with_context(Some(&ctx), RAW, W, H, &settings, options()).unwrap();
    assert!(gpu.supports_dmabuf_export());
    gpu.set_stride_align(16);

    let (layout, fd) = gpu
        .prepare_export_slot(0, FourCc::RGB3, W, H)
        .expect("prepare export slot 0");
    let mem = match FdMemory::dmabuf(fd, layout.size, true) {
        Ok(m) => m,
        Err(e) => {
            styx_frame::dma_case::unavailable(
                "styx-gpu dma-buf export mmap",
                &format!("exported dma-buf not mappable rw: {e}"),
            );
            return;
        }
    };
    let export_pool = FramePool::new(
        BufferSize::new(layout.size, 0),
        vec![Box::new(mem) as Box<dyn BufferMemory>],
    )
    .expect("export dma-buf pool");

    let mut cpu_out = picture(&picture_pool(FourCc::RGB3, W, H, 1), FourCc::RGB3, W, H, 2);
    cpu.process(&host_raw, &mut cpu_out, None).unwrap();
    let want = rgb_bytes(&cpu_out);

    let p = layout.planes[0];
    let layouts = styx_frame::Layouts::new(&[styx_frame::PlaneLayout::new(
        p.offset,
        p.stride,
        p.stride * p.rows,
    )])
    .expect("layout");
    let fmt = styx_format::MediaFormat::with_defaults(
        FourCc::RGB3,
        styx_format::Resolution::new(W, H).expect("res"),
    );
    let mut gpu_out = export_pool
        .acquire_at(0, styx_frame::FrameEntry::new(3, 0, fmt, layouts))
        .expect("acquire exported dma-buf");
    gpu.process(&host_raw, &mut gpu_out, None)
        .expect("zero-copy process into exported dma-buf");
    assert_eq!(rgb_bytes(&gpu_out), want, "zero-copy export differs from soft");
    eprintln!("dmabuf: zero-copy GPU export matches soft bit for bit");
}
