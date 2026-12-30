//! Rockchip Hantro VEPU121 V4L2 memory-to-memory (M2M) hardware JPEG encoder.
//!
//! Discovers a V4L2 M2M JPEG encoder node via sysfs (`/sys/class/video4linux/video*/name`),
//! preferring `vepu121` / `hantro-vpu`, negotiates `NV12` (or `NV12M` / `YU12` / `YM12` fallback
//! when a kernel omits `NV12`) -> `JPEG`, runs MMAP `QBUF`/`STREAMON`/`poll`/`DQBUF`, and
//! validates the resulting `0xFF 0xD8 .. 0xFF 0xD9` JPEG markers.
//!
//! All kernel ioctls and mappings go through `lemnos_linux_sys`: no `unsafe` in this module.

use std::fs::{self, File};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lemnos_linux_sys::mmap::Mapping;
use lemnos_linux_sys::poll::{POLLIN, POLLOUT, poll_one};
use lemnos_linux_sys::v4l2::{
    self, BUF_FLAG_ERROR, BufType, Format, MAX_PLANES, Memory, PixFormat, PixFormatMplane,
    PlaneFormat, PlaneMemory, QueuePlane, fourcc, payload_range,
};
use styx_codec_api::{Backend, Codec, CodecDescriptor, CodecError, CodecKind, Encoder};
use styx_format::{FourCc, MediaFormat};
use styx_frame::{FrameEntry, FrameLease, Layouts, MemoryKind, PlaneLayout};

/// Name under which the V4L2 M2M JPEG encoder registers in `styx-codec-api`.
pub const NAME: &str = "jpeg-v4l2-m2m";

/// Default sysfs root scanned for V4L2 video nodes.
pub const SYSFS_VIDEO4LINUX: &str = "/sys/class/video4linux";

/// `V4L2_CID_JPEG_COMPRESSION_QUALITY` (`V4L2_CID_JPEG_CLASS_BASE + 3`).
pub const CID_JPEG_COMPRESSION_QUALITY: u32 = 0x009d_0903;

/// Default poll timeout waiting for a single JPEG frame from the hardware encoder.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(500);

/// V4L2 pixel format codes used when negotiating the encoder queues.
pub const FMT_JPEG: u32 = fourcc(b"JPEG");
pub const FMT_NV12: u32 = fourcc(b"NV12");
pub const FMT_NV12M: u32 = fourcc(b"NM12");
pub const FMT_YU12: u32 = fourcc(b"YU12");
pub const FMT_YM12: u32 = fourcc(b"YM12");

/// Candidate input pixel formats ordered by preference (zero-deinterleave NV12 first).
const INPUT_PREFERENCE: [u32; 4] = [FMT_NV12, FMT_NV12M, FMT_YU12, FMT_YM12];

/// Metadata for a discovered V4L2 M2M JPEG encoder node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct V4l2JpegNode {
    pub path: PathBuf,
    pub sysfs_name: String,
    pub driver: String,
    pub card: String,
    pub multiplanar: bool,
    pub input_fourcc: u32,
}

/// Validates that `bytes` is a complete JPEG frame bounded by SOI (`0xFF 0xD8`) and EOI
/// (`0xFF 0xD9`). Trailing zero-padding after EOI is trimmed before checking when callers pass
/// raw kernel buffers; use [`trim_and_validate_jpeg`] when padding may be present.
pub fn validate_jpeg_frame(bytes: &[u8]) -> Result<(), CodecError> {
    if bytes.len() < 4 {
        return Err(CodecError::Failed(format!(
            "{NAME}: JPEG output too short ({} bytes)",
            bytes.len()
        )));
    }
    if bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(CodecError::Failed(format!(
            "{NAME}: missing JPEG SOI marker (got {:02x} {:02x})",
            bytes[0], bytes[1]
        )));
    }
    let len = bytes.len();
    if bytes[len - 2] != 0xFF || bytes[len - 1] != 0xD9 {
        return Err(CodecError::Failed(format!(
            "{NAME}: missing JPEG EOI marker (got {:02x} {:02x})",
            bytes[len - 2],
            bytes[len - 1]
        )));
    }
    Ok(())
}

/// Trims trailing zero bytes (some V4L2 drivers round `bytesused` up to alignment) and verifies
/// `0xFF 0xD8 .. 0xFF 0xD9` markers. Returns the validated slice length.
pub fn trim_and_validate_jpeg(bytes: &[u8]) -> Result<usize, CodecError> {
    let mut end = bytes.len();
    while end >= 4 && bytes[end - 1] == 0 {
        end -= 1;
    }
    validate_jpeg_frame(&bytes[..end])?;
    Ok(end)
}

/// Ranks a V4L2 M2M JPEG device by driver/card/sysfs name (higher is preferred).
#[must_use]
pub fn rank_jpeg_node(sysfs_name: &str, driver: &str, card: &str) -> u32 {
    let combined = format!(
        "{} {} {}",
        sysfs_name.to_ascii_lowercase(),
        driver.to_ascii_lowercase(),
        card.to_ascii_lowercase()
    );
    if combined.contains("vepu121") {
        30
    } else if combined.contains("hantro") {
        20
    } else if combined.contains("rockchip") || combined.contains("rkvenc") {
        15
    } else if combined.contains("jpeg") && combined.contains("enc") {
        10
    } else {
        1
    }
}

/// Returns `true` if a sysfs `/sys/class/video4linux/video*/name` string looks like a hardware
/// V4L2 M2M JPEG encoder candidate worth opening during discovery.
#[must_use]
pub fn name_looks_like_jpeg_encoder(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.contains("vepu121")
        || n.contains("vepu")
        || n.contains("hantro")
        || (n.contains("jpeg") && (n.contains("enc") || n.contains("vpu") || n.contains("codec")))
}

/// Descriptor for the V4L2 M2M hardware JPEG encoder (`NV12` -> `JPEG`).
#[must_use]
pub fn descriptor() -> CodecDescriptor {
    CodecDescriptor {
        kind: CodecKind::Encoder,
        input: FourCc::NV12,
        output: FourCc::JPEG,
        backend: Backend::Native,
        name: NAME,
    }
}

fn probe_node(path: &Path, sysfs_name: &str) -> Option<V4l2JpegNode> {
    let file = v4l2::open_node(path).ok()?;
    let cap = v4l2::querycap(file.as_fd()).ok()?;
    if !cap.is_m2m() {
        return None;
    }
    let multiplanar = cap.is_m2m_multiplanar();
    let (out_type, cap_type) = if multiplanar {
        (BufType::VideoOutputMplane, BufType::VideoCaptureMplane)
    } else {
        (BufType::VideoOutput, BufType::VideoCapture)
    };
    // Verify capture queue emits JPEG.
    let mut has_jpeg = false;
    for idx in 0..64u32 {
        let Ok(Some(desc)) = v4l2::enum_fmt(file.as_fd(), cap_type, idx) else {
            break;
        };
        if desc.pixelformat == FMT_JPEG {
            has_jpeg = true;
            break;
        }
    }
    if !has_jpeg {
        return None;
    }
    // Pick the preferred supported NV12 / YUV420 input format.
    let mut available_in = Vec::new();
    for idx in 0..64u32 {
        let Ok(Some(desc)) = v4l2::enum_fmt(file.as_fd(), out_type, idx) else {
            break;
        };
        available_in.push(desc.pixelformat);
    }
    let input_fourcc = INPUT_PREFERENCE
        .iter()
        .copied()
        .find(|f| available_in.contains(f))?;

    Some(V4l2JpegNode {
        path: path.to_path_buf(),
        sysfs_name: sysfs_name.to_owned(),
        driver: cap.driver,
        card: cap.card,
        multiplanar,
        input_fourcc,
    })
}

/// Scans `sysfs_root` (typically [`SYSFS_VIDEO4LINUX`]) and returns discovered V4L2 M2M JPEG
/// encoder nodes sorted from highest preference (`vepu121` / `hantro-vpu`) to lowest.
#[must_use]
pub fn discover_nodes_in(sysfs_root: &Path) -> Vec<V4l2JpegNode> {
    let Ok(entries) = fs::read_dir(sysfs_root) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(dev_name) = file_name.to_str() else {
            continue;
        };
        if !dev_name.starts_with("video") {
            continue;
        }
        let sysfs_name = fs::read_to_string(entry.path().join("name"))
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        if !name_looks_like_jpeg_encoder(&sysfs_name) {
            continue;
        }
        let dev_path = PathBuf::from("/dev").join(dev_name);
        if !dev_path.exists() {
            continue;
        }
        if let Some(node) = probe_node(&dev_path, &sysfs_name) {
            candidates.push(node);
        }
    }
    candidates.sort_by(|a, b| {
        rank_jpeg_node(&b.sysfs_name, &b.driver, &b.card)
            .cmp(&rank_jpeg_node(&a.sysfs_name, &a.driver, &a.card))
            .then_with(|| a.path.cmp(&b.path))
    });
    candidates
}

/// Discovers V4L2 M2M JPEG encoder nodes under [`SYSFS_VIDEO4LINUX`].
#[must_use]
pub fn discover_nodes() -> Vec<V4l2JpegNode> {
    discover_nodes_in(Path::new(SYSFS_VIDEO4LINUX))
}

struct ActiveSession {
    width: u32,
    height: u32,
    input_fourcc: u32,
    out_memory: Memory,
    out_planes: Vec<PlaneFormat>,
    in_maps: Vec<Mapping>,
    out_map: Mapping,
    cap_num_planes: u32,
    streaming: bool,
}

/// Rockchip Hantro VEPU121 (and generic V4L2 M2M) hardware JPEG encoder.
pub struct V4l2JpegEncoder {
    descriptor: CodecDescriptor,
    node: V4l2JpegNode,
    file: File,
    quality: u8,
    timeout: Duration,
    session: Option<ActiveSession>,
    dmabuf_rejected: bool,
    dmabuf_frames: u64,
    mmap_frames: u64,
}

impl std::fmt::Debug for V4l2JpegEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("V4l2JpegEncoder")
            .field("node", &self.node)
            .field("quality", &self.quality)
            .field("configured", &self.session.is_some())
            .finish_non_exhaustive()
    }
}

impl V4l2JpegEncoder {
    /// Auto-discovers the best available V4L2 M2M JPEG encoder node (`vepu121` / `hantro-vpu`
    /// preferred) and opens it.
    pub fn open_discovered(quality: u8) -> Result<Self, CodecError> {
        let nodes = discover_nodes();
        let mut last_err = None;
        for node in nodes {
            match Self::open_node_info(node, quality) {
                Ok(enc) => return Ok(enc),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            CodecError::Unavailable(format!("{NAME}: no V4L2 M2M JPEG encoder node found"))
        }))
    }

    /// Opens an explicit `/dev/videoN` path as a V4L2 M2M JPEG encoder.
    pub fn open_path(path: impl AsRef<Path>, quality: u8) -> Result<Self, CodecError> {
        let path = path.as_ref();
        let node = probe_node(path, "").ok_or_else(|| {
            CodecError::Unavailable(format!(
                "{NAME}: {} is not a V4L2 M2M JPEG encoder",
                path.display()
            ))
        })?;
        Self::open_node_info(node, quality)
    }

    fn open_node_info(node: V4l2JpegNode, quality: u8) -> Result<Self, CodecError> {
        let file = v4l2::open_node(&node.path).map_err(|e| {
            CodecError::Unavailable(format!("{NAME}: open {}: {e}", node.path.display()))
        })?;
        let _ = v4l2::set_nonblocking(file.as_fd());
        let quality = quality.clamp(1, 100);
        // Best-effort quality control; some drivers ignore or lack this CID.
        let _ = v4l2::s_ctrl(file.as_fd(), CID_JPEG_COMPRESSION_QUALITY, i32::from(quality));
        Ok(Self {
            descriptor: descriptor(),
            node,
            file,
            quality,
            timeout: DEFAULT_TIMEOUT,
            session: None,
            dmabuf_rejected: false,
            dmabuf_frames: 0,
            mmap_frames: 0,
        })
    }

    /// `(dmabuf_frames, mmap_frames)` encoded since construction.
    #[must_use]
    pub fn counts(&self) -> (u64, u64) {
        (self.dmabuf_frames, self.mmap_frames)
    }

    /// Whether the driver previously rejected `V4L2_MEMORY_DMABUF` on the output queue.
    #[must_use]
    pub fn dmabuf_rejected(&self) -> bool {
        self.dmabuf_rejected
    }

    /// Metadata of the opened V4L2 node.
    #[must_use]
    pub fn node(&self) -> &V4l2JpegNode {
        &self.node
    }

    /// Updates JPEG quality (1..=100) via `V4L2_CID_JPEG_COMPRESSION_QUALITY`.
    pub fn set_quality(&mut self, quality: u8) {
        self.quality = quality.clamp(1, 100);
        let _ = v4l2::s_ctrl(
            self.file.as_fd(),
            CID_JPEG_COMPRESSION_QUALITY,
            i32::from(self.quality),
        );
    }

    /// Sets the poll timeout waiting for hardware completion.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    fn queue_types(&self) -> (BufType, BufType) {
        if self.node.multiplanar {
            (BufType::VideoOutputMplane, BufType::VideoCaptureMplane)
        } else {
            (BufType::VideoOutput, BufType::VideoCapture)
        }
    }

    fn teardown(&mut self) {
        let (out_type, cap_type) = self.queue_types();
        if let Some(sess) = self.session.take() {
            if sess.streaming {
                let _ = v4l2::streamoff(self.file.as_fd(), out_type);
                let _ = v4l2::streamoff(self.file.as_fd(), cap_type);
            }
            drop(sess.in_maps);
            drop(sess.out_map);
            let _ = v4l2::reqbufs(self.file.as_fd(), out_type, sess.out_memory, 0);
            let _ = v4l2::reqbufs(self.file.as_fd(), cap_type, Memory::Mmap, 0);
        }
    }

    fn ensure_configured(&mut self, width: u32, height: u32) -> Result<(), CodecError> {
        self.ensure_configured_with(width, height, Memory::Mmap)
    }

    fn ensure_configured_with(
        &mut self,
        width: u32,
        height: u32,
        out_memory: Memory,
    ) -> Result<(), CodecError> {
        if let Some(sess) = &self.session
            && sess.width == width
            && sess.height == height
            && sess.out_memory == out_memory
        {
            return Ok(());
        }
        self.teardown();

        let (out_type, cap_type) = self.queue_types();
        let fd = self.file.as_fd();
        let input_fourcc = self.node.input_fourcc;
        let out_req_planes = match input_fourcc {
            FMT_NV12M => 2u32,
            FMT_YM12 => 3u32,
            _ => 1u32,
        };

        let out_fmt = if self.node.multiplanar {
            let mut mp = PixFormatMplane {
                width,
                height,
                pixelformat: input_fourcc,
                num_planes: out_req_planes,
                ..Default::default()
            };
            match input_fourcc {
                FMT_NV12M => {
                    mp.planes[0] = PlaneFormat {
                        bytes_per_line: width,
                        size_image: width * height,
                    };
                    mp.planes[1] = PlaneFormat {
                        bytes_per_line: width,
                        size_image: width * (height / 2),
                    };
                }
                FMT_YM12 => {
                    mp.planes[0] = PlaneFormat {
                        bytes_per_line: width,
                        size_image: width * height,
                    };
                    mp.planes[1] = PlaneFormat {
                        bytes_per_line: width / 2,
                        size_image: (width / 2) * (height / 2),
                    };
                    mp.planes[2] = PlaneFormat {
                        bytes_per_line: width / 2,
                        size_image: (width / 2) * (height / 2),
                    };
                }
                _ => {
                    mp.planes[0] = PlaneFormat {
                        bytes_per_line: width,
                        size_image: width * height * 3 / 2,
                    };
                }
            }
            Format::Multi(mp)
        } else {
            Format::Single(PixFormat {
                width,
                height,
                pixelformat: input_fourcc,
                bytes_per_line: width,
                size_image: width * height * 3 / 2,
                ..Default::default()
            })
        };

        // V4L2 M2M encoders (including mainline hantro-vpu VEPU121) reset the OUTPUT
        // format when S_FMT(CAPTURE) runs, so negotiate CAPTURE JPEG first, then OUTPUT.
        let cap_fmt = if self.node.multiplanar {
            let mut mp = PixFormatMplane {
                width,
                height,
                pixelformat: FMT_JPEG,
                num_planes: 1,
                ..Default::default()
            };
            mp.planes[0] = PlaneFormat {
                size_image: (width * height).max(64 * 1024),
                bytes_per_line: 0,
            };
            Format::Multi(mp)
        } else {
            Format::Single(PixFormat {
                width,
                height,
                pixelformat: FMT_JPEG,
                size_image: (width * height).max(64 * 1024),
                ..Default::default()
            })
        };
        let got_cap = v4l2::s_fmt(fd, cap_type, &cap_fmt)
            .map_err(|e| CodecError::Failed(format!("{NAME}: capture S_FMT JPEG: {e}")))?;
        let cap_num_planes = got_cap.num_planes().max(1) as u32;

        let got_out = v4l2::s_fmt(fd, out_type, &out_fmt)
            .map_err(|e| CodecError::Failed(format!("{NAME}: output S_FMT: {e}")))?;
        let out_planes: Vec<PlaneFormat> = match got_out {
            Format::Single(p) => vec![PlaneFormat {
                size_image: p.size_image.max(width * height * 3 / 2),
                bytes_per_line: p.bytes_per_line.max(width),
            }],
            Format::Multi(m) => m.planes[..m.num_planes as usize].to_vec(),
        };
        if out_planes.is_empty() {
            return Err(CodecError::Failed(format!(
                "{NAME}: output S_FMT returned 0 planes"
            )));
        }

        let release_queues = || {
            let _ = v4l2::streamoff(fd, out_type);
            let _ = v4l2::streamoff(fd, cap_type);
            let _ = v4l2::reqbufs(fd, cap_type, Memory::Mmap, 0);
            let _ = v4l2::reqbufs(fd, out_type, out_memory, 0);
        };

        let req_out = v4l2::reqbufs(fd, out_type, out_memory, 1).map_err(|e| {
            if out_memory == Memory::DmaBuf {
                CodecError::Unavailable(format!("{NAME}: output REQBUFS(DMABUF): {e}"))
            } else {
                CodecError::Failed(format!("{NAME}: output REQBUFS: {e}"))
            }
        })?;
        if req_out.count == 0 {
            let msg = format!("{NAME}: output queue granted 0 buffers");
            return Err(if out_memory == Memory::DmaBuf {
                CodecError::Unavailable(msg)
            } else {
                CodecError::Failed(msg)
            });
        }
        let req_cap = match v4l2::reqbufs(fd, cap_type, Memory::Mmap, 1) {
            Ok(r) => r,
            Err(e) => {
                release_queues();
                return Err(CodecError::Failed(format!("{NAME}: capture REQBUFS: {e}")));
            }
        };
        if req_cap.count == 0 {
            release_queues();
            return Err(CodecError::Failed(format!(
                "{NAME}: capture queue granted 0 buffers"
            )));
        }

        let mut in_maps = Vec::new();
        if out_memory == Memory::Mmap {
            let out_info = match v4l2::querybuf(fd, out_type, 0, out_planes.len() as u32) {
                Ok(info) => info,
                Err(e) => {
                    release_queues();
                    return Err(CodecError::Failed(format!(
                        "{NAME}: output QUERYBUF (planes={}): {e}",
                        out_planes.len()
                    )));
                }
            };
            in_maps.reserve(out_info.num_planes as usize);
            for p in &out_info.planes[..out_info.num_planes as usize] {
                match Mapping::new(fd, p.length as usize, u64::from(p.offset), true) {
                    Ok(map) => in_maps.push(map),
                    Err(e) => {
                        drop(in_maps);
                        release_queues();
                        return Err(CodecError::Failed(format!("{NAME}: mmap output buf: {e}")));
                    }
                }
            }
        }

        let cap_info = match v4l2::querybuf(fd, cap_type, 0, cap_num_planes) {
            Ok(info) => info,
            Err(e) => {
                drop(in_maps);
                release_queues();
                return Err(CodecError::Failed(format!(
                    "{NAME}: capture QUERYBUF (planes={cap_num_planes}): {e}"
                )));
            }
        };
        let cap_p = cap_info.planes[0];
        let out_map = match Mapping::new(fd, cap_p.length as usize, u64::from(cap_p.offset), false) {
            Ok(map) => map,
            Err(e) => {
                drop(in_maps);
                release_queues();
                return Err(CodecError::Failed(format!(
                    "{NAME}: mmap capture buf: {e}"
                )));
            }
        };

        let _ = v4l2::s_ctrl(fd, CID_JPEG_COMPRESSION_QUALITY, i32::from(self.quality));

        if let Err(e) = v4l2::streamon(fd, out_type) {
            drop(in_maps);
            drop(out_map);
            release_queues();
            return Err(CodecError::Failed(format!("{NAME}: output STREAMON: {e}")));
        }
        if let Err(e) = v4l2::streamon(fd, cap_type) {
            drop(in_maps);
            drop(out_map);
            release_queues();
            return Err(CodecError::Failed(format!("{NAME}: capture STREAMON: {e}")));
        }

        self.session = Some(ActiveSession {
            width,
            height,
            input_fourcc,
            out_memory,
            out_planes,
            in_maps,
            out_map,
            cap_num_planes,
            streaming: true,
        });
        Ok(())
    }

    /// Zero-copy NV12 encode from an imported `V4L2_MEMORY_DMABUF` file descriptor (for
    /// `rock-5c` VEPU121 & `zero-3e`). Returns `Err(CodecError::Unavailable(_))` when the
    /// driver or negotiated format cannot import the DMA-BUF so callers can fall back cleanly to
    /// [`Self::encode_nv12`] (`Memory::Mmap`).
    #[allow(clippy::too_many_arguments)]
    pub fn encode_nv12_dmabuf(
        &mut self,
        dmabuf_fd: BorrowedFd<'_>,
        buf_len: usize,
        y_offset: u32,
        uv_offset: u32,
        width: u32,
        height: u32,
        y_stride: u32,
        uv_stride: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), CodecError> {
        if self.dmabuf_rejected {
            return Err(CodecError::Unavailable(format!(
                "{NAME}: driver previously rejected V4L2_MEMORY_DMABUF"
            )));
        }
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(CodecError::Rejected(format!(
                "{NAME}: invalid NV12 dimensions {width}x{height}"
            )));
        }
        let y_bytes = y_stride
            .checked_mul(height)
            .ok_or_else(|| CodecError::Rejected(format!("{NAME}: Y plane size overflow")))?;
        let uv_bytes = uv_stride
            .checked_mul(height / 2)
            .ok_or_else(|| CodecError::Rejected(format!("{NAME}: UV plane size overflow")))?;
        let input_fourcc = self.node.input_fourcc;
        if input_fourcc == FMT_NV12 {
            let expected_uv = y_offset.saturating_add(y_bytes);
            if uv_offset != expected_uv {
                return Err(CodecError::Unavailable(format!(
                    "{NAME}: non-contiguous NV12 DMA-BUF (uv_offset={uv_offset} != {expected_uv})"
                )));
            }
            if !self.node.multiplanar && y_offset != 0 {
                return Err(CodecError::Unavailable(format!(
                    "{NAME}: single-planar DMA-BUF requires y_offset=0 (got {y_offset})"
                )));
            }
        } else if input_fourcc != FMT_NV12M {
            return Err(CodecError::Unavailable(format!(
                "{NAME}: negotiated format 0x{input_fourcc:08x} requires CPU deinterleave"
            )));
        }
        let buf_len_u32 = u32::try_from(buf_len)
            .map_err(|_| CodecError::Rejected(format!("{NAME}: DMA-BUF length overflow")))?;
        if u64::from(y_offset) + u64::from(y_bytes) > u64::from(buf_len_u32)
            || u64::from(uv_offset) + u64::from(uv_bytes) > u64::from(buf_len_u32)
        {
            return Err(CodecError::Rejected(format!(
                "{NAME}: NV12 planes exceed DMA-BUF length {buf_len_u32}"
            )));
        }

        if let Err(err) = self.ensure_configured_with(width, height, Memory::DmaBuf) {
            if matches!(err, CodecError::Unavailable(_)) {
                self.dmabuf_rejected = true;
            }
            return Err(err);
        }

        let (out_type, cap_type) = self.queue_types();
        let sess = self.session.as_ref().expect("configured");
        let fd = self.file.as_fd();

        let cap_plane = [QueuePlane {
            memory: PlaneMemory::Mmap,
            length: sess.out_map.len() as u32,
            bytes_used: 0,
            data_offset: 0,
        }];
        v4l2::qbuf(fd, cap_type, Memory::Mmap, 0, &cap_plane, Duration::ZERO)
            .map_err(|e| CodecError::Failed(format!("{NAME}: capture QBUF: {e}")))?;

        let mut in_qplanes = [QueuePlane {
            memory: PlaneMemory::Dmabuf(dmabuf_fd),
            length: buf_len_u32,
            bytes_used: 0,
            data_offset: 0,
        }; MAX_PLANES];
        let num_in_planes = match sess.input_fourcc {
            FMT_NV12 => {
                in_qplanes[0].bytes_used = y_bytes + uv_bytes;
                in_qplanes[0].data_offset = if self.node.multiplanar { y_offset } else { 0 };
                1usize
            }
            FMT_NV12M => {
                in_qplanes[0].bytes_used = y_bytes;
                in_qplanes[0].data_offset = y_offset;
                in_qplanes[1].bytes_used = uv_bytes;
                in_qplanes[1].data_offset = uv_offset;
                2usize
            }
            _ => unreachable!("checked above"),
        };

        if let Err(e) = v4l2::qbuf(
            fd,
            out_type,
            Memory::DmaBuf,
            0,
            &in_qplanes[..num_in_planes],
            Duration::ZERO,
        ) {
            self.dmabuf_rejected = true;
            self.teardown();
            return Err(CodecError::Unavailable(format!(
                "{NAME}: output QBUF(DMABUF): {e}"
            )));
        }

        let revents = poll_one(fd, POLLIN | POLLOUT, Some(self.timeout))
            .map_err(|e| CodecError::Failed(format!("{NAME}: poll: {e}")))?;
        if revents == 0 {
            return Err(CodecError::Failed(format!(
                "{NAME}: encode timed out after {:?}",
                self.timeout
            )));
        }

        let mut cap_dq = None;
        let mut out_dq = false;
        let deadline = std::time::Instant::now() + self.timeout;
        while cap_dq.is_none() || !out_dq {
            if cap_dq.is_none() {
                cap_dq = v4l2::dqbuf(fd, cap_type, Memory::Mmap, sess.cap_num_planes)
                    .map_err(|e| CodecError::Failed(format!("{NAME}: capture DQBUF: {e}")))?;
            }
            if !out_dq {
                out_dq = v4l2::dqbuf(fd, out_type, Memory::DmaBuf, num_in_planes as u32)
                    .map_err(|e| CodecError::Failed(format!("{NAME}: output DQBUF(DMABUF): {e}")))?
                    .is_some();
            }
            if cap_dq.is_none() || !out_dq {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return Err(CodecError::Failed(format!("{NAME}: DQBUF timed out")));
                };
                let _ = poll_one(fd, POLLIN | POLLOUT, Some(rem));
            }
        }

        let dq = cap_dq.expect("dequeued");
        if dq.flags & BUF_FLAG_ERROR != 0 {
            return Err(CodecError::Failed(format!(
                "{NAME}: hardware flagged BUF_FLAG_ERROR"
            )));
        }
        let range = payload_range(dq.bytes_used[0], dq.data_offset[0], sess.out_map.len())
            .map_err(|e| CodecError::Failed(format!("{NAME}: {e}")))?;
        let raw = &sess.out_map.as_slice()[range];
        let valid_len = trim_and_validate_jpeg(raw)?;
        out.clear();
        out.extend_from_slice(&raw[..valid_len]);
        self.dmabuf_frames += 1;
        Ok(())
    }

    /// Encodes one NV12 frame into `out` and validates `0xFF 0xD8 .. 0xFF 0xD9` JPEG markers.
    pub fn encode_nv12(
        &mut self,
        y: &[u8],
        uv: &[u8],
        width: usize,
        height: usize,
        y_stride: usize,
        uv_stride: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), CodecError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(CodecError::Rejected(format!(
                "{NAME}: invalid NV12 dimensions {width}x{height}"
            )));
        }
        if y_stride < width || uv_stride < width {
            return Err(CodecError::Rejected(format!(
                "{NAME}: stride smaller than width ({y_stride}/{uv_stride} < {width})"
            )));
        }
        if y.len() < y_stride * (height - 1) + width
            || uv.len() < uv_stride * (height / 2 - 1) + width
        {
            return Err(CodecError::Rejected(format!(
                "{NAME}: NV12 plane slice too short for {width}x{height}"
            )));
        }

        self.ensure_configured(width as u32, height as u32)?;
        let (out_type, cap_type) = self.queue_types();
        let sess = self.session.as_mut().expect("configured");

        // Fill input MMAP buffer according to negotiated pixel format.
        let mut bytes_used = [0u32; MAX_PLANES];
        let num_in_planes = sess.in_maps.len();
        match sess.input_fourcc {
            FMT_NV12 => {
                let dst_stride = sess.out_planes[0].bytes_per_line.max(width as u32) as usize;
                let dst = sess.in_maps[0].as_mut_slice();
                let y_bytes = dst_stride * height;
                let need = y_bytes + dst_stride * (height / 2);
                if dst.len() < need {
                    return Err(CodecError::Failed(format!(
                        "{NAME}: input mmap too small ({} < {need})",
                        dst.len()
                    )));
                }
                copy_rows(dst, dst_stride, y, y_stride, width, height);
                copy_rows(&mut dst[y_bytes..], dst_stride, uv, uv_stride, width, height / 2);
                bytes_used[0] = need as u32;
            }
            FMT_NV12M if num_in_planes >= 2 => {
                let y_dst_stride = sess.out_planes[0].bytes_per_line.max(width as u32) as usize;
                let uv_dst_stride = sess.out_planes[1].bytes_per_line.max(width as u32) as usize;
                copy_rows(
                    sess.in_maps[0].as_mut_slice(),
                    y_dst_stride,
                    y,
                    y_stride,
                    width,
                    height,
                );
                copy_rows(
                    sess.in_maps[1].as_mut_slice(),
                    uv_dst_stride,
                    uv,
                    uv_stride,
                    width,
                    height / 2,
                );
                bytes_used[0] = (y_dst_stride * height) as u32;
                bytes_used[1] = (uv_dst_stride * (height / 2)) as u32;
            }
            FMT_YU12 => {
                let y_dst_stride = sess.out_planes[0].bytes_per_line.max(width as u32) as usize;
                let c_dst_stride = y_dst_stride / 2;
                let y_bytes = y_dst_stride * height;
                let c_bytes = c_dst_stride * (height / 2);
                let dst = sess.in_maps[0].as_mut_slice();
                let need = y_bytes + 2 * c_bytes;
                if dst.len() < need {
                    return Err(CodecError::Failed(format!(
                        "{NAME}: YU12 mmap too small ({} < {need})",
                        dst.len()
                    )));
                }
                copy_rows(dst, y_dst_stride, y, y_stride, width, height);
                let (u_dst, v_dst) = dst[y_bytes..y_bytes + 2 * c_bytes].split_at_mut(c_bytes);
                deinterleave_uv(uv, uv_stride, width, height / 2, u_dst, v_dst, c_dst_stride);
                bytes_used[0] = need as u32;
            }
            FMT_YM12 if num_in_planes >= 3 => {
                let y_dst_stride = sess.out_planes[0].bytes_per_line.max(width as u32) as usize;
                let u_dst_stride = sess.out_planes[1].bytes_per_line.max((width / 2) as u32) as usize;
                let v_dst_stride = sess.out_planes[2].bytes_per_line.max((width / 2) as u32) as usize;
                copy_rows(
                    sess.in_maps[0].as_mut_slice(),
                    y_dst_stride,
                    y,
                    y_stride,
                    width,
                    height,
                );
                // Split maps without aliasing by splitting slice.
                let (left, right) = sess.in_maps.split_at_mut(2);
                let u_dst = left[1].as_mut_slice();
                let v_dst = right[0].as_mut_slice();
                for r in 0..height / 2 {
                    let src_row = &uv[r * uv_stride..];
                    for c in 0..width / 2 {
                        u_dst[r * u_dst_stride + c] = src_row[2 * c];
                        v_dst[r * v_dst_stride + c] = src_row[2 * c + 1];
                    }
                }
                bytes_used[0] = (y_dst_stride * height) as u32;
                bytes_used[1] = (u_dst_stride * (height / 2)) as u32;
                bytes_used[2] = (v_dst_stride * (height / 2)) as u32;
            }
            other => {
                return Err(CodecError::Failed(format!(
                    "{NAME}: unsupported negotiated format 0x{other:08x} ({num_in_planes} planes)"
                )));
            }
        }

        let fd = self.file.as_fd();
        let cap_plane = [QueuePlane {
            memory: PlaneMemory::Mmap,
            length: sess.out_map.len() as u32,
            bytes_used: 0,
            data_offset: 0,
        }];
        v4l2::qbuf(fd, cap_type, Memory::Mmap, 0, &cap_plane, Duration::ZERO)
            .map_err(|e| CodecError::Failed(format!("{NAME}: capture QBUF: {e}")))?;

        let mut in_qplanes = [QueuePlane {
            memory: PlaneMemory::Mmap,
            length: 0,
            bytes_used: 0,
            data_offset: 0,
        }; MAX_PLANES];
        for (i, qp) in in_qplanes.iter_mut().take(num_in_planes).enumerate() {
            *qp = QueuePlane {
                memory: PlaneMemory::Mmap,
                length: sess.in_maps[i].len() as u32,
                bytes_used: bytes_used[i],
                data_offset: 0,
            };
        }
        v4l2::qbuf(
            fd,
            out_type,
            Memory::Mmap,
            0,
            &in_qplanes[..num_in_planes],
            Duration::ZERO,
        )
        .map_err(|e| CodecError::Failed(format!("{NAME}: output QBUF: {e}")))?;

        // Wait for capture frame (encoded JPEG) and drain output buffer.
        let revents = poll_one(fd, POLLIN | POLLOUT, Some(self.timeout))
            .map_err(|e| CodecError::Failed(format!("{NAME}: poll: {e}")))?;
        if revents == 0 {
            return Err(CodecError::Failed(format!(
                "{NAME}: encode timed out after {:?}",
                self.timeout
            )));
        }

        let mut cap_dq = None;
        let mut out_dq = false;
        let deadline = std::time::Instant::now() + self.timeout;
        while cap_dq.is_none() || !out_dq {
            if cap_dq.is_none() {
                cap_dq = v4l2::dqbuf(fd, cap_type, Memory::Mmap, sess.cap_num_planes)
                    .map_err(|e| CodecError::Failed(format!("{NAME}: capture DQBUF: {e}")))?;
            }
            if !out_dq {
                out_dq = v4l2::dqbuf(fd, out_type, Memory::Mmap, num_in_planes as u32)
                    .map_err(|e| CodecError::Failed(format!("{NAME}: output DQBUF: {e}")))?
                    .is_some();
            }
            if cap_dq.is_none() || !out_dq {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return Err(CodecError::Failed(format!("{NAME}: DQBUF timed out")));
                };
                let _ = poll_one(fd, POLLIN | POLLOUT, Some(rem));
            }
        }

        let dq = cap_dq.expect("dequeued");
        if dq.flags & BUF_FLAG_ERROR != 0 {
            return Err(CodecError::Failed(format!(
                "{NAME}: hardware flagged BUF_FLAG_ERROR"
            )));
        }
        let range = payload_range(dq.bytes_used[0], dq.data_offset[0], sess.out_map.len())
            .map_err(|e| CodecError::Failed(format!("{NAME}: {e}")))?;
        let raw = &sess.out_map.as_slice()[range];
        let valid_len = trim_and_validate_jpeg(raw)?;
        out.clear();
        out.extend_from_slice(&raw[..valid_len]);
        self.mmap_frames += 1;
        Ok(())
    }
}

impl Drop for V4l2JpegEncoder {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl<M> Codec<M> for V4l2JpegEncoder {
    fn descriptor(&self) -> &CodecDescriptor {
        &self.descriptor
    }
}

impl<M> Encoder<M> for V4l2JpegEncoder {
    fn encode(
        &mut self,
        input: &FrameLease<M>,
        output: &mut FrameLease<M>,
    ) -> Result<(), CodecError> {
        let format = *input.format();
        if format.code != FourCc::NV12 {
            return Err(CodecError::Rejected(format!(
                "{NAME}: expects NV12 input, got {}",
                format.code
            )));
        }
        let (width, height) = (
            format.resolution.width.get() as usize,
            format.resolution.height.get() as usize,
        );
        let mut jpeg = Vec::new();
        let mut encoded_dmabuf = false;
        if !self.dmabuf_rejected
            && input.memory_kind() == MemoryKind::Dmabuf
            && let Some(fd) = input.memory().fd()
            && let (Some(y_layout), Some(uv_layout)) = (
                input.entry().layouts.first(),
                input.entry().layouts.get(1),
            )
            && let (Ok(y_off), Ok(uv_off), Ok(y_str), Ok(uv_str)) = (
                u32::try_from(y_layout.offset),
                u32::try_from(uv_layout.offset),
                u32::try_from(y_layout.stride),
                u32::try_from(uv_layout.stride),
            )
        {
            match self.encode_nv12_dmabuf(
                fd,
                input.memory().len(),
                y_off,
                uv_off,
                width as u32,
                height as u32,
                y_str,
                uv_str,
                &mut jpeg,
            ) {
                Ok(()) => encoded_dmabuf = true,
                Err(CodecError::Unavailable(_)) => {
                    // Driver does not support V4L2_MEMORY_DMABUF on this queue/format; fall back
                    // automatically to Memory::Mmap below.
                }
                Err(err) => return Err(err),
            }
        }
        if !encoded_dmabuf {
            let read = input
                .read()
                .ok_or_else(|| CodecError::Failed(format!("{NAME}: input frame not readable")))?;
            let y = read
                .plane(0)
                .ok_or_else(|| CodecError::Rejected(format!("{NAME}: missing Y plane")))?;
            let uv = read
                .plane(1)
                .ok_or_else(|| CodecError::Rejected(format!("{NAME}: missing UV plane")))?;
            self.encode_nv12(y.data, uv.data, width, height, y.stride, uv.stride, &mut jpeg)?;
        }

        let room = *output
            .entry()
            .layouts
            .first()
            .ok_or_else(|| CodecError::Rejected(format!("{NAME}: output has no plane")))?;
        let mut write = output
            .write()
            .ok_or_else(|| CodecError::Failed(format!("{NAME}: output frame not writable")))?;
        let plane = write
            .plane(0)
            .ok_or_else(|| CodecError::Rejected(format!("{NAME}: output has no plane")))?;
        let room_len = plane.data.len();
        let dst = plane.data.get_mut(..jpeg.len()).ok_or_else(|| {
            CodecError::Failed(format!(
                "{NAME}: JPEG ({} bytes) exceeds output plane ({room_len} bytes)",
                jpeg.len()
            ))
        })?;
        dst.copy_from_slice(&jpeg);
        drop(write);

        let layouts = Layouts::new(&[PlaneLayout::new(room.offset, jpeg.len(), jpeg.len())])
            .ok_or_else(|| CodecError::Failed(format!("{NAME}: invalid output layout")))?;
        let entry = FrameEntry::new(
            input.id(),
            input.timestamp_ns(),
            MediaFormat::new(FourCc::JPEG, format.resolution, format.color, format.range),
            layouts,
        );
        output
            .set_entry(entry)
            .map_err(|e| CodecError::Rejected(e.to_string()))
    }
}

fn copy_rows(dst: &mut [u8], dst_stride: usize, src: &[u8], src_stride: usize, width: usize, rows: usize) {
    for r in 0..rows {
        let s = r * src_stride;
        let d = r * dst_stride;
        dst[d..d + width].copy_from_slice(&src[s..s + width]);
    }
}

fn deinterleave_uv(
    uv: &[u8],
    uv_stride: usize,
    width: usize,
    rows: usize,
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    c_stride: usize,
) {
    for r in 0..rows {
        let src_row = &uv[r * uv_stride..];
        let u_row = &mut u_dst[r * c_stride..];
        let v_row = &mut v_dst[r * c_stride..];
        for c in 0..width / 2 {
            u_row[c] = src_row[2 * c];
            v_row[c] = src_row[2 * c + 1];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_jpeg_soi_and_eoi_markers() {
        let good = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];
        assert!(validate_jpeg_frame(&good).is_ok());
        assert_eq!(trim_and_validate_jpeg(&good).unwrap(), good.len());

        let padded = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9, 0x00, 0x00];
        assert!(validate_jpeg_frame(&padded).is_err());
        assert_eq!(trim_and_validate_jpeg(&padded).unwrap(), 8);

        assert!(validate_jpeg_frame(&[]).is_err());
        assert!(validate_jpeg_frame(&[0xFF, 0xD8, 0xFF]).is_err());
        assert!(validate_jpeg_frame(&[0x00, 0xD8, 0xFF, 0xD9]).is_err());
        assert!(validate_jpeg_frame(&[0xFF, 0xD8, 0xFF, 0xD0]).is_err());
    }

    #[test]
    fn ranks_vepu121_over_hantro_over_generic() {
        assert!(
            rank_jpeg_node("rockchip,vepu121", "hantro-vpu", "vepu121")
                > rank_jpeg_node("hantro-jpeg", "hantro-vpu", "hantro")
        );
        assert!(
            rank_jpeg_node("hantro-jpeg", "hantro-vpu", "hantro")
                > rank_jpeg_node("soc-jpeg-enc", "jpeg-enc", "jpeg encoder")
        );
        assert!(name_looks_like_jpeg_encoder("ff660000.video-codec-vepu121"));
        assert!(name_looks_like_jpeg_encoder("rockchip,rk3568-vepu-enc"));
        assert!(name_looks_like_jpeg_encoder("hantro-vpu-enc"));
        assert!(name_looks_like_jpeg_encoder("jpeg-enc"));
        assert!(!name_looks_like_jpeg_encoder("imx415 1-001a"));
        assert!(!name_looks_like_jpeg_encoder("rkisp_mainpath"));
    }

    #[test]
    fn discovery_ignores_nonexistent_sysfs_root() {
        assert!(discover_nodes_in(Path::new("/nonexistent/sysfs/video4linux")).is_empty());
    }

    #[test]
    fn deinterleave_uv_splits_chroma_planes_correctly() {
        let uv = [10u8, 20, 30, 40, 99, 99, 50, 60, 70, 80, 99, 99];
        let mut u = [0u8; 6];
        let mut v = [0u8; 6];
        deinterleave_uv(&uv, 6, 4, 2, &mut u, &mut v, 3);
        assert_eq!(&u[..2], &[10, 30]);
        assert_eq!(&u[3..5], &[50, 70]);
        assert_eq!(&v[..2], &[20, 40]);
        assert_eq!(&v[3..5], &[60, 80]);
    }
}
