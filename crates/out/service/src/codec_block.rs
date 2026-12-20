//! Optional `codec-block` integration for `styx-service`: discovers Lemnos `codec.block/1`
//! hardware video encoders (`a733-video` on A733 `video-codec@1c10000`, `rkvenc` on Rockchip)
//! and dispatches encode work with transparent fallback to software `styx-h264` / `styx-jpeg`.

use std::path::{Path, PathBuf};

pub use styx_block::{
    CodecBlockInfo, EncoderChoice, HwBlockKind, classify_block, discover_blocks, discover_socket,
    probe_device, select_encoder,
};
use styx_h264::{StyxH264, StyxH264Input};
use styx_jpeg::{JpegEncoder, PlanarInput};

/// Default Lemnos daemon Unix socket path.
pub const DEFAULT_LEMNOS_SOCKET: &str = "/run/lemnos/lemnosd.sock";

/// Result of probing Lemnos `codec.block/1` devices for hardware video encode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecProbeReport {
    pub socket: PathBuf,
    pub blocks: Vec<CodecBlockInfo>,
    pub selected: EncoderChoice,
    pub fallback_reason: Option<String>,
}

/// Probes `lemnos_socket` (or [`DEFAULT_LEMNOS_SOCKET`] when `None`) for `codec.block/1`
/// hardware video encoder blocks, never failing when the daemon or hardware block is absent.
#[must_use]
pub fn probe(lemnos_socket: Option<&Path>) -> CodecProbeReport {
    let socket = lemnos_socket
        .unwrap_or_else(|| Path::new(DEFAULT_LEMNOS_SOCKET))
        .to_path_buf();
    match discover_socket(&socket) {
        Ok(blocks) => {
            let selected = select_encoder(&blocks);
            let fallback_reason = match &selected {
                EncoderChoice::HwRkvenc(_) => None,
                EncoderChoice::HwA733Pending(b) => Some(format!(
                    "{} ({}) detected; using software styx-h264 until A733 VE job ABI lands",
                    b.name, b.driver
                )),
                EncoderChoice::SwH264 => {
                    Some("no hardware encoder codec.block/1 device available".to_owned())
                }
                EncoderChoice::SwJpeg => Some("using software styx-jpeg fallback".to_owned()),
            };
            CodecProbeReport {
                socket,
                blocks,
                selected,
                fallback_reason,
            }
        }
        Err(err) => CodecProbeReport {
            socket,
            blocks: Vec::new(),
            selected: EncoderChoice::SwH264,
            fallback_reason: Some(err.to_string()),
        },
    }
}

/// Encodes one NV12 frame using the software `styx-h264` fallback encoder. Returns `Ok(true)`
/// when the encoded access unit is a keyframe (IDR).
pub fn encode_nv12_h264_fallback(
    encoder: &mut StyxH264,
    y: &[u8],
    uv: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
    out: &mut Vec<u8>,
) -> Result<bool, String> {
    let input = StyxH264Input::Nv12 {
        y,
        uv,
        width,
        height,
        y_stride,
        uv_stride,
    };
    encoder.encode(&input, out).map_err(|e| e.to_string())
}

/// Encodes one NV12 frame using the software `styx-jpeg` NEON fallback encoder.
pub fn encode_nv12_jpeg_fallback(
    encoder: &mut JpegEncoder,
    y: &[u8],
    uv: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let input = PlanarInput::Nv12 {
        y,
        uv,
        width,
        height,
        y_stride,
        uv_stride,
    };
    encoder.encode(&input, out).map_err(|e| e.to_string())
}
