//! The crate's integration tests, one module per file, built as one test binary (a
//! binary per file links the crate and its dependencies once per file).
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

#![cfg(target_os = "linux")]

mod common;

#[path = "preview.rs"]
mod preview;
#[path = "proof.rs"]
mod proof;
#[cfg(feature = "orion")]
#[path = "orion.rs"]
mod topic;
