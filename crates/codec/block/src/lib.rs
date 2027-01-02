//! Hardware codec blocks for Styx: the HEVC and H.264 bitstreams, and the decode and encode jobs
//! that run on a block.
//!
//! Lemnos owns the block (its `codec.block/1` contract, and the M2M session under the
//! stateless driver); Styx owns the bitstream. So the parser ([`hevc`]) and the controls it
//! builds ([`hevc::controls`]) live here, and the job that carries them is built by [`work`].
//! [`decoder::HevcDecoder`] runs each frame on a [`decoder::Session`], which is where a block
//! is reached, and [`decoder::candidate`] registers it with `styx-codec-api`'s [`Registry`]
//! as a native decoder.
//!
//! - Decoding is stateless HEVC, one IDR slice per frame, Annex B in, NV12 out. Inter slices
//!   are refused: their reference picture sets are not parsed yet.
//! - Recovery, with the backoff of Lemnos's stateless decoder, lives in [`decoder`].
//! - H.264 decodes by slice as well ([`h264`]): its parser, reference tracker and controls are
//!   here, and its controls are Lemnos's V4L2 H.264 structures.
//! - H.264 encodes on a Rockchip rkvenc block ([`rkvenc`]): Styx writes the parameter sets and
//!   sets the slice's syntax values; the block codes the picture. VEPU540 encodings are wired from
//!   Lemnos `b4c78b43` (`vepu541_h264::vepu540`); untested on board (ZERO 3E run owed).
//! - Each job is stamped by its decoder, a whole number of microseconds and unique ([`work::Stamps`]),
//!   and a reference picture is named in the controls by its stamp, never as a slot.
//!
//! No `unsafe` in this crate. The one the kernel's structures need is in `lemnos-linux-sys`,
//! and the byte views of the controls are its safe `as_bytes`.
//!
//! [`Registry`]: styx_codec_api::Registry

pub mod a733_ve;
pub mod av1;
pub mod bitstream;
pub mod decoder;
pub mod encode;
pub mod h264;
pub mod hevc;
pub mod link;
pub mod live;
pub mod mvx;
pub mod rkjpege;
pub mod rkvenc;
pub mod v4l2_jpeg;
pub mod vp9;
pub mod work;

pub use a733_ve::A733VeH264Encoder;
pub use av1::Av1Decoder;
pub use decoder::{HevcDecoder, Session, candidate, descriptor};
pub use encode::{
    CodecBlockInfo, EncoderChoice, HwBlockKind, classify_block, discover_blocks, discover_socket,
    probe_device, select_decoder, select_decoder_for, select_encoder,
};
pub use link::backoff_ns;
pub use live::LiveSession;
pub use mvx::{MvxCodec, MvxEncoderConfig, MvxEncoderRunner};
pub use rkjpege::{RkJpegEncoder, RkJpegFormat, RkJpegParams};
pub use rkvenc::{HwRcConfig, RkvencH264, Vepu540, Vepu580, Vepu580Status};
pub use v4l2_jpeg::V4l2JpegEncoder;
pub use vp9::Vp9Decoder;
