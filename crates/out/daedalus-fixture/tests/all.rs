//! The crate's integration tests, one module per file, built as one test binary.
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

#[cfg(all(feature = "daedalus", target_os = "linux"))]
#[path = "../../daedalus/tests/support/mod.rs"]
mod support;

#[path = "plugin.rs"]
mod plugin;
