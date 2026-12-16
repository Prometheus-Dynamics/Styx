//! The crate's integration tests, one module per file, built as one test binary (a
//! binary per file links the crate and its dependencies once per file).
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

mod support;

#[path = "channels.rs"]
mod channels;
#[path = "cli.rs"]
mod cli;
#[path = "fuzz.rs"]
mod fuzz;
#[path = "jpeg_folder.rs"]
mod jpeg_folder;
#[path = "mcap_export.rs"]
mod mcap_export;
#[path = "mcap_import.rs"]
mod mcap_import;
#[path = "png_folder.rs"]
mod png_folder;
#[path = "queued.rs"]
mod queued;
#[path = "record_replay.rs"]
mod record_replay;
#[path = "refusals.rs"]
mod refusals;
#[path = "segments.rs"]
mod segments;
#[path = "sync_range.rs"]
mod sync_range;
