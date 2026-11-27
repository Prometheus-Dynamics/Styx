//! Compact wire framing for carrying Styx frames over opaque byte links (such as Orion `Bytes`
//! topics, serial links, or TCP/UDP streams) and reassembling them into ordinary [`styx_frame::FrameLease`]s.
//!
//! - **Sender / MCU side (pure `no_std`, zero allocation):** [`FrameDescriptor`], [`ChunkHeader`],
//!   and [`FrameChunks`] encode a fixed 40-byte little-endian header plus chunk payload directly
//!   into a caller-supplied buffer. Orion never inspects the bytes.
//! - **Receiver / PC side (feature `frame`, `no_std` + `alloc`):** [`FrameReceiver`] accepts
//!   incoming packets, reassembles single-chunk or multi-chunk frames into a pre-allocated
//!   [`styx_frame::FramePool`] with zero steady-state allocations (counting every copy in
//!   [`COPY_WIRE_IN`]), and yields ordinary [`styx_frame::FrameLease`]s.

#![no_std]

#[cfg(feature = "std")]
extern crate std;

mod codec;
#[cfg(feature = "frame")]
mod receiver;
#[cfg(all(feature = "socket", target_os = "linux"))]
mod socket;

pub use codec::{
    ChunkHeader, FrameChunks, FrameDescriptor, HEADER_LEN, MAX_CHUNKS, VERSION, WireError,
};
#[cfg(feature = "frame")]
pub use receiver::{
    COPY_WIRE_IN, FrameReceiver, ReceiveError, ReceiverStats, WireAssembler, copy_counters,
};
#[cfg(all(feature = "socket", target_os = "linux"))]
pub use socket::{BridgeError, SocketBridge};
