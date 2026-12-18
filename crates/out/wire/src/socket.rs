//! Linux shared-memory ring bridge: publishes wire frames straight onto a [`styx_socket::Producer`]
//! so any [`styx_socket::Reader`] consumes them as ordinary [`FrameLease`]s with zero steady-state
//! allocations.
//!
//! - [`SocketBridge::push`] reassembles incoming wire packets directly into a buffer acquired from
//!   [`Producer::begin`], then publishes it via [`Producer::publish`] — one counted copy from wire
//!   bytes into the ring's memfd (`COPY_WIRE_IN`), zero extra copies (`styx_frame::COPY_INTO == 0`),
//!   and zero steady-state allocations.
//! - [`SocketBridge::publish_lease`] publishes an already-assembled [`FrameLease`] (for example
//!   from [`crate::FrameReceiver`] after host-side processing) onto a [`Producer`] via
//!   [`FrameLease::copy_into`].

use core::fmt;

use styx_frame::{AcquireError, CopyError, FrameLease};
use styx_socket::{BeginError, Producer, SocketError};

use crate::receiver::{ReceiveError, ReceiverStats, WireAssembler};

/// Errors returned while bridging wire frames onto a [`styx_socket::Producer`].
#[derive(Debug)]
pub enum BridgeError {
    /// Wire packet decoding, validation, or reassembly failed (including pool exhaustion).
    Receive(ReceiveError),
    /// Copying an existing [`FrameLease`] into a producer buffer failed.
    Copy(CopyError),
    /// The socket ring refused to publish the frame.
    Socket(SocketError),
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Receive(err) => write!(f, "{err}"),
            Self::Copy(err) => write!(f, "{err}"),
            Self::Socket(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for BridgeError {}

impl From<ReceiveError> for BridgeError {
    fn from(err: ReceiveError) -> Self {
        Self::Receive(err)
    }
}

impl From<CopyError> for BridgeError {
    fn from(err: CopyError) -> Self {
        Self::Copy(err)
    }
}

impl From<SocketError> for BridgeError {
    fn from(err: SocketError) -> Self {
        Self::Socket(err)
    }
}

/// Bridges opaque wire packets (single-chunk or multi-chunk) directly onto a
/// [`styx_socket::Producer`] shared-memory ring.
pub struct SocketBridge<M = ()> {
    assembler: WireAssembler<M>,
}

impl<M> Default for SocketBridge<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M> fmt::Debug for SocketBridge<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SocketBridge")
            .field("assembler", &self.assembler)
            .finish()
    }
}

impl<M> SocketBridge<M> {
    /// Creates an empty bridge with zero heap allocations.
    pub const fn new() -> Self {
        Self {
            assembler: WireAssembler::new(),
        }
    }

    /// Cumulative reassembly counters.
    pub const fn stats(&self) -> ReceiverStats {
        self.assembler.stats()
    }

    /// Drops any incomplete in-flight frame, immediately returning its buffer to the producer pool.
    pub fn reset(&mut self) {
        self.assembler.reset();
    }

    /// Feeds one wire packet into `producer`'s ring buffers, publishing the frame and reclaiming
    /// unheld buffers as soon as the final chunk arrives.
    ///
    /// Returns `Ok(Some(ring_seq))` when a frame was published onto `producer`, or `Ok(None)` when
    /// waiting for remaining chunks (or ignoring a duplicate/stale chunk).
    pub fn push(
        &mut self,
        producer: &mut Producer<M>,
        packet: &[u8],
        timestamp_ns: u64,
    ) -> Result<Option<u64>, BridgeError> {
        let Some(lease) = self.assembler.push_with(packet, timestamp_ns, |entry| {
            producer.begin(entry).map_err(|err| match err {
                BeginError::NoFreeBuffer => AcquireError::Exhausted,
                BeginError::Frame(acquire) => acquire,
            })
        })?
        else {
            return Ok(None);
        };
        let seq = producer.publish(lease)?;
        producer.reclaim();
        Ok(Some(seq))
    }

    /// Publishes an existing [`FrameLease`] (for example produced by [`crate::FrameReceiver`])
    /// onto `producer` via a counted [`FrameLease::copy_into`] into a ring buffer.
    pub fn publish_lease<N>(
        producer: &mut Producer<M>,
        src: &FrameLease<N>,
    ) -> Result<u64, BridgeError> {
        let mut dst = producer.begin(*src.entry()).map_err(|err| match err {
            BeginError::NoFreeBuffer => ReceiveError::Acquire(AcquireError::Exhausted),
            BeginError::Frame(acquire) => ReceiveError::Acquire(acquire),
        })?;
        src.copy_into(&mut dst)?;
        let seq = producer.publish(dst)?;
        producer.reclaim();
        Ok(seq)
    }
}
