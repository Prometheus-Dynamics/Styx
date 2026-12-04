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

/// Locates a compiled workspace `cdylib` (`lib<crate_stem>.so`) across standard Cargo target
/// layouts and Cargo 1.100's split `build/<pkg>/<hash>/out` layout.
pub fn find_cdylib(crate_stem: &str) -> Option<PathBuf> {
    let filename = format!(
        "{}{crate_stem}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let exe = std::env::current_exe().ok()?;
    // 1. Directly beside the test binary (standard Cargo `target/<profile>/deps/`).
    if let Some(parent) = exe.parent() {
        let direct = parent.join(&filename);
        if direct.exists() {
            return Some(direct);
        }
        if let Some(grandparent) = parent.parent() {
            let up = grandparent.join(&filename);
            if up.exists() {
                return Some(up);
            }
        }
    }
    // 2. Walk ancestors up to the profile directory (`target/debug` or `target/release`).
    for ancestor in exe.ancestors() {
        let candidate = ancestor.join(&filename);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

pub fn source_cdylib() -> PathBuf {
    find_cdylib("styx_daedalus_source").unwrap_or_else(|| {
        panic!(
            "libstyx_daedalus_source.so was not built beside {:?}",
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
        let mut lease = self
            .producer
            .begin(entry(id, self.width, self.height))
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
        self.producer.end(StreamEnd::Reconfigured);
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
