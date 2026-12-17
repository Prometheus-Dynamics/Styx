//! The listers over the real backends. Each one lists; none opens a camera for good.
//!
//! The V4L2 lister lists from `styx_v4l2::probe` (sysfs, no open). Virtual nodes stay unopened.
//! Each physical `videoN` node is fully probed once: a node that is not a capture node is dropped.

use styx_lemnos::{Client, FRAMES_TAG, SENSOR_TAG};

use crate::listing::{
    Anchor, Backend, LibcameraLister, ListError, Listed, NativeLister, V4l2Lister,
};

#[derive(Debug)]
/// The native backend over a Lemnos client: every camera chain (`camera.sensor/1`) and every
/// `camera.frames/1` device.
pub struct Lemnos<'a> {
    pub client: &'a Client,
}

impl NativeLister for Lemnos<'_> {
    fn list_native(&self) -> Result<Vec<Listed>, ListError> {
        let devices = self
            .client
            .list()
            .map_err(|e| ListError::new(Backend::Native, e.to_string()))?;
        let mut out: Vec<Listed> = styx_native::cameras(&devices)
            .cameras
            .iter()
            .map(|camera| Listed {
                key: camera.name().to_string(),
                anchors: vec![Anchor::Lemnos(camera.name().to_string())],
                virtual_node: false,
            })
            .collect();
        out.extend(
            devices
                .iter()
                .filter(|d| d.tags.iter().any(|t| t == FRAMES_TAG))
                .filter(|d| !d.tags.iter().any(|t| t == SENSOR_TAG))
                .map(|d| Listed {
                    key: d.name.clone(),
                    anchors: vec![Anchor::Lemnos(d.name.clone())],
                    virtual_node: false,
                }),
        );
        Ok(out)
    }
}

/// libcamera's cameras. No cameras (not an error) when libcamera is not available.
#[derive(Debug)]
pub struct Libcamera;

impl LibcameraLister for Libcamera {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        #[cfg(feature = "libcamera")]
        match styx_libcamera::list_cameras() {
            Ok(cameras) => Ok(cameras
                .into_iter()
                .map(|c| Listed {
                    anchors: vec![Anchor::Libcamera(c.id.clone())],
                    key: c.id,
                    virtual_node: false,
                })
                .collect()),
            Err(styx_libcamera::Error::Unavailable(_)) => Ok(Vec::new()),
            Err(e) => Err(ListError::new(Backend::Libcamera, e.to_string())),
        }
        #[cfg(not(feature = "libcamera"))]
        Ok(Vec::new())
    }
}

/// Drivers of SoC CSI receivers, ISPs and hardware codecs that expose V4L2 nodes for a
/// media-controller pipeline or Lemnos rather than standalone V4L2 cameras. Skipped from sysfs
/// before opening the node so enabling `v4l2` alongside `native` never touches them.
#[must_use]
pub fn is_pipeline_driver(driver: &str) -> bool {
    matches!(
        driver,
        "rp1-cfe"
            | "pispbe"
            | "rpi-hevc-dec"
            | "bcm2835-isp"
            | "bcm2835-codec"
            | "unicam"
            | "bcm2835-unicam"
            | "rkisp"
            | "rkisp1"
            | "rkcif"
            | "rkvdec"
            | "rkvenc"
            | "hantro-vpu"
            | "rockchip-vpu"
            | "cedrus"
            | "v4l2-mem2mem"
            | "vicodec"
    )
}

/// The V4L2 capture nodes. Virtual nodes are listed from sysfs and never opened. Known SoC
/// CSI/ISP/codec pipeline nodes are skipped from sysfs without opening. Each other `videoN` node
/// is fully probed once, to learn whether it is a capture node (sysfs does not say).
#[derive(Debug)]
pub struct Probe;

impl V4l2Lister for Probe {
    #[cfg(not(feature = "v4l2"))]
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }

    #[cfg(feature = "v4l2")]
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        let mut out = Vec::new();
        for node in styx_v4l2::probe().nodes {
            // Camera capture nodes are `videoN`; radio, vbi and touch nodes are not listed here.
            let is_video = node
                .path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("video"));
            if !is_video {
                continue;
            }
            if node.driver.as_deref().is_some_and(is_pipeline_driver) {
                continue;
            }
            if node.virtual_node {
                let mut anchors = vec![Anchor::VideoNode(node.path.clone())];
                if let Some(sysfs) = node.device_path.clone() {
                    anchors.push(Anchor::Sysfs(sysfs));
                }
                out.push(Listed {
                    key: node.path.display().to_string(),
                    anchors,
                    virtual_node: true,
                });
                continue;
            }
            let Ok(Some(device)) = styx_v4l2::probe_node(&node.path) else {
                continue;
            };
            if is_pipeline_driver(&device.driver) {
                continue;
            }
            let mut anchors = vec![Anchor::VideoNode(device.path.clone())];
            if let Some(sysfs) = node.device_path.clone() {
                anchors.push(Anchor::Sysfs(sysfs));
            }
            if let Some(port) = device.bus_info.strip_prefix("usb-") {
                anchors.push(Anchor::Usb {
                    port: port.to_string(),
                    ids: None,
                });
            }
            out.push(Listed {
                key: device.path.display().to_string(),
                anchors,
                virtual_node: false,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::is_pipeline_driver;

    #[test]
    fn pipeline_driver_filter_skips_soc_csi_isp_and_codecs_but_keeps_uvc() {
        for driver in [
            "rp1-cfe",
            "pispbe",
            "rpi-hevc-dec",
            "rkisp1",
            "v4l2-mem2mem",
        ] {
            assert!(is_pipeline_driver(driver), "should skip {driver}");
        }
        for driver in ["uvcvideo", "gspca_main", "vivid", "v4l2loopback"] {
            assert!(!is_pipeline_driver(driver), "should keep {driver}");
        }
    }
}
