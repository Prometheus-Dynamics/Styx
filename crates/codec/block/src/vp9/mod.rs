//! VP9 superframe splitting, uncompressed header parsing (VP9 6.2), boolean entropy decoder
//! (9.2), compressed header probability parser (6.3), 8-slot reference pool + 4 persisted frame
//! contexts, and stateless V4L2 control construction (`V4L2_PIX_FMT_VP9_FRAME` / `VP9F`).
//!
//! No `unsafe` code: control structs carry compile-time layout assertions matching
//! `Lemnos/backends/linux-sys/src/v4l2/vp9.rs`, and serialize to little-endian byte arrays.
//!
//! Provenance: written for Styx from the VP9 Bitstream & Decoding Process Specification v0.6
//! (sections 6.2, 6.3, 9.2, Annex B).

pub mod bool_dec;
pub mod compressed_hdr;
pub mod controls;
pub mod decoder;
pub mod default_probs;
pub mod dpb;
pub mod header;

#[cfg(test)]
mod tests;

pub use crate::bitstream::{Error, Result};
pub use bool_dec::BoolDecoder;
pub use compressed_hdr::parse_compressed_header;
pub use controls::{
    CID_COMPRESSED_HDR, CID_FRAME, COMPRESSED_HDR_BYTES, CompressedHdr, FRAME_BYTES, Frame,
    LoopFilter, MvProbs, NUM_FRAME_CTX, PIX_FMT_VP9_FRAME, Quantization, Segmentation,
};
pub use decoder::{NAME, VP90, Vp9Decoder, Vp9DriverProfile, candidate, descriptor};
pub use dpb::{Dpb, RefSlot, default_frame_context};
pub use header::{UncompressedHeader, parse_uncompressed_header, split_superframe};
