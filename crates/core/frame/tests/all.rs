//! The crate's integration tests, one module per file, built as one test binary (a
//! binary per file links the crate and its dependencies once per file).
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

// The erased share exists only where the pool's `Arc` is `alloc`'s (`src/erased.rs`).
#[path = "crop.rs"]
mod crop;
#[cfg(not(styx_portable_atomic))]
#[path = "erased.rs"]
mod erased;
#[path = "fd.rs"]
mod fd;
#[path = "lease.rs"]
mod lease;
#[path = "memory.rs"]
mod memory;
#[path = "progress.rs"]
mod progress;
