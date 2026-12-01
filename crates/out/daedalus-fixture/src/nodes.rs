//! The plugin's nodes, and the one line that ships them.

use daedalus::prelude::*;
use daedalus_registry::NodeRecord;
use styx_daedalus::StyxFrame;

/// Takes a frame and gives it on, as it is.
#[node(id = "styx_fixture.pass", inputs(frame), outputs(frame))]
fn pass(frame: StyxFrame) -> StyxFrame {
    frame
}

/// Where the frame's bytes are in this process, read through its handle: tells the frame's own
/// mapping from a copy.
#[node(id = "styx_fixture.at", inputs(frame), outputs(at))]
fn at(frame: &StyxFrame) -> u64 {
    frame
        .bytes()
        .map_or(0, |bytes| bytes.as_ptr() as usize as u64)
}

/// The descriptor the frame's handle names (`styx:frame` buffer), plus one: 0 for none.
#[node(id = "styx_fixture.fd", inputs(frame), outputs(fd))]
fn fd(frame: &StyxFrame) -> u64 {
    u64::try_from(frame.buffer().fd).map_or(0, |fd| fd + 1)
}

/// The frame's id, read through its handle.
#[node(id = "styx_fixture.id", inputs(frame), outputs(id))]
fn id(frame: &StyxFrame) -> u64 {
    frame.id()
}

/// 1 when this build made the frame (its lease is readable here), 0 when another build did.
#[node(id = "styx_fixture.made_here", inputs(frame), outputs(here))]
fn made_here(frame: &StyxFrame) -> u64 {
    u64::from(frame.lease().is_some())
}

/// Every node of the plugin: what a host that links this crate registers.
pub const NODES: [&NodeRecord; 5] = [&PASS_NODE, &AT_NODE, &FD_NODE, &ID_NODE, &MADE_HERE_NODE];

daedalus_cpu_plugin::export_nodes!("styx-daedalus-fixture", NODES);
