//! `isp_second` as a companion of an `isp0` frame (`P3`):
//!
//! - [`StyxFrame::second`] returns the companion frame with the same id, held by the `isp0` frame
//!   for its handle lifetime (both in-build and through `SecondFrameInterface`).
//! - [`PairedFeed`] pairs separate `isp0` and `isp1` rings by id without halving either ring's
//!   hold limit, keeps at most one unmatched `isp1` frame, never waits on `isp1`, and counts
//!   `paired`, `second_missing`, and `unpaired`.
//! - A GPU node fed a paired `StyxFrame` imports `isp0` only and releases both frames when done.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

use crate::support;

use std::mem::MaybeUninit;

use daedalus_abi::{ForeignHandle, SharedForeign};
use styx_daedalus::{SecondFrameInterface, StyxFrame};
use styx_frame::FramePool;

#[test]
fn companion_is_held_for_the_outer_frames_lifetime_and_readable_through_second_interface() {
    let pool0: FramePool<()> = FramePool::host(2, support::SIZE).unwrap();
    let pool1: FramePool<()> = FramePool::host(2, support::SIZE).unwrap();

    let mut l0 = pool0.acquire(support::entry(42)).unwrap();
    l0.write().unwrap().bytes().fill(0xA0);
    let mut l1 = pool1.acquire(support::entry(42)).unwrap();
    l1.write().unwrap().bytes().fill(0x55);

    let second = StyxFrame::from_lease(l1, support::SIZE).unwrap();
    assert!(second.second().is_none(), "no companion on isp1 itself");

    let outer = StyxFrame::from_lease_with_second(l0, support::SIZE, Some(second)).unwrap();
    assert!(!pool0.is_free(0), "isp0 buffer is held");
    assert!(!pool1.is_free(0), "isp1 buffer is held by isp0");

    // In-build fast path.
    let got = outer.second().expect("companion present");
    assert_eq!(got.id(), 42);
    assert_eq!(got.bytes().unwrap()[0], 0x55);
    assert_eq!(outer.bytes().unwrap()[0], 0xA0);

    // Cross-build / plugin path (`styx:frame_second` v1 interface).
    let view = outer
        .shared()
        .view::<SecondFrameInterface>()
        .expect("frame implements styx:frame_second v1");
    let mut slot = MaybeUninit::<ForeignHandle>::uninit();
    // SAFETY: `view` is `outer`'s valid `SecondFrameInterface`; `slot` is writable.
    let present = unsafe { (view.vtable().second)(view.data(), &mut slot) };
    assert!(present);
    // SAFETY: `second` returned `true`, initializing `slot`.
    let via_iface = StyxFrame::checked(SharedForeign::new(unsafe { slot.assume_init() })).unwrap();
    assert_eq!(via_iface.id(), 42);
    assert_eq!(via_iface.bytes().unwrap()[0], 0x55);

    // Cloning the outer frame keeps both buffers pinned until the last handle drops.
    let clone = outer.clone();
    drop(outer);
    drop(got);
    drop(via_iface);
    assert!(!pool0.is_free(0), "clone still pins isp0");
    assert!(!pool1.is_free(0), "clone still pins isp1");

    drop(clone);
    assert!(pool0.is_free(0), "isp0 buffer released on last drop");
    assert!(pool1.is_free(0), "isp1 buffer released on last drop");
}

#[cfg(feature = "ring")]
mod feed {
    use crate::support;

    use std::os::unix::net::UnixStream;
    use std::thread;

    use styx_daedalus::{PairedFeed, PairedStats};
    use styx_socket::{Limits, Producer, ProducerConfig, Reader};

    fn ring(buffers: usize) -> (Producer, Reader) {
        let mut producer = Producer::new(ProducerConfig {
            payload: 4096,
            buffers,
            history: 16,
        })
        .expect("producer");
        let (ours, theirs) = UnixStream::pair().expect("socket pair");
        let reader = thread::spawn(move || Reader::connect(theirs).expect("reader"));
        producer
            .accept(
                ours,
                Limits {
                    max_held: (buffers.saturating_sub(1).max(1)) as u32,
                    ..Limits::default()
                },
            )
            .expect("accepted");
        (producer, reader.join().expect("reader thread"))
    }

    fn publish(producer: &mut Producer, id: u64, byte: u8) {
        let mut lease = producer.begin(support::entry(id)).expect("free buffer");
        lease.write().expect("sole owner").bytes().fill(byte);
        producer.publish(lease).expect("published");
    }

    #[test]
    fn paired_feed_matches_same_id_keeps_separate_holds_and_releases_both() {
        // Two separate rings of 4 buffers each (max_hold = 3 each): holding 3 paired frames pins
        // 3 on isp0 AND 3 on isp1, proving neither ring's hold limit is halved.
        let (mut p0, r0) = ring(4);
        let (mut p1, r1) = ring(4);
        let mut feed = PairedFeed::new(r0, r1);

        let mut held = Vec::new();
        for id in 1..=3u64 {
            // Service publish order: output 1 before output 0.
            publish(&mut p1, id, (id as u8) + 100);
            publish(&mut p0, id, id as u8);
            let frame = feed.next_value().unwrap().expect("isp0 frame");
            assert_eq!(frame.id(), id);
            assert_eq!(frame.bytes().unwrap()[0], id as u8);
            let second = frame.second().expect("matched isp1 companion");
            assert_eq!(second.id(), id);
            assert_eq!(second.bytes().unwrap()[0], (id as u8) + 100);
            held.push(frame);
        }
        assert_eq!(feed.isp0().stats().held, 3);
        assert_eq!(feed.isp1().stats().held, 3);
        assert_eq!(
            feed.stats(),
            PairedStats {
                paired: 3,
                second_missing: 0,
                unpaired: 0,
            }
        );

        // Dropping the paired frames releases BOTH rings' buffers.
        drop(held);
        assert_eq!(feed.isp0().stats().held, 0);
        assert_eq!(feed.isp1().stats().held, 0);
    }

    #[test]
    fn paired_feed_never_waits_caps_pending_second_to_one_and_counts_missing_and_unpaired() {
        let (mut p0, r0) = ring(6);
        let (mut p1, r1) = ring(6);
        let mut feed = PairedFeed::new(r0, r1);

        // Case 1: isp1 missing for id 1 -> immediate None, second_missing = 1.
        publish(&mut p0, 1, 0x01);
        let f1 = feed.next_value().unwrap().expect("id 1");
        assert_eq!(f1.id(), 1);
        assert!(f1.second().is_none(), "missing companion never waits");
        drop(f1);
        assert_eq!(
            feed.stats(),
            PairedStats {
                paired: 0,
                second_missing: 1,
                unpaired: 0,
            }
        );

        // Case 2: isp1 published id 2 (older) and id 3; isp0 skipped id 2 and only published id 3.
        // id 2 is dropped as unpaired; id 3 pairs.
        publish(&mut p1, 2, 0x22);
        publish(&mut p1, 3, 0x33);
        publish(&mut p0, 3, 0x03);
        let f3 = feed.next_value().unwrap().expect("id 3");
        assert_eq!(f3.id(), 3);
        let s3 = f3.second().expect("id 3 paired");
        assert_eq!(s3.id(), 3);
        assert_eq!(s3.bytes().unwrap()[0], 0x33);
        drop((f3, s3));
        assert_eq!(
            feed.stats(),
            PairedStats {
                paired: 1,
                second_missing: 1,
                unpaired: 1,
            }
        );

        // Case 3: isp1 skipped id 4 and already has 5, 6, 7 queued when isp0 id 4 arrives.
        // Feed stashes ONLY id 5 (at most one unmatched isp1 frame!), leaves 6 and 7 in the ring.
        publish(&mut p1, 5, 0x55);
        publish(&mut p1, 6, 0x66);
        publish(&mut p1, 7, 0x77);
        publish(&mut p0, 4, 0x04);
        let f4 = feed.next_value().unwrap().expect("id 4");
        assert_eq!(f4.id(), 4);
        assert!(f4.second().is_none());
        drop(f4);
        assert_eq!(
            feed.isp1().stats().held,
            1,
            "at most one unmatched isp1 frame held"
        );

        // Now isp0 id 5 arrives: matches the stashed pending_second (id 5) without reading 6 or 7.
        publish(&mut p0, 5, 0x05);
        let f5 = feed.next_value().unwrap().expect("id 5");
        assert_eq!(f5.id(), 5);
        let s5 = f5.second().expect("matched stashed id 5");
        assert_eq!(s5.id(), 5);
        assert_eq!(s5.bytes().unwrap()[0], 0x55);
        drop((f5, s5));
        assert_eq!(feed.isp1().stats().held, 0);

        // Case 4: latest_value jumps isp0 straight to id 7 (skipping id 6); isp1 id 6 is dropped
        // as unpaired and id 7 pairs.
        publish(&mut p0, 6, 0x06);
        publish(&mut p0, 7, 0x07);
        let f7 = feed.latest_value().unwrap().expect("latest id 7");
        assert_eq!(f7.id(), 7);
        let s7 = f7.second().expect("paired id 7");
        assert_eq!(s7.id(), 7);
        assert_eq!(s7.bytes().unwrap()[0], 0x77);
        drop((f7, s7));
        assert_eq!(feed.isp0().stats().held, 0);
        assert_eq!(feed.isp1().stats().held, 0);
        assert_eq!(
            feed.stats(),
            PairedStats {
                paired: 3,
                second_missing: 2,
                unpaired: 2,
            }
        );
    }
}

#[cfg(feature = "wgpu")]
mod gpu_outer_only {
    use crate::support;

    use std::time::Duration;

    use daedalus::prelude::*;
    use daedalus_cpu::CpuBackend;
    use daedalus_dmabuf::DmaBufMemory;
    use daedalus_wgpu::{HostBytes, Options, WgpuBackend};
    use styx_daedalus::{StyxFrame, dmabuf_memory};
    use styx_frame::FramePool;

    #[derive(Clone, Debug, Type)]
    #[type_key("styx_paired_test:words")]
    pub struct Words {
        bytes: Vec<u8>,
    }

    impl HostBytes for Words {
        fn bytes(&self) -> &[u8] {
            &self.bytes
        }

        fn from_bytes(bytes: Vec<u8>) -> Words {
            Words { bytes }
        }
    }

    #[node(
        id = "styx_paired_test.copy_words",
        inputs(src),
        outputs(dst),
        backend = daedalus_wgpu_author(src: StyxFrame, dst: Words)
    )]
    const COPY_WORDS: &str = "
        @group(0) @binding(0) var<storage, read> src: array<u32>;
        @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
        @compute @workgroup_size(64)
        fn main(@builtin(global_invocation_id) id: vec3<u32>) {
            if id.x < arrayLength(&dst) { dst[id.x] = src[id.x]; }
        }
    ";

    const GRAPH: &str = r#"{
      "format": "daedalus.graph",
      "schema_version": 1,
      "graph": {
        "nodes": [
          {"id": "host", "kind": "host_bridge",
           "port_types": {"frame": "styx:frame", "words": "styx_paired_test:words"}},
          {"id": "styx_paired_test.copy_words"}
        ],
        "edges": [
          {"from": {"node": 0, "port": "frame"}, "to": {"node": 1, "port": "src"}},
          {"from": {"node": 1, "port": "dst"}, "to": {"node": 0, "port": "words"}}
        ]
      }
    }"#;

    fn open_gpu() -> Result<WgpuBackend, String> {
        let options = Options {
            adapter: std::env::var("STYX_DAEDALUS_ADAPTER").ok(),
            ..Options::default()
        };
        let backend = styx_daedalus::with_frames(WgpuBackend::open(options).with_bytes::<Words>());
        backend
            .start()
            .map_err(|error| format!("no usable GPU device: {error}"))?;
        Ok(backend)
    }

    #[test]
    fn gpu_node_imports_isp0_only_and_releases_companion_when_done() {
        let Some(pool0) = support::dma_pool(1) else {
            return;
        };
        let gpu = match open_gpu() {
            Ok(gpu) => gpu,
            Err(why) => {
                styx_frame::not_run::not_run("gpu", "paired frame GPU outer-only", &why);
                return;
            }
        };
        let pool1: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();

        let mut l0 = pool0.acquire(support::entry(7)).unwrap();
        l0.write().unwrap().bytes().fill(0x3C);
        let mut l1 = pool1.acquire(support::entry(7)).unwrap();
        l1.write().unwrap().bytes().fill(0x99);

        let second = StyxFrame::from_lease(l1, support::SIZE).unwrap();
        let frame = StyxFrame::from_lease_with_second(l0, pool0.buffer_size(), Some(second))
            .expect("paired frame");
        assert!(!pool0.is_free(0));
        assert!(!pool1.is_free(0));

        let mut registry = Registry::new();
        registry
            .register_all(&[&COPY_WORDS_NODE])
            .expect("register copy_words");
        let graph = GraphDoc::parse(GRAPH).expect("parse graph").graph;
        let dma: DmaBufMemory = dmabuf_memory();
        let backends: [&dyn daedalus_backend::Backend; 3] = [&gpu, &CpuBackend, &dma];
        let planned = plan(&graph, &registry, &backends, &Config::default()).expect("plan");

        let mut loaded = LoadedHost::load(planned, LoadOptions::default()).expect("load");
        let host = loaded.host();
        host.feed_foreign("frame", frame.into_handle())
            .expect("feed paired frame");
        let waited = host
            .step_until_settled(Duration::from_secs(10))
            .expect("settle");
        assert_eq!(waited.faults, 0, "no faults");
        let words = host
            .take::<Words>("words")
            .expect("take words")
            .expect("GPU output arrived");
        assert!(
            words.bytes[..4096].iter().all(|&b| b == 0x3C),
            "GPU node read isp0's bytes, not isp1's"
        );
        drop(loaded);
        assert!(pool0.is_free(0), "isp0 released after GPU run");
        assert!(pool1.is_free(0), "isp1 companion released with isp0");
    }
}
