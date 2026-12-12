//! The crate's integration tests, one module per file, built as one test binary (a
//! binary per file links the crate and its dependencies once per file).
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

mod support;

#[path = "decode.rs"]
mod decode;
#[path = "ended.rs"]
mod ended;
#[path = "read.rs"]
mod read;
#[path = "readers.rs"]
mod readers;
#[path = "stall.rs"]
mod stall;
#[path = "sync.rs"]
mod sync;
#[path = "trace.rs"]
mod trace;
