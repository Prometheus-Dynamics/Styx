//! Live discovery and fallback selection for hardware video encoders behind Lemnos's
//! `codec.block/1` contract (`a733-video` on Allwinner A733 `video-codec@1c10000`, `rkvenc` on
//! Rockchip VEPU541/VEPU540), with transparent fallback to software `styx-h264` or `styx-jpeg`.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use lemnos_contract_codec_block::{CodecBlock, MAX_STREAM_NAME};
use styx_codec_api::{CodecError, FourCc};
use styx_lemnos::{Client, DeviceEntry};

use crate::live::CODEC_TAG;

const FOURCC_AV01: FourCc = FourCc::new(*b"AV01");
const FOURCC_AV1F: FourCc = FourCc::new(*b"AV1F");
const FOURCC_VP90: FourCc = FourCc::new(*b"VP90");
const FOURCC_VP9F: FourCc = FourCc::new(*b"VP9F");

/// Known hardware video codec block families exposed via Lemnos `codec.block/1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HwBlockKind {
    /// Allwinner A733 Video Engine encoder (`video-codec@1c10000`, `a733-video` / `cedar-ve2`).
    A733Video,
    /// Allwinner Cedrus stateless V4L2 decoder (`sunxi-cedrus`, `video-codec@1c0e000`).
    SunxiCedrus,
    /// Rockchip VEPU541/VEPU540 H.264 encoder (`rk-mpp:rkvenc`).
    Rkvenc,
    /// Rockchip VEPU540 H.264 encoder (`vepu540`).
    RkVepu540,
    /// Rockchip VEPU580 H.264/HEVC encoder (`vepu580`).
    RkVepu580,
    /// Rockchip stateless AV1 decoder (`rkav1d` / `av1d`).
    RkAv1d,
    /// Rockchip stateless video decoder (`rkvdec` / `rkvdec2`).
    Rkvdec,
    /// Hantro stateless video decoder (`hantro-dec` / `hantro-vpu` decoder).
    HantroDec,
    /// Raspberry Pi HEVC stateless decoder (`rpi-hevc-dec`).
    RpiHevcDec,
    /// Kendryte K230 VPU (`k230-vpu` / `mvx` stateful V4L2 M2M codec).
    K230Vpu,
    /// Mainline V4L2 M2M H.264/codec block (`vepu121-enc` / `hantro-vpu`).
    V4l2M2m,
    /// Another `codec.block/1` device not recognized as one of the known blocks.
    Other,
}

impl fmt::Display for HwBlockKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::A733Video => f.write_str("a733-video"),
            Self::SunxiCedrus => f.write_str("sunxi-cedrus"),
            Self::Rkvenc => f.write_str("rkvenc"),
            Self::RkVepu540 => f.write_str("rk-vepu540"),
            Self::RkVepu580 => f.write_str("rk-vepu580"),
            Self::RkAv1d => f.write_str("rk-av1d"),
            Self::Rkvdec => f.write_str("rkvdec"),
            Self::HantroDec => f.write_str("hantro-dec"),
            Self::RpiHevcDec => f.write_str("rpi-hevc-dec"),
            Self::K230Vpu => f.write_str("k230-vpu"),
            Self::V4l2M2m => f.write_str("v4l2-m2m"),
            Self::Other => f.write_str("other"),
        }
    }
}

/// Classifies a Lemnos `codec.block/1` device by its name and driver string.
#[must_use]
pub fn classify_block(name: &str, driver: &str) -> HwBlockKind {
    let n = name.to_ascii_lowercase();
    let d = driver.to_ascii_lowercase();
    if d.contains("sunxi-cedrus")
        || d.contains("cedrus")
        || n.contains("sunxi-cedrus")
        || n.contains("cedrus")
        || n.contains("1c0e000")
    {
        HwBlockKind::SunxiCedrus
    } else if d.contains("a733-video")
        || d.contains("a733_video")
        || n.contains("a733-video")
        || n.contains("1c10000")
        || n.contains("video-codec")
        || n.contains("cedar-ve2")
    {
        HwBlockKind::A733Video
    } else if d.contains("vepu580") || n.contains("vepu580") {
        HwBlockKind::RkVepu580
    } else if d.contains("vepu540") || n.contains("vepu540") {
        HwBlockKind::RkVepu540
    } else if d.contains("rkvenc") || d.contains("rk-mpp") || n.contains("rkvenc") {
        HwBlockKind::Rkvenc
    } else if d.contains("rpi-hevc-dec")
        || d.contains("rpi_hevc_dec")
        || d.contains("rpivid")
        || n.contains("rpi-hevc-dec")
        || n.contains("rpivid")
    {
        HwBlockKind::RpiHevcDec
    } else if d.contains("rkav1d")
        || d.contains("av1d")
        || n.contains("rkav1d")
        || n.contains("av1d")
    {
        HwBlockKind::RkAv1d
    } else if d.contains("rkvdec") || n.contains("rkvdec") {
        HwBlockKind::Rkvdec
    } else if d.contains("k230-vpu")
        || d.contains("k230_vpu")
        || d.contains("mvx")
        || n.contains("k230-vpu")
        || n.contains("mvx")
    {
        HwBlockKind::K230Vpu
    } else if d.contains("vepu121") || n.contains("vepu121") {
        HwBlockKind::V4l2M2m
    } else if d.contains("hantro") || n.contains("hantro") {
        HwBlockKind::HantroDec
    } else {
        HwBlockKind::Other
    }
}

/// Metadata collected when probing a single Lemnos `codec.block/1` device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecBlockInfo {
    pub index: u32,
    pub name: String,
    pub driver: String,
    pub kind: HwBlockKind,
    /// Job stream name returned by `CodecBlock::job_stream`, when available.
    pub job_stream: Option<String>,
    /// Reason `job_stream` could not be queried or opened, when probing failed.
    pub probe_error: Option<String>,
}

/// Encoder backend chosen from discovered `codec.block/1` devices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncoderChoice {
    /// Dispatch H.264 IDR jobs to Rockchip `rkvenc` via `codec.block/1` (`crate::rkvenc::RkvencH264`).
    HwRkvenc(CodecBlockInfo),
    /// Dispatch H.264 encode jobs to Kendryte K230 VPU (`k230-vpu` / `mvx`) via `codec.block/1`.
    HwK230Vpu(CodecBlockInfo),
    /// Dispatch H.264 encode jobs to mainline V4L2 M2M (`vepu121-enc` / `hantro-vpu`) via `codec.block/1`.
    HwV4l2M2m(CodecBlockInfo),
    /// Allwinner A733 `a733-video` (`video-codec@1c10000`) detected; job builder is implemented in
    /// `crate::a733_ve`, and software `styx-h264` runs until `VE_AVC_VLE_LENGTH` read-back lands
    /// in Lemnos `kernel/rs/regjob_ve.rs`.
    HwA733Pending(CodecBlockInfo),
    /// Pure-Rust software H.264 encoder (`styx-h264`).
    SwH264,
    /// Pure-Rust NEON software JPEG encoder (`styx-jpeg`) fallback when H.264 is not selected.
    SwJpeg,
}

impl fmt::Display for EncoderChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HwRkvenc(b) => write!(f, "hw-rkvenc:{}", b.name),
            Self::HwK230Vpu(b) => write!(f, "hw-k230-vpu:{}", b.name),
            Self::HwV4l2M2m(b) => write!(f, "hw-v4l2-m2m:{}", b.name),
            Self::HwA733Pending(b) => write!(f, "hw-a733-pending:{}->sw-h264", b.name),
            Self::SwH264 => f.write_str("sw-h264"),
            Self::SwJpeg => f.write_str("sw-jpeg"),
        }
    }
}

/// Selects the preferred video encoder backend from probed `codec.block/1` devices.
#[must_use]
pub fn select_encoder(blocks: &[CodecBlockInfo]) -> EncoderChoice {
    if let Some(rk) = blocks.iter().find(|b| {
        matches!(
            b.kind,
            HwBlockKind::Rkvenc | HwBlockKind::RkVepu540 | HwBlockKind::RkVepu580
        ) && b.job_stream.is_some()
    }) {
        return EncoderChoice::HwRkvenc(rk.clone());
    }
    if let Some(k230) = blocks
        .iter()
        .find(|b| b.kind == HwBlockKind::K230Vpu && b.job_stream.is_some())
    {
        return EncoderChoice::HwK230Vpu(k230.clone());
    }
    if let Some(m2m) = blocks
        .iter()
        .find(|b| b.kind == HwBlockKind::V4l2M2m && b.job_stream.is_some())
    {
        return EncoderChoice::HwV4l2M2m(m2m.clone());
    }
    if let Some(a733) = blocks.iter().find(|b| b.kind == HwBlockKind::A733Video) {
        return EncoderChoice::HwA733Pending(a733.clone());
    }
    EncoderChoice::SwH264
}

/// Selects the preferred hardware video decoder block from probed `codec.block/1` devices.
#[must_use]
pub fn select_decoder(blocks: &[CodecBlockInfo]) -> Option<CodecBlockInfo> {
    blocks
        .iter()
        .find(|b| {
            matches!(
                b.kind,
                HwBlockKind::RpiHevcDec
                    | HwBlockKind::RkAv1d
                    | HwBlockKind::Rkvdec
                    | HwBlockKind::HantroDec
                    | HwBlockKind::SunxiCedrus
                    | HwBlockKind::K230Vpu
                    | HwBlockKind::V4l2M2m
                    | HwBlockKind::Other
            ) && b.job_stream.is_some()
        })
        .cloned()
}

/// Selects the preferred hardware video decoder block supporting `fourcc`, honoring codec-specific
/// block priority order. Returns `None` when no matching decoder with a `job_stream` is present.
#[must_use]
pub fn select_decoder_for(blocks: &[CodecBlockInfo], fourcc: FourCc) -> Option<CodecBlockInfo> {
    let preferred: &[HwBlockKind] = match fourcc {
        FourCc::H264 => &[
            HwBlockKind::Rkvdec,
            HwBlockKind::HantroDec,
            HwBlockKind::SunxiCedrus,
            HwBlockKind::K230Vpu,
            HwBlockKind::V4l2M2m,
            HwBlockKind::Other,
        ],
        FourCc::HEVC | FourCc::H265 => &[
            HwBlockKind::RpiHevcDec,
            HwBlockKind::Rkvdec,
            HwBlockKind::HantroDec,
            HwBlockKind::SunxiCedrus,
            HwBlockKind::K230Vpu,
            HwBlockKind::V4l2M2m,
            HwBlockKind::Other,
        ],
        FOURCC_AV01 | FOURCC_AV1F => &[
            HwBlockKind::RkAv1d,
            HwBlockKind::Rkvdec,
            HwBlockKind::HantroDec,
            HwBlockKind::K230Vpu,
        ],
        FOURCC_VP90 | FOURCC_VP9F => &[
            HwBlockKind::Rkvdec,
            HwBlockKind::HantroDec,
            HwBlockKind::SunxiCedrus,
            HwBlockKind::K230Vpu,
        ],
        FourCc::MJPG => &[
            HwBlockKind::V4l2M2m,
            HwBlockKind::K230Vpu,
            HwBlockKind::HantroDec,
        ],
        _ => return None,
    };
    for &kind in preferred {
        if let Some(found) = blocks
            .iter()
            .find(|b| b.kind == kind && b.job_stream.is_some())
        {
            return Some(found.clone());
        }
    }
    None
}

/// Probes a single `DeviceEntry` for its `codec.block/1` `job_stream` name.
#[must_use]
pub fn probe_device(client: &Client, entry: &DeviceEntry) -> CodecBlockInfo {
    let kind = classify_block(&entry.name, &entry.driver);
    let mut job_stream = None;
    let mut probe_error = None;
    match client.open::<dyn CodecBlock>(&entry.name) {
        Ok(mut block) => {
            let mut name = [0u8; MAX_STREAM_NAME];
            match block.job_stream(&mut name) {
                Ok(len) => match std::str::from_utf8(&name[..len]) {
                    Ok(s) if !s.is_empty() => job_stream = Some(s.to_owned()),
                    Ok(_) => probe_error = Some("empty job_stream name".to_owned()),
                    Err(_) => probe_error = Some("job_stream name is not UTF-8".to_owned()),
                },
                Err(e) => probe_error = Some(format!("job_stream: {e:?}")),
            }
        }
        Err(e) => probe_error = Some(format!("open: {e}")),
    }
    CodecBlockInfo {
        index: entry.index,
        name: entry.name.clone(),
        driver: entry.driver.clone(),
        kind,
        job_stream,
        probe_error,
    }
}

/// Discovers and probes all `codec.block/1` devices listed by `client`.
pub fn discover_blocks(client: &Client) -> Result<Vec<CodecBlockInfo>, CodecError> {
    let devices = client
        .list()
        .map_err(|e| CodecError::Unavailable(format!("lemnos list: {e}")))?;
    Ok(devices
        .iter()
        .filter(|d| d.tags.iter().any(|t| t == CODEC_TAG))
        .map(|d| probe_device(client, d))
        .collect())
}

/// Connects to the Lemnos daemon at `socket` with a short timeout and discovers `codec.block/1`
/// devices. Returns an error only when the daemon socket cannot be reached or listed.
pub fn discover_socket(socket: &Path) -> Result<Vec<CodecBlockInfo>, CodecError> {
    let client = Client::connect_within(socket, "styx-codec-probe", Duration::from_millis(500))
        .map_err(|e| CodecError::Unavailable(format!("lemnos connect {}: {e}", socket.display())))?;
    discover_blocks(&client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_a733_and_rkvenc_blocks() {
        assert_eq!(
            classify_block("video", "a733-video"),
            HwBlockKind::A733Video
        );
        assert_eq!(
            classify_block("video-codec@1c10000", "platform"),
            HwBlockKind::A733Video
        );
        assert_eq!(
            classify_block("cedrus0", "sunxi-cedrus"),
            HwBlockKind::SunxiCedrus
        );
        assert_eq!(
            classify_block("video-codec@1c0e000", "v4l2-stateless"),
            HwBlockKind::SunxiCedrus
        );
        assert_eq!(classify_block("venc", "rk-mpp:rkvenc"), HwBlockKind::Rkvenc);
        assert_eq!(classify_block("rkvenc0", "platform"), HwBlockKind::Rkvenc);
        assert_eq!(classify_block("vepu540", "platform"), HwBlockKind::RkVepu540);
        assert_eq!(classify_block("vepu580", "platform"), HwBlockKind::RkVepu580);
        assert_eq!(classify_block("av1d", "rkav1d"), HwBlockKind::RkAv1d);
        assert_eq!(classify_block("rkvdec0", "v4l2-stateless"), HwBlockKind::Rkvdec);
        assert_eq!(
            classify_block("hantro-dec", "hantro-vpu"),
            HwBlockKind::HantroDec
        );
        assert_eq!(
            classify_block("hevc-dec", "rpi-hevc-dec"),
            HwBlockKind::RpiHevcDec
        );
        assert_eq!(classify_block("mvx", "k230-vpu"), HwBlockKind::K230Vpu);
        assert_eq!(classify_block("vepu121-enc", "hantro-vpu"), HwBlockKind::V4l2M2m);
        assert_eq!(classify_block("vdec", "v4l2-stateless"), HwBlockKind::Other);
    }

    #[test]
    fn select_decoder_for_matches_fourcc_and_never_picks_encoders() {
        let mk = |index, name: &str, driver: &str| CodecBlockInfo {
            index,
            name: name.into(),
            driver: driver.into(),
            kind: classify_block(name, driver),
            job_stream: Some("jobs".into()),
            probe_error: None,
        };
        let a733_enc = mk(0, "video-codec@1c10000", "a733-video");
        let cedrus = mk(1, "video-codec@1c0e000", "sunxi-cedrus");
        let rpi_hevc = mk(2, "hevc-dec", "rpi-hevc-dec");
        let av1d = mk(3, "av1d", "rkav1d");
        let rkvdec = mk(4, "rkvdec", "rkvdec");
        let hantro = mk(5, "hantro-dec", "hantro-vpu");
        let vepu580 = mk(6, "vepu580", "vepu580");
        let blocks = [
            a733_enc.clone(),
            vepu580.clone(),
            cedrus.clone(),
            rpi_hevc.clone(),
            av1d.clone(),
            rkvdec.clone(),
            hantro.clone(),
        ];

        assert_eq!(select_encoder(&[cedrus.clone()]), EncoderChoice::SwH264);
        assert_eq!(select_decoder(&[a733_enc, vepu580]), None);
        assert_eq!(select_decoder_for(&blocks, FourCc::H264), Some(rkvdec));
        assert_eq!(select_decoder_for(&blocks, FourCc::HEVC), Some(rpi_hevc));
        assert_eq!(select_decoder_for(&blocks, FOURCC_AV01), Some(av1d));
        assert_eq!(
            select_decoder_for(&[cedrus.clone()], FourCc::H264),
            Some(cedrus.clone())
        );
        assert_eq!(select_decoder_for(&[cedrus], FOURCC_AV01), None);
        assert_eq!(
            select_decoder_for(&[hantro.clone()], FOURCC_VP90),
            Some(hantro)
        );
    }

    #[test]
    fn selects_rkvenc_then_k230_then_m2m_then_a733_pending_then_sw_h264() {
        assert_eq!(select_encoder(&[]), EncoderChoice::SwH264);

        let a733 = CodecBlockInfo {
            index: 1,
            name: "video-codec@1c10000".into(),
            driver: "a733-video".into(),
            kind: HwBlockKind::A733Video,
            job_stream: Some("jobs".into()),
            probe_error: None,
        };
        assert_eq!(
            select_encoder(std::slice::from_ref(&a733)),
            EncoderChoice::HwA733Pending(a733.clone())
        );

        let rk_no_stream = CodecBlockInfo {
            index: 2,
            name: "rkvenc".into(),
            driver: "rk-mpp:rkvenc".into(),
            kind: HwBlockKind::Rkvenc,
            job_stream: None,
            probe_error: Some("no stream".into()),
        };
        assert_eq!(
            select_encoder(&[rk_no_stream, a733.clone()]),
            EncoderChoice::HwA733Pending(a733.clone())
        );

        let rk_ready = CodecBlockInfo {
            index: 2,
            name: "rk-mpp:rkvenc".into(),
            driver: "rk-mpp:rkvenc".into(),
            kind: HwBlockKind::Rkvenc,
            job_stream: Some("jobs".into()),
            probe_error: None,
        };
        let k230_ready = CodecBlockInfo {
            index: 3,
            name: "mvx".into(),
            driver: "k230-vpu".into(),
            kind: HwBlockKind::K230Vpu,
            job_stream: Some("jobs".into()),
            probe_error: None,
        };
        let m2m_ready = CodecBlockInfo {
            index: 4,
            name: "vepu121-enc".into(),
            driver: "hantro-vpu".into(),
            kind: HwBlockKind::V4l2M2m,
            job_stream: Some("jobs".into()),
            probe_error: None,
        };
        assert_eq!(
            select_encoder(&[a733.clone(), m2m_ready.clone()]),
            EncoderChoice::HwV4l2M2m(m2m_ready.clone())
        );
        assert_eq!(
            select_encoder(&[a733.clone(), m2m_ready, k230_ready.clone()]),
            EncoderChoice::HwK230Vpu(k230_ready.clone())
        );
        assert_eq!(
            select_encoder(&[a733, k230_ready.clone(), rk_ready.clone()]),
            EncoderChoice::HwRkvenc(rk_ready)
        );
        assert_eq!(select_decoder(&[k230_ready.clone()]), Some(k230_ready));
    }
}
