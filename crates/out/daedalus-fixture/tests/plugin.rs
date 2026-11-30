//! A Styx frame crosses a loaded plugin's nodes as it is: the plugin (this crate's own library,
//! loaded from its file, with its own copy of `styx-daedalus`) reads the frame through its handle
//! where the host's pool put it, and gives back the same frame, never a copy of its pixels. A
//! handle that is not a `styx:frame` v2 (an older Styx's frame) is refused by the plugin's node in
//! words, as that node's fault, and the host goes on.
#![cfg(all(feature = "daedalus", target_os = "linux"))]

use crate::support;

use std::ffi::c_void;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use daedalus::layers::planner::PlanError;
use daedalus::prelude::*;
use daedalus_abi::{ForeignHandle, ProvideForeign, SharedForeign, foreign_interface};
use daedalus_loader::{Loader, Plugin, PluginBackend};
use styx_daedalus::{StyxFrame, with_plugin_frames};
use styx_frame::{FramePool, copy_counters};

/// The host's bridge feeds `frame`; the plugin's nodes read it, and `styx_fixture.pass` gives it
/// back on `out`.
const GRAPH: &str = r#"{
  "format": "daedalus.graph",
  "schema_version": 1,
  "graph": {
    "nodes": [
      {"id": "host", "kind": "host_bridge",
       "port_types": {"frame": "styx:frame", "out": "styx:frame",
                      "at": "u64", "fd": "u64", "id": "u64", "here": "u64"}},
      {"id": "styx_fixture.pass"},
      {"id": "styx_fixture.at"},
      {"id": "styx_fixture.fd"},
      {"id": "styx_fixture.id"},
      {"id": "styx_fixture.made_here"}
    ],
    "edges": [
      {"from": {"node": 0, "port": "frame"}, "to": {"node": 1, "port": "frame"}},
      {"from": {"node": 0, "port": "frame"}, "to": {"node": 2, "port": "frame"}},
      {"from": {"node": 0, "port": "frame"}, "to": {"node": 3, "port": "frame"}},
      {"from": {"node": 0, "port": "frame"}, "to": {"node": 4, "port": "frame"}},
      {"from": {"node": 0, "port": "frame"}, "to": {"node": 5, "port": "frame"}},
      {"from": {"node": 1, "port": "frame"}, "to": {"node": 0, "port": "out"}},
      {"from": {"node": 2, "port": "at"}, "to": {"node": 0, "port": "at"}},
      {"from": {"node": 3, "port": "fd"}, "to": {"node": 0, "port": "fd"}},
      {"from": {"node": 4, "port": "id"}, "to": {"node": 0, "port": "id"}},
      {"from": {"node": 5, "port": "here"}, "to": {"node": 0, "port": "here"}}
    ]
  }
}"#;

const FRAMES: u64 = 20;

/// The tests count holders and the plugin's generation, so they run one at a time.
static ONE: Mutex<()> = Mutex::new(());

fn one() -> MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// This crate's own library, which cargo builds beside the test, or the one
/// `STYX_DAEDALUS_FIXTURE` names: a fixture built at another Daedalus pin, to check that a plugin
/// built at the pin before a move still loads in a host at the new one.
fn library() -> PathBuf {
    if let Some(path) = std::env::var_os("STYX_DAEDALUS_FIXTURE") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("the test's own path");
    let name = format!(
        "{}styx_daedalus_fixture{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let path = exe.parent().expect("a directory").join(name);
    assert!(path.exists(), "{} was not built", path.display());
    path
}

fn plugin() -> Arc<Plugin> {
    Arc::new(Loader::new().open(library()).expect("the plugin loads"))
}

/// The graph planned with the loaded plugin's nodes, on `backend`.
fn planned(plugin: &Arc<Plugin>, backend: &PluginBackend) -> Result<Planned, PlanError> {
    let mut registry = Registry::new();
    plugin.join(&mut registry).expect("the plugin's nodes join");
    let graph = GraphDoc::parse(GRAPH).expect("the graph parses").graph;
    plan(&graph, &registry, &[backend], &Config::default())
}

fn loaded(plugin: &Arc<Plugin>) -> LoadedHost {
    let backend = with_plugin_frames(PluginBackend::new(Arc::clone(plugin), 0));
    let planned = planned(plugin, &backend).expect("the graph plans");
    LoadedHost::load(planned, LoadOptions::default()).expect("the plan loads")
}

fn copies() -> usize {
    copy_counters().iter().map(|counter| counter.copies()).sum()
}

fn take(host: &mut LoadedHost, port: &str) -> u64 {
    host.host()
        .take_copy::<u64>(port)
        .expect("a take")
        .unwrap_or_else(|| panic!("the plugin answered on `{port}`"))
}

/// `FRAMES` frames of `pool`'s two buffers through the plugin, in a host of its own: each is
/// read where the pool put it, through the descriptor the pool holds, and comes back as the same
/// frame. The graph keeps the latest frame fed until the next replaces it, so a frame's buffer is
/// the pool's again once the host has let go of it and the next frame is fed, and only then.
fn crosses_as_it_is(plugin: &Arc<Plugin>, pool: &FramePool<()>) {
    let mut host = loaded(plugin);
    let copies_before = copies();
    let mut last: Option<usize> = None;
    for id in 0..FRAMES {
        let mut lease = pool.acquire(support::entry(id)).expect("a buffer is free");
        lease.write().unwrap().bytes().fill(id as u8);
        let mapped = lease.memory().cpu_ptr().unwrap().as_ptr() as usize as u64;
        let fd = lease
            .memory()
            .fd()
            .map_or(0, |fd| fd.as_raw_fd() as u64 + 1);
        let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
        let data = frame.handle().data();
        let index = frame.buffer_index().expect("a pool's frame");

        host.host()
            .feed_foreign("frame", frame.into_handle())
            .expect("the frame is fed");
        host.step().expect("a tick");
        if let Some(last) = last {
            assert!(pool.is_free(last), "the frame before went back to the pool");
        }

        assert_eq!(
            take(&mut host, "id"),
            id,
            "the plugin read the frame it was given"
        );
        assert_eq!(
            take(&mut host, "here"),
            0,
            "the plugin is a build apart: it reads the frame through its handle"
        );
        assert_eq!(
            take(&mut host, "at"),
            mapped,
            "the pool's mapping, not a copy"
        );
        assert_eq!(
            take(&mut host, "fd"),
            fd,
            "the pool's own descriptor, not a dup"
        );

        let out = host
            .host()
            .take_value("out")
            .expect("a take")
            .expect("the plugin gave the frame on");
        let handle = out.foreign_handle().expect("a foreign value");
        assert_eq!(handle.data(), data, "the same frame came back");
        let back = StyxFrame::checked(SharedForeign::new(handle.clone())).expect("a frame");
        assert_eq!(
            back.bytes().map(|bytes| bytes.as_ptr() as usize as u64),
            Some(mapped)
        );
        assert!(back.bytes().unwrap().iter().all(|&b| b == id as u8));
        assert!(back.lease().is_some(), "and it is the host's own frame");
        drop(back);
        drop(out);
        assert!(!pool.is_free(index), "the graph keeps the latest frame fed");
        last = Some(index);
    }
    assert_eq!(copies(), copies_before, "no frame bytes were copied");
    drop(host);
    assert!(pool.is_free(0) && pool.is_free(1), "let go with the host");
}

#[test]
fn a_host_frame_crosses_a_loaded_plugins_nodes_as_it_is() {
    let _one = one();
    let plugin = plugin();
    let pool: FramePool<()> = FramePool::host(2, support::SIZE).unwrap();
    crosses_as_it_is(&plugin, &pool);
    if let Some(pool) = support::dma_pool(2) {
        crosses_as_it_is(&plugin, &pool);
    }
}

#[test]
fn a_frame_the_plugin_gave_back_keeps_nothing_of_the_plugin() {
    let _one = one();
    let plugin = plugin();
    let mut host = loaded(&plugin);
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let lease = pool.acquire(support::entry(7)).unwrap();
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    host.host()
        .feed_foreign("frame", frame.into_handle())
        .expect("the frame is fed");
    host.step().expect("a tick");
    let out = host
        .host()
        .take_value("out")
        .expect("a take")
        .expect("the plugin gave the frame on");
    let probe = plugin.generation_probe();
    drop(host);
    drop(plugin);
    assert!(
        probe.upgrade().is_none(),
        "the frame is the host's, so holding it keeps no plugin loaded"
    );
    let back = StyxFrame::checked(SharedForeign::new(
        out.foreign_handle().expect("a foreign value").clone(),
    ))
    .expect("a frame");
    assert_eq!(back.id(), 7, "and it is read with the plugin gone");
    drop(back);
    drop(out);
    assert!(pool.is_free(0));
}

// A frame of an older Styx: the same key at another version.
foreign_interface! {
    pub interface FrameV1("styx:frame", version = 1);
    pub struct FrameV1Table {
        pub nothing: unsafe extern "C" fn(*const c_void),
    }
}

struct Old;

unsafe extern "C" fn nothing(_: *const c_void) {}

static OLD: FrameV1Table = FrameV1Table { nothing };

// SAFETY: `nothing` reads nothing.
unsafe impl ProvideForeign<FrameV1> for Old {
    fn vtable() -> &'static FrameV1Table {
        &OLD
    }
}

#[test]
fn an_older_styxs_frame_is_refused_by_the_plugins_nodes_in_words() {
    let _one = one();
    let plugin = plugin();
    let mut host = loaded(&plugin);
    let old = Arc::new(Old);
    let handle = ForeignHandle::from_arc::<Old, FrameV1>(Arc::clone(&old));
    host.host()
        .feed_foreign("frame", handle)
        .expect("a feed: the port's type is the key, and the version is read at the node");
    let tick = host
        .step()
        .expect("the tick runs: the nodes fault, the host goes on");
    assert_eq!(tick.faults, 4, "each node that reads the frame faults");
    let words = "not a frame: `styx:frame` v1 given for `styx:frame` v2";
    let reasons: Vec<String> = host
        .fault_reports()
        .map(|report| report.reason().to_owned())
        .collect();
    assert_eq!(reasons.len(), 4, "{reasons:?}");
    for reason in &reasons {
        assert!(reason.contains(words), "the fault names both: {reason}");
    }
    for port in ["id", "at", "fd", "here"] {
        assert_eq!(host.host().take_copy::<u64>(port).expect("a take"), None);
    }
    // `styx_fixture.pass` reads nothing: the handle goes through as it is.
    let out = host.host().take_value("out").expect("a take");
    assert!(out.is_some());
    drop(out);
    // And the host still runs frames.
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let frame = StyxFrame::from_lease(pool.acquire(support::entry(3)).unwrap(), pool.buffer_size())
        .unwrap();
    host.host()
        .feed_foreign("frame", frame.into_handle())
        .expect("the frame is fed");
    host.step().expect("a tick");
    assert_eq!(take(&mut host, "id"), 3);
    drop(host);
    assert_eq!(
        Arc::strong_count(&old),
        1,
        "the older frame was let go once"
    );
}

#[test]
fn a_host_that_did_not_list_frames_for_the_plugin_still_passes_them_in_place() {
    // `with_plugin_frames` lists `styx:frame` as foreign for the plugin's backend. Daedalus
    // passes a foreign value in place whether or not its type is listed; the listing is what
    // refuses, at plan time, a plugin built before foreign cells, which could not read one.
    let _one = one();
    let plugin = plugin();
    let backend = PluginBackend::new(Arc::clone(&plugin), 0);
    let planned = planned(&plugin, &backend).expect("the graph plans");
    let mut host = LoadedHost::load(planned, LoadOptions::default()).expect("the plan loads");
    let pool: FramePool<()> = FramePool::host(1, support::SIZE).unwrap();
    let lease = pool.acquire(support::entry(5)).unwrap();
    let mapped = lease.memory().cpu_ptr().unwrap().as_ptr() as usize as u64;
    let frame = StyxFrame::from_lease(lease, pool.buffer_size()).unwrap();
    host.host()
        .feed_foreign("frame", frame.into_handle())
        .expect("the frame is fed");
    host.step().expect("a tick");
    assert_eq!(take(&mut host, "id"), 5);
    assert_eq!(take(&mut host, "at"), mapped, "in place");
}
