//! Background HTTP/1.1 MJPEG stream reader and `zune-jpeg` decoder into pooled `styx:frame`
//! handles, powering `styx.mjpeg_source`.
//!
//! Uses only `std::net::TcpStream` (no async runtime) so `libstyx_daedalus_source.so` stays small
//! and `step()` never blocks on DNS, TCP connect, or HTTP reads.

use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use styx_daedalus::StyxFrame;
use styx_format::{ColorRange, ColorSpace as StyxColorSpace, FourCc, MediaFormat, Resolution};
use styx_frame::{BufferSize, FrameEntry, FramePool, packed_layouts};
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace as ZuneColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

/// Initial reconnect delay when the HTTP server is unreachable or drops the connection.
const RETRY_FIRST: Duration = Duration::from_millis(250);
/// Maximum reconnect delay (Styx failure rule: never give up, capped at 5 to 10 s).
const RETRY_CAP: Duration = Duration::from_secs(5);
/// TCP connect timeout per resolved address.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Socket read timeout so thread shutdown is observed promptly without hanging.
const READ_TIMEOUT: Duration = Duration::from_millis(250);
/// Socket write timeout for the HTTP GET request.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Consecutive silent duration before reconnecting a half-open HTTP stream.
const STALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Guard against runaway HTTP response or multipart headers.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Guard against corrupt/unbounded JPEG frames.
const MAX_JPEG_BYTES: usize = 4 * 1024 * 1024;
/// Largest accepted decoded dimension on either axis.
const MAX_DIM: usize = 4096;
/// Pooled host buffers per resolution (3 queued max + 1 free for active decode).
const POOL_BUFFERS: usize = 4;
const MAX_QUEUED: usize = POOL_BUFFERS - 1;

/// Output pixel format decoded from incoming MJPEG frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    Grey,
    Rgb24,
}

impl OutputFormat {
    pub(crate) fn parse(text: &str) -> Result<Self, &'static str> {
        let trimmed = text.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("grey")
            || trimmed.eq_ignore_ascii_case("gray")
            || trimmed.eq_ignore_ascii_case("luma")
            || trimmed.eq_ignore_ascii_case("y8")
        {
            Ok(Self::Grey)
        } else if trimmed.eq_ignore_ascii_case("rgb24")
            || trimmed.eq_ignore_ascii_case("rgb")
            || trimmed.eq_ignore_ascii_case("rg24")
        {
            Ok(Self::Rgb24)
        } else {
            Err("styx.mjpeg_source: output_format must be \"grey\" or \"rgb24\"")
        }
    }

    const fn fourcc(self) -> FourCc {
        match self {
            Self::Grey => FourCc::GREY,
            Self::Rgb24 => FourCc::RG24,
        }
    }

    const fn zune_colorspace(self) -> ZuneColorSpace {
        match self {
            Self::Grey => ZuneColorSpace::Luma,
            Self::Rgb24 => ZuneColorSpace::RGB,
        }
    }
}

/// Parsed plain HTTP/1.1 endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HttpUrl {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) authority: String,
    pub(crate) path: String,
}

impl HttpUrl {
    pub(crate) fn parse(raw: &str) -> Result<Self, &'static str> {
        let trimmed = raw.trim();
        let Some(rest) = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("HTTP://"))
        else {
            return Err("styx.mjpeg_source: url must start with http://");
        };
        if rest.is_empty() {
            return Err("styx.mjpeg_source: url host is empty");
        }
        let (authority, path) = match rest.find(['/', '?']) {
            Some(idx) => {
                let (a, p) = rest.split_at(idx);
                if p.starts_with('?') {
                    (a, format!("/{p}"))
                } else {
                    (a, p.to_string())
                }
            }
            None => (rest, "/".to_string()),
        };
        if authority.is_empty() {
            return Err("styx.mjpeg_source: url host is empty");
        }
        let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                return Err("styx.mjpeg_source: invalid IPv6 host in url");
            };
            let host = &after_open[..close];
            let tail = &after_open[close + 1..];
            let port = if tail.is_empty() {
                80
            } else if let Some(port_str) = tail.strip_prefix(':') {
                port_str
                    .parse::<u16>()
                    .map_err(|_| "styx.mjpeg_source: invalid port in url")?
            } else {
                return Err("styx.mjpeg_source: invalid authority in url");
            };
            (host, port)
        } else if let Some((h, port_str)) = authority.rsplit_once(':') {
            let port = port_str
                .parse::<u16>()
                .map_err(|_| "styx.mjpeg_source: invalid port in url")?;
            (h, port)
        } else {
            (authority, 80)
        };
        if host.is_empty() || host.contains(char::is_whitespace) {
            return Err("styx.mjpeg_source: invalid host in url");
        }
        Ok(Self {
            host: host.to_string(),
            port,
            authority: authority.to_string(),
            path,
        })
    }
}

struct QueueState {
    frames: VecDeque<StyxFrame>,
    dropped: u64,
    decode_errors: u64,
    reconnects: u64,
}

struct Shared {
    state: Mutex<QueueState>,
    wake: Condvar,
    stop: AtomicBool,
}

/// Snapshot of counters returned alongside each pop from [`MjpegClient`].
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MjpegStats {
    pub(crate) dropped: u64,
    pub(crate) decode_errors: u64,
    pub(crate) reconnects: u64,
}

/// Live background HTTP MJPEG reader and decoder. Dropping it stops and joins the worker thread.
pub(crate) struct MjpegClient {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for MjpegClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MjpegClient")
            .field("running", &self.worker.is_some())
            .finish_non_exhaustive()
    }
}

impl MjpegClient {
    pub(crate) fn start(url: HttpUrl, format: OutputFormat) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(QueueState {
                frames: VecDeque::with_capacity(POOL_BUFFERS),
                dropped: 0,
                decode_errors: 0,
                reconnects: 0,
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("styx-mjpeg".into())
            .spawn(move || run_worker(url, format, worker_shared))
            .ok();
        Self { shared, worker }
    }

    /// Takes the newest (`latest = true`) or next FIFO (`latest = false`) decoded frame,
    /// waiting up to `wait_ms` on the condition variable when no frame is ready yet.
    pub(crate) fn pop(&self, latest: bool, wait_ms: u64) -> (Option<StyxFrame>, MjpegStats) {
        let mut guard = self
            .shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.frames.is_empty() && wait_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            while guard.frames.is_empty() && !self.shared.stop.load(Ordering::Acquire) {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (next, res) = self
                    .shared
                    .wake
                    .wait_timeout(guard, rem)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next;
                if res.timed_out() {
                    break;
                }
            }
        }
        let frame = if latest {
            let mut newest = None;
            while let Some(f) = guard.frames.pop_front() {
                if newest.replace(f).is_some() {
                    guard.dropped += 1;
                }
            }
            newest
        } else {
            guard.frames.pop_front()
        };
        let stats = MjpegStats {
            dropped: guard.dropped,
            decode_errors: guard.decode_errors,
            reconnects: guard.reconnects,
        };
        (frame, stats)
    }
}

impl Drop for MjpegClient {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake.notify_all();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct DecoderPool {
    format: OutputFormat,
    pool: Option<(FramePool<()>, BufferSize, u32, u32)>,
    next_id: u64,
}

impl DecoderPool {
    fn new(format: OutputFormat) -> Self {
        Self {
            format,
            pool: None,
            next_id: 1,
        }
    }

    fn decode_frame(&mut self, jpeg: &[u8], shared: &Shared) {
        let Some(jpeg) = trim_jpeg_markers(jpeg) else {
            record_decode_error(shared);
            return;
        };
        let options =
            DecoderOptions::default().jpeg_set_out_colorspace(self.format.zune_colorspace());
        let mut dec = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
        if dec.decode_headers().is_err() {
            record_decode_error(shared);
            return;
        }
        let Some((w, h)) = dec.dimensions() else {
            record_decode_error(shared);
            return;
        };
        if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
            record_decode_error(shared);
            return;
        }
        let (w32, h32) = (w as u32, h as u32);
        let code = self.format.fourcc();
        let Ok(layouts) = packed_layouts(code, w32, h32, None, None) else {
            record_decode_error(shared);
            return;
        };
        let Some(span) = layouts.span() else {
            record_decode_error(shared);
            return;
        };
        if dec.output_buffer_size() != Some(span) {
            record_decode_error(shared);
            return;
        }

        let need_new_pool = match &self.pool {
            Some((_, _, pw, ph)) => *pw != w32 || *ph != h32,
            None => true,
        };
        if need_new_pool {
            let size = BufferSize::new(span, 0);
            let Ok(pool) = FramePool::host(POOL_BUFFERS, size) else {
                record_decode_error(shared);
                return;
            };
            self.pool = Some((pool, size, w32, h32));
        }

        let (pool, size, _, _) = self.pool.as_ref().expect("pool initialized above");
        let Some(res) = Resolution::new(w32, h32) else {
            record_decode_error(shared);
            return;
        };
        let media = MediaFormat::new(code, res, StyxColorSpace::Srgb, ColorRange::Full);
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let ts = styx_socket::clock_ns();
        let entry = FrameEntry::new(id, ts, media, layouts);

        // Evict any excess queued frames before acquiring from the pool so a full queue drops the
        // oldest queued frame instead of starving `pool.acquire` and dropping this newest frame.
        // Pop them all under one lock and drop outside the lock to release buffers without holding it.
        let mut evicted_batch = [const { None }; POOL_BUFFERS];
        let mut evicted_count = 0usize;
        {
            let mut state = shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while state.frames.len() >= MAX_QUEUED && evicted_count < POOL_BUFFERS {
                if let Some(old) = state.frames.pop_front() {
                    state.dropped += 1;
                    evicted_batch[evicted_count] = Some(old);
                    evicted_count += 1;
                } else {
                    break;
                }
            }
        }
        drop(evicted_batch);

        let mut lease = match pool.acquire(entry) {
            Ok(lease) => lease,
            Err(_) => {
                // If downstream consumers hold buffers, try evicting one more queued frame to free
                // a buffer for this newest frame before dropping it.
                let evicted = {
                    let mut state = shared
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let old = state.frames.pop_front();
                    if old.is_some() {
                        state.dropped += 1;
                    }
                    old
                };
                if let Some(old) = evicted {
                    drop(old);
                }
                let Ok(lease) = pool.acquire(entry) else {
                    let mut state = shared
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.dropped += 1;
                    return;
                };
                lease
            }
        };
        let decoded_ok = lease
            .write()
            .and_then(|mut wr| wr.plane(0).map(|p| dec.decode_into(p.data).is_ok()))
            .unwrap_or(false);
        if !decoded_ok {
            record_decode_error(shared);
            return;
        }
        let Some(frame) = StyxFrame::from_lease(lease, *size) else {
            record_decode_error(shared);
            return;
        };

        let mut state = shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.frames.len() >= MAX_QUEUED {
            state.frames.pop_front();
            state.dropped += 1;
        }
        state.frames.push_back(frame);
        drop(state);
        shared.wake.notify_one();
    }
}

fn record_decode_error(shared: &Shared) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.decode_errors += 1;
}

fn record_reconnect(shared: &Shared) {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.reconnects += 1;
}

fn sleep_stop(shared: &Shared, duration: Duration) {
    let deadline = Instant::now() + duration;
    let mut guard = shared
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while !shared.stop.load(Ordering::Acquire) {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if rem.is_zero() {
            break;
        }
        let (next, res) = shared
            .wake
            .wait_timeout(guard, rem)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard = next;
        if res.timed_out() {
            break;
        }
    }
}

enum StreamOutcome {
    /// Clean single-frame snapshot response; reconnect immediately for the next snapshot.
    SnapshotDelivered,
    /// Disconnected, errored, or stalled; reconnect with capped backoff.
    Reconnect { had_frames: bool },
}

fn run_worker(url: HttpUrl, format: OutputFormat, shared: Arc<Shared>) {
    let mut decoder = DecoderPool::new(format);
    let mut jpeg_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut delay = RETRY_FIRST;

    while !shared.stop.load(Ordering::Acquire) {
        match stream_once(&url, &mut decoder, &mut jpeg_buf, &shared) {
            StreamOutcome::SnapshotDelivered => {
                delay = RETRY_FIRST;
            }
            StreamOutcome::Reconnect { had_frames } => {
                if shared.stop.load(Ordering::Acquire) {
                    break;
                }
                if had_frames {
                    delay = RETRY_FIRST;
                }
                // Every retry counts, a server never reached included: the backoff stays visible.
                record_reconnect(&shared);
                sleep_stop(&shared, delay);
                delay = (delay * 2).min(RETRY_CAP);
            }
        }
    }
}

fn connect_http(url: &HttpUrl, stop: &AtomicBool) -> Option<TcpStream> {
    let addrs = (url.host.as_str(), url.port).to_socket_addrs().ok()?;
    for addr in addrs {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        if let Ok(stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
            let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
            let _ = stream.set_nodelay(true);
            return Some(stream);
        }
    }
    None
}

enum ResponseKind {
    Multipart(Vec<u8>),
    SingleJpeg(Option<usize>),
    RawStream,
}

fn stream_once(
    url: &HttpUrl,
    decoder: &mut DecoderPool,
    jpeg_buf: &mut Vec<u8>,
    shared: &Shared,
) -> StreamOutcome {
    let Some(mut stream) = connect_http(url, &shared.stop) else {
        return StreamOutcome::Reconnect { had_frames: false };
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: styx-mjpeg-source/1\r\nAccept: multipart/x-mixed-replace, image/jpeg, */*\r\nConnection: close\r\n\r\n",
        url.path, url.authority
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return StreamOutcome::Reconnect { had_frames: false };
    }
    let mut reader = BufReader::with_capacity(32 * 1024, stream);
    let Some(kind) = read_http_response_headers(&mut reader, &shared.stop) else {
        return StreamOutcome::Reconnect { had_frames: false };
    };

    match kind {
        ResponseKind::Multipart(delim) => {
            let had_frames = read_multipart(&mut reader, &delim, jpeg_buf, decoder, shared);
            StreamOutcome::Reconnect { had_frames }
        }
        ResponseKind::SingleJpeg(content_len) => {
            jpeg_buf.clear();
            let ok = match content_len {
                Some(len) if len <= MAX_JPEG_BYTES => {
                    read_exact_checked(&mut reader, len, jpeg_buf, &shared.stop)
                }
                Some(_) => false,
                None => read_to_eof_checked(&mut reader, jpeg_buf, &shared.stop),
            };
            if ok && !jpeg_buf.is_empty() {
                decoder.decode_frame(jpeg_buf, shared);
                StreamOutcome::SnapshotDelivered
            } else {
                StreamOutcome::Reconnect { had_frames: false }
            }
        }
        ResponseKind::RawStream => {
            let had_frames = read_raw_mjpeg(&mut reader, jpeg_buf, decoder, shared);
            StreamOutcome::Reconnect { had_frames }
        }
    }
}

/// Reads a single `\n`-terminated line respecting `stop` and `STALL_TIMEOUT`.
fn read_line_checked<R: BufRead>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max_len: usize,
    stop: &AtomicBool,
) -> Option<usize> {
    line.clear();
    let mut silent_since: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        match reader.read_until(b'\n', line) {
            Ok(0) => {
                return if line.is_empty() {
                    None
                } else {
                    Some(line.len())
                };
            }
            Ok(_) => {
                if line.len() > max_len {
                    return None;
                }
                if line.ends_with(b"\n") {
                    return Some(line.len());
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let start = *silent_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= STALL_TIMEOUT {
                    return None;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

fn read_exact_checked<R: BufRead>(
    reader: &mut R,
    len: usize,
    dst: &mut Vec<u8>,
    stop: &AtomicBool,
) -> bool {
    dst.clear();
    dst.reserve(len);
    let mut silent_since: Option<Instant> = None;
    while dst.len() < len {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match reader.fill_buf() {
            Ok([]) => return false,
            Ok(buf) => {
                let take = buf.len().min(len - dst.len());
                dst.extend_from_slice(&buf[..take]);
                reader.consume(take);
                silent_since = None;
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let start = *silent_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= STALL_TIMEOUT {
                    return false;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    true
}

fn read_to_eof_checked<R: Read>(reader: &mut R, dst: &mut Vec<u8>, stop: &AtomicBool) -> bool {
    let mut chunk = [0u8; 8192];
    let mut silent_since: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        match reader.read(&mut chunk) {
            Ok(0) => return true,
            Ok(n) => {
                if dst.len() + n > MAX_JPEG_BYTES {
                    return false;
                }
                dst.extend_from_slice(&chunk[..n]);
                silent_since = None;
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let start = *silent_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= STALL_TIMEOUT {
                    return false;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
}

fn read_http_response_headers<R: BufRead>(
    reader: &mut R,
    stop: &AtomicBool,
) -> Option<ResponseKind> {
    let mut line = Vec::with_capacity(256);
    let mut total = 0usize;
    total += read_line_checked(reader, &mut line, MAX_HEADER_BYTES, stop)?;
    let status_line = std::str::from_utf8(&line).ok()?.trim();
    // Accept HTTP/1.0 or HTTP/1.1 200 OK.
    let status_code = status_line
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())?;
    if status_code != 200 {
        return None;
    }

    let mut content_type: Option<String> = None;
    let mut content_length: Option<usize> = None;
    loop {
        let n = read_line_checked(
            reader,
            &mut line,
            MAX_HEADER_BYTES.saturating_sub(total),
            stop,
        )?;
        total += n;
        let trimmed = trim_crlf(&line);
        if trimmed.is_empty() {
            break;
        }
        if let Ok(text) = std::str::from_utf8(trimmed)
            && let Some((name, value)) = text.split_once(':')
        {
            if name.trim().eq_ignore_ascii_case("content-type") {
                content_type = Some(value.trim().to_string());
            } else if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
    }

    if let Some(ct) = content_type.as_deref() {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("multipart/")
            && let Some(boundary) = extract_boundary(ct)
        {
            let mut delim = Vec::with_capacity(2 + boundary.len());
            delim.extend_from_slice(b"--");
            delim.extend_from_slice(boundary.as_bytes());
            return Some(ResponseKind::Multipart(delim));
        }
        if lower.starts_with("image/jpeg") || lower.starts_with("image/jpg") {
            return Some(ResponseKind::SingleJpeg(content_length));
        }
    }
    Some(ResponseKind::RawStream)
}

/// Extracts the `boundary` parameter from a `Content-Type: multipart/...` header value, stripping
/// optional surrounding quotes and any leading `--` (some servers include `--` in the header).
pub(crate) fn extract_boundary(content_type: &str) -> Option<&str> {
    for part in content_type.split(';').skip(1) {
        let part = part.trim();
        let Some((key, val)) = part.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("boundary") {
            let val = val.trim().trim_matches('"').trim_matches('\'');
            let val = val.strip_prefix("--").unwrap_or(val);
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

fn trim_crlf(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn read_multipart<R: BufRead>(
    reader: &mut R,
    delim: &[u8],
    jpeg_buf: &mut Vec<u8>,
    decoder: &mut DecoderPool,
    shared: &Shared,
) -> bool {
    let mut line = Vec::with_capacity(256);
    let mut had_frames = false;
    // Seek the first boundary line (skipping any preamble).
    loop {
        if read_line_checked(reader, &mut line, MAX_HEADER_BYTES, &shared.stop).is_none() {
            return had_frames;
        }
        let trimmed = trim_crlf(&line);
        if let Some(rest) = trimmed.strip_prefix(delim) {
            if rest == b"--" {
                return had_frames;
            }
            break;
        }
    }

    // Now positioned immediately after a `--<boundary>` line; read parts in a loop.
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return had_frames;
        }
        let mut part_len: Option<usize> = None;
        let mut header_bytes = 0usize;
        loop {
            let Some(n) = read_line_checked(
                reader,
                &mut line,
                MAX_HEADER_BYTES.saturating_sub(header_bytes),
                &shared.stop,
            ) else {
                return had_frames;
            };
            header_bytes += n;
            let trimmed = trim_crlf(&line);
            if trimmed.is_empty() {
                break;
            }
            if let Ok(text) = std::str::from_utf8(trimmed)
                && let Some((name, value)) = text.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                part_len = value.trim().parse::<usize>().ok();
            }
        }

        jpeg_buf.clear();
        if let Some(len) = part_len {
            if len == 0 || len > MAX_JPEG_BYTES {
                return had_frames;
            }
            if !read_exact_checked(reader, len, jpeg_buf, &shared.stop) {
                return had_frames;
            }
            decoder.decode_frame(jpeg_buf, shared);
            had_frames = true;
            // Advance to the next `--<boundary>` line.
            loop {
                if read_line_checked(reader, &mut line, MAX_HEADER_BYTES, &shared.stop).is_none() {
                    return had_frames;
                }
                let trimmed = trim_crlf(&line);
                if let Some(rest) = trimmed.strip_prefix(delim) {
                    if rest == b"--" {
                        return had_frames;
                    }
                    break;
                }
            }
        } else {
            // No Content-Length: accumulate until the next `--<boundary>` line.
            let end_stream = loop {
                let Some(n) = read_line_checked(
                    reader,
                    &mut line,
                    MAX_JPEG_BYTES.saturating_sub(jpeg_buf.len()).max(1),
                    &shared.stop,
                ) else {
                    if !jpeg_buf.is_empty() {
                        decoder.decode_frame(jpeg_buf, shared);
                        had_frames = true;
                    }
                    return had_frames;
                };
                let trimmed = trim_crlf(&line);
                if let Some(rest) = trimmed.strip_prefix(delim) {
                    break rest == b"--";
                }
                if jpeg_buf.len() + n > MAX_JPEG_BYTES {
                    return had_frames;
                }
                jpeg_buf.extend_from_slice(&line);
            };
            if !jpeg_buf.is_empty() {
                decoder.decode_frame(jpeg_buf, shared);
                had_frames = true;
            }
            if end_stream {
                return had_frames;
            }
        }
    }
}

/// Fallback reader for streams without multipart framing: extracts SOI (`FF D8`)..EOI (`FF D9`)
/// JPEG frames directly from the byte stream.
fn read_raw_mjpeg<R: Read>(
    reader: &mut R,
    jpeg_buf: &mut Vec<u8>,
    decoder: &mut DecoderPool,
    shared: &Shared,
) -> bool {
    let mut chunk = [0u8; 8192];
    let mut in_frame = false;
    let mut prev = 0u8;
    let mut had_frames = false;
    let mut silent_since: Option<Instant> = None;
    jpeg_buf.clear();

    loop {
        if shared.stop.load(Ordering::Acquire) {
            return had_frames;
        }
        let n = match reader.read(&mut chunk) {
            Ok(0) => return had_frames,
            Ok(n) => {
                silent_since = None;
                n
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let start = *silent_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= STALL_TIMEOUT {
                    return had_frames;
                }
                continue;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return had_frames,
        };
        for &b in &chunk[..n] {
            if !in_frame {
                if prev == 0xFF && b == 0xD8 {
                    jpeg_buf.clear();
                    jpeg_buf.push(0xFF);
                    jpeg_buf.push(0xD8);
                    in_frame = true;
                }
            } else {
                if jpeg_buf.len() >= MAX_JPEG_BYTES {
                    jpeg_buf.clear();
                    in_frame = false;
                    record_decode_error(shared);
                } else {
                    jpeg_buf.push(b);
                    if prev == 0xFF && b == 0xD9 {
                        decoder.decode_frame(jpeg_buf, shared);
                        had_frames = true;
                        jpeg_buf.clear();
                        in_frame = false;
                    }
                }
            }
            prev = b;
        }
    }
}

/// Trims any leading/trailing transport bytes outside the JPEG SOI (`FF D8`) .. EOI (`FF D9`)
/// markers.
fn trim_jpeg_markers(data: &[u8]) -> Option<&[u8]> {
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 && data[data.len() - 2] == 0xFF && data[data.len() - 1] == 0xD9 {
        return Some(data);
    }
    let start = data.windows(2).position(|w| w == [0xFF, 0xD8])?;
    let tail = &data[start..];
    let end = tail.windows(2).rposition(|w| w == [0xFF, 0xD9])?;
    Some(&tail[..end + 2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_urls_and_boundaries() {
        let u1 = HttpUrl::parse("http://10.0.0.11:5800").expect("default path");
        assert_eq!(u1.host, "10.0.0.11");
        assert_eq!(u1.port, 5800);
        assert_eq!(u1.path, "/");

        let u2 = HttpUrl::parse("http://camera.local:1182/stream.mjpg?fps=30").expect("with query");
        assert_eq!(u2.host, "camera.local");
        assert_eq!(u2.port, 1182);
        assert_eq!(u2.path, "/stream.mjpg?fps=30");

        let u3 = HttpUrl::parse("http://[::1]:5800/stream.mjpg").expect("ipv6");
        assert_eq!(u3.host, "::1");
        assert_eq!(u3.port, 5800);
        assert_eq!(u3.path, "/stream.mjpg");

        assert!(HttpUrl::parse("https://example.com/stream.mjpg").is_err());
        assert!(HttpUrl::parse("").is_err());

        assert_eq!(
            extract_boundary("multipart/x-mixed-replace; boundary=frame"),
            Some("frame")
        );
        assert_eq!(
            extract_boundary("multipart/x-mixed-replace; boundary=\"--myboundary\""),
            Some("myboundary")
        );
    }

    #[test]
    fn trims_jpeg_soi_and_eoi_markers() {
        let exact = [0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9];
        assert_eq!(trim_jpeg_markers(&exact), Some(&exact[..]));
        let raw = [0x0D, 0x0A, 0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9, 0x0D, 0x0A];
        assert_eq!(
            trim_jpeg_markers(&raw),
            Some(&[0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9][..])
        );
        assert_eq!(trim_jpeg_markers(&[0x00, 0x01]), None);
        assert_eq!(OutputFormat::parse(" GREY "), Ok(OutputFormat::Grey));
        assert_eq!(OutputFormat::parse("RgB24"), Ok(OutputFormat::Rgb24));
        assert!(OutputFormat::parse("nv12").is_err());
    }

    /// A server that accepts and then goes silent, mid-picture and before its headers: a step
    /// still returns within its `wait_ms`, the silent stream is given up after `STALL_TIMEOUT` and
    /// connected again (counted), and a stop (the client dropped) returns within one read timeout.
    #[test]
    fn a_stalled_server_blocks_neither_the_step_nor_the_stop() {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = thread::spawn(move || {
            let mut held = Vec::new();
            for (n, conn) in listener.incoming().enumerate() {
                let Ok(mut conn) = conn else { break };
                if n == 0 {
                    // Headers and the start of a picture, then nothing.
                    let _ = conn.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\n\r\n\
                          --frame\r\nContent-Type: image/jpeg\r\nContent-Length: 1000\r\n\r\n\xff\xd8\xff",
                    );
                }
                // Every connection stays open and silent.
                held.push(conn);
                if held.len() >= 2 {
                    break;
                }
            }
            // Keep the silent sockets open until the test is done with them.
            thread::sleep(Duration::from_secs(10));
            drop(held);
        });
        let url = HttpUrl::parse(&format!("http://127.0.0.1:{port}/stream.mjpg")).expect("url");
        let client = MjpegClient::start(url, OutputFormat::parse("grey").expect("format"));
        let started = Instant::now();
        let mut slowest = Duration::ZERO;
        let mut reconnects = 0;
        while started.elapsed() < STALL_TIMEOUT + Duration::from_secs(2) && reconnects == 0 {
            let step = Instant::now();
            let (frame, stats) = client.pop(true, 16);
            slowest = slowest.max(step.elapsed());
            assert!(frame.is_none());
            reconnects = stats.reconnects;
        }
        assert!(
            slowest < Duration::from_millis(100),
            "a step took {slowest:?} with wait_ms 16"
        );
        assert!(
            reconnects >= 1,
            "the silent stream was not given up within {:?}",
            started.elapsed()
        );
        // The second connection is silent before its headers: the stop still returns at once.
        thread::sleep(Duration::from_millis(300));
        let stop = Instant::now();
        drop(client);
        let stopped = stop.elapsed();
        assert!(
            stopped < READ_TIMEOUT * 3,
            "the stop took {stopped:?} with the stream silent"
        );
        eprintln!(
            "stalled server: slowest step {slowest:?}, given up after {:?}, stop {stopped:?}",
            started.elapsed()
        );
        drop(server);
    }

    /// A server never reached still counts its retries, so the backoff shows in `reconnects`.
    #[test]
    fn counts_retries_to_a_server_never_reached() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            listener.local_addr().expect("addr").port()
        };
        let url = HttpUrl::parse(&format!("http://127.0.0.1:{port}/stream.mjpg")).expect("url");
        let client = MjpegClient::start(url, OutputFormat::parse("grey").expect("format"));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut reconnects = 0;
        while reconnects < 2 && Instant::now() < deadline {
            let (frame, stats) = client.pop(true, 50);
            assert!(frame.is_none());
            reconnects = stats.reconnects;
        }
        assert!(
            reconnects >= 2,
            "{reconnects} retries counted in 3 s to a refused port"
        );
    }

    #[test]
    fn decoder_pool_evicts_oldest_before_acquire_and_read_exact_reads_without_zeroing() {
        use std::io::Cursor;

        // Build distinct 16x16 GREY JPEGs via styx_jpeg's dev-dependency encoder.
        let encode_grey = |val: u8| -> Vec<u8> {
            let y = vec![val; 16 * 16];
            let mut encoder = styx_jpeg::JpegEncoder::new(85);
            let mut out = vec![0u8; 4096];
            let len = encoder
                .encode_fixed(
                    &styx_jpeg::PlanarInput::Gray {
                        y: &y,
                        width: 16,
                        height: 16,
                        stride: 16,
                    },
                    &mut out,
                )
                .expect("encode solid JPEG");
            out.truncate(len);
            out
        };

        let j1 = encode_grey(20);
        let j2 = encode_grey(80);
        let j3 = encode_grey(140);
        let j4 = encode_grey(200);
        let j5 = encode_grey(240);

        let shared = Shared {
            state: Mutex::new(QueueState {
                frames: VecDeque::with_capacity(POOL_BUFFERS),
                dropped: 0,
                decode_errors: 0,
                reconnects: 0,
            }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        };
        let mut decoder = DecoderPool::new(OutputFormat::Grey);
        for jpg in [&j1, &j2, &j3, &j4, &j5] {
            decoder.decode_frame(jpg, &shared);
        }
        {
            let mut state = shared.state.lock().unwrap();
            assert_eq!(state.decode_errors, 0);
            assert_eq!(state.frames.len(), MAX_QUEUED);
            assert_eq!(state.dropped, 2);
            let ids: Vec<u64> = state.frames.iter().map(StyxFrame::id).collect();
            assert_eq!(ids, vec![3, 4, 5]);
            // Hold one frame while decoding another: evicting queued frame 3 frees a buffer so
            // newest frame 6 succeeds rather than starving `pool.acquire`.
            let held = state.frames.pop_front().expect("held frame");
            drop(state);
            decoder.decode_frame(&j1, &shared);
            let state = shared.state.lock().unwrap();
            let ids2: Vec<u64> = state.frames.iter().map(StyxFrame::id).collect();
            assert_eq!(ids2, vec![4, 5, 6]);
            assert_eq!(state.dropped, 2);
            drop(held);
        }

        // read_exact_checked reads across small BufReader chunks and returns false on short EOF.
        let payload = b"hello mjpeg payload";
        let mut buf_reader = BufReader::with_capacity(4, Cursor::new(payload));
        let stop = AtomicBool::new(false);
        let mut dst = Vec::new();
        assert!(read_exact_checked(
            &mut buf_reader,
            payload.len(),
            &mut dst,
            &stop
        ));
        assert_eq!(dst, payload);

        let mut short_reader = BufReader::with_capacity(4, Cursor::new(&payload[..5]));
        assert!(!read_exact_checked(
            &mut short_reader,
            payload.len(),
            &mut dst,
            &stop
        ));
    }
}
