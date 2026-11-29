//! The crate's integration tests, one module per file, built as one test binary (a
//! binary per file links the crate and its dependencies once per file).
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

#[path = "fd.rs"]
mod fd;
#[path = "lease.rs"]
mod lease;
#[path = "progress.rs"]
mod progress;
