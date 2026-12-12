//! MJPEG decode as a consumer: `styx-measure decode` decodes JPEG files on one core and says what
//! one decode costs; `styx-measure read --decode zune` decodes every frame of an MJPEG camera (here
//! a folder of JPEG images served by the service in this process) and reports the decodes beside
//! the frames.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use styx_jpeg::{ColorLayout, JpegEncoder, RgbInput};
use styx_select::listing::{LibcameraLister, ListError, Listed, NativeLister, V4l2Lister};
use styx_service::{Config, Deps, Discard, Listers, Service, camera_socket};

const W: usize = 160;
const H: usize = 96;
const CAM: &str = "mjpeg";

#[derive(Debug)]
struct Nothing;

impl NativeLister for Nothing {
    fn list_native(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl LibcameraLister for Nothing {
    fn list_libcamera(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

impl V4l2Lister for Nothing {
    fn list_v4l2(&self) -> Result<Vec<Listed>, ListError> {
        Ok(Vec::new())
    }
}

/// Writes `count` real JPEGs of `W` x `H` (a moving gradient) into `folder`.
fn write_jpegs(folder: &Path, count: usize) {
    let mut encoder = JpegEncoder::new(85);
    let mut out = Vec::new();
    for n in 0..count {
        let pixels: Vec<u8> = (0..W * H)
            .flat_map(|i| {
                let (x, y) = (i % W, i / W);
                [(x * 255 / W) as u8, (y * 255 / H) as u8, (n * 40) as u8]
            })
            .collect();
        let input = RgbInput {
            pixels: &pixels,
            layout: ColorLayout::Rgb24,
            width: W,
            height: H,
            stride: W * 3,
        };
        encoder.encode_rgb(&input, &mut out).expect("encode");
        std::fs::write(folder.join(format!("{n:03}.jpg")), &out).expect("write");
    }
}

fn run_measure(args: &[&str]) -> (String, String, bool) {
    let out = Command::new(env!("CARGO_BIN_EXE_styx-measure"))
        .args(args)
        .output()
        .expect("run styx-measure");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

#[test]
fn the_decode_bench_decodes_every_image_each_round_and_a_broken_one_fails() {
    let dir = tempfile::tempdir().expect("dir");
    write_jpegs(dir.path(), 4);
    let folder = dir.path().to_str().expect("path");
    let (out, err, ok) = run_measure(&["decode", folder, "--rounds", "5"]);
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("decoder mjpeg-zune"), "{out}");
    assert!(out.contains(&format!("images 4 of {W}x{H}")), "{out}");
    assert!(out.contains("decodes 20 (0 errors)"), "{out}");
    assert!(out.contains("CPU per decode"), "{out}");

    std::fs::write(
        dir.path().join("999.jpg"),
        b"\xFF\xD8\xFF\xC0\x00\x0B\x08\x00\x60\x00\xA0\x01\x01\x11\x00 cut",
    )
    .expect("write");
    let (out, err, ok) = run_measure(&["decode", folder, "--rounds", "1"]);
    assert!(!ok, "a broken image fails the run: {out}\n{err}");
    assert!(out.contains("decodes 4 (1 errors)"), "{out}");
}

#[test]
fn a_reader_decodes_every_frame_of_an_mjpeg_camera() {
    let dir = tempfile::tempdir().expect("dir");
    let images = dir.path().join("jpegs");
    std::fs::create_dir(&images).expect("folder");
    write_jpegs(&images, 6);
    let text = format!(
        "socket_dir = \"{}\"\nscan_ms = 100\n[camera.{CAM}]\nreplay = \"{}\"\n\
         replay_repeat = true\nfps_milli = 60000\n",
        dir.path().display(),
        images.display()
    );
    let deps = Deps {
        clock: Arc::new(styx_native_run::SystemClock::default()),
        listers: Listers {
            native: Arc::new(Nothing),
            libcamera: Arc::new(Nothing),
            v4l2: Arc::new(Nothing),
        },
        outlets: Arc::new(Discard),
    };
    let service = Service::start(Config::parse(&text).expect("config"), deps).expect("start");
    let socket = camera_socket(dir.path(), CAM);
    crate::support::wait_until("the camera's socket", Duration::from_secs(20), || {
        socket.exists()
    });
    let report = dir.path().join("r.json");
    let (out, err, ok) = run_measure(&[
        "read",
        "--socket",
        socket.to_str().expect("path"),
        "--frames",
        "30",
        "--decode",
        "zune",
        "--report",
        report.to_str().expect("path"),
    ]);
    service.shutdown();
    assert!(ok, "{out}\n{err}");
    assert!(out.contains("decode time min/median/p99/max (ns)"), "{out}");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report).expect("report")).expect("json");
    let decode = &json["decode"];
    assert_eq!(decode["output"], "RG24 by mjpeg-zune", "{decode}");
    assert_eq!(decode["width"], W as u64, "{decode}");
    assert_eq!(decode["height"], H as u64, "{decode}");
    assert_eq!(decode["errors"], 0, "{decode}");
    assert_eq!(
        decode["frames"], 30,
        "every frame read is decoded: {decode}"
    );
    assert_eq!(json["isp"], serde_json::Value::Null);
}
