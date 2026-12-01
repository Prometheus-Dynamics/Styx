//! A dma-buf frame handed to a GPU graph by a device that opened with no dma-heap access.
//!
//! A process that can't allocate from the dma-heap (a board's heaps are root's) doesn't know yet
//! whether its device imports a dma-buf. The import is planned anyway, the first real dma-buf is
//! the trial, and a value the device refuses is copied from the dma-buf. This test is the consumer
//! side of that: the device opens with `Options::no_heap_access`, the frames are dma-heap buffers
//! the test allocates as the producer would, and the shader must read their bytes correctly
//! whichever way they arrived. It reports whether the first frame was imported or copied on this
//! machine; it does not assert which, since that depends on the device. It does not run, with the
//! reason recorded, when the dma-heap can't be opened or no usable device opens.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

use crate::support;

use std::sync::Arc;

use daedalus::prelude::*;
use daedalus_cpu::CpuBackend;
use daedalus_dmabuf::DmaBufMemory;
use daedalus_wgpu::{HostBytes, Options, WgpuBackend};
use styx_daedalus::{StyxFrame, dmabuf_memory};

/// What the shader gives back: the words of the device's output, as bytes.
#[derive(Clone, Debug, Type)]
#[type_key("gpu:no_heap_words")]
pub struct Words {
    bytes: Vec<u8>,
}

impl Words {
    fn to_vec(&self) -> Vec<u32> {
        self.bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_le_bytes(*word))
            .collect()
    }
}

impl HostBytes for Words {
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn from_bytes(bytes: Vec<u8>) -> Words {
        Words { bytes }
    }
}

/// Words of the frame's payload (4096 bytes); the output is the whole allocation.
const PAYLOAD_WORDS: usize = 4096 / 4;
const ALLOCATION_WORDS: usize = (4096 + 256) / 4;

/// On the GPU: each word of the frame, plus one.
#[node(
    id = "styx_test.no_heap_plus_one",
    inputs(src),
    outputs(dst),
    backend = daedalus_wgpu_author(src: StyxFrame, dst: Words)
)]
const PLUS_ONE: &str = "
    @group(0) @binding(0) var<storage, read> src: array<u32>;
    @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
    @compute @workgroup_size(64)
    fn main(@builtin(global_invocation_id) id: vec3<u32>) {
        if id.x < arrayLength(&dst) { dst[id.x] = src[id.x] + 1u; }
    }
";

const GRAPH: &str = r#"{
  "format": "daedalus.graph",
  "schema_version": 1,
  "graph": {
    "nodes": [
      {"id": "host", "kind": "host_bridge",
       "port_types": {"frame": "styx:frame", "words": "gpu:no_heap_words"}},
      {"id": "styx_test.no_heap_plus_one"}
    ],
    "edges": [
      {"from": {"node": 0, "port": "frame"}, "to": {"node": 1, "port": "src"}},
      {"from": {"node": 1, "port": "dst"}, "to": {"node": 0, "port": "words"}}
    ]
  }
}"#;

/// The byte the test writes at `at` of the frame's payload.
fn pattern(at: usize) -> u8 {
    (at as u8).wrapping_mul(13).wrapping_add(5)
}

/// The device of a process with no dma-heap access, with the import of `StyxFrame` and the
/// readback of `Words`. Err with the reason when no usable device opens here.
fn open_gpu() -> Result<WgpuBackend, String> {
    let options = Options {
        adapter: std::env::var("STYX_DAEDALUS_ADAPTER").ok(),
        no_heap_access: true,
        ..Options::default()
    };
    let backend = WgpuBackend::open(options)
        .with_bytes::<Words>()
        .with_dmabuf_foreign(<StyxFrame as daedalus::layers::types::Typed>::KEY, true);
    backend
        .start()
        .map_err(|error| format!("no usable GPU device: {error}"))?;
    Ok(backend)
}

/// Feeds one dma-heap frame (id `id`) through the graph and returns the words the shader gave back.
fn run_one(gpu: &WgpuBackend, pool: &styx_frame::FramePool<()>, id: u64) -> Vec<u32> {
    let mut lease = pool.acquire(support::entry(id)).expect("a free buffer");
    for (at, byte) in lease
        .write()
        .expect("sole owner")
        .bytes()
        .iter_mut()
        .enumerate()
    {
        *byte = pattern(at);
    }
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).expect("an allocation");
    let value = Arc::new(frame);

    let mut registry = Registry::new();
    registry
        .register_all(&[&PLUS_ONE_NODE])
        .expect("the shader node registers");
    let graph = GraphDoc::parse(GRAPH).expect("the graph parses").graph;
    let dma: DmaBufMemory = dmabuf_memory();
    let backends: [&dyn daedalus_backend::Backend; 3] = [gpu, &CpuBackend, &dma];
    let planned = plan(&graph, &registry, &backends, &Config::default()).expect("the graph plans");
    let moves: Vec<&str> = planned
        .stitched
        .transfers
        .iter()
        .map(|used| used.id.as_str())
        .collect();
    println!("frame {id}: moves {moves:?}");
    if gpu.dmabuf_import(true) != Some(false) {
        assert!(
            moves
                .iter()
                .any(|move_id| move_id.contains("import") && move_id.contains("styx:frame")),
            "the import is planned while the answer is unknown or yes: {moves:?}"
        );
    }

    let mut loaded = LoadedHost::load(planned, LoadOptions::default()).expect("the graph loads");
    let host = loaded.host();
    host.feed_foreign("frame", value.handle())
        .expect("the frame is fed");
    let waited = host
        .step_until_settled(std::time::Duration::from_secs(10))
        .expect("the graph settles");
    assert_eq!(waited.faults, 0, "the graph settles without a fault");
    let words = host
        .take::<Words>("words")
        .expect("the words are taken")
        .expect("the shader's output arrived");
    let got = words.to_vec();
    drop(loaded);
    drop(value);
    assert_eq!(
        got.len(),
        ALLOCATION_WORDS,
        "the output is the whole allocation"
    );
    got
}

#[test]
fn a_device_with_no_heap_access_reads_a_dma_buf_frame_whether_it_imports_or_copies() {
    let Some(pool) = support::dma_pool(3) else {
        return;
    };
    let gpu = match open_gpu() {
        Ok(gpu) => gpu,
        Err(why) => {
            styx_frame::not_run::not_run(
                "gpu",
                "a device with no heap access reads a dma-buf frame",
                &why,
            );
            return;
        }
    };
    let caps = gpu.caps().expect("a device after start");
    println!("gpu: {:?} dma_heap={}", caps.adapter, caps.dma_heap);
    println!(
        "before any frame: dmabuf_import(read_only=true) = {:?}",
        gpu.dmabuf_import(true)
    );

    // The first dma-buf is the trial; the second is handled by whatever the trial settled.
    for id in [11, 12] {
        let got = run_one(&gpu, &pool, id);
        for (word, &value_word) in got.iter().take(PAYLOAD_WORDS).enumerate() {
            let at = word * 4;
            let want = u32::from_le_bytes([
                pattern(at),
                pattern(at + 1),
                pattern(at + 2),
                pattern(at + 3),
            ])
            .wrapping_add(1);
            assert_eq!(
                value_word, want,
                "frame {id}, word {word}: the device read the frame's bytes"
            );
        }
        println!("frame {id}: bytes correct");
    }
    let answer = gpu.dmabuf_import(true);
    println!(
        "after two frames: dmabuf_import(read_only=true) = {answer:?} (Some(true): imported in place; Some(false): copied)"
    );
}

/// A frame in host memory (a simulated source's, with no dma-buf) on the same device: the import
/// has nothing to import, so the value's bytes are copied up, and the shader reads them.
#[test]
fn a_host_frame_on_a_device_with_no_heap_access_is_copied_from_its_bytes() {
    let pool = styx_frame::FramePool::<()>::host(2, support::SIZE).expect("a host pool");
    let gpu = match open_gpu() {
        Ok(gpu) => gpu,
        Err(why) => {
            styx_frame::not_run::not_run(
                "gpu",
                "a host frame on a device with no heap access",
                &why,
            );
            return;
        }
    };
    for id in [21, 22] {
        let got = run_one(&gpu, &pool, id);
        for (word, &value_word) in got.iter().take(PAYLOAD_WORDS).enumerate() {
            let at = word * 4;
            let want = u32::from_le_bytes([
                pattern(at),
                pattern(at + 1),
                pattern(at + 2),
                pattern(at + 3),
            ])
            .wrapping_add(1);
            assert_eq!(
                value_word, want,
                "host frame {id}, word {word}: the device read the bytes"
            );
        }
        println!("host frame {id}: bytes correct");
    }
}
