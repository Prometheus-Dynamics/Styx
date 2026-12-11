//! Replays a `styxrec` recording as a camera.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;

use styx_controls::FrameMetadata;
use styx_frame::{AcquireError, BufferMemory, BufferSize, FrameEntry, FrameLease, FramePool};

use crate::channel::{Channel, ChannelId, Sample};
use crate::crc::{Crc32, crc32};
use crate::error::RecordError;
use crate::format::{
    GapFrames, MAX_CHANNEL_RECORD, MAX_CHANNELS, MAX_FRAME_HEADER, MAX_GAP_RECORD, RecordingHeader,
    SAMPLE_HEAD, TAG_CHANNEL, TAG_END, TAG_FRAME, TAG_GAP, TAG_SAMPLE, decode_channel,
    decode_frame_header, decode_gap, decode_sample_head, read_header,
};

/// Frames a consumer may hold at once. A consumer that holds more has frames dropped, as a
/// camera drops when its consumer is slow.
pub const REPLAY_BUFFERS: usize = 4;
/// Frames [`Replay::next_item`] holds for its lookahead: the frame it will hand out next and the
/// one after it. The pool has [`REPLAY_BUFFERS`] plus these; [`Replay::next_frame`] holds none,
/// so its consumer may hold them all.
pub const LOOKAHEAD_FRAMES: usize = 2;
/// Most sample bytes [`Replay::next_item`] queues while it reads ahead to the next frame.
pub const LOOKAHEAD_SAMPLE_BYTES: usize = 8 << 20;
/// Most samples [`Replay::next_item`] queues while it reads ahead to the next frame.
pub const LOOKAHEAD_SAMPLES: usize = 16 * 1024;

/// A sample read ahead: its channel, time, and where its bytes are in the queue's arena.
#[derive(Debug, Clone, Copy)]
struct Queued {
    channel: ChannelId,
    timestamp_ns: u64,
    start: usize,
    len: usize,
}

/// What [`Replay::next_item`] hands out: a frame, a sample of a data channel, or where the
/// recorder dropped records.
#[derive(Debug)]
#[non_exhaustive]
pub enum Item<'a> {
    /// A frame, as [`Replay::next_frame`] gives it.
    Frame(FrameLease<FrameMetadata>),
    /// A sample, its bytes borrowed until the next call.
    Sample(Sample<'a>),
    /// The recorder dropped records here (its queue was short: the disk was behind). It comes
    /// out just before the first frame recorded after the drops (or at the end).
    Gap(Gap),
}

/// What a recorder dropped at one place in a recording: the gap records read since the last
/// frame, summed. The first and last dropped frame's id and time are zero when no frame was
/// dropped. Each channel's count is in [`Replay::recorder_dropped_samples_of`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Gap {
    /// Frames dropped.
    pub frames: u64,
    /// Their bytes (frame records, headers included).
    pub frame_bytes: u64,
    /// The first dropped frame's id.
    pub first_frame_id: u64,
    /// The last dropped frame's id.
    pub last_frame_id: u64,
    /// The first dropped frame's time, `CLOCK_MONOTONIC` nanoseconds.
    pub first_frame_ns: u64,
    /// The last dropped frame's time.
    pub last_frame_ns: u64,
    /// Samples dropped, over every channel.
    pub samples: u64,
}

impl Gap {
    fn add(&mut self, frames: &GapFrames, samples: u64) {
        if frames.frames > 0 {
            if self.frames == 0 {
                self.first_frame_id = frames.first_id;
                self.first_frame_ns = frames.first_ns;
            }
            self.last_frame_id = frames.last_id;
            self.last_frame_ns = frames.last_ns;
        }
        self.frames += frames.frames;
        self.frame_bytes += frames.bytes;
        self.samples += samples;
    }
}

/// One record read: what it was.
enum Record {
    /// The recording ended (cleanly or cut short).
    End,
    /// A frame, in a lease from the pool.
    Frame(FrameLease<FrameMetadata>),
    /// A frame with no free buffer, skipped and counted.
    Dropped,
    /// A channel declaration, added to the list.
    Channel,
    /// A sample, queued.
    Sample,
    /// A gap record, added to the gap held for the next frame.
    Gap,
}

/// Reads a recording and yields its frames as leases from its own pool, and the samples of
/// its data channels.
///
/// Each lease carries the frame's identity, timestamp, format, layout and metadata as recorded,
/// and the frame's bytes. A frame whose buffer is not free (every buffer is held) is skipped and
/// counted in [`Replay::dropped`]. A recording cut short ends at its last whole frame, with
/// [`Replay::truncated`] set.
///
/// [`Replay::next_frame`] gives the frames only. [`Replay::next_item`] gives frames and
/// samples in timestamp order (see there). Reading allocates nothing once the sample queue has
/// grown to the most it holds at once; declarations, which come once per channel, allocate.
#[derive(Debug)]
pub struct Replay<R: Read> {
    source: R,
    header: RecordingHeader,
    version: u16,
    pool: FramePool<FrameMetadata>,
    frame_header: Vec<u8>,
    channels: Vec<Channel>,
    /// Frames read ahead by `next_item`, oldest first, not handed out yet (at most
    /// [`LOOKAHEAD_FRAMES`]).
    ahead: VecDeque<FrameLease<FrameMetadata>>,
    /// The gap read before each frame in `ahead` (index for index), not handed out yet.
    gaps_ahead: VecDeque<Option<Gap>>,
    /// Gap records read since the last frame was read, summed.
    gap: Option<Gap>,
    /// Every gap record's totals, and the samples dropped per channel (indexed by channel).
    recorder_dropped: Gap,
    recorder_dropped_per_channel: Vec<u64>,
    /// Samples read ahead, in the recording's order, and the bytes they point into.
    queue: VecDeque<Queued>,
    /// The queued samples' bytes in total.
    queued_bytes: usize,
    arena: Vec<u8>,
    last_frame_ns: Option<u64>,
    /// A record tag read by `new` while it read the leading declarations.
    peeked: Option<u8>,
    delivered: u64,
    dropped: u64,
    /// The id the last frame read was given (handed out or skipped), since the start.
    last_stamped: Option<u64>,
    samples: u64,
    late_samples: u64,
    ended: bool,
    truncated: bool,
    end_marker: bool,
    /// The frames' new ids and times, once [`Replay::restamp_from`] asked for them.
    restamp: Restamp,
}

/// How the frames read from here on are stamped (see [`Replay::restamp_from`]).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum Restamp {
    /// As recorded.
    #[default]
    Recorded,
    /// The next frame read is given this id and time; the offsets follow from it.
    From { id: u64, ns: u64 },
    /// Added to every frame's id, and to its times, as recorded.
    By { id: i128, ns: i128 },
    /// The ids keep this offset; the next frame read is given this time and the times after it
    /// keep their spacing from it (see [`Replay::retime_from`]).
    Retime { id: i128, ns: u64 },
}

impl Restamp {
    /// Moves the times of the frames read from here on: the next one to `ns`, the ids as they
    /// are stamped now (a `From` not yet applied keeps its id).
    pub(crate) fn retime(&mut self, ns: u64) {
        *self = match *self {
            Restamp::From { id, .. } => Restamp::From { id, ns },
            Restamp::By { id, .. } | Restamp::Retime { id, .. } => Restamp::Retime { id, ns },
            Restamp::Recorded => Restamp::Retime { id: 0, ns },
        };
    }

    /// Restamps a frame read as `entry` and `meta`, fixing the offsets on the first one.
    pub(crate) fn apply(&mut self, entry: &mut FrameEntry, meta: &mut FrameMetadata) {
        let (id, ns) = match *self {
            Restamp::Recorded => return,
            Restamp::From { id, ns } => {
                let by = (
                    i128::from(id) - i128::from(entry.id),
                    i128::from(ns) - i128::from(entry.timestamp_ns),
                );
                *self = Restamp::By { id: by.0, ns: by.1 };
                by
            }
            Restamp::By { id, ns } => (id, ns),
            Restamp::Retime { id, ns } => {
                let by = (id, i128::from(ns) - i128::from(entry.timestamp_ns));
                *self = Restamp::By { id: by.0, ns: by.1 };
                by
            }
        };
        let move_by =
            |v: u64, by: i128| u64::try_from((i128::from(v) + by).max(0)).unwrap_or(u64::MAX);
        entry.id = move_by(entry.id, id);
        entry.timestamp_ns = move_by(entry.timestamp_ns, ns);
        if meta.sensor_timestamp_ns != 0 {
            meta.sensor_timestamp_ns = move_by(meta.sensor_timestamp_ns, ns);
        }
    }
}

/// The buffer a recording's frames need: its payload, no slack.
fn buffer_size(header: &RecordingHeader) -> Result<BufferSize, RecordError> {
    let payload = usize::try_from(header.payload).map_err(|_| RecordError::TooLarge("payload"))?;
    Ok(BufferSize::new(payload, 0))
}

impl Replay<BufReader<File>> {
    /// Opens the recording at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RecordError> {
        Self::new(BufReader::with_capacity(1 << 20, File::open(path)?))
    }
}

impl<R: Read> Replay<R> {
    /// Reads the header of a recording from `source`, and the channel declarations that come
    /// straight after it, and makes the pool its frames come from.
    pub fn new(mut source: R) -> Result<Self, RecordError> {
        let (header, version) = read_header(&mut source)?;
        let pool = FramePool::host(REPLAY_BUFFERS + LOOKAHEAD_FRAMES, buffer_size(&header)?)
            .map_err(|e| RecordError::Frame(e.to_string()))?;
        Self::start(source, header, version, pool)
    }

    /// Reads the recording from `source` again from its start, its frames from the same pool:
    /// the frames handed out before stay valid, and a consumer that publishes from this pool
    /// carries on with it (a replay that repeats). `source` must hold a recording of the same
    /// format and frame size. The counts start again, and so does the stamping
    /// ([`Replay::restamp_from`]).
    pub fn restart(&mut self, mut source: R) -> Result<(), RecordError> {
        let (header, version) = read_header(&mut source)?;
        if header.format != self.header.format || header.payload != self.header.payload {
            return Err(RecordError::Unsupported(
                "a restart with another recording's format or frame size",
            ));
        }
        *self = Self::start(source, header, version, self.pool.clone())?;
        Ok(())
    }

    /// Stamps the frames read from here on onto another timeline: the next frame read gets id
    /// `first_id` and timestamp `first_ns`, and every frame after it keeps the recorded spacing
    /// from it, in ids and in time. The metadata's sensor time moves with it (a recording keeps no
    /// hops). A replay served as a live camera uses
    /// this to stamp its frames on the reader's `CLOCK_MONOTONIC` and keep ids rising across a
    /// repeat.
    pub fn restamp_from(&mut self, first_id: u64, first_ns: u64) {
        self.restamp = Restamp::From {
            id: first_id,
            ns: first_ns,
        };
    }

    /// Moves the frames read from here on in time only: the next frame read gets timestamp
    /// `first_ns` and the frames after it keep the recorded spacing from it, while every id keeps
    /// the offset it has now (so a gap the recording has stays a gap). A replay served as a live
    /// camera uses this after a pause, so its frames are due from now again without renumbering.
    pub fn retime_from(&mut self, first_ns: u64) {
        self.restamp.retime(first_ns);
    }

    /// As [`Replay::new`], its buffers made by `make`, called once per buffer with the bytes each
    /// must hold at least: memory of the caller's kind (a memfd, so a replay published on a socket
    /// is read in other processes).
    pub fn with_memory(
        mut source: R,
        mut make: impl FnMut(usize) -> io::Result<Box<dyn BufferMemory>>,
    ) -> Result<Self, RecordError> {
        let (header, version) = read_header(&mut source)?;
        let size = buffer_size(&header)?;
        let len = size.allocation().ok_or(RecordError::TooLarge("payload"))?;
        let memories = (0..REPLAY_BUFFERS + LOOKAHEAD_FRAMES)
            .map(|_| make(len))
            .collect::<io::Result<Vec<_>>>()?;
        let pool = FramePool::new(size, memories).map_err(|e| RecordError::Frame(e.to_string()))?;
        Self::start(source, header, version, pool)
    }

    fn start(
        source: R,
        header: RecordingHeader,
        version: u16,
        pool: FramePool<FrameMetadata>,
    ) -> Result<Self, RecordError> {
        let mut replay = Self {
            source,
            header,
            version,
            pool,
            frame_header: Vec::with_capacity(256),
            channels: Vec::new(),
            ahead: VecDeque::with_capacity(LOOKAHEAD_FRAMES),
            gaps_ahead: VecDeque::with_capacity(LOOKAHEAD_FRAMES),
            gap: None,
            recorder_dropped: Gap::default(),
            recorder_dropped_per_channel: Vec::new(),
            queue: VecDeque::with_capacity(256),
            queued_bytes: 0,
            arena: Vec::with_capacity(64 * 1024),
            last_frame_ns: None,
            peeked: None,
            delivered: 0,
            dropped: 0,
            last_stamped: None,
            samples: 0,
            late_samples: 0,
            ended: false,
            truncated: false,
            end_marker: false,
            restamp: Restamp::Recorded,
        };
        if replay.version >= 2 {
            replay.read_declarations()?;
        }
        Ok(replay)
    }

    /// Reads the channel declarations at the start of the records, and keeps the tag of the
    /// first record that is not one.
    fn read_declarations(&mut self) -> Result<(), RecordError> {
        loop {
            let mut tag = [0u8; 1];
            if !read_full(&mut self.source, &mut tag)? {
                self.ended = true;
                return Ok(());
            }
            if tag[0] != TAG_CHANNEL {
                self.peeked = Some(tag[0]);
                return Ok(());
            }
            self.read_channel()?;
            if self.ended {
                return Ok(());
            }
        }
    }

    /// The recording's header.
    pub fn header(&self) -> &RecordingHeader {
        &self.header
    }

    /// The recording's format version (1 to 3).
    pub fn version(&self) -> u16 {
        self.version
    }

    /// The channels declared so far, in order (a channel's [`ChannelId`] is its index). The
    /// declarations at the start of the recording are read when it opens; one declared later is
    /// known from its declaration on.
    pub fn channels(&self) -> &[Channel] {
        &self.channels
    }

    /// The declared channel named `name`.
    pub fn channel_named(&self, name: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.spec.name == name)
    }

    /// The pool the frames are leased from (its buffers, statistics and sizes).
    pub fn pool(&self) -> &FramePool<FrameMetadata> {
        &self.pool
    }

    /// Frames handed out so far.
    pub fn delivered(&self) -> u64 {
        self.delivered
    }

    /// Frames skipped because no buffer was free.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The id the last frame read was given, as restamped, whether it was handed out or skipped
    /// because every buffer was held; `None` before the first. Kept across
    /// [`Replay::restart`] until a frame is read again.
    pub fn last_stamped(&self) -> Option<u64> {
        self.last_stamped
    }

    /// Samples handed out so far by [`Replay::next_item`].
    pub fn samples(&self) -> u64 {
        self.samples
    }

    /// What the recorder dropped, from the gap records read so far, summed over the recording
    /// (the first and last dropped frame's id and time over the whole recording). Not the
    /// frames this replay skipped for want of a buffer: those are [`Replay::dropped`].
    pub fn recorder_dropped(&self) -> Gap {
        self.recorder_dropped
    }

    /// Samples of `channel` the recorder dropped, from the gap records read so far.
    pub fn recorder_dropped_samples_of(&self, channel: ChannelId) -> u64 {
        self.recorder_dropped_per_channel
            .get(usize::from(channel.0))
            .copied()
            .unwrap_or(0)
    }

    /// Samples handed out after a frame newer than them (see [`Sample::late`]).
    pub fn late_samples(&self) -> u64 {
        self.late_samples
    }

    /// Whether the recording's end marker has been read: it was finished
    /// ([`crate::Recorder::finish`]). A recording that stops between records without it was
    /// not finished but lost nothing; one cut inside a record is [`Replay::truncated`].
    pub fn end_marker(&self) -> bool {
        self.end_marker
    }

    /// Whether the recording ended inside a record (it was cut short while being written).
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// The next frame, or `None` at the end of the recording. Samples are read past (and any
    /// [`Replay::next_item`] had queued are passed over). A frame whose buffer is not free is
    /// skipped and counted in [`Replay::dropped`]. A record that fails its checks is an error:
    /// the recording is refused from there on.
    pub fn next_frame(&mut self) -> Result<Option<FrameLease<FrameMetadata>>, RecordError> {
        self.clear_queue();
        if let Some(frame) = self.ahead.pop_front() {
            self.gaps_ahead.pop_front();
            return Ok(Some(self.hand_out(frame)));
        }
        loop {
            match self.read_record()? {
                Record::End => return Ok(None),
                Record::Frame(frame) => {
                    self.gap = None;
                    return Ok(Some(self.hand_out(frame)));
                }
                Record::Dropped | Record::Channel | Record::Gap => {}
                Record::Sample => {
                    self.clear_queue();
                }
            }
        }
    }

    /// The next frame or sample, or `None` at the end of the recording.
    ///
    /// Items come out in timestamp order, with one frame of lookahead: a frame is handed out
    /// once the frame after it has been read (or the recording has ended), and the samples read
    /// meanwhile are queued. Before a frame come every queued sample at or before its time (a
    /// sample at a frame's exact time comes before it); the rest wait for the next frame. So a
    /// sample may reach the recording up to one frame late, and a frame up to a frame interval
    /// after its own time, and both still come out in order.
    ///
    /// A gap (the recorder dropped records, [`Item::Gap`]) comes out just before the first frame
    /// read after it, its gap records summed; gaps after the last frame come out at the end.
    ///
    /// A sample older than a frame already handed out is late: it reached the recording more
    /// than a frame after its time. It comes out in the recording's order, marked
    /// [`Sample::late`] and counted in [`Replay::late_samples`]; it is never dropped. Samples
    /// keep the recording's order among themselves.
    ///
    /// The lookahead holds [`LOOKAHEAD_FRAMES`] frames of its own (the pool has them on top of
    /// [`REPLAY_BUFFERS`]) and queues up to [`LOOKAHEAD_SAMPLE_BYTES`] / [`LOOKAHEAD_SAMPLES`]
    /// of samples; when the queue is full before the next frame is read (a recording of samples
    /// only, or a long gap between frames), samples come out in the recording's order without
    /// waiting. A sample's bytes are borrowed until the next call. Nothing is allocated once the
    /// queue has grown to the most it holds.
    ///
    /// The samples of a channel between frame n-1 and frame n are the ones that come out
    /// between them:
    ///
    /// ```no_run
    /// # fn main() -> Result<(), styx_record::RecordError> {
    /// use styx_record::{Item, Replay};
    /// let mut replay = Replay::open("run.styxrec")?;
    /// let imu = replay.channel_named("/imu").map(|c| c.id);
    /// let mut since_last_frame: Vec<(u64, Vec<u8>)> = Vec::new();
    /// while let Some(item) = replay.next_item()? {
    ///     match item {
    ///         Item::Sample(s) if Some(s.channel) == imu && !s.late => {
    ///             since_last_frame.push((s.timestamp_ns, s.data.to_vec()))
    ///         }
    ///         Item::Frame(frame) => {
    ///             // `since_last_frame`: the IMU samples after the previous frame, up to this
    ///             // one's time. The last of them is the nearest at or before the frame;
    ///             // its gap is `frame.timestamp_ns() - t`.
    ///             since_last_frame.clear();
    ///         }
    ///         Item::Gap(gap) => eprintln!("{} frames not recorded", gap.frames),
    ///         _ => {}
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn next_item(&mut self) -> Result<Option<Item<'_>>, RecordError> {
        loop {
            // A queued sample at or before the oldest frame held comes out now: no frame read
            // later is older than that frame, so nothing can come before it.
            if let Some(frame) = self.ahead.front() {
                let ts = frame.timestamp_ns();
                if let Some(i) = self.queue.iter().position(|q| q.timestamp_ns <= ts) {
                    return Ok(Some(self.take_sample(i)));
                }
            }
            let ready = self.ended || self.ahead.len() >= LOOKAHEAD_FRAMES || self.queue_full();
            if !ready {
                match self.read_record()? {
                    Record::Frame(frame) => {
                        self.ahead.push_back(frame);
                        self.gaps_ahead.push_back(self.gap.take());
                    }
                    Record::End | Record::Dropped | Record::Channel | Record::Sample => {}
                    Record::Gap => {}
                }
                continue;
            }
            if let Some(gap) = self.gaps_ahead.front_mut().and_then(Option::take) {
                return Ok(Some(Item::Gap(gap)));
            }
            if let Some(frame) = self.ahead.pop_front() {
                self.gaps_ahead.pop_front();
                return Ok(Some(Item::Frame(self.hand_out(frame))));
            }
            if !self.queue.is_empty() {
                return Ok(Some(self.take_sample(0)));
            }
            if let Some(gap) = self.gap.take() {
                return Ok(Some(Item::Gap(gap)));
            }
            return Ok(None);
        }
    }

    fn queue_full(&self) -> bool {
        self.queue.len() >= LOOKAHEAD_SAMPLES || self.queued_bytes >= LOOKAHEAD_SAMPLE_BYTES
    }

    fn clear_queue(&mut self) {
        self.queue.clear();
        self.queued_bytes = 0;
        self.arena.clear();
    }

    fn hand_out(&mut self, frame: FrameLease<FrameMetadata>) -> FrameLease<FrameMetadata> {
        self.delivered += 1;
        self.last_frame_ns = Some(frame.timestamp_ns());
        frame
    }

    /// Takes queued sample `i` out of the queue and hands it out. Its bytes stay in the arena
    /// until the next sample is queued.
    fn take_sample(&mut self, i: usize) -> Item<'_> {
        // In the recording's order this is the front: O(1).
        let Some(q) = self.queue.remove(i) else {
            unreachable!("a queued sample's index")
        };
        self.queued_bytes -= q.len;
        let late = self.last_frame_ns.is_some_and(|t| q.timestamp_ns <= t);
        self.samples += 1;
        if late {
            self.late_samples += 1;
        }
        Item::Sample(Sample {
            channel: q.channel,
            timestamp_ns: q.timestamp_ns,
            data: &self.arena[q.start..q.start + q.len],
            late,
        })
    }

    /// Room for `len` more bytes at the arena's end, reusing the space of samples already
    /// handed out: the arena is emptied when the queue is, and otherwise packed (the queued
    /// samples moved to its front, in order) when it would have to grow. After a pack the arena
    /// has room for at least as many bytes again as are queued, so a queue that stays full (a
    /// recording of samples only) packs once per queue's worth of samples, not once per sample:
    /// the arena grows to at most twice what the queue holds, then stops.
    fn make_room(&mut self, len: usize) {
        if self.queue.is_empty() {
            self.arena.clear();
        } else if self.arena.len() + len > self.arena.capacity() {
            let mut end = 0;
            for q in &mut self.queue {
                self.arena.copy_within(q.start..q.start + q.len, end);
                q.start = end;
                end += q.len;
            }
            self.arena.truncate(end);
            self.arena.reserve(end + len);
        }
    }

    /// Reads the next record.
    fn read_record(&mut self) -> Result<Record, RecordError> {
        if self.ended {
            return Ok(Record::End);
        }
        let tag = match self.peeked.take() {
            Some(tag) => tag,
            None => {
                let mut tag = [0u8; 1];
                if !read_full(&mut self.source, &mut tag)? {
                    // No end marker: the file simply stops between records.
                    self.ended = true;
                    return Ok(Record::End);
                }
                tag[0]
            }
        };
        match tag {
            TAG_END => {
                self.ended = true;
                self.end_marker = true;
                Ok(Record::End)
            }
            TAG_FRAME => self.read_frame(),
            TAG_CHANNEL if self.version >= 2 => self.read_channel(),
            TAG_SAMPLE if self.version >= 2 => self.read_sample(),
            TAG_GAP if self.version >= 3 => self.read_gap(),
            _ => Err(RecordError::Corrupt("unknown record tag")),
        }
    }

    fn read_frame(&mut self) -> Result<Record, RecordError> {
        let Some((mut entry, mut meta)) = self.read_frame_header()? else {
            return Ok(Record::End);
        };
        self.restamp.apply(&mut entry, &mut meta);
        self.last_stamped = Some(entry.id);
        let span = entry
            .layouts
            .span()
            .ok_or(RecordError::Corrupt("plane layout overflows"))?;
        match self.pool.acquire(entry) {
            Ok(mut lease) => {
                let filled = {
                    let mut planes = lease
                        .write()
                        .ok_or_else(|| RecordError::Frame("buffer is not writable".into()))?;
                    let buf = planes.bytes().get_mut(..span).ok_or_else(|| {
                        RecordError::Frame("buffer smaller than the frame".into())
                    })?;
                    read_full(&mut self.source, buf)?
                };
                if !filled {
                    return Ok(self.cut());
                }
                *lease
                    .meta_mut()
                    .ok_or_else(|| RecordError::Frame("buffer is shared".into()))? = meta;
                Ok(Record::Frame(lease))
            }
            Err(AcquireError::Exhausted | AcquireError::Held { .. }) => {
                self.dropped += 1;
                let skipped = io::copy(&mut (&mut self.source).take(span as u64), &mut io::sink())?;
                if skipped < span as u64 {
                    return Ok(self.cut());
                }
                Ok(Record::Dropped)
            }
            Err(e) => Err(RecordError::Frame(e.to_string())),
        }
    }

    fn read_channel(&mut self) -> Result<Record, RecordError> {
        let mut len = [0u8; 4];
        if !read_full(&mut self.source, &mut len)? {
            return Ok(self.cut());
        }
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 || len > MAX_CHANNEL_RECORD {
            return Err(RecordError::TooLarge("channel record"));
        }
        self.frame_header.clear();
        self.frame_header.resize(len, 0);
        let mut crc = [0u8; 4];
        if !read_full(&mut self.source, &mut self.frame_header)?
            || !read_full(&mut self.source, &mut crc)?
        {
            return Ok(self.cut());
        }
        if u32::from_le_bytes(crc) != crc32(&self.frame_header) {
            return Err(RecordError::Corrupt("channel checksum"));
        }
        let channel = decode_channel(&self.frame_header)?;
        if usize::from(channel.id.0) != self.channels.len() {
            return Err(RecordError::Corrupt("channel declared out of order"));
        }
        if self.channels.len() >= MAX_CHANNELS {
            return Err(RecordError::TooLarge("channels"));
        }
        if self.channel_named(&channel.spec.name).is_some() {
            return Err(RecordError::Corrupt("channel name declared twice"));
        }
        self.channels.push(channel);
        self.recorder_dropped_per_channel.push(0);
        Ok(Record::Channel)
    }

    fn read_gap(&mut self) -> Result<Record, RecordError> {
        let mut len = [0u8; 4];
        if !read_full(&mut self.source, &mut len)? {
            return Ok(self.cut());
        }
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_GAP_RECORD {
            return Err(RecordError::TooLarge("gap record"));
        }
        self.frame_header.clear();
        self.frame_header.resize(len, 0);
        let mut crc = [0u8; 4];
        if !read_full(&mut self.source, &mut self.frame_header)?
            || !read_full(&mut self.source, &mut crc)?
        {
            return Ok(self.cut());
        }
        if u32::from_le_bytes(crc) != crc32(&self.frame_header) {
            return Err(RecordError::Corrupt("gap checksum"));
        }
        let per_channel = &mut self.recorder_dropped_per_channel;
        let mut samples = 0u64;
        let frames = decode_gap(&self.frame_header, self.channels.len(), |id, s| {
            per_channel[usize::from(id.0)] += s.samples;
            samples += s.samples;
        })?;
        self.recorder_dropped.add(&frames, samples);
        self.gap
            .get_or_insert_with(Gap::default)
            .add(&frames, samples);
        Ok(Record::Gap)
    }

    fn read_sample(&mut self) -> Result<Record, RecordError> {
        let mut head = [0u8; SAMPLE_HEAD];
        if !read_full(&mut self.source, &mut head)? {
            return Ok(self.cut());
        }
        let (channel, timestamp_ns, len) = decode_sample_head(&head)?;
        if usize::from(channel.0) >= self.channels.len() {
            return Err(RecordError::Corrupt("sample of a channel not declared"));
        }
        self.make_room(len);
        let start = self.arena.len();
        // Within the arena's capacity once it has grown to the most the queue holds.
        self.arena.resize(start + len, 0);
        let mut crc = [0u8; 4];
        if !read_full(&mut self.source, &mut self.arena[start..])?
            || !read_full(&mut self.source, &mut crc)?
        {
            self.arena.truncate(start);
            return Ok(self.cut());
        }
        let expected = Crc32::new()
            .update(&head)
            .update(&self.arena[start..])
            .value();
        if u32::from_le_bytes(crc) != expected {
            self.arena.truncate(start);
            return Err(RecordError::Corrupt("sample checksum"));
        }
        self.queued_bytes += len;
        self.queue.push_back(Queued {
            channel,
            timestamp_ns,
            start,
            len,
        });
        Ok(Record::Sample)
    }

    /// The frame record's header after its tag: length, checksummed bytes, checksum. `None` when
    /// the recording ends inside it.
    fn read_frame_header(&mut self) -> Result<Option<(FrameEntry, FrameMetadata)>, RecordError> {
        let mut len = [0u8; 4];
        if !read_full(&mut self.source, &mut len)? {
            return Ok(self.cut());
        }
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 || len > MAX_FRAME_HEADER {
            return Err(RecordError::TooLarge("frame header"));
        }
        self.frame_header.clear();
        self.frame_header.resize(len, 0);
        let mut crc = [0u8; 4];
        if !read_full(&mut self.source, &mut self.frame_header)?
            || !read_full(&mut self.source, &mut crc)?
        {
            return Ok(self.cut());
        }
        if u32::from_le_bytes(crc) != crc32(&self.frame_header) {
            return Err(RecordError::Corrupt("frame checksum"));
        }
        decode_frame_header(&self.frame_header, self.header.payload).map(Some)
    }

    /// The recording ends here, cut short.
    fn cut<T: CutShort>(&mut self) -> T {
        self.ended = true;
        self.truncated = true;
        T::cut()
    }
}

/// What a reader returns when the recording is cut short inside a record.
trait CutShort {
    fn cut() -> Self;
}

impl<T> CutShort for Option<T> {
    fn cut() -> Self {
        None
    }
}

impl CutShort for Record {
    fn cut() -> Self {
        Record::End
    }
}

/// Fills `buf` from `r`. `Ok(false)` when the data ends first (the bytes read are in `buf`'s
/// prefix, and the caller treats the record as cut short).
pub(crate) fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut done = 0;
    while done < buf.len() {
        match r.read(&mut buf[done..]) {
            Ok(0) => return Ok(false),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}
