//! AV1 bitstream parsing, 8-slot DPB tracking, and stateless V4L2 control construction
//! (`V4L2_PIX_FMT_AV1_FRAME` / `AV1F`) for `codec.block/1` decoders such as `rkav1d` and `rkvdec`.
//!
//! No `unsafe` code: control structs carry compile-time layout assertions matching
//! `Lemnos/backends/linux-sys/src/v4l2/av1.rs`, and serialize to little-endian byte arrays.
//!
//! Provenance: written for Styx from the AOM AV1 Bitstream & Decoding Process Specification
//! v1.0.0 (sections 5.3, 5.5, 5.9, 5.11, 7.8, 7.11).

pub mod controls;
pub mod decoder;
pub mod dpb;
pub mod frame;
pub mod obu;
pub mod seq;

#[cfg(test)]
mod tests;

pub use crate::bitstream::{Error, Result};
pub use controls::{
    CID_FILM_GRAIN, CID_FRAME, CID_SEQUENCE, CID_TILE_GROUP_ENTRY, Cdef, FILM_GRAIN_BYTES,
    FRAME_BYTES, FilmGrain, Frame, GlobalMotion, LoopFilter, LoopRestoration, PIX_FMT_AV1_FRAME,
    Quantization, SEQUENCE_BYTES, Segmentation, Sequence, TILE_GROUP_ENTRY_BYTES, TileGroupEntry,
    TileInfo,
};
pub use decoder::{AV01, Av1Decoder, NAME, candidate, descriptor};
pub use dpb::{Dpb, DpbSlot};
pub use frame::{
    FrameHeader, TileGroup, parse_frame_header, parse_tile_group, setup_shear,
};
pub use obu::{
    OBU_FRAME, OBU_FRAME_HEADER, OBU_METADATA, OBU_PADDING, OBU_REDUNDANT_FRAME_HEADER,
    OBU_SEQUENCE_HEADER, OBU_TEMPORAL_DELIMITER, OBU_TILE_GROUP, OBU_TILE_LIST, Obu,
    ObuExtension, ObuIter, read_leb128, split_obus,
};
pub use seq::{SequenceHeader, parse_sequence_header};
