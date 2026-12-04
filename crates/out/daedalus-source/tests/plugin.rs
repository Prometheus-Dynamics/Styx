//! Integration tests proving `libstyx_daedalus_source.so` plugs straight into
//! `daedalus_loader::PluginSet` (Seam 1 Option A) with:
//!
//! - automatic `styx:frame` foreign-type discovery (no manual `with_plugin_frames`),
//! - zero pixel copies on single-socket and paired (`isp0` + `isp1`) streams,
//! - cross-plugin `cdylib -> cdylib` zero-copy frame sharing (both load orders) when
//!   `libstyx_daedalus_fixture.so` is present beside it,
//! - paired `styx:frame_second` v1 extraction via `styx.second`,
//! - automatic reconnect across `StreamEnd::Reconfigured`,
//! - clean ring-hold release on teardown.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

use crate::common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use daedalus::prelude::*;
use daedalus_abi::SharedForeign;
use daedalus_backend::Backend;
use daedalus_loader::{Loader, PluginSet};
use daedalus_types::TypeKey;
use styx_controls::FrameMetadata;
use styx_daedalus::{FRAME_KEY, StyxFrame};
use styx_frame::copy_counters;

fn take_frame(host: &mut LoadedHost, port: &str) -> StyxFrame {
    let val = host
        .host()
        .take_value(port)
        .expect("take_value")
        .expect("port emitted a frame");
    let handle = val.foreign_handle().expect("foreign value");
    StyxFrame::checked(SharedForeign::new(handle.clone())).expect("valid styx:frame handle")
}

fn total_copies() -> usize {
    copy_counters().iter().map(|c| c.copies()).sum()
}

fn load_source_in_set() -> (PluginSet, Registry, Vec<Arc<dyn Backend>>) {
    let mut set = PluginSet::new();
    let mut registry = Registry::new();
    let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
    let plugin = Loader::new()
        .open(common::source_cdylib())
        .expect("load libstyx_daedalus_source.so");
    assert_eq!(plugin.foreign_types(), [TypeKey::new(FRAME_KEY)]);
    set.add(plugin, &mut registry, &mut backends)
        .expect("PluginSet::add accepts styx-daedalus-source");
    assert_eq!(set.foreign_types(), [TypeKey::new(FRAME_KEY)]);
    (set, registry, backends)
}

#[test]
fn plugin_auto_declares_styx_frame_and_config_has_no_faults() {
    // Also verify in-process node registration config self-check.
    let mut in_proc = Registry::new();
    in_proc
        .register_all(&styx_daedalus_source::NODES)
        .expect("register nodes");
    assert_eq!(
        in_proc.config_faults(),
        Vec::<String>::new(),
        "SourceConfig defaults and limits must be consistent"
    );

    let (mut set, mut registry, mut backends) = load_source_in_set();
    assert!(registry.entry("styx.source").is_some());
    assert!(registry.entry("styx.second").is_some());
    assert_eq!(set.foreign_types(), [TypeKey::new(FRAME_KEY)]);

    let taken = set
        .take_out("styx-daedalus-source", &mut registry, &mut backends)
        .expect("take out plugin");
    assert!(taken.library_closed);
    assert!(set.foreign_types().is_empty());
}

#[test]
fn single_socket_source_streams_frames_through_loaded_cdylib_with_zero_copies() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock0 = dir.path().join("isp0.sock");
    let mut ring0 = common::TestRing::bind(sock0.clone(), common::W0, common::H0, 8);

    let (_set, registry, backends) = load_source_in_set();
    let graph_json = format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{"frame": "styx:frame"}}}},
              {{"id": "styx.source",
                "consts": {}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "frame"}}, "to": {{"node": 0, "port": "frame"}}}}
            ]
          }}
        }}"#,
        common::source_consts_json(&sock0, None, false, 0)
    );

    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse graph").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default())
        .expect("plan with PluginSet auto-discovered styx:frame");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load host");

    let copies_before = total_copies();

    // First step connects styx.source to the listener (which accepts on our thread).
    // Connect runs inside step() via UnixStream::connect; since listener is bound, connect
    // succeeds immediately and awaits handshake while we accept in a tiny helper thread.
    let accept_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ring0.accept_pending() {
            assert!(Instant::now() < deadline, "styx.source never connected");
            std::thread::sleep(Duration::from_millis(2));
        }
        ring0
    });

    host.step().expect("connect tick");
    let mut ring0 = accept_thread.join().expect("accepted");

    // Publish 20 frames and step through the loaded cdylib plugin.
    for id in 1..=20u64 {
        let fill = (id as u8).wrapping_mul(7).wrapping_add(3);
        let exp_us = 1000 + (id as u32) * 100;
        ring0.publish(id, fill, exp_us);

        host.step().expect("frame tick");
        let frame = take_frame(&mut host, "frame");
        assert_eq!(frame.id(), id);
        assert_eq!(frame.entry().width, common::W0);
        assert_eq!(frame.entry().height, common::H0);
        let bytes = frame.bytes().expect("mapped bytes through handle");
        assert_eq!(bytes.len(), common::PAYLOAD0);
        assert!(bytes.iter().all(|&b| b == fill));
        let mut meta_buf = [0u8; 512];
        let meta_len = frame.meta(&mut meta_buf);
        let meta = FrameMetadata::from_bytes(&meta_buf[..meta_len]).expect("decode metadata");
        assert_eq!(meta.exposure_us, exp_us);
        assert!(frame.second().is_none());
        drop(frame);
    }

    assert_eq!(total_copies(), copies_before, "zero pixel copies");
    drop(host);
    // Producer reclaims all buffers once host (and SourceState) drops.
    ring0.publish(99, 0xAA, 5000);
}

#[test]
fn paired_source_delivers_isp0_and_isp1_across_cdylib_and_reconnects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock0 = dir.path().join("isp0.sock");
    let sock1 = dir.path().join("isp1.sock");
    let mut ring0 = common::TestRing::bind(sock0.clone(), common::W0, common::H0, 8);
    let mut ring1 = common::TestRing::bind(sock1.clone(), common::W1, common::H1, 8);

    let (_set, registry, backends) = load_source_in_set();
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
    let graph = GraphDoc::parse(&graph_json).expect("parse graph").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan paired graph");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load paired host");

    let copies_before = total_copies();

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
            assert!(Instant::now() < deadline, "paired rings never connected");
            std::thread::sleep(Duration::from_millis(2));
        }
        (ring0, ring1)
    });

    host.step().expect("connect paired tick");
    let (mut ring0, mut ring1) = accept_thread.join().expect("accepted paired");

    // Publish isp1 before isp0 (styx-service order) for 15 frames.
    for id in 1..=15u64 {
        let fill0 = (id as u8).wrapping_mul(3).wrapping_add(1);
        let fill1 = (id as u8).wrapping_mul(5).wrapping_add(2);
        ring1.publish(id, fill1, 2000);
        ring0.publish(id, fill0, 2000);

        host.step().expect("paired tick");

        let f0 = take_frame(&mut host, "isp0");
        let f1 = take_frame(&mut host, "isp1");
        let f1_via_handle = f0.second().expect("styx:frame_second v1 attached on isp0");

        assert_eq!(f0.id(), id);
        assert_eq!(f1.id(), id);
        assert_eq!(f1_via_handle.id(), id);
        assert_eq!(
            (f0.entry().width, f0.entry().height),
            (common::W0, common::H0)
        );
        assert_eq!(
            (f1.entry().width, f1.entry().height),
            (common::W1, common::H1)
        );
        assert!(f0.bytes().unwrap().iter().all(|&b| b == fill0));
        assert!(f1.bytes().unwrap().iter().all(|&b| b == fill1));
        // Zero-copy proof: styx.second returns the exact same mapped address as f0.second().
        assert_eq!(
            f1.bytes().unwrap().as_ptr(),
            f1_via_handle.bytes().unwrap().as_ptr()
        );
    }

    // Reconfigure both producers in place (mode/ISP output change) and prove automatic reconnect!
    ring0.rebind_same_path();
    ring1.rebind_same_path();

    let reaccept = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok0, mut ok1) = (false, false);
        while !(ok0 && ok1) {
            if !ok0 {
                ok0 = ring0.accept_pending();
            }
            if !ok1 {
                ok1 = ring1.accept_pending();
            }
            assert!(Instant::now() < deadline, "paired rings did not reconnect");
            std::thread::sleep(Duration::from_millis(2));
        }
        (ring0, ring1)
    });

    // One step observes StreamEnd::Reconfigured and reconnects immediately.
    host.step().expect("reconnect tick");
    let (mut ring0, mut ring1) = reaccept.join().expect("reconnected");

    ring1.publish(100, 0x5A, 3333);
    ring0.publish(100, 0xA5, 3333);
    host.step().expect("post-reconnect tick");
    let f0 = take_frame(&mut host, "isp0");
    assert_eq!(f0.id(), 100);
    assert_eq!(f0.second().expect("isp1 after reconnect").id(), 100);

    assert_eq!(total_copies(), copies_before, "zero pixel copies");
}

#[test]
fn cross_plugin_chain_works_in_both_load_orders_when_fixture_is_built() {
    let Some(fixture_path) = common::find_cdylib("styx_daedalus_fixture") else {
        // Only runs when styx-daedalus-fixture cdylib is also built in the target dir.
        return;
    };
    let source_path = common::source_cdylib();

    for source_first in [true, false] {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock0 = dir.path().join("isp0.sock");
        let mut ring0 = common::TestRing::bind(sock0.clone(), common::W0, common::H0, 8);

        let mut set = PluginSet::new();
        let mut registry = Registry::new();
        let mut backends: Vec<Arc<dyn Backend>> = Vec::new();
        let paths = if source_first {
            [source_path.clone(), fixture_path.clone()]
        } else {
            [fixture_path.clone(), source_path.clone()]
        };
        for p in paths {
            let plugin = Loader::new().open(&p).expect("load plugin");
            set.add(plugin, &mut registry, &mut backends)
                .expect("PluginSet::add");
        }
        assert_eq!(set.foreign_types(), [TypeKey::new(FRAME_KEY)]);

        let graph_json = format!(
            r#"{{
              "format": "daedalus.graph",
              "schema_version": 1,
              "graph": {{
                "nodes": [
                  {{"id": "host", "kind": "host_bridge",
                    "port_types": {{"out": "styx:frame", "id": "u64", "at": "u64", "fd": "u64"}}}},
                  {{"id": "styx.source",
                    "consts": {}}},
                  {{"id": "styx_fixture.pass"}},
                  {{"id": "styx_fixture.id"}},
                  {{"id": "styx_fixture.at"}},
                  {{"id": "styx_fixture.fd"}}
                ],
                "edges": [
                  {{"from": {{"node": 1, "port": "frame"}}, "to": {{"node": 2, "port": "frame"}}}},
                  {{"from": {{"node": 2, "port": "frame"}}, "to": {{"node": 0, "port": "out"}}}},
                  {{"from": {{"node": 2, "port": "frame"}}, "to": {{"node": 3, "port": "frame"}}}},
                  {{"from": {{"node": 2, "port": "frame"}}, "to": {{"node": 4, "port": "frame"}}}},
                  {{"from": {{"node": 2, "port": "frame"}}, "to": {{"node": 5, "port": "frame"}}}},
                  {{"from": {{"node": 3, "port": "id"}}, "to": {{"node": 0, "port": "id"}}}},
                  {{"from": {{"node": 4, "port": "at"}}, "to": {{"node": 0, "port": "at"}}}},
                  {{"from": {{"node": 5, "port": "fd"}}, "to": {{"node": 0, "port": "fd"}}}}
                ]
              }}
            }}"#,
            common::source_consts_json(&sock0, None, false, 0)
        );
        let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
        let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
        let planned = plan(&graph, &registry, &refs, &Config::default())
            .expect("cross-plugin graph plans in any load order");
        let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

        let accept_thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ring0.accept_pending() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(2));
            }
            ring0
        });
        host.step().expect("connect");
        let mut ring0 = accept_thread.join().expect("accept");

        let copies_before = total_copies();
        for id in 1..=10u64 {
            ring0.publish(id, id as u8, 1234);
            host.step().expect("step");
            let out_frame = take_frame(&mut host, "out");
            let out_ptr = out_frame.bytes().unwrap().as_ptr() as usize as u64;
            let out_fd = u64::try_from(out_frame.buffer().fd).map_or(0, |fd| fd + 1);
            let got_id = host.host().take_copy::<u64>("id").unwrap().unwrap();
            let got_at = host.host().take_copy::<u64>("at").unwrap().unwrap();
            let got_fd = host.host().take_copy::<u64>("fd").unwrap().unwrap();
            assert_eq!(got_id, id);
            assert_eq!(
                got_at, out_ptr,
                "exact same mapped address across cdylib plugins"
            );
            assert_eq!(got_fd, out_fd, "exact same fd across cdylib plugins");
        }
        assert_eq!(total_copies(), copies_before);
    }
}
