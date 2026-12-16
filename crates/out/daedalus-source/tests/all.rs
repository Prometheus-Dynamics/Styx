//! The crate's integration tests, one module per file, built as one test binary.
//! `scripts/test-layout.py` fails the gate when a `tests/*.rs` file is in no binary.

#[cfg(all(feature = "daedalus", target_os = "linux"))]
mod common;

#[path = "plugin.rs"]
mod plugin;

#[path = "idle_camera.rs"]
mod idle_camera;
