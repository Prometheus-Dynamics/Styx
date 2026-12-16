//! Integration tests for `styx-wire`, linked as one binary.

#[cfg(all(feature = "socket", target_os = "linux"))]
#[path = "socket_bridge.rs"]
mod socket_bridge;
#[path = "wire.rs"]
mod wire;
