//! Writes `styxrec` behind the caller: a bounded queue in bytes and a writer thread, so a frame
//! is never held up by the disk.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use styx_controls::FrameMetadata;
use styx_frame::{FrameEntry, FrameLease};

use crate::channel::{Channel, ChannelId, ChannelSpec};
use crate::clock::ClockPair;
use crate::crc::{Crc32, crc32};
use crate::error::RecordError;
use crate::format::{
    GAP_CHANNEL, GAP_FIXED, GapFrames, GapSamples, MAGIC, MAX_CHANNELS, MAX_FRAME_HEADER,
    MAX_GAP_RECORD, MAX_SAMPLE, RecordingHeader, SAMPLE_HEAD, TAG_CHANNEL, TAG_END, TAG_FRAME,
    TAG_GAP, TAG_SAMPLE, VERSION, encode_channel, encode_frame_header, encode_gap, encode_header,
    encode_sample_head,
};

/// Where the writer thread puts the recording's bytes. [`FileSink`] is a file; a test can give
/// a sink that holds a write as long as it likes, to stand for a disk that stalls.
pub trait Sink: Send + 'static {
    /// Writes all of `bytes`, after the bytes written before.
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Makes the bytes written so far durable. Called every [`SyncMode::Fdatasync`] bytes, and
    /// once at the end with [`SyncMode::Fdatasync`] and [`SyncMode::SyncRange`]; never with
    /// [`SyncMode::None`].
    fn sync(&mut self) -> io::Result<()>;
    /// Paces write-back without waiting on what was just written. Called every
    /// [`SyncMode::SyncRange`] bytes. The default is [`Sink::sync`].
    fn write_back(&mut self) -> io::Result<()> {
        self.sync()
    }
}

/// A file: written with `write(2)`; [`Sink::sync`] is `fdatasync(2)`, then the synced bytes are
/// dropped from the page cache (`POSIX_FADV_DONTNEED`), so a long recording neither piles dirty
/// pages up nor fills the cache.
///
/// [`Sink::write_back`] on Linux is `sync_file_range(2)` by windows: it starts write-out of the
/// window just written (`SYNC_FILE_RANGE_WRITE`, which does not wait for it), waits for the
/// window before it (whose write-out had a whole window's time to finish), and drops that one
/// from the cache. The disk then writes while the next window is filled, and the writer waits
/// only on pages that had their head start. It makes nothing durable (no metadata, no disk cache
/// flush); the end's [`Sink::sync`] does. Elsewhere it is [`Sink::sync`].
#[derive(Debug)]
pub struct FileSink {
    file: File,
    written: u64,
    dropped_to: u64,
    /// The window whose write-out was started last and not yet waited for: from `dropped_to`
    /// to here.
    started_to: u64,
}

impl FileSink {
    /// Creates `path` (an existing file is truncated).
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self::from_file(File::create(path)?))
    }

    /// Writes to `file`, opened for writing and empty (one its caller opened its own way: a
    /// recording confined to a directory opens it beneath that directory's handle).
    #[must_use]
    pub const fn from_file(file: File) -> Self {
        Self {
            file,
            written: 0,
            dropped_to: 0,
            started_to: 0,
        }
    }
}

impl Sink for FileSink {
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        io::Write::write_all(&mut self.file, bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_data()?;
        #[cfg(unix)]
        if let Some(len) = std::num::NonZeroU64::new(self.written - self.dropped_to) {
            // Advice only: a kernel that ignores it loses nothing.
            let _ = rustix::fs::fadvise(
                &self.file,
                self.dropped_to,
                Some(len),
                rustix::fs::Advice::DontNeed,
            );
        }
        self.dropped_to = self.written;
        self.started_to = self.written;
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn write_back(&mut self) -> io::Result<()> {
        use rustix::fs::{SyncFileRangeFlags as F, sync_file_range};
        // Start the window just written: queued for the disk, not waited for.
        if self.written > self.started_to {
            sync_file_range(
                &self.file,
                self.started_to,
                self.written - self.started_to,
                F::WRITE,
            )?;
        }
        // Wait for the window started last time, then drop it from the cache.
        if let Some(len) = std::num::NonZeroU64::new(self.started_to - self.dropped_to) {
            sync_file_range(
                &self.file,
                self.dropped_to,
                len.get(),
                F::WAIT_BEFORE | F::WRITE | F::WAIT_AFTER,
            )?;
            // Advice only: a kernel that ignores it loses nothing.
            let _ = rustix::fs::fadvise(
                &self.file,
                self.dropped_to,
                Some(len),
                rustix::fs::Advice::DontNeed,
            );
        }
        self.dropped_to = self.started_to;
        self.started_to = self.written;
        Ok(())
    }
}

/// When the writer thread makes what it wrote durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SyncMode {
    /// [`Sink::sync`] after every `every_bytes` written, and at the end. The writer thread
    /// waits for the disk there, not the caller; what the kernel holds dirty for the recording
    /// stays near `every_bytes`, so it never piles up into one long flush (the stall the
    /// queue would otherwise have to ride out).
    Fdatasync {
        /// Bytes between syncs.
        every_bytes: u64,
    },
    /// [`Sink::write_back`] after every `every_bytes` written, and [`Sink::sync`] once at the
    /// end. With a [`FileSink`] on Linux the writer starts each window's write-out as it ends
    /// and waits for the one before (`sync_file_range(2)`), so it never waits on pages that
    /// just went to the disk, and the dirty pages stay near two windows. The recording is
    /// durable at the end, not at each window.
    SyncRange {
        /// Bytes per window.
        every_bytes: u64,
    },
    /// No sync: the kernel writes back when it chooses (the [`crate::Recorder`]'s behaviour).
    None,
}

/// How [`QueuedRecorder`] queues and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteBehind {
    /// The queue's size in bytes, allocated once when the recorder is made. Size it to the
    /// data rate times the longest stall to ride through: 120 fps of 1 MB frames through a
    /// 2.2 s stall needs about 264 MB. Rounded down to whole chunks, at least two.
    pub queue_bytes: usize,
    /// The bytes frames may not use, kept for samples, channel declarations and gap records.
    /// Frames drop first. Zero picks an eighth of the queue, at least one chunk.
    pub sample_reserve_bytes: usize,
    /// The queue's unit: the writer writes a chunk at a time. At least 64 KiB.
    pub chunk_bytes: usize,
    /// The longest a partly filled chunk waits for more records before it goes to the writer.
    pub hold: Duration,
    /// When the writer makes what it wrote durable.
    pub sync: SyncMode,
}

impl WriteBehind {
    /// The library's queue: 64 MiB.
    pub const LIBRARY_QUEUE_BYTES: usize = 64 << 20;
    /// The most [`WriteBehind::for_this_machine`] takes: 256 MiB.
    pub const PROGRAM_QUEUE_BYTES_MAX: usize = 256 << 20;

    /// A queue of `queue_bytes`, the rest as [`WriteBehind::default`].
    #[must_use]
    pub fn with_queue_bytes(queue_bytes: usize) -> Self {
        Self {
            queue_bytes,
            ..Self::default()
        }
    }

    /// The queue a recording program takes: the smaller of 256 MiB and an eighth of the
    /// machine's memory (`MemTotal`), and the rule as a line to log at start. 64 MiB when
    /// `/proc/meminfo` cannot be read.
    #[must_use]
    pub fn for_this_machine() -> (Self, String) {
        let total = std::fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|m| mem_total_bytes(&m));
        match total {
            Some(total) => {
                let bytes = Self::PROGRAM_QUEUE_BYTES_MAX
                    .min(usize::try_from(total / 8).unwrap_or(usize::MAX));
                (
                    Self::with_queue_bytes(bytes),
                    format!(
                        "record queue {} MiB = min(256 MiB, MemTotal {} MiB / 8)",
                        bytes >> 20,
                        total >> 20
                    ),
                )
            }
            None => (
                Self::default(),
                "record queue 64 MiB (MemTotal not read: the library's queue)".to_owned(),
            ),
        }
    }
}

/// `MemTotal` from `/proc/meminfo`'s text, in bytes.
fn mem_total_bytes(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

impl Default for WriteBehind {
    /// 64 MiB in 4 MiB chunks, an eighth kept for samples, a chunk held at most 100 ms,
    /// `fdatasync` every 8 MiB.
    fn default() -> Self {
        Self {
            queue_bytes: Self::LIBRARY_QUEUE_BYTES,
            sample_reserve_bytes: 0,
            chunk_bytes: 4 << 20,
            hold: Duration::from_millis(100),
            sync: SyncMode::Fdatasync {
                every_bytes: 8 << 20,
            },
        }
    }
}

/// Whether a record went into the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Queued {
    /// It is in the queue and will be written.
    Taken,
    /// The queue had no room for it: dropped, counted, and said in the next gap record.
    Dropped,
}

/// What a [`QueuedRecorder`] has done so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct QueueStats {
    /// Frames taken into the queue.
    pub frames: u64,
    /// Frames dropped for want of room.
    pub frames_dropped: u64,
    /// Their records' bytes.
    pub frame_bytes_dropped: u64,
    /// Samples taken.
    pub samples: u64,
    /// Samples dropped, over every channel.
    pub samples_dropped: u64,
    /// Gap records written into the queue.
    pub gaps: u64,
    /// The most bytes the queue held at once.
    pub queue_high_water_bytes: u64,
    /// Bytes the writer thread wrote to its sink.
    pub written_bytes: u64,
    /// Syncs the writer thread made ([`Sink::sync`] and [`Sink::write_back`] calls).
    pub syncs: u64,
    /// The writer thread's longest single write, and its longest sync or write-back call.
    pub longest_write_ns: u64,
    /// See `longest_write_ns`.
    pub longest_sync_ns: u64,
    /// Bytes the writer thread threw away after its sink failed.
    pub lost_bytes: u64,
}

/// One unit of the queue: a buffer and how much of it is filled.
struct Chunk {
    buf: Box<[u8]>,
    len: usize,
}

enum ToWriter {
    Chunk(Chunk),
    /// Sync (when the mode does) and stop.
    Finish,
}

/// What the writer thread reports back.
#[derive(Default)]
struct WriterShared {
    failed: AtomicBool,
    error: Mutex<Option<(io::ErrorKind, String)>>,
    written: AtomicU64,
    syncs: AtomicU64,
    longest_write_ns: AtomicU64,
    longest_sync_ns: AtomicU64,
    lost: AtomicU64,
}

impl WriterShared {
    fn error(&self) -> RecordError {
        let e = self
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*e {
            Some((kind, text)) => RecordError::Io(io::Error::new(*kind, text.clone())),
            None => RecordError::Io(io::Error::other("the recording's writer stopped")),
        }
    }
}

/// Writes one recording through a bounded queue and a writer thread of its own, so a caller on
/// a camera's thread is never held up by the disk.
///
/// The queue is [`WriteBehind::queue_bytes`] in chunks, allocated once when the recorder is
/// made; nothing is allocated per record after that. A record is copied into the queue whole
/// (a frame's bytes are copied out of its lease, so the camera's buffer goes back to its pool
/// at once), or not at all: when the queue has no room for it, it is dropped and counted
/// ([`Queued::Dropped`], [`QueuedRecorder::stats`]), and the next record that fits is preceded
/// by a gap record saying what was dropped ([`crate::Item::Gap`] in replay). The file stays
/// whole: records are written only complete.
///
/// What drops first: frames may fill the queue only up to [`WriteBehind::sample_reserve_bytes`]
/// short of full; samples may use the rest. The header, the end marker, channel declarations
/// and gap records are never dropped: a declaration waits for room (declare channels at the
/// start), and a gap is written before anything else that comes after it.
///
/// [`record`](QueuedRecorder::record), [`record_frame`](QueuedRecorder::record_frame),
/// [`sample`](QueuedRecorder::sample) and [`sample_batch`](QueuedRecorder::sample_batch) never
/// wait for the writer. When the writer's sink fails (a full disk), the next call returns its
/// error, and every call after; what was queued is lost (counted in
/// [`QueueStats::lost_bytes`]).
pub struct QueuedRecorder {
    free_rx: Receiver<Chunk>,
    full_tx: SyncSender<ToWriter>,
    writer: Option<JoinHandle<()>>,
    shared: Arc<WriterShared>,
    /// Chunks the caller holds, empty, taken from the writer's returns.
    stash: Vec<Chunk>,
    /// The chunk being filled, and when its first record went in.
    current: Option<(Chunk, Instant)>,
    chunk_bytes: usize,
    total_bytes: usize,
    reserve_bytes: usize,
    hold: Duration,
    payload: u64,
    channels: Vec<String>,
    scratch: Vec<u8>,
    gap_scratch: Vec<u8>,
    gap_frames: GapFrames,
    gap_samples: Vec<GapSamples>,
    gap_pending: bool,
    stats: QueueStats,
}

impl std::fmt::Debug for QueuedRecorder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueuedRecorder")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl QueuedRecorder {
    /// Creates `path` (an existing file is truncated), starts the writer thread, and queues
    /// `header`.
    pub fn create(
        path: impl AsRef<Path>,
        header: &RecordingHeader,
        how: WriteBehind,
    ) -> Result<Self, RecordError> {
        Self::with_sink(FileSink::create(path)?, header, how)
    }

    /// As [`QueuedRecorder::create`], writing to `sink`.
    pub fn with_sink(
        sink: impl Sink,
        header: &RecordingHeader,
        how: WriteBehind,
    ) -> Result<Self, RecordError> {
        let body = encode_header(header)?;
        if how.chunk_bytes < 64 << 10 {
            return Err(RecordError::Unsupported("a queue chunk under 64 KiB"));
        }
        let chunks = (how.queue_bytes / how.chunk_bytes).max(2);
        let total_bytes = chunks * how.chunk_bytes;
        let reserve_bytes = match how.sample_reserve_bytes {
            0 => (total_bytes / 8).max(how.chunk_bytes),
            n => n,
        };
        if reserve_bytes >= total_bytes {
            return Err(RecordError::Unsupported(
                "the sample reserve leaves frames no room",
            ));
        }
        // The largest frame record: tag, length, header, checksum, the payload.
        let largest = 1 + 4 + MAX_FRAME_HEADER as u64 + 4 + header.payload;
        if largest > (total_bytes - reserve_bytes) as u64 {
            return Err(RecordError::TooLarge(
                "a frame is larger than the queue's room for frames",
            ));
        }
        let (free_tx, free_rx) = sync_channel(chunks);
        let (full_tx, full_rx) = sync_channel(chunks + 1);
        let mut stash = Vec::with_capacity(chunks);
        for _ in 0..chunks {
            stash.push(Chunk {
                buf: vec![0u8; how.chunk_bytes].into_boxed_slice(),
                len: 0,
            });
        }
        let shared = Arc::new(WriterShared::default());
        let writer = {
            let shared = Arc::clone(&shared);
            let sync = how.sync;
            std::thread::Builder::new()
                .name("styx-record".into())
                .spawn(move || write_behind(sink, &full_rx, &free_tx, &shared, sync))?
        };
        let mut recorder = Self {
            free_rx,
            full_tx,
            writer: Some(writer),
            shared,
            stash,
            current: None,
            chunk_bytes: how.chunk_bytes,
            total_bytes,
            reserve_bytes,
            hold: how.hold,
            payload: header.payload,
            channels: Vec::new(),
            scratch: Vec::with_capacity(MAX_FRAME_HEADER),
            gap_scratch: Vec::with_capacity(GAP_FIXED),
            gap_frames: GapFrames::default(),
            gap_samples: Vec::new(),
            gap_pending: false,
            stats: QueueStats::default(),
        };
        // Every chunk is free: the header always fits.
        recorder.put(MAGIC);
        recorder.put(&VERSION.to_le_bytes());
        recorder.put(&(body.len() as u32).to_le_bytes());
        recorder.put(&body);
        recorder.put(&crc32(&body).to_le_bytes());
        Ok(recorder)
    }

    /// Queues a frame from its lease: its identity, timestamp, format, layout and metadata, and
    /// the bytes of its buffer over the frame's span (copied; the lease can go back at once).
    pub fn record(&mut self, lease: &FrameLease<FrameMetadata>) -> Result<Queued, RecordError> {
        let span = lease
            .entry()
            .layouts
            .span()
            .ok_or_else(|| RecordError::Frame("plane layout overflows".into()))?;
        let read = lease
            .read()
            .ok_or_else(|| RecordError::Frame("frame memory is not readable by the CPU".into()))?;
        let data = read
            .bytes()
            .get(..span)
            .ok_or_else(|| RecordError::Frame("frame extends past its buffer".into()))?;
        self.record_frame(lease.entry(), lease.meta(), data)
    }

    /// Queues a frame from its parts. `data` is the frame's span: exactly
    /// `entry.layouts.span()` bytes, from the start of the buffer.
    pub fn record_frame(
        &mut self,
        entry: &FrameEntry,
        meta: &FrameMetadata,
        data: &[u8],
    ) -> Result<Queued, RecordError> {
        self.check_writer()?;
        let span = entry
            .layouts
            .span()
            .ok_or_else(|| RecordError::Frame("plane layout overflows".into()))?;
        if data.len() != span {
            return Err(RecordError::Frame(format!(
                "frame data is {} bytes, its layout spans {span}",
                data.len()
            )));
        }
        if span as u64 > self.payload {
            return Err(RecordError::TooLarge(
                "frame larger than the recording's payload",
            ));
        }
        encode_frame_header(&mut self.scratch, entry, meta)?;
        let len = 1 + 4 + self.scratch.len() + 4 + span;
        self.tick();
        if !self.admit(len, self.reserve_bytes) {
            let g = &mut self.gap_frames;
            if g.frames == 0 {
                g.first_id = entry.id;
                g.first_ns = entry.timestamp_ns;
            }
            g.last_id = entry.id;
            g.last_ns = entry.timestamp_ns;
            g.frames += 1;
            g.bytes += len as u64;
            self.gap_pending = true;
            self.stats.frames_dropped += 1;
            self.stats.frame_bytes_dropped += len as u64;
            return Ok(Queued::Dropped);
        }
        let frame_len = self.scratch.len() as u32;
        let crc = crc32(&self.scratch);
        self.put(&[TAG_FRAME]);
        self.put(&frame_len.to_le_bytes());
        self.put_scratch();
        self.put(&crc.to_le_bytes());
        self.put(data);
        self.stats.frames += 1;
        self.note_high_water();
        Ok(Queued::Taken)
    }

    /// Declares a data channel and returns its number, with both clocks read now. Waits for
    /// room in the queue: a declaration is never dropped. Refuses a name already declared, and
    /// more than [`crate::format::MAX_CHANNELS`] channels.
    pub fn declare(&mut self, spec: ChannelSpec) -> Result<ChannelId, RecordError> {
        self.declare_at(spec, ClockPair::now())
    }

    /// [`QueuedRecorder::declare`] with the clocks given.
    pub fn declare_at(
        &mut self,
        spec: ChannelSpec,
        declared: ClockPair,
    ) -> Result<ChannelId, RecordError> {
        self.check_writer()?;
        if self.channels.len() >= MAX_CHANNELS {
            return Err(RecordError::Channel("too many channels"));
        }
        if self.channels.contains(&spec.name) {
            return Err(RecordError::Channel("a channel of that name is declared"));
        }
        let id = ChannelId(self.channels.len() as u16);
        let channel = Channel { id, spec, declared };
        encode_channel(&mut self.scratch, &channel)?;
        let len = 1 + 4 + self.scratch.len() + 4;
        self.wait_for(self.gap_len() + len)?;
        self.write_gap();
        let crc = crc32(&self.scratch);
        self.put(&[TAG_CHANNEL]);
        self.put(&(self.scratch.len() as u32).to_le_bytes());
        self.put_scratch();
        self.put(&crc.to_le_bytes());
        self.channels.push(channel.spec.name);
        self.gap_samples.push(GapSamples::default());
        self.gap_scratch
            .reserve(GAP_FIXED + self.channels.len() * GAP_CHANNEL);
        Ok(id)
    }

    /// Queues one sample of a declared channel: its `CLOCK_MONOTONIC` time and its bytes, at
    /// most [`crate::format::MAX_SAMPLE`]. Allocates nothing.
    pub fn sample(
        &mut self,
        channel: ChannelId,
        timestamp_ns: u64,
        data: &[u8],
    ) -> Result<Queued, RecordError> {
        self.check_writer()?;
        if usize::from(channel.0) >= self.gap_samples.len() {
            return Err(RecordError::Channel("sample of a channel not declared"));
        }
        if data.len() > MAX_SAMPLE {
            return Err(RecordError::TooLarge("sample"));
        }
        let len = 1 + SAMPLE_HEAD + data.len() + 4;
        self.tick();
        if !self.admit(len, 0) {
            let d = &mut self.gap_samples[usize::from(channel.0)];
            if d.samples == 0 {
                d.first_ns = timestamp_ns;
            }
            d.last_ns = timestamp_ns;
            d.samples += 1;
            self.gap_pending = true;
            self.stats.samples_dropped += 1;
            return Ok(Queued::Dropped);
        }
        let head = encode_sample_head(channel, timestamp_ns, data.len() as u32);
        let crc = Crc32::new().update(&head).update(data).value();
        self.put(&[TAG_SAMPLE]);
        self.put(&head);
        self.put(data);
        self.put(&crc.to_le_bytes());
        self.stats.samples += 1;
        self.note_high_water();
        Ok(Queued::Taken)
    }

    /// Queues several samples of one channel, in order, as [`QueuedRecorder::sample`] does
    /// each. Returns how many were taken (the rest were dropped and counted). Allocates
    /// nothing.
    pub fn sample_batch<'a>(
        &mut self,
        channel: ChannelId,
        samples: impl IntoIterator<Item = (u64, &'a [u8])>,
    ) -> Result<usize, RecordError> {
        let mut taken = 0;
        for (timestamp_ns, data) in samples {
            if self.sample(channel, timestamp_ns, data)? == Queued::Taken {
                taken += 1;
            }
        }
        Ok(taken)
    }

    /// What the recorder has done so far: its own counts, and the writer thread's.
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        let w = &self.shared;
        QueueStats {
            written_bytes: w.written.load(Ordering::Acquire),
            syncs: w.syncs.load(Ordering::Relaxed),
            longest_write_ns: w.longest_write_ns.load(Ordering::Relaxed),
            longest_sync_ns: w.longest_sync_ns.load(Ordering::Relaxed),
            lost_bytes: w.lost.load(Ordering::Relaxed),
            ..self.stats
        }
    }

    /// Writes any gap still owed and the end marker, waits for the writer to write and sync
    /// everything, and returns the final counts. A recording that is never finished (the
    /// recorder dropped) has what was queued written, but no end marker.
    pub fn finish(mut self) -> Result<QueueStats, RecordError> {
        self.check_writer()?;
        self.wait_for(self.gap_len() + 1)?;
        self.write_gap();
        self.put(&[TAG_END]);
        self.stop();
        if self.shared.failed.load(Ordering::Acquire) {
            return Err(self.shared.error());
        }
        Ok(self.stats())
    }

    /// Sends what is queued and the stop, and waits for the writer thread.
    fn stop(&mut self) {
        if let Some((chunk, _)) = self.current.take() {
            let _ = self.full_tx.send(ToWriter::Chunk(chunk));
        }
        let _ = self.full_tx.send(ToWriter::Finish);
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }

    fn check_writer(&self) -> Result<(), RecordError> {
        if self.shared.failed.load(Ordering::Acquire) {
            return Err(self.shared.error());
        }
        Ok(())
    }

    /// Takes back the chunks the writer has written, and sends a partly filled chunk that has
    /// waited [`WriteBehind::hold`].
    fn tick(&mut self) {
        self.reclaim();
        if let Some((chunk, since)) = &self.current
            && chunk.len > 0
            && since.elapsed() >= self.hold
            && let Some((chunk, _)) = self.current.take()
        {
            self.send(chunk);
        }
    }

    fn reclaim(&mut self) {
        loop {
            match self.free_rx.try_recv() {
                Ok(chunk) => self.stash.push(chunk),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
            }
        }
    }

    /// Bytes the caller can write now without waiting.
    fn room(&self) -> usize {
        let current = self
            .current
            .as_ref()
            .map_or(0, |(c, _)| self.chunk_bytes - c.len);
        current + self.stash.len() * self.chunk_bytes
    }

    /// Whether `len` bytes fit and leave `keep` bytes of room.
    fn fits(&self, len: usize, keep: usize) -> bool {
        len + keep <= self.room()
    }

    /// Waits for the writer until `len` bytes fit (for the records that never drop).
    fn wait_for(&mut self, len: usize) -> Result<(), RecordError> {
        self.reclaim();
        while !self.fits(len, 0) {
            // A partly filled chunk must go, or the writer may have nothing to return.
            if let Some((chunk, _)) = self.current.take() {
                self.send(chunk);
                continue;
            }
            match self.free_rx.recv() {
                Ok(chunk) => self.stash.push(chunk),
                Err(_) => return Err(self.shared.error()),
            }
        }
        Ok(())
    }

    /// The gap record's bytes when one is owed, else 0.
    fn gap_len(&self) -> usize {
        if !self.gap_pending {
            return 0;
        }
        let with = self.gap_samples.iter().filter(|s| s.samples > 0).count();
        1 + 4 + GAP_FIXED + with * GAP_CHANNEL + 4
    }

    /// Whether a record of `len` bytes goes in, leaving `keep` bytes of room: it fits together
    /// with the gap record owed before it, if one is. When it does, the gap is written. A gap
    /// is written only with the record after it, so drops in a row make one gap record.
    fn admit(&mut self, len: usize, keep: usize) -> bool {
        if !self.fits(self.gap_len() + len, keep) {
            return false;
        }
        self.write_gap();
        true
    }

    /// Writes the gap record owed, if any. The caller has checked that it fits.
    fn write_gap(&mut self) {
        if !self.gap_pending {
            return;
        }
        encode_gap(&mut self.gap_scratch, &self.gap_frames, &self.gap_samples);
        debug_assert!(self.gap_scratch.len() <= MAX_GAP_RECORD);
        let body = std::mem::take(&mut self.gap_scratch);
        self.put(&[TAG_GAP]);
        self.put(&(body.len() as u32).to_le_bytes());
        self.put(&body);
        self.put(&crc32(&body).to_le_bytes());
        self.gap_scratch = body;
        self.gap_frames = GapFrames::default();
        for s in &mut self.gap_samples {
            *s = GapSamples::default();
        }
        self.gap_pending = false;
        self.stats.gaps += 1;
    }

    fn put_scratch(&mut self) {
        let scratch = std::mem::take(&mut self.scratch);
        self.put(&scratch);
        self.scratch = scratch;
    }

    /// Copies `bytes` into the queue. The caller has checked that they fit.
    fn put(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let full = self
                .current
                .as_ref()
                .is_none_or(|(c, _)| c.len == self.chunk_bytes);
            if full {
                if let Some((chunk, _)) = self.current.take() {
                    self.send(chunk);
                }
                let Some(chunk) = self.stash.pop() else {
                    unreachable!("the record was checked to fit")
                };
                self.current = Some((chunk, Instant::now()));
            }
            let Some((chunk, _)) = &mut self.current else {
                unreachable!("a chunk was just taken")
            };
            let n = bytes.len().min(self.chunk_bytes - chunk.len);
            chunk.buf[chunk.len..chunk.len + n].copy_from_slice(&bytes[..n]);
            chunk.len += n;
            bytes = &bytes[n..];
        }
    }

    fn send(&mut self, chunk: Chunk) {
        // The channel holds every chunk there is, and the stop: a send never waits.
        let _ = self.full_tx.send(ToWriter::Chunk(chunk));
    }

    fn note_high_water(&mut self) {
        let used = (self.total_bytes - self.room()) as u64;
        self.stats.queue_high_water_bytes = self.stats.queue_high_water_bytes.max(used);
    }
}

impl Drop for QueuedRecorder {
    fn drop(&mut self) {
        if self.writer.is_some() {
            self.stop();
        }
    }
}

fn nanos(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The writer thread: writes each chunk, syncs as `sync` says, and gives the chunk back.
fn write_behind(
    mut sink: impl Sink,
    full_rx: &Receiver<ToWriter>,
    free_tx: &SyncSender<Chunk>,
    shared: &WriterShared,
    sync: SyncMode,
) {
    let mut since_sync = 0u64;
    let fail = |e: io::Error| {
        *shared
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((e.kind(), e.to_string()));
        shared.failed.store(true, Ordering::Release);
    };
    let synced = |sink: &mut dyn FnMut() -> io::Result<()>| -> io::Result<()> {
        let start = Instant::now();
        sink()?;
        shared
            .longest_sync_ns
            .fetch_max(nanos(start), Ordering::Relaxed);
        shared.syncs.fetch_add(1, Ordering::Relaxed);
        Ok(())
    };
    while let Ok(msg) = full_rx.recv() {
        match msg {
            ToWriter::Chunk(mut chunk) => {
                let len = chunk.len as u64;
                let mut written = 0;
                if shared.failed.load(Ordering::Acquire) {
                    shared.lost.fetch_add(len, Ordering::Relaxed);
                } else {
                    let start = Instant::now();
                    match sink.write_all(&chunk.buf[..chunk.len]) {
                        Ok(()) => {
                            shared
                                .longest_write_ns
                                .fetch_max(nanos(start), Ordering::Relaxed);
                            written = len;
                            since_sync += len;
                            match sync {
                                SyncMode::Fdatasync { every_bytes }
                                    if since_sync >= every_bytes =>
                                {
                                    since_sync = 0;
                                    if let Err(e) = synced(&mut || sink.sync()) {
                                        fail(e);
                                    }
                                }
                                SyncMode::SyncRange { every_bytes }
                                    if since_sync >= every_bytes =>
                                {
                                    since_sync = 0;
                                    if let Err(e) = synced(&mut || sink.write_back()) {
                                        fail(e);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Err(e) => {
                            shared.lost.fetch_add(len, Ordering::Relaxed);
                            fail(e);
                        }
                    }
                }
                chunk.len = 0;
                // Room for every chunk: never waits. The caller may be gone (dropped). The
                // chunk is back before its bytes are counted written.
                let _ = free_tx.send(chunk);
                shared.written.fetch_add(written, Ordering::Release);
            }
            ToWriter::Finish => {
                if matches!(
                    sync,
                    SyncMode::Fdatasync { .. } | SyncMode::SyncRange { .. }
                ) && !shared.failed.load(Ordering::Acquire)
                    && let Err(e) = synced(&mut || sink.sync())
                {
                    fail(e);
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_total_is_read_in_bytes() {
        let m = "MemTotal:        1918832 kB\nMemFree:          100 kB\n";
        assert_eq!(mem_total_bytes(m), Some(1_918_832 * 1024));
        assert_eq!(mem_total_bytes("MemFree: 1 kB\n"), None);
    }
}
