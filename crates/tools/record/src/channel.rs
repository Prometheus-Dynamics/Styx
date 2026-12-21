//! Data channels: streams of timestamped samples recorded beside the frames (an IMU, a
//! gyro, a robot's pose, a message from another process).
//!
//! A channel is declared once ([`crate::Recorder::declare`]), with a name, how its samples are
//! encoded and the schema that describes them, and the clock its producer stamps on. Each
//! sample is then a timestamp and opaque bytes. Styx reads no sensors itself: the consumer that
//! has the data writes it. The fields follow MCAP's channel and schema records, so a channel
//! exports to MCAP as one.

use crate::clock::ClockPair;

/// Sorted string-keyed metadata map backed by a `Vec<(String, String)>`, avoiding
/// `BTreeMap<String, String>` codegen bloat.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct MetaMap(Vec<(String, String)>);

impl std::fmt::Debug for MetaMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.iter().map(|(k, v)| (k, v)))
            .finish()
    }
}

impl MetaMap {
    /// Creates an empty metadata map.
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    fn position(&self, key: &str) -> Result<usize, usize> {
        let mut i = 0;
        while i < self.0.len() {
            match self.0[i].0.as_str().cmp(key) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Equal => return Ok(i),
                std::cmp::Ordering::Greater => return Err(i),
            }
        }
        Err(i)
    }

    /// Number of pairs.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the map holds no pairs.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Looks up `key`.
    pub fn get(&self, key: &str) -> Option<&String> {
        self.position(key).ok().map(|i| &self.0[i].1)
    }

    /// Inserts `key` -> `value`, replacing any previous entry.
    pub fn insert(&mut self, key: String, value: String) -> Option<String> {
        match self.position(&key) {
            Ok(i) => Some(std::mem::replace(&mut self.0[i].1, value)),
            Err(i) => {
                self.0.insert(i, (key, value));
                None
            }
        }
    }

    /// Removes `key`, returning its value if present.
    pub fn remove(&mut self, key: &str) -> Option<String> {
        self.position(key).ok().map(|i| self.0.remove(i).1)
    }

    /// Iterates over `(&String, &String)` in sorted key order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.0.iter().map(|(k, v)| (k, v))
    }
}

impl std::ops::Index<&str> for MetaMap {
    type Output = String;

    fn index(&self, key: &str) -> &Self::Output {
        self.get(key).expect("no metadata entry for key")
    }
}

impl<const N: usize> From<[(String, String); N]> for MetaMap {
    fn from(items: [(String, String); N]) -> Self {
        let mut map = Self::new();
        for (k, v) in items {
            map.insert(k, v);
        }
        map
    }
}

impl<'a> IntoIterator for &'a MetaMap {
    type Item = (&'a String, &'a String);
    type IntoIter = std::iter::Map<
        std::slice::Iter<'a, (String, String)>,
        fn(&'a (String, String)) -> (&'a String, &'a String),
    >;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter().map(|(k, v)| (k, v))
    }
}

impl IntoIterator for MetaMap {
    type Item = (String, String);
    type IntoIter = std::vec::IntoIter<(String, String)>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// The clock a channel's producer stamps its samples on. Samples are recorded on
/// `CLOCK_MONOTONIC` whatever this says (a `Boottime` producer's times are converted with
/// [`crate::monotonic_from_boottime`] before they are recorded); it is kept so the recording says
/// where the times came from, and with the declaration's [`ClockPair`] how they were moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum SourceClock {
    /// `CLOCK_MONOTONIC`: recorded as stamped.
    #[default]
    Monotonic,
    /// `CLOCK_BOOTTIME`: converted to `CLOCK_MONOTONIC` before recording.
    Boottime,
}

impl SourceClock {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Monotonic => 0,
            Self::Boottime => 1,
        }
    }

    pub(crate) const fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Monotonic),
            1 => Some(Self::Boottime),
            _ => None,
        }
    }
}

/// What a channel is: its name, the encoding of its samples, and their schema. The names
/// follow MCAP: `encoding` is a message encoding (`json`, `cdr`, `protobuf`, `flatbuffer`, or
/// empty for bytes the reader knows by the channel's name), and the schema is named, has its
/// own encoding (`jsonschema`, `ros2msg`, `protobuf`, ..., or empty for none) and its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChannelSpec {
    /// The channel's name, unique in a recording (for example `/imu`).
    pub name: String,
    /// How each sample's bytes are encoded.
    pub encoding: String,
    /// The schema's name (for example a message type).
    pub schema_name: String,
    /// How the schema is written.
    pub schema_encoding: String,
    /// The schema's bytes; empty for none.
    pub schema: Vec<u8>,
    /// The clock the producer stamps on.
    pub clock: SourceClock,
    /// The channel's key/value metadata, as an MCAP channel carries it (for example its
    /// source). At most [`crate::format::MAX_KEYS`] pairs.
    pub metadata: MetaMap,
}

/// A channel's number in its recording: declarations are numbered from zero in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ChannelId(pub(crate) u16);

impl ChannelId {
    /// The number.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

/// A declared channel: its number, what it is, and both clocks read when it was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    /// The channel's number.
    pub id: ChannelId,
    /// What it is.
    pub spec: ChannelSpec,
    /// `CLOCK_MONOTONIC` and `CLOCK_BOOTTIME` when it was declared: the offset a `Boottime`
    /// producer's samples were moved by, kept for audit.
    pub declared: ClockPair,
}

/// One sample as replayed: its channel, its `CLOCK_MONOTONIC` time and its bytes (borrowed from
/// the replay until the next call).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample<'a> {
    /// The channel it belongs to.
    pub channel: ChannelId,
    /// When it was taken, `CLOCK_MONOTONIC` nanoseconds.
    pub timestamp_ns: u64,
    /// Its bytes, as recorded.
    pub data: &'a [u8],
    /// It is older than a frame already handed out: it reached the recording after that frame
    /// had been read past. It still comes out, in the recording's order, and is counted in
    /// [`crate::Replay::late_samples`].
    pub late: bool,
}
