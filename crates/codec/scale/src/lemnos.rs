//! Hardware converters through Lemnos's `image.scaler/1` and `image.convert/1` contracts.
//!
//! A chip with an image scaler or format converter (Rockchip RGA3/RGA2, Allwinner G2D, Kendryte
//! K230 GSDMA) serves a job stream. When multiple blocks advertise `image.scaler/1` or
//! `image.convert/1`, [`rank_device_entry`] prefers `rga3` over `rga2`/`rga` over `k230-gsdma`
//! over generic blocks, falling through if a higher-ranked block does not take the requested
//! format pair.
//!
//! Both [`Lemnos`] (`image.scaler/1`, same-format resize) and [`LemnosConvert`]
//! (`image.convert/1`, same-size format conversion) support zero-copy DMA-BUF stream buffer
//! matching via [`Lemnos::zero_copy_pool`] / [`LemnosConvert::zero_copy_pool`], skipping host
//! staging memcpys when input/output leases come directly from the job stream's DMA-BUFs.

use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::Duration;

use lemnos_contract_image_convert::{
    ConvertJob, ImageConvert, ImageRef as ConvertImageRef, JOB_BYTES as CONVERT_JOB_BYTES,
    MAX_STREAM_NAME as CONVERT_MAX_STREAM_NAME,
};
use lemnos_contract_image_scaler::{
    Filter as ScalerFilter, ImageRef, ImageScaler, JOB_BYTES, MAX_STREAM_NAME, ScaleJob,
};
use lemnos_core::{Encode, Writer};
use lemnos_linux_stream::LinuxStreams;
use styx_codec_api::{Backend, Codec, CodecDescriptor, CodecError, CodecKind, Converter};
use styx_format::{ChromaSubsampling, FourCc, PackedChannelOrder, PlaneGeometry, Storage};
use styx_frame::{BufferMemory, BufferSize, CpuRead, FdMemory, FrameLease, FramePool, MemoryKind};
use styx_lemnos::{Client, DeviceEntry, DeviceHealth, FrameStream};

use crate::layout::{self, Filter};

/// The tag of a device that scales images.
pub const IMAGE_SCALER_TAG: &str = "image.scaler/1";
/// The tag of a device that converts image pixel formats.
pub const IMAGE_CONVERT_TAG: &str = "image.convert/1";

/// The name the hardware scaler converter is registered and reported under.
pub const NAME: &str = "lemnos-image-scaler";
/// The name the hardware format converter is registered and reported under.
pub const CONVERT_NAME: &str = "lemnos-image-convert";

/// The stream buffer the input image is written to.
pub const IN_BUFFER: u32 = 0;
/// The stream buffer the job's output is written to, and its completion is published on.
pub const OUT_BUFFER: u32 = 1;

/// How long a job may take before the converter gives up on its completion.
pub const JOB_TIMEOUT: Duration = Duration::from_secs(2);

/// What a hardware converter has moved, since it was opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Jobs whose completion was copied out (or completed in place via zero-copy DMA-BUF).
    pub jobs: u64,
    /// Bytes written into the input buffer (0 for zero-copy DMA-BUF input jobs).
    pub staged_bytes: u64,
    /// Bytes copied from the completion buffer into the output frame (0 for zero-copy DMA-BUF output jobs).
    pub copied_bytes: u64,
    /// Jobs the job stream refused at the post (its queue was full): nothing was queued,
    /// so the hardware never ran them.
    pub posts_refused: u64,
    /// Jobs whose input DMA-BUF matched a stream buffer and skipped staging memcpy.
    pub zero_copy_in_jobs: u64,
    /// Jobs whose output DMA-BUF matched a stream buffer and skipped completion memcpy.
    pub zero_copy_out_jobs: u64,
}

/// DRM rotation bit matching `Lemnos/drivers/k230-gsdma/src/uapi.rs` (`drm::ROTATE_0`).
pub const DRM_ROTATE_0: u32 = 1 << 0;
/// DRM rotation bit matching `Lemnos/drivers/k230-gsdma/src/uapi.rs` (`drm::ROTATE_90`).
pub const DRM_ROTATE_90: u32 = 1 << 1;
/// DRM rotation bit matching `Lemnos/drivers/k230-gsdma/src/uapi.rs` (`drm::ROTATE_180`).
pub const DRM_ROTATE_180: u32 = 1 << 2;
/// DRM rotation bit matching `Lemnos/drivers/k230-gsdma/src/uapi.rs` (`drm::ROTATE_270`).
pub const DRM_ROTATE_270: u32 = 1 << 3;

/// Clockwise orthogonal rotation passed to [`Lemnos::convert_rotated`].
///
/// The DRM bit mapping matches `Lemnos/drivers/k230-gsdma/src/job.rs` (`drm::ROTATE_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Rotation {
    #[default]
    R0,
    R90,
    R180,
    R270,
}

impl Rotation {
    /// Converts to the corresponding `DRM_MODE_ROTATE_*` bit.
    #[must_use]
    pub const fn drm_bits(self) -> u32 {
        match self {
            Self::R0 => DRM_ROTATE_0,
            Self::R90 => DRM_ROTATE_90,
            Self::R180 => DRM_ROTATE_180,
            Self::R270 => DRM_ROTATE_270,
        }
    }

    /// Parses a `DRM_MODE_ROTATE_*` bitmask (rejects anything other than exactly one turn bit).
    #[must_use]
    pub const fn from_drm(bits: u32) -> Option<Self> {
        match bits {
            DRM_ROTATE_0 => Some(Self::R0),
            DRM_ROTATE_90 => Some(Self::R90),
            DRM_ROTATE_180 => Some(Self::R180),
            DRM_ROTATE_270 => Some(Self::R270),
            _ => None,
        }
    }

    /// Rotation angle in clockwise degrees (`0`, `90`, `180`, or `270`).
    #[must_use]
    pub const fn degrees(self) -> u32 {
        match self {
            Self::R0 => 0,
            Self::R90 => 90,
            Self::R180 => 180,
            Self::R270 => 270,
        }
    }

    /// Returns `true` for quarter turns (`90°` / `270°`), which swap width and height.
    #[must_use]
    pub const fn swaps(self) -> bool {
        matches!(self, Self::R90 | Self::R270)
    }
}

/// Returns `true` when `name` or `driver` identifies a Canaan K230 GSDMA 2D copy/rotate block
/// (no hardware resize capability).
#[must_use]
pub fn is_gsdma_device(name: &str, driver: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let d = driver.to_ascii_lowercase();
    n.contains("k230-gsdma")
        || d.contains("k230-gsdma")
        || n.contains("gsdma")
        || d.contains("gsdma")
}

/// Capability preference rank for an `image.scaler/1` or `image.convert/1` device.
/// Higher values are preferred: `rga3` (30) > `rga` (25) > `rga2` (20) > `k230-gsdma`/`gsdma` (15) > other (10).
#[must_use]
pub fn rank_device_entry(name: &str, driver: &str) -> u32 {
    let n = name.to_ascii_lowercase();
    let d = driver.to_ascii_lowercase();
    if n.contains("rga3") || d.contains("rga3") {
        30
    } else if n.contains("rga2") || d.contains("rga2") {
        20
    } else if n.contains("rga") || d.contains("rga") {
        25
    } else if n.contains("gsdma") || d.contains("gsdma") || n.contains("k230") || d.contains("k230")
    {
        15
    } else {
        10
    }
}

/// Filters out `Degraded` entries and entries missing `tag`, then sorts by [`rank_device_entry`]
/// descending (then device index ascending).
fn rank_and_filter_devices(devices: Vec<DeviceEntry>, tag: &str) -> Vec<DeviceEntry> {
    let mut filtered: Vec<DeviceEntry> = devices
        .into_iter()
        .filter(|d| d.health != DeviceHealth::Degraded && d.tags.iter().any(|t| t == tag))
        .collect();
    filtered.sort_by(|a, b| {
        rank_device_entry(&b.name, &b.driver)
            .cmp(&rank_device_entry(&a.name, &a.driver))
            .then_with(|| a.index.cmp(&b.index))
    });
    filtered
}

/// Lists all healthy (non-degraded) devices advertising `tag`, sorted by [`rank_device_entry`]
/// descending (then index).
fn ranked_devices(client: &Client, tag: &str) -> Result<Vec<DeviceEntry>, CodecError> {
    let devices = client.list().map_err(unavailable)?;
    Ok(rank_and_filter_devices(devices, tag))
}

/// The descriptor of the hardware scaler converter for `code` to `code`.
pub fn descriptor(code: FourCc) -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Converter,
        input: code,
        output: code,
        backend: Backend::Native,
        name: NAME,
    }
}

/// The descriptor of the hardware format converter for `input` to `output`.
pub fn convert_descriptor(input: FourCc, output: FourCc) -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Converter,
        input,
        output,
        backend: Backend::Native,
        name: CONVERT_NAME,
    }
}

/// Shared stream metadata and zero-copy DMA-BUF helpers for Lemnos image job streams.
struct StreamState {
    _client: Client,
    stream: FrameStream,
    device_name: String,
    device_driver: String,
    max_width: usize,
    max_height: usize,
    dma_bufs: bool,
    dma_buf_ids: Vec<Option<(u64, u64)>>,
    buffer_count: u32,
    identity: u64,
    stats: Stats,
}

impl StreamState {
    fn try_open_stream(
        client: &Client,
        entry: &DeviceEntry,
        stream_name: &str,
    ) -> Result<(FrameStream, bool, Vec<Option<(u64, u64)>>, u32), CodecError> {
        let mut stream = client
            .open_stream_writable(entry.index, stream_name, Arc::new(LinuxStreams))
            .map_err(unavailable)?;
        // Two buffers: one for the input image, one for the output. Writing nothing to buffer 1
        // is refused when the stream has no such buffer.
        if stream.write(OUT_BUFFER, 0, &[]).is_err() {
            return Err(CodecError::Unavailable(format!(
                "the job stream of {} has fewer than two buffers",
                entry.name
            )));
        }
        let dma_bufs = stream.buffers_are_dma_bufs();
        let mut buffer_count = 0u32;
        let mut dma_buf_ids = Vec::new();
        while let Some(fd) = stream.buffer_handle(buffer_count) {
            if dma_bufs {
                dma_buf_ids.push(fd_identity(fd));
            }
            buffer_count += 1;
        }
        Ok((stream, dma_bufs, dma_buf_ids, buffer_count))
    }

    fn from_opened(
        client: Client,
        entry: &DeviceEntry,
        max_width: u32,
        max_height: u32,
        opened: (FrameStream, bool, Vec<Option<(u64, u64)>>, u32),
    ) -> Self {
        let (stream, dma_bufs, dma_buf_ids, buffer_count) = opened;
        Self {
            _client: client,
            stream,
            device_name: entry.name.clone(),
            device_driver: entry.driver.clone(),
            max_width: max_width as usize,
            max_height: max_height as usize,
            dma_bufs,
            dma_buf_ids,
            buffer_count,
            identity: 0,
            stats: Stats::default(),
        }
    }

    fn zero_copy_pool<M: Default + Send + Sync>(&self) -> Result<FramePool<M>, CodecError> {
        if self.buffer_count == 0 {
            return Err(CodecError::Unavailable(
                "job stream exposes no buffer handles".to_string(),
            ));
        }
        let mut memories: Vec<Box<dyn BufferMemory>> =
            Vec::with_capacity(self.buffer_count as usize);
        let mut payload = usize::MAX;
        for index in 0..self.buffer_count {
            let fd = self.stream.buffer_handle(index).ok_or_else(|| {
                CodecError::Unavailable(format!("missing handle for stream buffer {index}"))
            })?;
            let dup = fd
                .as_fd()
                .try_clone_to_owned()
                .map_err(|e| failed("dup job stream buffer", e))?;
            let len = std::fs::File::from(
                dup.as_fd()
                    .try_clone_to_owned()
                    .map_err(|e| failed("dup job stream buffer", e))?,
            )
            .metadata()
            .map_err(|e| failed("stat job stream buffer", e))?
            .len() as usize;
            payload = payload.min(len);
            let mem = if self.dma_bufs {
                FdMemory::dmabuf(dup, len, true)
            } else {
                FdMemory::memfd(dup, len, true)
            }
            .map_err(|e| failed("map job stream buffer", e))?;
            memories.push(Box::new(mem) as Box<dyn BufferMemory>);
        }
        FramePool::new(BufferSize::new(payload, 0), memories)
            .map_err(|e| CodecError::Failed(format!("job stream zero-copy pool: {e:?}")))
    }

    fn match_stream_buffer<M>(
        &self,
        lease: &FrameLease<M>,
        expected: &[PlaneGeometry],
    ) -> Option<u32> {
        if !self.dma_bufs || lease.memory_kind() != MemoryKind::Dmabuf {
            return None;
        }
        let memory = lease.memory();
        if memory.fd_offset() != 0 {
            return None;
        }
        let layouts = lease.layouts();
        if layouts.len() != expected.len() {
            return None;
        }
        let mut offset = 0usize;
        for (layout, g) in layouts.iter().zip(expected) {
            let plane_bytes = g.row_bytes * g.rows;
            if layout.offset != offset || layout.stride != g.row_bytes || layout.len < plane_bytes {
                return None;
            }
            offset += plane_bytes;
        }
        let id = fd_identity(memory.fd()?)?;
        self.dma_buf_ids
            .iter()
            .position(|entry| *entry == Some(id))
            .map(|idx| idx as u32)
    }

    fn pick_staging_buffer(&self, avoid: Option<u32>, preferred: u32) -> u32 {
        if avoid != Some(preferred) {
            return preferred;
        }
        let max = self.buffer_count.max(2);
        (0..max)
            .find(|&b| avoid != Some(b))
            .unwrap_or(preferred)
    }

    fn stage_input<M>(
        &mut self,
        input: &FrameLease<M>,
        in_planes: &[PlaneGeometry],
        in_buf: u32,
        zc_in: bool,
    ) -> Result<u64, CodecError> {
        if zc_in {
            return Ok(0);
        }
        let read = input
            .read()
            .ok_or_else(|| CodecError::Failed("the input frame is not readable".to_string()))?;
        let mut offset = 0usize;
        for (index, g) in in_planes.iter().enumerate() {
            let p = plane_of(&read, index)?;
            let plane_bytes = g.row_bytes * g.rows;
            if p.stride == g.row_bytes {
                let slice = p.data.get(..plane_bytes).ok_or_else(|| {
                    CodecError::Rejected(format!("input plane {index} is too small"))
                })?;
                self.stream.write(in_buf, offset, slice).map_err(|e| {
                    CodecError::Rejected(format!(
                        "the input image does not fit a stream buffer: {e}"
                    ))
                })?;
            } else {
                for r in 0..g.rows {
                    let row = p.row_bytes(r, g.row_bytes).ok_or_else(|| {
                        CodecError::Rejected(format!("input plane {index} is too small"))
                    })?;
                    self.stream
                        .write(in_buf, offset + r * g.row_bytes, row)
                        .map_err(|e| {
                            CodecError::Rejected(format!(
                                "the input image does not fit a stream buffer: {e}"
                            ))
                        })?;
                }
            }
            offset += plane_bytes;
        }
        Ok(offset as u64)
    }

    fn run_and_finish<M>(
        &mut self,
        identity: u64,
        encoded_job: &[u8],
        output: &mut FrameLease<M>,
        out_planes: &[PlaneGeometry],
        out_len: usize,
        staged: u64,
        zc_in: bool,
        zc_out: bool,
        label: &str,
    ) -> Result<(), CodecError> {
        if !self
            .stream
            .post_job(encoded_job)
            .map_err(|e| failed("post job", e))?
        {
            self.stats.posts_refused += 1;
            return Err(CodecError::Failed(format!(
                "the {label}'s job queue is full"
            )));
        }
        loop {
            let Some(frame) = self
                .stream
                .next_frame(JOB_TIMEOUT)
                .map_err(|e| failed("completion", e))?
            else {
                return Err(CodecError::Failed(format!(
                    "no completion within {} s",
                    JOB_TIMEOUT.as_secs()
                )));
            };
            if frame.identity() != identity {
                self.stream
                    .release(frame)
                    .map_err(|e| failed("release", e))?;
                continue;
            }
            if frame.is_empty() {
                self.stream
                    .release(frame)
                    .map_err(|e| failed("release", e))?;
                return Err(CodecError::Failed(format!("the {label} failed the job")));
            }
            if frame.len() != out_len {
                let got = frame.len();
                self.stream
                    .release(frame)
                    .map_err(|e| failed("release", e))?;
                return Err(CodecError::Failed(format!(
                    "completion of {got} bytes, expected {out_len}"
                )));
            }
            let copied = if zc_out {
                0u64
            } else {
                let bytes = self.stream.bytes(&frame);
                let mut out = output.write().ok_or_else(|| {
                    CodecError::Failed("the output frame is not writable".to_string())
                })?;
                let mut at = 0usize;
                for (index, g) in out_planes.iter().enumerate() {
                    let mut plane = out.plane(index).ok_or_else(|| {
                        CodecError::Rejected(format!("the output has no plane {index}"))
                    })?;
                    let plane_bytes = g.row_bytes * g.rows;
                    if plane.stride == g.row_bytes {
                        let dst = plane.data.get_mut(..plane_bytes).ok_or_else(|| {
                            CodecError::Rejected(format!("output plane {index} is too small"))
                        })?;
                        dst.copy_from_slice(&bytes[at..][..plane_bytes]);
                    } else {
                        for r in 0..g.rows {
                            let dst_row = plane.row_bytes_mut(r, g.row_bytes).ok_or_else(|| {
                                CodecError::Rejected(format!("output plane {index} is too small"))
                            })?;
                            dst_row.copy_from_slice(&bytes[at + r * g.row_bytes..][..g.row_bytes]);
                        }
                    }
                    at += plane_bytes;
                }
                out_len as u64
            };
            self.stream
                .release(frame)
                .map_err(|e| failed("release", e))?;
            self.stats.jobs += 1;
            self.stats.staged_bytes += staged;
            self.stats.copied_bytes += copied;
            if zc_in {
                self.stats.zero_copy_in_jobs += 1;
            }
            if zc_out {
                self.stats.zero_copy_out_jobs += 1;
            }
            return Ok(());
        }
    }
}

/// A converter on the image scaler (`image.scaler/1`) of a Lemnos service, for one format.
pub struct Lemnos {
    descriptor: CodecDescriptor,
    state: StreamState,
}

impl Lemnos {
    /// Connects to the Lemnos service at `socket` as `client_name`, ranks all devices providing
    /// `image.scaler/1` (`rga3` > `rga2`/`rga` > `k230-gsdma` > other), and opens the highest-ranked
    /// scaler that takes `code`.
    pub fn open(
        socket: impl AsRef<FsPath>,
        client_name: &str,
        code: FourCc,
    ) -> Result<Self, CodecError> {
        Self::open_for_sizes(socket, client_name, code, None, None)
    }

    /// As [`Self::open`], additionally skipping `k230-gsdma` / `gsdma` devices when
    /// `src_size != dst_size` (defense in depth alongside Lemnos driver checks: GSDMA has no
    /// hardware resize engine).
    pub fn open_for_sizes(
        socket: impl AsRef<FsPath>,
        client_name: &str,
        code: FourCc,
        src_size: Option<(u32, u32)>,
        dst_size: Option<(u32, u32)>,
    ) -> Result<Self, CodecError> {
        let is_resize = match (src_size, dst_size) {
            (Some(s), Some(d)) => s != d,
            _ => false,
        };
        Self::open_inner(socket, client_name, code, is_resize)
    }

    /// Opens a scaler device for an explicit orthogonal [`Rotation`] (allowing `k230-gsdma` for
    /// 1:1 copy or 90°/180°/270° turns where quarter turns swap width and height).
    pub fn open_for_rotation(
        socket: impl AsRef<FsPath>,
        client_name: &str,
        code: FourCc,
        _rotation: Rotation,
    ) -> Result<Self, CodecError> {
        Self::open_inner(socket, client_name, code, false)
    }

    fn open_inner(
        socket: impl AsRef<FsPath>,
        client_name: &str,
        code: FourCc,
        is_resize: bool,
    ) -> Result<Self, CodecError> {
        let client = styx_lemnos::connect(socket, client_name).map_err(unavailable)?;
        let entries = ranked_devices(&client, IMAGE_SCALER_TAG)?;
        if entries.is_empty() {
            return Err(CodecError::Unavailable(format!(
                "no device provides {IMAGE_SCALER_TAG}"
            )));
        }
        let want = code.to_u32();
        let mut last_err = None;
        for entry in entries {
            if is_resize && is_gsdma_device(&entry.name, &entry.driver) {
                last_err = Some(CodecError::Unavailable(format!(
                    "{} ({}) has no hardware resize capability",
                    entry.name, entry.driver
                )));
                continue;
            }
            let mut scaler = match client.open::<dyn ImageScaler>(&entry.name) {
                Ok(s) => s,
                Err(e) => {
                    last_err = Some(unavailable(e));
                    continue;
                }
            };
            let info = match ImageScaler::info(&mut scaler) {
                Ok(i) => i,
                Err(e) => {
                    last_err = Some(status(e));
                    continue;
                }
            };
            let count = match ImageScaler::format_count(&mut scaler) {
                Ok(c) => c,
                Err(e) => {
                    last_err = Some(status(e));
                    continue;
                }
            };
            let mut takes = false;
            let mut probe_err = None;
            for index in 0..count {
                match ImageScaler::format(&mut scaler, index) {
                    Ok(fmt) => {
                        if fmt == want {
                            takes = true;
                            break;
                        }
                    }
                    Err(e) => {
                        probe_err = Some(status(e));
                        break;
                    }
                }
            }
            if let Some(err) = probe_err {
                last_err = Some(err);
                continue;
            }
            if !takes {
                last_err = Some(CodecError::Unavailable(format!(
                    "{} does not take {code}",
                    entry.name
                )));
                continue;
            }
            let mut name = [0u8; MAX_STREAM_NAME];
            let len = match ImageScaler::job_stream(&mut scaler, &mut name) {
                Ok(l) => l,
                Err(e) => {
                    last_err = Some(status(e));
                    continue;
                }
            };
            let stream_name = match std::str::from_utf8(&name[..len]) {
                Ok(s) => s.to_owned(),
                Err(_) => {
                    last_err = Some(CodecError::Unavailable(
                        "the job stream name is not UTF-8".to_string(),
                    ));
                    continue;
                }
            };
            drop(scaler);
            match StreamState::try_open_stream(&client, &entry, &stream_name) {
                Ok(opened) => {
                    return Ok(Self {
                        descriptor: descriptor(code),
                        state: StreamState::from_opened(
                            client,
                            &entry,
                            info.max_width,
                            info.max_height,
                            opened,
                        ),
                    });
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            CodecError::Unavailable(format!("no device provides {IMAGE_SCALER_TAG} for {code}"))
        }))
    }

    /// Name of the selected Lemnos scaler device (e.g. `rga3`, `rga2`, `scaler0`).
    pub fn device_name(&self) -> &str {
        &self.state.device_name
    }

    /// Driver name of the selected Lemnos scaler device.
    pub fn device_driver(&self) -> &str {
        &self.state.device_driver
    }

    /// Whether the scaler job stream's buffers are DMA-BUFs (enabling zero-copy fd matching).
    pub fn buffers_are_dma_bufs(&self) -> bool {
        self.state.dma_bufs
    }

    /// Number of buffers exposed by the scaler's job stream.
    pub fn buffer_count(&self) -> u32 {
        self.state.buffer_count
    }

    /// Bytes in each buffer exposed by the scaler's job stream.
    pub fn buffer_len(&self) -> usize {
        self.state.stream.buffer_len()
    }

    /// Borrowed handle (DMA-BUF or memfd) of stream buffer `buffer`, when present.
    pub fn buffer_handle(&self, buffer: u32) -> Option<BorrowedFd<'_>> {
        self.state.stream.buffer_handle(buffer)
    }

    /// Builds a writable [`FramePool`] directly over this scaler's job stream buffers so callers
    /// can pass DMA-BUF leases straight to [`Converter::convert`] with zero copies.
    pub fn zero_copy_pool<M: Default + Send + Sync>(&self) -> Result<FramePool<M>, CodecError> {
        self.state.zero_copy_pool()
    }

    /// Completions this converter's reader was too late for (`FrameStream::skipped`).
    pub fn skipped(&self) -> u64 {
        self.state.stream.skipped()
    }

    /// What the converter has moved so far.
    pub fn stats(&self) -> Stats {
        self.state.stats
    }

    /// Submits an orthogonal rotation job (`0°`/`90°`/`180°`/`270°`) using the exact
    /// [`Rotation`] angle (mapped to `drm::ROTATE_*`).
    ///
    /// `R0` delegates to [`Converter::convert`] (1:1 copy). Non-zero turns validate the expected
    /// destination dimensions and are rejected explicitly until the pinned
    /// `lemnos-contract-image-scaler::ScaleJob` wire format carries a per-job rotation field,
    /// ensuring hardware never silently executes a 0° copy instead of a quarter/half turn.
    pub fn convert_rotated<M>(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
        rotation: Rotation,
    ) -> Result<(), CodecError> {
        if rotation == Rotation::R0 {
            return Converter::convert(self, input, output);
        }
        let code = self.descriptor.input;
        let (src, dst) = (input.format(), output.format());
        if src.code != code || dst.code != code {
            return Err(CodecError::Rejected(format!(
                "this converter takes {code} to {code}, got {} to {}",
                src.code, dst.code
            )));
        }
        let (sw, sh) = (
            src.resolution.width.get(),
            src.resolution.height.get(),
        );
        let (dw, dh) = (
            dst.resolution.width.get(),
            dst.resolution.height.get(),
        );
        let expected = if rotation.swaps() { (sh, sw) } else { (sw, sh) };
        if (dw, dh) != expected {
            return Err(CodecError::Rejected(format!(
                "rotate {}° expects {sw}x{sh} -> {}x{}, got {dw}x{dh}",
                rotation.degrees(),
                expected.0,
                expected.1
            )));
        }
        Err(CodecError::Rejected(format!(
            "image.scaler/1 ScaleJob wire contract does not yet carry per-job rotation {}° (drm::ROTATE={:#x}); refusing to submit a 0° copy",
            rotation.degrees(),
            rotation.drm_bits()
        )))
    }
}

impl std::fmt::Debug for Lemnos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lemnos")
            .field("descriptor", &self.descriptor)
            .field("device", &self.state.device_name)
            .field("driver", &self.state.device_driver)
            .field("max", &(self.state.max_width, self.state.max_height))
            .field("stats", &self.state.stats)
            .finish_non_exhaustive()
    }
}

impl<M> Codec<M> for Lemnos {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Converter<M> for Lemnos {
    fn convert(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let code = self.descriptor.input;
        let (src, dst) = (input.format(), output.format());
        if src.code != code || dst.code != code {
            return Err(CodecError::Rejected(format!(
                "this converter takes {code} to {code}, got {} to {}",
                src.code, dst.code
            )));
        }
        let (sw, sh) = (
            src.resolution.width.get() as usize,
            src.resolution.height.get() as usize,
        );
        let (dw, dh) = (
            dst.resolution.width.get() as usize,
            dst.resolution.height.get() as usize,
        );
        if (sw != dw || sh != dh)
            && is_gsdma_device(&self.state.device_name, &self.state.device_driver)
        {
            return Err(CodecError::Rejected(format!(
                "{} does not support resizing ({sw}x{sh} -> {dw}x{dh})",
                self.state.device_name
            )));
        }
        if !fits_format(code, sw, sh) || !fits_format(code, dw, dh) {
            return Err(CodecError::Rejected(format!(
                "{sw}x{sh} to {dw}x{dh}: sides do not suit {code}"
            )));
        }
        if sw.max(dw) > self.state.max_width || sh.max(dh) > self.state.max_height {
            return Err(CodecError::Rejected(format!(
                "{sw}x{sh} to {dw}x{dh} is past the scaler's {}x{}",
                self.state.max_width, self.state.max_height
            )));
        }
        let in_planes = geometry(code, sw, sh)?;
        let out_planes = geometry(code, dw, dh)?;
        let in_stride = in_planes[0].row_bytes;
        let out_stride = out_planes[0].row_bytes;
        let out_len = packed_len(&out_planes);
        let filter = match layout::filter_for(sw, sh, dw, dh) {
            Filter::Area => ScalerFilter::Area,
            Filter::Bilinear => ScalerFilter::Bilinear,
        };

        let zc_in = self.state.match_stream_buffer(input, &in_planes);
        let zc_out = self
            .state
            .match_stream_buffer(output, &out_planes)
            .filter(|&b| Some(b) != zc_in);
        let in_buf = zc_in.unwrap_or_else(|| self.state.pick_staging_buffer(zc_out, IN_BUFFER));
        let out_buf =
            zc_out.unwrap_or_else(|| self.state.pick_staging_buffer(Some(in_buf), OUT_BUFFER));
        let staged = self
            .state
            .stage_input(input, &in_planes, in_buf, zc_in.is_some())?;

        self.state.identity = self.state.identity.wrapping_add(1).max(1);
        let identity = self.state.identity;
        let job = ScaleJob {
            identity,
            input: image(in_buf, sw, sh, code, in_stride),
            output: image(out_buf, dw, dh, code, out_stride),
            filter,
        };
        let mut encoded = [0u8; JOB_BYTES];
        let mut writer = Writer::new(&mut encoded);
        job.encode(&mut writer).map_err(status)?;
        let used = writer.len();
        self.state.run_and_finish(
            identity,
            &encoded[..used],
            output,
            &out_planes,
            out_len,
            staged,
            zc_in.is_some(),
            zc_out.is_some(),
            "scaler",
        )
    }
}

/// A hardware format converter on Lemnos's `image.convert/1` contract (Rockchip RGA2/RGA3,
/// Kendryte K230 GSDMA), supporting zero-copy DMA-BUF input/output buffer matching.
pub struct LemnosConvert {
    descriptor: CodecDescriptor,
    state: StreamState,
}

impl LemnosConvert {
    /// Connects to the Lemnos service at `socket` as `client_name`, ranks all devices providing
    /// `image.convert/1` (`rga3` > `rga2`/`rga` > `k230-gsdma` > other), and opens the
    /// highest-ranked converter supporting `input` -> `output`.
    pub fn open(
        socket: impl AsRef<FsPath>,
        client_name: &str,
        input: FourCc,
        output: FourCc,
    ) -> Result<Self, CodecError> {
        let client = styx_lemnos::connect(socket, client_name).map_err(unavailable)?;
        let entries = ranked_devices(&client, IMAGE_CONVERT_TAG)?;
        if entries.is_empty() {
            return Err(CodecError::Unavailable(format!(
                "no device provides {IMAGE_CONVERT_TAG}"
            )));
        }
        let want_in = input.to_u32();
        let want_out = output.to_u32();
        let mut last_err = None;
        for entry in entries {
            let mut conv = match client.open::<dyn ImageConvert>(&entry.name) {
                Ok(c) => c,
                Err(e) => {
                    last_err = Some(unavailable(e));
                    continue;
                }
            };
            let info = match ImageConvert::info(&mut conv) {
                Ok(i) => i,
                Err(e) => {
                    last_err = Some(convert_status(e));
                    continue;
                }
            };
            let count = match ImageConvert::conversion_count(&mut conv) {
                Ok(c) => c,
                Err(e) => {
                    last_err = Some(convert_status(e));
                    continue;
                }
            };
            let mut takes = false;
            let mut probe_err = None;
            for index in 0..count {
                match ImageConvert::conversion(&mut conv, index) {
                    Ok(pair) => {
                        if pair.from == want_in && pair.to == want_out {
                            takes = true;
                            break;
                        }
                    }
                    Err(e) => {
                        probe_err = Some(convert_status(e));
                        break;
                    }
                }
            }
            if let Some(err) = probe_err {
                last_err = Some(err);
                continue;
            }
            if !takes {
                last_err = Some(CodecError::Unavailable(format!(
                    "{} does not convert {input} to {output}",
                    entry.name
                )));
                continue;
            }
            let mut name = [0u8; CONVERT_MAX_STREAM_NAME];
            let len = match ImageConvert::job_stream(&mut conv, &mut name) {
                Ok(l) => l,
                Err(e) => {
                    last_err = Some(convert_status(e));
                    continue;
                }
            };
            let stream_name = match std::str::from_utf8(&name[..len]) {
                Ok(s) => s.to_owned(),
                Err(_) => {
                    last_err = Some(CodecError::Unavailable(
                        "the job stream name is not UTF-8".to_string(),
                    ));
                    continue;
                }
            };
            drop(conv);
            match StreamState::try_open_stream(&client, &entry, &stream_name) {
                Ok(opened) => {
                    return Ok(Self {
                        descriptor: convert_descriptor(input, output),
                        state: StreamState::from_opened(
                            client,
                            &entry,
                            info.max_width,
                            info.max_height,
                            opened,
                        ),
                    });
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            CodecError::Unavailable(format!(
                "no device provides {IMAGE_CONVERT_TAG} for {input}->{output}"
            ))
        }))
    }

    /// Name of the selected Lemnos converter device (e.g. `rga3`, `rga2`, `k230-gsdma`).
    pub fn device_name(&self) -> &str {
        &self.state.device_name
    }

    /// Driver name of the selected Lemnos converter device.
    pub fn device_driver(&self) -> &str {
        &self.state.device_driver
    }

    /// Whether the converter job stream's buffers are DMA-BUFs (enabling zero-copy fd matching).
    pub fn buffers_are_dma_bufs(&self) -> bool {
        self.state.dma_bufs
    }

    /// Number of buffers exposed by the converter's job stream.
    pub fn buffer_count(&self) -> u32 {
        self.state.buffer_count
    }

    /// Bytes in each buffer exposed by the converter's job stream.
    pub fn buffer_len(&self) -> usize {
        self.state.stream.buffer_len()
    }

    /// Borrowed handle (DMA-BUF or memfd) of stream buffer `buffer`, when present.
    pub fn buffer_handle(&self, buffer: u32) -> Option<BorrowedFd<'_>> {
        self.state.stream.buffer_handle(buffer)
    }

    /// Builds a writable [`FramePool`] directly over this converter's job stream buffers for
    /// zero-copy DMA-BUF conversion.
    pub fn zero_copy_pool<M: Default + Send + Sync>(&self) -> Result<FramePool<M>, CodecError> {
        self.state.zero_copy_pool()
    }

    /// Completions this converter's reader was too late for (`FrameStream::skipped`).
    pub fn skipped(&self) -> u64 {
        self.state.stream.skipped()
    }

    /// What the converter has moved so far.
    pub fn stats(&self) -> Stats {
        self.state.stats
    }
}

impl std::fmt::Debug for LemnosConvert {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LemnosConvert")
            .field("descriptor", &self.descriptor)
            .field("device", &self.state.device_name)
            .field("driver", &self.state.device_driver)
            .field("max", &(self.state.max_width, self.state.max_height))
            .field("stats", &self.state.stats)
            .finish_non_exhaustive()
    }
}

impl<M> Codec<M> for LemnosConvert {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Converter<M> for LemnosConvert {
    fn convert(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let (want_in, want_out) = (self.descriptor.input, self.descriptor.output);
        let (src, dst) = (input.format(), output.format());
        if src.code != want_in || dst.code != want_out {
            return Err(CodecError::Rejected(format!(
                "this converter takes {want_in} to {want_out}, got {} to {}",
                src.code, dst.code
            )));
        }
        let (sw, sh) = (
            src.resolution.width.get() as usize,
            src.resolution.height.get() as usize,
        );
        let (dw, dh) = (
            dst.resolution.width.get() as usize,
            dst.resolution.height.get() as usize,
        );
        if sw != dw || sh != dh {
            return Err(CodecError::Rejected(format!(
                "image.convert/1 requires identical dimensions, got {sw}x{sh} -> {dw}x{dh}"
            )));
        }
        if !fits_format(want_in, sw, sh) || !fits_format(want_out, dw, dh) {
            return Err(CodecError::Rejected(format!(
                "{sw}x{sh}: sides do not suit {want_in}->{want_out}"
            )));
        }
        if sw > self.state.max_width || sh > self.state.max_height {
            return Err(CodecError::Rejected(format!(
                "{sw}x{sh} is past the converter's {}x{}",
                self.state.max_width, self.state.max_height
            )));
        }
        let in_planes = geometry(want_in, sw, sh)?;
        let out_planes = geometry(want_out, dw, dh)?;
        let in_stride = in_planes[0].row_bytes;
        let out_stride = out_planes[0].row_bytes;
        let out_len = packed_len(&out_planes);

        // `image.convert/1` mandates distinct input and output buffers.
        let zc_in = self.state.match_stream_buffer(input, &in_planes);
        let zc_out = self
            .state
            .match_stream_buffer(output, &out_planes)
            .filter(|&b| Some(b) != zc_in);
        let in_buf = zc_in.unwrap_or_else(|| self.state.pick_staging_buffer(zc_out, IN_BUFFER));
        let out_buf =
            zc_out.unwrap_or_else(|| self.state.pick_staging_buffer(Some(in_buf), OUT_BUFFER));
        let staged = self
            .state
            .stage_input(input, &in_planes, in_buf, zc_in.is_some())?;

        self.state.identity = self.state.identity.wrapping_add(1).max(1);
        let identity = self.state.identity;
        let job = ConvertJob {
            identity,
            input: ConvertImageRef {
                buffer: in_buf,
                width: sw as u32,
                height: sh as u32,
                fourcc: want_in.to_u32(),
                stride: in_stride as u32,
            },
            output: ConvertImageRef {
                buffer: out_buf,
                width: dw as u32,
                height: dh as u32,
                fourcc: want_out.to_u32(),
                stride: out_stride as u32,
            },
        };
        let mut encoded = [0u8; CONVERT_JOB_BYTES];
        let mut writer = Writer::new(&mut encoded);
        job.encode(&mut writer).map_err(convert_status)?;
        let used = writer.len();
        self.state.run_and_finish(
            identity,
            &encoded[..used],
            output,
            &out_planes,
            out_len,
            staged,
            zc_in.is_some(),
            zc_out.is_some(),
            "converter",
        )
    }
}

fn fd_identity(fd: BorrowedFd<'_>) -> Option<(u64, u64)> {
    let dup = fd.try_clone_to_owned().ok()?;
    let meta = std::fs::File::from(dup).metadata().ok()?;
    Some((meta.dev(), meta.ino()))
}

fn unavailable(error: impl std::fmt::Display) -> CodecError {
    CodecError::Unavailable(error.to_string())
}

fn status(error: impl std::fmt::Debug) -> CodecError {
    CodecError::Failed(format!("image.scaler call: {error:?}"))
}

fn convert_status(error: impl std::fmt::Debug) -> CodecError {
    CodecError::Failed(format!("image.convert call: {error:?}"))
}

fn failed(context: &str, error: impl std::fmt::Display) -> CodecError {
    CodecError::Failed(format!("{context}: {error}"))
}

fn image(buffer: u32, width: usize, height: usize, code: FourCc, stride: usize) -> ImageRef {
    ImageRef {
        buffer,
        width: width as u32,
        height: height as u32,
        fourcc: code.to_u32(),
        stride: stride as u32,
    }
}

/// Whether `width` and `height` suit `code` for Lemnos hardware scaling or conversion, driven
/// by [`styx_format::FormatInfo`] so hardware-only formats (`XR24`, `XB24`, `RGB3`, `BGR3`,
/// `AR24`, packed 4:2:2 YUV, etc.) are validated accurately.
///
/// Rejects unknown or compressed formats and zero dimensions; requires even `width` and `height`
/// for [`ChromaSubsampling::Cs420`], even `width` for [`ChromaSubsampling::Cs422`] or packed
/// 4:2:2 YUV, and accepts any non-zero dimensions for RGB/RGBA/XRGB/XBGR/ARGB/Gray formats.
pub(crate) fn fits_format(code: FourCc, width: usize, height: usize) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let Some(info) = code.info() else {
        return false;
    };
    if info.storage == Storage::Compressed {
        return false;
    }
    if info.subsampling == Some(ChromaSubsampling::Cs420) {
        return width.is_multiple_of(2) && height.is_multiple_of(2);
    }
    if info.subsampling == Some(ChromaSubsampling::Cs422) {
        return width.is_multiple_of(2);
    }
    if let Some(packed) = info.packed
        && matches!(
            packed.order,
            PackedChannelOrder::Yuyv
                | PackedChannelOrder::Uyvy
                | PackedChannelOrder::Yvyu
                | PackedChannelOrder::Vyuy
        )
    {
        return width.is_multiple_of(2);
    }
    true
}

/// The planes of a packed image of `code`, `width` x `height`.
fn geometry(
    code: FourCc,
    width: usize,
    height: usize,
) -> Result<styx_format::Planes<PlaneGeometry>, CodecError> {
    layout::packed(code, width, height).map_err(|e| CodecError::Rejected(e.to_string()))
}

/// Bytes of a packed image: all planes, rows at their visible width.
fn packed_len(planes: &[PlaneGeometry]) -> usize {
    planes.iter().map(|p| p.row_bytes * p.rows).sum()
}

fn plane_of<'a, M>(
    read: &CpuRead<'a, M>,
    index: usize,
) -> Result<styx_frame::Plane<'a>, CodecError> {
    read.plane(index)
        .ok_or_else(|| CodecError::Rejected(format!("the frame has no plane {index}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_rga3_over_rga_over_rga2_over_gsdma_over_other() {
        assert!(rank_device_entry("rga3", "rockchip-rga") > rank_device_entry("rga", "rga"));
        assert!(rank_device_entry("rga", "rockchip-rga") > rank_device_entry("rga2", "rockchip-rga"));
        assert!(rank_device_entry("rga2_core0", "rga2") > rank_device_entry("gsdma0", "k230-gsdma"));
        assert!(rank_device_entry("k230-gsdma", "platform") > rank_device_entry("scaler0", "sim"));
    }

    #[test]
    fn identifies_k230_gsdma_devices_case_insensitively() {
        assert!(is_gsdma_device("k230-gsdma", "platform"));
        assert!(is_gsdma_device("blitter0", "k230-gsdma"));
        assert!(is_gsdma_device("GSDMA0", "misc"));
        assert!(!is_gsdma_device("rga3", "rockchip-rga"));
        assert!(!is_gsdma_device("rga2", "rockchip-rga2"));
    }

    #[test]
    fn skips_degraded_and_ranks_rga3_rga_rga2() {
        let make = |index: u32, name: &str, driver: &str, health: DeviceHealth| DeviceEntry {
            index,
            name: name.to_string(),
            driver: driver.to_string(),
            tags: vec![IMAGE_SCALER_TAG.to_string()],
            state: styx_lemnos::DeviceState::Running,
            health,
            reason: String::new(),
            link: None,
            jobs: Vec::new(),
            refusal: styx_lemnos::Refusal::default(),
        };
        let ranked = rank_and_filter_devices(
            vec![
                make(0, "rga3", "rockchip-rga", DeviceHealth::Degraded),
                make(1, "rga2", "rockchip-rga2", DeviceHealth::Ok),
                make(2, "rga", "rga-v4l2", DeviceHealth::Ok),
                make(3, "gsdma0", "k230-gsdma", DeviceHealth::Ok),
            ],
            IMAGE_SCALER_TAG,
        );
        let names: Vec<&str> = ranked.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["rga", "rga2", "gsdma0"]);
    }

    #[test]
    fn fits_format_accepts_hw_convert_pairs_and_rejects_invalid_dims() {
        for (w, h) in [(1280usize, 800usize), (640, 480)] {
            for (src, dst) in [
                (FourCc::NV12, FourCc::XR24),
                (FourCc::NV12, FourCc::RGB3),
                (FourCc::AR24, FourCc::NV12),
            ] {
                assert!(
                    fits_format(src, w, h) && fits_format(dst, w, h),
                    "{src}->{dst} should fit {w}x{h}"
                );
                assert!(geometry(src, w, h).is_ok(), "{src} geometry {w}x{h}");
                assert!(geometry(dst, w, h).is_ok(), "{dst} geometry {w}x{h}");
            }
        }

        // Odd dimensions rejected for 4:2:0.
        assert!(!fits_format(FourCc::NV12, 641, 480));
        assert!(!fits_format(FourCc::NV12, 640, 481));
        assert!(!fits_format(FourCc::YU12, 1279, 800));

        // 4:2:2 requires even width, allows odd height.
        assert!(!fits_format(FourCc::YUYV, 641, 480));
        assert!(fits_format(FourCc::YUYV, 640, 481));
        assert!(!fits_format(FourCc::NV16, 641, 480));
        assert!(fits_format(FourCc::NV16, 640, 481));

        // RGB / RGBA / XRGB / XBGR / ARGB / Gray accept any non-zero dimensions.
        for code in [
            FourCc::XR24,
            FourCc::XB24,
            FourCc::RGB3,
            FourCc::BGR3,
            FourCc::AR24,
            FourCc::GREY,
        ] {
            assert!(fits_format(code, 641, 481), "{code} should accept odd dims");
            assert!(!fits_format(code, 0, 480));
            assert!(!fits_format(code, 640, 0));
        }

        // Compressed and unknown formats rejected.
        assert!(!fits_format(FourCc::H264, 640, 480));
        assert!(!fits_format(FourCc::JPEG, 640, 480));
        assert!(!fits_format(FourCc::new(*b"XXXX"), 640, 480));
    }

    #[test]
    fn rotation_drm_bits_match_k230_gsdma_and_reject_invalid_masks() {
        assert_eq!(Rotation::R0.drm_bits(), 1 << 0);
        assert_eq!(Rotation::R90.drm_bits(), 1 << 1);
        assert_eq!(Rotation::R180.drm_bits(), 1 << 2);
        assert_eq!(Rotation::R270.drm_bits(), 1 << 3);

        for rot in [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270] {
            assert_eq!(Rotation::from_drm(rot.drm_bits()), Some(rot));
        }
        assert!(!Rotation::R0.swaps());
        assert!(Rotation::R90.swaps());
        assert!(!Rotation::R180.swaps());
        assert!(Rotation::R270.swaps());

        // Reject zero, combined rotation bits, and reflection bits.
        assert_eq!(Rotation::from_drm(0), None);
        assert_eq!(Rotation::from_drm(DRM_ROTATE_0 | DRM_ROTATE_90), None);
        assert_eq!(Rotation::from_drm(DRM_ROTATE_90 | (1 << 4)), None);
    }
}
