//! Styx frames as Daedalus values.
//!
//! With the `daedalus` feature, a frame is the `styx:frame` value of a Daedalus graph. The value is
//! a [`StyxFrame`]: a Styx frame's buffer, held until the graph lets the last value go, and the
//! dma-buf that holds its bytes, which Daedalus moves without reading (the plain `dmabuf` memory
//! location of `daedalus-dmabuf`). Daedalus learns the frame's bytes and their length, never its
//! format: sampling a frame as a texture by format is Styx's own node, not this crate's.
//!
//! - **In process** (`daedalus` feature): a [`StyxFrame`] is made from a
//!   [`FrameLease`](styx_frame::FrameLease) and the pool's [`BufferSize`](styx_frame::BufferSize),
//!   and handed to a graph as a host input. Pulls neither `wgpu` nor the shared-memory ring.
//! - **Out of process** (`ring` feature): `next_value` and `latest_value` take the next frame from
//!   a `styx_socket::Reader` as a `styx:frame` value, so a graph in another process holds the
//!   ring's buffer until the value drops.
//! - **GPU / plugin backends**: `wgpu` adds `with_frames`, `GpuOptions` and `open_error_status`;
//!   `plugin` adds `with_plugin_frames`.
//!
//! Without the feature this crate is empty, and no Daedalus crate is built.

#[cfg(all(feature = "daedalus", target_os = "linux"))]
mod foreign;

#[cfg(all(feature = "daedalus", target_os = "linux"))]
mod value;

#[cfg(all(feature = "ring", target_os = "linux"))]
mod ring;

#[cfg(all(feature = "daedalus", target_os = "linux"))]
mod gpu;

#[cfg(all(feature = "daedalus", target_os = "linux"))]
pub mod fault;

#[cfg(all(feature = "daedalus", target_os = "linux"))]
pub use foreign::{
    FRAME_VERSION, FrameBufferC, FrameEntryC, FrameInterface, FramePlaneC, FrameTable,
    FrameToneInterface, FrameToneTable, MAX_PLANES, MEMORY_DMABUF, MEMORY_GPU, MEMORY_HOST,
    MEMORY_MEMFD, SECOND_FRAME_VERSION, SecondFrameInterface, SecondFrameTable, TONE_FRAME_VERSION,
};
#[cfg(all(feature = "wgpu", target_os = "linux"))]
pub use gpu::{GpuOptions, group_of_node, open_error_status, open_error_status_with};
#[cfg(all(feature = "daedalus", target_os = "linux"))]
pub use gpu::{fault_code_text, fault_status, fault_text};
#[cfg(all(feature = "ring", target_os = "linux"))]
pub use ring::{
    AUTO_SKEW_CAP_NS, AUTO_SKEW_FALLBACK_NS, PairedFeed, PairedStats, STEREO_HISTORY_MAX,
    StereoFailure, StereoFeed, StereoStats, latest_value, next_value,
};
#[cfg(all(feature = "daedalus", target_os = "linux"))]
pub use styx_frame::{FrameProgressRef, ProgressState, ProgressWait};
#[cfg(all(feature = "wgpu", target_os = "linux"))]
pub use value::with_frames;
#[cfg(all(feature = "plugin", target_os = "linux"))]
pub use value::with_plugin_frames;
#[cfg(all(feature = "daedalus", target_os = "linux"))]
pub use value::{FRAME_KEY, StyxFrame, dmabuf_memory};
