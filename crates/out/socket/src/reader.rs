//! The reader: a process that takes the producer's frames in place.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use shm_fdpass as fdpass;
use shm_ring::{FieldId, ReadMap, Reader as RingReader, SampleTime};
use shm_ring_buffers::{Batch, BufferDesc, BufferReader, Held, NextBatch, PoolView};
use shm_ring_doorbell::{Doorbell, Wake};
use shm_ring_holds::Marks;
use styx_frame::{
    BufferMemory, BufferSize, CpuAccess, FdMemory, FrameEntry, FrameLease, FramePool, MemoryKind,
};

use crate::geometry::Geometry;
use crate::producer::peer_closed;
use crate::state::{Carried, ProducerState, StateReader};
use crate::wire::{
    ACK_LEN, OFFER_LEN, Offer, RECORD_LEN, Record, USER_MAX, VERSION, decode_entry, decode_offer,
    decode_record, version_of,
};
use crate::{SocketError, StreamEnd};

const FIELD: FieldId = FieldId(0);

/// How long without a frame before a read looks whether the producer is still there, and how
/// often it looks again.
const QUIET: Duration = Duration::from_millis(100);
/// How long a wait sleeps before it looks.
const LOOK: Duration = Duration::from_millis(500);

/// Where a reader starts in the ring. Chosen at connect, by [`Reader::connect_with`]; the
/// default ([`Reader::connect`]) is [`Start::Newest`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Start {
    /// The newest frame the ring still holds, delivered at once if there is one, then every frame
    /// published after it. A reader that attaches mid-stream gets a frame without waiting for a
    /// bell. With nothing published yet it waits for the first frame, as `NextNew` does.
    #[default]
    Newest,
    /// Only the frames published after the reader attaches. Everything already in the ring is
    /// skipped (and not counted as lost: the reader did not ask for it).
    NextNew,
}

/// Why [`Reader::next_frame`] stopped delivering frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadError {
    /// The stream ended. Every frame already published has been delivered first; no more come.
    /// The [`StreamEnd`] says why. A cut-off reader gets [`StreamEnd::ConsumerFault`]: the
    /// producer cut it off, for its limits or for holding a frame past the keep window while the
    /// camera needed the buffer, and it takes no more frames. Drop the reader
    /// and connect again.
    Ended(StreamEnd),
    /// The producer replaced its pool. This reader does not have the new buffers.
    PoolChanged {
        /// The new pool's generation.
        generation: u32,
    },
}

impl ReadError {
    /// Whether the stream ended because the camera goes on in another shape (a mode switch, an
    /// output change, [`StreamEnd::Reconfigured`]): drop this reader and connect again on the same
    /// socket path; the frames that come have the new format. Any other [`ReadError::Ended`] is a
    /// stop, and [`ReadError::PoolChanged`] is neither.
    ///
    /// ```
    /// use styx_socket::{ReadError, StreamEnd};
    /// assert!(ReadError::Ended(StreamEnd::Reconfigured).is_reconfigured());
    /// assert!(!ReadError::Ended(StreamEnd::Closed).is_reconfigured());
    /// ```
    pub const fn is_reconfigured(&self) -> bool {
        matches!(self, Self::Ended(end) if end.is_reconfigured())
    }
}

impl core::fmt::Display for ReadError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Ended(StreamEnd::Closed) => {
                f.write_str("the stream ended: the producer closed it, no more frames")
            }
            Self::Ended(StreamEnd::ConsumerFault) => f.write_str(
                "the stream ended because this reader broke the rules: it held a frame past the keep window while the camera needed its buffer (or held more than its limit)",
            ),
            Self::Ended(StreamEnd::DeviceFailed) => {
                f.write_str("the stream ended because the device failed for good")
            }
            Self::Ended(StreamEnd::Reconfigured) => f.write_str(
                "the stream ended because the camera was reconfigured (a mode or output change): connect again for the new format",
            ),
            Self::Ended(StreamEnd::Unknown(code)) => {
                write!(f, "the stream ended, kind unknown (end code {code})")
            }
            Self::PoolChanged { generation } => {
                write!(
                    f,
                    "the producer replaced its pool (generation {generation})"
                )
            }
        }
    }
}

impl std::error::Error for ReadError {}

/// A frame's buffer was reused while its bytes were used: the producer cut this reader off and
/// wrote a newer frame into the buffer. The value read from it is dropped, not returned as the
/// frame's ([`Frame::read`], [`Frame::check`]); [`ReaderStats::torn`] counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Torn {
    /// Which buffer of the pool was reused.
    pub buffer: usize,
}

impl core::fmt::Display for Torn {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "buffer {} was reused while the frame was read (this reader was cut off); the value is dropped",
            self.buffer
        )
    }
}

impl std::error::Error for Torn {}

/// One frame, held. The buffer stays with the producer's ring until this is dropped; its bytes
/// are read where the producer wrote them.
#[derive(Debug)]
pub struct Frame {
    seq: u64,
    time: SampleTime,
    age_ns: u64,
    /// The frame as a `FrameLease` of this reader's pool. Declared before `held`, so the pool's
    /// slot is free before the ring's mark is taken off.
    lease: FrameLease<()>,
    held: Held<Arc<Marks>>,
    user: UserBytes,
    /// The producer's state page, for [`Frame::tone`], and the tone stamp the frame came with.
    page: Arc<StateReader>,
    tone_stamp: u8,
}

/// The opaque bytes a producer attached to a frame, copied out of the ring entry (the ring's
/// slot is not the reader's to keep).
///
/// Only `bytes[..len]` is initialized so admitting a frame never zero-initializes unused tail
/// bytes of [`USER_MAX`].
struct UserBytes {
    len: usize,
    bytes: [MaybeUninit<u8>; USER_MAX],
}

impl UserBytes {
    #[inline]
    fn from_slice(src: &[u8]) -> Self {
        let len = src.len();
        debug_assert!(len <= USER_MAX);
        let mut bytes = [MaybeUninit::uninit(); USER_MAX];
        bytes[..len].copy_from_slice(
            // SAFETY: `&[u8]` and `&[MaybeUninit<u8>]` have identical size, alignment, and layout.
            unsafe { core::slice::from_raw_parts(src.as_ptr().cast::<MaybeUninit<u8>>(), len) },
        );
        Self { len, bytes }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: `UserBytes::from_slice` initializes `self.bytes[..self.len]` with `self.len <= USER_MAX`.
        unsafe { core::slice::from_raw_parts(self.bytes.as_ptr().cast::<u8>(), self.len) }
    }
}

impl core::fmt::Debug for UserBytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserBytes").field("len", &self.len).finish()
    }
}

impl Frame {
    /// The tone curve this frame was made with (`styx_format::Transfer::Curve`), read from the
    /// producer's state page: `None` when the producer gives none, or when the page has moved on
    /// to a curve sent after this frame was made. Reads the page; call it when
    /// [`Frame::tone_seq`] differs from the last frame's, not on every frame.
    pub fn tone(&self) -> Option<styx_format::ToneCurve> {
        let (seq, curve) = self.page.tone_read()?;
        curve.filter(|_| seq as u8 == self.tone_stamp)
    }

    /// The low byte of the producer's tone sequence when the frame was published: it moves
    /// with each curve the producer sends, so a frame whose stamp is the last one's has the
    /// last one's curve.
    pub const fn tone_seq(&self) -> u8 {
        self.tone_stamp
    }

    /// The opaque bytes the producer attached to this frame ([`crate::Producer::publish_with`]),
    /// empty when it attached none. This crate does not read them.
    pub fn user(&self) -> &[u8] {
        self.user.as_slice()
    }

    /// The ring's sequence number of the frame's entry.
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    /// When the frame was captured, `CLOCK_MONOTONIC` nanoseconds.
    pub const fn time(&self) -> SampleTime {
        self.time
    }

    /// How old the frame was when this reader received it, in nanoseconds.
    pub const fn age_ns(&self) -> u64 {
        self.age_ns
    }

    /// The frame: read its planes with [`FrameLease::read`].
    pub const fn lease(&self) -> &FrameLease<()> {
        &self.lease
    }

    /// Which buffer of the pool holds the frame.
    pub fn buffer(&self) -> usize {
        self.lease.buffer_index()
    }

    /// Uses the frame, then checks that its buffer was not reused meanwhile. `read` gets the lease
    /// and returns a value of its own (it cannot keep a borrow of the bytes); after it returns, the
    /// buffer's use counter is compared with the one the frame was taken in. A value read while the
    /// buffer was reused under a cut-off reader is dropped and [`Torn`] returned instead.
    ///
    /// Use this for anything kept from the bytes (a copy, a statistic, an encoded file). A hand-off
    /// of the buffer itself (a descriptor or a pointer) is checked at the hand-off by
    /// [`Frame::check`], and nothing checks it after.
    ///
    /// # Errors
    ///
    /// [`Torn`] when the buffer was reused while `read` ran.
    pub fn read<T>(&self, read: impl FnOnce(&FrameLease<()>) -> T) -> Result<T, Torn> {
        let mut read = Some(read);
        let lease = &self.lease;
        match self.held.read(0, |_| read.take().map(|read| read(lease))) {
            Some(Ok(Some(value))) => Ok(value),
            Some(Err(torn)) => Err(Torn {
                buffer: torn.buffer.0 as usize,
            }),
            // The view maps no bytes (this reader maps every buffer at connect, so it does not
            // happen here); nothing to check the use against, and `read` has not run.
            Some(Ok(None)) | None => read.take().map(|read| read(lease)).ok_or(Torn {
                buffer: self.buffer(),
            }),
        }
    }

    /// Whether the frame's buffer still holds this frame, checked now. For a hand-off of the
    /// buffer (a descriptor or a pointer to another component): the frame is good when handed on;
    /// what happens after is the hold's protection alone.
    ///
    /// # Errors
    ///
    /// [`Torn`] when the buffer was already reused (this reader was cut off).
    pub fn check(&self) -> Result<(), Torn> {
        match self.held.current(0) {
            Some(Err(torn)) => Err(Torn {
                buffer: torn.buffer.0 as usize,
            }),
            _ => Ok(()),
        }
    }

    /// Whether the frame's ring entry names exactly one buffer, as every frame this crate
    /// publishes does.
    pub fn is_held(&self) -> bool {
        self.held.len() == 1
    }
}

/// Counts for one reader, for reporting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReaderStats {
    /// Frames delivered to the caller.
    pub delivered: u64,
    /// Frames the ring had already overwritten, or whose buffer was taken back, before this
    /// reader got to them.
    pub skipped: u64,
    /// Frames [`Reader::latest`] passed over for a newer one.
    pub superseded: u64,
    /// Times this reader was at its own limit on held buffers and had to skip a frame.
    pub limited: u64,
    /// Entries this build could not read, or whose buffer the pool refused.
    pub malformed: u64,
    /// Entries that named no buffer (metadata alone, such as a job's end), passed over. Styx's
    /// own producer publishes none.
    pub no_buffers: u64,
    /// Buffers this reader holds now.
    pub held: u32,
    /// Entries published that this reader has not looked at yet: its queue depth.
    pub queued: u64,
    /// Frame reads dropped because the buffer was reused under them ([`Frame::read`],
    /// [`Frame::check`]): only a reader that was cut off sees one.
    pub torn: u64,
    /// Dma-buf CPU sync brackets this reader has made (a start and an end each), for the
    /// buffers it maps as dma-bufs.
    pub dma_brackets: u64,
    /// Dma-buf sync calls the kernel refused. Zero on a working dma-buf path.
    pub dma_sync_errors: u64,
    /// Age of the last frame delivered, in nanoseconds.
    pub age_last_ns: u64,
    /// Oldest age delivered, in nanoseconds.
    pub age_max_ns: u64,
    /// Mean age over the frames delivered, in nanoseconds.
    pub age_mean_ns: u64,
}

#[derive(Debug, Default)]
struct Counters {
    delivered: u64,
    superseded: u64,
    limited: u64,
    malformed: u64,
    no_buffers: u64,
    age_sum: u64,
    age_max: u64,
    age_last: u64,
}

impl Counters {
    fn record(&mut self, age_ns: u64) {
        self.delivered += 1;
        self.age_sum = self.age_sum.saturating_add(age_ns);
        self.age_max = self.age_max.max(age_ns);
        self.age_last = age_ns;
    }
}

/// The dma-buf sync brackets and refusals of one reader's buffers.
#[derive(Debug, Default)]
struct SyncTally {
    brackets: AtomicU64,
    errors: AtomicU64,
}

/// One buffer of a reader's pool: its descriptor mapped read-only, with the dma-buf sync
/// brackets it makes counted in the reader's tally. Everything else is delegated unchanged.
struct Bracketed {
    memory: FdMemory,
    tally: Arc<SyncTally>,
}

impl Bracketed {
    fn bracket(&self, call: impl FnOnce(&FdMemory)) {
        if self.memory.kind() != MemoryKind::Dmabuf {
            call(&self.memory);
            return;
        }
        let before = self.memory.sync_errors();
        call(&self.memory);
        self.tally.brackets.fetch_add(1, Ordering::Relaxed);
        let refused = self.memory.sync_errors().saturating_sub(before);
        if refused > 0 {
            self.tally
                .errors
                .fetch_add(refused as u64, Ordering::Relaxed);
        }
    }
}

// SAFETY: every method forwards to `memory`, an `FdMemory` that upholds `BufferMemory`'s contract
// for its mapping (a read-only shared mapping this value owns until it drops). The sync brackets
// only count and forward, so the bytes and pointer are exactly what `memory` gives.
unsafe impl BufferMemory for Bracketed {
    fn kind(&self) -> MemoryKind {
        self.memory.kind()
    }

    fn len(&self) -> usize {
        self.memory.len()
    }

    fn cpu_ptr(&self) -> Option<NonNull<u8>> {
        self.memory.cpu_ptr()
    }

    fn cpu_writable(&self) -> bool {
        self.memory.cpu_writable()
    }

    fn begin_cpu(&self, access: CpuAccess) {
        self.bracket(|memory| memory.begin_cpu(access));
    }

    fn end_cpu(&self, access: CpuAccess) {
        self.bracket(|memory| memory.end_cpu(access));
    }

    fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.memory.fd()
    }

    fn fd_offset(&self) -> usize {
        self.memory.fd_offset()
    }
}

/// A reader of one producer's frames.
#[derive(Debug)]
pub struct Reader {
    /// Kept open: the producer counts the reader as alive while this socket is.
    socket: UnixStream,
    buffers: BufferReader<ReadMap, Arc<Marks>>,
    marks: Arc<Marks>,
    frames: FramePool<()>,
    tally: Arc<SyncTally>,
    doorbell: Doorbell,
    geometry: Geometry,
    counters: Counters,
    /// The producer's state page, read-only (each frame keeps a count, for [`Frame::tone`]).
    producer: Arc<StateReader>,
    /// Whether this reader has been told of the stall in force: [`Next::Stalled`] was returned
    /// and [`Next::Resumed`] is owed when the camera runs again.
    told_stall: bool,
    /// The state page's count of changes when this reader was told of that stall. A different
    /// count later means the stall it was told of has ended, even if another is in force by then.
    told_edges: u64,
    /// A frame taken from the ring just as the stall this reader was told of ended: it is given
    /// after [`Next::Resumed`], which comes before the first frame after a stall.
    held_back: Option<Frame>,
    /// This reader's slot in the producer's hold table and pool page.
    slot: u32,
    /// The producer's hold limit for this reader (0 when unlimited).
    max_held: u32,
    /// Since when no frame has come, or when the producer was last looked for since.
    quiet_since: Option<Instant>,
    /// The producer is gone: its socket closed.
    gone: bool,
}

/// One thing [`Reader::next_event`] returns: a frame, or a change in the producer's state, or
/// nothing new. A stream that ends is the `Err` of that call ([`ReadError::Ended`]).
// The frame is the common case and is returned in place: boxing it would allocate on every frame,
// which the steady-state rule forbids, so the size difference is kept.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Next {
    /// The next frame, held (the same as [`Reader::next_frame`] gives).
    Frame(Frame),
    /// No frame and no change: wait for the doorbell again.
    Idle,
    /// The camera stopped running and is retrying. Given once per stall this reader sees, and
    /// only when no frame is pending: frames published before the stall come first. A reader that
    /// asks while a stall is in force gets this once, then [`Next::Idle`] until the camera is back.
    Stalled(ProducerState),
    /// The camera runs again after a stall this reader was told of. Given once, before the first
    /// frame after the stall. A stall that began and ended between two calls of a reader that
    /// never saw it is silent.
    Resumed {
        /// Whether the same driver instance recovered or the device was rebound.
        state: Carried,
    },
}

impl Reader {
    /// [`Reader::connect_with`] with [`Start::Newest`].
    ///
    /// # Errors
    ///
    /// As [`Reader::connect_with`].
    pub fn connect(socket: UnixStream) -> Result<Self, SocketError> {
        Self::connect_with(socket, Start::Newest)
    }

    /// Takes the producer's offer on `socket` and its buffer table, maps the buffers once, and
    /// answers with this reader's marks and doorbell. Blocks until the offer arrives.
    ///
    /// The reader's place in the ring is fixed when it answers, from the ring's write position
    /// at that moment, as `start` says (see [`Start`]). The producer links the reader right after
    /// it reads the answer, so the reader starts where the first frame it can be sent begins.
    ///
    /// # Errors
    ///
    /// [`SocketError`] if the offer or the buffer table is not the one this build understands,
    /// or a mapping fails.
    pub fn connect_with(socket: UnixStream, start: Start) -> Result<Self, SocketError> {
        let mut offer_bytes = [0_u8; OFFER_LEN];
        let received = fdpass::recv(socket.as_fd(), &mut offer_bytes, 3, false)?.ok_or(
            SocketError::Protocol("the producer closed before its offer"),
        )?;
        // The version first: another version may send an offer of another length.
        if let Some(theirs) = version_of(offer_bytes.get(..received.len).unwrap_or_default())
            && theirs != VERSION
        {
            return Err(SocketError::Version {
                ours: VERSION,
                theirs,
            });
        }
        if received.len != OFFER_LEN {
            return Err(SocketError::Protocol(
                "the offer is not this protocol version",
            ));
        }
        let Offer {
            slot,
            max_held,
            geometry,
            descriptors,
        } = decode_offer(&offer_bytes).ok_or(SocketError::Protocol(
            "the offer is not one this build reads",
        ))?;
        let mut fds = received.fds;
        if fds.len() != 3 {
            return Err(SocketError::Protocol(
                "the offer carries the wrong descriptors",
            ));
        }
        let (Some(ring_fd), Some(page_fd), Some(state_fd)) =
            (fds.take(0), fds.take(1), fds.take(2))
        else {
            return Err(SocketError::Protocol(
                "the offer lacks the ring, the pool page or the state page",
            ));
        };
        let producer = Arc::new(StateReader::new(state_fd)?);

        // The buffer table: one record per buffer, in order. A record carries its descriptor
        // exactly when it is the first buffer that names it.
        let descriptors = descriptors as usize;
        let mut pool_fds: Vec<OwnedFd> = Vec::with_capacity(descriptors);
        let mut records: Vec<Record> = Vec::with_capacity(geometry.buffers());
        for index in 0..geometry.buffers() {
            let mut bytes = [0_u8; RECORD_LEN];
            let received = fdpass::recv(socket.as_fd(), &mut bytes, 1, false)?.ok_or(
                SocketError::Protocol("the producer closed inside its buffer table"),
            )?;
            if received.len != RECORD_LEN {
                return Err(SocketError::Protocol("a buffer record is the wrong size"));
            }
            let carried = received.fds.len();
            let mut fds = received.fds;
            let record = decode_record(&bytes).ok_or(SocketError::Protocol(
                "a buffer record this build does not read",
            ))?;
            if record.index as usize != index {
                return Err(SocketError::Protocol("buffer records are out of order"));
            }
            let descriptor = record.descriptor as usize;
            if descriptor == pool_fds.len() && descriptor < descriptors {
                if carried != 1 {
                    return Err(SocketError::Protocol(
                        "a new descriptor came without its fd",
                    ));
                }
                pool_fds.push(fds.take(0).ok_or(SocketError::Protocol(
                    "a new descriptor came without its fd",
                ))?);
            } else if descriptor < pool_fds.len() {
                if carried != 0 {
                    return Err(SocketError::Protocol(
                        "a known descriptor came with an fd again",
                    ));
                }
            } else {
                return Err(SocketError::Protocol(
                    "a buffer names a descriptor the offer did not declare",
                ));
            }
            records.push(record);
        }
        if pool_fds.len() != descriptors {
            return Err(SocketError::Protocol(
                "the buffers name fewer descriptors than the offer",
            ));
        }

        // The ring's own view of the buffers: read-only, checked by the ring crate.
        let mut descs = Vec::with_capacity(records.len());
        for record in &records {
            descs.push(BufferDesc {
                descriptor: u8::try_from(record.descriptor)
                    .map_err(|_| SocketError::Protocol("a descriptor index is out of range"))?,
                offset: record.offset,
                size: record.len,
            });
        }
        // Our own FrameLease view of the same buffers, mapped read-only, one per buffer.
        let tally = Arc::new(SyncTally::default());
        let mut memories: Vec<Box<dyn BufferMemory>> = Vec::with_capacity(records.len());
        for record in &records {
            let fd = pool_fds[record.descriptor as usize].try_clone()?;
            let offset = usize::try_from(record.offset)
                .map_err(|_| SocketError::Config("a buffer's offset is too large"))?;
            let len = usize::try_from(record.len)
                .map_err(|_| SocketError::Config("a buffer is too large"))?;
            let memory = match record.kind {
                MemoryKind::Dmabuf => FdMemory::dmabuf_at(fd, offset, len, false)?,
                _ => FdMemory::memfd_at(fd, offset, len, false)?,
            };
            memories.push(Box::new(Bracketed {
                memory,
                tally: Arc::clone(&tally),
            }));
        }
        let frames = FramePool::new(
            BufferSize::new(geometry.payload(), geometry.slack()),
            memories,
        )?;

        let view = PoolView::attach(page_fd, pool_fds, &descs)?;
        let marks = Arc::new(Marks::create(geometry.buffers() as u32, slot, max_held)?);
        let doorbell = Doorbell::create()?;
        let (eventfd, bell_page) = doorbell.bell_fds()?;
        let marks_fd = marks.page_fd()?;

        // The reader's place in the ring, fixed here: the ring's write position is read now, and
        // the answer is sent right after, so nothing the producer publishes can sit between this
        // position and the reader's answer unseen.
        let mut ring = RingReader::attach(ring_fd)?;
        if start == Start::Newest {
            step_to_newest(&mut ring);
        }
        let reader = BufferReader::new(ring, FIELD, view, Arc::clone(&marks));

        let mut ack = [0_u8; ACK_LEN];
        ack[0..4].copy_from_slice(&VERSION.to_le_bytes());
        ack[4..8].copy_from_slice(&slot.to_le_bytes());
        fdpass::send_on(
            &socket,
            &[&ack],
            &[marks_fd.as_fd(), eventfd.as_fd(), bell_page.as_fd()],
        )?;

        Ok(Self {
            socket,
            buffers: reader,
            marks,
            frames,
            tally,
            doorbell,
            geometry,
            counters: Counters::default(),
            producer,
            told_stall: false,
            told_edges: 0,
            held_back: None,
            slot,
            max_held,
            quiet_since: None,
            gone: false,
        })
    }

    /// The next frame in publication order, held. `None` when nothing new is published, or when
    /// this reader is at its own limit on held buffers (counted as `limited`). Frames the ring
    /// lost before this reader got to them are counted as `skipped` and passed over.
    ///
    /// # Errors
    ///
    /// [`ReadError::Ended`] with [`StreamEnd::ConsumerFault`] once the producer has cut this reader
    /// off, and with [`StreamEnd::Closed`] once the producer's process is gone, however it went.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, ReadError> {
        if let Some(frame) = self.held_back.take() {
            return Ok(Some(frame));
        }
        let mut last_look = false;
        loop {
            // The end code is read before the ring: a ring that has ended has published every frame
            // before its end, and a read after this load sees them all.
            let ended = self.buffers.end();
            match self.buffers.next() {
                NextBatch::Frame(batch) => {
                    if let Some(frame) =
                        admit(&self.frames, &self.producer, &mut self.counters, batch)
                    {
                        self.quiet_since = None;
                        return Ok(Some(frame));
                    }
                }
                // No frame to give: counted and passed over, never an end.
                NextBatch::NoBuffers(_) => self.counters.no_buffers += 1,
                NextBatch::Skipped(_) => {}
                NextBatch::Empty => {
                    if let Some(end) = StreamEnd::from_code(ended) {
                        return Err(ReadError::Ended(end));
                    }
                    if !self.producer_gone() {
                        return Ok(None);
                    }
                    // A killed producer writes no end. What it published last may have come
                    // between the look at the ring and the look for it.
                    if last_look {
                        return Err(ReadError::Ended(StreamEnd::Closed));
                    }
                    last_look = true;
                }
                NextBatch::Limited => {
                    self.counters.limited += 1;
                    return Ok(None);
                }
                NextBatch::CutOff => return Err(ReadError::Ended(StreamEnd::ConsumerFault)),
                NextBatch::PoolChanged { generation } => {
                    return Err(ReadError::PoolChanged { generation });
                }
            }
        }
    }

    /// Whether the producer's process is gone, looked for only when no frame has come for
    /// [`QUIET`]: a stream that runs makes no system call for it.
    fn producer_gone(&mut self) -> bool {
        if !self.gone {
            let now = Instant::now();
            let since = *self.quiet_since.get_or_insert(now);
            if now.duration_since(since) >= QUIET {
                self.quiet_since = Some(now);
                self.gone = peer_closed(&self.socket);
            }
        }
        self.gone
    }

    /// The newest frame published, holding it, and every older one passed over on the way
    /// (counted as `superseded`). The latest-only policy: a consumer that only wants the newest
    /// frame keeps its queue at zero.
    ///
    /// # Errors
    ///
    /// As [`Reader::next_frame`].
    pub fn latest(&mut self) -> Result<Option<Frame>, ReadError> {
        let mut newest: Option<Frame> = self.held_back.take();
        let mut budget = self.buffers.pending().saturating_add(1);
        while budget > 0 {
            budget -= 1;
            // Fast path: when more than one unread entry sits in the ring, advance directly over
            // older valid entries without decoding metadata, zeroing UserBytes, acquiring a
            // FrameLease, or reading CLOCK_MONOTONIC.
            if self.buffers.pending() > 1 {
                match self.buffers.next() {
                    NextBatch::Frame(batch) => {
                        if batch.held.len() == 1 {
                            drop(batch);
                            if let Some(older) = newest.take() {
                                drop(older);
                                self.counters.superseded += 1;
                            }
                            self.counters.superseded += 1;
                            continue;
                        }
                        if let Some(frame) =
                            admit(&self.frames, &self.producer, &mut self.counters, batch)
                            && let Some(older) = newest.replace(frame)
                        {
                            drop(older);
                            self.counters.superseded += 1;
                        }
                        continue;
                    }
                    NextBatch::NoBuffers(_) => {
                        self.counters.no_buffers += 1;
                        continue;
                    }
                    NextBatch::Skipped(_) => continue,
                    NextBatch::Empty => break,
                    NextBatch::Limited => {
                        self.counters.limited += 1;
                        break;
                    }
                    NextBatch::CutOff => {
                        if newest.is_some() {
                            break;
                        }
                        return Err(ReadError::Ended(StreamEnd::ConsumerFault));
                    }
                    NextBatch::PoolChanged { generation } => {
                        if newest.is_some() {
                            break;
                        }
                        return Err(ReadError::PoolChanged { generation });
                    }
                }
            }
            let frame = match self.next_frame() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                // The frame held already is the newest the reader has. An end is sticky: the next
                // call reports it again, so it is not lost.
                Err(_) if newest.is_some() => break,
                Err(e) => return Err(e),
            };
            if let Some(older) = newest.replace(frame) {
                drop(older);
                self.counters.superseded += 1;
            }
            // Fast path: once we have a frame and nothing newer is pending in the ring, return
            // immediately without an extra `next_frame()` -> `producer_gone()` -> `Instant::now()`.
            if self.buffers.pending() == 0 {
                break;
            }
        }
        Ok(newest)
    }

    /// The producer's state now, readable at any time (a reader attaching during a stall reads
    /// `Retrying` at once, with its time).
    pub fn producer(&self) -> ProducerState {
        self.producer.snapshot().state
    }

    /// How many frames this reader may hold, past the ring's newest frame, before the producer's
    /// reserve cuts it off, the frames the ring's other readers hold among them ([`crate::Producer::hold_room`]); `None` from a producer that does not
    /// say. A frame the reader's consumers still hold counts.
    pub fn hold_room(&self) -> Option<usize> {
        self.producer.room()
    }

    /// `error` in words, for a log or a user. A reader cut off for holding frames is told how many
    /// it may hold, a number `error` alone does not have.
    pub fn why(&self, error: ReadError) -> String {
        match (error, self.hold_room()) {
            (ReadError::Ended(StreamEnd::ConsumerFault), Some(room)) => format!(
                "the camera cut this reader off: it held frames while the camera needed their \
                 buffers. Its readers together may hold {room} older than the newest"
            ),
            _ => error.to_string(),
        }
    }

    /// Which ISP makes the stream's pictures, as the producer's state page says now (all zero for
    /// a stream of the camera's own frames).
    pub fn isp(&self) -> crate::IspState {
        self.producer.isp()
    }

    /// The tone curve the stream's frames labelled `styx_format::Transfer::Curve` are made with,
    /// as the producer's state page says now; `None` when it gives none. Read it again when
    /// [`Reader::tone_seq`] moves.
    pub fn tone(&self) -> Option<styx_format::ToneCurve> {
        self.producer.tone()
    }

    /// A count that moves each time the producer writes its tone curve: one load, cheap enough
    /// to check on every frame.
    pub fn tone_seq(&self) -> u64 {
        self.producer.tone_seq()
    }

    /// The next thing this reader has: a frame, a change in the producer's state it is owed, or
    /// nothing new. The plain frame loop ([`Reader::next_frame`]) ignores stalls and keeps waiting
    /// through them; a reader that wants to show them calls this instead.
    ///
    /// # Errors
    ///
    /// As [`Reader::next_frame`].
    pub fn next_event(&mut self) -> Result<Next, ReadError> {
        // The stall this reader was told of has ended once the state has changed since, whether
        // the camera runs now or has stalled again: its end is told first.
        let before = self.producer.snapshot();
        if self.told_stall && before.edges != self.told_edges {
            self.told_stall = false;
            return Ok(Next::Resumed {
                state: before.recovery,
            });
        }
        if let Some(frame) = self.next_frame()? {
            if self.told_stall {
                // A frame while a stall is in force: if the stall ended between the look at the
                // state above and the look at the ring, this is the first frame after it, and
                // `Resumed` is owed first. Otherwise it was published just before the stall.
                let after = self.producer.snapshot();
                if after.edges != self.told_edges {
                    self.told_stall = false;
                    self.held_back = Some(frame);
                    return Ok(Next::Resumed {
                        state: after.recovery,
                    });
                }
            }
            return Ok(Next::Frame(frame));
        }
        // No frame is pending: a stall this reader has not been told of is reported now.
        let now = self.producer.snapshot();
        if !self.told_stall && !now.running() {
            // The producer publishes, then stalls: a frame published between this reader's look
            // at the ring and the stall comes before the stall is told.
            if let Some(frame) = self.next_frame()? {
                return Ok(Next::Frame(frame));
            }
            self.told_stall = true;
            self.told_edges = now.edges;
            return Ok(Next::Stalled(now.state));
        }
        Ok(Next::Idle)
    }

    /// Sleeps until the producer rings this reader's doorbell, unless a frame is already queued or
    /// a state change is owed to this reader (a stall to report, or a recovery to report). A
    /// producer whose process is gone rings no more: a wait longer than half a second looks for
    /// it, and ends when it is.
    ///
    /// # Errors
    ///
    /// If polling the doorbell fails.
    pub fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Wake> {
        if let Some(timeout) = timeout.filter(|t| *t <= LOOK) {
            return self.sleep(timeout);
        }
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let left = deadline.map_or(LOOK, |d| d.saturating_duration_since(Instant::now()));
            let wake = self.sleep(left.min(LOOK))?;
            if wake != Wake::TimedOut {
                return Ok(wake);
            }
            self.gone = self.gone || peer_closed(&self.socket);
            if self.gone {
                return Ok(Wake::Ready);
            }
            if deadline.is_some() && left <= LOOK {
                return Ok(wake);
            }
        }
    }

    /// Whether this reader already has a frame, state change, or end condition to read.
    fn is_ready(&self) -> bool {
        let at_limit = self.max_held > 0 && self.marks.held() >= self.max_held;
        self.held_back.is_some()
            || self.gone
            || (!at_limit && self.buffers.pending() > 0)
            || self.buffers.end() != 0
            || if self.told_stall {
                // The stall this reader was told of has ended (see `next_event`).
                self.producer.snapshot().edges != self.told_edges
            } else {
                !self.producer.snapshot().running()
            }
    }

    /// Sleeps until any reader in `readers` has its doorbell rung or already has work/state
    /// ready, checking peer socket liveness every [`LOOK`].
    ///
    /// # Errors
    ///
    /// If polling the doorbells fails.
    pub fn wait_any(readers: &mut [&mut Reader], timeout: Option<Duration>) -> io::Result<Wake> {
        if readers.is_empty() {
            return Ok(Wake::TimedOut);
        }
        if let Some(timeout) = timeout.filter(|t| *t <= LOOK) {
            return Self::sleep_any(readers, timeout);
        }
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
            let wake = Self::sleep_any(readers, left.map_or(LOOK, |l| l.min(LOOK)))?;
            if wake != Wake::TimedOut {
                return Ok(wake);
            }
            let mut any_gone = false;
            for reader in readers.iter_mut() {
                reader.gone = reader.gone || peer_closed(&reader.socket);
                any_gone |= reader.gone;
            }
            if any_gone {
                return Ok(Wake::Ready);
            }
            if deadline.is_some() && left.is_some_and(|l| l <= LOOK) {
                return Ok(Wake::TimedOut);
            }
        }
    }

    /// [`Reader::wait_any`] without looking for dead peers.
    fn sleep_any(readers: &mut [&mut Reader], timeout: Duration) -> io::Result<Wake> {
        if readers.iter().any(|r| r.is_ready()) {
            return Ok(Wake::Ready);
        }
        for r in readers.iter_mut() {
            r.doorbell.arm();
        }
        if readers.iter().any(|r| r.is_ready()) {
            for r in readers.iter_mut() {
                r.doorbell.awake();
            }
            return Ok(Wake::Ready);
        }
        const INLINE: usize = 4;
        let mut ready = [lemnos_linux_sys::poll::Ready::default(); INLINE];
        let mut spilled_ready = Vec::new();
        let ready_slice: &mut [lemnos_linux_sys::poll::Ready] = if readers.len() <= INLINE {
            &mut ready[..readers.len()]
        } else {
            spilled_ready.resize(readers.len(), lemnos_linux_sys::poll::Ready::default());
            &mut spilled_ready
        };
        let poll_res = {
            let mut fds =
                [(readers[0].doorbell.as_fd(), lemnos_linux_sys::poll::Wait::READABLE); INLINE];
            let mut spilled_fds = Vec::new();
            let fd_slice: &mut [(BorrowedFd<'_>, lemnos_linux_sys::poll::Wait)] =
                if readers.len() <= INLINE {
                    for (dst, r) in fds[..readers.len()].iter_mut().zip(readers.iter()) {
                        *dst = (r.doorbell.as_fd(), lemnos_linux_sys::poll::Wait::READABLE);
                    }
                    &mut fds[..readers.len()]
                } else {
                    spilled_fds.extend(
                        readers
                            .iter()
                            .map(|r| (r.doorbell.as_fd(), lemnos_linux_sys::poll::Wait::READABLE)),
                    );
                    &mut spilled_fds
                };
            lemnos_linux_sys::poll::poll_ready_into(fd_slice, Some(timeout), ready_slice)
        };
        let mut any_rung = false;
        for (r, res) in readers.iter_mut().zip(ready_slice.iter()) {
            if poll_res.is_ok() && res.readable {
                r.doorbell.disarm();
                any_rung = true;
            } else {
                r.doorbell.awake();
            }
        }
        poll_res?;
        Ok(if any_rung {
            Wake::Rung
        } else {
            Wake::TimedOut
        })
    }

    /// [`Reader::wait`] without a look for the producer.
    fn sleep(&mut self, timeout: Duration) -> io::Result<Wake> {
        let gone = self.gone;
        let buffers = &self.buffers;
        let producer = &self.producer;
        let told = self.told_stall;
        let told_edges = self.told_edges;
        let held_back = self.held_back.is_some();
        let marks = &self.marks;
        let max_held = self.max_held;
        // An ended ring is ready at once: the next read reports the end. When this reader is at
        // its hold limit, unread entries in the ring cannot be taken until a held frame is dropped,
        // so `buffers.pending() > 0` must not spin the waiter.
        self.doorbell.wait(Some(timeout), || {
            let at_limit = max_held > 0 && marks.held() >= max_held;
            held_back
                || gone
                || (!at_limit && buffers.pending() > 0)
                || buffers.end() != 0
                || if told {
                    // The stall this reader was told of has ended (see `next_event`).
                    producer.snapshot().edges != told_edges
                } else {
                    !producer.snapshot().running()
                }
        })
    }

    /// Frames currently queued in the ring that this reader has not taken yet.
    #[must_use]
    pub fn pending(&self) -> u64 {
        self.buffers
            .pending()
            .saturating_add(u64::from(self.held_back.is_some()))
    }

    /// Why the producer cut this reader off, as a `shm_ring_buffers::page::cut` reason (`HELD`
    /// for a reader that held a buffer the producer had to take back), or zero while it has not.
    #[must_use]
    pub fn cut_reason(&self) -> u64 {
        self.buffers.pool().cut_off_reason(self.slot)
    }

    /// Counts, now.
    pub fn stats(&self) -> ReaderStats {
        let counters = &self.counters;
        ReaderStats {
            delivered: counters.delivered,
            skipped: self.buffers.missed(),
            superseded: counters.superseded,
            limited: counters.limited,
            malformed: counters.malformed,
            no_buffers: counters.no_buffers,
            held: self.marks.held(),
            queued: self.buffers.pending(),
            torn: self.buffers.torn(),
            dma_brackets: self.tally.brackets.load(Ordering::Relaxed),
            dma_sync_errors: self.tally.errors.load(Ordering::Relaxed),
            age_last_ns: counters.age_last,
            age_max_ns: counters.age_max,
            age_mean_ns: counters
                .age_sum
                .checked_div(counters.delivered)
                .unwrap_or(0),
        }
    }

    /// The producer's shape, as its handshake named it.
    pub const fn geometry(&self) -> Geometry {
        self.geometry
    }

    /// The socket this reader holds open. The producer counts the reader as alive while it is.
    pub const fn socket(&self) -> &UnixStream {
        &self.socket
    }
}

/// Moves a fresh ring reader, which starts at the write position, back to the oldest sample the
/// ring can still order, then forward over every published sample but the newest. Its next
/// sample is then the newest one published (none if nothing is published). The samples stepped
/// over are not frames the reader asked for, so they are not counted as lost. The steps are at
/// most one ring's window: the ring keeps no more than that to step over.
fn step_to_newest(ring: &mut RingReader) {
    ring.rewind();
    let mut budget = ring.geometry().window().saturating_add(1);
    while ring.pending() > 1 && budget > 0 {
        budget -= 1;
        // Each call moves the reader on, by one sample or by the samples it found gone.
        let _ = ring.next();
    }
}

/// One ring entry, made into a frame: its metadata decoded, its one buffer taken as a
/// `FrameLease` of this reader's pool. `None` (counted as malformed) for anything else; the
/// hold is then dropped at once.
#[inline]
fn admit(
    frames: &FramePool<()>,
    page: &Arc<StateReader>,
    counters: &mut Counters,
    batch: Batch<'_, Arc<Marks>>,
) -> Option<Frame> {
    let Batch {
        seq,
        time,
        meta,
        held,
    } = batch;
    let index = held.buffer(0).filter(|_| held.len() == 1);
    let (Some((id, format, layouts, tone_stamp, user)), Some(index)) = (decode_entry(meta), index)
    else {
        counters.malformed += 1;
        return None;
    };
    let user = UserBytes::from_slice(user);
    let entry = FrameEntry::new(id, time.as_nanos(), format, layouts);
    let Ok(lease) = frames.acquire_at(index.0 as usize, entry) else {
        counters.malformed += 1;
        return None;
    };
    let age_ns = SampleTime::now().saturating_since(time);
    counters.record(age_ns);
    Some(Frame {
        seq,
        time,
        age_ns,
        lease,
        held,
        user,
        page: Arc::clone(page),
        tone_stamp,
    })
}
