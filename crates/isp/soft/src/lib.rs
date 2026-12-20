//! A software ISP: raw Bayer frames from a sensor to RGB24, NV12 / I420 or luma, in pure Rust.
//!
//! # Pipeline
//!
//! Each stage is optional and set by plain data ([`IspParams`], serde-able):
//!
//! 1. **Unpack** CSI-2 packed RAW10 / RAW12, 16-bit little-endian or 8-bit samples
//!    ([`RawPacking`]).
//! 2. **Black level** per CFA cell, **white balance and digital gain** per channel, and **lens
//!    shading** from a coarse gain grid, all folded into one multiply per sample. Samples are
//!    then 12-bit (0..=4095) whatever the input depth.
//! 3. **Demosaic**: bilinear, Malvar-He-Cutler gradient-corrected, or edge-directed
//!    ([`Demosaic`]). With [`Scale::Half`], each 2x2 quad becomes one pixel instead (no
//!    demosaic), the fast path to half size.
//! 4. **Colour correction matrix**.
//! 5. **Tone curve** (gamma, sRGB, or points) to 8 bits through a 4096-entry table (fp16:
//!    48 interpolated segments).
//! 6. **Output stages** (off unless [`IspParams::denoise`] or [`IspParams::sharpen`] are set):
//!    spatial luma denoise, chroma denoise and luma sharpening on the 8-bit picture, in YCbCr
//!    (see [`Denoise`] and [`Sharpen`]). They look at neighbours, so [`SoftIsp::process_window`]
//!    processes the window with a margin and crops it: its pixels are still the frame's.
//! 7. **Output**: RGB24, NV12, I420 (BT.709 limited or BT.601 full range), or luma. Full-size
//!    luma comes straight from the mosaic (`(R + 2G + B) / 4` by a 3x3 binomial filter),
//!    without demosaic or colour correction. With the output stages on, every output is made
//!    from the processed picture instead.
//!
//! **Statistics** for AE / AWB ([`IspStats`]) are gathered in the same pass when
//! [`IspParams::stats`] asks: per-zone R/G/B sums and counts of unclipped quads, per-zone mean
//! luma and a luma histogram.
//!
//! The frame is processed row by row with a ring of a few front-end rows, so the working set
//! stays in L1/L2. [`SoftIsp::with_threads`] processes row bands in parallel on a persistent
//! pool of helper threads.
//!
//! # Arithmetic
//!
//! The per-pixel stages run in one of three arithmetics ([`Arithmetic`]). [`Arithmetic::Auto`]
//! (the default) is the integer arithmetic with the exact tone table, on every host: the same
//! bits on a PC and on a board, and on the GPU ISP (`styx-gpu`). [`Arithmetic::Half`] (fp16,
//! within a code or two of the integer one, a different arithmetic with its own bits) and
//! [`Arithmetic::ApproxTone`] (quadratic tone curve, within one code of the table, excluded from
//! every bit-for-bit claim) are chosen only by name. No CPU feature changes the result.
//!
//! # Frames
//!
//! [`SoftIspStage`] is the frame interface: a raw Bayer `FrameLease` in, a picture `FrameLease`
//! the caller acquired out, and the statistics ([`styx_aaa::Statistics`], the form the controller
//! takes) into a caller's value. The raw input is read where the lease holds it; nothing is
//! copied. [`SoftIspStage::apply`] takes the neutral [`styx_settings::IspSettings`] (mapped by
//! [`params_for`]). Tables and scratch are sized once per geometry, and a warm frame allocates
//! nothing when the caller reuses its statistics (`tests/alloc.rs`).
//!
//! # Kernels
//!
//! Every per-pixel stage is a row kernel in `styx_simd::isp`, following `styx_simd`: a scalar
//! oracle, x86 SSE2/SSSE3/AVX2 leaves chosen at run time, AArch64 NEON leaves, each tested for
//! exact equality with the oracle. The fp16 kernels (`styx_simd::isp::half`) have an exact
//! software fp16 oracle (`styx_simd::isp::f16`).
//!
//!
//! # `no_std`
//!
//! Without the default `std` feature the crate is `no_std` + `alloc`: the kernels and
//! [`SoftIsp`] on the calling thread. `SoftIsp::with_threads` (the helper thread pool) needs
//! `std`; the SIMD leaves are then chosen from the target's compile-time features
//! (docs/portability.md).

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod format;
mod isp;
mod output;
pub mod params;
mod pipeline;
#[cfg(feature = "std")]
mod pool;
mod post;
mod prepare;
mod prepare_half;
pub mod settings;
mod stage;
/// Fixed-point helpers `styx-gpuisp` shares with this crate (its shaders take the same tables).
/// Not a stable API.
#[doc(hidden)]
pub mod shared {
    pub use crate::output::check as check_plane;
    pub use crate::post::{StageTables, stage_tables};
    pub use crate::prepare::{grid_map, grid_map_into, q12, q12_row};
}
mod stats;

/// The row kernels (`styx-simd`'s `isp` module), under their old name.
use styx_simd::isp as simd;

pub use format::{
    BAYER_FOURCCS, CfaPattern, Channel, RawFormat, RawPacking, bayer_fourcc, mono_fourcc,
};
pub use isp::{IspError, SoftIsp, Window, process};
pub use output::{OutputBuffers, Scale};
pub use params::{
    Arithmetic, BlackLevel, ChromaDenoise, ColorMatrix, Demosaic, Denoise, IspParams, LensShading,
    LumaDenoise, Paths, Sharpen, StatsConfig, ToneCurve, WhiteBalance, YuvMatrix,
};
#[cfg(feature = "std")]
pub use pool::{NO_BAND, STALL_AFTER, Stall, StallReport};
pub use settings::{Options, params_for};
pub use stage::{SoftIspStage, StageError};
pub use stats::{IspStats, ZoneStats, histogram_before_gains};
