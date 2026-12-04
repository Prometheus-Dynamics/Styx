//! Proves zero steady-state heap allocations per frame for `styx.source` (single and paired)
//! running inside a loaded Daedalus `cdylib` (`PluginSet`).
//!
//! Its own test binary (`[[test]] name = "alloc"`) because it installs a `#[global_allocator]`.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_abi::SharedForeign;
use daedalus_backend::Backend;
use daedalus_loader::{Loader, PluginSet};
use styx_daedalus::StyxFrame;
use styx_frame::copy_counters;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

struct CountingAlloc;

// SAFETY: delegates all allocation calls unchanged to `System`; increments an atomic counter
// without allocating.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: forwarded unchanged to System.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr came from System with layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: forwarded unchanged to System.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

#[test]
fn paired_cdylib_source_allocates_nothing_and_copies_nothing_in_steady_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock0 = dir.path().join("isp0.sock");
    let sock1 = dir.path().join("isp1.sock");
    let mut ring0 = common::TestRing::bind(sock0.clone(), common::W0, common::H0, 8);
    let mut ring1 = common::TestRing::bind(sock1.clone(), common::W1, common::H1, 8);

    let mut set = PluginSet::new();
    let mut registry = Registry::new();
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    let plugin = Loader::new()
        .open(common::source_cdylib())
        .expect("load libstyx_daedalus_source.so");
    set.add(plugin, &mut registry, &mut backends)
        .expect("PluginSet::add");

    let graph_json = format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{"isp0": "styx:frame", "isp1": "styx:frame"}}}},
              {{"id": "styx.source",
                "consts": {}}},
              {{"id": "styx.second"}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "frame"}}, "to": {{"node": 0, "port": "isp0"}}}},
              {{"from": {{"node": 1, "port": "frame"}}, "to": {{"node": 2, "port": "frame"}}}},
              {{"from": {{"node": 2, "port": "second"}}, "to": {{"node": 0, "port": "isp1"}}}}
            ]
          }}
        }}"#,
        common::source_consts_json(&sock0, Some(&sock1), false, 0)
    );
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

    let accept_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok0, mut ok1) = (false, false);
        while !(ok0 && ok1) {
            if !ok0 {
                ok0 = ring0.accept_pending();
            }
            if !ok1 {
                ok1 = ring1.accept_pending();
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        (ring0, ring1)
    });
    host.step().expect("connect");
    let (mut ring0, mut ring1) = accept_thread.join().expect("accept");

    // Warm up the plugin's Owner pool and both sides' Daedalus foreign-handle record pools.
    for id in 1..=16u64 {
        ring1.publish(id, id as u8, 1000);
        ring0.publish(id, id as u8, 1000);
        host.step().expect("warmup step");
        let v0 = host
            .host()
            .take_value("isp0")
            .expect("take isp0")
            .expect("isp0");
        let v1 = host
            .host()
            .take_value("isp1")
            .expect("take isp1")
            .expect("isp1");
        let f0 = StyxFrame::checked(SharedForeign::new(
            v0.foreign_handle().expect("foreign isp0").clone(),
        ))
        .expect("f0");
        let f1 = StyxFrame::checked(SharedForeign::new(
            v1.foreign_handle().expect("foreign isp1").clone(),
        ))
        .expect("f1");
        assert_eq!(f0.id(), id);
        assert_eq!(f1.id(), id);
    }

    let copies_before: usize = copy_counters().iter().map(|c| c.copies()).sum();
    ALLOCS.store(0, Ordering::SeqCst);

    for id in 17..=66u64 {
        ring1.publish(id, id as u8, 1000);
        ring0.publish(id, id as u8, 1000);

        COUNTING.store(true, Ordering::SeqCst);
        host.step().expect("steady-state step");
        let v0 = host
            .host()
            .take_value("isp0")
            .expect("take isp0")
            .expect("isp0");
        let v1 = host
            .host()
            .take_value("isp1")
            .expect("take isp1")
            .expect("isp1");
        let f0 = StyxFrame::checked(SharedForeign::new(
            v0.foreign_handle().expect("foreign isp0").clone(),
        ))
        .expect("f0");
        let f1 = StyxFrame::checked(SharedForeign::new(
            v1.foreign_handle().expect("foreign isp1").clone(),
        ))
        .expect("f1");
        let ok = f0.id() == id && f1.id() == id;
        drop(f0);
        drop(f1);
        drop(v0);
        drop(v1);
        COUNTING.store(false, Ordering::SeqCst);
        assert!(ok);
    }

    let steady_allocs = ALLOCS.load(Ordering::SeqCst);
    let copies_after: usize = copy_counters().iter().map(|c| c.copies()).sum();
    assert_eq!(
        steady_allocs, 0,
        "steady-state paired cdylib source allocated {steady_allocs} times over 50 frames"
    );
    assert_eq!(copies_after, copies_before, "zero pixel copies");
}
