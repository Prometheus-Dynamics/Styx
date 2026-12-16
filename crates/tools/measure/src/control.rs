//! The client of the service's control socket (`styx-service`'s line protocol): one request, its
//! answer lines up to the `ok` or `err` line. Read-only here: `list` only.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

/// How long a request may take before the client gives up.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Sends `request` and returns the answer lines, the last one `ok` or `err ...`.
pub fn ask(socket: &Path, request: &str) -> io::Result<Vec<String>> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    writeln!(stream, "{request}")?;
    let mut reader = BufReader::new(stream);
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the control socket closed before its answer ended",
            ));
        }
        let line = line.trim_end_matches(['\n', '\r']).to_string();
        let done = line == "ok" || line.starts_with("err ") || line == "err";
        lines.push(line);
        if done {
            return Ok(lines);
        }
    }
}

/// One `camera <id> key=value ...` line of the `list` answer, parsed for the fields the report
/// uses. `last_error` and any free text come last; the parse stops at its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraLine {
    pub raw: String,
    pub id: String,
    pairs: Vec<(String, String)>,
}

impl CameraLine {
    pub fn parse(line: &str) -> Option<Self> {
        let mut words = line.split_ascii_whitespace();
        if words.next()? != "camera" {
            return None;
        }
        let id = words.next()?.to_string();
        let mut pairs = Vec::new();
        for word in words {
            let Some((key, value)) = word.split_once('=') else {
                continue;
            };
            pairs.push((key.to_string(), value.to_string()));
        }
        Some(Self {
            raw: line.to_string(),
            id,
            pairs,
        })
    }

    /// The value of `key`, when the line has it (`-` is returned as it is written).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// The value of `key` as a number, when it is one.
    pub fn number(&self, key: &str) -> Option<u64> {
        self.get(key)?.parse().ok()
    }
}

/// The socket keys of a camera line: raw, then each processed output.
const SOCKET_KEYS: [&str; 3] = ["socket", "isp0_socket", "isp1_socket"];

/// The camera line of the `list` answer whose `socket=` (or a processed `isp0_socket=` /
/// `isp1_socket=`) is `socket`, if the service lists one: written the same, or else the same
/// file (device and inode) under another spelling: a relative path, a symlink, `/var/run` for
/// `/run`. Before the second, a socket spelled otherwise than the service's matched no camera and
/// every service field of the report was null, with no word why (3A proof 2, Q6).
pub fn camera_for_socket(lines: &[String], socket: &Path) -> Option<CameraLine> {
    let wanted = socket.display().to_string();
    let cams: Vec<CameraLine> = lines.iter().filter_map(|l| CameraLine::parse(l)).collect();
    if let Some(cam) = cams.iter().find(|cam| {
        SOCKET_KEYS
            .iter()
            .any(|key| cam.get(key) == Some(wanted.as_str()))
    }) {
        return Some(cam.clone());
    }
    let file = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    };
    let wanted = file(socket)?;
    cams.into_iter().find(|cam| {
        SOCKET_KEYS.iter().any(|key| {
            cam.get(key)
                .filter(|v| *v != "-")
                .and_then(|v| file(Path::new(v)))
                == Some(wanted)
        })
    })
}

/// Why no camera line was found for `socket`: the sockets the service does list.
pub fn unmatched(lines: &[String], socket: &Path) -> String {
    let listed: Vec<String> = lines
        .iter()
        .filter_map(|l| CameraLine::parse(l))
        .flat_map(|cam| {
            let id = cam.id.clone();
            SOCKET_KEYS
                .iter()
                .filter_map(|key| cam.get(key).filter(|v| *v != "-").map(str::to_string))
                .map(move |v| format!("{id}:{v}"))
                .collect::<Vec<_>>()
        })
        .collect();
    format!(
        "no camera of the service lists {} (by name or as the same file); its sockets: {}",
        socket.display(),
        if listed.is_empty() {
            "none".to_string()
        } else {
            listed.join(", ")
        }
    )
}

#[cfg(test)]
mod socket_tests {
    use super::camera_for_socket;
    use std::path::Path;

    #[test]
    fn a_processed_socket_finds_its_camera() {
        let lines = ["camera c0 state=streaming socket=/s/c0.sock isp0_socket=/s/c0.isp0.sock isp1_socket=- last_error=-".to_string()];
        assert!(camera_for_socket(&lines, Path::new("/s/c0.sock")).is_some());
        assert!(camera_for_socket(&lines, Path::new("/s/c0.isp0.sock")).is_some());
        assert!(camera_for_socket(&lines, Path::new("/s/c1.sock")).is_none());
    }

    #[test]
    fn a_socket_spelled_otherwise_finds_its_camera_as_the_same_file() {
        let dir = tempfile::tempdir().expect("a scratch dir");
        let real = dir.path().join("c0.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&real).expect("a socket");
        let link = dir.path().join("link.sock");
        std::os::unix::fs::symlink(&real, &link).expect("a symlink");
        let dotted = dir.path().join(".").join("c0.sock");
        let lines = [format!(
            "camera c0 state=streaming socket={} isp0_socket=- isp1_socket=- last_error=-",
            real.display()
        )];
        for spelled in [&link, &dotted] {
            let cam = camera_for_socket(&lines, spelled);
            assert_eq!(
                cam.map(|c| c.id),
                Some("c0".to_string()),
                "{}",
                spelled.display()
            );
        }
        let other = dir.path().join("c1.sock");
        let _other = std::os::unix::net::UnixListener::bind(&other).expect("a socket");
        assert!(camera_for_socket(&lines, &other).is_none());
        let why = super::unmatched(&lines, &other);
        assert!(
            why.contains(&other.display().to_string())
                && why.contains(&format!("c0:{}", real.display())),
            "{why}"
        );
    }
}
