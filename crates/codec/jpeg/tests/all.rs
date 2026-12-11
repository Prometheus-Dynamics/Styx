//! The crate's integration tests, one module per file, built as one test binary (a
//! binary per file links the crate and its dependencies once per file).
//! scripts/test-layout.py fails the gate when a tests/*.rs file is in no binary.

#[path = "colour.rs"]
mod colour;
#[path = "decode.rs"]
mod decode;
#[path = "frames.rs"]
mod frames;
#[path = "policy.rs"]
mod policy;
#[path = "reference_bytes.rs"]
mod reference_bytes;
#[path = "rgb.rs"]
mod rgb;
