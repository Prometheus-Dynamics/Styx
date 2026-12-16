//! Shared test helpers: locating the compiled `cdylib` plugins and running `styx_socket`
//! frame producers for single and paired (`isp0` + `isp1`) streams.

#![allow(dead_code)]

use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use styx_controls::FrameMetadata;
use styx_format::{FourCc, MediaFormat, Resolution};
use styx_frame::{FrameEntry, packed_layouts};
use styx_socket::{Limits, Producer, ProducerConfig, StreamEnd};

pub const W0: u32 = 64;
pub const H0: u32 = 32;
pub const PAYLOAD0: usize = (W0 * H0) as usize;

pub const W1: u32 = 32;
pub const H1: u32 = 16;
pub const PAYLOAD1: usize = (W1 * H1) as usize;

pub fn entry(id: u64, w: u32, h: u32) -> FrameEntry {
    let format = MediaFormat::with_defaults(
        FourCc::GREY,
        Resolution::new(w, h).expect("non-zero resolution"),
    );
    let layouts = packed_layouts(FourCc::GREY, w, h, None, None).expect("packed layouts");
    FrameEntry::new(
        id,
        id.saturating_mul(16_666_667) + 1_000_000,
        format,
        layouts,
    )
}

/// Where cargo put a workspace plugin library: one finder for every test that loads one.
#[path = "../../../daedalus/tests/support/cdylib.rs"]
mod cdylib;

/// A compiled workspace `cdylib` (`lib<crate_stem>.so`), or `None` when it was not built.
pub fn find_cdylib(crate_stem: &str) -> Option<PathBuf> {
    cdylib::find(crate_stem)
}

pub fn source_cdylib() -> PathBuf {
    find_cdylib("styx_daedalus_source").unwrap_or_else(|| {
        panic!(
            "libstyx_daedalus_source.so was not built: none in the target folder of {:?}",
            std::env::current_exe().ok()
        )
    })
}

pub struct TestRing {
    pub path: PathBuf,
    listener: UnixListener,
    pub producer: Producer,
    width: u32,
    height: u32,
}

impl TestRing {
    pub fn bind(path: PathBuf, width: u32, height: u32, buffers: usize) -> Self {
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).expect("bind ring socket");
        listener.set_nonblocking(true).expect("nonblocking");
        let producer = Producer::new(ProducerConfig {
            payload: (width * height) as usize,
            buffers,
            history: 16,
        })
        .expect("producer");
        Self {
            path,
            listener,
            producer,
            width,
            height,
        }
    }

    /// Accepts any pending client connection on the listener.
    pub fn accept_pending(&mut self) -> bool {
        let mut accepted = false;
        while let Ok((stream, _)) = self.listener.accept() {
            self.producer
                .accept(
                    stream,
                    Limits {
                        max_held: 4,
                        max_hold: None,
                    },
                )
                .expect("handshake");
            accepted = true;
        }
        accepted
    }

    /// Publishes one frame filled with `fill_byte` and optional metadata.
    pub fn publish(&mut self, id: u64, fill_byte: u8, exposure_us: u32) {
        self.publish_at(
            id,
            id.saturating_mul(16_666_667) + 1_000_000,
            fill_byte,
            exposure_us,
        );
    }

    /// Publishes one frame with an explicit `CLOCK_MONOTONIC` timestamp in nanoseconds.
    pub fn publish_at(&mut self, id: u64, timestamp_ns: u64, fill_byte: u8, exposure_us: u32) {
        let format = MediaFormat::with_defaults(
            FourCc::GREY,
            Resolution::new(self.width, self.height).expect("non-zero resolution"),
        );
        let layouts = packed_layouts(FourCc::GREY, self.width, self.height, None, None)
            .expect("packed layouts");
        let mut lease = self
            .producer
            .begin(FrameEntry::new(id, timestamp_ns, format, layouts))
            .expect("buffer free");
        lease.write().expect("sole owner").bytes().fill(fill_byte);
        let meta = FrameMetadata {
            exposure_us,
            ..Default::default()
        };
        let mut blob = [0u8; 512];
        let len = meta.to_bytes(&mut blob);
        self.producer
            .publish_with(lease, &blob[..len])
            .expect("publish");
    }

    pub fn rebind_same_path(&mut self) {
        self.rebind_with_end(StreamEnd::Reconfigured);
    }

    pub fn rebind_with_end(&mut self, end: StreamEnd) {
        self.producer.end(end);
        let _ = std::fs::remove_file(&self.path);
        let listener = UnixListener::bind(&self.path).expect("rebind ring socket");
        listener.set_nonblocking(true).expect("nonblocking");
        self.listener = listener;
        self.producer = Producer::new(ProducerConfig {
            payload: (self.width * self.height) as usize,
            buffers: 8,
            history: 16,
        })
        .expect("new producer");
    }
}

pub fn json_escape(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

/// Formats the `"consts"` JSON object for a `styx.source` node's `config: SourceConfig` input.
pub fn source_consts_json(
    sock0: &Path,
    sock1: Option<&Path>,
    latest: bool,
    wait_ms: u64,
) -> String {
    let mut fields = vec![
        format!(
            r#"{{"name": "socket", "value": {{"type": "str", "value": "{}"}}}}"#,
            json_escape(sock0)
        ),
        format!(r#"{{"name": "latest", "value": {{"type": "bool", "value": {latest}}}}}"#),
        format!(r#"{{"name": "wait_ms", "value": {{"type": "int", "value": {wait_ms}}}}}"#),
    ];
    if let Some(s1) = sock1 {
        fields.push(format!(
            r#"{{"name": "second_socket", "value": {{"type": "str", "value": "{}"}}}}"#,
            json_escape(s1)
        ));
    }
    format!(
        r#"{{"config": {{"type": "struct", "value": [{}]}}}}"#,
        fields.join(", ")
    )
}

/// Formats the `"consts"` JSON object for a `styx.stereo_source` node's `config` input.
pub fn stereo_source_consts_json(
    left: &Path,
    right: &Path,
    max_skew_ns: u64,
    latest: bool,
    wait_ms: u64,
    history: u64,
) -> String {
    let fields = [
        format!(
            r#"{{"name": "left_socket", "value": {{"type": "str", "value": "{}"}}}}"#,
            json_escape(left)
        ),
        format!(
            r#"{{"name": "right_socket", "value": {{"type": "str", "value": "{}"}}}}"#,
            json_escape(right)
        ),
        format!(r#"{{"name": "max_skew_ns", "value": {{"type": "int", "value": {max_skew_ns}}}}}"#),
        format!(r#"{{"name": "latest", "value": {{"type": "bool", "value": {latest}}}}}"#),
        format!(r#"{{"name": "wait_ms", "value": {{"type": "int", "value": {wait_ms}}}}}"#),
        format!(r#"{{"name": "history", "value": {{"type": "int", "value": {history}}}}}"#),
    ];
    format!(
        r#"{{"config": {{"type": "struct", "value": [{}]}}}}"#,
        fields.join(", ")
    )
}

/// Formats the `"consts"` JSON object for a `styx.mjpeg_source` node's `config` input.
pub fn mjpeg_source_consts_json(
    url: &str,
    output_format: &str,
    latest: bool,
    wait_ms: u64,
) -> String {
    let escaped = url.replace('\\', "\\\\").replace('"', "\\\"");
    let fields = [
        format!(r#"{{"name": "url", "value": {{"type": "str", "value": "{escaped}"}}}}"#),
        format!(
            r#"{{"name": "output_format", "value": {{"type": "str", "value": "{output_format}"}}}}"#
        ),
        format!(r#"{{"name": "latest", "value": {{"type": "bool", "value": {latest}}}}}"#),
        format!(r#"{{"name": "wait_ms", "value": {{"type": "int", "value": {wait_ms}}}}}"#),
    ];
    format!(
        r#"{{"config": {{"type": "struct", "value": [{}]}}}}"#,
        fields.join(", ")
    )
}
