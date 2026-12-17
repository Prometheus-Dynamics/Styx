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
use daedalus_types::{Literal, TypeKey};
use styx_controls::FrameMetadata;
use styx_daedalus::{AUTO_SKEW_CAP_NS, FRAME_KEY, StyxFrame};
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
    assert!(registry.entry("styx.stereo_source").is_some());
    assert!(registry.entry("styx.mjpeg_source").is_some());
    assert_eq!(set.foreign_types(), [TypeKey::new(FRAME_KEY)]);

    let taken = set
        .take_out("styx-daedalus-source", &mut registry, &mut backends)
        .expect("take out plugin");
    assert!(taken.library_closed);
    assert!(set.foreign_types().is_empty());
}

/// Every node the plugin registers has a short title a node editor shows (`#[node(label)]`),
/// read back through the loaded library's declaration, not a title made from its id; and every
/// ranged config field lists its limits and step.
#[test]
fn every_registered_node_has_a_title_and_its_ranges_reach_the_listing() {
    let (_set, registry, _backends) = load_source_in_set();
    let mut titles: Vec<(&str, &str)> = registry
        .entries()
        .map(|entry| (entry.decl.id, entry.decl.label))
        .collect();
    titles.sort_unstable();
    assert_eq!(
        titles.len(),
        styx_daedalus_source::NODES.len(),
        "every node of NODES is registered: {titles:?}"
    );
    for (id, label) in &titles {
        let last = id.rsplit('.').next().unwrap_or(id);
        assert!(!label.trim().is_empty(), "{id} has no title");
        assert!(
            !label.to_lowercase().contains("styx") && !label.contains('.') && !label.contains('_'),
            "{id}'s title {label:?} reads as an id"
        );
        assert_ne!(
            label.to_lowercase(),
            last.replace('_', " "),
            "{id}'s title is its id"
        );
    }
    assert_eq!(
        titles,
        [
            ("styx.mjpeg_source", "Network Camera Input"),
            ("styx.second", "Second Stream"),
            ("styx.source", "Camera Input"),
            ("styx.stereo_source", "Stereo Camera Input"),
        ]
    );

    let ranged = [
        ("styx.source", "wait_ms", 0, 5000, 1),
        ("styx.stereo_source", "wait_ms", 0, 5000, 1),
        ("styx.stereo_source", "max_skew_ns", 0, 500_000_000, 100_000),
        ("styx.stereo_source", "history", 1, 4, 1),
        ("styx.mjpeg_source", "wait_ms", 0, 5000, 1),
    ];
    for (id, field, min, max, step) in ranged {
        let decl = registry.entry(id).expect(id).decl;
        let port = decl
            .config
            .iter()
            .flat_map(|config| config.fields.iter())
            .find(|port| port.name == field)
            .unwrap_or_else(|| panic!("{id} has no config field {field}"));
        let int = |lit: &Option<Literal<'static>>| match lit {
            Some(Literal::Int(v)) => Some(*v),
            _ => None,
        };
        assert_eq!(
            (
                int(&port.rule.min),
                int(&port.rule.max),
                int(&port.rule.step)
            ),
            (Some(min), Some(max), Some(step)),
            "{id}.{field}'s rule"
        );
    }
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
    assert_eq!(ring0.producer.readers().len(), 1);
    drop(host);
    // Producer reclaims all buffers once host (and SourceState) drops, and the reader's socket is
    // closed: the producer finds it gone within 8 frames.
    for id in 99..107 {
        ring0.publish(id, 0xAA, 5000);
    }
    assert!(
        ring0.producer.readers().is_empty(),
        "dropping the host left the reader connected"
    );
}

/// A graph of one `styx.source`.
fn source_graph_json(consts: &str) -> String {
    format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{"frame": "styx:frame"}}}},
              {{"id": "styx.source", "consts": {consts}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "frame"}}, "to": {{"node": 0, "port": "frame"}}}}
            ]
          }}
        }}"#
    )
}

/// How many times `host` steps in half a second, and the time its thread spent on the CPU.
fn steps_in_half_a_second(host: &mut LoadedHost) -> (u32, Duration) {
    let on_cpu = || {
        let text = std::fs::read_to_string("/proc/thread-self/schedstat").expect("schedstat");
        let ns = text.split(' ').next().and_then(|ns| ns.parse().ok());
        Duration::from_nanos(ns.expect("the thread's time on the CPU"))
    };
    let (start, cpu) = (Instant::now(), on_cpu());
    let mut steps = 0;
    while start.elapsed() < Duration::from_millis(500) {
        host.step().expect("step");
        steps += 1;
    }
    (steps, on_cpu() - cpu)
}

/// A host steps its graph in a loop. A source with no frame to give waits in its step, whatever
/// the reason there is none: no camera there, or one whose frames it may hold no more of.
#[test]
fn a_source_with_no_frame_to_give_waits_for_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("cam.sock");
    let (_set, registry, backends) = load_source_in_set();
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let load = |json: &str| {
        let graph = GraphDoc::parse(json).expect("parse graph").graph;
        let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
        LoadedHost::load(planned, LoadOptions::default()).expect("load host")
    };
    let waits = |what: &str, host: &mut LoadedHost| {
        let (steps, cpu) = steps_in_half_a_second(host);
        println!("{what}: {steps} steps in 0.5 s, {cpu:?} on the CPU");
        // Each waits 16 ms: 31 steps.
        assert!(steps < 100, "{what}: {steps} steps in 0.5 s");
        assert!(cpu < Duration::from_millis(250), "{what}: {cpu:?} of 0.5 s");
    };

    // No camera: no socket at all.
    let single = source_graph_json(&common::source_consts_json(&sock, None, true, 0));
    waits("no socket", &mut load(&single));
    let gone = dir.path().join("gone.sock");
    waits(
        "no sockets, stereo",
        &mut load(&stereo_graph_json(&sock, &gone, 0, true, 0, 1)),
    );

    // A camera that has a frame, and a reader that may hold no more.
    let mut ring = common::TestRing::bind(sock, common::W0, common::H0, 8);
    let mut host = load(&single);
    let accept = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ring.accept_pending() {
            assert!(Instant::now() < deadline, "styx.source never connected");
            std::thread::sleep(Duration::from_millis(2));
        }
        ring
    });
    host.step().expect("connect");
    let mut ring = accept.join().expect("accepted");
    let held: Vec<StyxFrame> = (1..=4)
        .map(|id| {
            ring.publish(id, 1, 1000);
            host.step().expect("step");
            take_frame(&mut host, "frame")
        })
        .collect();
    ring.publish(5, 1, 1000);
    waits("at its limit of frames held", &mut host);
    drop(held);

    // A camera that ended, and one whose service answers nothing.
    for _ in 0..3 {
        host.step().expect("step");
        drop(try_take_frame(&mut host, "frame"));
    }
    ring.producer.end(styx_socket::StreamEnd::Closed);
    drop(ring);
    waits("a camera that ended", &mut host);
    let silent = dir.path().join("silent.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&silent).expect("bind");
    let single = source_graph_json(&common::source_consts_json(&silent, None, true, 0));
    let mut host = load(&single);
    host.step().expect("a step that ends");
    waits("a service that answers nothing", &mut host);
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

fn try_take_frame(host: &mut LoadedHost, port: &str) -> Option<StyxFrame> {
    let val = host.host().take_value(port).expect("take_value")?;
    let handle = val.foreign_handle().expect("foreign value");
    Some(StyxFrame::checked(SharedForeign::new(handle.clone())).expect("valid styx:frame handle"))
}

fn stereo_graph_json(
    left: &std::path::Path,
    right: &std::path::Path,
    max_skew_ns: u64,
    latest: bool,
    wait_ms: u64,
    history: u64,
) -> String {
    format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{"left": "styx:frame", "right": "styx:frame"}}}},
              {{"id": "styx.stereo_source",
                "consts": {}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "left"}}, "to": {{"node": 0, "port": "left"}}}},
              {{"from": {{"node": 1, "port": "right"}}, "to": {{"node": 0, "port": "right"}}}}
            ]
          }}
        }}"#,
        common::stereo_source_consts_json(left, right, max_skew_ns, latest, wait_ms, history)
    )
}

#[test]
fn stereo_source_pairs_within_skew_drops_stale_and_reconnects_with_zero_copies() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_l = dir.path().join("left.sock");
    let sock_r = dir.path().join("right.sock");
    let mut ring_l = common::TestRing::bind(sock_l.clone(), common::W0, common::H0, 8);
    let mut ring_r = common::TestRing::bind(sock_r.clone(), common::W0, common::H0, 8);

    let max_skew_ns = 4_000_000u64;
    let (_set, registry, backends) = load_source_in_set();
    let graph_json = stereo_graph_json(&sock_l, &sock_r, max_skew_ns, true, 0, 1);
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan stereo graph");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load stereo host");

    let accept_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(Instant::now() < deadline, "stereo_source never connected");
            std::thread::sleep(Duration::from_millis(2));
        }
        (ring_l, ring_r)
    });
    host.step().expect("connect tick");
    let (mut ring_l, mut ring_r) = accept_thread.join().expect("accepted");

    let copies_before = total_copies();

    // 1. Skew > max_skew_ns (10 ms vs 20 ms -> 10 ms > 4 ms): older left frame is dropped,
    //    nothing emitted until left catches up to right@20ms.
    ring_l.publish_at(1, 10_000_000, 0x11, 1000);
    ring_r.publish_at(101, 20_000_000, 0x22, 1000);
    host.step().expect("skewed tick");
    assert!(try_take_frame(&mut host, "left").is_none());
    assert!(try_take_frame(&mut host, "right").is_none());

    // Left catches up at 21.5 ms (skew = 1.5 ms <= 4 ms): pairs with pending right@20ms!
    ring_l.publish_at(2, 21_500_000, 0x33, 1200);
    host.step().expect("aligned tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!(fl.id(), 2);
    assert_eq!(fr.id(), 101);
    assert!(fl.entry().timestamp_ns.abs_diff(fr.entry().timestamp_ns) <= max_skew_ns);
    assert!(fl.bytes().unwrap().iter().all(|&b| b == 0x33));
    assert!(fr.bytes().unwrap().iter().all(|&b| b == 0x22));
    drop((fl, fr));

    // 2. latest=true drop-old semantics: queue 3 aligned pairs (30ms, 40ms, 50ms) PLUS an
    //    extra unmatched left frame at 60ms (left 1 frame ahead of right). One step must return
    //    the newest aligned pair (50ms) without losing left@60ms for the next tick!
    ring_l.publish_at(3, 30_000_000, 0x41, 1000);
    ring_r.publish_at(103, 30_800_000, 0x51, 1000);
    ring_l.publish_at(4, 40_000_000, 0x42, 1000);
    ring_r.publish_at(104, 40_500_000, 0x52, 1000);
    ring_l.publish_at(5, 50_000_000, 0x43, 1000);
    ring_r.publish_at(105, 50_900_000, 0x53, 1000);
    ring_l.publish_at(6, 60_000_000, 0x44, 1000);

    host.step().expect("latest pair tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!(fl.id(), 5, "latest=true must deliver newest aligned left");
    assert_eq!(
        fr.id(),
        105,
        "latest=true must deliver newest aligned right"
    );
    assert!(fl.bytes().unwrap().iter().all(|&b| b == 0x43));
    assert!(fr.bytes().unwrap().iter().all(|&b| b == 0x53));
    drop((fl, fr));

    // Now right@60.2ms arrives: pairs immediately with left@60ms on the very next tick.
    ring_r.publish_at(106, 60_200_000, 0x54, 1000);
    host.step().expect("follow-up tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!(fl.id(), 6);
    assert_eq!(fr.id(), 106);
    assert!(fl.entry().timestamp_ns.abs_diff(fr.entry().timestamp_ns) <= max_skew_ns);
    drop((fl, fr));

    // 3. Reconfiguration on the right socket triggers automatic reconnect of the stereo pair.
    ring_r.rebind_same_path();
    let reaccept = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(Instant::now() < deadline, "stereo_source never reconnected");
            std::thread::sleep(Duration::from_millis(2));
        }
        (ring_l, ring_r)
    });
    host.step().expect("detect reconfigured + reconnect");
    let (mut ring_l, mut ring_r) = reaccept.join().expect("reaccepted");

    ring_l.publish_at(7, 70_000_000, 0x77, 1500);
    ring_r.publish_at(107, 70_300_000, 0x88, 1500);
    host.step().expect("post-reconnect tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!(fl.id(), 7);
    assert_eq!(fr.id(), 107);
    assert!(fl.bytes().unwrap().iter().all(|&b| b == 0x77));
    assert!(fr.bytes().unwrap().iter().all(|&b| b == 0x88));
    drop((fl, fr));

    assert_eq!(total_copies(), copies_before, "zero pixel copies");
    drop(host);
    // Both producers reclaim all buffers cleanly after StereoSourceState drops.
    ring_l.publish_at(99, 99_000_000, 0xAA, 1000);
    ring_r.publish_at(199, 99_000_000, 0xBB, 1000);
}

/// The Raze #2 case of DEV-ROUND-1: a CSI camera at 120 fps whose frames are out 1 ms after their
/// time, and a USB camera at about 20 fps whose frames are out 34 to 81 ms after their time, so
/// the CSI frame of a USB frame's moment is several frames old when the USB frame comes. The left
/// ring is shaped like an ISP output: `left_buffers`, of which readers may hold all but
/// `left_reserve`, and it keeps 2.
///
/// Returns `(pairs, right frames, reserve cuts on the left ring)`.
fn late_partner_run(
    left_buffers: usize,
    left_reserve: usize,
    history: u64,
    jitter_ns: u64,
) -> (u64, u64, u64) {
    late_partner_run_long(
        left_buffers,
        left_reserve,
        history,
        jitter_ns,
        1,
        0x2545_f491_4f6c_dd1d,
    )
}

fn late_partner_run_long(
    left_buffers: usize,
    left_reserve: usize,
    history: u64,
    jitter_ns: u64,
    scale: u64,
    seed0: u64,
) -> (u64, u64, u64) {
    let replay = stereo_replay(
        &late_partner_events(jitter_ns, scale, seed0),
        RingShape {
            buffers: left_buffers,
            reserve: left_reserve,
            keep: 2,
        },
        RingShape {
            buffers: 4,
            reserve: 0,
            keep: 1,
        },
        history,
        4_000_000,
    );
    eprintln!(
        "late partner: history {history}: {} pairs of {} right frames, {} cuts",
        replay.pairs, replay.rights, replay.left_cuts
    );
    (replay.pairs, replay.rights, replay.left_cuts)
}

/// The frames of [`late_partner_run_long`], in arrival order, over 3 s times `scale`: a left
/// camera at 120 fps out 1 ms after its time, a right one every 49.6 ms (plus jitter, uniform in
/// +-`jitter_ns`) out 34 to 81 ms after its time.
fn late_partner_events(jitter_ns: u64, scale: u64, seed0: u64) -> Vec<Arrival> {
    const BASE: u64 = 1_000_000_000;
    const LEFT_PERIOD: u64 = 8_333_333;
    const RIGHT_PERIOD: u64 = 49_600_000;
    const LAGS_MS: [u64; 6] = [34, 81, 52, 67, 45, 76];
    let mut events = Vec::new();
    for i in 0..360u64 * scale {
        let t = BASE + i * LEFT_PERIOD;
        events.push(Arrival {
            arrival_ns: t + 1_000_000,
            left: true,
            id: i + 1,
            stamp_ns: t,
        });
    }
    let mut seed = seed0;
    for j in 0..58u64 * scale {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let jitter = if jitter_ns == 0 {
            0
        } else {
            seed % (2 * jitter_ns + 1)
        };
        let t = BASE + 100_000_000 + j * RIGHT_PERIOD + jitter - jitter_ns;
        let arrival = t + LAGS_MS[(j % 6) as usize] * 1_000_000;
        if arrival < BASE + 360 * scale * LEFT_PERIOD {
            events.push(Arrival {
                arrival_ns: arrival,
                left: false,
                id: 1001 + j,
                stamp_ns: t,
            });
        }
    }
    sort_arrivals(&mut events);
    events
}

/// One frame of a stereo replay: when it reached its ring, which camera, its id and its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arrival {
    arrival_ns: u64,
    left: bool,
    id: u64,
    stamp_ns: u64,
}

/// In arrival order; a left and a right frame that reached their rings at once go left first.
fn sort_arrivals(events: &mut [Arrival]) {
    events.sort_by_key(|e| (e.arrival_ns, !e.left, e.id));
}

/// A ring of a stereo replay: its buffers, the reserve readers must leave, the frames it keeps.
#[derive(Debug, Clone, Copy)]
struct RingShape {
    buffers: usize,
    reserve: usize,
    keep: usize,
}

/// What a stereo replay paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Replay {
    pairs: u64,
    lefts: u64,
    rights: u64,
    left_cuts: u64,
    right_cuts: u64,
    /// The pairs' skews `|t_left - t_right|`, summed, and the largest, ns.
    skew_sum_ns: u64,
    skew_max_ns: u64,
}

/// Publishes `events` in order on two rings shaped `left` and `right`, steps a loaded
/// `stereo_source` (latest, `history`, `max_skew_ns`) once after each, and counts the pairs it
/// gives. The node runs as on a board, through the plugin; only its wake-ups differ: it steps once
/// per frame published here, where a board's steps on its doorbells (`wait_ms`).
fn stereo_replay(
    events: &[Arrival],
    left: RingShape,
    right: RingShape,
    history: u64,
    max_skew_ns: u64,
) -> Replay {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_l = dir.path().join("left_replay.sock");
    let sock_r = dir.path().join("right_replay.sock");
    let mut ring_l = common::TestRing::bind(sock_l.clone(), common::W0, common::H0, left.buffers);
    let mut ring_r = common::TestRing::bind(sock_r.clone(), common::W0, common::H0, right.buffers);
    ring_l.producer.set_keep(left.keep);
    ring_l.producer.set_reserve(left.reserve);
    ring_r.producer.set_keep(right.keep);
    ring_r.producer.set_reserve(right.reserve);

    let (_set, registry, backends) = load_source_in_set();
    let graph_json = stereo_graph_json(&sock_l, &sock_r, max_skew_ns, true, 1, history);
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

    let accept_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(Instant::now() < deadline, "stereo_source never connected");
            std::thread::sleep(Duration::from_millis(2));
        }
        (ring_l, ring_r)
    });
    host.step().expect("connect tick");
    let (mut ring_l, mut ring_r) = accept_thread.join().expect("accepted");

    let copies_before = total_copies();
    let (mut pairs, mut lefts, mut rights) = (0u64, 0u64, 0u64);
    let (mut skew_sum, mut skew_max) = (0u64, 0u64);
    for e in events {
        if e.left {
            lefts += 1;
            ring_l.publish_at(e.id, e.stamp_ns, 0x10, 1000);
            ring_l.producer.reclaim();
        } else {
            rights += 1;
            ring_r.publish_at(e.id, e.stamp_ns, 0x20, 1000);
            ring_r.producer.reclaim();
        }
        host.step().expect("tick");
        let fl = try_take_frame(&mut host, "left");
        let fr = try_take_frame(&mut host, "right");
        // The step's pair is let go at the end of the step, before the next frame, as a board's
        // graph lets it go once its nodes ran.
        let _pair = match (fl, fr) {
            (Some(fl), Some(fr)) => {
                let skew = fl.entry().timestamp_ns.abs_diff(fr.entry().timestamp_ns);
                // 0 follows the streams, at most its cap.
                let limit = if max_skew_ns == 0 {
                    AUTO_SKEW_CAP_NS
                } else {
                    max_skew_ns
                };
                assert!(skew <= limit, "pair skew {skew} ns over the limit");
                pairs += 1;
                skew_sum += skew;
                skew_max = skew_max.max(skew);
                Some((fl, fr))
            }
            (None, None) => None,
            _ => panic!("stereo_source gave one side without the other"),
        };
    }

    assert_eq!(total_copies(), copies_before, "zero pixel copies");
    drop(host);
    Replay {
        pairs,
        lefts,
        rights,
        left_cuts: ring_l.producer.stats().cut_off_for_reserve,
        right_cuts: ring_r.producer.stats().cut_off_for_reserve,
        skew_sum_ns: skew_sum,
        skew_max_ns: skew_max,
    }
}

/// The header of a `styx-measure read --trace` file: one frame a line, its id (the driver's
/// sequence on V4L2), its capture time and when the reader had it, `CLOCK_MONOTONIC` ns.
const TRACE_HEADER: &str = "id,capture_ns,reader_ns";

/// Reads a `styx-measure` trace of one camera into replay frames, arriving when its reader had
/// them.
fn read_trace(text: &str, left: bool) -> Vec<Arrival> {
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some(TRACE_HEADER), "not a styx-measure trace");
    lines
        .filter(|line| !line.is_empty())
        .map(|line| {
            let fields: Vec<u64> = line
                .split(',')
                .map(|f| f.parse().expect("a trace field is a number"))
                .collect();
            assert_eq!(fields.len(), 3, "a trace line has 3 fields: {line}");
            Arrival {
                arrival_ns: fields[2],
                left,
                id: fields[0],
                stamp_ns: fields[1],
            }
        })
        .collect()
}

/// Writes frames as a `styx-measure` trace.
fn write_trace(events: &[Arrival]) -> String {
    let mut out = format!("{TRACE_HEADER}\n");
    for e in events {
        out.push_str(&format!("{},{},{}\n", e.id, e.stamp_ns, e.arrival_ns));
    }
    out
}

/// A pair of `styx-measure` traces replays to what the frames in them give: the same frames, in
/// the same order, pair the same. This is how a board's traces become a model: replayed, they
/// must give the pair rate the board gave before a pairing change is judged on them.
#[test]
fn stereo_replay_of_measure_traces_pairs_as_the_frames_in_them() {
    let events = late_partner_events(0, 1, 0x2545_f491_4f6c_dd1d);
    let (lefts, rights): (Vec<Arrival>, Vec<Arrival>) = events.iter().partition(|e| e.left);
    let mut traced = read_trace(&write_trace(&lefts), true);
    traced.extend(read_trace(&write_trace(&rights), false));
    sort_arrivals(&mut traced);
    assert_eq!(traced, events);

    let left = RingShape {
        buffers: 6,
        reserve: 2,
        keep: 2,
    };
    let right = RingShape {
        buffers: 4,
        reserve: 0,
        keep: 1,
    };
    let replayed = stereo_replay(&traced, left, right, 2, 4_000_000);
    assert_eq!(replayed, stereo_replay(&events, left, right, 2, 4_000_000));
    assert_eq!((replayed.lefts, replayed.rights), (360, 58));
    assert!(replayed.pairs > 0, "{replayed:?}");
}

/// History 2 on a ring whose readers may hold 4: a right frame pairs whenever a left frame lies
/// within 4 ms of it. 120 fps puts one within 4.17 ms, so all but about 4 % can pair.
#[test]
fn stereo_source_history_two_pairs_a_partner_up_to_two_periods_late() {
    let (pairs, rights, cuts) = late_partner_run(6, 2, 2, 0);
    assert_eq!(
        cuts, 0,
        "the left reader held more than the ring's reserve allows"
    );
    assert!(
        pairs * 100 >= rights * 85,
        "only {pairs} pairs from {rights} right frames"
    );
}

/// History 1 (the default) on a ring whose readers may hold 3: never cut off, and a right frame
/// pairs when it comes less than about one of its periods late (34 and 45 ms of the six delays,
/// with 49.6 ms frames, and some of the others). Before history it paired none.
#[test]
fn stereo_source_history_one_stays_within_a_tight_ring_and_pairs_a_partner_under_a_period_late() {
    let (pairs, rights, cuts) = late_partner_run(4, 1, 1, 0);
    assert_eq!(
        cuts, 0,
        "the left reader held more than the ring's reserve allows"
    );
    assert!(
        pairs * 3 >= rights,
        "only {pairs} pairs from {rights} right frames"
    );
}

#[test]
fn stereo_source_wait_ms_wakes_on_second_camera_doorbell() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_l = dir.path().join("left_wait.sock");
    let sock_r = dir.path().join("right_wait.sock");
    let mut ring_l = common::TestRing::bind(sock_l.clone(), common::W0, common::H0, 8);
    let mut ring_r = common::TestRing::bind(sock_r.clone(), common::W0, common::H0, 8);

    let (_set, registry, backends) = load_source_in_set();
    let graph_json = stereo_graph_json(&sock_l, &sock_r, 4_000_000, true, 500, 1);
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

    let producer_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        // Publish left first, then right 5 ms later while stereo_source is waiting on wait_ms.
        std::thread::sleep(Duration::from_millis(5));
        ring_l.publish_at(10, 100_000_000, 0xA1, 1000);
        std::thread::sleep(Duration::from_millis(5));
        ring_r.publish_at(20, 101_000_000, 0xB2, 1000);
        (ring_l, ring_r)
    });

    // Single tick connects, waits for left, then waits for right, and emits the aligned pair.
    host.step().expect("blocking stereo wait tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!(fl.id(), 10);
    assert_eq!(fr.id(), 20);
    assert_eq!(
        fl.entry().timestamp_ns.abs_diff(fr.entry().timestamp_ns),
        1_000_000
    );
    drop((fl, fr));
    let _rings = producer_thread.join().expect("producer");
}

#[test]
fn stereo_source_survives_single_camera_stall_and_brownout_without_leaking_buffers() {
    use styx_socket::{Carried, StreamEnd};

    let dir = tempfile::tempdir().expect("tempdir");
    let sock_l = dir.path().join("left_brownout.sock");
    let sock_r = dir.path().join("right_brownout.sock");
    let mut ring_l = common::TestRing::bind(sock_l.clone(), common::W0, common::H0, 8);
    let mut ring_r = common::TestRing::bind(sock_r.clone(), common::W0, common::H0, 8);
    // Tight keep+reserve budget: holding stale frames across wrap-around would cut off the reader.
    ring_l.producer.set_keep(2);
    ring_l.producer.set_reserve(4);
    ring_r.producer.set_keep(2);
    ring_r.producer.set_reserve(4);

    let max_skew_ns = 4_000_000u64;
    let (_set, registry, backends) = load_source_in_set();
    let graph_json = stereo_graph_json(&sock_l, &sock_r, max_skew_ns, true, 40, 1);
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

    let accept_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(Instant::now() < deadline, "stereo_source never connected");
            std::thread::sleep(Duration::from_millis(2));
        }
        (ring_l, ring_r)
    });
    host.step().expect("connect tick");
    let (mut ring_l, mut ring_r) = accept_thread.join().expect("accepted");

    let copies_before = total_copies();

    // 1. Baseline aligned pair.
    ring_l.publish_at(1, 10_000_000, 0x11, 1000);
    ring_l.producer.reclaim();
    ring_r.publish_at(101, 10_500_000, 0x22, 1000);
    ring_r.producer.reclaim();
    host.step().expect("baseline tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!((fl.id(), fr.id()), (1, 101));
    drop((fl, fr));

    // 2. Single-camera stall (`right` enters Retrying while `left` keeps streaming 20 frames):
    //    - `stereo_source` drops any pending left frame so 0 buffers remain pinned on `left`,
    //    - `wait_ms = 40` sleeps cleanly on `right`'s stalled doorbell (no busy-spin, no early
    //      wakeup from `left`'s frames),
    //    - `left` reclaims every buffer with zero reserve cutoffs.
    ring_l.publish_at(2, 20_000_000, 0x12, 1000);
    ring_l.producer.reclaim();
    ring_r.producer.stall(25_000_000);

    let streamer = std::thread::spawn(move || {
        for i in 0..20u64 {
            ring_l.publish_at(3 + i, (30 + i * 10) * 1_000_000, 0x30 + i as u8, 1000);
            ring_l.producer.reclaim();
            std::thread::sleep(Duration::from_millis(1));
        }
        (ring_l, ring_r)
    });

    let t0 = Instant::now();
    host.step().expect("stalled wait tick");
    let waited = t0.elapsed();
    assert!(try_take_frame(&mut host, "left").is_none());
    assert!(try_take_frame(&mut host, "right").is_none());
    assert!(
        waited >= Duration::from_millis(30),
        "wait_ms=40 must sleep on stalled doorbell rather than returning immediately ({waited:?})"
    );

    let (mut ring_l, mut ring_r) = streamer.join().expect("streamer");
    assert_eq!(
        ring_l.producer.stats().cut_off_for_reserve,
        0,
        "healthy left ring must never cut off stereo_source during right stall"
    );

    // 3. `right` resumes and publishes an aligned pair: recovers on the very next tick with zero
    //    stale backlog from the stall window.
    ring_r.producer.resume(Carried::Kept);
    ring_l.publish_at(30, 300_000_000, 0x55, 1000);
    ring_l.producer.reclaim();
    ring_r.publish_at(130, 300_600_000, 0x66, 1000);
    ring_r.producer.reclaim();
    host.step().expect("post-resume tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!(fl.id(), 30);
    assert_eq!(fr.id(), 130);
    assert!(fl.bytes().unwrap().iter().all(|&b| b == 0x55));
    assert!(fr.bytes().unwrap().iter().all(|&b| b == 0x66));
    drop((fl, fr));

    // 4. Hard single-camera failure (`DeviceFailed`) + restart: stereo_source drops both readers,
    //    releases all holds on `left`, backs off, reconnects once `right` returns, and resumes.
    ring_r.rebind_with_end(StreamEnd::DeviceFailed);
    ring_r.producer.set_keep(2);
    ring_r.producer.set_reserve(4);
    host.step().expect("detect right DeviceFailed");
    assert!(try_take_frame(&mut host, "left").is_none());
    assert!(try_take_frame(&mut host, "right").is_none());

    // Healthy `left` keeps streaming freely while `stereo_source` is detached & backing off.
    for i in 0..10u64 {
        ring_l.publish_at(40 + i, (400 + i * 10) * 1_000_000, 0x70, 1000);
        ring_l.producer.reclaim();
    }
    assert_eq!(ring_l.producer.stats().cut_off_for_reserve, 0);

    // Reconnect after the 250 ms initial backoff.
    let reaccept = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(
                Instant::now() < deadline,
                "stereo_source never reconnected after DeviceFailed"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        (ring_l, ring_r)
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !reaccept.is_finished() {
        host.step().expect("backoff retry tick");
        assert!(
            Instant::now() < deadline,
            "timed out waiting for backoff reconnect"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let (mut ring_l, mut ring_r) = reaccept.join().expect("reaccepted");

    ring_l.publish_at(60, 600_000_000, 0x99, 1400);
    ring_l.producer.reclaim();
    ring_r.publish_at(160, 600_400_000, 0xAA, 1400);
    ring_r.producer.reclaim();
    host.step().expect("post-brownout reconnect tick");
    let fl = take_frame(&mut host, "left");
    let fr = take_frame(&mut host, "right");
    assert_eq!(fl.id(), 60);
    assert_eq!(fr.id(), 160);
    assert!(fl.bytes().unwrap().iter().all(|&b| b == 0x99));
    assert!(fr.bytes().unwrap().iter().all(|&b| b == 0xAA));
    drop((fl, fr));

    assert_eq!(total_copies(), copies_before, "zero pixel copies");
}

fn encode_solid_jpeg(width: usize, height: usize, luma: u8) -> Vec<u8> {
    let y = vec![luma; width * height];
    let mut encoder = styx_jpeg::JpegEncoder::new(85);
    let mut out = vec![0u8; width * height * 3 + 4096];
    let len = encoder
        .encode_fixed(
            &styx_jpeg::PlanarInput::Gray {
                y: &y,
                width,
                height,
                stride: width,
            },
            &mut out,
        )
        .expect("encode solid JPEG");
    out.truncate(len);
    out
}

fn mjpeg_graph_json(url: &str, output_format: &str, latest: bool, wait_ms: u64) -> String {
    format!(
        r#"{{
          "format": "daedalus.graph",
          "schema_version": 1,
          "graph": {{
            "nodes": [
              {{"id": "host", "kind": "host_bridge",
                "port_types": {{"frame": "styx:frame"}}}},
              {{"id": "styx.mjpeg_source",
                "consts": {}}}
            ],
            "edges": [
              {{"from": {{"node": 1, "port": "frame"}}, "to": {{"node": 0, "port": "frame"}}}}
            ]
          }}
        }}"#,
        common::mjpeg_source_consts_json(url, output_format, latest, wait_ms)
    )
}

#[test]
fn mjpeg_source_streams_multipart_http_grey_and_rgb24_and_reconnects() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use styx_format::FourCc;

    let (w, h) = (64usize, 32usize);
    let dark = encode_solid_jpeg(w, h, 40);
    let bright = encode_solid_jpeg(w, h, 220);

    // Ephemeral HTTP MJPEG server:
    // - Conn 1 serves multipart/x-mixed-replace WITH Content-Length (dark frame), then closes
    //   to exercise automatic reconnect.
    // - Conn 2 serves multipart/x-mixed-replace WITHOUT Content-Length (boundary-delimited
    //   bright frames) so both multipart framing modes are proved end-to-end.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral http server");
    let addr = listener.local_addr().expect("local addr");
    let server = std::thread::spawn(move || {
        // Connection 1: Content-Length multipart + clean close.
        if let Ok((mut s1, _)) = listener.accept() {
            let mut req = [0u8; 1024];
            let _ = s1.read(&mut req);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\n\r\n\
                 --frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                dark.len()
            );
            let _ = s1.write_all(hdr.as_bytes());
            let _ = s1.write_all(&dark);
            let _ = s1.write_all(b"\r\n--frame--\r\n");
            let _ = s1.flush();
        }
        // Connection 2: boundary-delimited multipart without Content-Length.
        if let Ok((mut s2, _)) = listener.accept() {
            let mut req = [0u8; 1024];
            let _ = s2.read(&mut req);
            let _ = s2.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=\"--mjpg\"\r\n\r\n",
            );
            for _ in 0..8 {
                if s2
                    .write_all(b"--mjpg\r\nContent-Type: image/jpeg\r\n\r\n")
                    .is_err()
                    || s2.write_all(&bright).is_err()
                    || s2.write_all(b"\r\n").is_err()
                {
                    break;
                }
                let _ = s2.flush();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let url = format!("http://{addr}/stream.mjpg");
    let (_set, registry, backends) = load_source_in_set();
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();

    // 1. Default `"grey"` format: receives dark frame from Conn 1, then reconnects automatically
    //    and receives bright frame from Conn 2.
    let graph = GraphDoc::parse(&mjpeg_graph_json(&url, "grey", false, 50))
        .expect("parse")
        .graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan mjpeg graph");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load mjpeg host");

    let deadline = Instant::now() + Duration::from_secs(5);
    let f1 = loop {
        host.step().expect("step dark");
        if let Some(f) = try_take_frame(&mut host, "frame") {
            break f;
        }
        assert!(
            Instant::now() < deadline,
            "never received Conn 1 MJPEG frame"
        );
    };
    assert_eq!(f1.entry().fourcc, u32::from_le_bytes(FourCc::GREY.bytes()));
    assert_eq!((f1.entry().width, f1.entry().height), (w as u32, h as u32));
    assert!(f1.entry().timestamp_ns > 0, "CLOCK_MONOTONIC timestamp set");
    let bytes1 = f1.bytes().expect("grey bytes");
    assert_eq!(bytes1.len(), w * h);
    let mean1 = bytes1.iter().map(|&b| u64::from(b)).sum::<u64>() / bytes1.len() as u64;
    assert!(mean1 < 80, "expected dark frame (~40), got mean {mean1}");
    let id1 = f1.id();
    drop(f1);

    // Wait for automatic reconnect to Conn 2 (bright frame).
    let deadline = Instant::now() + Duration::from_secs(5);
    let f2 = loop {
        host.step().expect("step bright");
        if let Some(f) = try_take_frame(&mut host, "frame") {
            let bytes = f.bytes().expect("grey bytes");
            let mean = bytes.iter().map(|&b| u64::from(b)).sum::<u64>() / bytes.len() as u64;
            if mean > 180 {
                break f;
            }
        }
        assert!(
            Instant::now() < deadline,
            "never reconnected to Conn 2 MJPEG stream"
        );
    };
    assert!(f2.id() > id1, "monotonic frame id across reconnect");
    assert_eq!(f2.entry().fourcc, u32::from_le_bytes(FourCc::GREY.bytes()));
    drop(f2);
    drop(host);
    server.join().expect("server thread");

    // 2. `"rgb24"` output format from single-frame `image/jpeg` snapshot endpoint.
    let snap_listener = TcpListener::bind("127.0.0.1:0").expect("bind snapshot server");
    let snap_addr = snap_listener.local_addr().expect("snap addr");
    let snap_jpeg = encode_solid_jpeg(w, h, 160);
    let snap_server = std::thread::spawn(move || {
        if let Ok((mut s, _)) = snap_listener.accept() {
            let mut req = [0u8; 1024];
            let _ = s.read(&mut req);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                snap_jpeg.len()
            );
            let _ = s.write_all(hdr.as_bytes());
            let _ = s.write_all(&snap_jpeg);
            let _ = s.flush();
        }
    });
    let snap_url = format!("http://{snap_addr}/snapshot");
    let graph_rgb = GraphDoc::parse(&mjpeg_graph_json(&snap_url, "rgb24", true, 50))
        .expect("parse rgb24")
        .graph;
    let planned_rgb = plan(&graph_rgb, &registry, &refs, &Config::default()).expect("plan rgb24");
    let mut host_rgb = LoadedHost::load(planned_rgb, LoadOptions::default()).expect("load rgb24");
    let deadline = Instant::now() + Duration::from_secs(5);
    let frgb = loop {
        host_rgb.step().expect("step rgb24");
        if let Some(f) = try_take_frame(&mut host_rgb, "frame") {
            break f;
        }
        assert!(Instant::now() < deadline, "never received rgb24 snapshot");
    };
    assert_eq!(
        frgb.entry().fourcc,
        u32::from_le_bytes(FourCc::RG24.bytes())
    );
    assert_eq!(frgb.bytes().expect("rgb24 bytes").len(), w * h * 3);
    drop(frgb);
    drop(host_rgb);
    snap_server.join().expect("snap server");

    // 3. Offline URL: `step()` never panics or hangs past wait_ms.
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").expect("ephemeral port");
        l.local_addr().expect("addr").port()
    };
    let offline_url = format!("http://127.0.0.1:{closed_port}/stream.mjpg");
    let graph_off = GraphDoc::parse(&mjpeg_graph_json(&offline_url, "grey", true, 10))
        .expect("parse offline")
        .graph;
    let planned_off = plan(&graph_off, &registry, &refs, &Config::default()).expect("plan offline");
    let mut host_off = LoadedHost::load(planned_off, LoadOptions::default()).expect("load offline");
    let t0 = Instant::now();
    host_off.step().expect("offline step does not fault");
    assert!(
        t0.elapsed() < Duration::from_millis(250),
        "offline step must not block on network connect"
    );
    assert!(try_take_frame(&mut host_off, "frame").is_none());
}

/// Raze #2, Styx 735ba0c3, a 60 s stereo run at history 2 (HeliOS, 2026-12-09): 30 s of both
/// cameras' frames as `styx-measure read --trace` took them, side by side with stereo_source.
/// - left: cam0's isp1 output, 120 fps, 3600 frames, none lost; its ring 4 buffers, reserve 1.
/// - right: the USB camera (uvcvideo, YUYV 640x240), set to 30 fps; it gave 601 frames, one id in
///   three lost (a buffer queued again a frame late, fixed in afbdf608); its ring 4 buffers,
///   reserve 2, keep 2.
///
/// stereo_source paired 15.19/s over those 30 s, at max_skew 4 ms.
const RAZE2_LEFT: &[u8] = include_bytes!("data/raze2-cam0-isp1.csv.gz");
const RAZE2_RIGHT: &[u8] = include_bytes!("data/raze2-usb.csv.gz");

fn gunzip_str(bytes: &[u8]) -> String {
    use std::io::Read as _;
    let mut s = String::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_string(&mut s)
        .expect("valid gzip");
    s
}

/// The board's frames, replayed through the loaded node, pair at the rate the board measured:
/// the model a pairing change is judged on gives what the board gave. A synthetic model that
/// did not (c9a76c6f) passed here and cost 75 % on the board.
#[test]
fn stereo_replay_of_raze2_traces_pairs_at_the_boards_rate() {
    let mut events = read_trace(&gunzip_str(RAZE2_LEFT), true);
    events.extend(read_trace(&gunzip_str(RAZE2_RIGHT), false));
    sort_arrivals(&mut events);
    let span_ns = events.last().expect("frames").arrival_ns - events[0].arrival_ns;
    let left = RingShape {
        buffers: 4,
        reserve: 1,
        keep: 2,
    };
    let right = RingShape {
        buffers: 4,
        reserve: 2,
        keep: 2,
    };
    let replay = stereo_replay(&events, left, right, 2, 4_000_000);
    let per_s = replay.pairs as f64 * 1e9 / span_ns as f64;
    eprintln!("raze2 replay, history 2: {replay:?}, {per_s:.2} pairs/s (board 15.19)");
    assert_eq!((replay.lefts, replay.rights), (3600, 601));
    assert_eq!((replay.left_cuts, replay.right_cuts), (0, 0));
    assert!(
        (per_s - 15.19).abs() <= 15.19 * 0.03,
        "{per_s:.2} pairs/s replayed, the board paired 15.19/s"
    );
}

/// Raze #2, Styx afbdf608 (dev.1229), 30 s of each camera's frames as `styx-measure read --trace`
/// took them during a stereo run at history 2 and one at history 1 (HeliOS, 2026-12-09): cam0's
/// isp1 output at 120 fps (3600 and 3601 frames) and the USB camera at 30 fps (901 frames each),
/// none lost on either side. stereo_source paired 22.49/s at history 2 and 23.45/s at history 1,
/// at max_skew 4 ms; 861 and 874 of the right frames had a left frame within 4 ms.
const RAZE2_AFBDF608: [(u64, &[u8], &[u8], f64); 2] = [
    (
        2,
        include_bytes!("data/raze2-afbdf608-cam0-isp1-h2.csv.gz"),
        include_bytes!("data/raze2-afbdf608-usb-h2.csv.gz"),
        22.49,
    ),
    (
        1,
        include_bytes!("data/raze2-afbdf608-cam0-isp1-h1.csv.gz"),
        include_bytes!("data/raze2-afbdf608-usb-h1.csv.gz"),
        23.45,
    ),
];

/// Right frames with a left frame within `max_skew_ns` of their time: the most pairs the frames
/// allow.
fn pairable(left: &[Arrival], right: &[Arrival], max_skew_ns: u64) -> usize {
    let mut stamps: Vec<u64> = left.iter().map(|l| l.stamp_ns).collect();
    stamps.sort_unstable();
    right
        .iter()
        .filter(|r| {
            let at = stamps.partition_point(|&t| t < r.stamp_ns);
            [at.checked_sub(1), Some(at)]
                .into_iter()
                .flatten()
                .filter_map(|i| stamps.get(i))
                .any(|&t| t.abs_diff(r.stamp_ns) <= max_skew_ns)
        })
        .count()
}

/// Where the board's unpaired right frames went, after afbdf608 stopped the USB camera's losses,
/// and that they pair now. On the board the node paired about 6 a second short of what the frames
/// allow, short at history 2 by more than at history 1. Replayed with one waiting frame per
/// partner frame expected (as the node then did, and does on a ring that does not say its hold
/// room) they pair as the board did; the same frames with the right camera's stamps evened out
/// pair all but a few. So the pairs were lost in which left frame waited: the closest to the
/// time the right frame was expected, its newest time plus whole smoothed periods. The USB camera
/// stamps its frames 32, 32 and 36 ms apart (a 4 ms grid, 100 ms each three frames), so that time
/// is 1.3 or 2.7 ms off, twice that two slots ahead, and the left frame within 4 ms was let go.
///
/// Now the frames either side of the expected time wait, as the ring's hold room allows (the
/// left ring here, 4 buffers with 1 kept back, has room for 2): at history 1 the frames pair what
/// they allow within 4 ms, as many as with even stamps; the skew limit that follows the streams
/// (half the left camera's 8.33 ms period and its jitter) pairs nearly every right frame, no
/// farther apart than that half period. History 2 gives its room to two partner frames first and
/// still pairs more than before.
#[test]
fn stereo_replay_of_raze2_afbdf608_traces_pairs_what_the_frames_allow() {
    const MAX_SKEW_NS: u64 = 4_000_000;
    let left_ring = RingShape {
        buffers: 4,
        reserve: 1,
        keep: 2,
    };
    let right_ring = RingShape {
        buffers: 4,
        reserve: 2,
        keep: 2,
    };
    for (run, left_csv, right_csv, board) in RAZE2_AFBDF608 {
        let left = read_trace(&gunzip_str(left_csv), true);
        let right = read_trace(&gunzip_str(right_csv), false);
        let replay_of = |right: &[Arrival], history: u64, max_skew_ns: u64| {
            let mut events = left.clone();
            events.extend(right.iter().copied());
            sort_arrivals(&mut events);
            let span_ns = events.last().expect("frames").arrival_ns - events[0].arrival_ns;
            let replay = stereo_replay(&events, left_ring, right_ring, history, max_skew_ns);
            assert_eq!(replay.rights, 901);
            assert_eq!((replay.left_cuts, replay.right_cuts), (0, 0));
            (replay, replay.pairs as f64 * 1e9 / span_ns as f64)
        };
        // The right camera's stamps, evened out over the same span.
        let mut even = right.clone();
        let (first, last) = (even[0].stamp_ns, even[even.len() - 1].stamp_ns);
        let steps = (even.len() - 1) as u64;
        for (k, frame) in even.iter_mut().enumerate() {
            frame.stamp_ns = first + (last - first) * k as u64 / steps;
        }

        let allowed = pairable(&left, &right, MAX_SKEW_NS) as u64;
        let (h1, h1_per_s) = replay_of(&right, 1, MAX_SKEW_NS);
        let (even_h1, even_per_s) = replay_of(&even, 1, MAX_SKEW_NS);
        let (auto, auto_per_s) = replay_of(&right, 1, 0);
        let (h2, h2_per_s) = replay_of(&right, 2, MAX_SKEW_NS);
        eprintln!(
            "raze2 afbdf608 replay, the board's history {run} run (it paired {board}/s): history \
             1 at 4 ms {} pairs ({h1_per_s:.2}/s) of {allowed} allowed, stamps evened {} \
             ({even_per_s:.2}/s); skew following the streams {} ({auto_per_s:.2}/s, largest \
             skew {} ns); history 2 at 4 ms {} ({h2_per_s:.2}/s)",
            h1.pairs, even_h1.pairs, auto.pairs, auto.skew_max_ns, h2.pairs
        );
        assert!(
            allowed - h1.pairs <= 3,
            "run {run}, history 1: {} pairs of {allowed} allowed",
            h1.pairs
        );
        assert!(
            h1.pairs + 3 >= even_h1.pairs,
            "run {run}: {} pairs, {} with even stamps",
            h1.pairs,
            even_h1.pairs
        );
        assert!(
            auto.pairs >= 895 && auto.skew_max_ns <= 4_170_000,
            "run {run}, skew following the streams: {} pairs, largest skew {} ns",
            auto.pairs,
            auto.skew_max_ns
        );
        assert!(
            h2_per_s > board,
            "run {run}, history 2: {h2_per_s:.2} pairs/s, the board paired {board}/s"
        );
    }
}

/// Proves that a 60 Hz camera source produces strictly <= 60 unique emitted frames/sec with
/// strictly increasing frame IDs/timestamps and zero duplicate emissions even when polled at
/// ~1000 Hz (`wait_ms = 1`, `latest = true`), and never re-emits the previous frame on reconnect.
#[test]
fn sixty_hz_source_polled_at_1000_hz_emits_strictly_increasing_unique_frames_with_zero_duplicates()
{
    use std::sync::atomic::{AtomicBool, Ordering};

    const FRAME_PERIOD: Duration = Duration::from_nanos(16_666_667);
    const TOTAL_FRAMES: u64 = 30; // 0.5 s at 60 Hz

    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("cam60.sock");
    let mut ring = common::TestRing::bind(sock.clone(), common::W0, common::H0, 8);

    let (_set, registry, backends) = load_source_in_set();
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph_json = source_graph_json(&common::source_consts_json(&sock, None, true, 1));
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

    let accept_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ring.accept_pending() {
            assert!(Instant::now() < deadline, "styx.source never connected");
            std::thread::sleep(Duration::from_millis(1));
        }
        ring
    });
    host.step().expect("connect tick");
    let mut ring = accept_thread.join().expect("accepted");

    let done = Arc::new(AtomicBool::new(false));
    let done_pub = Arc::clone(&done);
    let publisher = std::thread::spawn(move || {
        let start = Instant::now();
        for id in 1..=TOTAL_FRAMES {
            let due = start + FRAME_PERIOD * (id as u32);
            if let Some(rem) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(rem);
            }
            let ts = id * 16_666_667 + 1_000_000;
            ring.publish_at(id, ts, (id & 0xFF) as u8, 2000);
        }
        // Keep the ring open briefly after the last frame so the 1000 Hz poller hits empty polls.
        std::thread::sleep(Duration::from_millis(50));
        done_pub.store(true, Ordering::Release);
        ring
    });

    let mut steps = 0_u64;
    let mut emitted: Vec<(u64, u64)> = Vec::new();
    while !done.load(Ordering::Acquire) {
        host.step().expect("step");
        steps += 1;
        if let Some(frame) = try_take_frame(&mut host, "frame") {
            emitted.push((frame.id(), frame.timestamp_ns()));
            drop(frame);
        }
    }
    let mut ring = publisher.join().expect("publisher");

    assert!(
        steps >= TOTAL_FRAMES * 4,
        "expected high-rate polling (~1000 Hz), got only {steps} steps for {TOTAL_FRAMES} frames"
    );
    assert!(
        emitted.len() as u64 <= TOTAL_FRAMES,
        "emitted {} frames for {TOTAL_FRAMES} published at 60 Hz (duplicates!)",
        emitted.len()
    );
    assert!(
        emitted.len() >= (TOTAL_FRAMES / 2) as usize,
        "expected live 60 Hz frames, got only {}",
        emitted.len()
    );
    for pair in emitted.windows(2) {
        assert!(
            pair[1].0 > pair[0].0 && pair[1].1 > pair[0].1,
            "frames must be strictly increasing with zero duplicates: {pair:?}"
        );
    }

    // Reconnect check: rebind the ring with the exact same last-emitted frame sitting in it
    // (`Start::Newest`), and verify `styx.source` suppresses the duplicate and waits for a
    // strictly newer frame.
    let (last_id, last_ts) = *emitted.last().expect("at least one emitted frame");
    ring.rebind_same_path();
    ring.publish_at(last_id, last_ts, 0xEE, 2000);

    let reaccept = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ring.accept_pending() {
            assert!(Instant::now() < deadline, "styx.source never reconnected");
            std::thread::sleep(Duration::from_millis(1));
        }
        ring
    });
    // First step observes Reconfigured and reconnects.
    host.step().expect("reconnect step");
    let mut ring = reaccept.join().expect("reaccepted");

    // Polling while only the already-emitted frame sits in the ring must emit None.
    for _ in 0..5 {
        host.step().expect("dedup poll");
        assert!(
            try_take_frame(&mut host, "frame").is_none(),
            "reconnected source re-emitted duplicate frame ({last_id}, {last_ts})"
        );
    }

    // Publishing a strictly newer frame immediately emits it.
    let next_id = last_id + 1;
    let next_ts = last_ts + 16_666_667;
    ring.publish_at(next_id, next_ts, 0x55, 2000);
    host.step().expect("new frame step");
    let fresh = take_frame(&mut host, "frame");
    assert_eq!((fresh.id(), fresh.timestamp_ns()), (next_id, next_ts));
}

/// Proves that a 60 Hz stereo camera pair polled at ~1000 Hz (`wait_ms = 1`, `latest = true`)
/// emits strictly <= 60 unique pairs/sec with strictly increasing left and right IDs and zero
/// duplicate emissions, including across a reconnect.
#[test]
fn sixty_hz_stereo_source_polled_at_1000_hz_emits_strictly_increasing_unique_pairs_with_zero_duplicates()
 {
    use std::sync::atomic::{AtomicBool, Ordering};

    const FRAME_PERIOD: Duration = Duration::from_nanos(16_666_667);
    const TOTAL_FRAMES: u64 = 30;

    let dir = tempfile::tempdir().expect("tempdir");
    let sock_l = dir.path().join("stereo_l60.sock");
    let sock_r = dir.path().join("stereo_r60.sock");
    let mut ring_l = common::TestRing::bind(sock_l.clone(), common::W0, common::H0, 8);
    let mut ring_r = common::TestRing::bind(sock_r.clone(), common::W0, common::H0, 8);

    let (_set, registry, backends) = load_source_in_set();
    let refs: Vec<&dyn Backend> = backends.iter().map(Arc::as_ref).collect();
    let graph_json = stereo_graph_json(&sock_l, &sock_r, 4_000_000, true, 1, 1);
    let graph = GraphDoc::parse(&graph_json).expect("parse").graph;
    let planned = plan(&graph, &registry, &refs, &Config::default()).expect("plan");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("load");

    let accept_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(Instant::now() < deadline, "stereo_source never connected");
            std::thread::sleep(Duration::from_millis(1));
        }
        (ring_l, ring_r)
    });
    host.step().expect("connect tick");
    let (mut ring_l, mut ring_r) = accept_thread.join().expect("accepted");

    let done = Arc::new(AtomicBool::new(false));
    let done_pub = Arc::clone(&done);
    let publisher = std::thread::spawn(move || {
        let start = Instant::now();
        for id in 1..=TOTAL_FRAMES {
            let due = start + FRAME_PERIOD * (id as u32);
            if let Some(rem) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(rem);
            }
            let ts = id * 16_666_667 + 1_000_000;
            ring_l.publish_at(id, ts, (id & 0xFF) as u8, 2000);
            ring_r.publish_at(id, ts + 200_000, ((id + 1) & 0xFF) as u8, 2000);
        }
        std::thread::sleep(Duration::from_millis(50));
        done_pub.store(true, Ordering::Release);
        (ring_l, ring_r)
    });

    let mut steps = 0_u64;
    let mut emitted: Vec<((u64, u64), (u64, u64))> = Vec::new();
    while !done.load(Ordering::Acquire) {
        host.step().expect("step");
        steps += 1;
        if let (Some(l), Some(r)) = (
            try_take_frame(&mut host, "left"),
            try_take_frame(&mut host, "right"),
        ) {
            emitted.push(((l.id(), l.timestamp_ns()), (r.id(), r.timestamp_ns())));
            drop((l, r));
        }
    }
    let (mut ring_l, mut ring_r) = publisher.join().expect("publisher");

    assert!(
        steps >= TOTAL_FRAMES * 4,
        "expected high-rate polling (~1000 Hz), got only {steps} steps for {TOTAL_FRAMES} pairs"
    );
    assert!(
        emitted.len() as u64 <= TOTAL_FRAMES,
        "emitted {} stereo pairs for {TOTAL_FRAMES} published at 60 Hz (duplicates!)",
        emitted.len()
    );
    assert!(
        emitted.len() >= (TOTAL_FRAMES / 2) as usize,
        "expected live 60 Hz stereo pairs, got only {}",
        emitted.len()
    );
    for pair in emitted.windows(2) {
        assert!(
            pair[1].0.0 > pair[0].0.0 && pair[1].1.0 > pair[0].1.0,
            "stereo pairs must have strictly increasing IDs with zero duplicates: {pair:?}"
        );
    }

    // Reconnect check: rebind both rings with the exact same last-emitted pair present.
    let ((last_l_id, last_l_ts), (last_r_id, last_r_ts)) =
        *emitted.last().expect("at least one emitted pair");
    ring_l.rebind_same_path();
    ring_r.rebind_same_path();
    ring_l.publish_at(last_l_id, last_l_ts, 0xEE, 2000);
    ring_r.publish_at(last_r_id, last_r_ts, 0xDD, 2000);

    let reaccept = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut ok_l, mut ok_r) = (false, false);
        while !(ok_l && ok_r) {
            if !ok_l {
                ok_l = ring_l.accept_pending();
            }
            if !ok_r {
                ok_r = ring_r.accept_pending();
            }
            assert!(Instant::now() < deadline, "stereo_source never reconnected");
            std::thread::sleep(Duration::from_millis(1));
        }
        (ring_l, ring_r)
    });
    host.step().expect("reconnect step");
    let (mut ring_l, mut ring_r) = reaccept.join().expect("reaccepted");

    for _ in 0..5 {
        host.step().expect("dedup poll");
        assert!(
            try_take_frame(&mut host, "left").is_none()
                && try_take_frame(&mut host, "right").is_none(),
            "reconnected stereo_source re-emitted duplicate pair"
        );
    }

    let next_l_id = last_l_id + 1;
    let next_r_id = last_r_id + 1;
    let next_l_ts = last_l_ts + 16_666_667;
    let next_r_ts = last_r_ts + 16_666_667;
    ring_l.publish_at(next_l_id, next_l_ts, 0x44, 2000);
    ring_r.publish_at(next_r_id, next_r_ts, 0x66, 2000);
    host.step().expect("new pair step");
    let fresh_l = take_frame(&mut host, "left");
    let fresh_r = take_frame(&mut host, "right");
    assert_eq!(
        (fresh_l.id(), fresh_l.timestamp_ns()),
        (next_l_id, next_l_ts)
    );
    assert_eq!(
        (fresh_r.id(), fresh_r.timestamp_ns()),
        (next_r_id, next_r_ts)
    );
}
