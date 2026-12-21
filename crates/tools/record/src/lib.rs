//! Recordings: one format for frames and their metadata, replay of it as a camera, and import of
//! MCAP recordings.
//!
//! - [`Recorder`] writes the `styxrec` format: a checksummed header (the device, the backend, the
//!   format and the frame buffer size), then one record per frame: its identity, timestamp,
//!   format, plane layout and [`styx_controls::FrameMetadata`], checksummed, then the frame's
//!   bytes as the producer wrote them. See [`format`] for the byte layout.
//! - [`QueuedRecorder`] writes the same records behind its caller: a bounded queue in bytes and
//!   a writer thread, so a caller on a camera's thread never waits for the disk. What does not
//!   fit is dropped (frames before samples), counted, and written as a gap record
//!   ([`Item::Gap`] in replay); the writer syncs as it goes ([`SyncMode`]) so the kernel's dirty
//!   pages never pile up into one long flush.
//! - [`Replay`] reads a `styxrec` recording and hands out [`styx_frame::FrameLease`]s from its own
//!   [`styx_frame::FramePool`], with the identities, timestamps, layouts and metadata as recorded.
//!   It has the shape of a camera: a pool, and `next_frame` for the next frame. A frame the consumer has
//!   no buffer for is dropped and counted, as a camera drops.
//! - Data channels ([`Channel`]): streams of timestamped samples recorded beside the frames (an
//!   IMU, a pose, a message), each declared once with its encoding and schema
//!   ([`Recorder::declare`]) and written as a `CLOCK_MONOTONIC` time and opaque bytes
//!   ([`Recorder::sample`]). [`Replay::next_item`] hands frames and samples back in timestamp
//!   order. A producer on `CLOCK_BOOTTIME` converts with [`ClockPair`] /
//!   [`monotonic_from_boottime`].
//! - [`JpegFolder`]: a folder of JPEG images served as an MJPEG camera, each image one `MJPG`
//!   frame, nothing decoded.
//! - [`Segments`] writes a recording across format changes (a camera's run-time mode switch): one
//!   file per stretch of one format, each finished at its last whole frame.
//! - [`import_mcap`] reads an MCAP recording written in the Styx layout (ROS 2 CDR messages) and
//!   writes it as `styxrec`, its other topics as data channels. [`export_mcap`] writes a
//!   `styxrec` recording back out as MCAP (lz4 chunks by default), its data channels as MCAP
//!   channels, for MCAP tools. Styx records `styxrec`.
//!
//! Headers and records are untrusted input. Every length and offset is checked before it is
//! used, each header, frame record, declaration and sample carries a CRC-32, and nothing is allocated from a length
//! until it has been checked against a limit ([`format::MAX_PAYLOAD`], [`format::MAX_HEADER_BYTES`]
//! and friends). Refusals are [`RecordError`]s, never panics.
//!
//! Frame bytes are not checksummed: the CRC covers the record's header (identity, layout and
//! metadata). A recording cut short mid-frame ends at its last whole frame and says so
//! ([`Replay::truncated`]).

#![deny(unsafe_code)]

mod cdr;
mod channel;
pub mod cli;
mod clock;
mod crc;
mod error;
mod folder;
pub mod format;
mod jpeg_folder;
mod mcap_export;
mod mcap_import;
mod mcap_write;
mod parse;
#[cfg(feature = "png")]
mod png_folder;
mod queued;
mod recorder;
mod replay;
mod segments;
#[cfg(target_os = "linux")]
mod sync_range;

pub use channel::{Channel, ChannelId, ChannelSpec, MetaMap, Sample, SourceClock};
pub use clock::{ClockPair, monotonic_from_boottime};
pub use error::RecordError;
pub use format::RecordingHeader;
pub use jpeg_folder::{JPEG_FOLDER_MAX_BYTES, JpegFolder, holds_jpeg, is_jpeg_file, jpeg_size};
pub use mcap_export::{ExportLosses, ExportOptions, ExportStats, export_mcap};
pub use mcap_import::{ImportLosses, ImportStats, ImportedFrame, McapReader, import_mcap};
pub use mcap_write::McapCompression;
#[cfg(feature = "png")]
pub use png_folder::PngFolder;
pub use queued::{FileSink, QueueStats, Queued, QueuedRecorder, Sink, SyncMode, WriteBehind};
pub use recorder::Recorder;
pub use replay::{
    Gap, Item, LOOKAHEAD_FRAMES, LOOKAHEAD_SAMPLE_BYTES, LOOKAHEAD_SAMPLES, REPLAY_BUFFERS, Replay,
};
pub use segments::{SegmentSource, Segments};
