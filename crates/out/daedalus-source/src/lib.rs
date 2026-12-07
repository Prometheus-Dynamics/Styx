//! Daedalus `cdylib` plugin for ingesting Styx shared-memory frame sockets into any Daedalus host
//! or stock `daedalusd` with zero pixel copies and zero steady-state heap allocations.
//!
//! When built with `--features daedalus` on Linux, `libstyx_daedalus_source.so` exports three nodes
//! via `daedalus_cpu_plugin::export_nodes!`, which automatically declares `styx:frame` in
//! `PluginDef::foreign_types` so `daedalus_loader::PluginSet` propagates it across all loaded
//! plugins in any load order:
//!
//! - `styx.source`: connects to a Styx camera frame socket (`socket`, plus optional companion
//!   `second_socket` via [`styx_daedalus::PairedFeed`]) and emits [`styx_daedalus::StyxFrame`]
//!   handles carrying `styx:frame` v2, `styx:frame_second` v1 (when paired), `daedalus:dmabuf`,
//!   and `daedalus:bytes`. Reconnects automatically with capped backoff (never gives up) on
//!   startup delay, `StreamEnd::Reconfigured`, or producer restart.
//! - `styx.second`: extracts the paired `isp1` companion [`styx_daedalus::StyxFrame`] from a
//!   paired `styx.source` frame with zero copies.
//! - `styx.stereo_source`: connects to two independent Styx camera frame sockets (`left_socket`,
//!   `right_socket`) via [`styx_daedalus::StereoFeed`] and emits timestamp-aligned `(left, right)`
//!   [`styx_daedalus::StyxFrame`] pairs bounded by `max_skew_ns` with zero extra copies and
//!   `latest` drop-old semantics.
//! - `styx.mjpeg_source`: connects to an HTTP/1.1 MJPEG stream (`multipart/x-mixed-replace`,
//!   single-frame JPEG snapshot, or raw SOI/EOI stream) on a background reader thread, decodes
//!   frames with `zune-jpeg` into pooled [`styx_daedalus::StyxFrame`] (`GREY` or `RG24`) handles
//!   stamped with `CLOCK_MONOTONIC`, and reconnects automatically with capped backoff.
//!
//! Without the `daedalus` feature this crate is empty, and no Daedalus crate is built.

#[cfg(all(feature = "daedalus", target_os = "linux"))]
mod mjpeg;
#[cfg(all(feature = "daedalus", target_os = "linux"))]
mod nodes;

#[cfg(all(feature = "daedalus", target_os = "linux"))]
pub use nodes::{
    MJPEG_SOURCE_NODE, MjpegSourceConfig, MjpegSourceState, NODES, SECOND_NODE, SOURCE_NODE,
    STEREO_SOURCE_NODE, SourceConfig, SourceState, StereoSourceConfig, StereoSourceState,
};
